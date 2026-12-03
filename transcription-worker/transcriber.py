from __future__ import annotations

import os
import subprocess
import tempfile
import threading
import time
import zlib
from collections.abc import Generator
from dataclasses import dataclass, field

import numpy as np

from protocol import (
    CancelledMessage,
    ChunkDoneMessage,
    ChunkMessage,
    DoneMessage,
    ErrorMessage,
    FlushDoneMessage,
    OutgoingMessage,
    Segment,
    TotalMessage,
)

SR = 16_000
# Longest audio per model call = longest segment. Long enough to give the model context,
# short enough to keep segments useful for seeking/subtitles (and far under its input
# limit). Live and offline share it so a refine pass isn't coarser than the live draft.
SEGMENT_PACK = 15 * SR
# A trailing utterance is only "closed" once this much audio follows it. VAD already
# pads segment ends by speech_pad_ms (300ms), so 0.5s here means ≥ 0.8s of real silence,
# matching min_silence_duration_ms.
CLOSE_SILENCE = int(0.5 * SR)

# NeMo models are not safe to call from several threads at once (live chunks and an
# offline job can overlap), so every model call goes through this lock.
_INFER_LOCK = threading.Lock()


def _ratio(text: str) -> float:
    b = text.encode()
    return len(b) / max(1, len(zlib.compress(b)))


def _decode_audio(file: str) -> np.ndarray:
    """Decode any media file to mono 16kHz float32."""
    tmp_path = None
    try:
        with tempfile.NamedTemporaryFile(suffix=".pcm", delete=False) as tmp:
            tmp_path = tmp.name
        subprocess.run(
            ["ffmpeg", "-y", "-v", "error", "-i", file, "-vn", "-ac", "1", "-ar", str(SR), "-f", "f32le", tmp_path],
            check=True,
            stdin=subprocess.DEVNULL,
            timeout=600,
        )
        return np.fromfile(tmp_path, dtype=np.float32)
    finally:
        if tmp_path and os.path.exists(tmp_path):
            try:
                os.unlink(tmp_path)
            except OSError:
                pass


def _speech_groups(audio: np.ndarray, vad_model, max_len: int) -> list[list[int]]:
    """VAD the audio and merge neighbouring speech into groups of at most max_len samples."""
    import torch
    from silero_vad import get_speech_timestamps

    speech = get_speech_timestamps(
        torch.from_numpy(audio),
        vad_model,
        sampling_rate=SR,
        threshold=0.4,
        min_silence_duration_ms=800,
        speech_pad_ms=300,
    )

    groups: list[list[int]] = []
    cur: list[int] | None = None
    for s in speech:
        if cur and s["end"] - cur[0] <= max_len:
            cur[1] = s["end"]
        else:
            if cur:
                groups.append(cur)
            cur = [s["start"], s["end"]]
            while cur[1] - cur[0] > max_len:
                groups.append([cur[0], cur[0] + max_len])
                cur[0] += max_len
    if cur:
        groups.append(cur)
    return groups


def _transcribe_clip(pathumma_model, clip: np.ndarray) -> str:
    import soundfile as sf

    with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as wav_tmp:
        wav_path = wav_tmp.name
    try:
        sf.write(wav_path, clip, SR)
        with _INFER_LOCK:
            results = pathumma_model.transcribe([wav_path], verbose=False)
        raw = results[0] if results else None
    finally:
        os.unlink(wav_path)
    return (raw.text if hasattr(raw, "text") else str(raw)).strip() if raw else ""


# ── Offline (whole file) ──────────────────────────────────────────────────────


def transcribe_file(
    file: str,
    job_id: str,
    vad_model,
    pathumma_model,
    cancel_event: threading.Event,
    language: str = "th",
    chunk_offset_secs: float = 0.0,
    start_idx: int = 0,
) -> Generator[OutgoingMessage, None, None]:
    try:
        audio = _decode_audio(file)
        chunks = _speech_groups(audio, vad_model, SEGMENT_PACK)

        yield TotalMessage(id=job_id, count=len(chunks))

        seg_count = start_idx

        for i, (a, b) in enumerate(chunks):
            if cancel_event.is_set():
                yield CancelledMessage(id=job_id)
                return

            offset = a / SR
            chunk_duration = (b - a) / SR
            text = _transcribe_clip(pathumma_model, audio[a:b])

            suspect = _ratio(text) > 2.8 or not text
            new_segs = [Segment(
                start=round(offset + chunk_offset_secs, 2),
                end=round(offset + chunk_duration + chunk_offset_secs, 2),
                text=text,
                suspect=suspect,
            )] if text else []

            base_idx = seg_count
            seg_count += len(new_segs)

            yield ChunkMessage(id=job_id, index=i, base_idx=base_idx, segments=new_segs)

        yield DoneMessage(id=job_id)

    except subprocess.CalledProcessError as e:
        yield ErrorMessage(id=job_id, message="ffmpeg: " + (e.stderr.decode() if e.stderr else str(e)))
    except Exception as e:
        yield ErrorMessage(id=job_id, message=str(e))


# ── Live stream (chunks stitched across boundaries) ───────────────────────────


@dataclass
class StreamState:
    """Per-job carry-over: audio of an utterance that was still open at the end of the
    previous chunk, to be prepended to the next one so sentences aren't cut at the
    fixed recording-chunk boundary."""
    carry: np.ndarray = field(default_factory=lambda: np.zeros(0, dtype=np.float32))
    carry_start: float = 0.0   # absolute time (s) of carry[0]
    chunk_count: int = 0
    last_active: float = field(default_factory=time.monotonic)  # for idle auto-flush


def _stream_process(
    state: StreamState,
    new_audio: np.ndarray,
    chunk_offset_secs: float,
    job_id: str,
    vad_model,
    pathumma_model,
    cancel_event: threading.Event,
    final: bool,
    done: str = "chunk",   # "chunk" | "flush" | "none"
) -> Generator[OutgoingMessage, None, None]:
    carry_len = len(state.carry)
    carry_start = state.carry_start
    combined = np.concatenate([state.carry, new_audio]) if carry_len else new_audio

    def abs_time(sample: int, is_end: bool = False) -> float:
        # Carry keeps the previous chunk's timeline, new audio uses this chunk's offset,
        # so timestamps stay on the same nominal grid as before. A segment *ending*
        # exactly at the boundary belongs to the carry side (e.g. a final flush, where
        # there is no new audio and the end would otherwise collapse onto the start).
        if sample < carry_len or (is_end and sample == carry_len):
            return carry_start + sample / SR
        return chunk_offset_secs + (sample - carry_len) / SR

    groups = _speech_groups(combined, vad_model, SEGMENT_PACK) if len(combined) else []

    open_group = None
    if groups and not final and len(combined) - groups[-1][1] < CLOSE_SILENCE:
        open_group = groups.pop()

    segments: list[Segment] = []
    for a, b in groups:
        if cancel_event.is_set():
            yield CancelledMessage(id=job_id)
            return
        text = _transcribe_clip(pathumma_model, combined[a:b])
        if text:
            segments.append(Segment(
                start=round(abs_time(a), 2),
                end=round(abs_time(b, is_end=True), 2),
                text=text,
                suspect=_ratio(text) > 2.8,
            ))

    if open_group:
        a = open_group[0]
        state.carry = combined[a:].copy()
        state.carry_start = abs_time(a)
    else:
        state.carry = np.zeros(0, dtype=np.float32)
        state.carry_start = 0.0

    # base_idx is informational only: Rust assigns the real idx when storing.
    yield ChunkMessage(id=job_id, index=state.chunk_count, base_idx=0, segments=segments)
    state.chunk_count += 1
    state.last_active = time.monotonic()
    if done == "chunk":
        yield ChunkDoneMessage(id=job_id)
    elif done == "flush":
        yield FlushDoneMessage(id=job_id)


def transcribe_stream_chunk(
    file: str,
    job_id: str,
    vad_model,
    pathumma_model,
    cancel_event: threading.Event,
    chunk_offset_secs: float,
    state: StreamState,
) -> Generator[OutgoingMessage, None, None]:
    try:
        audio = _decode_audio(file)
        yield from _stream_process(
            state, audio, chunk_offset_secs, job_id, vad_model, pathumma_model, cancel_event, final=False, done="chunk",
        )
    except subprocess.CalledProcessError as e:
        yield ErrorMessage(id=job_id, message="ffmpeg: " + (e.stderr.decode() if e.stderr else str(e)))
    except Exception as e:
        yield ErrorMessage(id=job_id, message=str(e))


def flush_stream(
    job_id: str,
    vad_model,
    pathumma_model,
    cancel_event: threading.Event,
    state: StreamState,
    emit_done: bool = True,
) -> Generator[OutgoingMessage, None, None]:
    """Transcribe whatever is still held in the carry buffer (end of recording)."""
    try:
        yield from _stream_process(
            state, np.zeros(0, dtype=np.float32), state.carry_start, job_id,
            vad_model, pathumma_model, cancel_event, final=True,
            done="flush" if emit_done else "none",
        )
    except Exception as e:
        yield ErrorMessage(id=job_id, message=str(e))

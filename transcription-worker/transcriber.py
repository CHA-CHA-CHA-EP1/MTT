from __future__ import annotations

import os
import subprocess
import tempfile
import threading
import zlib
from collections.abc import Generator

import numpy as np

from corrector import Corrector
from protocol import (
    CancelledMessage,
    ChunkMessage,
    DoneMessage,
    ErrorMessage,
    OutgoingMessage,
    Segment,
    TotalMessage,
)

SR = 16_000
MAX_CHUNK = 28 * SR


def _ratio(text: str) -> float:
    b = text.encode()
    return len(b) / max(1, len(zlib.compress(b)))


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
        audio = np.fromfile(tmp_path, dtype=np.float32)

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

        chunks: list[list[int]] = []
        cur: list[int] | None = None
        for s in speech:
            if cur and s["end"] - cur[0] <= MAX_CHUNK:
                cur[1] = s["end"]
            else:
                if cur:
                    chunks.append(cur)
                cur = [s["start"], s["end"]]
                while cur[1] - cur[0] > MAX_CHUNK:
                    chunks.append([cur[0], cur[0] + MAX_CHUNK])
                    cur[0] += MAX_CHUNK
        if cur:
            chunks.append(cur)

        yield TotalMessage(id=job_id, count=len(chunks))

        import soundfile as sf
        seg_count = start_idx

        for i, (a, b) in enumerate(chunks):
            if cancel_event.is_set():
                yield CancelledMessage(id=job_id)
                return

            clip = audio[a:b]
            offset = a / SR
            chunk_duration = (b - a) / SR

            with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as wav_tmp:
                wav_path = wav_tmp.name
            try:
                sf.write(wav_path, clip, SR)
                results = pathumma_model.transcribe([wav_path], verbose=False)
                raw = results[0] if results else None
            finally:
                os.unlink(wav_path)

            text = (raw.text if hasattr(raw, "text") else str(raw)).strip() if raw else ""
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
        yield ErrorMessage(id=job_id, message="ffmpeg: " + e.stderr.decode())
    except Exception as e:
        yield ErrorMessage(id=job_id, message=str(e))
    finally:
        if tmp_path and os.path.exists(tmp_path):
            try:
                os.unlink(tmp_path)
            except OSError:
                pass

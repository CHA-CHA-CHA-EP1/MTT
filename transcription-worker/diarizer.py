"""Speaker diarization of the captured (system) audio: who speaks when, no names.

Runs NVIDIA's streaming Sortformer (a NeMo model, so no new dependency). Language-agnostic:
it works from voices, not words. Limited to 4 speakers by the model. The result is only turn
boundaries; the app maps them onto transcript segments.
"""
from __future__ import annotations

import os
import re
import tempfile
import threading
from collections.abc import Generator

import numpy as np

from protocol import DiarizationMessage, DoneMessage, ErrorMessage, OutgoingMessage, SpeakerTurn

SR = 16_000
MODEL_ID = "nvidia/diar_streaming_sortformer_4spk-v2"

_model = None
_model_device = "cpu"
_load_lock = threading.Lock()
# One diarization at a time: the model is not thread-safe and memory-heavy.
_run_lock = threading.Lock()


def _pick_device() -> str:
    import torch
    return "mps" if torch.backends.mps.is_available() else "cpu"


def _load(device: str):
    global _model, _model_device
    with _load_lock:
        if _model is None or _model_device != device:
            from nemo.collections.asr.models import SortformerEncLabelModel
            m = SortformerEncLabelModel.from_pretrained(MODEL_ID)
            m.eval()
            m.to(device)
            _model, _model_device = m, device
        return _model


_TURN = re.compile(r"^\s*([0-9.]+)\s+([0-9.]+)\s+speaker_(\d+)\s*$")


def parse_turns(raw: list[str]) -> list[SpeakerTurn]:
    """NeMo returns strings like '12.480 15.040 speaker_1'."""
    turns = []
    for line in raw:
        m = _TURN.match(line)
        if m:
            start, end = float(m.group(1)), float(m.group(2))
            if end > start:
                turns.append(SpeakerTurn(start=round(start, 2), end=round(end, 2), speaker=int(m.group(3))))
    turns.sort(key=lambda t: (t.start, t.end))
    return turns


def _run_model(wav_path: str) -> list[str]:
    device = _pick_device()
    try:
        out = _load(device).diarize(audio=[wav_path], batch_size=1)
    except Exception:
        if device == "cpu":
            raise
        # MPS can fail on ops/memory; the CPU path is slower but works.
        out = _load("cpu").diarize(audio=[wav_path], batch_size=1)
    return out[0] if out else []


def diarize_file(
    file: str,
    job_id: str,
    cancel_event: threading.Event,
    decode=None,
) -> Generator[OutgoingMessage, None, None]:
    import soundfile as sf

    if decode is None:
        from transcriber import _decode_audio as decode
    tmp = None
    try:
        audio = decode(file)
        if len(audio) < SR:  # under a second: nothing to separate
            yield DiarizationMessage(id=job_id, turns=[])
            yield DoneMessage(id=job_id)
            return
        with tempfile.NamedTemporaryFile(suffix=".wav", delete=False) as f:
            tmp = f.name
        sf.write(tmp, audio.astype(np.float32, copy=False), SR)
        del audio
        with _run_lock:
            if cancel_event.is_set():
                return
            raw = _run_model(tmp)
        yield DiarizationMessage(id=job_id, turns=parse_turns(raw))
        yield DoneMessage(id=job_id)
    except Exception as e:  # never take the worker down
        yield ErrorMessage(id=job_id, message=f"diarization failed: {e}")
    finally:
        if tmp and os.path.exists(tmp):
            try:
                os.unlink(tmp)
            except OSError:
                pass

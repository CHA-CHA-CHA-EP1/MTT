import threading

import numpy as np

import diarizer
from protocol import DiarizationMessage, DoneMessage, ErrorMessage


def test_parse_turns_sorts_and_skips_junk():
    turns = diarizer.parse_turns(["5.000 6.500 speaker_1", "0.000 2.000 speaker_0", "garbage", "3.0 3.0 speaker_0"])
    assert [(t.start, t.end, t.speaker) for t in turns] == [(0.0, 2.0, 0), (5.0, 6.5, 1)]


def test_diarize_file_emits_turns_then_done(monkeypatch):
    monkeypatch.setattr(diarizer, "_run_model", lambda wav: ["0.0 1.0 speaker_0", "1.0 2.0 speaker_1"])
    out = list(diarizer.diarize_file("x", "j", threading.Event(), decode=lambda f: np.zeros(3 * 16000, np.float32)))
    assert isinstance(out[0], DiarizationMessage) and len(out[0].turns) == 2
    assert isinstance(out[1], DoneMessage)


def test_diarize_failure_is_reported_not_raised(monkeypatch):
    def boom(wav):
        raise RuntimeError("mps out of memory")
    monkeypatch.setattr(diarizer, "_run_model", boom)
    out = list(diarizer.diarize_file("x", "j", threading.Event(), decode=lambda f: np.zeros(3 * 16000, np.float32)))
    assert len(out) == 1 and isinstance(out[0], ErrorMessage) and "mps" in out[0].message


def test_very_short_audio_gives_empty_result():
    out = list(diarizer.diarize_file("x", "j", threading.Event(), decode=lambda f: np.zeros(100, np.float32)))
    assert isinstance(out[0], DiarizationMessage) and out[0].turns == []

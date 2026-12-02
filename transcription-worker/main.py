from __future__ import annotations

import os
import sys
import threading
from typing import Any

import numpy as np
from pydantic import TypeAdapter, ValidationError

from corrector import Corrector
from protocol import (
    CancelMessage,
    ErrorMessage,
    IncomingMessage,
    InitMessage,
    OutgoingMessage,
    ReadyMessage,
    TranscribeFileMessage,
)
from transcriber import transcribe_file

_adapter: TypeAdapter[Any] = TypeAdapter(IncomingMessage)


def _emit(msg: OutgoingMessage) -> None:
    sys.stdout.write(msg.model_dump_json() + "\n")
    sys.stdout.flush()


def _log(text: str) -> None:
    sys.stderr.write(text + "\n")
    sys.stderr.flush()


def _load_pathumma() -> Any:
    import glob
    import nemo.collections.asr as nemo_asr
    nemo_files = glob.glob(os.path.expanduser(
        "~/.cache/torch/NeMo/**/Pathumma-parakeet-rnnt-th-0.6b/**/*.nemo"
    ), recursive=True)
    if nemo_files:
        return nemo_asr.models.ASRModel.restore_from(nemo_files[0])
    return nemo_asr.models.ASRModel.from_pretrained("nectec/Pathumma-parakeet-rnnt-th-0.6b")


def main() -> None:
    vad_model = None
    pathumma_model: Any | None = None
    corrector: Corrector | None = None
    active_jobs: dict[str, threading.Event] = {}
    active_threads: list[threading.Thread] = []
    job_next_idx: dict[str, int] = {}

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue

        try:
            msg = _adapter.validate_json(line)
        except ValidationError as e:
            _log(f"protocol error: {e}")
            continue

        if isinstance(msg, InitMessage):
            try:
                if vad_model is None:
                    from silero_vad import load_silero_vad
                    vad_model = load_silero_vad()
                    corrector = Corrector()
                _emit(ReadyMessage())
            except Exception as e:
                _log(f"init error: {e}")
                _emit(ErrorMessage(id="", message=f"Init failed: {e}"))

        elif isinstance(msg, TranscribeFileMessage):
            if vad_model is None or corrector is None:
                _log("received transcribe_file before init")
                continue

            cancel_event = threading.Event()
            active_jobs[msg.id] = cancel_event

            job_id = msg.id
            file_path = msg.file
            lang = msg.language
            chunk_offset = msg.chunk_offset_secs or 0.0
            is_stream = msg.mode == "stream"
            start_idx = job_next_idx.get(job_id, 0) if is_stream else 0

            def run(jid=job_id, fp=file_path, ce=cancel_event, lg=lang, co=chunk_offset, si=start_idx, stream=is_stream) -> None:
                nonlocal pathumma_model
                next_idx = si
                terminal: str | None = None

                if pathumma_model is None:
                    _log("loading Pathumma-parakeet-rnnt-th-0.6b...")
                    try:
                        pathumma_model = _load_pathumma()
                        _log("Pathumma ready")
                    except Exception as pe:
                        _emit(ErrorMessage(id=jid, message=f"Pathumma load failed: {pe}"))
                        return

                for out in transcribe_file(fp, jid, vad_model, pathumma_model, ce, lg, co, si):
                    _emit(out)
                    if hasattr(out, "segments"):
                        next_idx += len(out.segments)
                    t = getattr(out, "type", None)
                    if t in ("done", "cancelled", "error"):
                        terminal = t

                if stream:
                    if terminal in ("done", "cancelled", "error"):
                        job_next_idx.pop(jid, None)
                    else:
                        job_next_idx[jid] = next_idx
                active_jobs.pop(jid, None)

            t = threading.Thread(target=run, daemon=True)
            t.start()
            active_threads.append(t)

        elif isinstance(msg, CancelMessage):
            event = active_jobs.get(msg.id)
            if event:
                event.set()

    for t in active_threads:
        t.join()


if __name__ == "__main__":
    main()

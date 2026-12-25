from __future__ import annotations

import json
import os
import queue
import sys
import threading
import time
from typing import Any

from pydantic import TypeAdapter, ValidationError

from corrector import Corrector
from protocol import (
    CancelMessage,
    DiarizeFileMessage,
    ErrorMessage,
    FlushMessage,
    IncomingMessage,
    InitMessage,
    OutgoingMessage,
    ReadyMessage,
    TranscribeFileMessage,
)
from diarizer import diarize_file
from transcriber import StreamState, flush_stream, transcribe_file, transcribe_stream_chunk

_adapter: TypeAdapter[Any] = TypeAdapter(IncomingMessage)

# If the app never sends `flush` (UI navigated away, crash, bug), audio held back for
# stitching would sit forever. Chunks arrive every ~30s while recording, so a job that
# has been silent this long is finished: flush it ourselves.
IDLE_FLUSH_SECS = float(os.environ.get("MTT_STREAM_IDLE_FLUSH_SECS", "90"))


def _emit(msg: OutgoingMessage) -> None:
    sys.stdout.write(msg.model_dump_json() + "\n")
    sys.stdout.flush()


def _log(text: str) -> None:
    sys.stderr.write(text + "\n")
    sys.stderr.flush()


def _load_pathumma() -> Any:
    import nemo.collections.asr as nemo_asr
    from huggingface_hub import hf_hub_download
    # NeMo 3.0 from_pretrained tries to restore from a pre-extracted dir and fails
    # (missing model_config.yaml); download the .nemo archive and restore it directly.
    nemo_path = hf_hub_download(
        repo_id="nectec/Pathumma-parakeet-rnnt-th-0.6b",
        filename="pathumma-asr-rnnt-0.6b.nemo",
    )
    return nemo_asr.models.ASRModel.restore_from(nemo_path)


def main() -> None:
    vad_model = None
    pathumma_model: Any | None = None
    corrector: Corrector | None = None
    active_jobs: dict[str, threading.Event] = {}
    active_threads: list[threading.Thread] = []

    # Live chunks and flushes of a job must run strictly in arrival order (each one
    # depends on the carry-over left by the previous), so they go through one FIFO queue.
    stream_queue: queue.Queue = queue.Queue()
    stream_states: dict[str, StreamState] = {}

    def _idle_flush() -> None:
        now = time.monotonic()
        for jid, st in list(stream_states.items()):
            if len(st.carry) == 0 or now - st.last_active < IDLE_FLUSH_SECS:
                continue
            if pathumma_model is None or vad_model is None:
                continue
            _log(f"idle flush job={jid}")
            try:
                # No Done: the job's status is not ours to change from a timer.
                for out in flush_stream(jid, vad_model, pathumma_model, threading.Event(), st, emit_done=False):
                    _emit(out)
            except Exception as e:
                _log(f"idle flush error: {e}")
            stream_states.pop(jid, None)

    def stream_loop() -> None:
        while True:
            try:
                kind, msg, cancel_event = stream_queue.get(timeout=min(5.0, IDLE_FLUSH_SECS))
            except queue.Empty:
                _idle_flush()
                continue
            jid = msg.id
            try:
                state = stream_states.setdefault(jid, StreamState())
                if pathumma_model is None or vad_model is None:
                    _emit(ErrorMessage(id=jid, message="Pathumma not loaded"))
                    continue
                if kind == "chunk":
                    gen = transcribe_stream_chunk(
                        msg.file, jid, vad_model, pathumma_model, cancel_event,
                        msg.chunk_offset_secs or 0.0, state,
                    )
                else:
                    gen = flush_stream(jid, vad_model, pathumma_model, cancel_event, state)
                terminal = None
                for out in gen:
                    _emit(out)
                    t = getattr(out, "type", None)
                    if t in ("cancelled", "error"):
                        terminal = t
                if terminal or kind == "flush":
                    stream_states.pop(jid, None)
            except Exception as e:  # never let the loop die
                _log(f"stream error: {e}")
                _emit(ErrorMessage(id=jid, message=str(e)))
                stream_states.pop(jid, None)
            finally:
                active_jobs.pop(jid, None)
                stream_queue.task_done()

    threading.Thread(target=stream_loop, daemon=True).start()

    for raw_line in sys.stdin:
        line = raw_line.strip()
        if not line:
            continue

        try:
            msg = _adapter.validate_json(line)
        except ValidationError as e:
            _log(f"protocol error: {e}")
            # Tell the app which job was affected; otherwise it waits for a reply forever.
            try:
                bad_id = json.loads(line).get("id")
            except Exception:
                bad_id = None
            if isinstance(bad_id, str) and bad_id:
                _emit(ErrorMessage(id=bad_id, message=f"worker rejected request: {e.errors()[0].get('msg', 'invalid')}"))
            continue

        if isinstance(msg, InitMessage):
            try:
                if vad_model is None:
                    from silero_vad import load_silero_vad
                    vad_model = load_silero_vad()
                    corrector = Corrector()
                if pathumma_model is None:
                    _log("loading Pathumma-parakeet-rnnt-th-0.6b...")
                    pathumma_model = _load_pathumma()
                    _log("Pathumma ready")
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

            if msg.mode == "stream":
                stream_queue.put(("chunk", msg, cancel_event))
                continue

            def run(jid=msg.id, fp=msg.file, ce=cancel_event, lg=msg.language,
                    co=msg.chunk_offset_secs or 0.0, pm=pathumma_model) -> None:
                if pm is None:
                    _emit(ErrorMessage(id=jid, message="Pathumma not loaded"))
                    return
                for out in transcribe_file(fp, jid, vad_model, pm, ce, lg, co, 0):
                    _emit(out)
                active_jobs.pop(jid, None)

            t = threading.Thread(target=run, daemon=True)
            t.start()
            active_threads.append(t)

        elif isinstance(msg, DiarizeFileMessage):
            cancel_event = threading.Event()
            active_jobs[msg.id] = cancel_event

            def run_diar(jid=msg.id, fp=msg.file, ce=cancel_event) -> None:
                for out in diarize_file(fp, jid, ce):
                    _emit(out)
                active_jobs.pop(jid, None)

            t = threading.Thread(target=run_diar, daemon=True)
            t.start()
            active_threads.append(t)

        elif isinstance(msg, FlushMessage):
            if vad_model is None:
                _log("received flush before init")
                continue
            cancel_event = threading.Event()
            active_jobs[msg.id] = cancel_event
            stream_queue.put(("flush", msg, cancel_event))

        elif isinstance(msg, CancelMessage):
            event = active_jobs.get(msg.id)
            if event:
                event.set()
            stream_states.pop(msg.id, None)

    stream_queue.join()
    for t in active_threads:
        t.join()


if __name__ == "__main__":
    main()

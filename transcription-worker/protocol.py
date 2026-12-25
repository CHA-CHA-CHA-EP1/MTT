from __future__ import annotations

from typing import Annotated, Literal, Optional, Union

from pydantic import BaseModel, Field


# ── Shared ────────────────────────────────────────────────────────────────────


class Segment(BaseModel):
    start: float
    end: float
    text: str
    suspect: bool


# ── Incoming (Rust → Python) ──────────────────────────────────────────────────


class InitMessage(BaseModel):
    type: Literal["init"]
    whisper_model: str


class TranscribeFileMessage(BaseModel):
    type: Literal["transcribe_file"]
    id: str
    file: str
    mode: Literal["offline", "stream"] = "offline"
    language: str = "th"
    chunk_offset_secs: Optional[float] = None
    engine: Literal["pathumma"] = "pathumma"


class DiarizeFileMessage(BaseModel):
    """Who speaks when in a recording's captured audio (speaker turns, no names)."""
    type: Literal["diarize_file"]
    id: str
    file: str


class CancelMessage(BaseModel):
    type: Literal["cancel"]
    id: str


class FlushMessage(BaseModel):
    """End of a live recording: transcribe any audio still held back for stitching."""
    type: Literal["flush"]
    id: str


IncomingMessage = Annotated[
    Union[InitMessage, TranscribeFileMessage, DiarizeFileMessage, CancelMessage, FlushMessage],
    Field(discriminator="type"),
]


# ── Outgoing (Python → Rust) ──────────────────────────────────────────────────


class ReadyMessage(BaseModel):
    type: Literal["ready"] = "ready"


class TotalMessage(BaseModel):
    type: Literal["total"] = "total"
    id: str
    count: int


class ChunkMessage(BaseModel):
    type: Literal["chunk"] = "chunk"
    id: str
    index: int
    base_idx: int
    segments: list[Segment]


class CorrectionMessage(BaseModel):
    type: Literal["correction"] = "correction"
    id: str
    start_idx: int
    texts: list[str]


class SpeakerTurn(BaseModel):
    start: float
    end: float
    speaker: int  # 0-based index; stable within one recording


class DiarizationMessage(BaseModel):
    type: Literal["diarization"] = "diarization"
    id: str
    turns: list[SpeakerTurn]


class DoneMessage(BaseModel):
    type: Literal["done"] = "done"
    id: str


class ChunkDoneMessage(BaseModel):
    """A live chunk has been fully processed (its Chunk message was already sent).
    Distinct from DoneMessage, which means a whole job finished."""
    type: Literal["chunk_done"] = "chunk_done"
    id: str


class FlushDoneMessage(BaseModel):
    """The tail held back for stitching has been transcribed (end of a live recording)."""
    type: Literal["flush_done"] = "flush_done"
    id: str


class ErrorMessage(BaseModel):
    type: Literal["error"] = "error"
    id: str
    message: str


class CancelledMessage(BaseModel):
    type: Literal["cancelled"] = "cancelled"
    id: str


OutgoingMessage = Union[
    ReadyMessage,
    TotalMessage,
    ChunkMessage,
    CorrectionMessage,
    DiarizationMessage,
    DoneMessage,
    ChunkDoneMessage,
    FlushDoneMessage,
    ErrorMessage,
    CancelledMessage,
]

# mtt — Technical Documentation

Architecture, data flow, development and release notes. For what the app does and how to
install it, see the [README](README.md).

**Stack:** Tauri v2 · React 19 + TypeScript (Vite, Tailwind v4, Zustand) · Rust · Swift (ScreenCaptureKit) ·
Python (NeMo, [Pathumma-parakeet-rnnt-th-0.6b](https://huggingface.co/nectec/Pathumma-parakeet-rnnt-th-0.6b), Silero VAD)

---

## 1. Architecture

```mermaid
flowchart TD
    subgraph UI["React UI"]
        direction TB
        SH["AppShell · Sidebar · Search (⌘K)"]
        TP["TranscriptPage\nPlayer · DVRPlayer · SegmentList · Notes"]
        AIP["Summary · Correction · Chat panels"]
        LS["useLiveStatus\n(reads live:status)"]
    end

    subgraph TAURI["Tauri core (Rust)"]
        direction TB
        CMD["Commands\nspaces · folders · jobs · segments · recording\nlive · settings · summary · correction · chat · notes"]
        LIVE["LiveManager / LiveCore\nowns live-transcription state"]
        DB[("SQLite (WAL)\njobs · segments + FTS5\nrecording_chunks · refine_segments")]
        STORE[("tauri-plugin-store\nsettings.json")]
        WS["Worker supervisor\nstdin/stdout JSON, auto-respawn"]
        RS["Recorder supervisor\nstdin/stdout JSON"]
    end

    subgraph REC["Swift screen-recorder (sidecar)"]
        SCK["ScreenCaptureKit SCStream"]
        SCRO["SCRecordingOutput → recording.mp4\n(video+audio, macOS 15+)"]
        AW["AVAssetWriter → chunk_N.m4a\n(system audio, 30s)"]
        MIC["AVAudioEngine → mic.caf"]
    end

    subgraph PY["Python worker (sidecar)"]
        direction TB
        MAIN["main.py\nmessage dispatcher\nFIFO stream queue"]
        FF["ffmpeg → mono 16kHz f32"]
        VAD["Silero VAD"]
        ASR["NeMo Pathumma (RNNT)"]
    end

    AI["Anthropic / OpenAI-compatible API\n(SSE streaming)"]

    UI -->|invoke| CMD
    TAURI -->|events| UI
    CMD --> LIVE
    CMD <--> DB
    CMD <--> STORE
    CMD -->|reqwest| AI
    LIVE <--> WS
    LIVE <--> DB
    CMD --> WS
    CMD --> RS
    RS -->|start/stop/screenshot| SCK
    SCK --> SCRO
    SCK --> AW
    SCK --> MIC
    AW -->|chunk_ready| RS
    RS -->|chunk_ready / recording_stopped| LIVE
    WS <-->|JSON lines| MAIN
    MAIN --> FF --> VAD --> ASR
```

**Principle:** state that must outlive a page belongs to Rust. The UI observes it and issues
commands; it never owns queues or progress. See [§3](#3-live-transcription).

### Components

| Component | Where | Role |
|---|---|---|
| React UI | `src/` | Views only. Zustand stores for segments/jobs/projects. |
| Tauri core | `src-tauri/src/` | Commands, SQLite, supervisors for both sidecars, live orchestration, AI HTTP streaming. |
| `live` module | `src-tauri/src/live.rs` | `LiveCore` (pure state machine, unit-tested) + `LiveManager` (runs its actions). |
| Screen recorder | `screen-recorder/` | Swift CLI sidecar. Records a chosen window; writes audio chunks every 30s plus a full `recording.mp4`. |
| Transcription worker | `transcription-worker/` | Python sidecar. Decoding, VAD, ASR. Dev: venv + `main.py`; release: PyInstaller binary `mtt-worker`. |

---

## 2. Data flows

### Transcribing a file

```mermaid
sequenceDiagram
    participant R as React
    participant T as Rust
    participant P as Python worker

    R->>T: create_job(filePath)
    T->>T: INSERT job (status=pending)
    T->>P: transcribe_file {id, file, mode: offline}
    P->>P: ffmpeg → audio, Silero VAD → speech groups (≤15s)
    P-->>T: total {count}
    loop each group
        P->>P: Pathumma transcribe
        P-->>T: chunk {segments}
        T->>T: append_segments (idx assigned in Rust)
        T-->>R: worker:chunk
    end
    P-->>T: done
    T->>T: job status = done
    T-->>R: worker:done
```

### Live recording, live transcription, refine

```mermaid
sequenceDiagram
    participant R as React
    participant T as Rust (LiveManager)
    participant S as Swift recorder
    participant P as Python worker

    R->>T: start_recording(window)
    T->>S: start
    loop every 30s
        S-->>T: chunk_ready {index, path}
        T->>T: store chunk, queue it if Live is on
        T->>P: transcribe_file {mode: stream, offset}
        P-->>T: chunk {segments}  (stitched, see §3)
        P-->>T: chunk_done
        T-->>R: live:segments · live:status
    end
    R->>T: stop_recording
    S-->>T: recording_stopped {recording.mp4 (+mic mixed)}
    T->>P: flush  (transcribe the held-back tail)
    P-->>T: chunk + flush_done
    T->>P: transcribe_file {id: refine:<job>, whole file}
    P-->>T: chunks → staging table
    P-->>T: done
    T->>T: swap staged segments in (keeps edited ones)
    T-->>R: refine:applied · live:status = done
```

Live transcription is optional and can be toggled at any time during a recording (`set_live_enabled`).
Without it the recording is simply left in `pending` for a manual **Transcribe**.

### AI features

Summary and chat stream over SSE (`summary:chunk`, `chat:chunk`); the transcript is read from the
DB using `corrected_text` when present. **Improve text** sends segments in batches of 20 as
`[{id, text}]`, expects `{corrections: [{id, corrected}]}` back, and only writes a segment that has
no correction yet (`corrected_text IS NULL`), so manual edits are never overwritten.

---

## 3. Live transcription

### Why Rust owns the state

The queue of chunks, the request in flight, the end-of-recording flush and the refine pass used
to live in React refs. Navigating away lost them, and they could disagree with the database. Now
`LiveCore` holds them and the UI only reads `live:status` (and calls `get_live_status` when a page
mounts), so transcription continues while the user opens another meeting or reads notes.

### State machine (`live.rs`)

`LiveCore` is pure: each input (`on_chunk_ready`, `on_recording_stopped`, `on_chunk_done`,
`on_worker_error`, `on_worker_crash`, `tick`, …) returns a list of `Action`s
(`SendChunk`, `SendFlush`, `StartRefine`, `SetJobStatus`, `Emit`, …) that `LiveManager` executes.
That is what makes it testable (`cargo test --lib live::`).

| `LiveState` | Meaning |
|---|---|
| `off` | Live not enabled for the job |
| `live` | Enabled and keeping up |
| `behind` | More than two chunks (60s) waiting |
| `finishing` | Stopped; transcribing remaining chunks and the held-back tail |
| `refining` | Re-transcribing the whole recording |
| `done` | Finished |

Behaviour worth knowing:

- **One request in flight**, chunks sent strictly in order (the worker stitches across boundaries).
- **Catch-up:** enabling Live mid-recording queues every chunk not yet sent
  (`recording_chunks.transcribed = 0`); an `index` set prevents duplicates.
- **After Stop:** waits 2s for a late final chunk, then sends `flush`, then refine, then marks the job `done`.
- **Worker not ready:** `Init` is requested as soon as Live is enabled; chunks wait for `ready`.
- **Failures:** a crash retries the in-flight chunk once; a request unanswered for 90s is abandoned
  and live is switched off after two timeouts; one bad chunk reports an error but the queue
  keeps moving. Errors never turn a running recording into an `error` job.
- **Cancel** stops live (and the refine pass) for the job.

### Chunking and stitching

- **Recorder (Swift):** audio is cut into `chunk_N.m4a` every ~30s on a video frame boundary.
  Chunks are persisted (`recording_chunks`) so an interrupted recording can be recovered.
- **Worker (Python):** a chunk is not transcribed in isolation. The worker keeps the tail of an
  utterance that was still open at the end of a chunk (`StreamState.carry`) and prepends it to
  the next one, then runs VAD over the combined audio. Only utterances followed by ≥ 0.8s of
  silence are transcribed; the open one is held back. `flush` transcribes whatever is held.
  If the app never sends `flush`, the worker flushes a job idle for 90s on its own.
- **Segment length:** at most 15s (`SEGMENT_PACK`), for live and offline alike.
- **Timestamps** use a nominal `index × 30s` offset. Real chunks are 30.0–31.0s, so the live draft
  drifts by roughly 1s per 15 minutes; the refine pass uses real file time and removes it.

### Refine pass

After a live session the whole `recording.mp4` (mic mixed in with ffmpeg `amix`) is transcribed
again under the worker job id `refine:<job>` (no Python change needed). Results go to
`refine_segments` and are swapped into `segments` in one transaction (`apply_refined_segments`):

- segments with `corrected_text` (user edits, accepted AI corrections) are kept;
- refined text overlapping one by more than 0.5s is dropped;
- `idx` is renumbered by start time;
- an empty result never replaces anything.

Failures (crash, timeout, missing file) keep the live draft and still finish the job.

### Segment indexes

`idx` is assigned in Rust (`MAX(idx)+1` per job) and the UI cursor is the row `id`
(`get_segments_after_id`). The worker's own index is ignored; it used to restart at 0 for every
live chunk, which hid every chunk after the first.

### Events

| Event | Payload | Meaning |
|---|---|---|
| `live:status` | `LiveStatus` (state, enabled, recorded/processed seconds, queued, error) | Any change |
| `live:segments` | `{id}` | New live segments were stored |
| `refine:applied` | `{id}` | Refined transcript swapped in; reload |
| `worker:chunk` / `worker:done` / `worker:error` / `worker:cancelled` | `{id, …}` | Offline transcription progress |
| `worker:ready` / `worker:crashed` | – | Worker lifecycle |
| `recorder:*` | – | Recorder lifecycle, audio levels, screenshots, chunk readiness |

---

## 4. Worker protocol

JSON lines over stdin/stdout. NeMo also logs to stdout; non-JSON lines are logged as
`parse error` by the supervisor and otherwise ignored.

**Rust → Python**

| `type` | Fields |
|---|---|
| `init` | `whisper_model` (ignored; the model is fixed) |
| `transcribe_file` | `id`, `file`, `mode` (`offline` \| `stream`), `language`, `chunk_offset_secs`, `engine` (`pathumma`) |
| `flush` | `id` |
| `cancel` | `id` |

**Python → Rust**

| `type` | Fields | Notes |
|---|---|---|
| `ready` | – | Models loaded |
| `total` | `id`, `count` | Offline only |
| `chunk` | `id`, `index`, `base_idx`, `segments[]` | `base_idx` is informational |
| `chunk_done` | `id` | A live chunk fully processed |
| `flush_done` | `id` | Held-back tail transcribed |
| `done` | `id` | Whole offline job finished |
| `error` | `id`, `message` | Also sent for rejected requests, with the job id |
| `cancelled` | `id` | |

Stream chunks and flushes run through one FIFO queue in the worker, so they are processed in
arrival order. All model calls take a lock because NeMo models are not safe to call concurrently.

---

## 5. SQLite schema (main tables)

```mermaid
erDiagram
    jobs {
        TEXT id PK
        TEXT space_id
        TEXT folder_id
        TEXT file_path
        TEXT status "recording | pending | running | done | error | cancelled"
        TEXT title
        TEXT summary
        TEXT notes
        REAL duration_secs
        INTEGER created_at
    }
    segments {
        INTEGER id PK "UI cursor"
        TEXT job_id FK
        INTEGER idx "assigned in Rust"
        REAL start
        REAL end
        TEXT text
        TEXT corrected_text "edit or AI correction"
        INTEGER suspect
    }
    recording_chunks {
        INTEGER id PK
        TEXT job_id FK
        INTEGER chunk_idx
        TEXT file_path
        INTEGER transcribed "sent to live transcription"
    }
    refine_segments {
        INTEGER id PK
        TEXT job_id
        REAL start
        REAL end
        TEXT text
    }
    jobs ||--o{ segments : has
    jobs ||--o{ recording_chunks : has
    jobs ||--o{ refine_segments : "staging"
```

`segments` is mirrored into an FTS5 table by triggers (full-text search, `⌘K`). Columns added after
the first release are applied with `ALTER TABLE … ` migrations at startup (errors ignored when
the column exists).

---

## 6. Development

### Prerequisites
macOS 13+ on Apple Silicon, Rust, Node.js + pnpm, Xcode command line tools (Swift),
Python 3.12, `ffmpeg`.

```bash
brew install ffmpeg
xcode-select --install
```

### Run

```bash
make install   # Python venv + dependencies + builds the screen-recorder
pnpm install
make dev       # builds + signs screen-recorder, then launches tauri dev
```

The first transcription downloads the model (~2.4 GB) into `~/.cache/huggingface`.

### Tests

```bash
cd src-tauri && cargo test --lib          # state machine, DB queries, worker supervisor
pnpm exec tsc --noEmit                    # type check
```

Known failing tests (pre-existing): four DB tests whose in-memory schema lacks the
`duration_secs` column (added via `ALTER`), and two supervisor tests that need the fake worker.

`tests/e2e/` holds standalone Playwright checks for the notes editor (see its README).

### Useful for debugging live transcription

- Recorded chunks and the final file: `~/Library/Application Support/com.mtt.app/recordings/<job-id>/`
- Database: `~/Library/Application Support/com.mtt.app/mtt.db`
- Worker only, without the app: pipe JSON lines into `transcription-worker/main.py`
  (`MTT_STREAM_IDLE_FLUSH_SECS` shortens the idle auto-flush).

---

## 7. Release build

```bash
make build-release
# → src-tauri/target/release/bundle/dmg/
```

Bundles the Python worker with PyInstaller (no external Python needed) plus the screen-recorder
sidecar, and re-packages the DMG.

Packaging problems are quickest to iterate on with just the worker:

```bash
make build-worker   # PyInstaller only → src-tauri/binaries/mtt-worker-aarch64-apple-darwin
make smoke-worker   # starts it, sends `init`, waits for `ready` (loads VAD + model, ~1-2 min)
```

`smoke-worker` prints `OK: ready after Ns` or the worker's error. A frozen NeMo worker needs
`--collect-all` for packages that read data files at import (for example
`lightning_fabric/version.info`); a missing one shows up as `Init failed: [Errno 2] No such
file or directory: '…/_MEI…/<package>/<file>'`. Add the package to `build-worker` and rebuild.

> **Cold start:** the worker is a `--onefile` binary, so every launch unpacks about 1 GB into a
> temp folder, and macOS (XProtect) scans those files each time. Expect the worker to take a
> while before it can answer `init`; `smoke-worker` reports the total. If that is too slow,
> switch to `--onedir` (it needs the sidecar bundling changed).

End users need `ffmpeg` installed and an internet connection for the first model download.

---

## 8. Known limitations and issues

- Segments are phrase-level (≤ 15s); there are no per-word timestamps.
- Export is limited to copying the transcript or SRT to the clipboard.
- The live draft does not include the microphone (it is mixed into the final file); the refine pass adds it.
- Live draft timestamps drift slightly (see [Chunking](#chunking-and-stitching)); refine corrects them.
- Settings still lists Whisper/Qwen model choices, but the worker is Pathumma-only so the choice has no effect.
- Recording video needs macOS 15+ (`SCRecordingOutput`); on macOS 13/14 only audio is recorded.
- If the app is force-killed while recording, the recorder exits without finalising `recording.mp4`;
  the closed audio chunks remain and are used for recovery on the next launch.

### macOS 15: VideoToolbox encoder fails in a subprocess

`AVAssetWriter.append()` fails immediately with `AVFoundationErrorDomain -11800` wrapping
`kVTVideoEncoderMalfunctionErr (-16122)`, for video and audio alike. On macOS 15 the hardware
HEVC/H.264 encoder fails asynchronously right after `startWriting()` when the writer runs in a
CLI subprocess that only holds the screen-capture entitlement. Changing codec, pixel format,
dimensions or compression properties does not help.

**Current design:** the `AVAssetWriter` has no video input, so no VideoToolbox session is created;
AAC audio chunks work fine. Full video comes from `SCRecordingOutput`, which Apple encodes
internally:

```
SCStream
  ├── SCRecordingOutput → recording.mp4          (video + audio, macOS 15+)
  ├── AudioHandler → AVAssetWriter → chunk_N.m4a  (audio-only, chunk_ready events)
  └── (optional) AVAudioEngine → mic.caf          (mixed into the final file)
```

On macOS 13/14 the audio chunks are concatenated with ffmpeg instead.

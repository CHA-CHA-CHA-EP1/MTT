//! Live transcription orchestration.
//!
//! Rust owns the whole lifecycle: which recorded chunks still need transcribing, the
//! one request in flight, the final flush, retries and timeouts. The UI only observes
//! (`live:status` events, `get_live_status`) and toggles (`set_live_enabled`), so work
//! continues no matter which page is open, and a page reopened mid-recording just
//! re-reads the state.
//!
//! The logic lives in [`LiveCore`], a pure state machine that returns [`Action`]s;
//! [`LiveManager`] executes them (worker I/O, DB, events). That keeps it unit-testable.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::db::{queries, DbPool};
use crate::error::AppError;
use crate::worker::protocol::{IncomingMessage, OutgoingMessage};
use crate::worker::Worker;

/// Length of each recorded audio chunk. Chunk N starts at N * CHUNK_SECS.
pub const CHUNK_SECS: u32 = 30;

/// More than this much recorded-but-not-yet-processed audio means we are falling behind.
const BEHIND_SECS: f64 = 2.0 * CHUNK_SECS as f64;
/// A request the worker has not answered for this long is considered lost.
const WATCHDOG_MS: u64 = 90_000;
/// After Stop, wait this long for a late final chunk before flushing / finishing.
const FINISH_GRACE_MS: u64 = 2_000;
/// Consecutive timeouts after which live is switched off for the job.
const MAX_TIMEOUTS: u8 = 2;
/// A refine pass is expected to run well above real time; give it half the recording's
/// length plus this slack before giving up (the live draft stays in place either way).
const REFINE_SLACK_MS: u64 = 5 * 60_000;
/// Prefix of the synthetic worker job id used for a refine pass.
pub const REFINE_PREFIX: &str = "refine:";
/// Synthetic worker job id for transcribing the microphone track of a job.
pub const MIC_PREFIX: &str = "mic:";
/// Synthetic worker job id for diarizing the captured audio of a job.
pub const DIAR_PREFIX: &str = "diar:";

/// The worker request that works out who speaks when in a job's captured audio.
pub fn diarize_request(job_id: &str, file_path: &str) -> IncomingMessage {
    IncomingMessage::DiarizeFile {
        id: format!("{DIAR_PREFIX}{job_id}"),
        file: crate::media::transcribe_source(file_path),
    }
}

/// The worker request that transcribes the separately recorded microphone of a job, timestamps
/// already shifted to the recording's timeline. None when the job has no mic track.
pub fn mic_transcribe_request(job_id: &str, file_path: &str, language: &str) -> Option<IncomingMessage> {
    let (mic, offset) = crate::media::mic_track(file_path)?;
    Some(IncomingMessage::TranscribeFile {
        id: format!("{MIC_PREFIX}{job_id}"),
        file: mic,
        mode: "offline".into(),
        language: language.to_string(),
        chunk_offset_secs: Some(offset),
        engine: "pathumma".into(),
    })
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub index: u32,
    pub path: String,
    pub offset: f64,
}

impl Chunk {
    pub fn new(index: u32, path: String) -> Self {
        Self { index, path, offset: (index * CHUNK_SECS) as f64 }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveState {
    /// Live transcription is not enabled for this job.
    Off,
    /// Enabled and keeping up.
    Live,
    /// Enabled, but more than a couple of chunks are waiting.
    Behind,
    /// Recording stopped; transcribing the remaining chunks and the held-back tail.
    Finishing,
    /// Re-transcribing the whole recording to replace the live draft.
    Refining,
    /// Everything transcribed.
    Done,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LiveStatus {
    pub job_id: String,
    pub state: LiveState,
    pub enabled: bool,
    /// Audio recorded so far (end of the last finished chunk).
    pub recorded_secs: f64,
    /// Audio handed to and completed by the transcriber.
    pub processed_secs: f64,
    /// Chunks waiting plus the one in flight.
    pub queued: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    SendInit,
    SendChunk { job_id: String, chunk: Chunk, language: String },
    SendFlush { job_id: String },
    SetJobStatus { job_id: String, status: &'static str },
    /// Re-transcribe the finished recording; results are staged, then swapped in.
    StartRefine { job_id: String, language: String },
    /// Throw away a refine pass that will not complete (and stop the worker on it).
    DiscardRefine { job_id: String },
    Emit(LiveStatus),
}

#[derive(Debug, Clone)]
enum Kind {
    Chunk(Chunk),
    Flush,
}

#[derive(Debug, Clone)]
struct InFlight {
    kind: Kind,
    since: u64,
}

#[derive(Debug)]
struct JobLive {
    enabled: bool,
    stopped_at: Option<u64>,
    language: String,
    queue: VecDeque<Chunk>,
    /// Indexes queued or already sent (dedupe between catch-up and live events).
    seen: HashSet<u32>,
    in_flight: Option<InFlight>,
    /// A chunk was sent since the last flush, so the worker may be holding a tail.
    needs_flush: bool,
    finished: bool,
    refining: bool,
    refine_since: u64,
    /// A refine pass already ran (or was skipped) for this job.
    refined: bool,
    recorded_secs: f64,
    processed_secs: f64,
    error: Option<String>,
    retries: u8,
    timeouts: u8,
}

impl JobLive {
    fn new() -> Self {
        Self {
            enabled: false,
            stopped_at: None,
            language: "th".into(),
            queue: VecDeque::new(),
            seen: HashSet::new(),
            in_flight: None,
            needs_flush: false,
            finished: false,
            refining: false,
            refine_since: 0,
            refined: false,
            recorded_secs: 0.0,
            processed_secs: 0.0,
            error: None,
            retries: 0,
            timeouts: 0,
        }
    }

    fn note_recorded(&mut self, c: &Chunk) {
        self.recorded_secs = self.recorded_secs.max(c.offset + CHUNK_SECS as f64);
    }

    fn enqueue(&mut self, c: Chunk) -> bool {
        if !self.seen.insert(c.index) {
            return false;
        }
        self.queue.push_back(c);
        // The worker stitches across chunk boundaries, so order must be by time.
        self.queue.make_contiguous().sort_by_key(|c| c.index);
        true
    }

    fn drop_queue(&mut self) {
        for c in self.queue.drain(..) {
            self.seen.remove(&c.index);
        }
    }

    fn status(&self, job_id: &str) -> LiveStatus {
        let state = if self.finished {
            LiveState::Done
        } else if self.refining {
            LiveState::Refining
        } else if self.stopped_at.is_some() && self.enabled {
            LiveState::Finishing
        } else if !self.enabled {
            LiveState::Off
        } else if self.recorded_secs - self.processed_secs > BEHIND_SECS {
            LiveState::Behind
        } else {
            LiveState::Live
        };
        let in_flight_chunk = matches!(self.in_flight, Some(InFlight { kind: Kind::Chunk(_), .. }));
        LiveStatus {
            job_id: job_id.to_string(),
            state,
            enabled: self.enabled,
            recorded_secs: self.recorded_secs,
            processed_secs: self.processed_secs,
            queued: self.queue.len() + usize::from(in_flight_chunk),
            error: self.error.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub struct LiveCore {
    jobs: HashMap<String, JobLive>,
    worker_ready: bool,
    init_requested: bool,
    /// Re-transcribe the whole recording after a live session to replace the draft.
    pub refine: bool,
}

impl LiveCore {
    pub fn new() -> Self {
        Self { refine: true, ..Self::default() }
    }

    pub fn status(&self, job_id: &str) -> LiveStatus {
        match self.jobs.get(job_id) {
            Some(j) => j.status(job_id),
            None => JobLive::new().status(job_id),
        }
    }

    /// True once live has touched the job in this session (its worker output belongs to us).
    pub fn is_live_job(&self, job_id: &str) -> bool {
        self.jobs.contains_key(job_id)
    }

    fn pump(
        worker_ready: bool,
        init_requested: &mut bool,
        refine: bool,
        job_id: &str,
        j: &mut JobLive,
        now: u64,
        out: &mut Vec<Action>,
    ) {
        if !j.enabled || j.in_flight.is_some() || j.finished || j.refining {
            return;
        }
        let settled = j.stopped_at.is_some_and(|t| now >= t + FINISH_GRACE_MS);
        let refine_wanted = refine && !j.refined && j.processed_secs > 0.0;
        // Only wait for the worker when there is something to ask of it; finishing a job
        // (e.g. after a refine pass was abandoned because the worker died) needs no worker.
        let needs_worker = !j.queue.is_empty() || (settled && (j.needs_flush || refine_wanted));
        if !worker_ready {
            // Start loading the model as soon as live is on, so the first chunk isn't delayed.
            if !*init_requested {
                *init_requested = true;
                out.push(Action::SendInit);
            }
            if needs_worker {
                return;
            }
        }
        if let Some(c) = j.queue.pop_front() {
            j.in_flight = Some(InFlight { kind: Kind::Chunk(c.clone()), since: now });
            j.needs_flush = true;
            out.push(Action::SendChunk { job_id: job_id.to_string(), chunk: c, language: j.language.clone() });
            return;
        }
        if !settled {
            return;
        }
        if j.needs_flush {
            j.needs_flush = false;
            j.in_flight = Some(InFlight { kind: Kind::Flush, since: now });
            out.push(Action::SendFlush { job_id: job_id.to_string() });
            return;
        }
        // Something was transcribed live, so a full-context pass can improve on the draft.
        if refine_wanted {
            j.refining = true;
            j.refine_since = now;
            out.push(Action::StartRefine { job_id: job_id.to_string(), language: j.language.clone() });
            return;
        }
        j.finished = true;
        out.push(Action::SetJobStatus { job_id: job_id.to_string(), status: "done" });
    }

    /// Run `f` on a job, then pump it and append a status event.
    fn with_job<F>(&mut self, job_id: &str, now: u64, f: F) -> Vec<Action>
    where
        F: FnOnce(&mut JobLive, &mut Vec<Action>),
    {
        let mut out = Vec::new();
        let ready = self.worker_ready;
        let refine = self.refine;
        let j = self.jobs.entry(job_id.to_string()).or_insert_with(JobLive::new);
        f(j, &mut out);
        Self::pump(ready, &mut self.init_requested, refine, job_id, j, now, &mut out);
        out.push(Action::Emit(j.status(job_id)));
        out
    }

    pub fn set_enabled(&mut self, job_id: &str, enabled: bool, language: &str, backlog: Vec<Chunk>, now: u64) -> Vec<Action> {
        let language = language.to_string();
        self.with_job(job_id, now, move |j, _| {
            j.language = language;
            if enabled {
                j.enabled = true;
                j.error = None;
                j.timeouts = 0;
                for c in backlog {
                    j.note_recorded(&c);
                    j.enqueue(c);
                }
            } else {
                j.enabled = false;
                j.drop_queue();
            }
        })
    }

    pub fn on_chunk_ready(&mut self, job_id: &str, chunk: Chunk, now: u64) -> Vec<Action> {
        let jid = job_id.to_string();
        self.with_job(job_id, now, move |j, out| {
            j.note_recorded(&chunk);
            if j.enabled && j.enqueue(chunk) && j.finished {
                // A late final chunk after we already finished: reopen the job.
                j.finished = false;
                out.push(Action::SetJobStatus { job_id: jid, status: "running" });
            }
        })
    }

    pub fn on_recording_stopped(&mut self, job_id: &str, now: u64) -> Vec<Action> {
        let jid = job_id.to_string();
        self.with_job(job_id, now, move |j, out| {
            j.stopped_at = Some(now);
            if j.enabled {
                out.push(Action::SetJobStatus { job_id: jid, status: "running" });
            }
        })
    }

    pub fn on_chunk_done(&mut self, job_id: &str, now: u64) -> Vec<Action> {
        if !matches!(self.jobs.get(job_id).and_then(|j| j.in_flight.as_ref()).map(|f| &f.kind), Some(Kind::Chunk(_))) {
            return vec![]; // stale or unknown
        }
        self.with_job(job_id, now, |j, _| {
            if let Some(InFlight { kind: Kind::Chunk(c), .. }) = j.in_flight.take() {
                j.processed_secs = j.processed_secs.max(c.offset + CHUNK_SECS as f64);
            }
            j.error = None;
            j.timeouts = 0;
            j.retries = 0;
        })
    }

    pub fn on_flush_done(&mut self, job_id: &str, now: u64) -> Vec<Action> {
        if !matches!(self.jobs.get(job_id).and_then(|j| j.in_flight.as_ref()).map(|f| &f.kind), Some(Kind::Flush)) {
            return vec![];
        }
        self.with_job(job_id, now, |j, _| {
            j.in_flight = None;
        })
    }

    /// Returns `(actions, handled)`. Not handled means the error belongs to something
    /// else (e.g. an offline transcription) and the caller should treat it normally.
    pub fn on_worker_error(&mut self, job_id: &str, message: &str, now: u64) -> (Vec<Action>, bool) {
        let owns = self.jobs.get(job_id).is_some_and(|j| j.in_flight.is_some() || !j.finished);
        if !owns {
            return (vec![], false);
        }
        let message = message.to_string();
        let out = self.with_job(job_id, now, move |j, _| {
            j.in_flight = None;
            j.error = Some(message);
        });
        (out, true)
    }

    /// The refine pass ended. `error` is set when it failed; the live draft is kept then.
    pub fn on_refine_finished(&mut self, job_id: &str, error: Option<String>, now: u64) -> Vec<Action> {
        if !self.jobs.get(job_id).is_some_and(|j| j.refining) {
            return vec![]; // stale
        }
        self.with_job(job_id, now, move |j, _| {
            j.refining = false;
            j.refined = true;
            if error.is_some() {
                j.error = error;
            }
        })
    }

    /// The user cancelled the job while the worker was on it: stop live for the job
    /// (no more chunks, no final flush). The caller still records the job as cancelled.
    pub fn on_worker_cancelled(&mut self, job_id: &str, now: u64) -> Vec<Action> {
        if !self.jobs.contains_key(job_id) {
            return vec![];
        }
        self.with_job(job_id, now, |j, _| {
            j.in_flight = None;
            j.enabled = false;
            j.needs_flush = false;
            j.drop_queue();
        })
    }

    pub fn on_worker_ready(&mut self, now: u64) -> Vec<Action> {
        self.worker_ready = true;
        self.init_requested = false;
        self.pump_all(now)
    }

    /// The worker process died: its carry-over buffer is gone and the request in flight
    /// will never be answered. Retry a chunk once, drop a lost flush.
    pub fn on_worker_crash(&mut self, now: u64) -> Vec<Action> {
        self.worker_ready = false;
        self.init_requested = false;
        let ids: Vec<String> = self.jobs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            if self.jobs[&id].refining {
                // The refine pass died with the worker. Keep the live draft.
                out.push(Action::DiscardRefine { job_id: id.clone() });
                out.extend(self.on_refine_finished(&id, Some("Refinement was interrupted; kept the live transcript".into()), now));
                continue;
            }
            out.extend(self.with_job(&id, now, |j, _| match j.in_flight.take() {
                Some(InFlight { kind: Kind::Chunk(c), .. }) => {
                    if j.retries < 1 {
                        j.retries += 1;
                        j.queue.push_front(c);
                    } else {
                        j.error = Some("Transcription worker restarted; a chunk was skipped".into());
                    }
                }
                Some(InFlight { kind: Kind::Flush, .. }) => {
                    j.error = Some("Transcription worker restarted before the final part was transcribed".into());
                }
                None => {}
            }));
        }
        out
    }

    /// A send to the worker failed (not running / not ready): put the chunk back.
    pub fn on_send_failed(&mut self, job_id: &str, now: u64) -> Vec<Action> {
        self.worker_ready = false;
        self.init_requested = false;
        self.with_job(job_id, now, |j, _| match j.in_flight.take() {
            Some(InFlight { kind: Kind::Chunk(c), .. }) => j.queue.push_front(c),
            Some(InFlight { kind: Kind::Flush, .. }) => j.needs_flush = true,
            None => {}
        })
    }

    pub fn on_init_failed(&mut self) {
        self.init_requested = false;
    }

    fn pump_all(&mut self, now: u64) -> Vec<Action> {
        let ids: Vec<String> = self.jobs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            out.extend(self.with_job(&id, now, |_, _| {}));
        }
        out
    }

    /// Periodic housekeeping: watchdog, grace period after Stop, init retry.
    pub fn tick(&mut self, now: u64) -> Vec<Action> {
        let ids: Vec<String> = self.jobs.keys().cloned().collect();
        let mut out = Vec::new();
        for id in ids {
            let j = &self.jobs[&id];
            if j.refining {
                let limit = REFINE_SLACK_MS + (j.recorded_secs * 500.0) as u64;
                if now.saturating_sub(j.refine_since) >= limit {
                    out.push(Action::DiscardRefine { job_id: id.clone() });
                    out.extend(self.on_refine_finished(&id, Some("Refinement took too long; kept the live transcript".into()), now));
                    continue;
                }
            }
            let before = self.jobs[&id].status(&id);
            let before_pending = self.jobs[&id].in_flight.is_some();
            let mut acts = self.with_job(&id, now, |j, _| {
                let timed_out = j.in_flight.as_ref().is_some_and(|f| now.saturating_sub(f.since) >= WATCHDOG_MS);
                if timed_out {
                    j.in_flight = None;
                    j.timeouts += 1;
                    j.error = Some("Transcription worker stopped responding".into());
                    if j.timeouts >= MAX_TIMEOUTS {
                        j.enabled = false;
                        j.drop_queue();
                    }
                }
            });
            // `with_job` always appends a status; only keep it if something changed.
            let after = self.jobs[&id].status(&id);
            let changed = after != before || before_pending != self.jobs[&id].in_flight.is_some();
            if !changed {
                acts.retain(|a| !matches!(a, Action::Emit(_)));
            }
            out.extend(acts);
        }
        out
    }
}

// ── Manager: executes the core's actions ──────────────────────────────────────

pub struct LiveManager {
    core: Mutex<LiveCore>,
    app: AppHandle,
    db: DbPool,
    worker: OnceLock<Arc<Worker>>,
    started: Instant,
}

impl LiveManager {
    pub fn new(app: AppHandle, db: DbPool) -> Arc<Self> {
        Arc::new(Self {
            core: Mutex::new(LiveCore::new()),
            app,
            db,
            worker: OnceLock::new(),
            started: Instant::now(),
        })
    }

    pub fn attach_worker(&self, worker: Arc<Worker>) {
        self.worker.set(worker).ok();
    }

    /// Housekeeping thread: watchdog, post-Stop grace period, init retry.
    pub fn spawn_ticker(self: &Arc<Self>) {
        let me = Arc::clone(self);
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_secs(1));
            let actions = me.core.lock().unwrap().tick(me.now());
            me.run(actions);
        });
    }

    fn now(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn with_core<F: FnOnce(&mut LiveCore, u64) -> Vec<Action>>(&self, f: F) {
        let actions = {
            let mut core = self.core.lock().unwrap();
            f(&mut core, self.now())
        };
        self.run(actions);
    }

    pub fn status(&self, job_id: &str) -> LiveStatus {
        self.core.lock().unwrap().status(job_id)
    }

    pub fn is_live_job(&self, job_id: &str) -> bool {
        self.core.lock().unwrap().is_live_job(job_id)
    }

    pub fn set_enabled(&self, job_id: &str, enabled: bool, language: &str) -> Result<(), AppError> {
        let backlog = if enabled {
            let conn = self.db.get()?;
            queries::get_undispatched_chunks(&conn, job_id)?
                .into_iter()
                .map(|(i, p)| Chunk::new(i, p))
                .collect()
        } else {
            vec![]
        };
        self.with_core(|c, now| c.set_enabled(job_id, enabled, language, backlog, now));
        Ok(())
    }

    pub fn on_chunk_ready(&self, job_id: &str, index: u32, path: &str) {
        self.with_core(|c, now| c.on_chunk_ready(job_id, Chunk::new(index, path.to_string()), now));
    }

    pub fn on_recording_stopped(&self, job_id: &str) {
        self.with_core(|c, now| c.on_recording_stopped(job_id, now));
    }

    pub fn on_worker_crash(&self) {
        self.with_core(|c, now| c.on_worker_crash(now));
    }

    /// Feed a worker message. Returns true if it was consumed (the caller must not also
    /// treat it as a regular job message).
    pub fn on_worker_message(&self, msg: &OutgoingMessage) -> bool {
        // Speaker turns of the captured audio: labels the segments (s1, s2, …).
        let diar_job = match msg {
            OutgoingMessage::Diarization { id, .. }
            | OutgoingMessage::Done { id }
            | OutgoingMessage::Error { id, .. }
            | OutgoingMessage::Cancelled { id } => id.strip_prefix(DIAR_PREFIX),
            _ => None,
        };
        if let Some(job_id) = diar_job {
            self.on_diar_message(job_id, msg);
            return true;
        }
        // Microphone transcription: stored as speaker "me" next to the captured audio.
        let mic_job = match msg {
            OutgoingMessage::Total { id, .. }
            | OutgoingMessage::Chunk { id, .. }
            | OutgoingMessage::Done { id }
            | OutgoingMessage::Error { id, .. }
            | OutgoingMessage::Cancelled { id } => id.strip_prefix(MIC_PREFIX),
            _ => None,
        };
        if let Some(job_id) = mic_job {
            self.on_mic_message(job_id, msg);
            return true;
        }
        // Messages of a refine pass carry a synthetic job id.
        let refine_job = match msg {
            OutgoingMessage::Total { id, .. }
            | OutgoingMessage::Chunk { id, .. }
            | OutgoingMessage::Done { id }
            | OutgoingMessage::Error { id, .. }
            | OutgoingMessage::Cancelled { id } => id.strip_prefix(REFINE_PREFIX),
            _ => None,
        };
        if let Some(job_id) = refine_job {
            self.on_refine_message(job_id, msg);
            return true;
        }
        match msg {
            OutgoingMessage::Ready => {
                self.with_core(|c, now| c.on_worker_ready(now));
                false // the UI still wants worker:ready
            }
            OutgoingMessage::ChunkDone { id } => {
                self.with_core(|c, now| c.on_chunk_done(id, now));
                true
            }
            OutgoingMessage::FlushDone { id } => {
                self.with_core(|c, now| c.on_flush_done(id, now));
                true
            }
            OutgoingMessage::Cancelled { id } => {
                self.with_core(|c, now| c.on_worker_cancelled(id, now));
                false // still recorded as a cancelled job + announced to the UI
            }
            OutgoingMessage::Error { id, message } => {
                let mut handled = false;
                self.with_core(|c, now| {
                    let (acts, h) = c.on_worker_error(id, message, now);
                    handled = h;
                    acts
                });
                handled
            }
            _ => false,
        }
    }

    fn on_diar_message(&self, job_id: &str, msg: &OutgoingMessage) {
        match msg {
            OutgoingMessage::Diarization { turns, .. } => {
                let rows: Vec<(f64, f64, i64)> = turns.iter().map(|t| (t.start, t.end, t.speaker)).collect();
                let labelled = self.db.get().ok().and_then(|c| {
                    queries::replace_speaker_turns(&c, job_id, &rows).ok()?;
                    queries::apply_speaker_labels(&c, job_id).ok()
                });
                eprintln!("[diar] job={job_id} turns={} labelled_segments={}", rows.len(), labelled.unwrap_or(0));
                self.app.emit("refine:applied", serde_json::json!({ "id": job_id })).ok();
            }
            OutgoingMessage::Error { message, .. } => {
                // Not fatal: the transcript simply has no speaker labels.
                eprintln!("[diar] failed job={job_id}: {message}");
            }
            _ => {}
        }
    }

    fn on_mic_message(&self, job_id: &str, msg: &OutgoingMessage) {
        match msg {
            OutgoingMessage::Chunk { segments, .. } => {
                let rows: Vec<queries::Segment> = segments
                    .iter()
                    .filter(|s| !s.text.trim().is_empty())
                    .map(|s| queries::Segment {
                        id: 0,
                        job_id: job_id.to_string(),
                        idx: 0,
                        start: s.start,
                        end: s.end,
                        text: s.text.clone(),
                        corrected_text: None,
                        suspect: s.suspect,
                        speaker: Some("me".into()),
                    })
                    .collect();
                if let Ok(conn) = self.db.get() {
                    queries::append_segments(&conn, &rows).ok();
                }
            }
            OutgoingMessage::Done { .. } | OutgoingMessage::Error { .. } | OutgoingMessage::Cancelled { .. } => {
                if let OutgoingMessage::Error { message, .. } = msg {
                    eprintln!("[mic] transcription failed job={job_id}: {message}");
                }
                let dropped = self
                    .db
                    .get()
                    .ok()
                    .and_then(|c| queries::finalize_mic_segments(&c, job_id).ok())
                    .unwrap_or(0);
                eprintln!("[mic] transcript ready job={job_id} (dropped {dropped} echo segments)");
                self.app.emit("refine:applied", serde_json::json!({ "id": job_id })).ok();
            }
            _ => {}
        }
    }

    fn finish_refine(&self, job_id: &str, error: Option<String>) {
        self.with_core(|c, now| c.on_refine_finished(job_id, error, now));
    }

    fn on_refine_message(&self, job_id: &str, msg: &OutgoingMessage) {
        match msg {
            OutgoingMessage::Chunk { segments, .. } => {
                let rows: Vec<(f64, f64, String, bool)> = segments
                    .iter()
                    .map(|s| (s.start, s.end, s.text.clone(), s.suspect))
                    .collect();
                if let Ok(conn) = self.db.get() {
                    queries::insert_refine_segments(&conn, job_id, &rows).ok();
                }
            }
            OutgoingMessage::Done { .. } => {
                let applied = self.db.get().map_err(|e| e.to_string()).and_then(|conn| {
                    queries::apply_refined_segments(&conn, job_id).map_err(|e| e.to_string())
                });
                match applied {
                    Ok((kept, inserted)) => {
                        eprintln!("[live] refine applied job={job_id} kept_edits={kept} segments={inserted}");
                        // The refined transcript is new rows: put the speaker labels back on them.
                        if let Ok(conn) = self.db.get() {
                            queries::apply_speaker_labels(&conn, job_id).ok();
                        }
                        self.app.emit("refine:applied", serde_json::json!({ "id": job_id })).ok();
                        self.finish_refine(job_id, None);
                    }
                    Err(e) => {
                        eprintln!("[live] refine apply failed job={job_id}: {e}");
                        self.clear_staging(job_id);
                        self.finish_refine(job_id, Some(format!("Could not apply refinement: {e}")));
                    }
                }
            }
            OutgoingMessage::Error { message, .. } => {
                eprintln!("[live] refine failed job={job_id}: {message}");
                self.clear_staging(job_id);
                self.finish_refine(job_id, Some(format!("Refinement failed: {message}")));
            }
            OutgoingMessage::Cancelled { .. } => {
                self.clear_staging(job_id);
                self.finish_refine(job_id, None); // the user's choice, not an error
            }
            _ => {}
        }
    }

    fn clear_staging(&self, job_id: &str) {
        if let Ok(conn) = self.db.get() {
            queries::clear_refine_segments(&conn, job_id).ok();
        }
    }

    fn run(&self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::SendInit => {
                    let ok = self
                        .worker
                        .get()
                        .map(|w| w.send(&IncomingMessage::Init { whisper_model: "pathumma".into() }).is_ok())
                        .unwrap_or(false);
                    if !ok {
                        self.core.lock().unwrap().on_init_failed();
                    }
                }
                Action::SendChunk { job_id, chunk, language } => {
                    if let Ok(conn) = self.db.get() {
                        queries::mark_chunk_dispatched(&conn, &job_id, &chunk.path).ok();
                    }
                    let ok = self
                        .worker
                        .get()
                        .map(|w| {
                            w.send(&IncomingMessage::TranscribeFile {
                                id: job_id.clone(),
                                file: chunk.path.clone(),
                                mode: "stream".into(),
                                language,
                                chunk_offset_secs: Some(chunk.offset),
                                engine: "pathumma".into(),
                            })
                            .is_ok()
                        })
                        .unwrap_or(false);
                    if !ok {
                        // Not dispatched after all: unflag so a later catch-up sees it, and retry.
                        eprintln!("[live] send failed job={job_id} chunk={}, will retry", chunk.index);
                        self.with_core(|c, now| c.on_send_failed(&job_id, now));
                    }
                }
                Action::SendFlush { job_id } => {
                    let ok = self
                        .worker
                        .get()
                        .map(|w| w.send(&IncomingMessage::Flush { id: job_id.clone() }).is_ok())
                        .unwrap_or(false);
                    if !ok {
                        eprintln!("[live] flush send failed job={job_id}, will retry");
                        self.with_core(|c, now| c.on_send_failed(&job_id, now));
                    }
                }
                Action::StartRefine { job_id, language } => {
                    let file = self
                        .db
                        .get()
                        .ok()
                        .and_then(|c| queries::get_job(&c, &job_id).ok().flatten())
                        .map(|j| j.file_path)
                        .unwrap_or_default();
                    let file = if file.is_empty() { file } else { crate::media::transcribe_source(&file) };
                    if file.is_empty() {
                        self.finish_refine(&job_id, Some("Recording file not found; kept the live transcript".into()));
                        continue;
                    }
                    self.clear_staging(&job_id);
                    if let Ok(conn) = self.db.get() {
                        queries::delete_speaker_turns(&conn, &job_id).ok();
                    }
                    if let Some(w) = self.worker.get() {
                        w.send(&diarize_request(&job_id, &file)).ok();
                    }
                    if let Some(req) = mic_transcribe_request(&job_id, &file, &language) {
                        if let Ok(conn) = self.db.get() {
                            queries::delete_mic_segments(&conn, &job_id).ok();
                        }
                        if let Some(w) = self.worker.get() {
                            w.send(&req).ok();
                        }
                    }
                    let ok = self
                        .worker
                        .get()
                        .map(|w| {
                            w.send(&IncomingMessage::TranscribeFile {
                                id: format!("{REFINE_PREFIX}{job_id}"),
                                file,
                                mode: "offline".into(),
                                language,
                                chunk_offset_secs: None,
                                engine: "pathumma".into(),
                            })
                            .is_ok()
                        })
                        .unwrap_or(false);
                    if !ok {
                        self.finish_refine(&job_id, Some("Worker not available; kept the live transcript".into()));
                    }
                }
                Action::DiscardRefine { job_id } => {
                    self.clear_staging(&job_id);
                    if let Some(w) = self.worker.get() {
                        w.send(&IncomingMessage::Cancel { id: format!("{REFINE_PREFIX}{job_id}") }).ok();
                    }
                }
                Action::SetJobStatus { job_id, status } => {
                    if let Ok(conn) = self.db.get() {
                        queries::update_job_status(&conn, &job_id, status).ok();
                    }
                }
                Action::Emit(status) => {
                    self.app.emit("live:status", &status).ok();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ch(i: u32) -> Chunk {
        Chunk::new(i, format!("/r/chunk_{i}.m4a"))
    }

    fn sent_chunks(acts: &[Action]) -> Vec<u32> {
        acts.iter()
            .filter_map(|a| match a {
                Action::SendChunk { chunk, .. } => Some(chunk.index),
                _ => None,
            })
            .collect()
    }

    fn has(acts: &[Action], want: &Action) -> bool {
        acts.contains(want)
    }

    fn last_status(acts: &[Action]) -> LiveStatus {
        acts.iter()
            .rev()
            .find_map(|a| if let Action::Emit(s) = a { Some(s.clone()) } else { None })
            .expect("status emitted")
    }

    /// Core for the live-phase tests (refine has its own tests, see `refine_core`).
    fn ready_core() -> LiveCore {
        let mut c = LiveCore::new();
        c.refine = false;
        c.on_worker_ready(0);
        c
    }

    #[test]
    fn sends_one_chunk_at_a_time_in_order() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        assert_eq!(sent_chunks(&c.on_chunk_ready("j", ch(0), 10)), vec![0]);
        // 1 and 2 arrive while 0 is in flight: queued, not sent.
        assert!(sent_chunks(&c.on_chunk_ready("j", ch(2), 20)).is_empty());
        assert!(sent_chunks(&c.on_chunk_ready("j", ch(1), 30)).is_empty());
        // Done with 0 -> next by index (1), then 2.
        assert_eq!(sent_chunks(&c.on_chunk_done("j", 40)), vec![1]);
        assert_eq!(sent_chunks(&c.on_chunk_done("j", 50)), vec![2]);
    }

    #[test]
    fn enabling_late_catches_up_backlog_without_duplicates() {
        let mut c = ready_core();
        c.on_chunk_ready("j", ch(0), 0); // disabled: only counted
        let acts = c.set_enabled("j", true, "th", vec![ch(0), ch(1)], 5);
        assert_eq!(sent_chunks(&acts), vec![0]);
        // The live event for chunk 1 races with the backlog that already holds it.
        assert!(sent_chunks(&c.on_chunk_ready("j", ch(1), 6)).is_empty());
        assert_eq!(sent_chunks(&c.on_chunk_done("j", 7)), vec![1]);
        assert!(sent_chunks(&c.on_chunk_done("j", 8)).is_empty());
        assert_eq!(c.status("j").recorded_secs, 60.0);
    }

    #[test]
    fn disabling_drops_queue_and_reenabling_recovers_it() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_chunk_ready("j", ch(1), 2); // queued
        c.set_enabled("j", false, "th", vec![], 3);
        assert_eq!(c.status("j").state, LiveState::Off);
        // chunk 0 is still in flight and finishes; nothing new is sent while off.
        assert!(sent_chunks(&c.on_chunk_done("j", 4)).is_empty());
        let acts = c.set_enabled("j", true, "th", vec![ch(1)], 5);
        assert_eq!(sent_chunks(&acts), vec![1]);
    }

    #[test]
    fn stop_flushes_once_after_queue_drains_then_finishes() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        let stop = c.on_recording_stopped("j", 100);
        assert!(has(&stop, &Action::SetJobStatus { job_id: "j".into(), status: "running" }));
        assert_eq!(last_status(&stop).state, LiveState::Finishing);
        // Chunk still in flight: no flush yet.
        assert!(!stop.iter().any(|a| matches!(a, Action::SendFlush { .. })));
        c.on_chunk_done("j", 110);
        // Grace period not over.
        assert!(c.tick(500).iter().all(|a| !matches!(a, Action::SendFlush { .. })));
        // Grace over -> flush.
        let t = c.tick(2_200);
        assert!(has(&t, &Action::SendFlush { job_id: "j".into() }));
        // Flush done -> finished right away, and not flushed a second time.
        let done = c.on_flush_done("j", 2_300);
        assert!(!done.iter().any(|a| matches!(a, Action::SendFlush { .. })));
        assert!(has(&done, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
        assert_eq!(c.status("j").state, LiveState::Done);
    }

    #[test]
    fn stop_without_any_chunk_finishes_without_flush() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_recording_stopped("j", 10);
        let t = c.tick(3_000);
        assert!(!t.iter().any(|a| matches!(a, Action::SendFlush { .. })));
        assert!(has(&t, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
    }

    #[test]
    fn late_final_chunk_after_flush_is_transcribed_and_reflushed() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_chunk_done("j", 2);
        c.on_recording_stopped("j", 10);
        assert!(has(&c.tick(2_100), &Action::SendFlush { job_id: "j".into() }));
        c.on_flush_done("j", 2_200);
        c.tick(2_300); // finished
        assert_eq!(c.status("j").state, LiveState::Done);
        // The final chunk shows up after everything finished.
        let late = c.on_chunk_ready("j", ch(1), 2_400);
        assert_eq!(sent_chunks(&late), vec![1]);
        assert!(has(&late, &Action::SetJobStatus { job_id: "j".into(), status: "running" }));
        // Its completion triggers a second flush: the tail may have been held back again.
        assert!(has(&c.on_chunk_done("j", 2_500), &Action::SendFlush { job_id: "j".into() }));
    }

    #[test]
    fn worker_error_keeps_the_queue_moving_and_is_reported() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_chunk_ready("j", ch(1), 2);
        let (acts, handled) = c.on_worker_error("j", "boom", 3);
        assert!(handled);
        assert_eq!(sent_chunks(&acts), vec![1]);
        assert_eq!(last_status(&acts).error.as_deref(), Some("boom"));
        // A successful chunk clears the error.
        let acts = c.on_chunk_done("j", 4);
        assert_eq!(last_status(&acts).error, None);
    }

    #[test]
    fn errors_for_unrelated_jobs_are_not_swallowed() {
        let mut c = ready_core();
        assert!(!c.on_worker_error("offline-job", "x", 0).1);
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_recording_stopped("j", 1);
        c.tick(5_000);
        assert_eq!(c.status("j").state, LiveState::Done);
        // Finished job: a later offline re-transcription error is not ours.
        assert!(!c.on_worker_error("j", "x", 6_000).1);
    }

    fn refine_core() -> LiveCore {
        let mut c = LiveCore::new(); // refine on by default
        c.on_worker_ready(0);
        c
    }

    /// Drive a job to "stopped, everything flushed" and return the actions of the last step.
    fn finish_live(c: &mut LiveCore) -> Vec<Action> {
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_chunk_done("j", 2);
        c.on_recording_stopped("j", 10);
        assert!(has(&c.tick(2_100), &Action::SendFlush { job_id: "j".into() }));
        c.on_flush_done("j", 2_200)
    }

    #[test]
    fn refine_runs_after_flush_before_the_job_is_done() {
        let mut c = refine_core();
        let acts = finish_live(&mut c);
        assert!(has(&acts, &Action::StartRefine { job_id: "j".into(), language: "th".into() }));
        assert!(!has(&acts, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
        assert_eq!(c.status("j").state, LiveState::Refining);
        // Ticks do not start it twice or finish it.
        assert!(c.tick(5_000).iter().all(|a| !matches!(a, Action::StartRefine { .. } | Action::SetJobStatus { .. })));
        // Refinement applied -> now done.
        let done = c.on_refine_finished("j", None, 6_000);
        assert!(has(&done, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
        assert_eq!(c.status("j").state, LiveState::Done);
        // A stray second completion is ignored.
        assert!(c.on_refine_finished("j", None, 7_000).is_empty());
    }

    #[test]
    fn refine_failure_still_finishes_the_job_and_reports_it() {
        let mut c = refine_core();
        finish_live(&mut c);
        let acts = c.on_refine_finished("j", Some("boom".into()), 6_000);
        assert!(has(&acts, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
        assert_eq!(c.status("j").error.as_deref(), Some("boom"));
    }

    #[test]
    fn no_refine_when_nothing_was_transcribed_live_or_when_disabled() {
        let mut c = refine_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_recording_stopped("j", 10);
        let t = c.tick(3_000);
        assert!(!t.iter().any(|a| matches!(a, Action::StartRefine { .. })));
        assert!(has(&t, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));

        let mut c = refine_core();
        c.refine = false;
        let acts = finish_live(&mut c);
        assert!(!acts.iter().any(|a| matches!(a, Action::StartRefine { .. })));
        assert!(has(&acts, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
    }

    #[test]
    fn refine_is_abandoned_if_the_worker_crashes() {
        let mut c = refine_core();
        finish_live(&mut c);
        let acts = c.on_worker_crash(3_000);
        assert!(has(&acts, &Action::DiscardRefine { job_id: "j".into() }));
        assert!(has(&acts, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
        assert!(c.status("j").error.is_some());
    }

    #[test]
    fn refine_watchdog_gives_up_and_keeps_the_draft() {
        let mut c = refine_core();
        finish_live(&mut c); // recorded 30s -> limit = 5min + 15s
        assert!(c.tick(2_300 + 100_000).iter().all(|a| !matches!(a, Action::DiscardRefine { .. })));
        let t = c.tick(2_200 + 5 * 60_000 + 15_000);
        assert!(has(&t, &Action::DiscardRefine { job_id: "j".into() }));
        assert!(has(&t, &Action::SetJobStatus { job_id: "j".into(), status: "done" }));
    }

    #[test]
    fn cancel_stops_live_for_the_job() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_chunk_ready("j", ch(1), 2);
        c.on_recording_stopped("j", 3);
        let acts = c.on_worker_cancelled("j", 4);
        assert!(sent_chunks(&acts).is_empty(), "queue dropped, nothing more sent");
        assert!(!acts.iter().any(|a| matches!(a, Action::SendFlush { .. })));
        assert_eq!(c.status("j").state, LiveState::Off);
        // Even after the grace period nothing is flushed or marked done.
        let t = c.tick(10_000);
        assert!(!t.iter().any(|a| matches!(a, Action::SendFlush { .. } | Action::SetJobStatus { .. })));
        assert!(c.on_worker_cancelled("unknown", 5).is_empty());
    }

    #[test]
    fn stale_done_messages_are_ignored() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        assert!(c.on_chunk_done("j", 1).is_empty());
        assert!(c.on_flush_done("j", 1).is_empty());
        assert!(c.on_chunk_done("nope", 1).is_empty());
    }

    #[test]
    fn waits_for_worker_ready_and_requests_init_once() {
        let mut c = LiveCore::new();
        let a = c.set_enabled("j", true, "th", vec![], 0);
        assert!(has(&a, &Action::SendInit));
        let b = c.on_chunk_ready("j", ch(0), 1);
        assert!(!has(&b, &Action::SendInit), "init only requested once");
        assert!(sent_chunks(&b).is_empty());
        // Worker becomes ready -> backlog flows.
        assert_eq!(sent_chunks(&c.on_worker_ready(2)), vec![0]);
        // A failed init send is retried on the next tick.
        let mut c = LiveCore::new();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_init_failed();
        assert!(has(&c.tick(1_000), &Action::SendInit));
    }

    #[test]
    fn crash_retries_the_chunk_once_then_skips_it() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        c.on_worker_crash(2);
        assert_eq!(sent_chunks(&c.on_worker_ready(3)), vec![0]); // retried
        c.on_worker_crash(4);
        let acts = c.on_worker_ready(5);
        assert!(sent_chunks(&acts).is_empty(), "second crash: chunk skipped");
        assert!(last_status(&acts).error.is_some());
    }

    #[test]
    fn failed_send_requeues_and_waits_for_ready() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 1);
        let acts = c.on_send_failed("j", 2);
        assert!(has(&acts, &Action::SendInit));
        assert_eq!(sent_chunks(&c.on_worker_ready(3)), vec![0]);
    }

    #[test]
    fn watchdog_gives_up_and_disables_after_repeated_timeouts() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        c.on_chunk_ready("j", ch(0), 0);
        c.on_chunk_ready("j", ch(1), 0);
        c.on_chunk_ready("j", ch(2), 0);
        assert!(c.tick(80_000).is_empty()); // not yet
        // First timeout: chunk 0 abandoned, chunk 1 sent.
        let t = c.tick(90_000);
        assert_eq!(sent_chunks(&t), vec![1]);
        assert_eq!(c.status("j").error.as_deref(), Some("Transcription worker stopped responding"));
        // Second timeout: live is switched off, queue dropped.
        let t = c.tick(180_000);
        assert!(sent_chunks(&t).is_empty());
        let s = c.status("j");
        assert_eq!(s.state, LiveState::Off);
        assert!(!s.enabled);
        // Re-enabling catches up the dropped chunk from the backlog.
        let acts = c.set_enabled("j", true, "th", vec![ch(2)], 181_000);
        assert_eq!(sent_chunks(&acts), vec![2]);
    }

    #[test]
    fn status_reports_behind_when_chunks_pile_up() {
        let mut c = ready_core();
        c.set_enabled("j", true, "th", vec![], 0);
        for i in 0..4 {
            c.on_chunk_ready("j", ch(i), i as u64);
        }
        let s = c.status("j");
        assert_eq!(s.state, LiveState::Behind);
        assert_eq!(s.queued, 4);
        for t in 0..3 {
            c.on_chunk_done("j", 10 + t);
        }
        assert_eq!(c.status("j").state, LiveState::Live);
    }

    #[test]
    fn unknown_job_reports_off() {
        let s = LiveCore::new().status("nope");
        assert_eq!(s.state, LiveState::Off);
        assert!(!s.enabled);
    }
}

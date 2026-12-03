use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use crate::db::DbPool;
use crate::live::LiveManager;
use crate::worker::recorder::RecorderWorker;
use crate::worker::Worker;

pub struct AppState {
    pub db: DbPool,
    pub worker: Arc<Worker>,
    /// Owns live-transcription state (queue, in-flight chunk, flush); the UI only observes it.
    pub live: Arc<LiveManager>,
    pub recorder: Option<RecorderWorker>,
    /// job_id → cancellation token for active AI streaming (summary / chat)
    pub ai_cancels: Arc<Mutex<HashMap<String, CancellationToken>>>,
}

use tauri::State;

use crate::error::AppError;
use crate::live::LiveStatus;
use crate::state::AppState;

/// Turn live transcription on or off for a recording. Turning it on mid-recording
/// transcribes everything recorded so far, then follows new chunks.
#[tauri::command]
pub fn set_live_enabled(
    state: State<AppState>,
    job_id: String,
    enabled: bool,
    language: String,
) -> Result<(), AppError> {
    state.live.set_enabled(&job_id, enabled, &language)
}

/// Current live-transcription state of a job. Call when a page mounts; afterwards
/// follow `live:status` events.
#[tauri::command]
pub fn get_live_status(state: State<AppState>, job_id: String) -> Result<LiveStatus, AppError> {
    Ok(state.live.status(&job_id))
}

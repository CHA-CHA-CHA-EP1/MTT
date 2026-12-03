use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::State;

use crate::db::queries;
use crate::error::AppError;
use crate::media;
use crate::state::AppState;

#[derive(Serialize)]
pub struct PlaybackSource {
    /// "file": play the recording as is. "hls": play the HLS copy (long recordings).
    pub kind: &'static str,
    pub path: String,
    /// Whether the recording has an audio stream (only checked when `force` is set).
    pub has_audio: Option<bool>,
}

/// Where the player should read this job's media from.
///
/// Long recordings (and any recording where the player reports a missing audio track, via
/// `force`) are served as HLS, which the webview plays with sound. Everything else keeps using
/// the original file, so short meetings behave exactly as before.
#[tauri::command]
pub async fn get_playback_source(
    state: State<'_, AppState>,
    job_id: String,
    force: bool,
) -> Result<PlaybackSource, AppError> {
    let (file_path, duration) = {
        let conn = state.db.get()?;
        let job = queries::get_job(&conn, &job_id)?.ok_or(AppError::NotFound)?;
        (job.file_path, job.duration_secs)
    };
    if file_path.is_empty() {
        return Err(AppError::NotFound);
    }

    let long = duration.map(|d| d > media::LONG_RECORDING_SECS).unwrap_or(false);
    if !long && !force {
        return Ok(PlaybackSource { kind: "file", path: file_path, has_audio: None });
    }

    let file = PathBuf::from(&file_path);
    tauri::async_runtime::spawn_blocking(move || -> Result<PlaybackSource, AppError> {
        let has_audio = media::has_audio_stream(&file);
        if force && !has_audio {
            // The file really has no sound: nothing for HLS to fix.
            return Ok(PlaybackSource {
                kind: "file",
                path: file.to_string_lossy().into_owned(),
                has_audio: Some(false),
            });
        }
        let index = media::ensure_hls(&file).map_err(AppError::Other)?;
        Ok(PlaybackSource {
            kind: "hls",
            path: index.to_string_lossy().into_owned(),
            has_audio: force.then_some(has_audio),
        })
    })
    .await
    .map_err(|e| AppError::Other(e.to_string()))?
}

/// Open a file with the system's default app (last resort when it cannot play in the webview).
#[tauri::command]
pub fn open_in_default_player(path: String) -> Result<(), AppError> {
    let p = Path::new(&path);
    if !p.is_file() {
        return Err(AppError::NotFound);
    }
    std::process::Command::new("open").arg(p).spawn()?;
    Ok(())
}

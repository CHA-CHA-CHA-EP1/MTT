use std::time::{SystemTime, UNIX_EPOCH};

use tauri::State;
use uuid::Uuid;

use crate::db::queries::{self, Job};
use crate::error::AppError;
use crate::state::AppState;
use crate::worker::protocol::IncomingMessage;

#[tauri::command]
pub fn init_worker(state: State<AppState>, whisper_model: String) -> Result<(), AppError> {
    state.worker.send(&IncomingMessage::Init { whisper_model })?;
    Ok(())
}

#[tauri::command]
pub fn create_job(
    state: State<AppState>,
    project_id: String,
    file_path: String,
    whisper_model: String,
) -> Result<String, AppError> {
    let id = Uuid::new_v4().to_string();
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;

    let job = Job {
        id: id.clone(),
        project_id,
        file_path: file_path.clone(),
        status: "pending".into(),
        whisper_model: whisper_model.clone(),
        created_at,
        recording_window: None,
        error_message: None,
        title: None,
        folder_id: None,
        notes: None,
        duration_secs: None,
    };

    {
        let conn = state.db.get()?;
        queries::insert_job(&conn, &job)?;
    }

    Ok(id)
}

#[tauri::command]
pub fn cancel_job(state: State<AppState>, id: String) -> Result<(), AppError> {
    state.worker.send(&IncomingMessage::Cancel { id })?;
    Ok(())
}

#[tauri::command]
pub fn retranscribe_job(
    state: State<AppState>,
    app: tauri::AppHandle,
    id: String,
    language: String,
) -> Result<(), AppError> {
    let engine = crate::commands::settings::get_transcription_engine_value(&app)
        .unwrap_or_else(|_| "pathumma".into());
    let file_path = {
        let conn = state.db.get()?;
        queries::get_job(&conn, &id)?
            .ok_or(AppError::NotFound)?
            .file_path
    };
    {
        let conn = state.db.get()?;
        queries::delete_segments_for_job(&conn, &id)?;
        conn.execute(
            "UPDATE jobs SET status = 'running', error_message = NULL WHERE id = ?1",
            rusqlite::params![id],
        )?;
    }
    state.worker.send(&IncomingMessage::TranscribeFile {
        id,
        file: file_path,
        mode: "offline".into(),
        language,
        chunk_offset_secs: None,
        engine,
    })?;
    Ok(())
}

#[tauri::command]
pub fn transcribe_live_chunk(
    state: State<AppState>,
    job_id: String,
    chunk_path: String,
    chunk_offset_secs: f64,
    language: String,
) -> Result<(), AppError> {
    if let Ok(conn) = state.db.get() {
        conn.execute(
            "UPDATE jobs SET status = 'running' WHERE id = ?1 AND status = 'recording'",
            rusqlite::params![job_id],
        ).ok();
        queries::mark_chunk_dispatched(&conn, &job_id, &chunk_path).ok();
    }
    state.worker.send(&IncomingMessage::TranscribeFile {
        id: job_id,
        file: chunk_path,
        mode: "stream".into(),
        language,
        chunk_offset_secs: Some(chunk_offset_secs),
        engine: "pathumma".into(),
    })?;
    Ok(())
}

/// Call once after the last live chunk of a recording has finished transcribing.
#[tauri::command]
pub fn flush_live_stream(state: State<AppState>, job_id: String) -> Result<(), AppError> {
    state.worker.send(&IncomingMessage::Flush { id: job_id })?;
    Ok(())
}

#[tauri::command]
pub fn delete_job(state: State<AppState>, id: String) -> Result<(), AppError> {
    let file_path = {
        let conn = state.db.get()?;
        let job = queries::get_job(&conn, &id)?;
        let path = job.map(|j| j.file_path).unwrap_or_default();
        queries::delete_job(&conn, &id)?;
        path
    };
    cleanup_recording_dir(&file_path);
    Ok(())
}

/// Delete the job's recording directory if it lives under a folder we own.
pub fn cleanup_recording_dir(file_path: &str) {
    if file_path.is_empty() { return; }
    let path = std::path::Path::new(file_path);
    // Allow paths under …/recordings/<uuid>/… (persistent) or legacy …/T/mtt/<uuid>/…
    let in_owned_dir = path.components().any(|c| c.as_os_str() == "recordings" || c.as_os_str() == "mtt");
    if !in_owned_dir { return; }
    if let Some(dir) = path.parent() {
        if dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(dir) {
                eprintln!("[cleanup] failed to remove {}: {e}", dir.display());
            } else {
                eprintln!("[cleanup] removed {}", dir.display());
            }
        }
    }
}

#[tauri::command]
pub fn list_jobs_by_project(state: State<AppState>, project_id: String) -> Result<Vec<Job>, AppError> {
    let conn = state.db.get()?;
    Ok(queries::list_jobs_by_project(&conn, &project_id)?)
}

#[tauri::command]
pub fn list_jobs_by_space(state: State<AppState>, space_id: String) -> Result<Vec<Job>, AppError> {
    let conn = state.db.get()?;
    Ok(queries::list_jobs_by_space(&conn, &space_id)?)
}

#[tauri::command]
pub fn move_job_to_folder(
    state: State<AppState>,
    job_id: String,
    folder_id: Option<String>,
) -> Result<(), AppError> {
    let conn = state.db.get()?;
    Ok(queries::move_job_to_folder(&conn, &job_id, folder_id.as_deref())?)
}

#[tauri::command]
pub fn get_job(state: State<AppState>, id: String) -> Result<Job, AppError> {
    let conn = state.db.get()?;
    queries::get_job(&conn, &id)?.ok_or(AppError::NotFound)
}

#[tauri::command]
pub fn rename_meeting(state: State<AppState>, id: String, title: Option<String>) -> Result<(), AppError> {
    let conn = state.db.get()?;
    Ok(queries::update_job_title(&conn, &id, title.as_deref())?)
}

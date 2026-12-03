pub mod commands;
pub mod db;
pub mod error;
pub mod live;
pub mod media;
pub mod state;
pub mod worker;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tauri::{Emitter, Manager};

use crate::db::{queries, DbPool, new_pool};
use crate::live::LiveManager;
use crate::state::AppState;
use crate::worker::recorder::{RecorderEvent, RecorderWorker};
use crate::worker::{protocol::OutgoingMessage, Worker};

// recording_chunks HashMap removed — chunks are now persisted to DB

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_store::Builder::default().build())
        // Serves HLS copies of long recordings (see media.rs for why `asset://` can't).
        .register_uri_scheme_protocol(media::MEDIA_SCHEME, |ctx, request| {
            let root = ctx.app_handle().path().app_data_dir().map(|d| d.join("recordings")).unwrap_or_default();
            let range = request.headers().get("range").and_then(|v| v.to_str().ok());
            let r = media::serve(&root, request.uri().path(), range);
            let mut b = tauri::http::Response::builder()
                .status(r.status)
                .header("Content-Type", r.content_type)
                .header("Accept-Ranges", "bytes")
                .header("Access-Control-Allow-Origin", "*");
            if let Some(cr) = r.content_range {
                b = b.header("Content-Range", cr);
            }
            b.body(r.body).unwrap_or_else(|_| tauri::http::Response::new(Vec::new()))
        })
        .setup(|app| {
            let app_handle = app.handle().clone();

            let db_path = app
                .path()
                .app_data_dir()
                .expect("no app data dir")
                .join("mtt.db");
            std::fs::create_dir_all(db_path.parent().unwrap())?;

            let db = new_pool(db_path.to_str().unwrap())?;

            // Run recovery in background so app launches immediately.
            // Order matters: recover → cleanup → reset_interrupted_jobs.
            // IDs are snapshotted here (before spawn) so reset never touches jobs
            // created after launch — no time-based heuristic needed.
            {
                let (recording_ids, all_interrupted_ids) = match db.get() {
                    Ok(conn) => (
                        queries::active_recording_job_ids(&conn).unwrap_or_default(),
                        queries::collect_interrupted_job_ids(&conn).unwrap_or_default(),
                    ),
                    Err(_) => (vec![], vec![]),
                };
                let db_bg = db.clone();
                let handle_bg = app_handle.clone();
                std::thread::spawn(move || {
                    let total = recording_ids.len();
                    if total > 0 {
                        handle_bg.emit("recovery:start", total).ok();
                        recover_interrupted_recordings(&db_bg, &recording_ids, &handle_bg);
                        handle_bg.emit("recovery:done", serde_json::json!({})).ok();
                    }
                    cleanup_orphaned_tmp(&db_bg, &handle_bg);
                    if let Ok(conn) = db_bg.get() {
                        queries::reset_interrupted_jobs(&conn, &all_interrupted_ids).ok();
                    }
                });
            }

            let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("repo root");

            // In a bundled .app the screen recorder sits next to the main executable and the
            // Python worker is a PyInstaller --onedir folder in Contents/Resources/mtt-worker/
            // (unpacked once at install, so it starts without extracting ~1 GB on every launch).
            // In dev, fall back to repo paths.
            let exe_dir = std::env::current_exe().ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()));

            let (worker_bin, worker_args): (std::path::PathBuf, Vec<String>) = {
                let prod = exe_dir.as_ref()
                    .and_then(|d| d.parent())                       // Contents/
                    .map(|contents| contents.join("Resources/mtt-worker/mtt-worker"));
                if prod.as_ref().map(|p| p.exists()).unwrap_or(false) {
                    (prod.unwrap(), vec![])
                } else {
                    let python = repo_root.join("transcription-worker/.venv-py312/bin/python");
                    let script = repo_root.join("transcription-worker/main.py");
                    (python, vec![script.to_string_lossy().into_owned()])
                }
            };

            let live = LiveManager::new(app_handle.clone(), db.clone());
            let live_msg = Arc::clone(&live);
            let live_crash = Arc::clone(&live);
            let live_rec = Arc::clone(&live);

            let db_for_worker = db.clone();
            let app_handle_w = app_handle.clone();
            let db_crash = db.clone();
            let app_crash = app_handle.clone();

            let worker_args_ref: Vec<&str> = worker_args.iter().map(|s| s.as_str()).collect();
            let worker = Worker::spawn(
                worker_bin.to_str().unwrap(),
                &worker_args_ref,
                Arc::new(move |msg| {
                    handle_worker_message(&app_handle_w, &db_for_worker, &live_msg, msg);
                }),
                Arc::new(move || {
                    app_crash.emit("worker:crashed", ()).ok();
                    live_crash.on_worker_crash();
                    if let Ok(conn) = db_crash.get() {
                        queries::reset_transcription_jobs_to_error(&conn).ok();
                    }
                }),
            )?;

            let recorder_bin = exe_dir.as_ref()
                .map(|d| d.join("screen-recorder"))
                .filter(|p| p.exists())
                .unwrap_or_else(|| repo_root.join("screen-recorder/.build/release/screen-recorder"));

            let recorder: Option<RecorderWorker> = if recorder_bin.exists() {
                let db_for_rec = db.clone();
                let app_handle_rec = app_handle.clone();

                match RecorderWorker::spawn(
                    recorder_bin.to_str().unwrap(),
                    Arc::new(move |ev| {
                        handle_recorder_event(&app_handle_rec, &db_for_rec, &live_rec, ev);
                    }),
                ) {
                    Ok(rw) => Some(rw),
                    Err(e) => {
                        eprintln!("[setup] screen recorder spawn failed: {e}");
                        None
                    }
                }
            } else {
                eprintln!("[setup] screen-recorder binary not found, recording disabled");
                None
            };

            let worker = Arc::new(worker);
            live.attach_worker(Arc::clone(&worker));
            live.spawn_ticker();

            app.manage(AppState {
                db,
                worker,
                live,
                recorder,
                ai_cancels: Arc::new(Mutex::new(HashMap::new())),
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::projects::create_project,
            commands::projects::list_projects,
            commands::projects::get_project,
            commands::projects::rename_project,
            commands::projects::delete_project,
            commands::spaces::create_space,
            commands::spaces::list_spaces,
            commands::spaces::get_space,
            commands::spaces::rename_space,
            commands::spaces::pin_space,
            commands::spaces::delete_space,
            commands::folders::create_folder,
            commands::folders::list_folders,
            commands::folders::rename_folder,
            commands::folders::delete_folder,
            commands::jobs::init_worker,
            commands::jobs::create_job,
            commands::jobs::cancel_job,
            commands::jobs::retranscribe_job,
            commands::live::set_live_enabled,
            commands::live::get_live_status,
            commands::jobs::delete_job,
            commands::jobs::list_jobs_by_project,
            commands::jobs::list_jobs_by_space,
            commands::jobs::move_job_to_folder,
            commands::jobs::get_job,
            commands::jobs::rename_meeting,
            commands::segments::get_segments,
            commands::segments::get_segments_after_id,
            commands::segments::search_segments,
            commands::segments::search_segments_in_job,
            commands::segments::update_segment,
            commands::segments::search_in_space,
            commands::segments::search_all_spaces,
            commands::settings::get_ai_config,
            commands::settings::save_ai_config,
            commands::settings::get_summary_config,
            commands::settings::save_summary_config,
            commands::settings::list_ai_models,
            commands::settings::test_ai_connection,
            commands::settings::get_whisper_model,
            commands::settings::save_whisper_model,
            commands::settings::get_transcription_engine,
            commands::settings::save_transcription_engine,
            commands::notes::get_job_notes,
            commands::notes::save_job_notes,
            commands::chat::chat_with_transcript,
            commands::summary::get_job_summary,
            commands::summary::generate_summary,
            commands::summary::cancel_ai_stream,
            commands::correction::correct_transcript,
            commands::recording::list_windows,
            commands::recording::start_recording,
            commands::recording::stop_recording,
            commands::recording::capture_window_screenshot,
            commands::recording::toggle_mic,
            commands::recording::get_storage_info,
            commands::playback::get_playback_source,
            commands::playback::open_in_default_player,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

/// On startup, attempt to recover recordings that were interrupted by a crash.
/// Handles two recording modes:
///   - Chunk-based: concat chunks with ffmpeg → recording.mp4, update file_path
///   - SCRecordingOutput (macOS 15+): recording.mp4 already exists on disk, just register file_path
fn recover_interrupted_recordings(db: &DbPool, job_ids: &[String], app: &tauri::AppHandle) {
    let total = job_ids.len();
    for (i, job_id) in job_ids.iter().enumerate() {
        let chunks = {
            let conn = match db.get() { Ok(c) => c, Err(_) => continue };
            queries::get_recording_chunks(&conn, job_id).unwrap_or_default()
        };

        if chunks.is_empty() {
            // SCRecordingOutput path: Swift writes recording.mp4 directly to the job dir.
            // If the file exists on disk, register it so the job is re-transcribable.
            let recordings_base = app.path().app_data_dir()
                .unwrap_or_else(|_| std::env::temp_dir());
            let mp4 = recordings_base.join("recordings").join(job_id).join("recording.mp4");
            if mp4.exists() {
                let path = mp4.to_string_lossy().into_owned();
                let transcribe_path = mix_mic_if_available(&path);
                let db_path = if !transcribe_path.is_empty() { &transcribe_path } else { &path };
                if let Ok(conn) = db.get() {
                    queries::update_job_file_path(&conn, job_id, db_path).ok();
                    eprintln!("[recovery] job={job_id} SCRecordingOutput found → {db_path}");
                }
            } else {
                eprintln!("[recovery] job={job_id} no chunks and no recording.mp4, nothing to recover");
            }
        } else {
            let recovered = concat_chunks(job_id, &chunks);
            if let Some(path) = recovered {
                let transcribe_path = mix_mic_if_available(&path);
                if let Ok(conn) = db.get() {
                    queries::update_job_file_path(&conn, job_id, &transcribe_path).ok();
                    queries::delete_recording_chunks(&conn, job_id).ok();
                    eprintln!("[recovery] job={job_id} chunks recovered → {transcribe_path}");
                }
            } else {
                eprintln!("[recovery] job={job_id} chunk concat failed, will show as error");
            }
        }

        app.emit("recovery:progress", serde_json::json!({
            "current": i + 1,
            "total": total,
        })).ok();
    }
}

/// Concat a list of (chunk_idx, file_path) chunks into recording.mp4 using ffmpeg.
fn concat_chunks(job_id: &str, chunks: &[(u32, String)]) -> Option<String> {
    let dir = std::path::Path::new(&chunks[0].1).parent()?.to_path_buf();
    let fp = dir.join("recording.mp4");
    let list_path = dir.join("concat_list.txt");
    let list_content: String = chunks
        .iter()
        .map(|(_, p)| format!("file '{}'\n", p.replace('\'', "'\\''")))
        .collect();
    let ok = std::fs::write(&list_path, &list_content).is_ok()
        && std::process::Command::new("ffmpeg")
            .args(["-y", "-f", "concat", "-safe", "0",
                   "-i", list_path.to_str()?,
                   "-c", "copy", fp.to_str()?])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    eprintln!("[recovery] concat job={job_id} ok={ok}");
    ok.then(|| fp.to_string_lossy().into_owned())
}

/// On startup, delete any dirs in the recordings folder not referenced by a job in DB.
/// Skips dirs that contain chunks for recoverable jobs.
fn cleanup_orphaned_tmp(db: &DbPool, app: &tauri::AppHandle) {
    let recordings_base = app.path().app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir());
    let tmp_dir = recordings_base.join("recordings");
    if !tmp_dir.exists() { return; }

    let (known_paths, chunk_job_ids, recording_job_ids): (
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
        std::collections::HashSet<String>,
    ) = {
        let conn = match db.get() {
            Ok(c) => c,
            Err(_) => return,
        };
        let paths = queries::list_all_job_file_paths(&conn).unwrap_or_default().into_iter().collect();
        // Jobs that have chunks in DB should not have their dirs deleted
        let chunk_jobs = queries::jobs_with_pending_chunks(&conn).unwrap_or_default().into_iter().collect();
        // Jobs still in "recording" status (e.g. SCRecordingOutput: no chunks, empty file_path)
        let recording_jobs = queries::active_recording_job_ids(&conn).unwrap_or_default().into_iter().collect();
        (paths, chunk_jobs, recording_jobs)
    };

    let entries = match std::fs::read_dir(&tmp_dir) {
        Ok(e) => e,
        Err(_) => return,
    };

    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() { continue; }
        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("").to_string();
        let dir_str = dir.to_string_lossy();

        // Keep if any known job file_path is inside this dir
        let in_use = known_paths.iter().any(|p| p.starts_with(dir_str.as_ref()));
        // Keep if this dir belongs to a job with recoverable chunks
        let has_chunks = chunk_job_ids.contains(&dir_name);
        // Keep if this dir belongs to a job still marked "recording" (SCRecordingOutput: no chunks, empty file_path)
        let is_active_recording = recording_job_ids.contains(&dir_name);

        if !in_use && !has_chunks && !is_active_recording {
            if let Err(e) = std::fs::remove_dir_all(&dir) {
                eprintln!("[cleanup] startup: failed to remove {}: {e}", dir.display());
            } else {
                eprintln!("[cleanup] startup: removed {}", dir.display());
            }
        }
    }
}


fn handle_worker_message(
    app: &tauri::AppHandle,
    db: &DbPool,
    live: &LiveManager,
    msg: OutgoingMessage,
) {
    // Live-transcription bookkeeping (chunk/flush completion, errors of live requests).
    if live.on_worker_message(&msg) {
        return;
    }
    match &msg {
        OutgoingMessage::Ready => {
            app.emit("worker:ready", ()).ok();
        }
        OutgoingMessage::Total { id, count } => {
            app.emit("worker:total", serde_json::json!({ "id": id, "count": count })).ok();
        }
        OutgoingMessage::Chunk { id, base_idx, index, segments } => {
            eprintln!("[worker] Chunk id={id} index={index} segs={}", segments.len());
            if let Ok(conn) = db.get() {
                let db_segs: Vec<queries::Segment> = segments.iter().enumerate().map(|(i, seg)| {
                    queries::Segment {
                        id: 0,
                        job_id: id.clone(),
                        idx: (*base_idx as i64) + i as i64,
                        start: seg.start,
                        end: seg.end,
                        text: seg.text.clone(),
                        corrected_text: None,
                        suspect: seg.suspect,
                    }
                }).collect();
                queries::append_segments(&conn, &db_segs).ok();
            }
            // Segments of a live job are announced separately so offline-job progress
            // tracking (worker:chunk … worker:done) never waits for a `done` that live
            // chunks don't send.
            let event = if live.is_live_job(id) { "live:segments" } else { "worker:chunk" };
            app.emit(event, serde_json::json!({ "id": id, "index": index })).ok();
        }
        OutgoingMessage::ChunkDone { .. } | OutgoingMessage::FlushDone { .. } => {
            // Consumed by LiveManager above.
        }
        OutgoingMessage::Correction { id, start_idx, texts } => {
            if let Ok(conn) = db.get() {
                queries::update_segment_correction(&conn, id, *start_idx as i64, texts).ok();
            }
            app.emit("worker:correction", serde_json::json!({ "id": id, "start_idx": start_idx })).ok();
        }
        OutgoingMessage::Done { id } => {
            eprintln!("[worker] Done id={id}");
            if let Ok(conn) = db.get() {
                queries::update_job_status(&conn, id, "done").ok();
            }
            app.emit("worker:done", serde_json::json!({ "id": id })).ok();
        }
        OutgoingMessage::Error { id, message } => {
            eprintln!("[worker] Error id={id} message={message}");
            if let Ok(conn) = db.get() {
                queries::set_job_error(&conn, id, message).ok();
            }
            app.emit("worker:error", serde_json::json!({ "id": id, "message": message })).ok();
        }
        OutgoingMessage::Cancelled { id } => {
            if let Ok(conn) = db.get() {
                queries::update_job_status(&conn, id, "cancelled").ok();
            }
            app.emit("worker:cancelled", serde_json::json!({ "id": id })).ok();
        }
    }
}

/// Mix mic.caf (microphone) into the recording using ffmpeg amix.
/// Returns the mixed file path, or the original if no mic file exists / mix fails.
fn mix_mic_if_available(recording_path: &str) -> String {
    if recording_path.is_empty() { return recording_path.to_owned(); }

    let recording = std::path::Path::new(recording_path);
    let dir = match recording.parent() {
        Some(d) => d,
        None => return recording_path.to_owned(),
    };
    let mic_path = dir.join("mic.caf");
    if !mic_path.exists() {
        return recording_path.to_owned();
    }

    let mixed = dir.join("recording_mixed.mp4");
    let ok = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-i", recording_path,
            "-i", mic_path.to_str().unwrap_or_default(),
            "-filter_complex", "[1:a]apad[a1];[0:a][a1]amix=inputs=2:duration=first:normalize=0[aout]",
            "-map", "0:v?",
            "-map", "[aout]",
            "-c:v", "copy",
            mixed.to_str().unwrap_or_default(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if ok {
        eprintln!("[recorder] mic mixed → {}", mixed.display());
        mixed.to_string_lossy().into_owned()
    } else {
        eprintln!("[recorder] mic mix failed, using original");
        recording_path.to_owned()
    }
}

fn handle_recorder_event(
    app: &tauri::AppHandle,
    db: &DbPool,
    live: &LiveManager,
    ev: RecorderEvent,
) {
    match ev {
        RecorderEvent::Windows { windows } => {
            app.emit("recorder:windows", &windows).ok();
        }
        RecorderEvent::LiveSegment { id, idx, start, end, text } => {
            if let Ok(conn) = db.get() {
                queries::insert_segment(&conn, &queries::Segment {
                    id: 0,
                    job_id: id.clone(),
                    idx,
                    start,
                    end,
                    text,
                    corrected_text: None,
                    suspect: false,
                }).ok();
            }
            app.emit("worker:chunk", serde_json::json!({ "id": id })).ok();
        }
        RecorderEvent::ChunkReady { id, path, offset, index } => {
            eprintln!("[recorder] ChunkReady job={id} index={index} offset={offset}");
            if let Ok(conn) = db.get() {
                queries::insert_recording_chunk(&conn, &id, index, &path).ok();
            }
            app.emit("recorder:chunk_ready", serde_json::json!({ "id": id, "index": index, "path": path, "offset": offset })).ok();
            live.on_chunk_ready(&id, index, &path);
        }
        RecorderEvent::RecordingStopped { id, file_path, duration } => {
            eprintln!("[recorder] RecordingStopped job={id} duration={duration}");
            let chunks = {
                let conn = db.get().ok();
                let mut v = conn.as_ref()
                    .and_then(|c| queries::get_recording_chunks(c, &id).ok())
                    .unwrap_or_default();
                v.sort_by_key(|(idx, _)| *idx);
                if let Some(c) = conn.as_ref() {
                    queries::delete_recording_chunks(c, &id).ok();
                }
                v
            };

            let final_path: String = if !file_path.is_empty() {
                eprintln!("[recorder] using SCRecordingOutput file: {file_path}");
                file_path
            } else {
                concat_chunks(&id, &chunks).unwrap_or_default()
            };

            // Mix microphone audio into the recording if mic.caf was captured.
            // This gives Whisper both system audio (participants) and mic (us) in one pass.
            let transcribe_path = mix_mic_if_available(&final_path);

            if let Ok(conn) = db.get() {
                let db_path = if !transcribe_path.is_empty() { &transcribe_path } else { &final_path };
                if !db_path.is_empty() {
                    queries::update_job_file_path(&conn, &id, db_path).ok();
                }
                if duration > 0.0 {
                    queries::update_job_duration(&conn, &id, duration).ok();
                }
                queries::update_job_status(&conn, &id, "pending").ok();
            }

            let event_path = if !transcribe_path.is_empty() { &transcribe_path } else { &final_path };
            app.emit("recorder:stopped", serde_json::json!({
                "id": id,
                "file_path": event_path,
                "duration": duration,
            })).ok();
            // After "stopped" (UI: pending): if live is on it takes over (running → done).
            live.on_recording_stopped(&id);
        }
        RecorderEvent::WindowThumbnail { id, path } => {
            app.emit("recorder:thumbnail", serde_json::json!({ "id": id, "path": path })).ok();
        }
        RecorderEvent::Screenshot { path } => {
            app.emit("recorder:screenshot", serde_json::json!({ "path": path })).ok();
        }
        RecorderEvent::Error { id, message } => {
            eprintln!("[recorder] job={id} error={message}");
            // Don't set job status to error for non-fatal recorder errors (e.g. chunk write failures).
            // The recording may still complete via SCRecordingOutput.
            app.emit("recorder:error", serde_json::json!({ "id": id, "message": message })).ok();
        }
        RecorderEvent::AudioLevel { id, system_level, mic_level } => {
            app.emit("recorder:audio_level", serde_json::json!({
                "id": id, "system_level": system_level, "mic_level": mic_level
            })).ok();
        }
    }
}

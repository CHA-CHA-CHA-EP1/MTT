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

/// Show a file in Finder (selected inside its folder).
#[tauri::command]
pub fn reveal_in_finder(path: String) -> Result<(), AppError> {
    let p = Path::new(&path);
    if !p.exists() {
        return Err(AppError::NotFound);
    }
    std::process::Command::new("open").arg("-R").arg(p).spawn()?;
    Ok(())
}

/// Whether a recording's microphone can be mixed into a shareable copy.
#[derive(serde::Serialize)]
pub struct MicExportInfo {
    /// `mic.caf` exists next to the recording.
    pub has_mic: bool,
    /// The microphone actually picked up sound (not just a muted or silent track).
    pub has_audio: bool,
    /// An already exported `recording_mixed.mp4`, if any.
    pub exported: Option<String>,
}

/// Loudest sample of a media file in dB (ffmpeg `volumedetect`), None if it cannot be measured.
fn peak_db(path: &Path) -> Option<f64> {
    let out = std::process::Command::new(media::find_tool("ffmpeg"))
        .args(["-nostdin", "-v", "info", "-i"]).arg(path)
        .args(["-vn", "-af", "volumedetect", "-f", "null", "-"])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    parse_max_volume(&String::from_utf8_lossy(&out.stderr))
}

fn parse_max_volume(log: &str) -> Option<f64> {
    let rest = log.rsplit("max_volume:").next().filter(|_| log.contains("max_volume:"))?;
    rest.split_whitespace().next()?.parse().ok()
}

/// An exported copy is only reusable if it is complete: a half-written file from an interrupted
/// run (older versions wrote straight to the final name) is as long as the recording or it is not.
fn export_is_complete(mixed: &Path, recording: &Path) -> bool {
    if !mixed.is_file() { return false; }
    match (media::probe_duration(mixed), media::probe_duration(recording)) {
        (Some(m), Some(r)) => (m - r).abs() <= 2.0,
        _ => false,
    }
}

/// A mic quieter than this never carried speech (room noise sits well below it).
const MIC_AUDIBLE_DB: f64 = -35.0;

#[tauri::command]
pub async fn mic_export_info(path: String) -> Result<MicExportInfo, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let original = media::transcribe_source(&path);
        let Some(dir) = Path::new(&original).parent().map(|d| d.to_path_buf()) else {
            return MicExportInfo { has_mic: false, has_audio: false, exported: None };
        };
        let mic = dir.join("mic.caf");
        let mixed = dir.join("recording_mixed.mp4");
        let exported = export_is_complete(&mixed, Path::new(&original)).then(|| mixed.to_string_lossy().into_owned());
        if !mic.is_file() {
            return MicExportInfo { has_mic: false, has_audio: false, exported };
        }
        // The measurement decodes the whole track: keep it next to the file, keyed by size.
        let cache = dir.join("mic_peak.txt");
        let size = std::fs::metadata(&mic).map(|m| m.len()).unwrap_or(0);
        let cached = std::fs::read_to_string(&cache).ok().and_then(|t| {
            let mut it = t.split_whitespace();
            let (s, p) = (it.next()?.parse::<u64>().ok()?, it.next()?.parse::<f64>().ok()?);
            (s == size).then_some(p)
        });
        let peak = cached.or_else(|| {
            let p = peak_db(&mic)?;
            let _ = std::fs::write(&cache, format!("{size} {p}"));
            Some(p)
        });
        MicExportInfo { has_mic: true, has_audio: peak.map(|p| p > MIC_AUDIBLE_DB).unwrap_or(false), exported }
    })
    .await
    .map_err(|e| AppError::Other(e.to_string()))
}

/// Build (or reuse) `recording_mixed.mp4`: the video with the microphone mixed in, for sharing.
/// Never touches the recording itself. Returns the path of the exported file.
#[tauri::command]
pub async fn export_mixed(path: String) -> Result<String, AppError> {
    tauri::async_runtime::spawn_blocking(move || {
        let original = media::transcribe_source(&path);
        if let Some(dir) = Path::new(&original).parent() {
            let mixed = dir.join("recording_mixed.mp4");
            if export_is_complete(&mixed, Path::new(&original)) {
                return Ok(mixed.to_string_lossy().into_owned());
            }
        }
        crate::build_mic_playback(&original)
            .ok_or_else(|| AppError::Other("Could not mix the microphone into the video".into()))
    })
    .await
    .map_err(|e| AppError::Other(e.to_string()))?
}

#[cfg(test)]
mod export_tests {
    use super::*;

    #[test]
    fn parses_ffmpeg_volumedetect_output() {
        let log = "[Parsed_volumedetect_0 @ 0x1] mean_volume: -31.2 dB\n[Parsed_volumedetect_0 @ 0x1] max_volume: -12.5 dB\n";
        assert_eq!(parse_max_volume(log), Some(-12.5));
        assert_eq!(parse_max_volume("no stats here"), None);
    }

    #[test]
    fn silent_mic_is_not_audible_but_a_tone_is() {
        let ffmpeg = media::find_tool("ffmpeg");
        if std::process::Command::new(&ffmpeg).arg("-version").output().is_err() { return; }
        let dir = std::env::temp_dir().join(format!("mtt-peak-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, src: &str| {
            let st = std::process::Command::new(&ffmpeg)
                .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", src, "-ac", "1", "-ar", "48000"])
                .arg(dir.join(name)).status().unwrap();
            assert!(st.success());
        };
        make("silent.caf", "anullsrc=r=48000:cl=mono:d=2");
        make("tone.caf", "sine=frequency=440:duration=2");
        let silent = peak_db(&dir.join("silent.caf"));
        let tone = peak_db(&dir.join("tone.caf")).expect("tone peak");
        assert!(silent.map(|p| p <= MIC_AUDIBLE_DB).unwrap_or(true), "silence read as {silent:?}");
        assert!(tone > MIC_AUDIBLE_DB, "tone read as {tone}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

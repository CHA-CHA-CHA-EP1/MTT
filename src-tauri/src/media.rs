//! Playback helpers for long recordings.
//!
//! The webview (WebKit) drops the audio track of a single long MP4 (observed: fine at 90 min,
//! no audio at 110 min) even though QuickTime/ffmpeg play it. Cutting the same streams into an
//! HLS playlist (`-c copy`, no re-encode) plays correctly with sound, so for long recordings we
//! build an HLS copy next to the original and let the player use that instead.
//!
//! The original `recording.mp4` is never modified; the HLS copy lives in `<job dir>/hls/` and is
//! removed together with the job directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Recordings longer than this are played through HLS. Deliberately below the observed
/// breaking point (between 90 and 110 minutes).
pub const LONG_RECORDING_SECS: f64 = 4800.0;

/// Give up on building HLS after this long (a stream copy normally takes a few seconds).
const HLS_BUILD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// One build at a time: concurrent opens of the same job must not clobber each other's temp dir.
static HLS_BUILD_LOCK: Mutex<()> = Mutex::new(());

/// GUI apps start with a minimal PATH, so look in the usual Homebrew locations first.
pub fn find_tool(name: &str) -> PathBuf {
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let p = Path::new(dir).join(name);
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(name)
}

/// Same output as JavaScript's `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 2);
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/// Custom URI scheme the app registers to serve HLS files to the webview.
///
/// Tauri's built-in `asset://` protocol cannot be used for HLS: it labels `.ts`/`.m3u8` files
/// as `text/html` and cuts every response at 1000 KB, so AVFoundation stalls after the first
/// segment. This scheme sends the right content types and complete ranges.
pub const MEDIA_SCHEME: &str = "mttmedia";

/// URL prefix under which the webview can fetch files of `dir` through [`MEDIA_SCHEME`]
/// (the same form `convertFileSrc(path, "mttmedia")` produces on macOS).
pub fn media_base_url(dir: &Path) -> String {
    let mut d = dir.to_string_lossy().into_owned();
    if !d.ends_with('/') {
        d.push('/');
    }
    format!("{MEDIA_SCHEME}://localhost/{}", encode_uri_component(&d))
}

pub fn content_type_for(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("m3u8") => "application/vnd.apple.mpegurl",
        Some("ts") => "video/mp2t",
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("m4a") => "audio/mp4",
        Some("aac") => "audio/aac",
        _ => "application/octet-stream",
    }
}

/// Inverse of `encodeURIComponent` (invalid sequences are left as they are).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A single `bytes=a-b` / `bytes=a-` / `bytes=-n` range, resolved against the file length.
pub fn parse_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || len == 0 {
        return None;
    }
    let (a, b) = spec.split_once('-')?;
    let (start, end) = if a.is_empty() {
        let n: u64 = b.parse().ok()?;
        (len.saturating_sub(n), len - 1)
    } else {
        let start: u64 = a.parse().ok()?;
        let end = if b.is_empty() { len - 1 } else { b.parse::<u64>().ok()?.min(len - 1) };
        (start, end)
    };
    (start <= end && start < len).then_some((start, end))
}

pub struct MediaResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub content_range: Option<String>,
    pub body: Vec<u8>,
}

impl MediaResponse {
    fn error(status: u16) -> Self {
        MediaResponse { status, content_type: "text/plain", content_range: None, body: Vec::new() }
    }
}

/// Largest single response. The biggest HLS segment seen was ~90 MB.
const MAX_RESPONSE_BYTES: u64 = 256 * 1024 * 1024;

/// Serve a file under `root` (the recordings directory) for a `mttmedia://` request.
/// `request_path` is the URI path: the percent-encoded absolute path of the file.
pub fn serve(root: &Path, request_path: &str, range: Option<&str>) -> MediaResponse {
    use std::io::{Read, Seek, SeekFrom};

    let decoded = percent_decode(request_path.trim_start_matches('/'));
    let path = Path::new(&decoded);
    if !path.is_absolute() {
        return MediaResponse::error(400);
    }
    // Only files inside the recordings directory, whatever the URL says (symlinks and `..` included).
    let (Ok(root), Ok(file_path)) = (root.canonicalize(), path.canonicalize()) else {
        return MediaResponse::error(404);
    };
    if !file_path.starts_with(&root) || !file_path.is_file() {
        return MediaResponse::error(404);
    }

    let Ok(mut file) = std::fs::File::open(&file_path) else { return MediaResponse::error(404) };
    let Ok(len) = file.metadata().map(|m| m.len()) else { return MediaResponse::error(500) };
    let content_type = content_type_for(&file_path);

    let (status, start, end, content_range) = match range.and_then(|r| parse_range(r, len)) {
        Some((start, end)) => {
            let end = end.min(start + MAX_RESPONSE_BYTES - 1);
            (206, start, end, Some(format!("bytes {start}-{end}/{len}")))
        }
        None if range.is_some() => {
            return MediaResponse { status: 416, content_type, content_range: Some(format!("bytes */{len}")), body: Vec::new() };
        }
        None => (200, 0, len.saturating_sub(1), None),
    };

    let n = if len == 0 { 0 } else { end - start + 1 };
    let mut body = Vec::with_capacity(n as usize);
    if n > 0 && (file.seek(SeekFrom::Start(start)).is_err() || file.take(n).read_to_end(&mut body).is_err()) {
        return MediaResponse::error(500);
    }
    MediaResponse { status, content_type, content_range, body }
}

/// Turn the segment names of a playlist into absolute asset URLs. Relative URLs would not
/// resolve, because the asset protocol carries the whole path as a single URL segment.
pub fn rewrite_playlist(raw: &str, base: &str) -> String {
    let mut out = String::with_capacity(raw.len() * 3);
    for line in raw.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            out.push_str(line);
        } else {
            out.push_str(base);
            out.push_str(t);
        }
        out.push('\n');
    }
    out
}

/// Does the file contain at least one audio stream?
pub fn has_audio_stream(file: &Path) -> bool {
    Command::new(find_tool("ffprobe"))
        .args(["-v", "error", "-select_streams", "a", "-show_entries", "stream=index", "-of", "csv=p=0"])
        .arg(file)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map(|o| o.status.success() && !String::from_utf8_lossy(&o.stdout).trim().is_empty())
        .unwrap_or(false)
}

/// Duration of a media file in seconds, via ffprobe.
pub fn probe_duration(file: &Path) -> Option<f64> {
    let out = Command::new(find_tool("ffprobe"))
        .args(["-v", "error", "-show_entries", "format=duration", "-of", "default=nw=1:nk=1"])
        .arg(file)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

/// The file to hand to the transcriber for the *captured* (system) audio of a job. The playback
/// copy `recording_mixed.mp4` has the microphone mixed in, so it maps back to the untouched
/// `recording.mp4`: the mic is transcribed on its own track (see `mic_track`).
pub fn transcribe_source(file_path: &str) -> String {
    let p = Path::new(file_path);
    if p.file_name().and_then(|n| n.to_str()) == Some("recording_mixed.mp4") {
        if let Some(original) = p.parent().map(|d| d.join("recording.mp4")) {
            if original.is_file() {
                return original.to_string_lossy().into_owned();
            }
        }
    }
    file_path.to_owned()
}

/// The separately recorded microphone of a job: `(mic.caf path, offset in seconds of its first
/// sample from the start of the recording)`. None when the job has no mic recording.
pub fn mic_track(file_path: &str) -> Option<(String, f64)> {
    let dir = Path::new(file_path).parent()?;
    let mic = dir.join("mic.caf");
    if !mic.is_file() { return None; }
    let offset = std::fs::read_to_string(dir.join("mic.json")).ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| v.get("start_offset").and_then(|o| o.as_f64()))
        .or_else(|| {
            // Older recordings: the mic is assumed to have run until the end.
            let rec = probe_duration(Path::new(&transcribe_source(file_path)))?;
            let m = probe_duration(&mic)?;
            Some((rec - m).max(0.0))
        })?;
    Some((mic.to_string_lossy().into_owned(), offset.max(0.0)))
}

fn playlist_complete(raw: &Path) -> bool {
    std::fs::read_to_string(raw).map(|s| s.contains("#EXT-X-ENDLIST")).unwrap_or(false)
}

/// Run ffmpeg to completion, killing it if it exceeds `timeout`.
pub fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<(), String> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start ffmpeg: {e}"))?;
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() { Ok(()) } else { Err(format!("ffmpeg exited with {status}")) };
            }
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("ffmpeg timed out".into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(format!("ffmpeg wait failed: {e}")),
        }
    }
}

/// Build (if missing) the HLS copy of `file` and return the playlist path to hand to the player.
pub fn ensure_hls(file: &Path) -> Result<PathBuf, String> {
    let job_dir = file.parent().ok_or("recording has no parent directory")?;
    let hls_dir = job_dir.join("hls");
    let raw = hls_dir.join("raw.m3u8");

    let _guard = HLS_BUILD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    if !playlist_complete(&raw) {
        let tmp = job_dir.join("hls.tmp");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| format!("cannot create {}: {e}", tmp.display()))?;

        let mut cmd = Command::new(find_tool("ffmpeg"));
        cmd.args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(file)
            .args(["-c", "copy", "-f", "hls", "-hls_time", "30", "-hls_playlist_type", "vod", "-hls_segment_type", "mpegts"])
            .arg("-hls_segment_filename")
            .arg(tmp.join("seg_%04d.ts"))
            .arg(tmp.join("raw.m3u8"));

        if let Err(e) = run_with_timeout(cmd, HLS_BUILD_TIMEOUT) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err(e);
        }
        if !playlist_complete(&tmp.join("raw.m3u8")) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Err("ffmpeg produced an incomplete playlist".into());
        }
        let _ = std::fs::remove_dir_all(&hls_dir);
        std::fs::rename(&tmp, &hls_dir).map_err(|e| format!("cannot publish hls dir: {e}"))?;
    }

    // Rewritten on every call so the URLs always match where the data directory is now.
    let raw_text = std::fs::read_to_string(&raw).map_err(|e| format!("cannot read playlist: {e}"))?;
    let index = hls_dir.join("index.m3u8");
    std::fs::write(&index, rewrite_playlist(&raw_text, &media_base_url(&hls_dir)))
        .map_err(|e| format!("cannot write playlist: {e}"))?;
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_like_encode_uri_component() {
        assert_eq!(encode_uri_component("/a b/c.d"), "%2Fa%20b%2Fc.d");
        assert_eq!(encode_uri_component("เสียง"), "%E0%B9%80%E0%B8%AA%E0%B8%B5%E0%B8%A2%E0%B8%87");
        assert_eq!(encode_uri_component("a-b_c.d!~*'()"), "a-b_c.d!~*'()");
    }

    #[test]
    fn base_url_matches_convert_file_src() {
        let b = media_base_url(Path::new("/Users/x/Library/Application Support/com.mtt.app/recordings/ab/hls"));
        assert_eq!(
            b,
            "mttmedia://localhost/%2FUsers%2Fx%2FLibrary%2FApplication%20Support%2Fcom.mtt.app%2Frecordings%2Fab%2Fhls%2F"
        );
    }

    #[test]
    fn decode_roundtrips_encode() {
        for s in ["/Users/x/Application Support/a.b/seg_0001.ts", "/เสียง/ไฟล์.ts", "plain", "100%"] {
            assert_eq!(percent_decode(&encode_uri_component(s)), s);
        }
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
    }

    #[test]
    fn content_types_for_hls() {
        assert_eq!(content_type_for(Path::new("a/index.m3u8")), "application/vnd.apple.mpegurl");
        assert_eq!(content_type_for(Path::new("a/seg_0001.ts")), "video/mp2t");
        assert_eq!(content_type_for(Path::new("a/recording.mp4")), "video/mp4");
    }

    #[test]
    fn range_parsing() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=5-1", 100), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 100), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    #[test]
    fn serves_full_ranges_and_blocks_escapes() {
        let root = std::env::temp_dir().join(format!("mtt-serve-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("job")).unwrap();
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect(); // 5 MB, > the old 1000 KB cap
        let seg = root.join("job").join("seg_0000.ts");
        std::fs::write(&seg, &data).unwrap();
        let outside = std::env::temp_dir().join(format!("mtt-outside-{}.ts", std::process::id()));
        std::fs::write(&outside, b"secret").unwrap();

        let url = |p: &Path| format!("/{}", encode_uri_component(&p.to_string_lossy()));

        // open-ended range returns everything, not just the first 1000 KB
        let r = serve(&root, &url(&seg), Some("bytes=0-"));
        assert_eq!((r.status, r.body.len(), r.content_type), (206, data.len(), "video/mp2t"));
        assert_eq!(r.content_range.as_deref(), Some("bytes 0-4999999/5000000"));
        assert_eq!(r.body, data);
        // middle range
        let r = serve(&root, &url(&seg), Some("bytes=1000-1999"));
        assert_eq!(r.body, data[1000..2000]);
        // no range header: whole file, 200
        let r = serve(&root, &url(&seg), None);
        assert_eq!((r.status, r.body.len()), (200, data.len()));
        // unsatisfiable
        assert_eq!(serve(&root, &url(&seg), Some("bytes=9999999-")).status, 416);
        // outside the root, traversal, relative, missing
        assert_eq!(serve(&root, &url(&outside), None).status, 404);
        let trav = root.join("job").join("..").join("..").join(outside.file_name().unwrap());
        assert_eq!(serve(&root, &url(&trav), None).status, 404);
        assert_eq!(serve(&root, "/relative%2Fpath.ts", None).status, 400);
        assert_eq!(serve(&root, &url(&root.join("job").join("nope.ts")), None).status, 404);

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn playlist_only_rewrites_segment_lines() {
        let raw = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:30.0,\nseg_0000.ts\n#EXTINF:5.0,\nseg_0001.ts\n#EXT-X-ENDLIST\n";
        let out = rewrite_playlist(raw, "asset://localhost/B%2F");
        assert!(out.contains("#EXTM3U\n"));
        assert!(out.contains("asset://localhost/B%2Fseg_0000.ts\n"));
        assert!(out.contains("asset://localhost/B%2Fseg_0001.ts\n"));
        assert!(out.contains("#EXT-X-ENDLIST\n"));
        assert!(!out.contains("\nseg_0000.ts"));
    }

    #[test]
    fn threshold_is_below_observed_failure() {
        // 90 min played fine, 110 min did not.
        assert!(LONG_RECORDING_SECS < 110.0 * 60.0);
        assert!(LONG_RECORDING_SECS <= 90.0 * 60.0);
    }

    #[test]
    fn builds_hls_from_a_real_clip() {
        let ffmpeg = find_tool("ffmpeg");
        if Command::new(&ffmpeg).arg("-version").output().is_err() {
            return; // ffmpeg not installed here
        }
        let dir = std::env::temp_dir().join(format!("mtt-hls-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("recording.mp4");
        let ok = Command::new(&ffmpeg)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=size=320x180:rate=10", "-f", "lavfi", "-i", "sine=frequency=440",
                   "-t", "70", "-g", "10", "-c:v", "libx264", "-c:a", "aac", "-shortest"])
            .arg(&clip)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "could not create test clip");

        let index = ensure_hls(&clip).expect("hls build");
        let text = std::fs::read_to_string(&index).unwrap();
        assert!(text.contains("#EXT-X-ENDLIST"));
        assert!(text.contains("mttmedia://localhost/"));
        assert!(text.matches("seg_").count() >= 2, "70s at 30s segments should give 3 segments: {text}");
        assert!(has_audio_stream(&clip));
        // original untouched, second call reuses the build
        assert!(clip.exists());
        let again = ensure_hls(&clip).unwrap();
        assert_eq!(index, again);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

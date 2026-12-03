use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use tauri_plugin_store::StoreExt;
use tokio_util::sync::CancellationToken;

use crate::commands::settings::AiConfig;
use crate::db::queries;
use crate::error::AppError;
use crate::state::AppState;

#[derive(Serialize, Deserialize, Clone)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

fn extract_chunk_text(json: &serde_json::Value, provider: &str) -> Option<String> {
    if provider == "anthropic" {
        json.pointer("/delta/text").and_then(|v| v.as_str()).map(String::from)
    } else {
        json.pointer("/choices/0/delta/content").and_then(|v| v.as_str()).map(String::from)
    }
}

/// Everything the assistant is told about the meeting, re-read from the DB on every question.
struct MeetingContext {
    title: String,
    /// The meeting is still being recorded, so the transcript is incomplete.
    in_progress: bool,
    /// The user's own notes, as plain text. Empty when there are none.
    notes: String,
    transcript: String,
}

fn build_system_prompt(c: &MeetingContext) -> String {
    let mut p = String::from(
        "You are an assistant helping someone during or after a meeting. \
Answer using the meeting information below.\n\n\
Rules:\n\
- The transcript is produced automatically by speech recognition, so names, technical terms \
and acronyms may be misheard. If a term looks wrong, say what it probably is.\n\
- If the answer is in the meeting, say so and point to where it came up. \
If it is not in the meeting, say that plainly first, then (separately) give a general \
explanation and label it as general knowledge. Never invent what was said.\n\
- Prefer the user's notes for context about what the meeting is about.\n\
- Answer concisely, in the same language as the user's question.\n",
    );
    if c.in_progress {
        p.push_str(
            "- The meeting is still in progress. The transcript is partial and the most recent \
moments may not be transcribed yet.\n",
        );
    }
    if !c.title.trim().is_empty() {
        p.push_str(&format!("\nMeeting title: {}\n", c.title.trim()));
    }
    if !c.notes.trim().is_empty() {
        p.push_str(&format!("\n---USER NOTES---\n{}\n---END NOTES---\n", c.notes.trim()));
    }
    if c.transcript.trim().is_empty() {
        p.push_str(
            "\n---TRANSCRIPT---\n(Nothing has been transcribed yet.)\n---END TRANSCRIPT---\n",
        );
    } else {
        p.push_str(&format!("\n---TRANSCRIPT---\n{}\n---END TRANSCRIPT---\n", c.transcript));
    }
    p
}

/// Notes are stored as editor HTML; the model only needs the text.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut tag = String::new();
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => { in_tag = true; tag.clear(); }
            '>' if in_tag => {
                in_tag = false;
                let t = tag.trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase();
                let closing = tag.starts_with('/');
                if t == "br" || (closing && matches!(t.as_str(), "p" | "li" | "h1" | "h2" | "h3" | "blockquote" | "pre")) {
                    if !out.ends_with('\n') { out.push('\n'); }
                } else if t == "li" && !closing {
                    out.push_str("- ");
                }
            }
            _ if in_tag => tag.push(ch),
            _ => out.push(ch),
        }
    }
    let out = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    // collapse runs of blank lines
    let mut lines: Vec<&str> = Vec::new();
    for l in out.lines() {
        let l = l.trim_end();
        if l.is_empty() && lines.last().map(|x| x.is_empty()).unwrap_or(true) { continue; }
        lines.push(l);
    }
    lines.join("\n").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_to_text_keeps_structure() {
        let t = html_to_text("<h1>Plan</h1><p>DPD &amp; billing</p><ul><li><p>one</p></li><li><p>two</p></li></ul>");
        assert_eq!(t, "Plan\nDPD & billing\n- one\n- two");
    }

    #[test]
    fn prompt_handles_missing_context() {
        let p = build_system_prompt(&MeetingContext {
            title: String::new(), in_progress: true, notes: String::new(), transcript: String::new(),
        });
        assert!(p.contains("Nothing has been transcribed yet"));
        assert!(p.contains("still in progress"));
        assert!(!p.contains("USER NOTES"));
        assert!(!p.contains("Meeting title"));
    }

    #[test]
    fn prompt_includes_notes_and_transcript() {
        let p = build_system_prompt(&MeetingContext {
            title: "Collections sync".into(), in_progress: false,
            notes: "DPD = days past due?".into(), transcript: "we talked about DPD".into(),
        });
        assert!(p.contains("Collections sync"));
        assert!(p.contains("DPD = days past due?"));
        assert!(p.contains("we talked about DPD"));
        assert!(!p.contains("still in progress"));
    }
}

#[tauri::command]
pub async fn chat_with_transcript(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    job_id: String,
    model: String,
    messages: Vec<ChatMessage>,
) -> Result<(), AppError> {
    let ai_config = {
        let store = app.store("settings.json").map_err(|e| AppError::Other(e.to_string()))?;
        store
            .get("ai_config")
            .and_then(|v| serde_json::from_value::<AiConfig>(v).ok())
            .ok_or_else(|| AppError::Other("AI not configured".to_string()))?
    };

    let config = AiConfig { model, ..ai_config };

    let context = {
        let conn = state.db.get()?;
        let transcript = queries::get_segments_text(&conn, &job_id).map_err(|e| AppError::Db(e.to_string()))?;
        let job = queries::get_job(&conn, &job_id).map_err(|e| AppError::Db(e.to_string()))?;
        MeetingContext {
            title: job.as_ref().and_then(|j| j.title.clone().or_else(|| j.recording_window.clone())).unwrap_or_default(),
            in_progress: job.as_ref().map(|j| j.status == "recording").unwrap_or(false),
            notes: job.and_then(|j| j.notes).map(|n| html_to_text(&n)).unwrap_or_default(),
            transcript,
        }
    };

    // Clone out of state to avoid holding State<'_> across .await
    let ai_cancels = Arc::clone(&state.ai_cancels);

    let cancel_token = CancellationToken::new();
    ai_cancels.lock().unwrap().insert(job_id.clone(), cancel_token.clone());

    let result = do_chat_stream(&app, &job_id, &config, &context, messages, cancel_token).await;

    ai_cancels.lock().unwrap().remove(&job_id);

    result
}

async fn do_chat_stream(
    app: &AppHandle,
    job_id: &str,
    config: &AiConfig,
    context: &MeetingContext,
    messages: Vec<ChatMessage>,
    cancel_token: CancellationToken,
) -> Result<(), AppError> {
    let system = build_system_prompt(context);

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| AppError::Other(e.to_string()))?;

    let base = config.effective_base_url();

    let api_messages: Vec<serde_json::Value> = messages
        .iter()
        .map(|m| serde_json::json!({ "role": m.role, "content": m.content }))
        .collect();

    let mut body = serde_json::json!({
        "model": config.model,
        "stream": true,
        "messages": api_messages,
    });
    // Anthropic requires max_tokens; OpenAI-compatible APIs don't, and omitting it
    // keeps reasoning models from being cut off mid-thought.
    if config.provider == "anthropic" {
        body["max_tokens"] = serde_json::json!(16384);
    }

    let req = if config.provider == "anthropic" {
        body["system"] = serde_json::json!(system);
        client
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", &config.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
    } else {
        // prepend system message for OpenAI-compatible
        let mut msgs = vec![serde_json::json!({ "role": "system", "content": system })];
        msgs.extend(api_messages);
        body["messages"] = serde_json::json!(msgs);
        client
            .post(format!("{base}/v1/chat/completions"))
            .bearer_auth(&config.api_key)
            .json(&body)
    };

    let resp = config
        .with_extra_headers(req)
        .header("content-type", "application/json")
        .send()
        .await
        .map_err(|e| AppError::Other(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_default();
        return Err(AppError::Other(format!("HTTP {}: {}", status.as_u16(), text)));
    }

    let mut buffer = String::new();
    let mut resp = resp;

    loop {
        let maybe_bytes = tokio::select! {
            result = resp.chunk() => result.map_err(|e| AppError::Other(e.to_string()))?,
            _ = cancel_token.cancelled() => {
                app.emit("chat:cancelled", serde_json::json!({ "job_id": job_id })).ok();
                return Ok(());
            }
            _ = tokio::time::sleep(Duration::from_secs(60)) => {
                return Err(AppError::Other("AI response timed out (no data for 60s)".to_string()));
            }
        };

        match maybe_bytes {
            None => break,
            Some(bytes) => {
                buffer.push_str(&String::from_utf8_lossy(&bytes));
                loop {
                    match buffer.find('\n') {
                        None => break,
                        Some(pos) => {
                            let line = buffer[..pos].trim().to_string();
                            buffer = buffer[pos + 1..].to_string();
                            if !line.starts_with("data: ") { continue; }
                            let data = &line[6..];
                            if data == "[DONE]" { break; }
                            if let Ok(json) = serde_json::from_str::<serde_json::Value>(data) {
                                if let Some(text) = extract_chunk_text(&json, &config.provider) {
                                    app.emit("chat:chunk", serde_json::json!({ "job_id": job_id, "text": text })).ok();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    app.emit("chat:done", serde_json::json!({ "job_id": job_id })).ok();
    Ok(())
}

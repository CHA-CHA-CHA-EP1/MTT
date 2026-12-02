use tauri::{AppHandle, Emitter};
use tauri_plugin_store::StoreExt;

use crate::commands::settings::AiConfig;
use crate::db::queries;
use crate::error::AppError;
use crate::state::AppState;

// Small batches keep each request short enough to stay under gateway timeouts
// (reasoning models can take a long time per call).
const BATCH_SIZE: usize = 8;
const MAX_RETRIES: usize = 2;

fn build_prompt(instruction: &str) -> String {
    let base = "You are a transcript correction assistant. Fix grammar, spelling, punctuation, and proper nouns.\n\nRules:\n- Return ONLY valid JSON: {\"corrections\": [{\"id\": <number>, \"corrected\": \"<text>\"}, ...]}\n- Same number of items as input\n- Keep the same language and meaning\n- Do not merge or split segments\n- Fix obvious transcription errors only";
    if instruction.trim().is_empty() {
        base.to_string()
    } else {
        format!("{}\n\nAdditional instructions: {}", base, instruction)
    }
}

async fn call_ai(
    client: &reqwest::Client,
    config: &AiConfig,
    system_prompt: &str,
    user_content: &str,
) -> Result<String, AppError> {
    let base = config.effective_base_url();
    let mut body = serde_json::json!({
        "model": config.model,
        "messages": [
            { "role": "user", "content": format!("{}\n\nInput segments:\n{}", system_prompt, user_content) }
        ]
    });

    let req = if config.provider == "anthropic" {
        // Anthropic requires max_tokens; OpenAI-compatible APIs don't, and omitting it
        // keeps reasoning models from burning the budget on thinking (empty content).
        body["max_tokens"] = serde_json::json!(16384);
        body["system"] = serde_json::json!("You are a helpful assistant that always responds with valid JSON.");
        client
            .post(format!("{base}/v1/messages"))
            .header("x-api-key", &config.api_key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
    } else {
        body["response_format"] = serde_json::json!({ "type": "json_object" });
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
    let text = resp.text().await.map_err(|e| AppError::Other(e.to_string()))?;

    if !status.is_success() {
        return Err(AppError::Other(format!("HTTP {}: {}", status.as_u16(), text)));
    }

    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| AppError::Other(e.to_string()))?;

    let finish_reason = json
        .pointer("/choices/0/finish_reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let had_reasoning = json
        .pointer("/choices/0/message/reasoning_content")
        .and_then(|v| v.as_str())
        .is_some_and(|t| !t.is_empty());

    let content = if config.provider == "anthropic" {
        json.pointer("/content/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    } else {
        json.pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };

    // Drop any <think>...</think> block some reasoning models inline in content.
    let content = match (content.find("<think>"), content.find("</think>")) {
        (Some(a), Some(b)) if b > a => format!("{}{}", &content[..a], &content[b + 8..]),
        _ => content,
    };

    if content.trim().is_empty() {
        let mut why = String::from("AI returned an empty response.");
        if had_reasoning {
            why.push_str(" The model only produced reasoning output — try a non-reasoning model.");
        }
        if !finish_reason.is_empty() {
            why.push_str(&format!(" finish_reason={finish_reason}."));
        }
        return Err(AppError::Other(why));
    }

    Ok(content)
}

#[tauri::command]
pub async fn correct_transcript(
    app: AppHandle,
    state: tauri::State<'_, AppState>,
    job_id: String,
    model: String,
    instruction: String,
) -> Result<(), AppError> {
    let ai_config = {
        let store = app
            .store("settings.json")
            .map_err(|e| AppError::Other(e.to_string()))?;
        store
            .get("ai_config")
            .and_then(|v| serde_json::from_value::<AiConfig>(v).ok())
            .ok_or_else(|| AppError::Other("AI not configured".to_string()))?
    };

    let config = AiConfig { model, ..ai_config };

    let segments = {
        let conn = state.db.get()?;
        queries::get_segments(&conn, &job_id)
            .map_err(|e| AppError::Db(e.to_string()))?
    };

    if segments.is_empty() {
        return Err(AppError::Other("No segments found".to_string()));
    }

    let total_batches = (segments.len() + BATCH_SIZE - 1) / BATCH_SIZE;
    let system_prompt = build_prompt(&instruction);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|e| AppError::Other(e.to_string()))?;
    let mut corrected_count = 0usize;
    let mut skipped_count = 0usize;

    for (batch_idx, batch) in segments.chunks(BATCH_SIZE).enumerate() {
        app.emit(
            "correction:progress",
            serde_json::json!({
                "job_id": job_id,
                "current": batch_idx + 1,
                "total": total_batches,
            }),
        )
        .ok();

        let input: Vec<serde_json::Value> = batch
            .iter()
            .map(|s| serde_json::json!({ "id": s.id, "text": s.corrected_text.as_ref().unwrap_or(&s.text) }))
            .collect();

        let user_content = serde_json::to_string(&input).unwrap();

        let mut attempt = 0;
        let result = loop {
            match call_ai(&client, &config, &system_prompt, &user_content).await {
                Err(e) if attempt < MAX_RETRIES && {
                    let m = e.to_string();
                    m.contains("HTTP 502") || m.contains("HTTP 503") || m.contains("HTTP 504")
                } => {
                    attempt += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                }
                other => break other,
            }
        };
        let raw = match result {
            Ok(r) => r,
            Err(e) => {
                app.emit(
                    "correction:error",
                    serde_json::json!({ "job_id": job_id, "message": e.to_string() }),
                )
                .ok();
                return Err(e);
            }
        };

        // Strip markdown code fences if present (e.g. ```json ... ```)
        let json_str = {
            let trimmed = raw.trim();
            if let Some(inner) = trimmed.strip_prefix("```json").or_else(|| trimmed.strip_prefix("```")) {
                inner.trim_end_matches("```").trim()
            } else {
                trimmed
            }
        };

        // Parse JSON response
        match serde_json::from_str::<serde_json::Value>(json_str) {
            Ok(parsed) => {
                if let Some(corrections) = parsed["corrections"].as_array() {
                    let valid_ids: std::collections::HashSet<i64> =
                        batch.iter().map(|s| s.id).collect();

                    let conn = state.db.get()?;
                    for item in corrections {
                        let id = item["id"].as_i64().unwrap_or(-1);
                        let corrected = item["corrected"].as_str().unwrap_or("");
                        if id >= 0 && !corrected.is_empty() && valid_ids.contains(&id) {
                            match queries::set_segment_correction_guarded(&conn, id, &job_id, corrected) {
                                Ok(n) if n > 0 => corrected_count += 1,
                                _ => skipped_count += 1, // blocked: user already edited this segment
                            }
                        }
                    }
                } else {
                    app.emit("correction:debug", serde_json::json!({ "raw": &json_str[..json_str.len().min(500)] })).ok();
                }
            }
            Err(e) => {
                app.emit("correction:debug", serde_json::json!({ "parse_error": e.to_string(), "raw": &json_str[..json_str.len().min(500)] })).ok();
            }
        }
    }

    app.emit(
        "correction:done",
        serde_json::json!({ "job_id": job_id, "corrected_count": corrected_count, "skipped_count": skipped_count }),
    )
    .ok();

    Ok(())
}

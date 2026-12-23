pub mod tools;

use std::collections::HashMap;

use serde_json::Value;

use crate::deepseek::auth::Account;
use crate::deepseek::client::DeepSeekClient;
use crate::error::AppError;
use tools::{parse_tools, system_prompt};

pub struct Prepared {
    pub prompt: String,
    pub ref_file_ids: Vec<String>,
    pub thinking: bool,
    pub search: bool,
    pub model: String,
}

pub async fn prepare(
    body: &Value,
    ds: &DeepSeekClient,
    acc: &Account,
    default_model: &str,
) -> Result<Prepared, AppError> {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or(default_model)
        .to_string();
    let lower = model.to_ascii_lowercase();

    let tool_specs = parse_tools(body.get("tools"));

    let messages = body
        .get("messages")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return Err(AppError::BadRequest("messages[] is required".into()));
    }

    struct ParsedTurn {
        role: String,
        text: String,
        files: Vec<String>,
        tool_call_id: Option<String>,
        tool_name: Option<String>,
    }

    let mut system: Vec<String> = Vec::new();
    let mut parsed_turns: Vec<ParsedTurn> = Vec::with_capacity(messages.len());
    // tool_call_id -> function name, so role:"tool" turns stay attributable
    let mut call_names: HashMap<String, String> = HashMap::new();

    for msg in &messages {
        let role = msg
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let mut text = String::new();
        let mut msg_files: Vec<String> = Vec::new();
        extract_parts(msg.get("content"), &mut text, &mut msg_files);
        let text = text.trim().to_string();

        let mut call_line = String::new();
        if role == "assistant" {
            if let Some(calls) = msg.get("tool_calls").and_then(|v| v.as_array()) {
                for c in calls {
                    let name = c
                        .pointer("/function/name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool");
                    let args = c
                        .pointer("/function/arguments")
                        .and_then(|v| v.as_str())
                        .unwrap_or("{}");
                    if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                        call_names.insert(id.to_string(), name.to_string());
                    }
                    call_line.push_str(&format!(
                        "\n[assistant called tool `{name}` with arguments {args}]"
                    ));
                }
            }
        }
        let tool_call_id = msg
            .get("tool_call_id")
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let tool_name = msg
            .get("name")
            .and_then(|v| v.as_str())
            .or_else(|| {
                tool_call_id
                    .as_deref()
                    .and_then(|id| call_names.get(id).map(|s| s.as_str()))
            })
            .map(ToString::to_string);
        let full_text = if call_line.is_empty() {
            text
        } else {
            format!("{text}{call_line}")
        };
        parsed_turns.push(ParsedTurn {
            role,
            text: full_text,
            files: msg_files,
            tool_call_id,
            tool_name,
        });
    }

    // Bind ref_file_ids only to the active message (latest user turn if it has files,
    // otherwise the most recent turn with files) so DeepSeek never confuses old screenshots.
    let is_user_role = |role: &str| {
        !matches!(role, "system" | "developer" | "assistant" | "tool" | "function")
    };
    let last_user_idx = parsed_turns
        .iter()
        .enumerate()
        .rev()
        .find(|(_, t)| is_user_role(&t.role))
        .map(|(i, _)| i);
    let user_turn_count = parsed_turns
        .iter()
        .filter(|t| is_user_role(&t.role))
        .count();
    let active_attach_idx = match last_user_idx {
        Some(idx) if !parsed_turns[idx].files.is_empty() => Some(idx),
        _ => parsed_turns
            .iter()
            .enumerate()
            .rev()
            .find(|(_, t)| !t.files.is_empty())
            .map(|(i, _)| i),
    };

    let mut convo = String::new();
    let mut active_attachments: Vec<String> = Vec::new();
    for (idx, turn) in parsed_turns.into_iter().enumerate() {
        let ParsedTurn {
            role,
            text,
            files: msg_files,
            tool_call_id,
            tool_name,
        } = turn;
        let file_count = msg_files.len();
        let is_active = active_attach_idx == Some(idx);
        if is_active {
            active_attachments = msg_files;
        }
        match role.as_str() {
            "system" | "developer" => {
                if !text.is_empty() {
                    system.push(text);
                }
            }
            "assistant" => {
                if !text.trim().is_empty() {
                    convo.push_str(&format!("Assistant: {}\n\n", text.trim()));
                }
            }
            "tool" | "function" => {
                let name = tool_name.as_deref().unwrap_or("tool");
                match tool_call_id.as_deref() {
                    Some(id) => {
                        convo.push_str(&format!("Tool result ({name}, id={id}): {text}\n\n"))
                    }
                    None => convo.push_str(&format!("Tool result ({name}): {text}\n\n")),
                }
            }
            _ => {
                let mut turn_text = text;
                if file_count > 0 && !is_active {
                    let note = format!(
                        "[Earlier turn attached {file_count} file(s) — already addressed in earlier reply]"
                    );
                    if turn_text.is_empty() {
                        turn_text = note;
                    } else {
                        turn_text = format!("{turn_text}\n{note}");
                    }
                } else if file_count > 0 && is_active && user_turn_count > 1 && last_user_idx == Some(idx) {
                    let note = format!(
                        "[Attached {file_count} NEW file(s) to this latest message — focus your answer on these newly attached file(s), not earlier turns]"
                    );
                    if turn_text.is_empty() {
                        turn_text = note;
                    } else {
                        turn_text = format!("{turn_text}\n\n{note}");
                    }
                }
                if !turn_text.is_empty() {
                    convo.push_str(&format!("User: {}\n\n", turn_text));
                }
            }
        }
    }

    // tool schemas go into the system prompt
    if !tool_specs.is_empty() {
        system.push(system_prompt(&tool_specs));
    }

    let mut prompt = String::new();
    if !system.is_empty() {
        prompt.push_str(&system.join("\n\n"));
        prompt.push_str("\n\n");
    }
    prompt.push_str(convo.trim_end());

    // explicit file ids from the caller
    let mut ref_file_ids: Vec<String> = Vec::new();
    for key in ["ref_file_ids", "file_ids"] {
        if let Some(arr) = body.get(key).and_then(|v| v.as_array()) {
            for id in arr {
                if let Some(s) = id.as_str() {
                    ref_file_ids.push(s.to_string());
                }
            }
        }
    }

    // images / files from the active message only -> upload
    for (idx, item) in active_attachments.iter().enumerate() {
        if let Some(id) = item.strip_prefix("id:") {
            ref_file_ids.push(id.to_string());
            continue;
        }
        let (mime, bytes) = ds
            .download(item)
            .await
            .map_err(|e| AppError::BadRequest(format!("attachment {idx}: {e}")))?;
        let filename = filename_for(&mime, idx);
        let id = ds
            .upload_file(acc, filename, mime.clone(), bytes)
            .await
            .map_err(AppError::from)?;
        ref_file_ids.push(id);
    }

    if prompt.trim().is_empty() {
        if ref_file_ids.is_empty() {
            return Err(AppError::BadRequest(
                "messages[] produced an empty prompt".into(),
            ));
        }
        // attachment-only turn (e.g. a single image)
        prompt.push_str("Please look at the attached file and respond.");
    }

    let thinking = body
        .get("thinking")
        .or_else(|| body.get("reasoning"))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| {
            lower.contains("reason") || lower.contains("think") || lower.contains("r1")
        });

    let search = body
        .get("search")
        .or_else(|| body.get("web_search"))
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| lower.contains("search") || lower.contains("web"));

    Ok(Prepared {
        prompt,
        ref_file_ids,
        thinking,
        search,
        model,
    })
}

fn extract_parts(content: Option<&Value>, text: &mut String, files: &mut Vec<String>) {
    let Some(content) = content else { return };
    match content {
        Value::String(s) => text.push_str(s),
        Value::Array(parts) => {
            for part in parts {
                let ty = part.get("type").and_then(|v| v.as_str()).unwrap_or("text");
                match ty {
                    "text" | "input_text" => {
                        if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            text.push_str(t);
                        }
                    }
                    "image_url" => {
                        let url = part
                            .pointer("/image_url/url")
                            .and_then(|v| v.as_str())
                            .or_else(|| part.get("image_url").and_then(|v| v.as_str()));
                        if let Some(u) = url {
                            files.push(u.to_string());
                        }
                    }
                    "file" | "input_file" => {
                        let f = part.get("file").unwrap_or(part);
                        if let Some(id) = f.get("file_id").and_then(|v| v.as_str()) {
                            files.push(format!("id:{id}"));
                        }
                        if let Some(d) = f.get("file_data").and_then(|v| v.as_str()) {
                            files.push(d.to_string());
                        }
                        if let Some(t) = f.get("text").and_then(|v| v.as_str()) {
                            text.push_str(t);
                        }
                    }
                    _ => {
                        if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                            text.push_str(t);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn filename_for(mime: &str, idx: usize) -> String {
    let ext = match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/csv" => "csv",
        "application/json" => "json",
        _ => "bin",
    };
    format!("upload-{idx}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::deepseek::auth::AccountSpec;
    use serde_json::json;
    use std::sync::Arc;

    fn mock_client_and_account() -> (DeepSeekClient, Account) {
        let cfg = Arc::new(Config {
            host: "127.0.0.1".into(),
            port: 0,
            api_keys: Vec::new(),
            admin_key: None,
            upstream: "http://127.0.0.1:9".into(),
            user_agent: "ua".into(),
            app_version: "1".into(),
            client_version: "1".into(),
            completion_path: "/api/v0/chat/completion".into(),
            pow_enabled: false,
            reuse_session: false,
            delete_session: true,
            accounts_file: "accounts.mock.json".into(),
            default_model: "deepseek-chat".into(),
        });
        let ds = DeepSeekClient::new(cfg).unwrap();
        let acc = Account::new(
            AccountSpec {
                name: "test".into(),
                cookie: String::new(),
                token: Some("tok".into()),
                source: "manual".into(),
                profile: String::new(),
                email: String::new(),
            },
            0,
        );
        (ds, acc)
    }

    #[tokio::test]
    async fn multi_turn_attachments_only_bind_latest_turn_and_mark_older_turns() {
        let (ds, acc) = mock_client_and_account();
        let body = json!({
            "model": "deepseek-chat",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "SS 1" },
                        { "type": "file", "file": { "file_id": "f1" } }
                    ]
                },
                { "role": "assistant", "content": "Ringkasan 1" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "SS 2" },
                        { "type": "file", "file": { "file_id": "f2" } }
                    ]
                },
                { "role": "assistant", "content": "Ringkasan 2" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "SS 3 terbaru" },
                        { "type": "file", "file": { "file_id": "f3" } }
                    ]
                }
            ]
        });
        let prepared = prepare(&body, &ds, &acc, "deepseek-chat").await.unwrap();
        assert_eq!(prepared.ref_file_ids, vec!["f3".to_string()]);
        assert_eq!(
            prepared
                .prompt
                .matches("[Earlier turn attached 1 file(s)")
                .count(),
            2
        );
        assert!(prepared
            .prompt
            .contains("[Attached 1 NEW file(s) to this latest message"));
    }

    #[tokio::test]
    async fn follow_up_without_new_attachment_keeps_only_most_recent_file_turn() {
        let (ds, acc) = mock_client_and_account();
        let body = json!({
            "model": "deepseek-chat",
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "SS 1" },
                        { "type": "file", "file": { "file_id": "f1" } }
                    ]
                },
                { "role": "assistant", "content": "Ringkasan 1" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "SS 2" },
                        { "type": "file", "file": { "file_id": "f2" } }
                    ]
                },
                { "role": "assistant", "content": "Ringkasan 2" },
                { "role": "user", "content": "Apa maksud kalimat terakhir di gambar tadi?" }
            ]
        });
        let prepared = prepare(&body, &ds, &acc, "deepseek-chat").await.unwrap();
        assert_eq!(prepared.ref_file_ids, vec!["f2".to_string()]);
        assert_eq!(
            prepared
                .prompt
                .matches("[Earlier turn attached 1 file(s)")
                .count(),
            1
        );
        assert!(!prepared
            .prompt
            .contains("[Attached 1 NEW file(s) to this latest message"));
    }
}

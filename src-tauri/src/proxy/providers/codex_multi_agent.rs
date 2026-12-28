//! Provider-boundary compatibility for Codex Multi-Agent V2 messages.

use crate::proxy::error::ProxyError;
use base64::Engine as _;
use serde_json::{json, Value};

const UNAVAILABLE_REPORT: &str = "[An earlier subagent report is unavailable. Do not infer its result; verify it independently if needed.]";

fn rejected_report_id(error: &str) -> Option<String> {
    let body: Value = serde_json::from_str(&error[error.find('{')?..]).ok()?;
    let error = body.get("error")?;
    if error["code"] != "invalid_encrypted_content" {
        return None;
    }
    let id = error["message"]
        .as_str()?
        .strip_prefix("The encrypted content for item ")?
        .strip_suffix(concat!(
            " could not be verified. Reason: encrypted content hydration failed: ",
            "Encrypted content could not be decrypted or parsed."
        ))?;
    uuid::Uuid::parse_str(id.strip_prefix("amsg_")?).ok()?;
    Some(id.to_owned())
}

// Only a reply from a child to its parent can be historical context. Never
// substitute a placeholder for the assignment that a child is meant to execute.
fn is_child_report(item: &Value) -> bool {
    let (Some(author), Some(recipient)) = (item["author"].as_str(), item["recipient"].as_str())
    else {
        return false;
    };
    item["type"] == "agent_message"
        && (recipient == "/root" || recipient.starts_with("/root/"))
        && author
            .strip_prefix(recipient)
            .and_then(|s| s.strip_prefix('/'))
            .is_some_and(|child| !child.is_empty() && !child.contains('/'))
}

// The history also includes the parent's earlier calls. Do not export those
// opaque arguments to another provider or unpair them from their outputs.
fn project_prior_agent_call(item: &mut Value) -> bool {
    if item["type"] != "function_call"
        || item["namespace"] != "agents"
        || !matches!(
            item["name"].as_str(),
            Some("spawn_agent" | "send_message" | "followup_task")
        )
    {
        return false;
    }
    let Some(mut args) = item["arguments"]
        .as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return false;
    };
    if !args["message"]
        .as_str()
        .is_some_and(looks_like_codex_fernet_content)
    {
        return false;
    }
    args["message"] = json!("[Earlier agent task text unavailable on this provider.]");
    item["arguments"] = Value::String(args.to_string());
    true
}

pub(crate) enum ReplayTarget<'a> {
    ThirdParty,
    Official {
        db: &'a crate::database::Database,
        session: &'a str,
        provider: &'a str,
    },
}

/// Repair only the outgoing copy. The official path requires a prior rejection
/// for this exact session, provider and item; other opaque reports stay intact.
pub(crate) fn project_agent_history(
    body: &mut Value,
    target: ReplayTarget<'_>,
    compaction: bool,
) -> usize {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return 0;
    };
    let end = if compaction {
        input.len()
    } else {
        input
            .iter()
            .rposition(|item| {
                item["role"] == "user" && (item.get("type").is_none() || item["type"] == "message")
            })
            .unwrap_or(0)
    };
    let mut rejected = None;
    let mut changed = 0;
    for (index, item) in input.iter_mut().enumerate() {
        if matches!(target, ReplayTarget::ThirdParty) && project_prior_agent_call(item) {
            changed += 1;
            continue;
        }
        if index >= end || !is_child_report(item) {
            continue;
        }
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !id.starts_with("amsg_") {
            continue;
        }
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        if !parts.iter().any(is_opaque_report_part) {
            continue;
        }
        if let ReplayTarget::Official {
            db,
            session,
            provider,
        } = target
        {
            let ids = rejected.get_or_insert_with(|| {
                db.codex_agent_replay_errors(session, provider).unwrap_or_else(|_| {
                    log::warn!("[CodexRouter] Agent replay error lookup failed; preserving original reports");
                    Vec::new()
                })
                    .iter().filter_map(|e| rejected_report_id(e)).collect::<std::collections::HashSet<_>>()
            });
            if !ids.contains(id) || parts.iter().filter(|p| is_opaque_report_part(p)).count() != 1 {
                continue;
            }
        }
        for part in item["content"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .filter(|p| is_opaque_report_part(p))
        {
            *part = json!({"type":"input_text", "text":UNAVAILABLE_REPORT});
            changed += 1;
        }
    }
    changed
}

fn is_opaque_report_part(part: &Value) -> bool {
    part["type"] == "encrypted_content"
        && part["encrypted_content"]
            .as_str()
            .is_some_and(looks_like_codex_fernet_content)
}

/// Project Codex-private `agent_message` items into third-party Responses input.
///
pub(crate) fn project_codex_agent_messages_for_third_party(
    body: &mut Value,
    managed_plaintext_policy: bool,
) -> Result<usize, ProxyError> {
    let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return Ok(0);
    };

    let mut changed = 0;
    for item in input {
        if item.get("type").and_then(Value::as_str) != Some("agent_message") {
            continue;
        }

        let Some(content) = item.get("content").and_then(Value::as_array) else {
            return Err(unreadable_agent_payload_error());
        };
        let mut projected_content = Vec::with_capacity(content.len());
        for part in content {
            match part.get("type").and_then(Value::as_str) {
                Some("encrypted_content") => {
                    let encrypted_content = part
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if looks_like_codex_fernet_content(encrypted_content)
                        || (!managed_plaintext_policy
                            && looks_like_codex_opaque_encrypted_content(encrypted_content))
                    {
                        return Err(opaque_agent_payload_error());
                    }
                    if !encrypted_content.is_empty() {
                        projected_content.push(json!({
                            "type": "input_text",
                            "text": encrypted_content
                        }));
                    }
                }
                Some("output_text") => {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        projected_content.push(json!({"type": "input_text", "text": text}));
                    }
                }
                Some("input_text" | "input_image" | "input_file" | "input_audio") => {
                    projected_content.push(part.clone());
                }
                _ => {}
            }
        }
        if projected_content.is_empty() {
            return Err(unreadable_agent_payload_error());
        }

        *item = json!({
            "type": "message",
            "role": "user",
            "content": projected_content
        });
        changed += 1;
    }

    Ok(changed)
}

pub(crate) fn looks_like_codex_opaque_encrypted_content(value: &str) -> bool {
    if value.len() < 64 || !value.is_ascii() {
        return false;
    }
    [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .into_iter()
    .any(|engine| {
        engine
            .decode(value)
            .is_ok_and(|decoded| decoded.len() >= 32)
    })
}

fn looks_like_codex_fernet_content(value: &str) -> bool {
    value.starts_with("gAAAAA") && looks_like_codex_opaque_encrypted_content(value)
}

fn opaque_agent_payload_error() -> ProxyError {
    ProxyError::InvalidRequest(
        "third-party child cannot read opaque Codex agent payload; the parent turn did not use the managed agents.* plaintext schema or the task predates it; refresh the mixed-router configuration and start a new task"
            .to_string(),
    )
}

fn unreadable_agent_payload_error() -> ProxyError {
    ProxyError::InvalidRequest(
        "third-party child received a Codex agent message without readable content".to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::json;

    const REPORT: &str = "amsg_00000000-0000-4000-8000-000000000001";

    fn child_report() -> Value {
        json!({"type": "agent_message", "id": REPORT, "author": "/root/worker", "recipient": "/root",
        "content": [
            {"type": "input_text", "text": "Message Type: MESSAGE\nPayload:\n"},
            {"type": "encrypted_content", "encrypted_content": format!("gAAAAA{}", "A".repeat(785))}
        ]})
    }

    #[test]
    fn official_history_requires_exact_rejection_and_later_turn() {
        let db = crate::database::Database::memory().unwrap();
        let error = json!({"error": {"code":"invalid_encrypted_content", "message":format!(
            "The encrypted content for item {REPORT} could not be verified. Reason: encrypted content hydration failed: Encrypted content could not be decrypted or parsed."
        )}});
        db.conn.lock().unwrap().execute(
            "INSERT INTO proxy_request_logs
             (request_id,provider_id,app_type,model,latency_ms,status_code,session_id,created_at,error_message)
             VALUES ('r','official','codex','astra',1,400,'s',1,?1)",
            [format!("Upstream (400): {error}")],
        ).unwrap();
        let official = |session, provider| ReplayTarget::Official {
            db: &db,
            session,
            provider,
        };
        let mut other = child_report();
        other["id"] = json!("amsg_00000000-0000-4000-8000-000000000002");
        let mut body = json!({"input":[child_report(), other, {"type":"reasoning","encrypted_content":"keep"}]});
        let original = body.clone();
        assert_eq!(
            project_agent_history(&mut body, official("s", "official"), false),
            0
        );
        assert_eq!(body, original);
        body["input"]
            .as_array_mut()
            .unwrap()
            .push(json!({"role":"user","content":"continue"}));
        assert_eq!(
            project_agent_history(&mut body, official("other", "official"), false),
            0
        );
        assert_eq!(
            project_agent_history(&mut body, official("s", "other"), false),
            0
        );
        assert_eq!(
            project_agent_history(&mut body, official("s", "official"), false),
            1
        );
        assert_eq!(body["input"][0]["content"][1]["text"], UNAVAILABLE_REPORT);
        assert_eq!(
            body["input"][0]["content"][0],
            original["input"][0]["content"][0]
        );
        assert_eq!(body["input"][1], other);
        assert_eq!(body["input"][2], original["input"][2]);
        assert_eq!(
            project_agent_history(&mut body, official("s", "official"), false),
            0
        );
    }

    #[test]
    fn third_party_compaction_keeps_tool_pairs_and_marks_unreadable_reports() {
        let report = child_report();
        let opaque = &report["content"][1]["encrypted_content"];
        let args = json!({"message":opaque,"target":"/root/worker"}).to_string();
        let mut body = json!({"input":[
            {"type":"function_call","namespace":"agents","name":"followup_task","arguments":args,"call_id":"c"},
            {"type":"function_call_output","call_id":"c","output":"accepted"},
            report
        ]});
        assert_eq!(
            project_agent_history(&mut body, ReplayTarget::ThirdParty, true),
            2
        );
        assert_eq!(
            project_codex_agent_messages_for_third_party(&mut body, true).unwrap(),
            1
        );
        assert!(!body.to_string().contains("gAAAAA"));
        assert_eq!(body["input"][0]["call_id"], body["input"][1]["call_id"]);
        assert_eq!(body["input"][1]["output"], "accepted");
        assert_eq!(body["input"][2]["content"][1]["text"], UNAVAILABLE_REPORT);
    }

    #[test]
    fn third_party_turn_preserves_live_delivery_guard() {
        let mut body =
            json!({"input":[child_report(), {"role":"user","content":"continue"}, child_report()]});
        assert_eq!(
            project_agent_history(&mut body, ReplayTarget::ThirdParty, false),
            1
        );
        assert_eq!(body["input"][2], child_report());
        assert!(project_codex_agent_messages_for_third_party(&mut body, true).is_err());
        let mut task = child_report();
        task["author"] = json!("/root");
        task["recipient"] = json!("/root/worker");
        let mut request = json!({"input":[task, {"role":"user","content":"new"}]});
        assert_eq!(
            project_agent_history(&mut request, ReplayTarget::ThirdParty, true),
            0
        );
        assert!(project_codex_agent_messages_for_third_party(&mut request, true).is_err());
    }

    #[test]
    fn projects_plaintext_agent_message_to_standard_user_message() {
        let task = "Message Type: NEW_TASK\nTask name: /root/qwen\nSender: /root\nPayload:\nNONCE_7F3 read Cargo.toml";
        let mut request = json!({
            "input": [
                {
                    "type": "message",
                    "role": "developer",
                    "content": [{"type": "input_text", "text": "keep"}]
                },
                {
                    "type": "agent_message",
                    "author": "/root",
                    "recipient": "/root/qwen",
                    "content": [{"type": "input_text", "text": task}]
                }
            ]
        });

        let changed = project_codex_agent_messages_for_third_party(&mut request, false).unwrap();

        assert_eq!(changed, 1);
        assert_eq!(request["input"][0]["role"], "developer");
        assert_eq!(
            request["input"][1],
            json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": task}]
            })
        );
    }

    #[test]
    fn recovers_legacy_plaintext_mislabeled_as_encrypted_content() {
        let mut request = json!({
            "input": [{
                "type": "agent_message",
                "author": "/root/worker",
                "recipient": "/root",
                "content": [
                    {"type": "input_text", "text": "Message Type: FINAL_ANSWER\nPayload:\n"},
                    {"type": "encrypted_content", "encrypted_content": "已完成，结果为 42。"}
                ]
            }]
        });

        let changed = project_codex_agent_messages_for_third_party(&mut request, false).unwrap();

        assert_eq!(changed, 1);
        assert_eq!(request["input"][0]["type"], "message");
        assert_eq!(request["input"][0]["role"], "user");
        assert_eq!(
            request["input"][0]["content"],
            json!([
                {"type": "input_text", "text": "Message Type: FINAL_ANSWER\nPayload:\n"},
                {"type": "input_text", "text": "已完成，结果为 42。"}
            ])
        );
    }

    #[test]
    fn rejects_opaque_agent_ciphertext_without_echoing_it() {
        let mut fernet_token = vec![0_u8; 96];
        fernet_token[0] = 0x80;
        let opaque = URL_SAFE_NO_PAD.encode(fernet_token);
        assert!(
            opaque.starts_with("gAAAAA"),
            "fixture must match the live Fernet prefix"
        );
        let mut request = json!({
            "input": [{
                "type": "agent_message",
                "author": "/root",
                "recipient": "/root/deepseek",
                "content": [
                    {"type": "input_text", "text": "Message Type: NEW_TASK\nTask name: /root/deepseek\nSender: /root\nPayload:\n"},
                    {"type": "encrypted_content", "encrypted_content": opaque}
                ]
            }]
        });

        let error = project_codex_agent_messages_for_third_party(&mut request, false)
            .expect_err("opaque OpenAI task content must fail closed");
        let message = error.to_string();

        assert!(message.contains("third-party child cannot read opaque Codex agent payload"));
        assert!(!message.contains(&opaque));
    }

    #[test]
    fn managed_plaintext_policy_accepts_base64_like_task_payload() {
        let base64_task = base64::engine::general_purpose::STANDARD.encode([42_u8; 48]);
        assert!(looks_like_codex_opaque_encrypted_content(&base64_task));
        let mut request = json!({
            "input": [{
                "type": "agent_message",
                "author": "/root",
                "recipient": "/root/qwen",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Message Type: NEW_TASK\nTask name: /root/qwen\nSender: /root\nPayload:\n"
                    },
                    {"type": "encrypted_content", "encrypted_content": base64_task}
                ]
            }]
        });

        let changed = project_codex_agent_messages_for_third_party(
            &mut request,
            /* managed_plaintext_policy */ true,
        )
        .expect("the managed mixed-router path already proved the payload is plaintext");

        assert_eq!(changed, 1);
        assert_eq!(
            request["input"][0]["content"][1],
            json!({"type": "input_text", "text": base64_task})
        );
    }

    #[test]
    fn managed_plaintext_policy_still_rejects_known_fernet_ciphertext() {
        let mut fernet_token = vec![0_u8; 96];
        fernet_token[0] = 0x80;
        let opaque = URL_SAFE_NO_PAD.encode(fernet_token);
        assert!(opaque.starts_with("gAAAAA"));
        let mut request = json!({
            "input": [{
                "type": "agent_message",
                "author": "/root",
                "recipient": "/root/qwen",
                "content": [
                    {
                        "type": "input_text",
                        "text": "Message Type: NEW_TASK\nTask name: /root/qwen\nSender: /root\nPayload:\n"
                    },
                    {"type": "encrypted_content", "encrypted_content": opaque}
                ]
            }]
        });

        let error = project_codex_agent_messages_for_third_party(
            &mut request,
            /* managed_plaintext_policy */ true,
        )
        .expect_err("a known Fernet token remains unreadable even on the managed agents path");

        assert!(error
            .to_string()
            .contains("third-party child cannot read opaque Codex agent payload"));
        assert!(!error.to_string().contains(&opaque));
    }

    #[test]
    fn projected_agent_message_reaches_chat_as_user_text() {
        let task = "Message Type: NEW_TASK\nPayload:\nCHAT_NONCE_19";
        let mut request = json!({
            "model": "deepseek-v4-flash",
            "input": [{
                "type": "agent_message",
                "author": "/root",
                "recipient": "/root/deepseek",
                "content": [{"type": "input_text", "text": task}]
            }]
        });

        project_codex_agent_messages_for_third_party(&mut request, false).unwrap();
        let chat = super::super::transform_codex_chat::responses_to_chat_completions(request)
            .expect("projected request should convert to Chat");

        assert_eq!(chat["messages"], json!([{"role": "user", "content": task}]));
    }
}

use chrono::DateTime;
use serde_json::Value;

use crate::text::{redact_metadata, sanitize_body, truncate};

pub(super) fn field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record[key].as_str().filter(|text| !text.is_empty())
}

pub(super) struct Part {
    pub kind: &'static str,
    pub index: usize,
    pub text: String,
}

pub(super) fn parts(harness: &str, record: &Value) -> Vec<Part> {
    let mut parts = Vec::new();
    match harness {
        "claude" => {
            let content = &record["message"]["content"];
            if let Some(role) = role(field(record, "type")) {
                if let Some(text) = content.as_str() {
                    parts.push(Part {
                        kind: role,
                        index: 0,
                        text: text.into(),
                    });
                }
                for (index, block) in content.as_array().into_iter().flatten().enumerate() {
                    match field(block, "type") {
                        Some("text") => add_text(&mut parts, role, index, field(block, "text")),
                        Some("tool_use") if role == "assistant" => {
                            parts.push(Part {
                                kind: "tool_call",
                                index,
                                text: tool(field(block, "name").unwrap_or("tool"), &block["input"]),
                            });
                        }
                        _ => {}
                    }
                }
            }
        }
        "codex" if field(record, "type") == Some("response_item") => {
            let payload = &record["payload"];
            match field(payload, "type") {
                Some("message") => {
                    if let Some(role) = role(field(payload, "role")) {
                        let content = &payload["content"];
                        add_text(&mut parts, role, 0, content.as_str());
                        for (index, block) in content.as_array().into_iter().flatten().enumerate() {
                            if matches!(
                                field(block, "type"),
                                Some("input_text" | "output_text" | "text")
                            ) {
                                add_text(&mut parts, role, index, field(block, "text"));
                            }
                        }
                    }
                }
                Some(kind @ ("function_call" | "custom_tool_call" | "local_shell_call")) => {
                    let args = payload
                        .get("arguments")
                        .or_else(|| payload.get("input"))
                        .or_else(|| payload.get("action"))
                        .unwrap_or(&Value::Null);
                    parts.push(Part {
                        kind: "tool_call",
                        index: 0,
                        text: tool(field(payload, "name").unwrap_or(kind), args),
                    });
                }
                _ => {}
            }
        }
        _ => {}
    }
    parts
}

fn role(role: Option<&str>) -> Option<&'static str> {
    match role {
        Some("user") => Some("user"),
        Some("assistant") => Some("assistant"),
        _ => None,
    }
}

fn add_text(parts: &mut Vec<Part>, kind: &'static str, index: usize, text: Option<&str>) {
    if let Some(text) = text {
        parts.push(Part {
            kind,
            index,
            text: text.into(),
        });
    }
}

fn tool(name: &str, args: &Value) -> String {
    let mut decoded = String::new();
    if let Some(encoded) = args.as_str()
        && let Ok(parsed @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(encoded)
    {
        render_args(&parsed, &mut decoded);
    } else {
        render_args(args, &mut decoded);
    }
    let args = sanitize_body(&decoded);
    let name = redact_metadata(name);
    if args.is_empty() {
        name
    } else {
        format!("{name} {}", truncate(&args, 500))
    }
}

// Render decoded fields. Re-serializing them as JSON would reintroduce escapes
// into the text passed to the push redactor.
fn render_args(args: &Value, output: &mut String) {
    match args {
        Value::Null => {}
        Value::String(text) => output.push_str(text),
        Value::Object(fields) => {
            output.push('{');
            for (index, (key, value)) in fields.iter().enumerate() {
                if index != 0 {
                    output.push_str(", ");
                }
                output.push_str(key);
                output.push_str(": ");
                render_args(value, output);
            }
            output.push('}');
        }
        Value::Array(values) => {
            output.push('[');
            for (index, value) in values.iter().enumerate() {
                if index != 0 {
                    output.push_str(", ");
                }
                render_args(value, output);
            }
            output.push(']');
        }
        other => output.push_str(&other.to_string()),
    }
}

pub(super) fn authored_at(record: &Value) -> Option<i64> {
    DateTime::parse_from_rfc3339(field(record, "timestamp")?)
        .ok()
        .map(|time| time.timestamp_millis())
}

pub(super) fn repo(record: &Value) -> Option<&str> {
    let payload = &record["payload"];
    field(record, "repo")
        .or_else(|| field(payload, "repo"))
        .or_else(|| field(&payload["git"], "repository_url"))
}

// Match the native Codex parser's rollout filename fallback.
pub(super) fn codex_filename_id(stem: &str) -> Option<&str> {
    let stem = stem.strip_prefix("rollout-")?;
    let id = stem
        .len()
        .checked_sub(36)
        .and_then(|start| stem.get(start..));
    Some(
        id.filter(|id| {
            id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        })
        .unwrap_or(stem),
    )
}

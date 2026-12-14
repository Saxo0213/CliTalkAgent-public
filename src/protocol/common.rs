use super::*;

pub(super) fn error_response(reference: Option<String>, message: &str) -> Value {
    json!({
        "type": "error",
        "reference": reference,
        "ok": false,
        "error": message,
    })
}

pub(super) fn value_from_json(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or(Value::Null)
}

/// 把後續回合的助理回覆文字以空行分隔併接到 `reply` 的 `assistant.event.text` 後面。
/// 後續回合無文字（空）時不動原回覆。
pub(super) fn append_assistant_reply(reply: &mut Value, followup: &Value) {
    let addition = followup
        .get("assistant")
        .and_then(|assistant| assistant.get("event"))
        .and_then(|event| event.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if addition.is_empty() {
        return;
    }
    if let Some(slot) = reply.pointer_mut("/assistant/event/text") {
        let combined = match slot.as_str() {
            Some(existing) if !existing.trim().is_empty() => {
                format!("{existing}\n\n{addition}")
            }
            _ => addition,
        };
        *slot = Value::String(combined);
    }
}

pub(super) fn clean_text(value: String) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .collect()
}

pub(super) fn clean_string_list(values: Vec<String>) -> Vec<String> {
    let mut cleaned = Vec::new();
    for value in values {
        let value = clean_text(value);
        if !value.is_empty() && !cleaned.contains(&value) {
            cleaned.push(value);
        }
    }
    cleaned
}

pub(super) fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

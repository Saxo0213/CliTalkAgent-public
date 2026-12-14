use super::*;

pub(super) fn telegram_inbound(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<TelegramInboundPayload>(payload) else {
        return error_response(reference, "invalid telegram inbound payload");
    };
    let chat_id = clean_text(input.chat_id);
    let text = clean_text(input.text);
    if chat_id.is_empty() || (text.is_empty() && input.attachments.is_empty()) {
        return error_response(reference, "telegram chatId and text are required");
    }
    let author = input
        .author
        .map(clean_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| String::from("Telegram"));

    let user_id = input
        .user_id
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let session = user_id.as_ref().map(|user_id| {
        state
            .registry
            .ensure_telegram_user_session(user_id, &author, Provider::Claude)
    });

    if let Some(session) = session.as_ref() {
        state.record_session_delivery_target(
            &session.id,
            crate::state::DeliverTarget::telegram(chat_id.clone()),
        );
    }

    let attachment_values = platform_attachment_prompt_values(&input.attachments);
    let inbound_text =
        append_attachment_prompt(&format!("[Telegram : {author}] {text}"), &attachment_values);
    let (event, agent_event, reply) = if input.auto_reply.unwrap_or(false) {
        if let Some(session) = session.as_ref() {
            if let crate::state::InboundTurnRole::Deferred =
                state.claim_or_defer_inbound(&session.id, inbound_text.clone())
            {
                return json!({
                    "type": "ack",
                    "kind": "telegram.inbound",
                    "reference": reference,
                    "ok": true,
                    "session": session,
                    "deferred": true,
                    "event": Value::Null,
                    "agentEvent": Value::Null,
                    "reply": Value::Null,
                    "messages": [],
                });
            }
        }
        let payload = session
            .as_ref()
            .map(|session| json!({ "sessionId": session.id.clone(), "broadcast": true }))
            .unwrap_or_else(|| json!({ "broadcast": true }));
        let mut reply = send_message(state, None, Some(inbound_text), payload);
        if let Some(session) = session.as_ref() {
            while let Some(parts) = state.drain_deferred_inbound(&session.id) {
                let merged = parts.join("\n");
                let followup_payload =
                    json!({ "sessionId": session.id.clone(), "broadcast": true });
                let followup = send_message(state, None, Some(merged), followup_payload);
                append_assistant_reply(&mut reply, &followup);
            }
        }
        let event = reply
            .get("events")
            .and_then(Value::as_array)
            .and_then(|events| events.first())
            .or_else(|| reply.get("event"))
            .cloned()
            .unwrap_or(Value::Null);
        let agent_event = reply
            .get("agentEvents")
            .and_then(Value::as_array)
            .and_then(|events| events.first())
            .or_else(|| reply.get("agentEvent"))
            .cloned()
            .unwrap_or(Value::Null);
        (event, agent_event, Some(reply))
    } else {
        let target_session = session
            .clone()
            .unwrap_or_else(|| state.registry.ensure_active_butler_session());
        let event = state.record_user_event(inbound_text.clone());
        let agent_event = state.record_agent_event(
            target_session.id,
            target_session
                .root_agent_id
                .unwrap_or_else(|| String::from("user")),
            "user",
            inbound_text,
        );
        state.broadcast(
            &json!({
                "type": "event",
                "kind": "telegram.inbound",
                "event": event.clone(),
                "agentEvent": agent_event.clone(),
            })
            .to_string(),
        );
        (json!(event), json!(agent_event), None)
    };
    let relay_messages = reply
        .as_ref()
        .and_then(|reply| reply.get("assistant"))
        .and_then(|assistant| assistant.get("event"))
        .and_then(|event| event.get("text"))
        .and_then(Value::as_str)
        .map(|text| prepare_discord_messages(text, Some(4096)))
        .unwrap_or_default();
    json!({
        "type": "ack",
        "kind": "telegram.inbound",
        "reference": reference,
        "ok": true,
        "session": session,
        "event": event,
        "agentEvent": agent_event,
        "reply": reply,
        "messages": relay_messages,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::model::Provider;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn telegram_inbound_routes_to_per_user_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let first = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"999","author":"AlphaUser","userId":"12345","text":"hi","autoReply":false}}"#,
        );
        assert_eq!(first["ok"], true);
        assert_eq!(first["session"]["rootAgentId"], "telegram_user_12345");
        assert_eq!(first["agentEvent"]["sessionId"], first["session"]["id"]);

        let second = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"999","author":"AlphaUser","userId":"12345","text":"again","autoReply":false}}"#,
        );
        assert_eq!(second["ok"], true);
        assert_eq!(second["session"]["id"], first["session"]["id"]);
    }

    #[test]
    fn telegram_inbound_distinct_users_get_distinct_sessions() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let a = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"1","author":"A","userId":"111","text":"hi","autoReply":false}}"#,
        );
        let b = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"2","author":"B","userId":"222","text":"hi","autoReply":false}}"#,
        );
        assert_eq!(a["session"]["rootAgentId"], "telegram_user_111");
        assert_eq!(b["session"]["rootAgentId"], "telegram_user_222");
        assert_ne!(a["session"]["id"], b["session"]["id"]);
    }

    #[test]
    fn telegram_inbound_requires_chat_and_text() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let missing = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"","userId":"1","text":"hi"}}"#,
        );
        assert_eq!(missing["ok"], false);
    }

    #[test]
    fn telegram_inbound_defers_when_owner_turn_in_flight() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let probe = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"9","author":"A","userId":"77","text":"probe","autoReply":false}}"#,
        );
        let session_id = probe["session"]["id"]
            .as_str()
            .expect("session id")
            .to_string();

        assert_eq!(
            state.claim_or_defer_inbound(&session_id, "owner-inflight".into()),
            crate::state::InboundTurnRole::Owner
        );

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"9","author":"A","userId":"77","text":"defer-me","autoReply":true}}"#,
        );
        assert_eq!(inbound["ok"], true);
        assert_eq!(inbound["deferred"], true);
        assert!(inbound["reply"].is_null());

        let drained = state
            .drain_deferred_inbound(&session_id)
            .expect("有折疊內容");
        assert_eq!(drained.len(), 1, "只有折進來的那一則：{drained:?}");
        assert!(
            drained[0].contains("defer-me"),
            "折疊訊息未遺漏：{drained:?}"
        );
    }

    #[test]
    fn telegram_inbound_with_attachment_appends_local_path_and_read_tool_instruction() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"1","author":"Alice","userId":"1","text":"","autoReply":false,"attachments":[{"filename":"photo.jpg","localPath":"D:/tmp/photo.jpg"}]}}"#,
        );

        assert_eq!(inbound["ok"], true);
        let text = inbound["agentEvent"]["text"]
            .as_str()
            .expect("agent event text");
        assert!(text.contains("D:/tmp/photo.jpg"), "text: {text}");
        assert!(
            text.contains("Use your Read tool on this local file path NOW"),
            "text: {text}"
        );
    }

    #[test]
    fn telegram_inbound_with_attachment_keeps_source_prefix_before_attachment_suffix() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"3","author":"Cara","userId":"3","text":"請查看附件","autoReply":false,"attachments":[{"filename":"photo.jpg","localPath":"D:/tmp/photo.jpg"}]}}"#,
        );

        assert_eq!(inbound["ok"], true);
        let text = inbound["agentEvent"]["text"]
            .as_str()
            .expect("agent event text");
        assert!(
            text.starts_with("[Telegram : Cara] 請查看附件"),
            "text must keep the source prefix before the attachment suffix: {text}"
        );
        assert!(text.contains("Attachments:"), "text: {text}");
        let prefix_pos = text.find("[Telegram :").expect("prefix present");
        let attachments_pos = text
            .find("Attachments:")
            .expect("attachments suffix present");
        assert!(prefix_pos < attachments_pos);
    }

    #[test]
    fn telegram_inbound_without_attachments_leaves_text_unchanged() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"2","author":"Bob","userId":"2","text":"hi","autoReply":false}}"#,
        );

        assert_eq!(inbound["ok"], true);
        assert_eq!(inbound["agentEvent"]["text"], "[Telegram : Bob] hi");
    }

    #[test]
    fn telegram_all_sources_exhausted_returns_visible_usage_message() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        for (id, provider) in [("claude", Provider::Claude), ("codex", Provider::Codex)] {
            state
                .provider_failover
                .block_source(id, provider, 1, None, "quota", None)
                .unwrap();
        }

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"telegram.inbound","payload":{"chatId":"2","author":"Bob","userId":"2","text":"hello","autoReply":true}}"#,
        );

        assert!(
            inbound["messages"]
                .as_array()
                .is_some_and(|messages| messages.iter().any(|message| message["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("使用量已滿"))))
        );
    }
}

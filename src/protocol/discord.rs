use super::*;

pub(super) fn discord_preview(reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordPreviewPayload>(payload) else {
        return error_response(reference, "invalid discord preview payload");
    };
    let text = clean_text(input.text);
    if text.is_empty() {
        return error_response(reference, "discord text is required");
    }
    json!({
        "type": "ack",
        "kind": "discord.preview",
        "reference": reference,
        "ok": true,
        "messages": prepare_discord_messages(&text, input.limit),
    })
}

pub(super) fn discord_inbound(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordInboundPayload>(payload) else {
        return error_response(reference, "invalid discord inbound payload");
    };
    let channel_id = clean_text(input.channel_id);
    let text = clean_text(input.text);
    if channel_id.is_empty() || (text.is_empty() && input.attachments.is_empty()) {
        return error_response(reference, "discord channelId and text are required");
    }
    let author = input
        .author
        .map(clean_text)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| String::from("Discord"));
    state.registry.touch_discord_route_seen(&channel_id);
    let route = route_inbound(&state.registry, &channel_id);
    let mut session = None;
    match crate::discord_bridge::route_inbound_message(&state.registry, &channel_id) {
        crate::discord_bridge::InboundTarget::Butler(butler_id) => {
            session = state.registry.ensure_butler_session(&butler_id);
        }
        crate::discord_bridge::InboundTarget::User(user_id) => {
            session = Some(
                state
                    .registry
                    .ensure_user_session(&user_id, &author, Provider::Claude),
            );
        }
        crate::discord_bridge::InboundTarget::Unrouted => {}
    }

    if let Some(session) = session.as_ref() {
        state.record_session_delivery_target(
            &session.id,
            crate::state::DeliverTarget::discord(channel_id.clone()),
        );
    }

    let attachment_values = platform_attachment_prompt_values(&input.attachments);
    let inbound_text =
        append_attachment_prompt(&format!("[Discord : {author}] {text}"), &attachment_values);
    let (event, agent_event, reply) = if input.auto_reply.unwrap_or(false) {
        if let Some(session) = session.as_ref() {
            if let crate::state::InboundTurnRole::Deferred =
                state.claim_or_defer_inbound(&session.id, inbound_text.clone())
            {
                return json!({
                    "type": "ack",
                    "kind": "discord.inbound",
                    "reference": reference,
                    "ok": true,
                    "route": route,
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
                "kind": "discord.inbound",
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
        .map(|text| prepare_discord_messages(text, None))
        .unwrap_or_default();
    json!({
        "type": "ack",
        "kind": "discord.inbound",
        "reference": reference,
        "ok": true,
        "route": route,
        "session": session,
        "event": event,
        "agentEvent": agent_event,
        "reply": reply,
        "messages": relay_messages,
    })
}

pub(super) fn discord_route_set(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordRouteInput>(payload) else {
        return error_response(reference, "invalid discord route payload");
    };
    if clean_text(input.channel_id.clone()).is_empty() {
        return error_response(reference, "discord channel id is required");
    }
    let route = upsert_route(&state.registry, input);
    let event = state.record_system_event(format!("discord route set: {}", route.channel_id));
    json!({
        "type": "ack",
        "kind": "discord.route.set",
        "reference": reference,
        "ok": true,
        "route": route,
        "event": event,
    })
}

/// 刪掉某頻道的 Discord 路由。
///
/// 破壞性（registry 資料被刪、無法復原），需帶 `confirm:true`，否則在 dispatch 之前就被擋下。
pub(super) fn discord_route_remove(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordResolvePayload>(payload) else {
        return error_response(reference, "invalid discord route payload");
    };
    let channel_id = clean_text(input.channel_id);
    if channel_id.is_empty() {
        return error_response(reference, "discord channel id is required");
    }
    let removed = state.registry.remove_discord_route(&channel_id);
    let event = if removed {
        Some(state.record_system_event(format!("discord route removed: {channel_id}")))
    } else {
        None
    };
    json!({
        "type": "ack",
        "kind": "discord.route.remove",
        "reference": reference,
        "ok": true,
        "removed": removed,
        "channelId": channel_id,
        "event": event,
    })
}

pub(super) fn discord_route_resolve(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordResolvePayload>(payload) else {
        return error_response(reference, "invalid discord resolve payload");
    };
    let channel_id = clean_text(input.channel_id);
    if channel_id.is_empty() {
        return error_response(reference, "discord channel id is required");
    }
    json!({
        "type": "ack",
        "kind": "discord.route.resolve",
        "reference": reference,
        "ok": true,
        "route": route_inbound(&state.registry, &channel_id),
    })
}

pub(super) fn discord_nickname(reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordNicknamePayload>(payload) else {
        return error_response(reference, "invalid discord nickname payload");
    };
    json!({
        "type": "ack",
        "kind": "discord.nickname",
        "reference": reference,
        "ok": true,
        "nickname": format_nickname(&input.nick),
    })
}

pub(super) fn discord_settings(state: &AppState, reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "discord.settings",
        "reference": reference,
        "ok": true,
        "settings": state.registry.discord_settings(),
    })
}

pub(super) fn discord_save(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<DiscordSavePayload>(payload) else {
        return error_response(reference, "invalid discord settings payload");
    };
    let settings = state
        .registry
        .update_discord_settings(UpdateDiscordSettings {
            token_set: input.token_set,
            guild_id: input
                .guild_id
                .map(clean_text)
                .filter(|value| !value.is_empty()),
            channel_id: input
                .channel_id
                .map(clean_text)
                .filter(|value| !value.is_empty()),
        });
    let event = state.record_system_event("discord settings saved");
    json!({
        "type": "ack",
        "kind": "discord.save",
        "reference": reference,
        "ok": true,
        "settings": settings,
        "event": event,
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
    fn discord_preview_formats_messages() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.preview","payload":{"text":"| A | B |\n| --- | --- |\n| 1 | 2 |"}}"#,
        );

        assert_eq!(response["ok"], true);
        assert!(
            response["messages"][0]["text"]
                .as_str()
                .unwrap()
                .contains("```text")
        );
    }

    #[test]
    fn discord_inbound_butler_route_uses_target_butler_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));
        state.registry.configure_discord_for_test();

        let route = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.set","payload":{"channelId":"c-dd","kind":"butler","butlerId":"butler_dd"}}"#,
        );
        assert_eq!(route["ok"], true);

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-dd","author":"AlphaUser","text":"hi","autoReply":false}}"#,
        );

        assert_eq!(inbound["ok"], true);
        assert_eq!(inbound["session"]["rootAgentId"], "butler_dd");
        assert_eq!(inbound["agentEvent"]["agentId"], "butler_dd");
        assert_eq!(inbound["agentEvent"]["sessionId"], inbound["session"]["id"]);
    }

    #[test]
    fn discord_inbound_user_route_uses_user_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let route = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.set","payload":{"channelId":"c-user","kind":"user","userId":"100000000000000001"}}"#,
        );
        assert_eq!(route["ok"], true);

        let first = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-user","author":"AlphaUser","userId":"100000000000000001","text":"hi","autoReply":false}}"#,
        );
        assert_eq!(first["ok"], true);
        assert_eq!(
            first["session"]["rootAgentId"],
            "discord_user_100000000000000001"
        );
        assert_eq!(first["agentEvent"]["sessionId"], first["session"]["id"]);

        let second = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-user","author":"AlphaUser","userId":"100000000000000001","text":"again","autoReply":false}}"#,
        );
        assert_eq!(second["ok"], true);
        assert_eq!(second["session"]["id"], first["session"]["id"]);
    }

    #[test]
    fn discord_inbound_defers_when_owner_turn_in_flight() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let route = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.set","payload":{"channelId":"c-r2","kind":"user","userId":"42"}}"#,
        );
        assert_eq!(route["ok"], true);

        let probe = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-r2","author":"A","userId":"42","text":"probe","autoReply":false}}"#,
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
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-r2","author":"A","userId":"42","text":"defer-me","autoReply":true}}"#,
        );
        assert_eq!(inbound["ok"], true);
        assert_eq!(inbound["deferred"], true, "應被折疊");
        assert!(inbound["reply"].is_null(), "折疊不回覆");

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
    fn discord_inbound_with_attachment_appends_local_path_and_read_tool_instruction() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-att","author":"AlphaUser","text":"你看這張","autoReply":false,"attachments":[{"filename":"cat.png","localPath":"D:/tmp/cat.png"}]}}"#,
        );

        assert_eq!(inbound["ok"], true);
        let text = inbound["agentEvent"]["text"]
            .as_str()
            .expect("agent event text");
        assert!(text.contains("D:/tmp/cat.png"), "text: {text}");
        assert!(
            text.contains("Use your Read tool on this local file path NOW"),
            "text: {text}"
        );
    }

    #[test]
    fn discord_inbound_with_attachment_keeps_source_prefix_before_attachment_suffix() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-prefix","author":"AlphaUser","text":"請查看附件","autoReply":false,"attachments":[{"filename":"cat.png","localPath":"D:/tmp/cat.png"}]}}"#,
        );

        assert_eq!(inbound["ok"], true);
        let text = inbound["agentEvent"]["text"]
            .as_str()
            .expect("agent event text");
        assert!(
            text.starts_with("[Discord : AlphaUser] 請查看附件"),
            "text must keep the source prefix before the attachment suffix: {text}"
        );
        assert!(text.contains("Attachments:"), "text: {text}");
        let prefix_pos = text.find("[Discord :").expect("prefix present");
        let attachments_pos = text
            .find("Attachments:")
            .expect("attachments suffix present");
        assert!(prefix_pos < attachments_pos);
    }

    #[test]
    fn discord_inbound_marks_the_channel_as_recently_seen() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        for channel in ["c-old", "c-current"] {
            let set = format!(
                r#"{{"kind":"discord.route.set","payload":{{"channelId":"{channel}","kind":"user","userId":"100000000000000001"}}}}"#
            );
            assert_eq!(execute_protocol_text(Arc::clone(&state), &set)["ok"], true);
        }
        assert_eq!(
            state
                .registry
                .find_user_discord_route("100000000000000001")
                .expect("有路由")
                .channel_id,
            "c-old"
        );

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-current","author":"AlphaUser","userId":"100000000000000001","text":"1800 叫我","autoReply":false}}"#,
        );
        assert_eq!(inbound["ok"], true);
        assert!(
            state
                .registry
                .find_discord_route("c-current")
                .expect("有路由")
                .last_seen_ms
                .is_some(),
            "入站要寫下 last_seen"
        );
        assert_eq!(
            state
                .registry
                .find_user_discord_route("100000000000000001")
                .expect("有路由")
                .channel_id,
            "c-current"
        );
    }

    #[test]
    fn discord_route_remove_requires_confirm_and_then_deletes_the_route() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let set = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.set","payload":{"channelId":"1700000000000000002","kind":"user","userId":"100000000000000001"}}"#,
        );
        assert_eq!(set["ok"], true);

        let blocked = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.remove","payload":{"channelId":"1700000000000000002"}}"#,
        );
        assert_eq!(blocked["ok"], false);
        assert_eq!(blocked["needsConfirm"], true);
        assert!(
            state
                .registry
                .find_discord_route("1700000000000000002")
                .is_some(),
            "沒 confirm 不得刪除"
        );

        let removed = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.remove","confirm":true,"payload":{"channelId":"1700000000000000002"}}"#,
        );
        assert_eq!(removed["ok"], true);
        assert_eq!(removed["removed"], true);
        assert!(
            state
                .registry
                .find_discord_route("1700000000000000002")
                .is_none(),
            "confirm 後路由要真的消失"
        );

        let again = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.route.remove","confirm":true,"payload":{"channelId":"1700000000000000002"}}"#,
        );
        assert_eq!(again["ok"], true);
        assert_eq!(again["removed"], false);
    }

    #[test]
    fn discord_inbound_without_attachments_leaves_text_unchanged() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));

        let inbound = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-plain","author":"AlphaUser","text":"hi","autoReply":false}}"#,
        );

        assert_eq!(inbound["ok"], true);
        assert_eq!(inbound["agentEvent"]["text"], "[Discord : AlphaUser] hi");
    }

    #[test]
    fn discord_all_sources_exhausted_returns_visible_usage_message() {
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
            r#"{"kind":"discord.inbound","payload":{"channelId":"c-full","author":"A","userId":"42","text":"hello","autoReply":true}}"#,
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

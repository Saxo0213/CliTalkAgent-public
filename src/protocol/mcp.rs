use super::*;

pub(super) fn mcp_tools(reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "mcp.tools",
        "reference": reference,
        "ok": true,
        "tools": list_mcp_tools(),
    })
}

pub(super) fn mcp_call(state: Arc<AppState>, reference: Option<String>, payload: Value) -> Value {
    let identity = payload
        .get("identity")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string);
    let readonly = payload
        .get("readonly")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut caller_session = payload
        .get("session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut identity = identity;
    if let Some(requester) = caller_session
        .as_deref()
        .and_then(crate::caller_class::on_behalf_identity)
    {
        identity = Some(requester);
        caller_session = None;
    }
    let Ok(mut input) = serde_json::from_value::<McpCall>(payload) else {
        return error_response(reference, "invalid mcp call payload");
    };
    if let Value::Object(map) = &mut input.args {
        map.remove("_caller_session");
        if let Some(sid) = &caller_session {
            map.insert("_caller_session".into(), Value::String(sid.clone()));
        }
    }
    let caller_root_agent_id = caller_session
        .as_deref()
        .and_then(|sid| state.registry.find_session(sid))
        .and_then(|session| session.root_agent_id);
    let caller_class = crate::caller_class::classify(
        identity.as_deref(),
        readonly,
        caller_root_agent_id.as_deref(),
    );
    if let crate::caller_class::Decision::Deny(message) =
        crate::caller_class::decide(&input.tool, &caller_class)
    {
        return json!({
            "type": "ack",
            "kind": "mcp.call",
            "reference": reference,
            "ok": false,
            "result": { "ok": false, "error": message },
        });
    }

    let result = if let Some(result) = crate::mcp_manifest::dispatch_manifest_call(
        Arc::clone(&state),
        &input.tool,
        &input.args,
        caller_session.as_deref(),
        &caller_class,
    ) {
        result
    } else {
        crate::mcp_bridge::handle_mcp_call_with_identity(
            &state,
            input.clone(),
            identity.as_deref(),
            readonly,
        )
    };
    let mut result = result;
    if let crate::caller_class::CallerClass::PlatformUser { platform, id } = &caller_class {
        if let Value::Object(map) = &mut result {
            map.insert("caller".into(), json!({ "platform": platform, "id": id }));
        }
        if crate::caller_class::is_effect_tool(&input.tool) {
            state.record_system_event(format!("mcp-caller: {platform}:{id} {}", input.tool));
        }
    }
    json!({
        "type": "ack",
        "kind": "mcp.call",
        "reference": reference,
        "ok": result["ok"].as_bool().unwrap_or(true),
        "result": result,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use crate::config::RuntimeConfig;
    use crate::registry::CreateSchedule;

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("clitalk-protocol-mcp-{tag}-{nonce}"))
    }

    /// 透過 `mcp.call` 協定入口（`execute_protocol_text`）呼叫 manifest 工具，驗證轉發成功並回傳一致結果。
    #[test]
    fn mcp_call_dispatches_manifest_tool_end_to_end_through_execute_protocol_text() {
        let dir = temp_data_dir("dispatch-e2e");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("via mcp.call"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {"tool": "cancel_schedule", "args": {"scheduleId": schedule.id}},
            })
            .to_string(),
        );

        assert_eq!(response["ok"], true, "response: {response}");
        assert_eq!(response["result"]["ok"], true);
        assert_eq!(response["result"]["schedule"]["status"], "archived");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// manifest 沒有該名稱的條目時，落回硬編 match 並維持原本的 unknown tool 錯誤格式。
    #[test]
    fn mcp_call_falls_back_to_original_error_for_unknown_tool() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {"tool": "totally_unknown_tool_xyz", "args": {}},
            })
            .to_string(),
        );

        assert_eq!(response["ok"], false, "response: {response}");
        assert_eq!(
            response["result"]["error"],
            "unknown mcp tool: totally_unknown_tool_xyz"
        );
    }

    /// 平台使用者呼叫系統管理工具（配對審批）→ 在分派前被擋下，ok:false 並回系統管理錯誤。
    #[test]
    fn platform_user_denied_admin_tool_through_protocol() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {
                    "tool": "approve_discord_pairing",
                    "args": {"code": "whatever"},
                    "identity": "discord:100000000000000001",
                },
            })
            .to_string(),
        );

        assert_eq!(response["ok"], false, "response: {response}");
        assert_eq!(response["result"]["ok"], false);
        let err = response["result"]["error"].as_str().unwrap_or_default();
        assert!(err.contains("系統管理"), "err: {err}");
    }

    /// 平台使用者呼叫 system_status（非白名單）→ ok:false（fail-closed）。
    #[test]
    fn platform_user_denied_system_status_through_protocol() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {
                    "tool": "system_status",
                    "args": {},
                    "identity": "telegram:12345",
                },
            })
            .to_string(),
        );

        assert_eq!(response["result"]["ok"], false, "response: {response}");
    }

    /// 平台使用者呼叫白名單工具（search_memory）→ ok:true，且回覆的 result 被印上 caller 標記。
    #[test]
    fn platform_user_allowed_tool_tags_caller() {
        let dir = temp_data_dir("caller-tag");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {
                    "tool": "search_memory",
                    "args": {"query": "anything"},
                    "identity": "discord:100000000000000001",
                },
            })
            .to_string(),
        );

        assert_eq!(response["result"]["ok"], true, "response: {response}");
        assert_eq!(response["result"]["caller"]["platform"], "discord");
        assert_eq!(response["result"]["caller"]["id"], "100000000000000001");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 平台使用者呼叫白名單 EFFECT 工具（create_schedule）→ ok:true，建在自己名下；沒有可解析的 session 則拒絕。
    #[test]
    fn platform_user_allowed_create_schedule_through_protocol() {
        let dir = temp_data_dir("caller-create-schedule");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_user_session(
            "100000000000000001",
            "member",
            crate::model::Provider::Claude,
        );
        let call = |session: Option<&str>| {
            let mut payload = json!({
                "tool": "create_schedule",
                "args": {"title": "t", "instruction": "x", "intervalSeconds": 60},
                "identity": "discord:100000000000000001",
            });
            if let Some(session) = session {
                payload["session"] = json!(session);
            }
            execute_protocol_text(
                Arc::clone(&state),
                &json!({"kind": "mcp.call", "payload": payload}).to_string(),
            )
        };

        let response = call(Some(session.id.as_str()));
        assert_eq!(response["result"]["ok"], true, "response: {response}");
        assert_eq!(response["result"]["caller"]["platform"], "discord");
        assert_eq!(
            response["result"]["schedule"]["butlerId"],
            "discord_user_100000000000000001"
        );

        let unresolved = call(None);
        assert_eq!(unresolved["result"]["ok"], false, "response: {unresolved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 代為行事期間，owner 管家 session 的呼叫分級成需求者本人（動不了別人的排程、無法用系統管理工具）；guard drop 後恢復 owner。
    #[test]
    fn on_behalf_session_is_classified_as_the_requester_until_the_turn_ends() {
        let dir = temp_data_dir("on-behalf");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let butler = state.registry.ensure_active_butler_session();
        let victim = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("owner's"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        let call = |tool: &str, args: Value| {
            execute_protocol_text(
                Arc::clone(&state),
                &json!({
                    "kind": "mcp.call",
                    "payload": {"tool": tool, "args": args, "session": butler.id},
                })
                .to_string(),
            )["result"]
                .clone()
        };

        {
            let _guard =
                crate::caller_class::act_on_behalf(&butler.id, "discord:777").expect("registered");
            let status = call("system_status", json!({}));
            assert_eq!(status["ok"], false, "{status}");
            let cancel = call("cancel_schedule", json!({"scheduleId": victim.id}));
            assert_eq!(cancel["ok"], false, "{cancel}");
            assert_eq!(
                state.registry.find_schedule(&victim.id).map(|s| s.status),
                Some(crate::model::ScheduleStatus::Active)
            );
            let read = call("search_tools", json!({}));
            assert_eq!(read["caller"]["id"], "777", "{read}");
        }

        let status = call("system_status", json!({}));
        assert_eq!(status["ok"], true, "{status}");
        assert!(status["caller"].is_null());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 背景（唯讀）回合只放行唯讀白名單。
    #[test]
    fn background_caller_gets_only_the_read_only_allowlist() {
        let dir = temp_data_dir("background");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let call = |tool: &str, args: Value| {
            execute_protocol_text(
                Arc::clone(&state),
                &json!({
                    "kind": "mcp.call",
                    "payload": {"tool": tool, "args": args, "readonly": true},
                })
                .to_string(),
            )["result"]
                .clone()
        };
        let effect = call(
            "create_schedule",
            json!({"title": "t", "instruction": "x", "intervalSeconds": 60}),
        );
        assert_eq!(effect["ok"], false, "{effect}");
        let admin = call("system_status", json!({}));
        assert_eq!(admin["ok"], false, "{admin}");
        let read = call("search_tools", json!({}));
        assert_eq!(read["ok"], true, "{read}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// identity=None → 分級為 Owner，system_status ok:true、無 caller 標記。
    #[test]
    fn owner_call_unchanged_through_protocol() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            &json!({
                "kind": "mcp.call",
                "payload": {"tool": "system_status", "args": {}},
            })
            .to_string(),
        );

        assert_eq!(response["result"]["ok"], true, "response: {response}");
        assert!(response["result"]["caller"].is_null());
    }
}

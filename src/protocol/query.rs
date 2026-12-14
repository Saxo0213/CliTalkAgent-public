use super::*;

pub fn snapshot_message(state: &AppState) -> Value {
    json!({
        "type": "snapshot",
        "events": value_from_json(&state.events_json()),
        "agentEvents": value_from_json(&state.agent_events_json()),
        "registry": {
            "sessions": value_from_json(&state.registry.list_sessions_json(true)),
            "tasks": value_from_json(&state.registry.list_tasks_json(true)),
            "butlers": value_from_json(&state.registry.list_butlers_json()),
            "skills": value_from_json(&state.registry.list_skills_json()),
            "mcps": value_from_json(&state.registry.list_mcps_json()),
            "agentTools": value_from_json(&state.registry.list_tool_defs_json()),
            "sessionModels": value_from_json(&state.registry.list_session_models_json()),
            "schedules": value_from_json(&state.registry.list_schedules_json(true)),
            "discordRoutes": value_from_json(&state.registry.list_discord_routes_json()),
            "discordSettings": value_from_json(&state.registry.discord_settings_json()),
            "systemSubsystems": crate::system_subsystems::snapshot(&state.registry),
        },
        "uiRequests": value_from_json(&state.ui_requests_json(true)),
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
        "providerUsage": crate::provider_usage::snapshot(state, false).to_value(),
        "loop": value_from_json(&state.runtime_loop.snapshot_json()),
    })
}

/// 產生網頁成員的過濾版 snapshot：只含該成員自己的 session 與其 agentEvents，不含管理面資料。
/// `member_agent_id` ＝ `web_user_<id>`；`member_session_id` ＝ 該成員 session 的 id。
pub fn member_snapshot_message(
    state: &AppState,
    member_session_id: &str,
    member_agent_id: &str,
) -> Value {
    let sessions: Vec<Value> = value_from_json(&state.registry.list_sessions_json(true))
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|s| s.get("rootAgentId").and_then(|v| v.as_str()) == Some(member_agent_id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let agent_events: Vec<Value> = value_from_json(&state.agent_events_json())
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter(|e| e.get("sessionId").and_then(|v| v.as_str()) == Some(member_session_id))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    json!({
        "type": "snapshot",
        "member": true,
        "memberSessionId": member_session_id,
        "events": [],
        "agentEvents": agent_events,
        "registry": {
            "sessions": sessions,
            "tasks": [],
            "butlers": [],
            "skills": [],
            "mcps": [],
            "agentTools": [],
            "sessionModels": [],
            "schedules": [],
            "discordRoutes": [],
            "discordSettings": {},
            "systemSubsystems": {},
        },
        "uiRequests": [],
        "tools": [],
        "providerUsage": Value::Null,
        "loop": Value::Null,
    })
}

pub(super) fn query_resource(
    state: &AppState,
    reference: Option<String>,
    resource: Option<&str>,
    payload: &Value,
) -> Value {
    let resource = resource.unwrap_or("snapshot");
    let data = match resource {
        "snapshot" => snapshot_message(state),
        "events" => value_from_json(&state.events_json()),
        "agentEvents" => value_from_json(&state.agent_events_json()),
        "uiRequests" => value_from_json(&state.ui_requests_json(true)),
        "sessions" => value_from_json(&state.registry.list_sessions_json(true)),
        "activeSessions" => value_from_json(&state.registry.list_sessions_json(false)),
        "tasks" => value_from_json(&state.registry.list_tasks_json(true)),
        "activeTasks" => value_from_json(&state.registry.list_tasks_json(false)),
        "butlers" => value_from_json(&state.registry.list_butlers_json()),
        "skills" => value_from_json(&state.registry.list_skills_json()),
        "mcps" => value_from_json(&state.registry.list_mcps_json()),
        "agentTools" => value_from_json(&state.registry.list_tool_defs_json()),
        "tools" => json!(list_tools(&state.registry, state.config.data_dir.clone())),
        "mcpTools" => json!(list_mcp_tools()),
        "schedules" => {
            let include_archived = payload
                .get("includeArchived")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let butler_id = payload
                .get("butlerId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            value_from_json(
                &state
                    .registry
                    .list_schedules_json_filtered(include_archived, butler_id),
            )
        }
        "discordRoutes" => value_from_json(&state.registry.list_discord_routes_json()),
        "discordSettings" => value_from_json(&state.registry.discord_settings_json()),
        "telegramStatus" => crate::telegram_client::settings_status(),
        "memoryStatus" => memory_status_data(state),
        "databaseStatus" => crate::data_catalog::query_snapshot(state, payload),
        "systemStatus" => crate::system_status::snapshot(state),
        "systemSubsystems" => crate::system_subsystems::snapshot(&state.registry),
        "providerUsage" => crate::provider_usage::snapshot(state, false).to_value(),
        "providerUsageRefresh" => crate::provider_usage::snapshot(state, true).to_value(),
        "loop" => value_from_json(&state.runtime_loop.snapshot_json()),
        other => return error_response(reference, &format!("unknown query resource: {other}")),
    };
    json!({
        "type": "queryResult",
        "kind": "query",
        "reference": reference,
        "ok": true,
        "resource": resource,
        "data": data,
    })
}

#[cfg(test)]
mod tests {
    use crate::config::RuntimeConfig;
    use crate::memory_store::{MemoryStore, SaveMemoryInput};
    use crate::model::TaskKind;
    use crate::protocol::query::query_resource;
    use crate::protocol::snapshot_message;
    use crate::registry::CreateTask;
    use crate::state::AppState;
    use serde_json::Value;

    #[test]
    fn snapshot_includes_registry_and_events() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let snapshot = snapshot_message(&state);

        assert_eq!(snapshot["type"], "snapshot");
        assert!(snapshot["registry"]["butlers"].is_array());
        assert!(snapshot["events"].is_array());
    }

    #[test]
    fn database_status_query_includes_categories_and_butler_resources() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-query-catalog-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        MemoryStore::new(Some(dir.clone()))
            .save(SaveMemoryInput {
                scope: Some(String::from("global")),
                text: String::from("catalog memory row"),
                tags: Some(vec![String::from("task-summary")]),
                source: Some(String::from("test")),
            })
            .expect("save memory");
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("catalog lifecycle"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        state.registry.mark_task_blocked(&task.id);
        let response = query_resource(&state, None, Some("databaseStatus"), &Value::Null);

        assert_eq!(response["ok"], true);
        let system_status = query_resource(&state, None, Some("systemStatus"), &Value::Null);
        assert_eq!(system_status["ok"], true);
        assert_eq!(system_status["data"]["tasks"]["blocked"].as_u64(), Some(1));
        assert!(response["data"]["categories"].as_array().unwrap().len() >= 3);
        assert!(response["data"]["butlerResources"].is_array());
        assert!(response["data"]["systemSubsystems"].is_array());
        let tables = response["data"]["tables"].as_array().unwrap();
        assert!(
            tables
                .iter()
                .any(|table| table["id"] == "subsystemResources")
        );
        assert!(tables.iter().any(|table| table["id"] == "taskRelations"));
        assert!(tables.iter().any(|table| {
            table["id"] == "memories" && table["rows"].as_array().unwrap().len() == 1
        }));
        let task_status_summary = tables
            .iter()
            .find(|table| table["id"] == "taskStatusSummary")
            .expect("task status summary table");
        assert!(
            task_status_summary["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["status"] == "blocked" && row["count"].as_u64() == Some(1))
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

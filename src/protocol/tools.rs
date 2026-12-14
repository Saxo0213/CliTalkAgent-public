use super::*;

pub(super) fn tools_list(state: &AppState, reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "tools.list",
        "reference": reference,
        "ok": true,
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
    })
}

pub(super) fn set_tool_enabled(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<ToolPayload>(payload) else {
        return error_response(reference, "invalid tool payload");
    };
    let name = clean_text(input.name);
    if name.is_empty() {
        return error_response(reference, "tool name is required");
    }
    let tool = match input.kind {
        ToolKind::Skill => state
            .registry
            .set_skill_enabled(&name, input.enabled)
            .map(|tool| json!(tool)),
        ToolKind::Mcp => {
            let is_builtin = crate::mcp_bridge::list_mcp_tools()
                .iter()
                .any(|tool| tool.name == name);
            if is_builtin {
                if state
                    .registry
                    .set_builtin_tool_enabled(&name, input.enabled)
                {
                    Some(json!({ "name": name, "enabled": input.enabled }))
                } else {
                    None
                }
            } else {
                state
                    .registry
                    .set_mcp_enabled(&name, input.enabled)
                    .map(|tool| json!(tool))
            }
        }
        ToolKind::Adapter | ToolKind::Cx => {
            return error_response(reference, "this tool kind is discovered, not toggleable");
        }
    };
    let Some(tool) = tool else {
        return error_response(reference, "tool not found or quarantined");
    };
    let event = state.record_system_event(format!(
        "tool {}: {}",
        if input.enabled { "enabled" } else { "disabled" },
        name
    ));
    json!({
        "type": "ack",
        "kind": "tool.setEnabled",
        "reference": reference,
        "ok": true,
        "tool": tool,
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
        "event": event,
    })
}

pub(super) fn skill_upsert(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<SkillUpsertPayload>(payload) else {
        return error_response(reference, "invalid skill payload");
    };
    let name = clean_text(input.name);
    if name.is_empty() {
        return error_response(reference, "skill name is required");
    }
    let skill = state.registry.upsert_imported_skill(
        name,
        input.description.map(clean_text).unwrap_or_default(),
        input
            .kind
            .map(clean_text)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| String::from("prompt")),
        input.content.map(clean_text).unwrap_or_default(),
        input.source_path.map(clean_text),
        crate::model::SkillOrigin::User,
    );
    let event = state.record_system_event(format!("skill saved: {}", skill.name));
    let description = skill.description.trim();
    let summary = if description.is_empty() {
        format!("技能「{}」已更新", skill.name)
    } else {
        format!("技能「{}」已更新：{description}", skill.name)
    };
    crate::system_updates::record(
        state,
        crate::system_updates::SCOPE_ALL,
        crate::system_updates::Category::Skill,
        &summary,
        &format!(
            "技能：{}\n類型：{}\n說明：{description}\n技能內容以系統目前登記的版本為準。",
            skill.name, skill.kind
        ),
        crate::system_updates::Source::Owner,
    );
    json!({
        "type": "ack",
        "kind": "skill.upsert",
        "reference": reference,
        "ok": true,
        "skill": skill,
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
        "event": event,
    })
}

/// 使用者從介面刪除一支共用技能。pinned 的與個人技能拒絕；刪掉的是預設種子時 registry 記 tombstone，
/// 之後升級不會再種回來。
pub(super) fn skill_remove(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if name.is_empty() {
        return error_response(reference, "skill name is required");
    }
    let Some(skill) = state.registry.find_imported_skill(&name) else {
        return error_response(reference, "skill not found");
    };
    if skill.owner_agent_id.is_some() {
        return error_response(
            reference,
            "personal skills are removed by their owner agent",
        );
    }
    if skill.pinned {
        return error_response(reference, "skill is pinned; unpin it first");
    }
    if !state.registry.remove_imported_skill(&name) {
        return error_response(reference, "skill not found");
    }
    let event = state.record_system_event(format!("skill removed by owner: {name}"));
    json!({
        "type": "ack",
        "kind": "skill.remove",
        "reference": reference,
        "ok": true,
        "removed": name,
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
        "event": event,
    })
}

pub(super) fn mcp_upsert(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<McpUpsertPayload>(payload) else {
        return error_response(reference, "invalid mcp payload");
    };
    let name = clean_text(input.name);
    if name.is_empty() {
        return error_response(reference, "mcp name is required");
    }
    let transport = input
        .transport
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    let url = clean_text(input.url.unwrap_or_default());
    let mcp = if transport == "http" || (transport.is_empty() && !url.is_empty()) {
        if url.is_empty() {
            return error_response(reference, "http mcp requires a url");
        }
        state.registry.upsert_imported_http_mcp(name, url)
    } else {
        let command = clean_text(input.command);
        if command.is_empty() {
            return error_response(reference, "mcp name and command are required");
        }
        state.registry.upsert_imported_mcp(
            name,
            command,
            clean_string_list(input.args.unwrap_or_default()),
        )
    };
    let event = state.record_system_event(format!("mcp saved: {}", mcp.name));
    json!({
        "type": "ack",
        "kind": "mcp.upsert",
        "reference": reference,
        "ok": true,
        "mcp": mcp,
        "tools": list_tools(&state.registry, state.config.data_dir.clone()),
        "event": event,
    })
}

fn agent_tools_value(state: &AppState) -> Value {
    serde_json::from_str(&state.registry.list_tool_defs_json()).unwrap_or_else(|_| json!([]))
}

pub(super) fn agent_tool_list(state: &AppState, reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "agentTool.list",
        "reference": reference,
        "ok": true,
        "agentTools": agent_tools_value(state),
    })
}

pub(super) fn agent_tool_upsert(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(mut tool) = serde_json::from_value::<crate::model::ToolDef>(payload) else {
        return error_response(reference, "invalid agent tool payload");
    };
    tool.id = clean_text(tool.id);
    tool.display_zh = clean_text(tool.display_zh);
    tool.mcp_tool = clean_text(tool.mcp_tool);
    tool.model = clean_text(tool.model);
    tool.skill = clean_text(tool.skill);
    if tool.id.is_empty() {
        return error_response(reference, "agent tool id is required");
    }
    if tool.display_zh.is_empty() {
        return error_response(reference, "agent tool display name is required");
    }
    if tool.model.is_empty() {
        tool.model = String::from(crate::site_settings::subagent_model());
    }
    let saved = state.registry.upsert_tool_def(tool);
    let event = state.record_system_event(format!("agent tool saved: {}", saved.id));
    json!({
        "type": "ack",
        "kind": "agentTool.upsert",
        "reference": reference,
        "ok": true,
        "tool": saved,
        "agentTools": agent_tools_value(state),
        "event": event,
    })
}

pub(super) fn agent_tool_set_enabled(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = clean_text(
        payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if id.is_empty() {
        return error_response(reference, "agent tool id is required");
    }
    let Some(tool) = state.registry.set_tool_def_enabled(&id, enabled) else {
        return error_response(reference, "unknown agent tool");
    };
    json!({
        "type": "ack",
        "kind": "agentTool.setEnabled",
        "reference": reference,
        "ok": true,
        "tool": tool,
        "agentTools": agent_tools_value(state),
    })
}

pub(super) fn agent_tool_remove(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = clean_text(
        payload
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    );
    if id.is_empty() {
        return error_response(reference, "agent tool id is required");
    }
    let removed = state.registry.remove_tool_def(&id);
    json!({
        "type": "ack",
        "kind": "agentTool.remove",
        "reference": reference,
        "ok": true,
        "removed": removed,
        "agentTools": agent_tools_value(state),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    /// 刪除預設技能要帶 confirm、pinned 的拒絕；刪掉後重跑啟動同步不會長回來。
    #[test]
    fn owner_removes_a_default_skill_and_it_stays_removed() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        crate::skill_defaults::sync_builtin_defaults(&state);
        let name = "dd-helper";
        assert!(state.registry.find_imported_skill(name).is_some());

        let request = format!(r#"{{"kind":"skill.remove","payload":{{"name":"{name}"}}}}"#);
        let unconfirmed = execute_protocol_text(Arc::clone(&state), &request);
        assert_eq!(unconfirmed["needsConfirm"], true, "{unconfirmed}");

        state.registry.set_skill_pinned(name, true);
        let confirmed =
            format!(r#"{{"kind":"skill.remove","payload":{{"name":"{name}"}},"confirm":true}}"#);
        let pinned = execute_protocol_text(Arc::clone(&state), &confirmed);
        assert_eq!(pinned["ok"], false, "{pinned}");

        state.registry.set_skill_pinned(name, false);
        let removed = execute_protocol_text(Arc::clone(&state), &confirmed);
        assert_eq!(removed["ok"], true, "{removed}");

        crate::skill_defaults::sync_builtin_defaults(&state);
        assert!(state.registry.find_imported_skill(name).is_none());
    }
}

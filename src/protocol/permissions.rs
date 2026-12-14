use super::*;

pub(super) fn set_permission_policy(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<PermissionPayload>(payload) else {
        return error_response(reference, "invalid permission payload");
    };
    let policy = state.set_permission_policy(PermissionPolicy {
        mode: input.mode,
        source: String::new(),
        allow: state.permission_policy().allow,
        deny: state.permission_policy().deny,
    });
    let event = state.record_system_event(format!("permission policy set: {:?}", policy.mode));
    json!({
        "type": "ack",
        "kind": "permission.set",
        "reference": reference,
        "ok": true,
        "permission": policy,
        "event": event,
    })
}

/// 讀回 claude 權限白名單（含預設值）。
pub(super) fn claude_permission_get(state: &AppState, reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "permission.claude.get",
        "reference": reference,
        "ok": true,
        "allow": state.claude_permission_allow(),
        "default": crate::agent_workspace::default_permission_allow(),
    })
}

#[derive(serde::Deserialize)]
struct ClaudePermissionPayload {
    #[serde(default)]
    allow: Vec<String>,
}

/// 寫入 claude 權限白名單；下次管家 session 啟動時帶入其 cwd。
pub(super) fn claude_permission_set(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<ClaudePermissionPayload>(payload) else {
        return error_response(reference, "invalid claude permission payload");
    };
    state.set_claude_permission_allow(&input.allow);
    let event = state.record_system_event(format!(
        "claude permission allowlist updated: {} rules",
        input.allow.len()
    ));
    json!({
        "type": "ack",
        "kind": "permission.claude.set",
        "reference": reference,
        "ok": true,
        "allow": input.allow,
        "event": event,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::{PermissionPolicyMode, RuntimeConfig};
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn permission_policy_can_be_changed() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"permission.set","payload":{"mode":"manual"}}"#,
        );

        assert_eq!(response["permission"]["mode"], "manual");
        assert_eq!(state.permission_policy().mode, PermissionPolicyMode::Manual);
    }
}

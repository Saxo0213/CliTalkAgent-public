use super::*;

pub(super) fn create_session(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<SessionPayload>(payload) else {
        return error_response(reference, "invalid session payload");
    };
    let provider = input.provider.unwrap_or_else(|| {
        parse_provider(&state.config.default_provider).unwrap_or_else(|| {
            state.record_system_event(format!(
                "invalid default provider '{}'; falling back to claude",
                state.config.default_provider
            ));
            Provider::Claude
        })
    });
    let session = state.registry.create_session(CreateSession {
        name: clean_text(input.name.unwrap_or_else(|| String::from("Untitled"))),
        provider,
        kind: input.kind.unwrap_or(SessionKind::Butler),
        cwd: clean_text(input.cwd.unwrap_or_else(|| String::from("."))),
        subsystem: None,
    });
    let event = state.record_system_event(format!("session created: {}", session.id));
    json!({
        "type": "ack",
        "kind": "session.create",
        "reference": reference,
        "ok": true,
        "session": session,
        "event": event,
    })
}

/// 把既有 session 綁到指定的 claude 對話編號（providerSessionId），spawn 時以
/// `--resume <該編號>` 接續該段對話。
pub(super) fn set_session_resume(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let session_id = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let provider_session_id = payload
        .get("providerSessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let (Some(session_id), Some(provider_session_id)) = (session_id, provider_session_id) else {
        return error_response(reference, "sessionId and providerSessionId are required");
    };
    match state
        .registry
        .update_session_provider_session_id(&session_id, provider_session_id)
    {
        Some(session) => {
            let event = state.record_system_event(format!("session resume linked: {}", session.id));
            json!({
                "type": "ack",
                "kind": "session.set_resume",
                "reference": reference,
                "ok": true,
                "session": session,
                "event": event,
            })
        }
        None => error_response(reference, "session not found"),
    }
}

/// 還原被封存的 session。payload：`sessionId`（必填）、`provider`（選填）、
/// `clearResume`（選填，清掉舊 providerSessionId）。未指定 provider 時保留原值。
pub(super) fn restore_session(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let session_id = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let Some(session_id) = session_id else {
        return error_response(reference, "sessionId is required");
    };
    let provider = match payload.get("provider").and_then(Value::as_str) {
        Some(value) => match parse_provider(value) {
            Some(provider) => Some(provider),
            None => return error_response(reference, "unknown provider"),
        },
        None => None,
    };
    let clear_resume = payload
        .get("clearResume")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match state
        .registry
        .restore_session(&session_id, provider, clear_resume)
    {
        Some(session) => {
            let event = state.record_system_event(format!("session restored: {}", session.id));
            json!({
                "type": "ack",
                "kind": "session.restore",
                "reference": reference,
                "ok": true,
                "session": session,
                "event": event,
            })
        }
        None => error_response(reference, "session not found"),
    }
}

pub(super) fn create_task(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<TaskPayload>(payload) else {
        return error_response(reference, "invalid task payload");
    };
    let title = clean_text(input.title.unwrap_or_default());
    if title.is_empty() {
        return error_response(reference, "task title is required");
    }
    match state.registry.create_task(CreateTask {
        butler_id: clean_text(
            input
                .butler_id
                .unwrap_or_else(|| String::from("butler_default")),
        ),
        kind: input.kind.unwrap_or(TaskKind::Chore),
        title,
        description: clean_text(input.description.unwrap_or_default()),
        session_id: input
            .session_id
            .map(clean_text)
            .filter(|value| !value.is_empty()),
        requested_by: input
            .requested_by
            .map(clean_text)
            .filter(|value| !value.is_empty()),
        requester_session_id: input
            .requester_session_id
            .map(clean_text)
            .filter(|value| !value.is_empty()),
        requester_agent_id: input
            .requester_agent_id
            .map(clean_text)
            .filter(|value| !value.is_empty()),
    }) {
        Ok(task) => {
            let event = state.record_system_event(format!("task created: {}", task.title));
            json!({
                "type": "ack",
                "kind": "task.create",
                "reference": reference,
                "ok": true,
                "task": task,
                "event": event,
            })
        }
        Err(err) => error_response(reference, err.message()),
    }
}

pub(super) fn update_task_status(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let Some(id) = id else {
        return error_response(reference, "task id is required");
    };
    let Ok(input) = serde_json::from_value::<TaskStatusPayload>(payload) else {
        return error_response(reference, "invalid task status payload");
    };
    let updated = match input.status {
        TaskStatus::Waiting => state.registry.mark_task_waiting(&id),
        TaskStatus::Blocked => state.registry.mark_task_blocked(&id),
        TaskStatus::Review => state.registry.mark_task_review(&id),
        TaskStatus::Failed => state.registry.mark_task_failed(&id),
        TaskStatus::Pending => state.registry.mark_task_pending(&id),
        status => state.registry.set_task_status(&id, status),
    };
    match updated {
        Some(task) => {
            let event = state.record_system_event(format!(
                "task status: {} -> {}",
                task.title,
                task.status.as_str()
            ));
            json!({
                "type": "ack",
                "kind": "task.status",
                "reference": reference,
                "ok": true,
                "task": task,
                "event": event,
            })
        }
        None => error_response(reference, "task not found"),
    }
}

pub(super) fn complete_task(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let Some(id) = id else {
        return error_response(reference, "task id is required");
    };
    let Ok(input) = serde_json::from_value::<TaskCompletePayload>(payload) else {
        return error_response(reference, "invalid task complete payload");
    };
    match state.registry.complete_task(
        &id,
        input
            .summary
            .map(clean_text)
            .filter(|value| !value.is_empty()),
    ) {
        Some(task) => {
            crate::task_memory::record_task_completion_memory(state, &task);
            let event = state.record_system_event(format!("task completed: {}", task.title));
            json!({
                "type": "ack",
                "kind": "task.complete",
                "reference": reference,
                "ok": true,
                "task": task,
                "event": event,
            })
        }
        None => error_response(reference, "task not found"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::memory_store::MemoryStore;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn creating_a_codex_session_preserves_the_requested_provider() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"session.create","payload":{"name":"x","provider":"codex"}}"#,
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["session"]["provider"], "codex");

        let created = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"session.create","payload":{"name":"y"}}"#,
        );
        assert_eq!(created["ok"], true);
        assert_eq!(created["session"]["provider"], "claude");
    }

    #[test]
    fn restoring_a_codex_session_preserves_provider_and_resume_unless_cleared() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state
            .registry
            .insert_legacy_session_for_test(crate::model::Provider::Codex, Some("thread-123"));
        state
            .registry
            .archive_session(&session.id)
            .expect("archived");

        let response = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"session.restore","payload":{{"sessionId":"{}"}}}}"#,
                session.id
            ),
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["session"]["provider"], "codex");
        assert_eq!(response["session"]["status"], "active");
        assert_eq!(response["session"]["providerSessionId"], "thread-123");

        let cleared = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"session.restore","payload":{{"sessionId":"{}","provider":"codex","clearResume":true}}}}"#,
                session.id
            ),
        );
        assert_eq!(cleared["ok"], true, "{cleared}");
        assert_eq!(cleared["session"]["provider"], "codex");
        assert!(cleared["session"]["providerSessionId"].is_null());
    }

    #[test]
    fn omitted_provider_uses_the_configured_default() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.default_provider = String::from("codex");
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"session.create","payload":{"name":"default codex"}}"#,
        );

        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["session"]["provider"], "codex");
    }

    #[test]
    fn task_done_archives_through_protocol() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"task.create","payload":{"title":"finish migration"}}"#,
        );
        let task_id = response["task"]["id"].as_str().expect("task id");

        let done = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"task.status","id":"{}","payload":{{"status":"done"}}}}"#,
                task_id
            ),
        );

        assert_eq!(done["task"]["status"], "archived");
        assert!(done["task"]["completedAt"].is_number());
        assert!(done["task"]["archivedAt"].is_number());
    }

    #[test]
    fn task_complete_stores_summary_through_protocol() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-protocol-task-memory-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"task.create","payload":{"title":"finish migration"}}"#,
        );
        let task_id = response["task"]["id"].as_str().expect("task id");

        let done = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"task.complete","id":"{}","payload":{{"summary":"done"}}}}"#,
                task_id
            ),
        );

        assert_eq!(done["task"]["status"], "archived");
        assert_eq!(done["task"]["summary"], "done");
        let entries = MemoryStore::new(Some(dir.clone())).list().expect("memory");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].source.as_deref(),
            Some(format!("task:{task_id}").as_str())
        );
        assert!(entries[0].text.contains("finish migration"));
        let _ = std::fs::remove_dir_all(dir);
    }
}

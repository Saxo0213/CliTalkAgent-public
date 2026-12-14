use serde_json::{Value, json};

use crate::state::AppState;

pub fn snapshot(state: &AppState) -> Value {
    let tasks = parse_array(&state.registry.list_tasks_json(true));
    let sessions = parse_array(&state.registry.list_sessions_json(true));
    let active_sessions = sessions
        .iter()
        .filter(|session| session["status"].as_str() != Some("archived"))
        .count();
    let archived_sessions = sessions.len().saturating_sub(active_sessions);
    let memory_count = state
        .memory()
        .list()
        .map(|entries| entries.len())
        .unwrap_or(0);
    let task_counts = task_counts(&tasks);
    json!({
        "ok": true,
        "activeSessions": active_sessions,
        "archivedSessions": archived_sessions,
        "tasks": task_counts,
        "discord": state.discord_health(),
        "subsystems": crate::system_subsystems::snapshot(&state.registry),
        "memoryEntries": memory_count,
        "memoryDb": memory_db_status(state),
        "runtimeLoop": parse_value(&state.runtime_loop.snapshot_json()),
        "providerUsage": crate::provider_usage::snapshot(state, false).to_value(),
    })
}

/// 記憶後端健康：有 DB 時回 `pg ok` / `mirror-only`（會 ping PG，最多等 3s）＋ outbox 待補筆數；無 DB（純 JSON 後備）時回 `json`。
fn memory_db_status(state: &AppState) -> Value {
    match &state.memory_db {
        Some(db) => json!({
            "backend": db.health(),
            "outboxPending": db.sqlite.outbox_len().unwrap_or(0),
        }),
        None => json!({ "backend": "json", "outboxPending": 0 }),
    }
}

pub fn render_text(state: &AppState) -> String {
    let status = snapshot(state);
    let tasks = &status["tasks"];
    let discord_state = status["discord"]["state"].as_str().unwrap_or("unknown");
    let loop_state = status["runtimeLoop"]["running"]
        .as_bool()
        .map(|running| if running { "running" } else { "stopped" })
        .unwrap_or("unknown");
    let subsystem_lines = status["subsystems"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|subsystem| {
            format!(
                "- {}: {}",
                subsystem["label"].as_str().unwrap_or("Subsystem"),
                subsystem["health"].as_str().unwrap_or("unknown")
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "CliTalkAgent 狀態總覽\n\n- Runtime loop: {loop_state}\n- Active sessions: {}\n- Archived sessions: {}\n- Tasks: pending {}, running {}, waiting {}, blocked {}, review {}, failed {}, archived {}\n- Discord: {discord_state}\n- Memory entries: {}\n- Memory DB: {} (outbox pending {})\n\n子系統：\n{}",
        status["activeSessions"].as_u64().unwrap_or(0),
        status["archivedSessions"].as_u64().unwrap_or(0),
        tasks["pending"].as_u64().unwrap_or(0),
        tasks["inProgress"].as_u64().unwrap_or(0),
        tasks["waiting"].as_u64().unwrap_or(0),
        tasks["blocked"].as_u64().unwrap_or(0),
        tasks["review"].as_u64().unwrap_or(0),
        tasks["failed"].as_u64().unwrap_or(0),
        tasks["archived"].as_u64().unwrap_or(0),
        status["memoryEntries"].as_u64().unwrap_or(0),
        status["memoryDb"]["backend"].as_str().unwrap_or("unknown"),
        status["memoryDb"]["outboxPending"].as_u64().unwrap_or(0),
        if subsystem_lines.is_empty() {
            "- none".to_string()
        } else {
            subsystem_lines
        }
    )
}

fn task_counts(tasks: &[Value]) -> Value {
    let count = |status: &str| -> usize {
        tasks
            .iter()
            .filter(|task| task["status"].as_str() == Some(status))
            .count()
    };
    json!({
        "pending": count("pending"),
        "inProgress": count("in_progress"),
        "waiting": count("waiting"),
        "blocked": count("blocked"),
        "review": count("review"),
        "failed": count("failed"),
        "archived": count("archived"),
        "done": count("done"),
        "total": tasks.len(),
    })
}

fn parse_array(raw: &str) -> Vec<Value> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn parse_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
}

#[cfg(test)]
mod tests {
    use crate::config::RuntimeConfig;
    use crate::model::TaskKind;
    use crate::registry::CreateTask;
    use crate::state::AppState;

    #[test]
    fn system_status_counts_tasks_and_renders_overview() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("status task"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        state.registry.mark_task_blocked(&task.id);

        let snapshot = super::snapshot(&state);
        assert_eq!(snapshot["tasks"]["blocked"].as_u64(), Some(1));
        assert_eq!(snapshot["memoryDb"]["backend"].as_str(), Some("json"));
        assert_eq!(snapshot["memoryDb"]["outboxPending"].as_u64(), Some(0));
        let text = super::render_text(&state);
        assert!(text.contains("CliTalkAgent 狀態總覽"));
        assert!(text.contains("blocked 1"));
        assert!(text.contains("Memory DB: json"));
    }
}

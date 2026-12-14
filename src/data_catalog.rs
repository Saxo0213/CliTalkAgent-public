use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::{Value, json};

use crate::model::ButlerKind;
use crate::state::AppState;
use crate::tools::list_tools;

pub fn snapshot(state: &AppState) -> Value {
    snapshot_with_rows(state, true)
}

fn snapshot_with_rows(state: &AppState, include_log_rows: bool) -> Value {
    let data_dir = state.config.data_dir.clone();
    let sessions = parse_array(&state.registry.list_sessions_json(true));
    let tasks = parse_array(&state.registry.list_tasks_json(true));
    let butlers = state.registry.list_butlers();
    let skills = parse_array(&state.registry.list_skills_json());
    let mcps = parse_array(&state.registry.list_mcps_json());
    let schedules = parse_array(&state.registry.list_schedules_json(true));
    let discord_routes = parse_array(&state.registry.list_discord_routes_json());
    let (event_count, agent_event_count) = state.catalog_event_counts();
    let events = if include_log_rows {
        parse_array(&state.events_json())
    } else {
        Vec::new()
    };
    let agent_events = if include_log_rows {
        parse_array(&state.agent_events_json())
    } else {
        Vec::new()
    };
    let memories = memory_records(state);
    let files = file_records(data_dir.as_deref());
    let butler_resources = butler_resources(state, &skills, &mcps);
    let system_subsystems = crate::system_subsystems::snapshot(&state.registry);
    let subsystem_sessions = subsystem_sessions(&sessions);
    let parent_child_session_relations = parent_child_session_relations(&sessions);
    let task_relations = task_relations(&tasks);
    let task_status_summary = task_status_summary(&tasks);
    let tools = serde_json::to_value(list_tools(&state.registry, data_dir.clone()))
        .unwrap_or_else(|_| json!([]));

    let mut result = json!({
        "type": "databaseStatus",
        "ok": true,
        "driver": "jsonl-catalog",
        "dataDir": data_dir.as_ref().map(|path| path.display().to_string()),
        "categories": [
            category("registry", "Registry", vec![
                metric("sessions", "Sessions", sessions.len()),
                metric("tasks", "Tasks", tasks.len()),
                metric("taskStatuses", "Task status groups", task_status_summary.len()),
                metric("butlers", "Butlers", butlers.len()),
                metric("systemSubsystems", "System subsystems", system_subsystems.as_array().map(|rows| rows.len()).unwrap_or(0)),
                metric("schedules", "Schedules", schedules.len()),
                metric("discordRoutes", "Discord routes", discord_routes.len()),
            ]),
            category("conversationLogs", "Conversation logs", vec![
                metric("events", "Runtime events", event_count),
                metric("agentEvents", "Session events", agent_event_count),
                metric("memories", "Memory entries", memories.len()),
            ]),
            category("resources", "Resources", vec![
                metric("skills", "SKILL", skills.len()),
                metric("mcps", "MCP", mcps.len()),
                metric("tools", "Tools", list_tools(&state.registry, data_dir.clone()).len()),
            ]),
            category("runtimeFiles", "Runtime files", file_metrics(data_dir.as_deref())),
        ],
        "files": files,
        "butlerResources": butler_resources,
        "systemSubsystems": system_subsystems,
        "tables": [
            table("sessions", "Sessions", vec!["id", "name", "kind", "status", "provider", "rootAgentId", "parentSessionId", "subsystem", "displayRole", "cwd", "createdAt", "completedAt", "archivedAt", "providerSessionId"], sessions),
            table("subsystemSessions", "System subsystem sessions", vec!["id", "name", "status", "provider", "rootAgentId", "parentSessionId", "subsystem", "displayRole", "createdAt", "archivedAt"], subsystem_sessions),
            table("parentChildSessionRelations", "Parent-child session relations", vec!["parentSessionId", "childSessionId", "subsystem", "displayRole", "status", "provider"], parent_child_session_relations),
            table("tasks", "Tasks", vec!["id", "title", "status", "kind", "butlerId", "sessionId", "requestedBy", "requesterSessionId", "requesterAgentId", "createdAt", "updatedAt", "completedAt", "summary"], tasks),
            table("taskStatusSummary", "Task status summary", vec!["status", "count"], task_status_summary),
            table("taskRelations", "Task requester/worker relations", vec!["taskId", "title", "status", "requesterSessionId", "requesterAgentId", "workerSessionId", "workerButlerId", "requestedBy"], task_relations),
            table("butlers", "Butlers", vec!["id", "nick", "kind", "provider", "dataDir", "skills", "mcps", "createdAt"], serde_json::to_value(butlers).unwrap_or_else(|_| json!([]))),
            table("skills", "SKILL", vec!["name", "description", "kind", "enabled", "quarantined", "sourcePath", "createdAt", "updatedAt"], skills),
            table("mcps", "MCP", vec!["name", "command", "args", "enabled", "sourcePath", "createdAt", "updatedAt"], mcps),
            table("tools", "Tools", vec!["name", "kind", "enabled", "available", "detail"], tools),
            table("schedules", "Schedules", vec!["id", "butlerId", "title", "status", "judgmentMode", "intervalSeconds", "nextRunAt", "lastRunAt", "createdAt"], schedules),
            table("discordRoutes", "Discord routes", vec!["channelId", "kind", "butlerId", "createdAt", "updatedAt"], discord_routes),
            table("events", "Runtime events", vec!["id", "kind", "text", "timestampMs"], events),
            table("agentEvents", "Session events", vec!["id", "sessionId", "agentId", "kind", "title", "text", "attachments", "timestampMs"], agent_events),
            table("memories", "Memory entries", vec!["id", "scope", "tags", "source", "text", "createdAt"], memories),
            table("files", "Files", vec!["id", "label", "name", "path", "exists", "bytes"], file_records(data_dir.as_deref())),
            table("butlerResources", "Butler resources", vec!["id", "nick", "kind", "skills", "mcps", "recommendedSkills", "recommendedMcps"], butler_resources),
            table("subsystemResources", "Subsystem resources", vec!["id", "label", "parentButlerId", "internalButlerId", "sessionRootAgentId", "sessionId", "sessionStatus", "provider", "recommendedMcps", "recommendedSkills", "healthSource", "health", "relatedTaskCount"], system_subsystems),
        ],
    });
    if !include_log_rows {
        for table in result["tables"].as_array_mut().unwrap() {
            let rows = table["rows"].take();
            let total = match table["id"].as_str().unwrap_or("") {
                "events" => event_count,
                "agentEvents" => agent_event_count,
                _ => rows.as_array().map_or(0, Vec::len),
            };
            table["rows"] = json!([]);
            table["total"] = json!(total);
            table["paged"] = json!(true);
        }
        for key in ["files", "butlerResources", "systemSubsystems"] {
            result.as_object_mut().unwrap().remove(key);
        }
    }
    result
}

pub fn query_snapshot(state: &AppState, payload: &Value) -> Value {
    let Some(id) = payload.get("tableId").and_then(Value::as_str) else {
        return if payload["metadataOnly"].as_bool() == Some(true) {
            snapshot_with_rows(state, false)
        } else {
            snapshot(state)
        };
    };
    let offset = usize::try_from(payload["offset"].as_u64().unwrap_or(0)).unwrap_or(usize::MAX);
    let limit = payload["limit"].as_u64().unwrap_or(30).clamp(1, 100) as usize;
    let logs = id == "events" || id == "agentEvents";
    let (total, start, rows) = if logs {
        state.catalog_events_page(
            id == "agentEvents",
            offset,
            limit,
            payload["afterId"].as_u64(),
        )
    } else {
        let dir = state.config.data_dir.as_deref();
        let rows = match id {
            "sessions" => parse_array(&state.registry.list_sessions_json(true)),
            "subsystemSessions" => {
                subsystem_sessions(&parse_array(&state.registry.list_sessions_json(true)))
            }
            "parentChildSessionRelations" => parent_child_session_relations(&parse_array(
                &state.registry.list_sessions_json(true),
            )),
            "tasks" => parse_array(&state.registry.list_tasks_json(true)),
            "taskStatusSummary" => {
                task_status_summary(&parse_array(&state.registry.list_tasks_json(true)))
            }
            "taskRelations" => task_relations(&parse_array(&state.registry.list_tasks_json(true))),
            "butlers" => state
                .registry
                .list_butlers()
                .into_iter()
                .filter_map(|row| serde_json::to_value(row).ok())
                .collect(),
            "skills" => parse_array(&state.registry.list_skills_json()),
            "mcps" => parse_array(&state.registry.list_mcps_json()),
            "tools" => list_tools(&state.registry, state.config.data_dir.clone())
                .into_iter()
                .filter_map(|row| serde_json::to_value(row).ok())
                .collect(),
            "schedules" => parse_array(&state.registry.list_schedules_json(true)),
            "discordRoutes" => parse_array(&state.registry.list_discord_routes_json()),
            "memories" => memory_records(state),
            "files" => file_records(dir).as_array().cloned().unwrap_or_default(),
            "butlerResources" => butler_resources(
                state,
                &parse_array(&state.registry.list_skills_json()),
                &parse_array(&state.registry.list_mcps_json()),
            ),
            "subsystemResources" => crate::system_subsystems::snapshot(&state.registry)
                .as_array()
                .cloned()
                .unwrap_or_default(),
            _ => return json!({"ok":false,"error":"unknown catalog table"}),
        };
        let total = rows.len();
        (
            total,
            offset.min(total),
            rows.into_iter().skip(offset).take(limit).collect(),
        )
    };
    let next = start.saturating_add(rows.len());
    let after = if logs {
        rows.last().and_then(|row| row["id"].as_u64())
    } else {
        None
    };
    json!({"ok":true,"id":id,"offset":start,"total":total,"nextAfterId":after,
        "rows":rows.into_iter().map(record_summary).collect::<Vec<_>>(),
        "nextOffset":if next < total {Some(next)} else {None}})
}

fn record_summary(row: Value) -> Value {
    let mut result = serde_json::Map::new();
    for key in [
        "id",
        "name",
        "nick",
        "label",
        "title",
        "status",
        "kind",
        "provider",
        "category",
        "item",
        "count",
        "sessionId",
        "parentSessionId",
        "childSessionId",
        "taskId",
        "channelId",
        "butlerId",
        "agentId",
        "text",
        "summary",
        "description",
        "scope",
        "source",
        "createdAt",
        "updatedAt",
        "timestampMs",
        "lastRunAt",
        "nextRunAt",
    ] {
        if let Some(value) = row
            .get(key)
            .filter(|value| !value.is_null() && !value.is_array() && !value.is_object())
        {
            let value = if let Some(text) = value.as_str() {
                let mut short: String = text.chars().take(160).collect();
                if text.chars().nth(160).is_some() {
                    short.push('…');
                }
                json!(short)
            } else {
                value.clone()
            };
            result.insert(key.to_string(), value);
        }
    }
    Value::Object(result)
}

fn category(id: &str, label: &str, metrics: Vec<Value>) -> Value {
    json!({
        "id": id,
        "label": label,
        "metrics": metrics,
    })
}

fn metric(id: &str, label: &str, count: usize) -> Value {
    json!({
        "id": id,
        "label": label,
        "count": count,
    })
}

fn table<T: Serialize>(id: &str, label: &str, columns: Vec<&'static str>, rows: T) -> Value {
    let rows = serde_json::to_value(rows).unwrap_or_else(|_| json!([]));
    json!({
        "id": id,
        "label": label,
        "columns": columns,
        "rows": rows.as_array().cloned().unwrap_or_default(),
    })
}

fn subsystem_sessions(sessions: &[Value]) -> Vec<Value> {
    sessions
        .iter()
        .filter(|session| session["subsystem"].as_str().is_some())
        .cloned()
        .collect()
}

fn parent_child_session_relations(sessions: &[Value]) -> Vec<Value> {
    sessions
        .iter()
        .filter_map(|session| {
            let parent_session_id = session["parentSessionId"].as_str()?;
            Some(json!({
                "parentSessionId": parent_session_id,
                "childSessionId": session["id"].clone(),
                "subsystem": session["subsystem"].clone(),
                "displayRole": session["displayRole"].clone(),
                "status": session["status"].clone(),
                "provider": session["provider"].clone(),
            }))
        })
        .collect()
}

fn task_relations(tasks: &[Value]) -> Vec<Value> {
    tasks
        .iter()
        .map(|task| {
            json!({
                "taskId": task["id"].clone(),
                "title": task["title"].clone(),
                "status": task["status"].clone(),
                "requesterSessionId": task["requesterSessionId"].clone(),
                "requesterAgentId": task["requesterAgentId"].clone(),
                "workerSessionId": task["sessionId"].clone(),
                "workerButlerId": task["butlerId"].clone(),
                "requestedBy": task["requestedBy"].clone(),
            })
        })
        .collect()
}

fn task_status_summary(tasks: &[Value]) -> Vec<Value> {
    let order = [
        "pending",
        "in_progress",
        "waiting",
        "blocked",
        "review",
        "failed",
        "archived",
        "done",
    ];
    order
        .iter()
        .filter_map(|status| {
            let count = tasks
                .iter()
                .filter(|task| task["status"].as_str() == Some(*status))
                .count();
            (count > 0).then(|| {
                json!({
                    "status": status,
                    "count": count,
                })
            })
        })
        .collect()
}

fn memory_records(state: &AppState) -> Vec<Value> {
    state
        .memory()
        .list()
        .map(|entries| {
            entries
                .into_iter()
                .map(|entry| serde_json::to_value(entry).unwrap_or_else(|_| json!({})))
                .collect()
        })
        .unwrap_or_default()
}

fn file_metrics(data_dir: Option<&Path>) -> Vec<Value> {
    file_records(data_dir)
        .as_array()
        .into_iter()
        .flatten()
        .map(|record| {
            metric(
                record["id"].as_str().unwrap_or("file"),
                record["label"].as_str().unwrap_or("File"),
                usize::from(record["exists"].as_bool().unwrap_or(false)),
            )
        })
        .collect()
}

fn file_records(data_dir: Option<&Path>) -> Value {
    let Some(data_dir) = data_dir else {
        return json!([]);
    };
    let files = [
        ("registry", "registry.json", "Registry"),
        ("events", "events.jsonl", "Runtime event log"),
        ("agentEvents", "agent-events.jsonl", "Session event log"),
        ("memory", "memory.json", "Memory store"),
        ("config", "config.json", "Runtime config"),
        ("auth", "auth.json", "Auth token store"),
    ];
    json!(
        files
            .iter()
            .map(|(id, name, label)| file_record(data_dir, id, name, label))
            .collect::<Vec<_>>()
    )
}

fn file_record(data_dir: &Path, id: &str, name: &str, label: &str) -> Value {
    let path = data_dir.join(name);
    let metadata = fs::metadata(&path).ok();
    json!({
        "id": id,
        "name": name,
        "label": label,
        "path": path.display().to_string(),
        "exists": metadata.is_some(),
        "bytes": metadata.as_ref().map(|meta| meta.len()).unwrap_or(0),
    })
}

fn butler_resources(state: &AppState, skills: &[Value], mcps: &[Value]) -> Vec<Value> {
    let enabled_skills = skills
        .iter()
        .filter(|skill| skill["enabled"].as_bool().unwrap_or(false))
        .filter(|skill| !skill["quarantined"].as_bool().unwrap_or(false))
        .filter_map(|skill| skill["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();
    let enabled_mcps = mcps
        .iter()
        .filter(|mcp| mcp["enabled"].as_bool().unwrap_or(false))
        .filter_map(|mcp| mcp["name"].as_str().map(str::to_string))
        .collect::<Vec<_>>();

    state
        .registry
        .list_butlers()
        .into_iter()
        .map(|butler| {
            let recommended_skills = recommended_skills(&butler.kind);
            let recommended_mcps = recommended_mcps(&butler.kind);
            let effective_skills = if butler.skills.is_empty() {
                enabled_skills.clone()
            } else {
                butler.skills.clone()
            };
            let effective_mcps = if butler.mcps.is_empty() {
                enabled_mcps.clone()
            } else {
                butler.mcps.clone()
            };
            json!({
                "id": butler.id,
                "nick": butler.nick,
                "kind": format!("{:?}", butler.kind).to_ascii_lowercase(),
                "skills": effective_skills,
                "mcps": effective_mcps,
                "recommendedSkills": recommended_skills,
                "recommendedMcps": recommended_mcps,
            })
        })
        .collect()
}

fn recommended_skills(kind: &ButlerKind) -> Vec<&'static str> {
    match kind {
        ButlerKind::System => vec!["backend-maintenance"],
        ButlerKind::Legacy => vec![],
        ButlerKind::Dd => vec!["dd-helper"],
        ButlerKind::Memory => vec!["semantic-memory"],
        ButlerKind::Schedule => vec!["script-schedules"],
        ButlerKind::Git => vec![],
        ButlerKind::Custom => vec!["semantic-memory"],
    }
}

fn recommended_mcps(kind: &ButlerKind) -> Vec<&'static str> {
    match kind {
        ButlerKind::Dd => vec![
            "discord_health",
            "discord_recent_events",
            "send_discord_message",
        ],
        ButlerKind::System | ButlerKind::Schedule => vec!["clitalk"],
        ButlerKind::Legacy => vec![],
        ButlerKind::Git | ButlerKind::Memory | ButlerKind::Custom => vec!["clitalk"],
    }
}

fn parse_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Vec<Value>>(raw).unwrap_or_default()
}

#[cfg(test)]
mod lazy_tests {
    use super::*;
    use crate::config::RuntimeConfig;

    #[test]
    fn lazy_catalog_metadata_and_pages_are_bounded_summaries() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        for _ in 0..80 {
            state.record_system_event("測試".repeat(500));
        }
        let metadata = query_snapshot(&state, &json!({"metadataOnly":true}));
        let tables = metadata["tables"].as_array().unwrap();
        assert!(
            tables
                .iter()
                .all(|table| table["rows"].as_array().unwrap().is_empty())
        );
        let count = tables.iter().find(|table| table["id"] == "events").unwrap()["total"]
            .as_u64()
            .unwrap();
        assert!(count >= 80);
        let page = query_snapshot(&state, &json!({"tableId":"events","limit":30}));
        assert_eq!(page["rows"].as_array().unwrap().len(), 30);
        assert_eq!(page["nextOffset"], 30);
        assert!(page["rows"][0]["text"].as_str().unwrap().chars().count() <= 161);
        let next = query_snapshot(&state, &json!({"tableId":"events","offset":30,"limit":30}));
        assert_ne!(page["rows"][29]["id"], next["rows"][0]["id"]);
        let end = query_snapshot(
            &state,
            &json!({"tableId":"events","offset":u64::MAX,"limit":99999}),
        );
        assert!(end["rows"].as_array().unwrap().is_empty());
        assert!(end["nextOffset"].is_null());
    }

    #[test]
    fn lazy_catalog_rejects_unknown_tables_and_caps_each_page() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        for _ in 0..120 {
            state.record_system_event("short");
        }
        let page = query_snapshot(&state, &json!({"tableId":"events","limit":99999}));
        assert_eq!(page["rows"].as_array().unwrap().len(), 100);
        assert_eq!(
            query_snapshot(&state, &json!({"tableId":"not_a_table"}))["ok"],
            false
        );
        let row = record_summary(
            json!({"id":"x","text":"a".repeat(500),"attachments":["large"],"secret":"hidden"}),
        );
        assert!(row.get("attachments").is_none());
        assert!(row.get("secret").is_none());
        assert!(row["text"].as_str().unwrap().len() <= 163);
    }

    #[test]
    fn lazy_catalog_cursor_survives_log_retention_between_pages() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        for _ in 0..2000 {
            state.record_system_event("short");
        }
        let first = query_snapshot(&state, &json!({"tableId":"events","limit":30}));
        let last = first["rows"][29]["id"].as_u64().unwrap();
        state.record_system_event("arrived while browsing");
        let second = query_snapshot(
            &state,
            &json!({"tableId":"events","offset":30,"afterId":last,"limit":30}),
        );
        assert_eq!(second["rows"][0]["id"], last + 1);
    }
}

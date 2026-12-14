use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::adapters::{
    AdapterPrompt, parse_provider, parse_turn_output, provider_name,
    turn_command_from_parts_with_profile,
};
use crate::config::{PermissionPolicy, PermissionPolicyMode};
use crate::cx_tool::{CxRequest, run_cx};
use crate::discord::prepare_discord_messages;
use crate::discord_bridge::{DiscordRouteInput, format_nickname, route_inbound, upsert_route};
use crate::mcp_bridge::{McpCall, list_mcp_tools};
use crate::memory_store::{SaveMemoryInput, SearchMemoryInput};
use crate::model::{
    ButlerKind, DeliverTarget, Provider, ScheduleStatus, ScriptRuntime, Session, SessionKind,
    SessionStatus, TaskKind, TaskStatus, ToolKind,
};
use crate::process_runner::{ProcessRequest, ProcessRunner};
use crate::provider_profile::build_adapter_profile;
use crate::registry::{
    CreateSchedule, CreateScriptSchedule, CreateSession, CreateTask, UpdateDiscordSettings,
};
use crate::state::AppState;
use crate::system_subsystems;
use crate::tools::list_tools;

mod adapters;
mod chat;
mod common;
mod config;
mod discord;
mod factory;
mod file_locks;
mod files;
mod llm_sources;
mod maintenance;
mod mcp;
mod memory;
mod permissions;
mod query;
mod schedules;
mod sessions;
mod system_update;
mod telegram;
mod tools;
mod types;
mod ui;

use self::adapters::*;
pub(crate) use self::chat::resolve_session_system_prompt;
pub(crate) use self::chat::resume_recoverable_pending_turns;
use self::chat::*;
pub(crate) use self::chat::{
    InboundAttachmentRequest, download_url_bytes, process_inbound_attachments,
};
use self::common::*;
use self::config::*;
use self::discord::*;
use self::factory::*;
use self::file_locks::*;
use self::files::*;
use self::llm_sources::*;
use self::maintenance::*;
use self::mcp::*;
use self::memory::*;
use self::permissions::*;
use self::query::query_resource;
pub use self::query::{member_snapshot_message, snapshot_message};
use self::schedules::*;
use self::sessions::*;
use self::system_update::*;
use self::telegram::*;
use self::tools::*;
use self::types::*;
use self::ui::*;

pub fn execute_protocol_text(state: Arc<AppState>, text: &str) -> Value {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return error_response(None, "empty protocol message");
    }

    let Ok(message) = serde_json::from_str::<ProtocolMessage>(trimmed) else {
        let event = state.record_user_event(trimmed.to_string());
        return json!({"type": "event", "ok": true, "event": event});
    };

    execute_protocol_message(state, message)
}

pub fn execute_protocol_json(state: Arc<AppState>, body: &str) -> Value {
    match serde_json::from_str::<ProtocolMessage>(body.trim()) {
        Ok(message) => execute_protocol_message(state, message),
        Err(_) => error_response(None, "invalid protocol payload"),
    }
}

/// 判斷協定 kind 是否為破壞性操作；破壞性 kind 缺頂層 `confirm:true` 時會被拒絕、不進 dispatch。
pub(crate) fn requires_confirm(kind: &str) -> bool {
    matches!(
        kind,
        "file.delete"
            | "file.write"
            | "file.create"
            | "file.rename"
            | "adapter.execute"
            | "config.set"
            | "backend.rebuildRestart"
            | "session.archive"
            | "discord.route.remove"
            | "llmSource.remove"
            | "skill.remove"
    )
}

/// `requires_confirm` 缺 `confirm:true` 時的統一拒絕回覆，帶 `needsConfirm:true` 旗標供呼叫端補上後重送。
fn confirm_required_response(reference: Option<String>, kind: &str) -> Value {
    json!({
        "type": "error",
        "reference": reference,
        "ok": false,
        "needsConfirm": true,
        "kind": kind,
        "error": format!("此操作「{kind}」具破壞性，需在最上層帶 confirm:true 才會執行"),
    })
}

fn execute_protocol_message(state: Arc<AppState>, message: ProtocolMessage) -> Value {
    let kind = message.kind.clone();
    if requires_confirm(&kind) && !message.confirm {
        return confirm_required_response(message.reference, &kind);
    }
    match message.kind.as_str() {
        "query" => query_resource(
            &state,
            message.reference,
            message.resource.as_deref(),
            &message.payload,
        ),
        "message.preflight" => preflight_message(&state, message.reference, message.payload),
        "message.send" => send_message(&state, message.reference, message.text, message.payload),
        "message.stop" => stop_message(&state, message.reference, message.payload),
        "maintenance.run" => {
            let maintenance = crate::maintenance::run_background_tick(&state);
            json!({
                "type": "ack",
                "kind": "maintenance.run",
                "reference": message.reference,
                "ok": true,
                "maintenance": maintenance,
            })
        }
        "loop.start" => {
            let tick_state = Arc::clone(&state);
            let changed = state
                .runtime_loop
                .start(move || crate::maintenance::run_runtime_tick(&tick_state));
            let event = state.record_system_event(if changed {
                "runtime loop started"
            } else {
                "runtime loop already running"
            });
            json!({
                "type": "ack",
                "kind": "loop.start",
                "reference": message.reference,
                "ok": true,
                "changed": changed,
                "loop": value_from_json(&state.runtime_loop.snapshot_json()),
                "event": event,
            })
        }
        "loop.stop" => {
            let changed = state.runtime_loop.stop();
            let event = state.record_system_event(if changed {
                "runtime loop stopped"
            } else {
                "runtime loop already stopped"
            });
            json!({
                "type": "ack",
                "kind": "loop.stop",
                "reference": message.reference,
                "ok": true,
                "changed": changed,
                "loop": value_from_json(&state.runtime_loop.snapshot_json()),
                "event": event,
            })
        }
        "backend.rebuildRestart" => {
            backend_rebuild_restart(Arc::clone(&state), message.reference, message.payload)
        }
        "session.create" => create_session(&state, message.reference, message.payload),
        "session.set_resume" => set_session_resume(&state, message.reference, message.payload),
        "session.freshReset" => {
            chat::fresh_reset_session(Arc::clone(&state), message.reference, message.payload)
        }
        "session.restore" => restore_session(&state, message.reference, message.payload),
        "file.lock" => file_lock(&state, message.reference, message.payload),
        "file.check" => file_check(&state, message.reference, message.payload),
        "file.unlock" => file_unlock(&state, message.reference, message.payload),
        "file.locks" => file_locks_list(&state, message.reference, message.payload),
        "session.archive" => {
            let Some(id) = message.id.as_deref() else {
                return error_response(message.reference, "session id is required");
            };
            let Some(existing_session) = state.registry.find_session(id) else {
                return error_response(message.reference, "session not found");
            };
            let archive_summary = build_session_archive_summary(&state, &existing_session);
            let summary_agent_event = state.record_agent_event(
                existing_session.id.clone(),
                existing_session
                    .root_agent_id
                    .clone()
                    .unwrap_or_else(|| String::from("adapter")),
                "done",
                archive_summary.summary.clone(),
            );
            match state
                .registry
                .archive_session_with_title(id, archive_summary.title.clone())
            {
                Some(session) => {
                    let event = state.record_system_event(format!(
                        "session archived: {} ({})",
                        session.id, archive_summary.title
                    ));
                    json!({
                        "type": "ack",
                        "kind": "session.archive",
                        "reference": message.reference,
                        "ok": true,
                        "session": session,
                        "summary": archive_summary.summary,
                        "title": archive_summary.title,
                        "agentEvent": summary_agent_event,
                        "event": event,
                    })
                }
                None => error_response(message.reference, "session not found"),
            }
        }
        "session.complete" => {
            let Some(id) = message.id.as_deref() else {
                return error_response(message.reference, "session id is required");
            };
            match state.registry.complete_session(id) {
                Some(session) => {
                    let event =
                        state.record_system_event(format!("session completed: {}", session.id));
                    json!({
                        "type": "ack",
                        "kind": "session.complete",
                        "reference": message.reference,
                        "ok": true,
                        "session": session,
                        "event": event,
                    })
                }
                None => error_response(message.reference, "session not found"),
            }
        }
        "session.rename" => {
            let Some(id) = message.id.as_deref() else {
                return error_response(message.reference, "session id is required");
            };
            let title = message
                .payload
                .get("title")
                .and_then(|value| value.as_str())
                .map(|value| clean_text(value.to_string()))
                .unwrap_or_default();
            if title.is_empty() {
                return error_response(message.reference, "session title is required");
            }
            match state.registry.rename_session(id, title) {
                Some(session) => {
                    let event =
                        state.record_system_event(format!("session renamed: {}", session.id));
                    json!({
                        "type": "ack",
                        "kind": "session.rename",
                        "reference": message.reference,
                        "ok": true,
                        "session": session,
                        "event": event,
                    })
                }
                None => error_response(message.reference, "session not found"),
            }
        }
        "session.setModel" => {
            let Some(id) = message.id.as_deref() else {
                return error_response(message.reference, "session id is required");
            };
            let Some(session) = state.registry.find_session(id) else {
                return error_response(message.reference, "session not found");
            };
            let raw = message
                .payload
                .get("model")
                .and_then(|value| value.as_str())
                .unwrap_or("");
            let model = match crate::model::normalize_model_for_provider(&session.provider, raw) {
                Ok(model) => model,
                Err(err) => return error_response(message.reference, err),
            };
            state.registry.set_session_model(id, model.as_deref());
            let event = state.record_system_event(format!(
                "session model set: {} → {}",
                id,
                model.as_deref().unwrap_or("(default)")
            ));
            json!({
                "type": "ack",
                "kind": "session.setModel",
                "reference": message.reference,
                "ok": true,
                "sessionId": id,
                "model": model,
                "sessionModels": value_from_json(&state.registry.list_session_models_json()),
                "event": event,
            })
        }
        "task.create" => create_task(&state, message.reference, message.payload),
        "task.status" => update_task_status(&state, message.reference, message.id, message.payload),
        "task.complete" => complete_task(&state, message.reference, message.id, message.payload),
        "tools.list" => tools_list(&state, message.reference),
        "tool.setEnabled" => set_tool_enabled(&state, message.reference, message.payload),
        "skill.upsert" => skill_upsert(&state, message.reference, message.payload),
        "skill.remove" => skill_remove(&state, message.reference, message.payload),
        "mcp.upsert" => mcp_upsert(&state, message.reference, message.payload),
        "agentTool.list" => agent_tool_list(&state, message.reference),
        "agentTool.upsert" => agent_tool_upsert(&state, message.reference, message.payload),
        "agentTool.setEnabled" => {
            agent_tool_set_enabled(&state, message.reference, message.payload)
        }
        "agentTool.remove" => agent_tool_remove(&state, message.reference, message.payload),
        "system.subsystem.ensureSession" => {
            system_subsystem_ensure_session(&state, message.reference, message.payload)
        }
        "system.subsystem.resetSession" => {
            system_subsystem_reset_session(&state, message.reference, message.payload)
        }
        "schedule.create" => create_schedule(&state, message.reference, message.payload),
        "schedule.createScript" => {
            create_script_schedule(&state, message.reference, message.payload)
        }
        "schedule.status" => {
            update_schedule_status(&state, message.reference, message.id, message.payload)
        }
        "schedule.deliver" => {
            set_schedule_deliver(&state, message.reference, message.id, message.payload)
        }
        "schedule.update" => {
            update_schedule(&state, message.reference, message.id, message.payload)
        }
        "schedule.recentDecisions" => {
            schedule_recent_decisions(&state, message.reference, message.payload)
        }
        "schedule.reviewOverride" => {
            schedule_review_override(&state, message.reference, message.payload)
        }
        "factory2.request" => factory2_request(&state, message.reference, message.payload),
        "factory2.answer" => factory2_answer(&state, message.reference, message.payload),
        "factory2.status" => factory2_status(&state, message.reference, message.payload),
        "factory2.search" => factory2_search(&state, message.reference, message.payload),
        "factory2.adopt" => factory2_adopt(&state, message.reference, message.payload),
        "factory2.params" => factory2_params(&state, message.reference, message.payload),
        "system_update.add" => system_update_add(&state, message.reference, message.payload),
        "system_update.list" => system_update_list(&state, message.reference, message.payload),
        "system_update.query" => system_update_query(&state, message.reference, message.payload),
        "adapter.preview" => adapter_preview(&state, message.reference, message.payload),
        "adapter.execute" => adapter_execute(&state, message.reference, message.payload),
        "provider.login" => provider_login(message.reference, message.payload),
        "llmSource.list" => llm_source_list(&state, message.reference),
        "llmSource.upsert" => llm_source_upsert(&state, message.reference, message.payload),
        "llmSource.remove" => llm_source_remove(&state, message.reference, message.payload),
        "llmSource.setDefault" => {
            llm_source_set_default(&state, message.reference, message.payload)
        }
        "llmSource.setFallbackEnabled" => {
            llm_source_set_fallback_enabled(&state, message.reference, message.payload)
        }
        "llmSource.setFallbackOrder" => {
            llm_source_set_fallback_order(&state, message.reference, message.payload)
        }
        "llmSource.moveFallback" => {
            llm_source_move_fallback(&state, message.reference, message.payload)
        }
        "llmSource.login" => llm_source_login(&state, message.reference, message.payload),
        "llmSource.check" => llm_source_check(&state, message.reference, message.payload),
        "llmSource.usage" => llm_source_usage(&state, message.reference, message.payload),
        "llmSource.test" => llm_source_test(&state, message.reference, message.payload),
        "permission.set" => set_permission_policy(&state, message.reference, message.payload),
        "permission.claude.get" => claude_permission_get(&state, message.reference),
        "permission.claude.set" => {
            claude_permission_set(&state, message.reference, message.payload)
        }
        "config.set" => config_set(&state, message.reference, message.payload),
        "discord.preview" => discord_preview(message.reference, message.payload),
        "discord.inbound" => discord_inbound(&state, message.reference, message.payload),
        "telegram.inbound" => telegram_inbound(&state, message.reference, message.payload),
        "discord.route.set" => discord_route_set(&state, message.reference, message.payload),
        "discord.route.remove" => discord_route_remove(&state, message.reference, message.payload),
        "discord.route.resolve" => {
            discord_route_resolve(&state, message.reference, message.payload)
        }
        "discord.nickname" => discord_nickname(message.reference, message.payload),
        "discord.settings" => discord_settings(&state, message.reference),
        "discord.save" => discord_save(&state, message.reference, message.payload),
        "ui.request" => ui_request(&state, message.reference, message.payload),
        "ui.resolve" => ui_resolve(&state, message.reference, message.id, message.payload),
        "mcp.tools" => mcp_tools(message.reference),
        "mcp.call" => mcp_call(Arc::clone(&state), message.reference, message.payload),
        "memory.save" => memory_save(&state, message.reference, message.payload),
        "memory.search" => memory_search(&state, message.reference, message.payload),
        "memory.semantic" => memory_semantic(&state, message.reference, message.payload),
        "memory.list" => memory_list(&state, message.reference),
        "memory.status" => memory_status(&state, message.reference),
        "cx.run" => cx_run(&state, message.reference, message.payload),
        "folder.pick" => folder_pick(message.reference, message.payload),
        "folder.tree" => folder_tree(message.reference, message.payload),
        "file.roots" => file_roots(message.reference),
        "file.tree" => file_tree(&state, message.reference, message.payload),
        "file.list" => file_list(&state, message.reference, message.payload),
        "file.search" => file_search(&state, message.reference, message.payload),
        "file.read" => file_read(&state, message.reference, message.payload),
        "file.write" => file_write(&state, message.reference, message.payload),
        "file.create" => file_create(&state, message.reference, message.payload),
        "file.delete" => file_delete(&state, message.reference, message.payload),
        "file.rename" => file_rename(&state, message.reference, message.payload),
        "agent.event" => agent_event(&state, message.reference, message.payload),
        other => error_response(
            message.reference,
            &format!("unknown protocol kind: {other}"),
        ),
    }
}

fn backend_rebuild_restart(
    state: Arc<AppState>,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let request = crate::backend_handoff::parse_restart_request(&payload);
    match crate::backend_handoff::schedule_backend_rebuild_restart(Arc::clone(&state), request) {
        Ok(schedule) => {
            let event = state.record_system_event("backend restart handoff scheduled");
            json!({
                "type": "ack",
                "kind": "backend.rebuildRestart",
                "reference": reference,
                "ok": true,
                "message": "backend restart handoff scheduled",
                "delaySeconds": schedule.delay_seconds,
                "graceSeconds": schedule.grace_seconds,
                "activeSessions": schedule.active_sessions,
                "logPath": schedule.log_path.display().to_string(),
                "markerPath": schedule.marker_path.display().to_string(),
                "event": event,
            })
        }
        Err(err) => error_response(reference, &err),
    }
}

struct SessionArchiveSummary {
    title: String,
    summary: String,
}

fn build_session_archive_summary(state: &AppState, session: &Session) -> SessionArchiveSummary {
    let events = state.agent_events_for_session(&session.id);
    let meaningful = events
        .iter()
        .filter(|event| event.kind != "thinking" && event.kind != "tool")
        .filter(|event| !event.text.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>();
    let user_texts = meaningful
        .iter()
        .filter(|event| event.kind == "user" || event.kind == "message.send")
        .collect::<Vec<_>>();
    let assistant_texts = meaningful
        .iter()
        .filter(|event| event.kind == "message" || event.kind == "error" || event.kind == "done")
        .collect::<Vec<_>>();
    let last_user = user_texts
        .last()
        .map(|event| compact_text(&event.text, 120))
        .filter(|text| !text.is_empty());
    let last_assistant = assistant_texts
        .last()
        .map(|event| compact_text(&event.text, 160))
        .filter(|text| !text.is_empty());
    let title_source = last_user
        .as_deref()
        .or(last_assistant.as_deref())
        .unwrap_or(session.name.as_str());
    let title = compact_title(title_source, session);
    let summary = if meaningful.is_empty() {
        format!(
            "封存摘要：這個 session 尚無有效對話內容。原標題：{}。",
            session.name
        )
    } else {
        let mut lines = vec![
            format!("封存摘要：{title}"),
            format!("訊息數：{} 則", meaningful.len()),
        ];
        if let Some(text) = last_user {
            lines.push(format!("最後需求：{text}"));
        }
        if let Some(text) = last_assistant {
            lines.push(format!("最後回覆：{text}"));
        }
        lines.join("\n")
    };
    SessionArchiveSummary { title, summary }
}

fn compact_title(text: &str, session: &Session) -> String {
    let cleaned = compact_text(text, 42);
    if cleaned.is_empty() {
        return compact_text(&session.name, 42);
    }
    cleaned
}

fn compact_text(text: &str, max_chars: usize) -> String {
    let mut cleaned = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['"', '\'', '`', '。', '.', '，', ','])
        .to_string();
    if cleaned.starts_with("[Discord :") {
        if let Some(index) = cleaned.find(']') {
            cleaned = cleaned[index + 1..].trim().to_string();
        }
    }
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let mut out = cleaned
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    out.push('…');
    out
}

fn system_subsystem_ensure_session(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let subsystem_id = payload
        .get("subsystemId")
        .or_else(|| payload.get("id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if subsystem_id.is_empty() {
        return error_response(reference, "subsystem id is required");
    }
    match state.registry.ensure_system_subsystem_session(subsystem_id) {
        Some(session) => json!({
            "type": "ack",
            "kind": "system.subsystem.ensureSession",
            "reference": reference,
            "ok": true,
            "session": session,
            "systemSubsystems": system_subsystems::snapshot(&state.registry),
        }),
        None => error_response(reference, "system subsystem not found"),
    }
}

fn system_subsystem_reset_session(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let subsystem_id = payload
        .get("subsystemId")
        .or_else(|| payload.get("id"))
        .and_then(|value| value.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if subsystem_id.is_empty() {
        return error_response(reference, "subsystem id is required");
    }
    match state.registry.reset_system_subsystem_session(subsystem_id) {
        Some(session) => {
            let event = state.record_system_event(format!(
                "system subsystem session reset: {subsystem_id} {}",
                session.id
            ));
            json!({
                "type": "ack",
                "kind": "system.subsystem.resetSession",
                "reference": reference,
                "ok": true,
                "session": session,
                "event": event,
                "systemSubsystems": system_subsystems::snapshot(&state.registry),
            })
        }
        None => error_response(reference, "system subsystem not found"),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use super::execute_protocol_text;
    use crate::config::RuntimeConfig;
    use crate::model::{Provider, SessionKind};
    use crate::registry::CreateSession;
    use crate::state::AppState;

    #[test]
    fn archiving_session_records_summary_and_renames_title() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state.registry.create_session(CreateSession {
            name: String::from("Untitled session"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        state.record_agent_event(
            session.id.clone(),
            "adapter",
            "user",
            "請檢查登入流程並修正錯誤",
        );
        state.record_agent_event(
            session.id.clone(),
            "adapter",
            "message",
            "已檢查登入流程，修正 token 驗證錯誤。",
        );

        let response = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"session.archive","id":"{}","confirm":true}}"#,
                session.id
            ),
        );

        assert_eq!(response["ok"], true);
        assert_eq!(response["title"], "請檢查登入流程並修正錯誤");
        assert!(response["summary"].as_str().unwrap().contains("最後需求"));
        assert!(
            response["agentEvent"]["text"]
                .as_str()
                .unwrap()
                .contains("封存摘要")
        );
        let archived = state.registry.find_session(&session.id).expect("session");
        assert_eq!(archived.name, "請檢查登入流程並修正錯誤");
        assert!(archived.completed_at.is_some());
        assert!(archived.archived_at.is_some());
    }

    #[test]
    fn session_model_validation_uses_the_session_provider() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let codex = state.registry.create_session(CreateSession {
            name: String::from("Codex"),
            provider: Provider::Codex,
            kind: SessionKind::Legacy,
            cwd: String::from("."),
            subsystem: None,
        });

        let rejected = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"session.setModel","id":"{}","payload":{{"model":"opus"}}}}"#,
                codex.id
            ),
        );
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert!(
            rejected["error"]
                .as_str()
                .unwrap_or_default()
                .contains("Codex")
        );

        let accepted = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"session.setModel","id":"{}","payload":{{"model":"gpt-5.2-codex"}}}}"#,
                codex.id
            ),
        );
        assert_eq!(accepted["ok"], true, "{accepted}");
        assert_eq!(accepted["model"], "gpt-5.2-codex");
    }

    #[test]
    fn destructive_kind_without_confirm_is_rejected_and_not_performed() {
        let data_dir = std::env::temp_dir().join("clitalk-confirm-gate-file-delete");
        let _ = std::fs::remove_dir_all(&data_dir);
        let dir = data_dir.join("agents").join("agent_test");
        std::fs::create_dir_all(&dir).expect("agent workspace");
        let file = dir.join("keep.txt");
        std::fs::write(&file, "hello").expect("seed file");

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        let state = Arc::new(AppState::new(config));

        let rejected = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.delete","payload":{{"path":"{}"}}}}"#,
                file.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(rejected["ok"], false);
        assert_eq!(rejected["needsConfirm"], true);
        assert!(
            file.exists(),
            "file must not be deleted without confirm:true"
        );

        let performed = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"file.delete","payload":{{"path":"{}"}},"confirm":true}}"#,
                file.display().to_string().replace('\\', "\\\\")
            ),
        );
        assert_eq!(performed["ok"], true);
        assert!(
            !file.exists(),
            "file must be deleted once confirm:true is sent"
        );

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn config_set_without_confirm_is_rejected_and_config_not_changed() {
        let dir = std::env::temp_dir().join("clitalk-confirm-gate-config-set");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        assert!(!state.config.allow_integrated_terminal);

        let rejected = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"allowIntegratedTerminal":true}}}"#,
        );
        assert_eq!(rejected["ok"], false);
        assert_eq!(rejected["needsConfirm"], true);
        assert!(
            !state.config.allow_integrated_terminal,
            "config must be unchanged without confirm"
        );
        assert!(
            !dir.join("config.json").exists(),
            "config.json must not be written without confirm"
        );

        let performed = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"allowIntegratedTerminal":true}},"confirm":true}"#,
        );
        assert_eq!(performed["ok"], true);
        assert!(dir.join("config.json").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_destructive_kind_is_not_gated_by_confirm() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(Arc::clone(&state), r#"{"kind":"memory.list"}"#);
        assert_ne!(response["needsConfirm"], serde_json::json!(true));
    }

    #[test]
    fn requires_confirm_covers_the_recon_verified_destructive_set() {
        for kind in [
            "file.delete",
            "file.write",
            "file.create",
            "file.rename",
            "adapter.execute",
            "config.set",
            "backend.rebuildRestart",
            "session.archive",
            "discord.route.remove",
        ] {
            assert!(super::requires_confirm(kind), "{kind} must require confirm");
        }
        assert!(!super::requires_confirm("schedule.create"));
    }

    /// 掃描 Rust 原始碼中每個 match arm `=>` 左側的所有引號字串（含 OR-pattern），
    /// 把命中破壞性關鍵字、但既不在 `requires_confirm` 也不在白名單的 kind 收進 `violations`。
    /// 回傳 `(violations, examined_count)`。
    fn scan_unaccounted_destructive_kinds(source: &str) -> (Vec<String>, usize) {
        const KNOWN_REVERSIBLE_EXCEPTIONS: &[(&str, &str)] = &[
            (
                "agentTool.remove",
                "移除自訂 agent 工具定義，可重新 upsert，非硬碟資料流失",
            ),
            ("tool.setEnabled", "工具開關切換，可逆"),
            ("agentTool.setEnabled", "自訂工具開關切換，可逆"),
            ("session.setModel", "session 模型偏好設定，可逆"),
            (
                "session.set_resume",
                "把 session 綁定既有 claude 對話標記，可重新綁定，非資料流失",
            ),
            ("permission.set", "權限政策切換，可逆；敏感度分級留待未來"),
            ("permission.claude.set", "claude 權限政策切換，可逆"),
            ("discord.route.set", "Discord 路由設定，可逆"),
            (
                "llmSource.setDefault",
                "LLM 來源選用切換，可隨時切回系統預設，非資料流失",
            ),
            (
                "llmSource.setFallbackEnabled",
                "LLM 來源輪替開關，可隨時切回，非資料流失",
            ),
            (
                "llmSource.setFallbackOrder",
                "LLM 來源輪替順序設定，可再次調整，非資料流失",
            ),
            (
                "discord.settings",
                "純讀取 Discord 設定（唯讀查詢），命中純屬 \"set\" 字面巧合",
            ),
        ];
        const KEYWORDS: &[&str] = &[
            "delete", "remove", "execute", ".set", "restart", "archive", "commit",
        ];

        let mut violations = Vec::new();
        let mut examined = 0usize;
        for line in source.lines() {
            let trimmed = line.trim_start();
            if !trimmed.starts_with('"') {
                continue;
            }
            let Some(arrow_idx) = trimmed.find("=>") else {
                continue;
            };
            let pattern_part = &trimmed[..arrow_idx];
            for (idx, segment) in pattern_part.split('"').enumerate() {
                if idx % 2 == 0 {
                    continue;
                }
                let kind = segment;
                if !KEYWORDS.iter().any(|kw| kind.contains(kw)) {
                    continue;
                }
                examined += 1;
                let explicitly_gated = super::requires_confirm(kind);
                let explicitly_exempted = KNOWN_REVERSIBLE_EXCEPTIONS
                    .iter()
                    .any(|(exempted_kind, _reason)| *exempted_kind == kind);
                if !explicitly_gated && !explicitly_exempted {
                    violations.push(kind.to_string());
                }
            }
        }
        (violations, examined)
    }

    /// 掃描 `protocol.rs` 中每個命中破壞性關鍵字的 kind，必須在 `requires_confirm` 或白名單中。
    #[test]
    fn every_destructive_looking_kind_is_explicitly_accounted_for() {
        let source = include_str!("protocol.rs");
        let (violations, examined) = scan_unaccounted_destructive_kinds(source);
        assert!(
            violations.is_empty(),
            "these kinds match a destructive-looking keyword but are neither in \
             requires_confirm() nor in KNOWN_REVERSIBLE_EXCEPTIONS — a new destructive kind \
             may have been added without a confirm gate: {violations:?}"
        );
        assert!(
            examined >= 11,
            "guard scan found too few destructive-looking kinds ({examined}) — \
             source scanning may be broken"
        );
    }

    /// 驗證掃描器對 OR-pattern（`"a" | "b" =>`）中的每個 kind 都各自檢查。
    #[test]
    fn guard_scanner_examines_every_kind_in_an_or_pattern_not_just_the_first() {
        let ungated = r#"    "probe.deleteTemp" | "probe.removeTemp" => handle(),"#;
        let (violations, examined) = scan_unaccounted_destructive_kinds(ungated);
        assert_eq!(
            examined, 2,
            "both kinds in the OR-pattern must be examined, not just the first"
        );
        assert!(
            violations.iter().any(|k| k == "probe.deleteTemp")
                && violations.iter().any(|k| k == "probe.removeTemp"),
            "scanner must flag BOTH ungated destructive kinds in an OR-pattern, got: {violations:?}"
        );

        let second_ungated = r#"    "file.delete" | "probe.removeTemp" => handle(),"#;
        let (violations2, examined2) = scan_unaccounted_destructive_kinds(second_ungated);
        assert_eq!(
            examined2, 2,
            "both kinds examined (file.delete + probe.removeTemp)"
        );
        assert_eq!(
            violations2,
            vec![String::from("probe.removeTemp")],
            "only the ungated second kind should be flagged; the gated first kind must pass"
        );
    }
}

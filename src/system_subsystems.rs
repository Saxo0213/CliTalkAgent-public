use serde::Serialize;
use serde_json::{Value, json};

use crate::model::{Provider, Session, SessionKind, SessionStatus};
use crate::registry::{Registry, SYSTEM_BUTLER_ID};

pub const DISCORD_BUTLER_ID: &str = "butler_dd";
pub const DISPLAY_ROLE_SYSTEM: &str = "system";
pub const DISPLAY_ROLE_SYSTEM_SUBSYSTEM: &str = "systemSubsystem";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemSubsystem {
    pub id: &'static str,
    pub label: &'static str,
    pub parent_butler_id: &'static str,
    pub internal_butler_id: Option<&'static str>,
    pub session_root_agent_id: &'static str,
    pub recommended_mcps: Vec<&'static str>,
    pub recommended_skills: Vec<&'static str>,
    pub health_source: &'static str,
}

pub fn all() -> Vec<SystemSubsystem> {
    vec![
        SystemSubsystem {
            id: "discord",
            label: "Discord",
            parent_butler_id: SYSTEM_BUTLER_ID,
            internal_butler_id: Some(DISCORD_BUTLER_ID),
            session_root_agent_id: DISCORD_BUTLER_ID,
            recommended_mcps: vec![
                "discord_health",
                "discord_recent_events",
                "send_discord_message",
            ],
            recommended_skills: vec!["dd-helper"],
            health_source: "discordSettings + discordRoutes + discord worker events",
        },
        SystemSubsystem {
            id: "backend",
            label: "Backend",
            parent_butler_id: SYSTEM_BUTLER_ID,
            internal_butler_id: None,
            session_root_agent_id: SYSTEM_BUTLER_ID,
            recommended_mcps: vec!["clitalk"],
            recommended_skills: vec!["backend-maintenance"],
            health_source: "runtime loop + backend handoff self-check tasks",
        },
        SystemSubsystem {
            id: "provider",
            label: "Provider",
            parent_butler_id: SYSTEM_BUTLER_ID,
            internal_butler_id: None,
            session_root_agent_id: SYSTEM_BUTLER_ID,
            recommended_mcps: vec!["clitalk"],
            recommended_skills: vec![],
            health_source: "provider usage + quota pause/wake events",
        },
        SystemSubsystem {
            id: "scheduler",
            label: "Scheduler",
            parent_butler_id: SYSTEM_BUTLER_ID,
            internal_butler_id: None,
            session_root_agent_id: SYSTEM_BUTLER_ID,
            recommended_mcps: vec!["clitalk"],
            recommended_skills: vec![],
            health_source: "schedules + pending persistent tasks",
        },
        SystemSubsystem {
            id: "memory",
            label: "Memory",
            parent_butler_id: SYSTEM_BUTLER_ID,
            internal_butler_id: None,
            session_root_agent_id: SYSTEM_BUTLER_ID,
            recommended_mcps: vec!["clitalk"],
            recommended_skills: vec!["semantic-memory"],
            health_source: "memoryStatus + imported memory skills",
        },
    ]
}

pub fn by_id(id: &str) -> Option<SystemSubsystem> {
    all().into_iter().find(|subsystem| subsystem.id == id)
}

pub fn by_internal_butler_id(butler_id: &str) -> Option<SystemSubsystem> {
    all()
        .into_iter()
        .find(|subsystem| subsystem.internal_butler_id == Some(butler_id))
}

pub fn apply_metadata(session: &mut Session) -> bool {
    let Some(subsystem) = subsystem_for_session(session) else {
        let mut changed = false;
        if session.root_agent_id.as_deref() == Some(SYSTEM_BUTLER_ID)
            && session.subsystem.is_none()
            && session.display_role.as_deref() != Some(DISPLAY_ROLE_SYSTEM)
        {
            session.display_role = Some(String::from(DISPLAY_ROLE_SYSTEM));
            changed = true;
        }
        return changed;
    };

    let mut changed = false;
    if session.parent_session_id.is_none() {
        session.parent_session_id = Some(String::from(SYSTEM_BUTLER_ID));
        changed = true;
    }
    if session.subsystem.as_deref() != Some(subsystem.id) {
        session.subsystem = Some(String::from(subsystem.id));
        changed = true;
    }
    if session.display_role.as_deref() != Some(DISPLAY_ROLE_SYSTEM_SUBSYSTEM) {
        session.display_role = Some(String::from(DISPLAY_ROLE_SYSTEM_SUBSYSTEM));
        changed = true;
    }
    changed
}

pub fn prepare_new_session(session: &mut Session, subsystem_id: Option<&str>) {
    if let Some(id) = subsystem_id {
        if let Some(subsystem) = by_id(id) {
            session.root_agent_id = Some(String::from(subsystem.session_root_agent_id));
            session.parent_session_id = Some(String::from(subsystem.parent_butler_id));
            session.subsystem = Some(String::from(subsystem.id));
            session.display_role = Some(String::from(DISPLAY_ROLE_SYSTEM_SUBSYSTEM));
            return;
        }
    }
    let _ = apply_metadata(session);
}

pub fn subsystem_for_session(session: &Session) -> Option<SystemSubsystem> {
    if let Some(id) = session.subsystem.as_deref() {
        return by_id(id);
    }
    if session.root_agent_id.as_deref() == Some(DISCORD_BUTLER_ID) {
        return by_id("discord");
    }
    None
}

pub fn snapshot(registry: &Registry) -> Value {
    let sessions = registry.list_sessions(true);
    let tasks = registry.list_tasks();
    let records = all()
        .into_iter()
        .map(|subsystem| {
            let active_session = sessions
                .iter()
                .filter(|session| {
                    session.subsystem.as_deref() == Some(subsystem.id)
                        && session.status != SessionStatus::Archived
                })
                .max_by_key(|session| session.created_at);
            let related_tasks = tasks
                .iter()
                .filter(|task| {
                    active_session
                        .map(|session| task.session_id.as_deref() == Some(session.id.as_str()))
                        .unwrap_or(false)
                        || task.butler_id == subsystem.session_root_agent_id
                        || task.requested_by.as_deref() == Some(subsystem.id)
                })
                .count();
            json!({
                "id": subsystem.id,
                "label": subsystem.label,
                "parentButlerId": subsystem.parent_butler_id,
                "internalButlerId": subsystem.internal_butler_id,
                "sessionRootAgentId": subsystem.session_root_agent_id,
                "sessionId": active_session.map(|session| session.id.clone()),
                "sessionStatus": active_session.map(|session| format!("{:?}", session.status).to_ascii_lowercase()).unwrap_or_else(|| String::from("missing")),
                "provider": active_session.map(|session| crate::adapters::provider_name(&session.provider)),
                "recommendedMcps": subsystem.recommended_mcps,
                "recommendedSkills": subsystem.recommended_skills,
                "healthSource": subsystem.health_source,
                "health": health_summary(subsystem.id, active_session, related_tasks),
                "relatedTaskCount": related_tasks,
            })
        })
        .collect::<Vec<_>>();
    json!(records)
}

fn health_summary(id: &str, session: Option<&Session>, related_tasks: usize) -> String {
    match session {
        Some(session) if session.status == SessionStatus::Active => {
            format!(
                "{id}: active session {}, related tasks {}",
                session.id, related_tasks
            )
        }
        Some(session) => format!("{id}: session {} is archived", session.id),
        None => format!("{id}: session not created yet"),
    }
}

pub fn new_subsystem_session(
    id: String,
    subsystem: &SystemSubsystem,
    provider: Provider,
    created_at: u128,
    cwd: String,
) -> Session {
    Session {
        id,
        name: format!("{} subsystem session", subsystem.label),
        provider,
        source_id: None,
        kind: SessionKind::Butler,
        root_agent_id: Some(String::from(subsystem.session_root_agent_id)),
        parent_session_id: Some(String::from(subsystem.parent_butler_id)),
        subsystem: Some(String::from(subsystem.id)),
        display_role: Some(String::from(DISPLAY_ROLE_SYSTEM_SUBSYSTEM)),
        cwd,
        created_at,
        status: SessionStatus::Active,
        provider_session_id: None,
        discord_category_id: None,
        completed_at: None,
        archived_at: None,
    }
}

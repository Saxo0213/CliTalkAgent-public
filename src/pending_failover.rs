use crate::model::{Provider, Session};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Mutex};

const STATE_FILE: &str = "pending-failover-turns.json";
const MAX_PENDING_TEXT_CHARS: usize = 100_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingTurnStatus {
    Pending,
    Replaying,
    NeedsConfirmation,
    Completed,
    Exhausted,
    Superseded,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDeliveryTarget {
    pub platform: String,
    pub chat_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingFailoverTurn {
    pub id: String,
    pub origin_session_id: String,
    pub active_session_id: String,
    pub lineage_key: String,
    pub user_text: String,
    pub origin_provider: Provider,
    pub origin_source_id: String,
    pub last_provider: Provider,
    pub last_source_id: String,
    pub delivery_target: Option<PendingDeliveryTarget>,
    pub status: PendingTurnStatus,
    pub had_tool_activity: bool,
    pub had_effective_output: bool,
    pub attempted_source_ids: Vec<String>,
    pub attempt_count: u32,
    pub created_at_ms: u128,
    pub updated_at_ms: u128,
    pub last_error: String,
}

pub struct PendingFailureInput {
    pub existing_turn_id: Option<String>,
    pub session: Session,
    pub user_text: String,
    pub delivery_target: Option<PendingDeliveryTarget>,
    pub had_tool_activity: bool,
    pub had_effective_output: bool,
    pub error: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct StoreState {
    version: u32,
    turns: Vec<PendingFailoverTurn>,
}
impl Default for StoreState {
    fn default() -> Self {
        Self {
            version: 1,
            turns: Vec::new(),
        }
    }
}

pub struct PendingFailoverStore {
    inner: Mutex<StoreState>,
    path: Option<PathBuf>,
    load_error: Option<String>,
}

pub fn session_lineage_key(session: &Session) -> String {
    serde_json::json!([
        session.kind,
        if session.root_agent_id.is_none() {
            Some(&session.name)
        } else {
            None
        },
        session.root_agent_id,
        session.parent_session_id,
        session.subsystem,
        session.discord_category_id,
        session
            .cwd
            .replace('\\', "/")
            .trim_end_matches('/')
            .to_lowercase()
    ])
    .to_string()
}

fn now_ms() -> u128 {
    crate::llm_sources::now_ms().into()
}
fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl PendingFailoverStore {
    pub fn with_data_dir(dir: Option<PathBuf>) -> Self {
        let path = dir.map(|dir| dir.join(STATE_FILE));
        let loaded = path.as_ref().filter(|p| p.exists()).map(|p| {
            std::fs::read(p)
                .map_err(|e| e.to_string())
                .and_then(|b| serde_json::from_slice::<StoreState>(&b).map_err(|e| e.to_string()))
        });
        let (mut state, mut load_error) = match loaded {
            Some(Ok(s)) if s.version == 1 => (s, None),
            Some(Ok(_)) => (
                StoreState::default(),
                Some("unsupported pending-turn version".into()),
            ),
            Some(Err(e)) => (StoreState::default(), Some(e)),
            None => (StoreState::default(), None),
        };
        let mut changed = false;
        for row in &mut state.turns {
            if row.status == PendingTurnStatus::Replaying {
                row.status = PendingTurnStatus::NeedsConfirmation;
                row.last_error = "後端於執行途中重啟，請確認後重新送出訊息。".into();
                changed = true;
            } else if row.status == PendingTurnStatus::Pending {
                row.status = PendingTurnStatus::Exhausted;
                changed = true;
            }
        }
        if changed && let Some(path) = &path {
            let result = serde_json::to_vec_pretty(&state)
                .map_err(|e| e.to_string())
                .and_then(|raw| {
                    crate::atomic_write::write_atomic(path, &raw).map_err(|e| e.to_string())
                });
            if let Err(error) = result {
                load_error = Some(error);
            }
        }
        Self {
            inner: Mutex::new(state),
            path,
            load_error,
        }
    }

    fn mutate<T>(
        &self,
        change: impl FnOnce(&mut StoreState) -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(error) = &self.load_error {
            return Err(format!("pending turn store unavailable: {error}"));
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut next = state.clone();
        let result = change(&mut next)?;
        if let Some(path) = &self.path {
            let raw = serde_json::to_vec_pretty(&next).map_err(|e| e.to_string())?;
            crate::atomic_write::write_atomic(path, &raw).map_err(|e| e.to_string())?;
        }
        *state = next;
        Ok(result)
    }

    pub fn snapshot(&self) -> Vec<PendingFailoverTurn> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .turns
            .clone()
    }

    pub fn record_failure(
        &self,
        input: PendingFailureInput,
    ) -> Result<PendingFailoverTurn, String> {
        let text = crate::stream_json_host::strip_injection_fences(&input.user_text);
        if text.trim().is_empty() || text.chars().count() > MAX_PENDING_TEXT_CHARS {
            return Err("invalid pending turn text".into());
        }
        self.mutate(|state| {
            let source =
                input
                    .session
                    .source_id
                    .clone()
                    .unwrap_or_else(|| match input.session.provider {
                        Provider::Claude => "claude".into(),
                        Provider::Codex => "codex".into(),
                    });
            let lineage = session_lineage_key(&input.session);
            let index = if let Some(id) = &input.existing_turn_id {
                state
                    .turns
                    .iter()
                    .position(|r| &r.id == id && r.lineage_key == lineage)
                    .ok_or("pending turn lineage mismatch")?
            } else {
                let serial = state.turns.len();
                state.turns.push(PendingFailoverTurn {
                    id: format!("pending_{}_{serial}", now_ms()),
                    origin_session_id: input.session.id.clone(),
                    active_session_id: input.session.id.clone(),
                    lineage_key: lineage,
                    user_text: text,
                    origin_provider: input.session.provider.clone(),
                    origin_source_id: source.clone(),
                    last_provider: input.session.provider.clone(),
                    last_source_id: source.clone(),
                    delivery_target: input.delivery_target,
                    status: PendingTurnStatus::Pending,
                    had_tool_activity: false,
                    had_effective_output: false,
                    attempted_source_ids: vec![],
                    attempt_count: 0,
                    created_at_ms: now_ms(),
                    updated_at_ms: now_ms(),
                    last_error: String::new(),
                });
                state.turns.len() - 1
            };
            let row = &mut state.turns[index];
            row.last_provider = input.session.provider;
            row.last_source_id = source.clone();
            row.had_tool_activity |= input.had_tool_activity;
            row.had_effective_output |= input.had_effective_output;
            if !row.attempted_source_ids.contains(&source) {
                row.attempted_source_ids.push(source);
            }
            row.status = if row.had_tool_activity || row.had_effective_output {
                PendingTurnStatus::NeedsConfirmation
            } else {
                PendingTurnStatus::Pending
            };
            row.last_error = crate::provider_failover::redact_sensitive_detail(&input.error);
            row.updated_at_ms = now_ms();
            Ok(row.clone())
        })
    }

    pub fn bind_session(&self, id: &str, session_id: &str) -> Result<(), String> {
        self.update(id, |r| {
            r.active_session_id = session_id.into();
        })
    }
    fn update(
        &self,
        id: &str,
        change: impl FnOnce(&mut PendingFailoverTurn),
    ) -> Result<(), String> {
        self.mutate(|s| {
            let row = s
                .turns
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or("pending turn missing")?;
            change(row);
            row.updated_at_ms = now_ms();
            Ok(())
        })
    }
    pub fn claim_safe(
        &self,
        id: &str,
        session_id: &str,
    ) -> Result<Option<PendingFailoverTurn>, String> {
        self.mutate(|s| {
            let row = s
                .turns
                .iter_mut()
                .find(|r| r.id == id)
                .ok_or("pending turn missing")?;
            if !matches!(
                row.status,
                PendingTurnStatus::Pending | PendingTurnStatus::Exhausted
            ) || row.had_tool_activity
                || row.had_effective_output
                || row.active_session_id != session_id
                || row.attempt_count >= 8
            {
                return Ok(None);
            }
            if let Err(error) = validate_pending_attachments(&row.user_text) {
                row.status = PendingTurnStatus::NeedsConfirmation;
                row.last_error = error;
                return Ok(None);
            }
            row.status = PendingTurnStatus::Replaying;
            row.attempt_count += 1;
            row.updated_at_ms = now_ms();
            Ok(Some(row.clone()))
        })
    }
    pub fn mark_completed(&self, id: &str) -> Result<(), String> {
        self.update(id, |r| r.status = PendingTurnStatus::Completed)
    }
    pub fn mark_exhausted(&self, id: &str) -> Result<(), String> {
        self.update(id, |r| {
            if !r.had_tool_activity && !r.had_effective_output {
                r.status = PendingTurnStatus::Exhausted;
            }
        })
    }
    pub fn require_confirmation(&self, id: &str, reason: &str) -> Result<(), String> {
        self.update(id, |r| {
            r.status = PendingTurnStatus::NeedsConfirmation;
            r.last_error = reason.into();
        })
    }
    pub fn recoverable_snapshot(&self, limit: usize) -> Vec<PendingFailoverTurn> {
        self.snapshot()
            .into_iter()
            .filter(|r| {
                matches!(r.status, PendingTurnStatus::Exhausted)
                    && !r.had_tool_activity
                    && !r.had_effective_output
                    && r.attempt_count < 8
            })
            .take(limit)
            .collect()
    }
    pub fn supersede_matching(&self, lineage: &str, text: &str) -> Result<bool, String> {
        self.mutate(|s| {
            let mut changed = false;
            for row in &mut s.turns {
                if row.lineage_key == lineage
                    && normalized(&row.user_text) == normalized(text)
                    && matches!(
                        row.status,
                        PendingTurnStatus::NeedsConfirmation
                            | PendingTurnStatus::Exhausted
                            | PendingTurnStatus::Pending
                    )
                {
                    row.status = PendingTurnStatus::Superseded;
                    row.updated_at_ms = now_ms();
                    changed = true;
                }
            }
            Ok(changed)
        })
    }

    /// Marks a source as recovered so an already attempted source may be tried again.
    pub fn note_source_recovery(&self, source: &str) -> Result<(), String> {
        self.mutate(|state| {
            for row in &mut state.turns {
                if matches!(
                    row.status,
                    PendingTurnStatus::Exhausted | PendingTurnStatus::Pending
                ) && !row.had_tool_activity
                    && !row.had_effective_output
                {
                    row.attempted_source_ids.retain(|id| id != source);
                }
            }
            Ok(())
        })
    }
}

pub fn validate_pending_attachments(text: &str) -> Result<(), String> {
    let Some((_, attachments)) = text.split_once("\n\n---\nAttachments:") else {
        return Ok(());
    };
    for line in attachments.lines() {
        if let Some(path) = line.trim().strip_prefix("Local file path: ") {
            if !std::path::Path::new(path.trim()).is_file() {
                return Err(format!("附件已不存在：{}", path.trim()));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn test_input(text: &str) -> PendingFailureInput {
        let state = crate::registry::Registry::with_data_dir(None);
        PendingFailureInput {
            existing_turn_id: None,
            session: state.ensure_active_butler_session(),
            user_text: text.into(),
            delivery_target: None,
            had_tool_activity: false,
            had_effective_output: false,
            error: "weekly limit".into(),
        }
    }

    #[test]
    fn blank_and_oversized_turns_are_rejected() {
        let store = PendingFailoverStore::with_data_dir(None);
        assert!(store.record_failure(test_input(" ")).is_err());
        assert!(
            store
                .record_failure(test_input(&"x".repeat(100_001)))
                .is_err()
        );
    }

    #[test]
    fn only_one_concurrent_claim_wins() {
        let store = std::sync::Arc::new(PendingFailoverStore::with_data_dir(None));
        let row = store.record_failure(test_input("hello")).unwrap();
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let store = store.clone();
                let id = row.id.clone();
                let sid = row.active_session_id.clone();
                std::thread::spawn(move || store.claim_safe(&id, &sid).unwrap().is_some())
            })
            .collect();
        assert_eq!(
            workers
                .into_iter()
                .map(|w| w.join().unwrap())
                .filter(|won| *won)
                .count(),
            1
        );
    }

    #[test]
    fn pending_turn_round_trips_and_replaying_loads_as_needs_confirmation() {
        let dir = std::env::temp_dir().join(format!(
            "pending-turn-test-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let store = PendingFailoverStore::with_data_dir(Some(dir.clone()));
        let row = store
            .record_failure(test_input(
                "<memory-context>private injected memory</memory-context>\n\noriginal message",
            ))
            .unwrap();
        let raw = std::fs::read_to_string(dir.join(STATE_FILE)).unwrap();
        assert!(raw.contains("original message"));
        assert!(!raw.contains("private injected memory"));
        assert!(!raw.contains("access_token"));
        assert_eq!(
            PendingFailoverStore::with_data_dir(Some(dir.clone())).snapshot()[0].status,
            PendingTurnStatus::Exhausted
        );
        store
            .claim_safe(&row.id, &row.active_session_id)
            .unwrap()
            .unwrap();
        let reloaded = PendingFailoverStore::with_data_dir(Some(dir));
        assert_eq!(
            reloaded.snapshot()[0].status,
            PendingTurnStatus::NeedsConfirmation
        );
        assert!(reloaded.recoverable_snapshot(8).is_empty());
    }

    #[test]
    fn safe_exhausted_turn_is_recoverable_and_resend_stays_in_lineage() {
        let store = PendingFailoverStore::with_data_dir(None);
        let row = store.record_failure(test_input("hello  world")).unwrap();
        store.mark_exhausted(&row.id).unwrap();
        assert_eq!(store.recoverable_snapshot(8).len(), 1);
        store
            .require_confirmation(&row.id, "tool activity")
            .unwrap();
        assert!(store.recoverable_snapshot(8).is_empty());
        assert!(
            !store
                .supersede_matching("other user", "hello world")
                .unwrap()
        );
        assert!(
            store
                .supersede_matching(&row.lineage_key, "hello world")
                .unwrap()
        );
        assert_eq!(store.snapshot()[0].status, PendingTurnStatus::Superseded);
    }

    #[test]
    fn fresh_recovery_during_pending_transition_does_not_strand_turn() {
        let store = PendingFailoverStore::with_data_dir(None);
        let mut input = test_input("recover race");
        input.session.source_id = Some("claude".into());
        let row = store.record_failure(input).unwrap();
        store.note_source_recovery("claude").unwrap();
        store.mark_exhausted(&row.id).unwrap();
        assert!(
            store.recoverable_snapshot(1)[0]
                .attempted_source_ids
                .is_empty()
        );
    }

    #[test]
    fn lineage_key_separates_users_projects_and_workdirs() {
        let mut input = test_input("hello");
        input.session.root_agent_id = None;
        let key = session_lineage_key(&input.session);
        for field in ["cwd", "root", "name"] {
            let mut other = input.session.clone();
            match field {
                "cwd" => other.cwd = "D:/other".into(),
                "root" => other.root_agent_id = Some("discord_user_other".into()),
                _ => other.name = "another project".into(),
            }
            assert_ne!(key, session_lineage_key(&other));
        }
    }

    #[test]
    fn missing_attachment_requires_confirmation() {
        let store = PendingFailoverStore::with_data_dir(None);
        let row = store
            .record_failure(test_input(
                "message\n\n---\nAttachments:\n[1] missing.png\nLocal file path: Z:/missing-pending-file.png",
            ))
            .unwrap();
        assert!(
            store
                .claim_safe(&row.id, &row.active_session_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.snapshot()[0].status,
            PendingTurnStatus::NeedsConfirmation
        );
    }

    #[test]
    fn ordinary_user_path_reference_is_not_an_attachment() {
        assert!(
            validate_pending_attachments("Explain this example:\nLocal file path: Z:/example.txt")
                .is_ok()
        );
    }

    #[test]
    fn hard_attempt_cap_survives_repeated_fresh_recovery() {
        let store = PendingFailoverStore::with_data_dir(None);
        let mut row = store
            .record_failure(test_input("bounded recoveries"))
            .unwrap();
        for _ in 0..8 {
            assert!(
                store
                    .claim_safe(&row.id, &row.active_session_id)
                    .unwrap()
                    .is_some()
            );
            let mut input = test_input("bounded recoveries");
            input.session.id = row.active_session_id.clone();
            input.existing_turn_id = Some(row.id.clone());
            row = store.record_failure(input).unwrap();
            store.mark_exhausted(&row.id).unwrap();
            store.note_source_recovery(&row.last_source_id).unwrap();
        }
        assert!(
            store
                .claim_safe(&row.id, &row.active_session_id)
                .unwrap()
                .is_none()
        );
        assert!(store.recoverable_snapshot(8).is_empty());
        assert_eq!(store.snapshot()[0].attempt_count, 8);
    }
}

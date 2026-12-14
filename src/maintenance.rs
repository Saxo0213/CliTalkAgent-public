use std::sync::Arc;

use serde::Serialize;

use crate::state::AppState;

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MaintenanceReport {
    pub changed: bool,
    pub default_butler_added: bool,
    pub active_butler_session_created: bool,
    pub core_butlers_added: u64,
    pub repaired_tasks: u64,
    pub repaired_sessions: u64,
    pub repaired_butlers: u64,
    pub repaired_discord_routes: u64,
    pub scheduled_tasks: u64,
}

impl MaintenanceReport {
    pub fn mark_changed(&mut self) {
        self.changed = true;
    }
}

/// 背景維護 tick：registry 自我修復、來源 usage 刷新與登入狀態重查、registry 自動備份，
/// 以及每 30 tick 一次的記憶 outbox 對帳。
pub fn run_background_tick(state: &AppState) -> MaintenanceReport {
    let report = state.maintenance_tick();
    let refresh_ticks = state.config.provider_usage_refresh_seconds.max(1);
    if state
        .runtime_loop
        .snapshot()
        .ticks
        .is_multiple_of(refresh_ticks)
    {
        refresh_all_provider_sources(state);
        recheck_logged_out_sources(state);
    } else {
        refresh_due_provider_sources(state);
    }
    if let Some(backup) = state.registry.auto_backup_tick() {
        state.record_system_event(format!("registry 自動備份 → {}", backup.display()));
    }
    if let Some(db) = &state.memory_db {
        if state.runtime_loop.snapshot().ticks % 30 == 0 {
            crate::memory_runtime::reconcile_outbox(db);
        }
    }
    report
}

fn refresh_all_provider_sources(state: &AppState) -> usize {
    refresh_all_provider_sources_with(state, |source_id| {
        crate::provider_usage::refresh_source_status(state, source_id)
    })
}

fn refresh_all_provider_sources_with<F>(state: &AppState, mut refresh: F) -> usize
where
    F: FnMut(&str) -> crate::provider_usage::ProviderUsageStatus,
{
    if !state.config.provider_failover_enabled {
        return 0;
    }
    let sources = state.registry.llm_sources_state();
    let mut refreshed = 0;
    for candidate in crate::provider_failover::source_candidates(&sources) {
        let status = refresh(&candidate.source_id);
        let now_ms = u128::from(crate::llm_sources::now_ms());
        record_usage_observation(state, &candidate.source_id, &status, now_ms);
        refreshed += 1;
    }
    refreshed
}

/// 重查被記成已登出的來源的登入狀態；查到已登入就寫回並通知，回傳恢復的來源數。
fn recheck_logged_out_sources(state: &AppState) -> usize {
    recheck_logged_out_sources_with(state, |source| {
        crate::llm_sources::check_source(source, state.config.data_dir.as_deref())
    })
}

pub(crate) fn recheck_logged_out_sources_with<F>(state: &AppState, mut check: F) -> usize
where
    F: FnMut(&crate::llm_sources::LlmSource) -> crate::llm_sources::LlmSourceStatus,
{
    use crate::llm_sources::{self as llm, KIND_ACCOUNT, KIND_SYSTEM};
    let snapshot = state.registry.llm_sources_state();
    let mut recovered = 0;
    for source in llm::all_sources(&snapshot) {
        if !matches!(source.kind.as_str(), KIND_SYSTEM | KIND_ACCOUNT)
            || snapshot
                .status
                .get(&source.id)
                .and_then(|status| status.logged_in)
                != Some(false)
        {
            continue;
        }
        let status = check(&source);
        if status.logged_in != Some(true) {
            continue;
        }
        let id = source.id.clone();
        state.registry.update_llm_sources(|sources| {
            let still_exists =
                source.kind == KIND_SYSTEM || sources.sources.iter().any(|item| item.id == id);
            if still_exists {
                sources.status.insert(id.clone(), status);
                llm::mark_duplicates(sources);
            }
            still_exists
        });
        crate::provider_guard::note_source_logged_in(state, &id);
        recovered += 1;
    }
    recovered
}

fn refresh_due_provider_sources(state: &AppState) -> usize {
    refresh_due_provider_sources_with(
        state,
        u128::from(crate::llm_sources::now_ms()),
        |source_id| crate::provider_usage::refresh_source_status(state, source_id),
    )
}

fn refresh_due_provider_sources_with<F>(state: &AppState, now_ms: u128, mut refresh: F) -> usize
where
    F: FnMut(&str) -> crate::provider_usage::ProviderUsageStatus,
{
    if !state.config.provider_failover_enabled {
        return 0;
    }
    let normal_refresh_ms = u128::from(state.config.provider_usage_refresh_seconds)
        .saturating_mul(1_000)
        .max(1);
    let due = crate::provider_failover::sources_due_for_usage_refresh(
        &state.provider_failover.snapshot(),
        now_ms,
        normal_refresh_ms,
    );
    let mut refreshed = 0;
    for source_id in due {
        match state.provider_failover.mark_usage_probe(&source_id, now_ms) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(err) => {
                state.record_system_event(format!(
                    "Failed to schedule usage refresh for {source_id}: {err}"
                ));
                continue;
            }
        }
        refreshed += 1;
        let status = refresh(&source_id);
        record_usage_observation(state, &source_id, &status, now_ms);
    }
    refreshed
}

/// 把一筆 usage 觀測套進 failover 狀態；解封時記事件、重開該來源的待重放回合。
pub(crate) fn record_usage_observation(
    state: &AppState,
    source_id: &str,
    status: &crate::provider_usage::ProviderUsageStatus,
    now_ms: u128,
) {
    match state
        .provider_failover
        .apply_usage_observation_at(source_id, status, now_ms)
    {
        Ok(true) => {
            if let Err(error) = state.pending_failover.note_source_recovery(source_id) {
                state.record_system_event(format!(
                    "Failed to reopen pending source {source_id}: {error}"
                ));
            }
            state.record_system_event(format!(
                "✅ 來源 {source_id} 已解除封鎖（使用量恢復，或額度重置時間已過）；下一回合可重新選用。"
            ));
        }
        Ok(false) => {}
        Err(err) => {
            state.record_system_event(format!(
                "Failed to apply usage refresh for {source_id}: {err}"
            ));
        }
    }
}

/// runtime loop 每秒 tick 的完整內容。
///
/// 順序：panic 隔離 → 維護 tick → 到期排程直接點火（script 直跑、prompt 注入常駐 session）
/// → 額度上限自動喚醒檢查。
pub fn run_runtime_tick(state: &Arc<AppState>) {
    crate::panic_guard::guard_iteration(state, "runtime_tick", || {
        run_background_tick(state);
        if state.claim_internal_turn("pending-failover-recovery") {
            let worker = Arc::clone(state);
            std::thread::spawn(move || {
                crate::panic_guard::guard_iteration(&worker, "pending_failover_recovery", || {
                    crate::protocol::resume_recoverable_pending_turns(&worker, 8);
                });
                worker.release_internal_turn("pending-failover-recovery");
            });
        }
        crate::schedule_fire::process_due_schedules(state);
        crate::provider_guard::run_quota_wake_check(Arc::clone(state));
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::model::Provider;
    use crate::provider_usage::{ProviderUsageStatus, UsageWindowView};
    use std::cell::Cell;

    fn usage(source_id: &str, fetched_at: u128, utilization: f64) -> ProviderUsageStatus {
        ProviderUsageStatus {
            source_id: source_id.to_string(),
            provider: String::from("claude"),
            label: source_id.to_string(),
            available: true,
            version: None,
            error: None,
            source: String::from("maintenance-test"),
            status: String::from("available"),
            note: None,
            usage_url: None,
            fetched_at,
            stale: false,
            last_error: None,
            five_hour: None,
            seven_day: None,
            windows: vec![UsageWindowView {
                key: String::from("5h"),
                label: String::from("5 hours"),
                duration_mins: Some(300),
                utilization,
                remaining_percent: (100.0 - utilization).max(0.0),
                resets_at: None,
            }],
            last_failure: None,
        }
    }

    #[test]
    fn periodic_usage_poll_blocks_a_freshly_exhausted_source_without_a_chat_turn() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let fetched_at = u128::from(crate::llm_sources::now_ms());
        let calls = Cell::new(0usize);

        let refreshed = refresh_all_provider_sources_with(&state, |source_id| {
            calls.set(calls.get() + 1);
            usage(source_id, fetched_at, 99.0)
        });

        assert!(refreshed > 0);
        assert_eq!(calls.get(), refreshed);
        assert!(
            state
                .provider_failover
                .snapshot()
                .sources
                .values()
                .any(|source| source.blocked),
            "fresh >=98% structured usage must create a source block"
        );
    }

    #[test]
    fn periodic_usage_poll_records_recovery_when_it_unblocks_a_source() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        state
            .provider_failover
            .block_source(
                crate::llm_sources::SYSTEM_CLAUDE_ID,
                crate::model::Provider::Claude,
                100,
                None,
                "quota",
                Some(100),
            )
            .expect("block source");

        refresh_all_provider_sources_with(&state, |source_id| usage(source_id, 200, 20.0));

        assert!(
            !state.provider_failover.snapshot().sources[crate::llm_sources::SYSTEM_CLAUDE_ID]
                .blocked
        );
        assert!(state.events_json().contains("已解除封鎖"));
    }

    #[test]
    fn recovery_tick_does_not_refresh_before_due_or_repeat_immediately() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.provider_usage_refresh_seconds = 300;
        let state = AppState::new(config);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 10, Some(1_000), "quota", None)
            .unwrap();
        let calls = Cell::new(0);

        assert_eq!(
            refresh_due_provider_sources_with(&state, 999, |_| {
                calls.set(calls.get() + 1);
                usage("claude", 1_000, 50.0)
            }),
            0
        );
        assert_eq!(calls.get(), 0, "no due source must not spawn a probe");
        assert_eq!(
            refresh_due_provider_sources_with(&state, 1_000, |_| {
                calls.set(calls.get() + 1);
                let mut status = usage("claude", 1_000, 50.0);
                status.stale = true;
                status
            }),
            1
        );
        assert!(!state.provider_failover.snapshot().sources["claude"].blocked);
        assert_eq!(
            refresh_due_provider_sources_with(&state, 1_001, |_| {
                calls.set(calls.get() + 1);
                usage("claude", 1_001, 20.0)
            }),
            0
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn recovery_tick_unblocks_only_from_fresh_low_usage_without_prompt_replay() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.provider_usage_refresh_seconds = 300;
        let state = AppState::new(config);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 10, Some(1_000), "quota", None)
            .unwrap();

        assert_eq!(
            refresh_due_provider_sources_with(&state, 1_000, |_| { usage("claude", 1_000, 89.9) }),
            1
        );
        assert!(!state.provider_failover.snapshot().sources["claude"].blocked);
        assert!(state.events_json().contains("下一回合可重新選用"));
        assert!(state.agent_events_json().contains("[]"));
    }
}

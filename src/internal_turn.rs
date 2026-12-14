use std::sync::Arc;
use std::time::Duration;

use crate::model::TaskStatus;
use crate::state::AppState;

pub const INTERNAL_TURN_OPEN: &str = "<internal-turn>";
pub const INTERNAL_TURN_CLOSE: &str = "</internal-turn>";

pub const MAX_SEAM_ATTEMPTS: u32 = 2;

/// 內部回合逾時：設定值 clamp 在 30..=600 秒。
fn internal_turn_timeout(state: &AppState) -> Duration {
    Duration::from_secs(state.config.provider_turn_timeout_seconds.clamp(30, 600))
}

/// 把內部 prompt 包上 internal-turn fence。
pub fn wrap_internal_prompt(prompt: &str) -> String {
    format!("{INTERNAL_TURN_OPEN}\n{prompt}\n{INTERNAL_TURN_CLOSE}")
}

/// 把一個內部回合注入某常駐 session，回傳回覆文字。
///
/// - 不外送：回覆只回給呼叫端，不經 relay 投遞。
/// - 事件：進場／結束各記一筆 `internal-turn` 系統事件。
/// - 失敗（stream-json 關閉／spawn 失敗／逾時／空回覆）→ `Err(原因)`，呼叫端自行 fail-closed。
pub fn inject_internal_turn(
    state: &Arc<AppState>,
    session_id: &str,
    prompt: &str,
    label: &str,
) -> Result<String, String> {
    if !state.config.stream_json_enabled {
        return Err(String::from("stream-json 宿主未啟用"));
    }
    let message = wrap_internal_prompt(prompt);
    state.record_system_event(format!(
        "internal-turn 開始：label={label} session={session_id}（內部回合，不外送）"
    ));
    let cancel = state.begin_turn(session_id);
    let spawn_state = Arc::clone(state);
    let spawn_key = session_id.to_string();
    let outcome = state.stream_json_manager.run_turn(
        session_id,
        session_id,
        || {
            crate::stream_json_host::resolve_stream_spawn_spec(&spawn_state, &spawn_key)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))
        },
        &message,
        internal_turn_timeout(state),
        state.config.turn_stall_duration(),
        &cancel,
        |_event| {},
    );
    state.finish_turn(session_id, &cancel);
    match outcome {
        Ok(Some(reply)) if !reply.trim().is_empty() => {
            state.record_system_event(format!(
                "internal-turn 完成：label={label} session={session_id}（{} 字）",
                reply.chars().count()
            ));
            Ok(reply)
        }
        Ok(_) => {
            let reason = String::from("內部回合無有效回覆（逾時或空回覆）");
            state.record_system_event(format!(
                "internal-turn 失敗：label={label} session={session_id}：{reason}"
            ));
            Err(reason)
        }
        Err(err) if crate::stream_json_host::is_turn_stalled_error(&err) => {
            let reason = format!("內部回合停滯中止：{err}");
            state.record_system_event(format!(
                "internal-turn 失敗：label={label} session={session_id}：{reason}"
            ));
            Err(reason)
        }
        Err(err) => {
            let reason = format!("內部回合啟動失敗：{err}");
            state.record_system_event(format!(
                "internal-turn 失敗：label={label} session={session_id}：{reason}"
            ));
            Err(reason)
        }
    }
}

/// 掃描待處理的 seam 回合（程式排程審查 ＋ 工具工廠 `crate::factory::tick`），每 tick 各最多啟動 1 件。
///
/// - `allow_adapter_execution=false` 或 stream-json 關閉 → 不動作。
/// - 同一目標同時只有一個注入緒；審查嘗試達 [`MAX_SEAM_ATTEMPTS`] 後停手。
pub fn run_pending_seam_turns(state: &Arc<AppState>) {
    if !state.config.allow_adapter_execution || !state.config.stream_json_enabled {
        return;
    }
    run_one_pending_schedule_review(state);
    crate::factory::tick(state);
}

/// 撿一件 PendingReview 的程式排程，注入審查回合（每 tick 最多 1 件）。
fn run_one_pending_schedule_review(state: &Arc<AppState>) {
    for schedule in state.registry.list_pending_review_schedules() {
        let key = format!("schedule-review:{}", schedule.id);
        if state.internal_turn_attempts(&key) >= MAX_SEAM_ATTEMPTS {
            continue;
        }
        if !state.claim_internal_turn(&key) {
            continue;
        }
        let st = Arc::clone(state);
        let schedule_id = schedule.id.clone();
        std::thread::spawn(move || {
            let attempt = st.bump_internal_turn_attempts(&key);
            let target = st.registry.ensure_active_butler_session();
            let _on_behalf = st
                .registry
                .find_schedule(&schedule_id)
                .and_then(|schedule| {
                    crate::memory_runtime::identity_key_for_agent(&schedule.butler_id)
                })
                .and_then(|key| crate::caller_class::act_on_behalf(&target.id, &key));
            match compose_schedule_review_prompt(&st, &schedule_id) {
                Some(prompt) => {
                    match inject_internal_turn(&st, &target.id, &prompt, "schedule-review") {
                        Ok(output) => {
                            crate::schedule_script::handle_review_completion(
                                &st,
                                &schedule_id,
                                &output,
                            );
                            settle_review_ledger_task(&st, &schedule_id, TaskStatus::Done);
                        }
                        Err(reason) => {
                            crate::schedule_script::handle_review_incomplete(
                                &st,
                                &schedule_id,
                                &format!("{reason}（第 {attempt}/{MAX_SEAM_ATTEMPTS} 次嘗試）"),
                            );
                            if attempt >= MAX_SEAM_ATTEMPTS {
                                settle_review_ledger_task(&st, &schedule_id, TaskStatus::Failed);
                            }
                        }
                    }
                }
                None => {
                    crate::schedule_script::handle_review_incomplete(
                        &st,
                        &schedule_id,
                        "無法組出審查 prompt（排程或 run.js 缺失）",
                    );
                }
            }
            st.release_internal_turn(&key);
        });
        return;
    }
}

/// 組排程審查的完整內部 prompt：審查 system prompt 接上 `build_review_prompt` 的內容；排程或 run.js 缺失回 `None`。
pub(crate) fn compose_schedule_review_prompt(
    state: &AppState,
    schedule_id: &str,
) -> Option<String> {
    let body = crate::schedule_script::build_review_prompt(state, schedule_id)?;
    Some(crate::site_settings::localize(&format!(
        "【內部審查回合】以下是你在本回合的唯一任務（審查完成即結束，不要做別的事、\
         不要動任何檔案）。你在本回合扮演下述角色：\n\n{system}\n\n{body}",
        system = crate::schedule_script::REVIEW_SYSTEM_PROMPT,
    )))
}

/// 任務是否仍「存活」（非終態）。
fn task_is_live(task: &crate::model::Task) -> bool {
    !matches!(
        task.status,
        TaskStatus::Done | TaskStatus::Failed | TaskStatus::Archived
    )
}

/// 把某排程的審查帳面任務標為指定終態；找不到（或已終態）就靜默略過。
fn settle_review_ledger_task(state: &AppState, schedule_id: &str, status: TaskStatus) {
    let live = state.registry.list_tasks().into_iter().find(|task| {
        task_is_live(task)
            && crate::schedule_script::review_task_schedule_id(task) == Some(schedule_id)
    });
    if let Some(task) = live {
        let _ = state.registry.set_task_status(&task.id, status);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::model::ScriptRuntime;
    use crate::registry::CreateScriptSchedule;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-internal-turn-{tag}-{nonce}"));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn wrap_and_strip_roundtrip_keeps_internal_prompt_out_of_turn_records() {
        let wrapped = wrap_internal_prompt("【內部審查回合】審查這支 run.js");
        assert!(wrapped.starts_with(INTERNAL_TURN_OPEN));
        assert!(wrapped.trim_end().ends_with(INTERNAL_TURN_CLOSE));
        let stripped = crate::stream_json_host::strip_injection_fences(&wrapped);
        assert!(
            stripped.is_empty(),
            "內部回合的 user_text 應為空，實得：{stripped}"
        );
    }

    #[test]
    fn seam_scan_is_inert_when_adapter_execution_disabled() {
        let dir = temp_dir("inert");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.allow_adapter_execution = false;
        let state = Arc::new(crate::state::AppState::new(config));
        let schedule = state
            .registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("pending one"),
                instruction: String::from("purpose"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
                timeout_seconds: None,
                runtime: ScriptRuntime::Node,
            })
            .expect("schedule");

        run_pending_seam_turns(&state);

        let after = state.registry.find_schedule(&schedule.id).expect("exists");
        assert_eq!(after.status, crate::model::ScheduleStatus::PendingReview);
        assert_eq!(state.internal_turn_attempts("schedule-review:x"), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_schedule_review_prompt_folds_system_prompt_and_run_js() {
        let dir = temp_dir("compose");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = crate::state::AppState::new(config);
        let schedule = state
            .registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("幣價監控"),
                instruction: String::from("盯 BTC"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
                timeout_seconds: None,
                runtime: ScriptRuntime::Node,
            })
            .expect("schedule");
        let (script_dir, script_file, _state_dir) =
            crate::schedule_script::paths(&dir, &schedule.id);
        std::fs::create_dir_all(&script_dir).expect("script dir");
        std::fs::write(&script_file, "console.log('NO_CHANGE');").expect("run.js");

        let prompt = compose_schedule_review_prompt(&state, &schedule.id).expect("prompt");
        assert!(prompt.contains("VERDICT: APPROVE"));
        assert!(prompt.contains("Review Agent"));
        assert!(prompt.contains("NO_CHANGE"));
        assert!(prompt.contains("幣價監控"));
        std::fs::remove_file(&script_file).expect("rm run.js");
        assert!(compose_schedule_review_prompt(&state, &schedule.id).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn settle_ledger_tasks_mark_live_task_only() {
        let state = crate::state::AppState::new(RuntimeConfig {
            data_dir: None,
            ..RuntimeConfig::default()
        });
        let make_task = |title: &str| {
            state
                .registry
                .create_task(crate::registry::CreateTask {
                    butler_id: String::from(crate::registry::SYSTEM_BUTLER_ID),
                    kind: crate::model::TaskKind::Chore,
                    title: title.to_string(),
                    description: String::new(),
                    session_id: None,
                    requested_by: None,
                    requester_session_id: None,
                    requester_agent_id: None,
                })
                .expect("task")
        };
        let review_task = make_task("script-review:sched_1");
        settle_review_ledger_task(&state, "sched_1", TaskStatus::Done);
        let after = state
            .registry
            .list_tasks()
            .into_iter()
            .find(|t| t.id == review_task.id)
            .expect("task exists");
        assert!(!task_is_live(&after), "結算後應入終態");
        assert!(after.completed_at.is_some(), "Done 語意應帶 completed_at");
        settle_review_ledger_task(&state, "sched_1", TaskStatus::Failed);
        let other_task = make_task("script-review:sched_other");
        settle_review_ledger_task(&state, "sched_1", TaskStatus::Failed);
        let other_after = state
            .registry
            .list_tasks()
            .into_iter()
            .find(|t| t.id == other_task.id)
            .expect("other");
        assert!(task_is_live(&other_after), "別的排程的帳面任務不受影響");
    }
}

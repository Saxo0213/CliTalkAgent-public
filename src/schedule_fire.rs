use std::sync::Arc;

use crate::model::{ButlerSchedule, ScheduleKind};
use crate::state::AppState;

/// 單次 tick 的到期處理報表。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessDueSchedulesReport {
    pub prompt_fired: usize,
    pub script_runs: usize,
}

/// 對所有到期排程做直接點火。
///
/// 1. 程式型排程 → `schedule_script::run_due_script_schedules`。
/// 2. 其餘（prompt 型）到期排程 → 先推進 last_run_at / next_run_at，
///    再把 instruction 注入目標 session，並寫一筆 `schedule.fired` agent_event。
///    找不到目標 session → 寫 `schedule.error` 事件。
pub fn process_due_schedules(state: &Arc<AppState>) -> ProcessDueSchedulesReport {
    let script_runs = crate::schedule_script::run_due_script_schedules(state);
    crate::internal_turn::run_pending_seam_turns(state);

    let mut report = ProcessDueSchedulesReport {
        prompt_fired: 0,
        script_runs,
    };

    for schedule in state.registry.list_due_schedules() {
        if schedule.kind == ScheduleKind::Script {
            continue;
        }
        let Some(fired) = state.registry.mark_schedule_fired(&schedule.id) else {
            continue;
        };
        fire_prompt_schedule(state, &fired);
        report.prompt_fired += 1;
    }
    report
}

/// 把 prompt 型排程的 instruction 注入目標常駐 session。
///
/// 目標解析順序：
/// 1. `root_agent_id == schedule.butler_id` 的非封存 session。
/// 2. `ensure_butler_session(butler_id)`。
///
/// 組 `message.send` 協定訊息並在背景緒送出，不阻塞呼叫端。
fn fire_prompt_schedule(state: &Arc<AppState>, schedule: &ButlerSchedule) {
    let session = resolve_target_session(state, &schedule.butler_id);
    let Some(session) = session else {
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.error",
            schedule_event_payload(
                schedule,
                "error",
                &format!("找不到排程目標 session（agent={}）", schedule.butler_id),
                None,
            ),
        );
        return;
    };

    state.record_agent_event(
        String::new(),
        String::from("schedule"),
        "schedule.fired",
        schedule_event_payload(schedule, "fired", "(direct)", None),
    );

    let body = build_injection_body(schedule, &session.id);
    let st = Arc::clone(state);
    let fired = schedule.clone();
    std::thread::spawn(move || {
        let result = crate::protocol::execute_protocol_json(Arc::clone(&st), &body);
        deliver_schedule_reply(&st, &fired, &result);
    });
}

/// 從 `message.send` 的回合結果抽出助理回覆文字。
///
/// 讀 `assistant.event.text` 並去除前後空白。
/// 缺 assistant 區塊、回合失敗（`assistant.ok == false`）或回覆為空時回 `Err(理由)`。
pub(crate) fn extract_assistant_reply(result: &serde_json::Value) -> Result<String, String> {
    let Some(assistant) = result.get("assistant") else {
        let reason = result
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("回合沒有產生助理回覆（assistant 區塊缺席）");
        return Err(reason.to_string());
    };
    if !assistant
        .get("ok")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
    {
        let reason = assistant
            .get("error")
            .and_then(serde_json::Value::as_str)
            .or_else(|| {
                assistant
                    .get("event")
                    .and_then(|event| event.get("text"))
                    .and_then(serde_json::Value::as_str)
            })
            .unwrap_or("回合失敗（無錯誤說明）");
        return Err(reason.to_string());
    }
    let text = assistant
        .get("event")
        .and_then(|event| event.get("text"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    if text.is_empty() {
        return Err(String::from("助理回覆是空的，沒有可投遞的內容"));
    }
    Ok(text)
}

/// 把 prompt 型排程這一輪的助理回覆投遞到 `schedule.deliver` 指定的平台聊天。
/// `deliver == None` → 不投遞。
///
/// 透過 `deliver::send_deliver` 送出；成功清除 `last_delivery_error`，
/// 失敗（含回合無可投遞回覆）寫入 `last_delivery_error` / `last_delivery_error_at`
/// 並記一筆系統事件，不往聊天室送錯誤訊息。
pub(crate) fn deliver_schedule_reply(
    state: &AppState,
    schedule: &ButlerSchedule,
    result: &serde_json::Value,
) {
    let Some(deliver) = schedule.deliver.clone() else {
        return;
    };
    let body = match extract_assistant_reply(result) {
        Ok(text) => text,
        Err(reason) => {
            state
                .registry
                .set_schedule_delivery_result(&schedule.id, Some(reason.clone()));
            state.record_system_event(format!(
                "⚠️ 排程「{}」到期回合沒有可投遞的回覆（{}）：{}",
                schedule.title, deliver.platform, reason
            ));
            return;
        }
    };
    match crate::deliver::send_deliver(state, &deliver, &body) {
        Ok(()) => {
            state
                .registry
                .set_schedule_delivery_result(&schedule.id, None);
            state.record_agent_event(
                String::new(),
                String::from("schedule"),
                "schedule.delivered",
                schedule_event_payload(
                    schedule,
                    "delivered",
                    &format!("{}:{}", deliver.platform, deliver.chat_id),
                    None,
                ),
            );
        }
        Err(err) => {
            state
                .registry
                .set_schedule_delivery_result(&schedule.id, Some(err.clone()));
            state.record_system_event(format!(
                "⚠️ 排程「{}」投遞失敗（{}）：{}",
                schedule.title, deliver.platform, err
            ));
        }
    }
}

/// 解析排程目標 session：優先取 `root_agent_id == agent_id` 的非封存 session，否則 `ensure_butler_session`。
pub(crate) fn resolve_target_session(
    state: &AppState,
    agent_id: &str,
) -> Option<crate::model::Session> {
    state
        .registry
        .list_sessions(false)
        .into_iter()
        .find(|session| {
            session.status == crate::model::SessionStatus::Active
                && session.root_agent_id.as_deref() == Some(agent_id)
        })
        .or_else(|| state.registry.ensure_butler_session(agent_id))
}

/// 組出注入用的 `message.send` 協定 JSON（純函式，可離線測試）。
pub(crate) fn build_injection_body(schedule: &ButlerSchedule, session_id: &str) -> String {
    let text = format!(
        "（排程「{}」到期，這是系統自動注入的排程指示，請直接執行）\n{}",
        schedule.title, schedule.instruction
    );
    serde_json::json!({
        "kind": "message.send",
        "text": text,
        "payload": { "sessionId": session_id, "broadcast": true },
    })
    .to_string()
}

/// 排程事件 payload（JSON 字串），含 scheduleId / decision / reason / 可選 cooldownSeconds。
pub(crate) fn schedule_event_payload(
    schedule: &ButlerSchedule,
    decision: &str,
    reason: &str,
    cooldown_seconds: Option<u64>,
) -> String {
    let mut value = serde_json::Map::new();
    value.insert(
        String::from("scheduleId"),
        serde_json::Value::String(schedule.id.clone()),
    );
    value.insert(
        String::from("decision"),
        serde_json::Value::String(decision.to_string()),
    );
    value.insert(
        String::from("reason"),
        serde_json::Value::String(reason.to_string()),
    );
    if let Some(cd) = cooldown_seconds {
        value.insert(
            String::from("cooldownSeconds"),
            serde_json::Value::Number(serde_json::Number::from(cd)),
        );
    }
    serde_json::Value::Object(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::registry::CreateSchedule;

    fn fresh_state() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.allow_adapter_execution = false;
        Arc::new(AppState::new(config))
    }

    fn make_schedule(state: &Arc<AppState>, title: &str) -> ButlerSchedule {
        state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from(title),
                instruction: String::from("檢查所有專案目前的狀態"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule")
    }

    fn make_due_schedule(state: &Arc<AppState>, title: &str) -> ButlerSchedule {
        let schedule = make_schedule(state, title);
        assert!(state.registry.force_schedule_due(&schedule.id));
        schedule
    }

    #[test]
    fn due_prompt_schedule_fires_directly_without_tasks() {
        let state = fresh_state();
        let schedule = make_due_schedule(&state, "direct fire");
        let before = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule")
            .last_run_at;

        let report = process_due_schedules(&state);
        assert_eq!(report.prompt_fired, 1);

        assert!(state.registry.list_tasks().is_empty());

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert!(after.last_run_at.is_some());
        assert_ne!(after.last_run_at, before);
        let report2 = process_due_schedules(&state);
        assert_eq!(report2.prompt_fired, 0, "同一 interval 內不得重複點火");

        let events_json = state.agent_events_json();
        assert!(events_json.contains("schedule.fired"));
        assert!(events_json.contains(&schedule.id));
    }

    #[test]
    fn injection_body_targets_session_and_carries_instruction() {
        let state = fresh_state();
        let schedule = make_schedule(&state, "inject me");
        let body = build_injection_body(&schedule, "sess_42");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("json");
        assert_eq!(parsed["kind"], "message.send");
        assert_eq!(parsed["payload"]["sessionId"], "sess_42");
        assert!(
            parsed["text"]
                .as_str()
                .unwrap_or_default()
                .contains("檢查所有專案目前的狀態")
        );
        assert!(
            parsed["text"]
                .as_str()
                .unwrap_or_default()
                .contains("inject me")
        );
    }

    #[test]
    fn script_pending_review_does_not_run_and_prompt_fires() {
        use crate::registry::CreateScriptSchedule;
        let state = fresh_state();
        let _prompt = make_due_schedule(&state, "prompt one");
        let _script = state
            .registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("script pending"),
                instruction: String::from("purpose"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
                timeout_seconds: None,
                runtime: crate::model::ScriptRuntime::Node,
            })
            .expect("script schedule");

        let report = process_due_schedules(&state);
        assert_eq!(report.prompt_fired, 1, "prompt schedule fires directly");
        assert_eq!(report.script_runs, 0, "pending_review script must not run");
    }

    /// 新建的 cron 排程不會在下一拍 tick 被判到期。
    #[test]
    fn freshly_created_cron_schedule_is_not_due_on_the_next_tick() {
        let state = fresh_state();
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("澆水提醒"),
                instruction: String::from("提醒：該澆水了"),
                interval_seconds: None,
                cron: Some(String::from("30 17 * * *")),
                deliver: None,
            })
            .expect("cron schedule");

        let next = schedule.next_run_at.expect("cron 排程一定有 next_run_at");
        assert!(
            next > crate::discord_telemetry::now_ms() as u128,
            "建立當下就該指向未來，不是 now：next_run_at={next}"
        );

        let report = process_due_schedules(&state);
        assert_eq!(
            report.prompt_fired, 0,
            "剛建立的 cron 排程不得在下一拍 tick 誤觸發"
        );
        let events_json = state.agent_events_json();
        assert!(
            !events_json.contains("schedule.fired"),
            "不該有任何 fire 事件，got: {events_json}"
        );
    }

    /// `deliver` 有值 → 助理回覆投遞到該平台；`deliver` 為 None → 不投遞。
    #[test]
    fn prompt_schedule_reply_is_delivered_to_the_requesting_platform() {
        use std::sync::Mutex;

        let state = fresh_state();
        let captured: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        state.set_discord_send_hook(Box::new(move |channel_id, content, _attachments| {
            cap.lock().unwrap().push((channel_id, content));
            Ok(Some(String::from("mid")))
        }));

        let with_deliver = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("澆水提醒"),
                instruction: String::from("提醒：該澆水了"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: Some(crate::model::DeliverTarget {
                    platform: String::from("discord"),
                    chat_id: String::from("1700000000000000002"),
                }),
            })
            .expect("schedule");
        let turn = serde_json::json!({
            "assistant": { "ok": true, "event": { "text": "時間到！該澆水了。👋" } },
        });
        deliver_schedule_reply(&state, &with_deliver, &turn);

        let sent = captured.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "應投遞恰好一則，got: {sent:?}");
        assert_eq!(sent[0].0, "1700000000000000002");
        assert!(sent[0].1.contains("該澆水了"));
        assert!(
            state
                .registry
                .find_schedule(&with_deliver.id)
                .expect("schedule")
                .last_delivery_error
                .is_none(),
            "投遞成功不該留錯誤"
        );

        let without_deliver = make_schedule(&state, "面板專用");
        deliver_schedule_reply(&state, &without_deliver, &turn);
        assert_eq!(
            captured.lock().unwrap().len(),
            1,
            "deliver=None 不得產生任何投遞"
        );
    }

    /// 投遞失敗會寫進 `last_delivery_error` / `last_delivery_error_at`。
    #[test]
    fn failed_delivery_is_recorded_on_the_schedule() {
        let state = fresh_state();
        state.set_discord_send_hook(Box::new(|_channel, _content, _attachments| {
            Err(String::from("discord runtime not connected"))
        }));
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("投不出去"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: Some(crate::model::DeliverTarget {
                    platform: String::from("discord"),
                    chat_id: String::from("chan_1"),
                }),
            })
            .expect("schedule");

        deliver_schedule_reply(
            &state,
            &schedule,
            &serde_json::json!({ "assistant": { "ok": true, "event": { "text": "hi" } } }),
        );
        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(
            after.last_delivery_error.as_deref(),
            Some("discord runtime not connected")
        );
        assert!(after.last_delivery_error_at.is_some());
    }

    /// 回合失敗不把內部錯誤送進聊天室，只記錄失敗原因。
    #[test]
    fn failed_turn_is_not_pushed_to_the_chat() {
        use std::sync::Mutex;

        let state = fresh_state();
        let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        state.set_discord_send_hook(Box::new(move |_channel, content, _attachments| {
            cap.lock().unwrap().push(content);
            Ok(None)
        }));
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("回合爆了"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: Some(crate::model::DeliverTarget {
                    platform: String::from("discord"),
                    chat_id: String::from("chan_1"),
                }),
            })
            .expect("schedule");

        deliver_schedule_reply(
            &state,
            &schedule,
            &serde_json::json!({
                "assistant": { "ok": false, "error": "adapter profile failed: boom" },
            }),
        );
        assert!(
            captured.lock().unwrap().is_empty(),
            "回合失敗不該把內部錯誤送進聊天室"
        );
        assert_eq!(
            state
                .registry
                .find_schedule(&schedule.id)
                .expect("schedule")
                .last_delivery_error
                .as_deref(),
            Some("adapter profile failed: boom"),
            "但要留下可查的失敗原因"
        );
    }

    #[test]
    fn extract_assistant_reply_reads_the_same_field_as_the_discord_inbound_relay() {
        let ok = serde_json::json!({
            "assistant": { "ok": true, "event": { "text": "  時間到！  " } },
        });
        assert_eq!(extract_assistant_reply(&ok).as_deref(), Ok("時間到！"));

        let empty = serde_json::json!({
            "assistant": { "ok": true, "event": { "text": "   " } },
        });
        assert!(extract_assistant_reply(&empty).is_err());

        let no_assistant = serde_json::json!({ "type": "event", "ok": true });
        assert!(extract_assistant_reply(&no_assistant).is_err());
    }
}

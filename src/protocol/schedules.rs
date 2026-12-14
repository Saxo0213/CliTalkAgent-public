use super::*;

const DELIVER_PLATFORMS: [&str; 2] = ["discord", "telegram"];

/// 驗證＋轉換 `DeliverTargetPayload` → `DeliverTarget`。
/// `platform` 必須 ∈ {"discord","telegram"}（大小寫不拘，正規化為小寫）；
/// `chatId` 不可為空白。驗證失敗回繁中錯誤訊息，呼叫端直接包成 error_response。
fn validate_deliver_target(
    payload: Option<DeliverTargetPayload>,
) -> Result<Option<DeliverTarget>, String> {
    let Some(payload) = payload else {
        return Ok(None);
    };
    let platform = clean_text(payload.platform).to_lowercase();
    if !DELIVER_PLATFORMS.contains(&platform.as_str()) {
        return Err(format!(
            "不支援的投遞平台「{platform}」，僅接受 discord 或 telegram"
        ));
    }
    let chat_id = clean_text(payload.chat_id);
    if chat_id.is_empty() {
        return Err(String::from("投遞目標的 chatId 不可為空"));
    }
    Ok(Some(DeliverTarget { platform, chat_id }))
}

/// 從原始 payload 取出 `_caller_session` 並解析呼叫者的 butlerId。
/// 回 `None`＝payload 沒有 `_caller_session`（不做呼叫者比對）；
/// 回 `Some(None)`＝有 `_caller_session` 但解析不出身分。
fn caller_butler_id_from_payload(state: &AppState, payload: &Value) -> Option<Option<String>> {
    let session_id = payload.get("_caller_session").and_then(Value::as_str)?;
    Some(crate::mcp_manifest::resolve_caller_butler_id(
        state, session_id,
    ))
}

/// 決定投遞目標：帶了 `channel` → 依 [`crate::mcp_manifest::resolve_requested_delivery`] 解析；
/// 沒帶 → 驗證 `deliver`。
fn delivery_for_create(
    state: &AppState,
    channel: Option<&str>,
    caller_session: Option<&str>,
    deliver: Option<DeliverTargetPayload>,
) -> Result<Option<DeliverTarget>, String> {
    match channel.map(str::trim).filter(|channel| !channel.is_empty()) {
        Some(channel) => {
            crate::mcp_manifest::resolve_requested_delivery(state, caller_session, Some(channel))
        }
        None => validate_deliver_target(deliver),
    }
}

/// 取得指定頻道用的呼叫者 session：`_caller_session`，否則 `_channel_session`。
fn channel_session(payload: &Value) -> Option<String> {
    payload_str(payload, "_caller_session").or_else(|| payload_str(payload, "_channel_session"))
}

/// 帶了 session 就必須查得到；查不到回錯誤訊息。
fn reject_unknown_session(state: &AppState, caller_session: Option<&str>) -> Option<&'static str> {
    caller_session
        .filter(|session_id| state.registry.find_session(session_id).is_none())
        .map(|_| "無法辨識呼叫者身分，拒絕操作")
}

fn payload_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from)
}

pub(super) fn create_schedule(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller_check = caller_butler_id_from_payload(state, &payload);
    let caller_session = channel_session(&payload);
    let channel = payload_str(&payload, "channel");
    if let Some(error) = reject_unknown_session(state, caller_session.as_deref()) {
        return error_response(reference, error);
    }

    let Ok(input) = serde_json::from_value::<SchedulePayload>(payload) else {
        return error_response(reference, "invalid schedule payload");
    };
    let title = clean_text(input.title);
    if title.is_empty() {
        return error_response(reference, "schedule title is required");
    }
    let butler_id = clean_text(
        input
            .butler_id
            .unwrap_or_else(|| String::from("butler_default")),
    );

    if let Some(resolved) = caller_check {
        match resolved {
            Some(caller_butler_id) if caller_butler_id == butler_id => {}
            _ => {
                return error_response(
                    reference,
                    "排程只能建在你自己的管家身分下，不可指定別的 butlerId",
                );
            }
        }
    }

    let deliver = match delivery_for_create(
        state,
        channel.as_deref(),
        caller_session.as_deref(),
        input.deliver,
    ) {
        Ok(deliver) => deliver,
        Err(err) => return error_response(reference, &err),
    };
    match state.registry.create_schedule(CreateSchedule {
        butler_id,
        title,
        instruction: clean_text(input.instruction),
        interval_seconds: input.interval_seconds,
        cron: input.cron,
        deliver,
    }) {
        Ok(schedule) => {
            let event = state.record_system_event(format!("schedule created: {}", schedule.title));
            json!({
                "type": "ack",
                "kind": "schedule.create",
                "reference": reference,
                "ok": true,
                "schedule": schedule,
                "event": event,
            })
        }
        Err(err) => error_response(reference, err.message()),
    }
}

const SCRIPT_BODY_MAX_BYTES: usize = 64 * 1024;

/// 建立程式型排程（`schedule.createScript`）。驗證 title / interval-or-cron / scriptBody / runtime，
/// 做 caller-butler 授權，把腳本本體寫入 `<data_dir>/schedules/scripts/<id>/run.js`，再建立排程。
/// 排程一律以待審查狀態建立並派出審查任務，審查通過才會執行；寫檔失敗時封存該排程並回錯誤。
pub(super) fn create_script_schedule(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller_check = caller_butler_id_from_payload(state, &payload);
    let caller_session = channel_session(&payload);
    let channel = payload_str(&payload, "channel");
    if let Some(error) = reject_unknown_session(state, caller_session.as_deref()) {
        return error_response(reference, error);
    }

    let Ok(input) = serde_json::from_value::<ScriptSchedulePayload>(payload) else {
        return error_response(reference, "invalid script schedule payload");
    };
    let title = clean_text(input.title);
    if title.is_empty() {
        return error_response(reference, "script schedule title is required");
    }

    let script_body = input.script_body;
    if script_body.trim().is_empty() {
        return error_response(reference, "腳本本體 scriptBody 不可為空");
    }
    if script_body.len() > SCRIPT_BODY_MAX_BYTES {
        return error_response(
            reference,
            &format!(
                "腳本本體過長（{} bytes，上限 {} KB）",
                script_body.len(),
                SCRIPT_BODY_MAX_BYTES / 1024
            ),
        );
    }

    let has_interval = input.interval_seconds.is_some();
    let has_cron = input
        .cron
        .as_deref()
        .map(|c| !c.trim().is_empty())
        .unwrap_or(false);
    if !has_interval && !has_cron {
        return error_response(
            reference,
            "建立排程需要 intervalSeconds（每隔幾秒觸發）或 cron（cron 運算式）擇一，兩者皆未提供。",
        );
    }

    let runtime = match input
        .runtime
        .as_deref()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        None | Some("") | Some("node") => ScriptRuntime::Node,
        Some(other) => {
            return error_response(
                reference,
                &format!("不支援的執行時期「{other}」，目前只接受 node"),
            );
        }
    };

    let butler_id = clean_text(
        input
            .butler_id
            .unwrap_or_else(|| String::from("butler_default")),
    );

    if let Some(resolved) = caller_check {
        match resolved {
            Some(caller_butler_id) if caller_butler_id == butler_id => {}
            _ => {
                return error_response(
                    reference,
                    "排程只能建在你自己的管家身分下，不可指定別的 butlerId",
                );
            }
        }
    }

    let deliver = match delivery_for_create(
        state,
        channel.as_deref(),
        caller_session.as_deref(),
        input.deliver,
    ) {
        Ok(deliver) => deliver,
        Err(err) => return error_response(reference, &err),
    };

    let Some(data_dir) = state.config.data_dir.clone() else {
        return error_response(reference, "系統未設定 data_dir，無法建立程式型排程");
    };
    let instruction = clean_text(input.instruction.unwrap_or_default());

    match state.registry.create_script_schedule(CreateScriptSchedule {
        butler_id,
        title,
        instruction,
        interval_seconds: input.interval_seconds,
        cron: input.cron,
        deliver,
        timeout_seconds: input.timeout_seconds,
        runtime,
    }) {
        Ok(schedule) => {
            let (script_dir, script_file, _state_dir) =
                crate::schedule_script::paths(&data_dir, &schedule.id);
            let write_result = std::fs::create_dir_all(&script_dir)
                .and_then(|_| std::fs::write(&script_file, script_body.as_bytes()));
            if let Err(err) = write_result {
                let _ = state
                    .registry
                    .set_schedule_status(&schedule.id, crate::model::ScheduleStatus::Archived);
                return error_response(reference, &format!("寫入腳本本體失敗：{err}"));
            }
            let event = state.record_system_event(format!(
                "script schedule created (pending review): {}",
                schedule.title
            ));
            crate::schedule_script::enqueue_review_task(state, &schedule);
            json!({
                "type": "ack",
                "kind": "schedule.createScript",
                "reference": reference,
                "ok": true,
                "schedule": schedule,
                "message": "已建立，待審查通過後啟用",
                "event": event,
            })
        }
        Err(err) => error_response(reference, err.message()),
    }
}

/// 設定／清除既有排程的投遞目標（`schedule.deliver`）。
/// `payload.deliver: null`／省略＝清除；帶值則驗證＋覆蓋。找不到排程或平台不合法都回錯誤。
pub(super) fn set_schedule_deliver(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let Some(id) = id else {
        return error_response(reference, "schedule id is required");
    };
    if let Some(resolved) = caller_butler_id_from_payload(state, &payload) {
        let Some(schedule) = state.registry.find_schedule(&id) else {
            return error_response(reference, "schedule not found");
        };
        match resolved {
            Some(caller_butler_id) if caller_butler_id == schedule.butler_id => {}
            _ => return error_response(reference, "只能操作你自己管家名下的排程"),
        }
    }
    let Ok(input) = serde_json::from_value::<ScheduleDeliverPayload>(payload) else {
        return error_response(reference, "invalid schedule deliver payload");
    };
    let deliver = match validate_deliver_target(input.deliver) {
        Ok(deliver) => deliver,
        Err(err) => return error_response(reference, &err),
    };
    match state.registry.set_schedule_deliver(&id, deliver) {
        Some(schedule) => {
            let event = state.record_system_event(format!(
                "schedule deliver: {} -> {:?}",
                schedule.title, schedule.deliver
            ));
            json!({
                "type": "ack",
                "kind": "schedule.deliver",
                "reference": reference,
                "ok": true,
                "schedule": schedule,
                "event": event,
            })
        }
        None => error_response(reference, "schedule not found"),
    }
}

pub(super) fn update_schedule_status(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let Some(id) = id else {
        return error_response(reference, "schedule id is required");
    };
    if let Some(resolved) = caller_butler_id_from_payload(state, &payload) {
        let Some(schedule) = state.registry.find_schedule(&id) else {
            return error_response(reference, "schedule not found");
        };
        match resolved {
            Some(caller_butler_id) if caller_butler_id == schedule.butler_id => {}
            _ => return error_response(reference, "只能操作你自己管家名下的排程"),
        }
    }
    let Ok(input) = serde_json::from_value::<ScheduleStatusPayload>(payload) else {
        return error_response(reference, "invalid schedule status payload");
    };
    match state.registry.set_schedule_status(&id, input.status) {
        Some(schedule) => {
            let event = state.record_system_event(format!(
                "schedule status: {} -> {:?}",
                schedule.title, schedule.status
            ));
            json!({
                "type": "ack",
                "kind": "schedule.status",
                "reference": reference,
                "ok": true,
                "schedule": schedule,
                "event": event,
            })
        }
        None => error_response(reference, "schedule not found"),
    }
}

const SCHEDULE_TITLE_MAX_CHARS: usize = 80;
const SCRIPT_TIMEOUT_SECONDS: std::ops::RangeInclusive<u64> = 5..=300;
const UPDATE_FIELDS: [&str; 7] = [
    "channel",
    "cron",
    "intervalSeconds",
    "timeoutSeconds",
    "params",
    "title",
    "status",
];

/// 投遞目標給人看的寫法：已登記的 Discord 頻道顯示 `#名稱（id）`，其餘顯示 `平台 id`。
fn deliver_label(state: &AppState, target: &DeliverTarget) -> String {
    let name = (target.platform == "discord")
        .then(|| state.registry.find_discord_route(&target.chat_id))
        .flatten()
        .and_then(|route| route.channel_name)
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    match name {
        Some(name) => format!("#{name}（{}）", target.chat_id),
        None => format!("{} {}", target.platform, target.chat_id),
    }
}

/// `schedule.update`：一次修改排程的投遞頻道、執行頻率、逾時、參數、標題、啟用或封存。
///
/// payload：`{scheduleId, channel?, cron?, intervalSeconds?, timeoutSeconds?, params?, title?,
/// status?, _caller_session?}`（`scheduleId` 也可走頂層 `id`）。
///
/// - 擁有權：有 `_caller_session` 時，排程要屬於呼叫者；沒有則視為 owner 路徑。
/// - 先逐欄驗證，全部通過才一次套用；任何欄位不合法時排程與參數檔都維持原樣，錯誤逐欄寫明原因。
/// - `channel` 以 [`crate::mcp_manifest::resolve_requested_delivery`] 解析。
/// - `params` 以 [`crate::factory::catalog::check_params`] 驗證。
/// - 成功回 `{schedule, changed}`，並記一筆系統異動。
pub(super) fn update_schedule(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let schedule_id = payload_str(&payload, "scheduleId").or_else(|| {
        id.map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty())
    });
    let Some(schedule_id) = schedule_id else {
        return error_response(reference, "scheduleId 不可為空");
    };
    let Some(schedule) = state.registry.find_schedule(&schedule_id) else {
        return error_response(reference, &format!("找不到排程「{schedule_id}」"));
    };
    let caller = match caller_butler_id_from_payload(state, &payload) {
        None => None,
        Some(Some(caller)) if caller == schedule.butler_id => Some(caller),
        Some(Some(_)) => return error_response(reference, "只能操作你自己管家名下的排程"),
        Some(None) => return error_response(reference, "無法辨識呼叫者身分，拒絕操作"),
    };
    let caller_session = caller
        .as_ref()
        .and_then(|_| payload_str(&payload, "_caller_session"));
    let field = |key: &str| payload.get(key).filter(|value| !value.is_null());
    if UPDATE_FIELDS.iter().all(|key| field(key).is_none()) {
        return error_response(
            reference,
            &format!("請帶至少一個要修改的欄位：{}", UPDATE_FIELDS.join("、")),
        );
    }

    let mut errors: Vec<String> = Vec::new();
    let mut changes: Vec<(&str, String)> = Vec::new();
    let mut update = crate::registry::ScheduleUpdate::default();
    let mut new_params: Option<(std::path::PathBuf, crate::factory::model::Params)> = None;

    if let Some(raw) = field("channel") {
        match raw
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            Some(channel) => match crate::mcp_manifest::resolve_requested_delivery(
                state,
                caller_session.as_deref(),
                Some(channel),
            ) {
                Ok(Some(target)) => {
                    changes.push((
                        "channel",
                        format!("投遞頻道 {}", deliver_label(state, &target)),
                    ));
                    update.deliver = Some(target);
                }
                Ok(None) => errors.push(String::from("channel：要是頻道名稱或 Discord 頻道 id")),
                Err(err) => errors.push(format!("channel：{err}")),
            },
            None => errors.push(String::from("channel：要是頻道名稱或 Discord 頻道 id")),
        }
    }

    match (field("cron"), field("intervalSeconds")) {
        (Some(_), Some(_)) => errors.push(String::from(
            "cron／intervalSeconds：執行頻率二擇一，一次帶其中一個",
        )),
        (Some(raw), None) => match raw.as_str().map(str::trim).filter(|v| !v.is_empty()) {
            Some(expr) => {
                let timing = crate::registry::ScheduleTiming::Cron(expr.to_string());
                match crate::registry::next_run_for_timing(&timing) {
                    Ok(_) => {
                        changes.push((
                            "cron",
                            format!(
                                "執行頻率 cron {expr}（{}）",
                                crate::site_settings::local_time_phrase()
                            ),
                        ));
                        update.timing = Some(timing);
                    }
                    Err(_) => errors.push(format!(
                        "cron：「{expr}」要是 5 欄 cron 運算式（分 時 日 月 週，{}），且有下一次觸發時間",
                        crate::site_settings::local_time_phrase()
                    )),
                }
            }
            None => errors.push(format!(
                "cron：要是 5 欄 cron 運算式（分 時 日 月 週，{}）",
                crate::site_settings::local_time_phrase()
            )),
        },
        (None, Some(raw)) => match raw.as_u64().filter(|seconds| *seconds > 0) {
            Some(seconds) => {
                changes.push(("intervalSeconds", format!("執行頻率 每 {seconds} 秒")));
                update.timing = Some(crate::registry::ScheduleTiming::Interval(seconds));
            }
            None => errors.push(String::from("intervalSeconds：要是正整數（秒）")),
        },
        (None, None) => {}
    }

    if let Some(raw) = field("timeoutSeconds") {
        if schedule.kind != crate::model::ScheduleKind::Script {
            errors.push(String::from(
                "timeoutSeconds：逾時設定用於程式型排程，這個排程是管家型排程",
            ));
        } else {
            match raw
                .as_u64()
                .filter(|seconds| SCRIPT_TIMEOUT_SECONDS.contains(seconds))
            {
                Some(seconds) => {
                    changes.push(("timeoutSeconds", format!("逾時 {seconds} 秒")));
                    update.timeout_seconds = Some(seconds);
                }
                None => errors.push(format!(
                    "timeoutSeconds：要是 {} 到 {} 之間的整數（秒）",
                    SCRIPT_TIMEOUT_SECONDS.start(),
                    SCRIPT_TIMEOUT_SECONDS.end()
                )),
            }
        }
    }

    if let Some(raw) = field("params") {
        let checked = crate::factory::catalog::params_from_value(Some(raw)).and_then(|params| {
            let dir = state
                .config
                .data_dir
                .clone()
                .ok_or_else(|| String::from("系統未設定 data_dir，無法修改參數"))?;
            crate::factory::catalog::check_params(
                state,
                &dir,
                &schedule.id,
                &params,
                caller.as_deref(),
            )
            .map(|(_schedule, filled)| (dir, filled))
        });
        match checked {
            Ok((dir, filled)) => {
                changes.push((
                    "params",
                    format!(
                        "參數 {}",
                        serde_json::to_string(&filled).unwrap_or_default()
                    ),
                ));
                new_params = Some((dir, filled));
            }
            Err(err) => errors.push(format!("params：{err}")),
        }
    }

    if let Some(raw) = field("title") {
        let title = raw.as_str().map(|title| clean_text(title.to_string()));
        match title
            .filter(|title| !title.is_empty() && title.chars().count() <= SCHEDULE_TITLE_MAX_CHARS)
        {
            Some(title) => {
                changes.push(("title", format!("標題「{title}」")));
                update.title = Some(title);
            }
            None => errors.push(format!(
                "title：要是非空白文字，{SCHEDULE_TITLE_MAX_CHARS} 字以內"
            )),
        }
    }

    if let Some(raw) = field("status") {
        match raw
            .as_str()
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("archived") => {
                changes.push(("status", String::from("封存")));
                update.status = Some(ScheduleStatus::Archived);
            }
            Some("active") if schedule.status == ScheduleStatus::PendingReview => {
                errors.push(String::from(
                    "status：這個排程正在審查，審查通過後系統會自動啟用",
                ));
            }
            Some("active") if schedule.review_verdict.as_deref() == Some("reject") => {
                errors.push(String::from(
                    "status：這個排程的腳本審查結果是駁回，維持封存",
                ));
            }
            Some("active") => {
                changes.push(("status", String::from("啟用")));
                update.status = Some(ScheduleStatus::Active);
            }
            _ => errors.push(String::from(
                "status：只接受 active（啟用）或 archived（封存）",
            )),
        }
    }

    if !errors.is_empty() {
        return json!({
            "type": "error",
            "reference": reference,
            "ok": false,
            "error": format!("排程未修改：{}", errors.join("；")),
            "errors": errors,
        });
    }

    if let Some((dir, filled)) = &new_params {
        if let Err(err) = crate::factory::catalog::write_params(dir, &schedule.id, filled) {
            return error_response(reference, &format!("排程未修改：params：{err}"));
        }
    }
    let updated = match state.registry.update_schedule(&schedule.id, update) {
        Ok(Some(updated)) => updated,
        Ok(None) => {
            return error_response(reference, &format!("找不到排程「{}」", schedule.id));
        }
        Err(err) => return error_response(reference, err.message()),
    };

    let changed: Vec<&str> = changes.iter().map(|(field, _)| *field).collect();
    let summary = format!(
        "排程「{}」（{}）已更新：{}",
        schedule.title,
        schedule.id,
        changes
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("、")
    );
    let detail = std::iter::once(format!("排程：{}（{}）", updated.title, updated.id))
        .chain(
            changes
                .iter()
                .map(|(field, text)| format!("{field}：{text}")),
        )
        .collect::<Vec<_>>()
        .join("\n");
    crate::system_updates::record(
        state,
        &updated.butler_id,
        crate::system_updates::Category::Schedule,
        &summary,
        &detail,
        crate::system_updates::Source::Auto,
    );
    let event = state.record_system_event(format!(
        "schedule update: {} [{}]",
        updated.title,
        changed.join(", ")
    ));
    let mut body = json!({
        "type": "ack",
        "kind": "schedule.update",
        "reference": reference,
        "ok": true,
        "schedule": updated,
        "changed": changed,
        "event": event,
    });
    if let Some((_dir, filled)) = new_params {
        body["params"] = json!(filled);
    }
    body
}

/// 唯讀查詢最近的排程決策（newest first）。
///
/// payload：
/// - `scheduleId`（optional）：只回該排程的決策。
/// - `limit`（optional, default 20, capped at 100）：最多回幾筆。
///
/// 回應：`{ok:true, decisions:[{scheduleId, decision, reason, cooldownSeconds?, at}, ...]}`。
pub(super) fn schedule_recent_decisions(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    const DEFAULT_LIMIT: u32 = 20;
    const MAX_LIMIT: u32 = 100;
    let schedule_filter = payload
        .get("scheduleId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from);
    let limit_raw = payload
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LIMIT as u64);
    let limit = (limit_raw.min(MAX_LIMIT as u64) as u32).max(1);

    let raw = state.agent_events_json();
    let events: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
    let mut decisions: Vec<Value> = Vec::new();
    for event in events.into_iter().rev() {
        let kind = event
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_schedule_decision = matches!(
            kind,
            "schedule.fired" | "schedule.deferred" | "schedule.skipped"
        );
        if !is_schedule_decision {
            continue;
        }
        let text = event
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Ok(payload_json) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let schedule_id = payload_json
            .get("scheduleId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if let Some(filter) = schedule_filter.as_deref() {
            if filter != schedule_id {
                continue;
            }
        }
        let decision = payload_json
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let reason = payload_json
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let cooldown = payload_json.get("cooldownSeconds").and_then(Value::as_u64);
        let at = event.get("timestampMs").cloned().unwrap_or(Value::Null);

        let mut item = serde_json::Map::new();
        item.insert(String::from("scheduleId"), Value::String(schedule_id));
        item.insert(String::from("decision"), Value::String(decision));
        item.insert(String::from("reason"), Value::String(reason));
        if let Some(cd) = cooldown {
            item.insert(
                String::from("cooldownSeconds"),
                Value::Number(serde_json::Number::from(cd)),
            );
        }
        item.insert(String::from("at"), at);
        decisions.push(Value::Object(item));
        if decisions.len() >= limit as usize {
            break;
        }
    }

    json!({
        "type": "ack",
        "kind": "schedule.recentDecisions",
        "reference": reference,
        "ok": true,
        "decisions": decisions,
    })
}

/// `schedule.reviewOverride`：owner 直接放行或駁回一支待審排程。
/// payload 帶 `_caller_session` 時一律拒絕，僅限 owner 路徑。
///
/// payload：`scheduleId`（必填）、`verdict`（`approve` / `reject`）、`notes`（選填說明）。
pub(super) fn schedule_review_override(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    if caller_butler_id_from_payload(state, &payload).is_some() {
        return error_response(reference, "審查覆寫僅限 owner 操作");
    }
    let schedule_id = clean_text(
        payload
            .get("scheduleId")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_default(),
    );
    if schedule_id.is_empty() {
        return error_response(reference, "schedule id is required");
    }
    let verdict = clean_text(
        payload
            .get("verdict")
            .and_then(Value::as_str)
            .map(String::from)
            .unwrap_or_default(),
    )
    .to_lowercase();
    let notes = payload
        .get("notes")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from);
    match crate::schedule_script::owner_review_override(state, &schedule_id, &verdict, notes) {
        Ok(schedule) => {
            let event = state.record_system_event(format!(
                "schedule review override: {} -> {}",
                schedule.title, verdict
            ));
            json!({
                "type": "ack",
                "kind": "schedule.reviewOverride",
                "reference": reference,
                "ok": true,
                "schedule": schedule,
                "event": event,
            })
        }
        Err(err) => error_response(reference, &err),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::registry::CreateSchedule;
    use crate::state::AppState;

    fn fresh_state_with_schedule() -> (Arc<AppState>, String) {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("sample schedule"),
                instruction: String::from("ping"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        let id = schedule.id.clone();
        (state, id)
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-scriptsched-{tag}-{nonce}"));
        std::fs::create_dir_all(&dir).expect("temp data dir");
        dir
    }

    fn state_with_data_dir(dir: &std::path::Path) -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.to_path_buf());
        Arc::new(AppState::new(config))
    }

    #[test]
    fn create_script_schedule_success_is_pending_review_and_writes_run_js() {
        let dir = temp_data_dir("create-ok");
        let state = state_with_data_dir(&dir);
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.createScript","payload":{"title":"coin watch","scriptBody":"console.log('NO_CHANGE');","intervalSeconds":3600}}"#,
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["status"], "pending_review");
        assert_eq!(resp["schedule"]["kind"], "script");
        assert_eq!(resp["message"], "已建立，待審查通過後啟用");
        let schedule_id = resp["schedule"]["id"].as_str().expect("id");
        let (_d, script_file, _s) = crate::schedule_script::paths(&dir, schedule_id);
        assert!(script_file.is_file(), "run.js should be written");
        let body = std::fs::read_to_string(&script_file).expect("read run.js");
        assert!(body.contains("NO_CHANGE"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_script_schedule_rejects_empty_body() {
        let dir = temp_data_dir("empty-body");
        let state = state_with_data_dir(&dir);
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.createScript","payload":{"title":"x","scriptBody":"   ","intervalSeconds":3600}}"#,
        );
        assert_eq!(resp["ok"], false);
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("scriptBody")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_script_schedule_rejects_missing_interval_and_cron() {
        let dir = temp_data_dir("no-interval");
        let state = state_with_data_dir(&dir);
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.createScript","payload":{"title":"x","scriptBody":"console.log('hi')"}}"#,
        );
        assert_eq!(resp["ok"], false);
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("intervalSeconds")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_script_schedule_rejects_oversized_body() {
        let dir = temp_data_dir("oversize");
        let state = state_with_data_dir(&dir);
        let big = "a".repeat(65 * 1024);
        let payload = format!(
            r#"{{"kind":"schedule.createScript","payload":{{"title":"x","scriptBody":"{big}","intervalSeconds":3600}}}}"#
        );
        let resp = execute_protocol_text(Arc::clone(&state), &payload);
        assert_eq!(resp["ok"], false);
        assert!(resp["error"].as_str().unwrap_or_default().contains("過長"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_script_schedule_rejects_unknown_runtime() {
        let dir = temp_data_dir("bad-runtime");
        let state = state_with_data_dir(&dir);
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.createScript","payload":{"title":"x","scriptBody":"x","intervalSeconds":3600,"runtime":"python"}}"#,
        );
        assert_eq!(resp["ok"], false);
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("python")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_script_schedule_with_caller_session_rejects_butler_id_mismatch() {
        let dir = temp_data_dir("caller-mismatch");
        let state = state_with_data_dir(&dir);
        upsert_test_butler(&state, "victim");
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");
        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.createScript","payload":{{"title":"x","scriptBody":"console.log(1)","intervalSeconds":60,"butlerId":"victim","_caller_session":"{}"}}}}"#,
                caller.id
            ),
        );
        assert_eq!(resp["ok"], false, "resp: {resp}");
        assert!(
            resp["error"].as_str().unwrap_or_default().contains("自己")
                || resp["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("butlerId")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn schedule_create_stores_valid_deliver_target() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.create","payload":{"title":"daily digest","instruction":"summarize","intervalSeconds":3600,"deliver":{"platform":"Discord","chatId":"chan_9"}}}"#,
        );
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["schedule"]["deliver"]["platform"], "discord");
        assert_eq!(resp["schedule"]["deliver"]["chatId"], "chan_9");
    }

    #[test]
    fn schedule_create_rejects_invalid_deliver_platform() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.create","payload":{"title":"bad platform","instruction":"x","intervalSeconds":3600,"deliver":{"platform":"slack","chatId":"chan_9"}}}"#,
        );
        assert_eq!(resp["ok"], false);
        let err = resp["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("slack") && err.contains("投遞平台"),
            "error should mention rejected platform in Traditional Chinese, got: {err}"
        );
    }

    #[test]
    fn schedule_deliver_command_sets_and_clears() {
        let (state, schedule_id) = fresh_state_with_schedule();

        let set_resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.deliver","id":"{schedule_id}","payload":{{"deliver":{{"platform":"telegram","chatId":"chat_1"}}}}}}"#
            ),
        );
        assert_eq!(set_resp["ok"], true);
        assert_eq!(set_resp["schedule"]["deliver"]["platform"], "telegram");
        assert_eq!(set_resp["schedule"]["deliver"]["chatId"], "chat_1");

        let clear_resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(r#"{{"kind":"schedule.deliver","id":"{schedule_id}","payload":{{}}}}"#),
        );
        assert_eq!(clear_resp["ok"], true);
        assert!(clear_resp["schedule"]["deliver"].is_null());
    }

    #[test]
    fn schedule_deliver_command_rejects_unknown_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.deliver","id":"sched_does_not_exist","payload":{"deliver":{"platform":"discord","chatId":"c"}}}"#,
        );
        assert_eq!(resp["ok"], false);
        let err = resp["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("schedule not found"),
            "error should mention schedule not found, got: {err}"
        );
    }

    use crate::schedule_fire::{process_due_schedules, schedule_event_payload};

    fn fresh_state_with_data_dir_none() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.allow_adapter_execution = false;
        Arc::new(AppState::new(config))
    }

    #[test]
    fn firing_schedule_creates_schedule_fired_event_with_schedule_id() {
        let state = fresh_state_with_data_dir_none();
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("fire-event"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        assert!(state.registry.force_schedule_due(&schedule.id));

        let _ = process_due_schedules(&state);
        let events_json = state.agent_events_json();
        assert!(
            events_json.contains("schedule.fired"),
            "expected schedule.fired event, got: {events_json}"
        );
        assert!(
            events_json.contains(&schedule.id),
            "event should include scheduleId, got: {events_json}"
        );
    }

    #[test]
    fn deferring_schedule_creates_schedule_deferred_event_with_cooldown() {
        let state = fresh_state_with_data_dir_none();
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("defer-event"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.deferred",
            schedule_event_payload(&schedule, "deferred", "slow", Some(45)),
        );

        let events_json = state.agent_events_json();
        assert!(events_json.contains("schedule.deferred"));
        assert!(events_json.contains(&schedule.id));
        assert!(events_json.contains("cooldownSeconds"));
        assert!(events_json.contains("45"));
    }

    #[test]
    fn skipping_schedule_creates_schedule_skipped_event() {
        let state = fresh_state_with_data_dir_none();
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("skip-event"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.skipped",
            schedule_event_payload(&schedule, "skipped", "condition unmet", None),
        );
        let events_json = state.agent_events_json();
        assert!(events_json.contains("schedule.skipped"));
        assert!(events_json.contains(&schedule.id));
        assert!(events_json.contains("condition unmet"));
    }

    #[test]
    fn recent_decisions_returns_newest_first() {
        let state = fresh_state_with_data_dir_none();
        let sched_a = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("A"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("a");
        let sched_b = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("B"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("b");
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.fired",
            schedule_event_payload(&sched_a, "fired", "ok-a", None),
        );
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.deferred",
            schedule_event_payload(&sched_b, "deferred", "wait-b", Some(30)),
        );

        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.recentDecisions","payload":{}}"#,
        );
        assert_eq!(resp["ok"], true);
        let decisions = resp["decisions"].as_array().expect("decisions array");
        assert!(
            decisions.len() >= 2,
            "expected at least 2 decisions, got {}",
            decisions.len()
        );
        assert_eq!(decisions[0]["scheduleId"], sched_b.id);
        assert_eq!(decisions[0]["decision"], "deferred");
        assert_eq!(decisions[0]["cooldownSeconds"], 30);
        assert_eq!(decisions[1]["scheduleId"], sched_a.id);
        assert_eq!(decisions[1]["decision"], "fired");
    }

    #[test]
    fn recent_decisions_honors_schedule_id_filter() {
        let state = fresh_state_with_data_dir_none();
        let sched_a = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("A"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("a");
        let sched_b = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("B"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("b");
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.fired",
            schedule_event_payload(&sched_a, "fired", "a1", None),
        );
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.skipped",
            schedule_event_payload(&sched_b, "skipped", "b1", None),
        );
        state.record_agent_event(
            String::new(),
            String::from("schedule"),
            "schedule.fired",
            schedule_event_payload(&sched_a, "fired", "a2", None),
        );

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.recentDecisions","payload":{{"scheduleId":"{}"}}}}"#,
                sched_a.id
            ),
        );
        assert_eq!(resp["ok"], true);
        let decisions = resp["decisions"].as_array().expect("decisions");
        assert_eq!(decisions.len(), 2);
        for item in decisions {
            assert_eq!(item["scheduleId"], sched_a.id);
        }
        assert_eq!(decisions[0]["reason"], "a2");
        assert_eq!(decisions[1]["reason"], "a1");
    }

    #[test]
    fn recent_decisions_caps_limit_at_100() {
        let state = fresh_state_with_data_dir_none();
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("Many"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        for i in 0..150 {
            state.record_agent_event(
                String::new(),
                String::from("schedule"),
                "schedule.fired",
                schedule_event_payload(&schedule, "fired", &format!("event {i}"), None),
            );
        }

        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.recentDecisions","payload":{"limit":250}}"#,
        );
        assert_eq!(resp["ok"], true);
        let decisions = resp["decisions"].as_array().expect("decisions");
        assert_eq!(
            decisions.len(),
            100,
            "limit should cap at 100, got {}",
            decisions.len()
        );

        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.recentDecisions","payload":{}}"#,
        );
        let decisions = resp["decisions"].as_array().expect("decisions");
        assert_eq!(decisions.len(), 20, "default limit should be 20");
    }

    fn upsert_test_butler(state: &AppState, id: &str) {
        state.registry.upsert_butler(crate::model::Butler {
            id: id.to_string(),
            nick: id.to_string(),
            kind: crate::model::ButlerKind::Custom,
            provider: crate::model::Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills: Vec::new(),
            mcps: Vec::new(),
            use_global_tools: true,
            builtin_tools: Vec::new(),
            created_at: 0,
        });
    }

    #[test]
    fn create_schedule_with_caller_session_rejects_butler_id_mismatch() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        upsert_test_butler(&state, "victim");
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.create","payload":{{"title":"x","instruction":"y","intervalSeconds":60,"butlerId":"victim","_caller_session":"{}"}}}}"#,
                caller.id
            ),
        );
        assert_eq!(resp["ok"], false, "resp: {resp}");
        let err = resp["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("butlerId") || err.contains("自己"),
            "error should explain the caller/butler mismatch, got: {err}"
        );
    }

    #[test]
    fn create_schedule_with_caller_session_allows_matching_butler_id() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.create","payload":{{"title":"x","instruction":"y","intervalSeconds":60,"butlerId":"butler_default","_caller_session":"{}"}}}}"#,
                caller.id
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["butlerId"], "butler_default");
    }

    #[test]
    fn create_schedule_without_caller_session_preserves_god_only_behavior() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        upsert_test_butler(&state, "victim");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.create","payload":{"title":"x","instruction":"y","intervalSeconds":60,"butlerId":"victim"}}"#,
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["butlerId"], "victim");
    }

    #[test]
    fn update_schedule_status_with_caller_session_rejects_other_butlers_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        upsert_test_butler(&state, "victim");
        let victim_schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("victim"),
                title: String::from("victim's schedule"),
                instruction: String::from("..."),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("victim schedule");
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.status","id":"{}","payload":{{"status":"archived","_caller_session":"{}"}}}}"#,
                victim_schedule.id, caller.id
            ),
        );
        assert_eq!(resp["ok"], false, "resp: {resp}");

        let still_active = state
            .registry
            .find_schedule(&victim_schedule.id)
            .expect("schedule still exists");
        assert_eq!(still_active.status, crate::model::ScheduleStatus::Active);
    }

    #[test]
    fn update_schedule_status_with_caller_session_allows_own_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");
        let own_schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("my schedule"),
                instruction: String::from("..."),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("own schedule");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.status","id":"{}","payload":{{"status":"archived","_caller_session":"{}"}}}}"#,
                own_schedule.id, caller.id
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["status"], "archived");
    }

    #[test]
    fn update_schedule_status_without_caller_session_preserves_god_only_behavior() {
        let (state, schedule_id) = fresh_state_with_schedule();
        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.status","id":"{schedule_id}","payload":{{"status":"archived"}}}}"#
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
    }

    #[test]
    fn set_schedule_deliver_with_caller_session_rejects_other_butlers_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        upsert_test_butler(&state, "victim");
        let victim_schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("victim"),
                title: String::from("victim's schedule"),
                instruction: String::from("..."),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("victim schedule");
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.deliver","id":"{}","payload":{{"deliver":{{"platform":"discord","chatId":"c"}},"_caller_session":"{}"}}}}"#,
                victim_schedule.id, caller.id
            ),
        );
        assert_eq!(resp["ok"], false, "resp: {resp}");
        let unchanged = state
            .registry
            .find_schedule(&victim_schedule.id)
            .expect("schedule still exists");
        assert!(unchanged.deliver.is_none(), "deliver must remain unset");
    }

    #[test]
    fn set_schedule_deliver_with_caller_session_allows_own_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");
        let own_schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("my schedule"),
                instruction: String::from("..."),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("own schedule");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.deliver","id":"{}","payload":{{"deliver":{{"platform":"telegram","chatId":"chat_1"}},"_caller_session":"{}"}}}}"#,
                own_schedule.id, caller.id
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["deliver"]["platform"], "telegram");
        assert_eq!(resp["schedule"]["deliver"]["chatId"], "chat_1");
    }

    #[test]
    fn set_schedule_deliver_without_caller_session_preserves_god_only_behavior() {
        let (state, schedule_id) = fresh_state_with_schedule();
        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.deliver","id":"{schedule_id}","payload":{{"deliver":{{"platform":"discord","chatId":"c"}}}}}}"#
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
    }

    fn create_script_via_protocol(state: &Arc<AppState>, title: &str) -> String {
        let resp = execute_protocol_text(
            Arc::clone(state),
            &format!(
                r#"{{"kind":"schedule.createScript","payload":{{"title":"{title}","scriptBody":"console.log('NO_CHANGE');","intervalSeconds":3600}}}}"#
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        resp["schedule"]["id"].as_str().expect("id").to_string()
    }

    #[test]
    fn create_script_enqueues_exactly_one_review_task_per_schedule() {
        let dir = temp_data_dir("review-enqueue");
        let state = state_with_data_dir(&dir);

        let id_a = create_script_via_protocol(&state, "排程A");
        let review_tasks: Vec<_> = state
            .registry
            .list_tasks()
            .into_iter()
            .filter(|t| t.title.starts_with("script-review:"))
            .collect();
        assert_eq!(review_tasks.len(), 1, "每次建立恰好派一支審查任務");
        assert_eq!(review_tasks[0].title, format!("script-review:{id_a}"));
        assert_eq!(review_tasks[0].schedule_id, None);
        assert!(state.agent_events_json().contains("schedule.script.review"));
        assert!(state.agent_events_json().contains("dispatched"));

        let id_b = create_script_via_protocol(&state, "排程B");
        let review_tasks: Vec<_> = state
            .registry
            .list_tasks()
            .into_iter()
            .filter(|t| t.title.starts_with("script-review:"))
            .collect();
        assert_eq!(review_tasks.len(), 2);
        let titles: Vec<&str> = review_tasks.iter().map(|t| t.title.as_str()).collect();
        assert!(titles.contains(&format!("script-review:{id_a}").as_str()));
        assert!(titles.contains(&format!("script-review:{id_b}").as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_override_approve_activates_via_god_path() {
        let dir = temp_data_dir("override-approve");
        let state = state_with_data_dir(&dir);
        let id = create_script_via_protocol(&state, "待審排程");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.reviewOverride","payload":{{"scheduleId":"{id}","verdict":"approve","notes":"owner放行"}}}}"#
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["status"], "active");
        assert_eq!(resp["schedule"]["reviewVerdict"], "approve");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_override_reject_archives_via_god_path() {
        let dir = temp_data_dir("override-reject");
        let state = state_with_data_dir(&dir);
        let id = create_script_via_protocol(&state, "要駁回的排程");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.reviewOverride","payload":{{"scheduleId":"{id}","verdict":"reject"}}}}"#
            ),
        );
        assert_eq!(resp["ok"], true, "resp: {resp}");
        assert_eq!(resp["schedule"]["status"], "archived");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn review_override_is_owner_only_rejects_caller_session() {
        let dir = temp_data_dir("override-owner-only");
        let state = state_with_data_dir(&dir);
        let id = create_script_via_protocol(&state, "受保護排程");
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let resp = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"schedule.reviewOverride","payload":{{"scheduleId":"{id}","verdict":"approve","_caller_session":"{}"}}}}"#,
                caller.id
            ),
        );
        assert_eq!(resp["ok"], false, "resp: {resp}");
        assert!(resp["error"].as_str().unwrap_or_default().contains("owner"));
        let after = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(after.status, crate::model::ScheduleStatus::PendingReview);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn request_tool_manifest_exposes_prior_work() {
        let manifest: serde_json::Value =
            serde_json::from_str(crate::mcp_manifest::DEFAULT_MANIFEST_JSON).expect("manifest");
        let tool = manifest["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find(|t| t["name"] == "request_tool")
            .expect("request_tool");
        assert!(tool["inputSchema"]["properties"]["priorWork"].is_object());
        assert_eq!(
            tool["protocol"]["payloadMap"]["priorWork"],
            "$.args.priorWork"
        );
        assert!(
            tool["description"]
                .as_str()
                .unwrap_or_default()
                .contains("priorWork")
        );
        assert!(tool["inputSchema"]["properties"]["conversation"].is_null());
        assert!(tool["protocol"]["payloadMap"]["conversation"].is_null());
    }

    #[test]
    fn request_tool_manifest_exposes_evidence_pointers() {
        let manifest: serde_json::Value =
            serde_json::from_str(crate::mcp_manifest::DEFAULT_MANIFEST_JSON).expect("manifest");
        let tool = manifest["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find(|t| t["name"] == "request_tool")
            .expect("request_tool");
        let props = &tool["inputSchema"]["properties"];
        assert_eq!(props["evidence"]["type"], "array");
        assert!(props["evidence"]["items"]["properties"]["quote"].is_object());
        assert!(props["evidence"]["items"]["properties"]["from"].is_object());
        assert!(props["evidence"]["items"]["properties"]["to"].is_object());
        assert_eq!(props["evidenceFiles"]["type"], "array");
        assert_eq!(props["evidenceFiles"]["items"]["type"], "string");
        let map = &tool["protocol"]["payloadMap"];
        assert_eq!(map["evidence"], "$.args.evidence");
        assert_eq!(map["evidenceFiles"], "$.args.evidenceFiles");
        let description = tool["description"].as_str().unwrap_or_default();
        for needle in ["evidence", "evidenceFiles", "相稱", "具體條件", "原話"] {
            assert!(description.contains(needle), "說明缺「{needle}」");
        }
        assert!(
            !description.contains("寧可多"),
            "佐證要跟需求相稱，不是越多越好"
        );
        assert_eq!(
            tool["inputSchema"]["required"],
            serde_json::json!(["requirement"])
        );
    }

    #[test]
    fn review_override_rejects_unknown_schedule() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let resp = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"schedule.reviewOverride","payload":{"scheduleId":"sched_nope","verdict":"approve"}}"#,
        );
        assert_eq!(resp["ok"], false);
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("找不到")
        );
    }

    use serde_json::{Value, json};

    fn update(state: &Arc<AppState>, payload: Value) -> Value {
        let body = json!({"kind": "schedule.update", "payload": payload}).to_string();
        execute_protocol_text(Arc::clone(state), &body)
    }

    fn update_fixture(tag: &str) -> (std::path::PathBuf, Arc<AppState>, String, String) {
        let dir = temp_data_dir(tag);
        let state = state_with_data_dir(&dir);
        for (channel, user, name) in [
            ("chan_100_garden", "100", "花園規劃"),
            ("chan_999", "999", "other"),
        ] {
            state
                .registry
                .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                    channel_id: channel.to_string(),
                    kind: crate::model::DiscordRouteKind::User,
                    butler_id: None,
                    user_id: Some(user.to_string()),
                    channel_name: Some(name.to_string()),
                });
        }
        let session = state
            .registry
            .ensure_user_session("100", "member", crate::model::Provider::Claude)
            .id;
        let schedule = state
            .registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("discord_user_100"),
                title: String::from("早報"),
                instruction: String::from("整理早報"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        (dir, state, session, schedule.id)
    }

    #[test]
    fn update_schedule_applies_mixed_cron_and_title_and_records_one_owner_update() {
        let (dir, state, session, id) = update_fixture("upd-mixed");
        let before = state.registry.find_schedule(&id).expect("schedule");
        let resp = update(
            &state,
            json!({"scheduleId": id, "cron": "0 7 * * *", "title": "新竹早報", "channel": "花園規劃", "_caller_session": session}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["changed"], json!(["channel", "cron", "title"]));
        let after = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(after.title, "新竹早報");
        assert_eq!(after.cron.as_deref(), Some("0 7 * * *"));
        assert_eq!(after.interval_seconds, None);
        assert_ne!(after.next_run_at, before.next_run_at, "下次觸發時間要重算");
        assert_eq!(
            after.deliver.as_ref().map(|d| d.chat_id.as_str()),
            Some("chan_100_garden")
        );

        let entries: Vec<_> = crate::system_updates::list_all(&state, 10)
            .into_iter()
            .filter(|entry| entry.category == crate::system_updates::Category::Schedule)
            .collect();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].scope, "discord_user_100");
        assert_eq!(entries[0].source, crate::system_updates::Source::Auto);
        for needle in ["早報", "#花園規劃", "0 7 * * *", "新竹早報"] {
            assert!(
                entries[0].summary.contains(needle),
                "{needle} → {}",
                entries[0].summary
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_with_any_invalid_field_changes_nothing() {
        let (dir, state, session, id) = update_fixture("upd-invalid");
        let before = state.registry.find_schedule(&id).expect("schedule");
        let bad = [
            json!({"cron": "0 7 * * *", "title": "   "}),
            json!({"cron": "0 7 * * *", "intervalSeconds": 600}),
            json!({"title": "新標題", "cron": "99 99 * * *"}),
            json!({"title": "新標題", "intervalSeconds": 0}),
            json!({"title": "新標題", "channel": "chan_999"}),
            json!({"title": "新標題", "channel": "chan_ghost"}),
            json!({"title": "新標題", "timeoutSeconds": 60}),
            json!({"title": "新標題", "params": {"city": "Hsinchu"}}),
            json!({"title": "新標題", "status": "paused"}),
            json!({}),
        ];
        for mut payload in bad {
            payload["scheduleId"] = json!(id);
            payload["_caller_session"] = json!(session);
            let resp = update(&state, payload.clone());
            assert_eq!(resp["ok"], false, "{payload} → {resp}");
        }
        let after = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(after.title, before.title);
        assert_eq!(after.cron, before.cron);
        assert_eq!(after.interval_seconds, before.interval_seconds);
        assert_eq!(after.next_run_at, before.next_run_at);
        assert_eq!(after.deliver, before.deliver);
        assert!(crate::system_updates::list_all(&state, 10).is_empty());

        let resp = update(
            &state,
            json!({"scheduleId": id, "title": "", "channel": "chan_999", "_caller_session": session}),
        );
        let errors = resp["errors"].as_array().expect("errors");
        assert_eq!(errors.len(), 2, "{resp}");
        assert!(
            errors[0]
                .as_str()
                .unwrap_or_default()
                .starts_with("channel：")
        );
        assert!(
            errors[1]
                .as_str()
                .unwrap_or_default()
                .starts_with("title：")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_rejects_other_butlers_schedule_and_honors_owner_path() {
        let (dir, state, _session, id) = update_fixture("upd-owner");
        let other = state
            .registry
            .ensure_user_session("999", "other", crate::model::Provider::Claude)
            .id;
        let resp = update(
            &state,
            json!({"scheduleId": id, "title": "搶走", "_caller_session": other}),
        );
        assert_eq!(resp["ok"], false, "{resp}");
        assert_eq!(
            state.registry.find_schedule(&id).expect("schedule").title,
            "早報"
        );

        let resp = update(
            &state,
            json!({"scheduleId": id, "channel": "chan_999", "status": "archived"}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        let after = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(after.status, crate::model::ScheduleStatus::Archived);
        assert!(after.archived_at.is_some());
        assert_eq!(
            after.deliver.map(|d| d.chat_id),
            Some(String::from("chan_999"))
        );
        let resp = update(&state, json!({"scheduleId": id, "status": "active"}));
        assert_eq!(resp["ok"], true, "{resp}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_script_timeout_and_review_gate() {
        let dir = temp_data_dir("upd-script");
        let state = state_with_data_dir(&dir);
        let id = create_script_via_protocol(&state, "腳本");
        let resp = update(&state, json!({"scheduleId": id, "timeoutSeconds": 90}));
        assert_eq!(resp["ok"], true, "{resp}");
        let schedule = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(schedule.script.and_then(|s| s.timeout_seconds), Some(90));
        let resp = update(&state, json!({"scheduleId": id, "status": "active"}));
        assert_eq!(resp["ok"], false, "{resp}");
        assert_eq!(
            state.registry.find_schedule(&id).expect("schedule").status,
            crate::model::ScheduleStatus::PendingReview
        );
        let resp = update(&state, json!({"scheduleId": id, "timeoutSeconds": 900}));
        assert_eq!(resp["ok"], false, "{resp}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_params_follow_factory_spec_and_change_nothing_when_invalid() {
        use crate::factory::model::JobStatus;
        use crate::factory::{store, testkit};

        let dir = testkit::temp_dir("upd-params");
        let state = testkit::state_with(&dir);
        let job = testkit::job_with_card("f2-0-0", JobStatus::Verifying, "city_weather");
        let run_js = crate::factory::harness::compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(&dir, &job.id), &run_js).expect("run.js");
        crate::factory::catalog::publish(&dir, &job, 1).expect("publish");
        let session = state
            .registry
            .ensure_user_session("100", "member", crate::model::Provider::Claude)
            .id;
        let adopted = execute_protocol_text(
            Arc::clone(&state),
            &json!({"kind": "factory2.adopt", "payload": {
                "toolName": "city_weather", "params": {"city": "Hsinchu"}, "intervalSeconds": 3600,
                "_caller_session": session,
            }})
            .to_string(),
        );
        assert_eq!(adopted["ok"], true, "{adopted}");
        let id = adopted["scheduleId"].as_str().expect("id").to_string();
        let (script_dir, _file, _state_dir) = crate::schedule_script::paths(&dir, &id);
        let on_disk = || -> Value {
            serde_json::from_str(
                &std::fs::read_to_string(script_dir.join("params.json")).expect("params"),
            )
            .expect("json")
        };

        let resp = update(
            &state,
            json!({"scheduleId": id, "params": {"city": "Taichung", "days": "two"}, "title": "台中天氣", "_caller_session": session}),
        );
        assert_eq!(resp["ok"], false, "{resp}");
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("參數「days」要是 integer"),
            "{resp}"
        );
        assert_eq!(on_disk(), json!({"city": "Hsinchu", "days": 3}));
        assert_eq!(
            state.registry.find_schedule(&id).expect("schedule").title,
            "city_weather（採用）"
        );

        let resp = update(
            &state,
            json!({"scheduleId": id, "params": {"city": "Taichung"}, "title": "台中天氣", "_caller_session": session}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["params"], json!({"city": "Taichung", "days": 3}));
        assert_eq!(on_disk(), json!({"city": "Taichung", "days": 3}));
        assert_eq!(
            state.registry.find_schedule(&id).expect("schedule").title,
            "台中天氣"
        );
        let updates: Vec<_> = crate::system_updates::list_all(&state, 10)
            .into_iter()
            .filter(|entry| entry.summary.contains("已更新"))
            .collect();
        assert_eq!(updates.len(), 1, "{updates:?}");
        assert_eq!(updates[0].scope, "discord_user_100");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_params_on_a_non_factory_schedule_is_rejected() {
        let (dir, state, session, id) = update_fixture("upd-params-plain");
        let resp = update(
            &state,
            json!({"scheduleId": id, "params": {"city": "Hsinchu"}, "_caller_session": session}),
        );
        assert_eq!(resp["ok"], false, "{resp}");
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("工具工廠"),
            "{resp}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_schedules_honor_requested_channel_of_the_caller() {
        let (dir, state, session, _id) = update_fixture("create-channel");
        let count = |s: &AppState| -> usize {
            serde_json::from_str::<Vec<Value>>(&s.registry.list_schedules_json_filtered(true, None))
                .map(|items| items.len())
                .unwrap_or_default()
        };
        let before = count(&state);
        for kind in ["schedule.create", "schedule.createScript"] {
            let base = json!({
                "title": "提醒", "instruction": "提醒我", "scriptBody": "console.log('NO_CHANGE')",
                "intervalSeconds": 600, "butlerId": "discord_user_100",
                "deliver": {"platform": "discord", "chatId": "chan_current"},
                "_channel_session": session,
            });
            let call = |extra: Value| {
                let mut payload = base.clone();
                for (key, value) in extra.as_object().expect("object") {
                    payload[key] = value.clone();
                }
                execute_protocol_text(
                    Arc::clone(&state),
                    &json!({"kind": kind, "payload": payload}).to_string(),
                )
            };
            let own = call(json!({"channel": "花園規劃"}));
            assert_eq!(own["ok"], true, "{kind}: {own}");
            assert_eq!(own["schedule"]["deliver"]["chatId"], "chan_100_garden");
            let foreign = call(json!({"channel": "chan_999"}));
            assert_eq!(foreign["ok"], false, "{kind}: {foreign}");
            let absent = call(json!({}));
            assert_eq!(absent["ok"], true, "{kind}: {absent}");
            assert_eq!(absent["schedule"]["deliver"]["chatId"], "chan_current");
        }
        assert_eq!(count(&state), before + 4, "被拒的呼叫不建排程");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

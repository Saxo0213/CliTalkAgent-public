use super::*;

use crate::factory;
use crate::factory::model::{Job, Params};

const REQUIREMENT_MAX_CHARS: usize = 2000;
const PRIOR_WORK_MAX_CHARS: usize = 4000;
const PLATFORMS: [&str; 2] = ["discord", "telegram"];

fn validate_deliver(payload: &Value) -> Result<Option<DeliverTarget>, String> {
    let Some(raw) = payload.get("deliver").filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let Ok(target) = serde_json::from_value::<DeliverTargetPayload>(raw.clone()) else {
        return Err(String::from("deliver 要是 {platform, chatId}"));
    };
    let platform = clean_text(target.platform).to_lowercase();
    if !PLATFORMS.contains(&platform.as_str()) {
        return Err(format!(
            "不支援的投遞平台「{platform}」，僅接受 discord 或 telegram"
        ));
    }
    let chat_id = clean_text(target.chat_id);
    if chat_id.is_empty() {
        return Err(String::from("投遞目標的 chatId 不可為空"));
    }
    Ok(Some(DeliverTarget { platform, chat_id }))
}

fn text_field(payload: &Value, key: &str) -> String {
    clean_text(
        payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

fn caller_session(payload: &Value) -> Option<String> {
    payload
        .get("_caller_session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

/// 可信呼叫者：`Ok(Some(id))`＝有身分；`Ok(None)`＝owner 路徑（沒有呼叫者資訊）；
/// `Err`＝有 `_caller_session` 但解析不出身分，或模型自帶的 butlerId 與呼叫者不符。
fn trusted_caller(state: &AppState, payload: &Value) -> Result<Option<String>, String> {
    let butler_arg = text_field(payload, "butlerId");
    match caller_session(payload) {
        Some(session_id) => {
            match crate::mcp_manifest::resolve_caller_butler_id(state, &session_id) {
                Some(caller) => {
                    if !butler_arg.is_empty() && butler_arg != caller {
                        return Err(String::from(
                            "只能以你自己的身分操作，不可指定別的 butlerId",
                        ));
                    }
                    Ok(Some(caller))
                }
                None => Err(String::from("無法辨識呼叫者身分，拒絕操作")),
            }
        }
        None => Ok((!butler_arg.is_empty()).then_some(butler_arg)),
    }
}

fn params_field(payload: &Value) -> Result<Params, String> {
    crate::factory::catalog::params_from_value(payload.get("params"))
}

fn data_dir(state: &AppState) -> Result<std::path::PathBuf, String> {
    state
        .config
        .data_dir
        .clone()
        .ok_or_else(|| String::from("系統未設定 data_dir，工具工廠無法運作"))
}

fn ack(kind: &str, reference: Option<String>, mut body: Value) -> Value {
    if let Value::Object(map) = &mut body {
        map.insert(String::from("type"), json!("ack"));
        map.insert(String::from("kind"), json!(kind));
        map.insert(String::from("reference"), json!(reference));
        map.insert(String::from("ok"), json!(true));
    }
    body
}

/// 工作摘要（不含擷取的對話與檔案內容）。
fn job_summary(job: &Job) -> Value {
    json!({
        "jobId": job.id,
        "status": job.status,
        "phase": job.status.phase(),
        "terminal": job.status.is_terminal(),
        "decision": job.alignment.as_ref().map(|a| a.decision.label()),
        "requirement": job.requirement,
        "toolName": job.tool_name,
        "baseVersion": job.base_version,
        "repairRound": job.repair_round,
        "pendingQuestions": job.pending_questions,
        "lastFindings": job.last_findings,
        "reuse": job.reuse,
        "published": job.published,
        "createdAt": job.created_at,
        "updatedAt": job.updated_at,
    })
}

/// `factory2.request`：`{requirement, priorWork?, evidence?, evidenceFiles?, butlerId?, deliver?}`
/// → `{jobId, status}`。
pub(super) fn factory2_request(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller = match trusted_caller(state, &payload) {
        Ok(caller) => caller,
        Err(err) => return error_response(reference, &err),
    };
    let requirement = text_field(&payload, "requirement");
    if requirement.is_empty() {
        return error_response(reference, "工具需求 requirement 不可為空");
    }
    let count = requirement.chars().count();
    if count > REQUIREMENT_MAX_CHARS {
        return error_response(
            reference,
            &format!("工具需求過長（{count} 字，上限 {REQUIREMENT_MAX_CHARS} 字）"),
        );
    }
    let deliver = match validate_deliver(&payload) {
        Ok(deliver) => deliver,
        Err(err) => return error_response(reference, &err),
    };
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    let prior_work = text_field(&payload, "priorWork");
    let prior_work = if prior_work.is_empty() {
        None
    } else if prior_work.chars().count() > PRIOR_WORK_MAX_CHARS {
        let head: String = prior_work.chars().take(PRIOR_WORK_MAX_CHARS).collect();
        Some(format!("{head}…（已截斷）"))
    } else {
        Some(prior_work)
    };
    let session = caller.as_ref().and_then(|_| caller_session(&payload));
    let input = factory::RequestInput {
        requirement,
        prior_work,
        requester_identity: caller.clone(),
        requester_session_id: session,
        requester_agent_id: caller,
        deliver,
        evidence: payload.get("evidence").cloned(),
        evidence_files: payload.get("evidenceFiles").cloned(),
    };
    match factory::request(state, &dir, input) {
        Ok(job) => ack(
            "factory2.request",
            reference,
            json!({"jobId": job.id, "status": job.status}),
        ),
        Err(err) => error_response(reference, &err),
    }
}

/// `factory2.answer`：`{jobId, answers: [..] | "..."}` → `{jobId, status}`。
pub(super) fn factory2_answer(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller = match trusted_caller(state, &payload) {
        Ok(caller) => caller,
        Err(err) => return error_response(reference, &err),
    };
    let job_id = text_field(&payload, "jobId");
    if job_id.is_empty() {
        return error_response(reference, "jobId 不可為空");
    }
    let answers: Vec<String> = match payload.get("answers") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => return error_response(reference, "answers 要是依題號順序的答案陣列"),
    };
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    match factory::answer(state, &dir, &job_id, answers, caller.as_deref()) {
        Ok(job) => ack(
            "factory2.answer",
            reference,
            json!({"jobId": job.id, "status": job.status}),
        ),
        Err(err) => error_response(reference, &err),
    }
}

/// `factory2.status`：`{jobId?}` → 有 jobId 回 `{job}`（含校正結果與任務卡），沒有回 `{jobs}` 摘要。
pub(super) fn factory2_status(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller = match trusted_caller(state, &payload) {
        Ok(caller) => caller,
        Err(err) => return error_response(reference, &err),
    };
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    let job_id = text_field(&payload, "jobId");
    if job_id.is_empty() {
        let jobs: Vec<Value> = factory::list(&dir, caller.as_deref())
            .iter()
            .map(job_summary)
            .collect();
        return ack("factory2.status", reference, json!({ "jobs": jobs }));
    }
    match factory::status(&dir, &job_id, caller.as_deref()) {
        Ok(job) => {
            let mut summary = job_summary(&job);
            summary["alignment"] = json!(job.alignment);
            summary["taskCard"] = json!(job.task_card);
            summary["infoRounds"] = json!(job.info_rounds);
            ack("factory2.status", reference, json!({ "job": summary }))
        }
        Err(err) => error_response(reference, &err),
    }
}

/// `factory2.search`：`{query?}` → `{tools: [目錄記錄]}`。
pub(super) fn factory2_search(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    let query = text_field(&payload, "query");
    let tools = factory::search(&dir, Some(&query));
    ack("factory2.search", reference, json!({ "tools": tools }))
}

/// `factory2.adopt`：`{toolName, params, intervalSeconds | cron, timeoutSeconds?, butlerId?, deliver?,
/// replaceScheduleId?}` → `{scheduleId, toolName, version, params, nextRun}`。
///
/// 帶 `replaceScheduleId` 時改走 [`factory::replace`]：新排程沿用舊排程的投遞、頻率與逾時，
/// 建立並啟用後才封存舊排程；回應另含 `newScheduleId`、`replacedScheduleId`、`stateCarried`
/// 與沿用後的 `intervalSeconds`／`cron`／`timeoutSeconds`／`deliver`。
pub(super) fn factory2_adopt(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let caller = match trusted_caller(state, &payload) {
        Ok(caller) => caller,
        Err(err) => return error_response(reference, &err),
    };
    let replace_id = text_field(&payload, "replaceScheduleId");
    let tool_name = text_field(&payload, "toolName");
    if tool_name.is_empty() {
        return error_response(reference, "工具名稱 toolName 不可為空");
    }
    let params = match params_field(&payload) {
        Ok(params) => params,
        Err(err) => return error_response(reference, &err),
    };
    let channel = text_field(&payload, "channel");
    let deliver_chosen = !channel.is_empty();
    let deliver = if deliver_chosen {
        crate::mcp_manifest::resolve_requested_delivery(
            state,
            caller_session(&payload).as_deref(),
            Some(&channel),
        )
    } else {
        validate_deliver(&payload)
    };
    let deliver = match deliver {
        Ok(deliver) => deliver,
        Err(err) => return error_response(reference, &err),
    };
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    let input = factory::AdoptInput {
        tool_name,
        params,
        interval_seconds: payload.get("intervalSeconds").and_then(Value::as_u64),
        cron: payload
            .get("cron")
            .and_then(Value::as_str)
            .map(str::to_string),
        timeout_seconds: payload.get("timeoutSeconds").and_then(Value::as_u64),
        deliver,
        deliver_chosen,
        butler_id: caller
            .clone()
            .unwrap_or_else(|| String::from("butler_default")),
    };
    let result = if replace_id.is_empty() {
        factory::adopt(state, &dir, input)
    } else {
        factory::replace(state, &dir, input, &replace_id, caller.as_deref())
    };
    let adopted = match result {
        Ok(adopted) => adopted,
        Err(err) => return error_response(reference, &err),
    };
    state.record_system_event(format!(
        "factory2 adopt: {} (v{}) → schedule {}",
        adopted.entry.tool_name, adopted.entry.version, adopted.schedule.id
    ));
    let mut body = json!({
        "scheduleId": adopted.schedule.id,
        "toolName": adopted.entry.tool_name,
        "version": adopted.entry.version,
        "params": adopted.params,
        "nextRun": adopted.schedule.next_run_at,
    });
    if let Some(old) = &adopted.replaced {
        state.record_system_event(format!(
            "schedule status: {} -> {:?}（由 {} 取代）",
            old.title, old.status, adopted.schedule.id
        ));
        let schedule = &adopted.schedule;
        body["newScheduleId"] = json!(schedule.id);
        body["replacedScheduleId"] = json!(old.id);
        body["stateCarried"] = json!(adopted.state_carried);
        body["intervalSeconds"] = json!(schedule.interval_seconds);
        body["cron"] = json!(schedule.cron);
        body["timeoutSeconds"] = json!(schedule.script.as_ref().and_then(|s| s.timeout_seconds));
        body["deliver"] = json!(schedule.deliver);
        let state_text = if adopted.state_carried {
            "新排程沿用了舊排程的狀態"
        } else {
            "新排程的狀態從空開始"
        };
        body["message"] = json!(format!(
            "已換成 {} v{}（新排程 {}），{state_text}。舊排程 {} 已封存，要復原時用 schedule.status 把它改回 active。",
            adopted.entry.tool_name, adopted.entry.version, schedule.id, old.id
        ));
    }
    ack("factory2.adopt", reference, body)
}

/// `factory2.params`：`{scheduleId, params}` → `{scheduleId, params}`。只能改自己名下的採用排程。
pub(super) fn factory2_params(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let caller = match trusted_caller(state, &payload) {
        Ok(caller) => caller,
        Err(err) => return error_response(reference, &err),
    };
    let schedule_id = text_field(&payload, "scheduleId");
    if schedule_id.is_empty() {
        return error_response(reference, "scheduleId 不可為空");
    }
    let params = match params_field(&payload) {
        Ok(params) => params,
        Err(err) => return error_response(reference, &err),
    };
    let dir = match data_dir(state) {
        Ok(dir) => dir,
        Err(err) => return error_response(reference, &err),
    };
    match factory::set_params(state, &dir, &schedule_id, &params, caller.as_deref()) {
        Ok((schedule, params)) => ack(
            "factory2.params",
            reference,
            json!({"scheduleId": schedule.id, "params": params}),
        ),
        Err(err) => error_response(reference, &err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::harness::compose_run_js;
    use crate::factory::model::JobStatus;
    use crate::factory::{store, testkit};
    use crate::protocol::execute_protocol_text;

    fn call(state: &Arc<AppState>, kind: &str, payload: Value) -> Value {
        let body = json!({"kind": kind, "payload": payload}).to_string();
        execute_protocol_text(Arc::clone(state), &body)
    }

    fn add_butler(state: &AppState, id: &str) -> String {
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
        state
            .registry
            .ensure_butler_session(id)
            .expect("session")
            .id
    }

    /// 在目錄裡發布一支 `city_weather`（v1）。
    fn publish_city_weather(dir: &std::path::Path) -> String {
        let job = testkit::job_with_card("f2-0-0", JobStatus::Verifying, "city_weather");
        let run_js = compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(dir, &job.id), &run_js).expect("run.js");
        crate::factory::catalog::publish(dir, &job, 1).expect("publish");
        run_js
    }

    fn schedule_count(state: &AppState) -> usize {
        serde_json::from_str::<Vec<Value>>(&state.registry.list_schedules_json_filtered(true, None))
            .map(|items| items.len())
            .unwrap_or_default()
    }

    #[test]
    fn request_records_trusted_requester_and_rejects_bad_input() {
        let dir = testkit::temp_dir("proto-request");
        let state = testkit::state_with(&dir);
        let session = add_butler(&state, "member_a");

        let resp = call(
            &state,
            "factory2.request",
            json!({
                "requirement": "每天早上告訴我台中的天氣",
                "priorWork": "先前手動查過氣象來源",
                "deliver": {"platform": "Discord", "chatId": "c9"},
                "_caller_session": session,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["status"], "aligning");
        let id = resp["jobId"].as_str().expect("jobId");
        let job = store::load_job(&dir, id).expect("job.json");
        assert_eq!(job.requester_identity.as_deref(), Some("member_a"));
        assert_eq!(job.requester_agent_id.as_deref(), Some("member_a"));
        assert_eq!(job.requester_session_id.as_deref(), Some(session.as_str()));
        assert_eq!(
            job.deliver.as_ref().map(|d| d.platform.as_str()),
            Some("discord")
        );
        assert_eq!(job.prior_work.as_deref(), Some("先前手動查過氣象來源"));
        assert!(job.conversation.is_some(), "有需求者 agent 就擷取對話");

        let bad = [
            json!({"requirement": "x", "butlerId": "someone_else", "_caller_session": session}),
            json!({"requirement": "   "}),
            json!({"requirement": "長".repeat(REQUIREMENT_MAX_CHARS + 1)}),
            json!({"requirement": "x", "deliver": {"platform": "line", "chatId": "1"}}),
            json!({"requirement": "x", "_caller_session": "no-such-session"}),
        ];
        for payload in bad {
            let resp = call(&state, "factory2.request", payload.clone());
            assert_eq!(resp["ok"], false, "{payload} → {resp}");
        }
        assert_eq!(store::list_jobs(&dir).len(), 1);

        let resp = call(&state, "factory2.request", json!({"requirement": "查匯率"}));
        assert_eq!(resp["ok"], true, "{resp}");
        let job = store::load_job(&dir, resp["jobId"].as_str().unwrap()).expect("job");
        assert!(job.requester_agent_id.is_none() && job.conversation.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_answer_are_scoped_to_the_requester() {
        let dir = testkit::temp_dir("proto-answer");
        let state = testkit::state_with(&dir);
        let mine = add_butler(&state, "member_a");
        let other = add_butler(&state, "member_b");
        let id = store::new_job_id(3);
        let mut job = testkit::job(&id, JobStatus::AwaitingInfo);
        job.requester_agent_id = Some(String::from("member_a"));
        job.requester_identity = Some(String::from("member_a"));
        job.pending_questions = vec![String::from("哪個城市？")];
        job.info_resume_status = Some(JobStatus::Aligning);
        job.info_round_count = 1;
        store::save_job(&dir, &job).expect("save");

        let resp = call(
            &state,
            "factory2.status",
            json!({"jobId": id, "_caller_session": other}),
        );
        assert_eq!(resp["ok"], false, "別人看不到：{resp}");
        let resp = call(&state, "factory2.status", json!({"_caller_session": other}));
        assert_eq!(resp["jobs"], json!([]));
        let resp = call(
            &state,
            "factory2.answer",
            json!({"jobId": id, "answers": ["新竹"], "_caller_session": other}),
        );
        assert_eq!(resp["ok"], false, "別人不能代答：{resp}");

        let resp = call(
            &state,
            "factory2.answer",
            json!({"jobId": id, "answers": "x", "_caller_session": mine}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["status"], "aligning");
        let resp = call(
            &state,
            "factory2.answer",
            json!({"jobId": id, "answers": ["再一次"], "_caller_session": mine}),
        );
        assert_eq!(resp["ok"], false, "已不在補件：{resp}");

        let resp = call(
            &state,
            "factory2.status",
            json!({"jobId": id, "_caller_session": mine}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["job"]["status"], "aligning");
        assert_eq!(resp["job"]["infoRounds"][0]["answers"], json!(["x"]));
        assert_eq!(
            resp["job"]["infoRounds"][0]["questions"],
            json!(["哪個城市？"])
        );
        let resp = call(&state, "factory2.status", json!({}));
        assert_eq!(
            resp["jobs"].as_array().map(Vec::len),
            Some(1),
            "owner 看得到全部"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_adopt_and_params_end_to_end() {
        let dir = testkit::temp_dir("proto-adopt");
        let state = testkit::state_with(&dir);
        let mine = add_butler(&state, "member_a");
        let other = add_butler(&state, "member_b");
        let run_js = publish_city_weather(&dir);

        let resp = call(&state, "factory2.search", json!({"query": "天氣"}));
        assert_eq!(resp["tools"][0]["toolName"], "city_weather", "{resp}");
        let resp = call(&state, "factory2.search", json!({"query": "匯率"}));
        assert_eq!(resp["tools"], json!([]));

        let before = schedule_count(&state);
        for payload in [
            json!({"toolName": "city_weather", "params": {"city": "Hsinchu", "colour": "red"}, "intervalSeconds": 3600, "_caller_session": mine}),
            json!({"toolName": "city_weather", "params": {"days": 2}, "intervalSeconds": 3600, "_caller_session": mine}),
            json!({"toolName": "city_weather", "params": {"city": 7}, "intervalSeconds": 3600, "_caller_session": mine}),
            json!({"toolName": "city_weather", "params": {"city": "Hsinchu"}, "_caller_session": mine}),
            json!({"toolName": "ghost", "params": {}, "intervalSeconds": 3600, "_caller_session": mine}),
            json!({"toolName": "city_weather", "params": [1], "intervalSeconds": 3600, "_caller_session": mine}),
        ] {
            let resp = call(&state, "factory2.adopt", payload.clone());
            assert_eq!(resp["ok"], false, "{payload} → {resp}");
        }
        assert_eq!(schedule_count(&state), before);

        let resp = call(
            &state,
            "factory2.adopt",
            json!({
                "toolName": "city_weather",
                "params": {"city": "Hsinchu"},
                "cron": "0 7 * * *",
                "deliver": {"platform": "telegram", "chatId": "42"},
                "_caller_session": mine,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["version"], 1);
        assert_eq!(resp["params"], json!({"city": "Hsinchu", "days": 3}));
        let schedule_id = resp["scheduleId"].as_str().expect("id").to_string();
        let schedule = state
            .registry
            .find_schedule(&schedule_id)
            .expect("schedule");
        assert_eq!(schedule.butler_id, "member_a");
        assert_eq!(schedule.status, crate::model::ScheduleStatus::Active);
        assert_eq!(
            schedule.review_notes.as_deref(),
            Some("factory2:city_weather@v1")
        );
        let (script_dir, script_file, _state_dir) =
            crate::schedule_script::paths(&dir, &schedule_id);
        assert_eq!(
            std::fs::read_to_string(&script_file).expect("run.js"),
            run_js
        );
        let params_on_disk = |dir: &std::path::Path| -> Value {
            serde_json::from_str(&std::fs::read_to_string(dir.join("params.json")).expect("params"))
                .expect("json")
        };
        assert_eq!(
            params_on_disk(&script_dir),
            json!({"city": "Hsinchu", "days": 3})
        );
        assert!(script_dir.join("tool.json").is_file());

        let resp = call(
            &state,
            "factory2.params",
            json!({"scheduleId": schedule_id, "params": {"city": "Taichung"}, "_caller_session": other}),
        );
        assert_eq!(resp["ok"], false, "{resp}");
        let resp = call(
            &state,
            "factory2.params",
            json!({"scheduleId": schedule_id, "params": {"city": "Taichung", "days": "two"}, "_caller_session": mine}),
        );
        assert_eq!(resp["ok"], false, "{resp}");
        assert!(
            resp["error"]
                .as_str()
                .unwrap_or_default()
                .contains("參數「days」要是 integer")
        );
        assert_eq!(
            params_on_disk(&script_dir),
            json!({"city": "Hsinchu", "days": 3})
        );
        let resp = call(
            &state,
            "factory2.params",
            json!({"scheduleId": schedule_id, "params": {"city": "Taichung", "days": 7}, "_caller_session": mine}),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(
            params_on_disk(&script_dir),
            json!({"city": "Taichung", "days": 7})
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 在目錄裡發布 `tool_name`（同名再發布則版本 +1）。
    fn publish_tool(dir: &std::path::Path, job_id: &str, tool_name: &str) {
        let job = testkit::job_with_card(job_id, JobStatus::Verifying, tool_name);
        let run_js = compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(dir, &job.id), &run_js).expect("run.js");
        crate::factory::catalog::publish(dir, &job, 1).expect("publish");
    }

    /// 以 member_a 身分採用 city_weather：cron 07:00、投遞 telegram 42、逾時 90 秒，並在狀態目錄放一個檔案。
    fn adopt_old_schedule(state: &Arc<AppState>, dir: &std::path::Path, session: &str) -> String {
        let resp = call(
            state,
            "factory2.adopt",
            json!({
                "toolName": "city_weather",
                "params": {"city": "Hsinchu"},
                "cron": "0 7 * * *",
                "timeoutSeconds": 90,
                "deliver": {"platform": "telegram", "chatId": "42"},
                "_caller_session": session,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        let id = resp["scheduleId"].as_str().expect("id").to_string();
        let (_script_dir, _script_file, state_dir) = crate::schedule_script::paths(dir, &id);
        std::fs::create_dir_all(state_dir.join("nested")).expect("state dir");
        std::fs::write(state_dir.join("seen.json"), "[1,2]").expect("state file");
        std::fs::write(state_dir.join("nested").join("cursor.txt"), "c7").expect("nested");
        id
    }

    fn status_of(state: &AppState, id: &str) -> crate::model::ScheduleStatus {
        state.registry.find_schedule(id).expect("schedule").status
    }

    /// owner 換掉排程工具或改參數後，排程擁有者的 agent 下一回合收到異動提醒，其他成員看不到。
    #[test]
    fn owner_replace_and_params_record_updates_for_the_schedule_owner() {
        use crate::system_updates as updates;
        let dir = testkit::temp_dir("proto-replace-updates");
        let state = testkit::state_with(&dir);
        let member = add_butler(&state, "member_a");
        add_butler(&state, "member_b");
        publish_city_weather(&dir);
        let old_id = adopt_old_schedule(&state, &dir, &member);
        publish_tool(&dir, "f2-0-1", "city_weather");
        assert!(updates::take_pending_block(&state, "member_a").is_empty());
        assert!(updates::take_pending_block(&state, "member_b").is_empty());

        let resp = call(
            &state,
            "factory2.adopt",
            json!({
                "toolName": "city_weather",
                "params": {"city": "Hsinchu"},
                "replaceScheduleId": old_id,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        let new_id = resp["newScheduleId"].as_str().expect("newScheduleId");

        let entries = updates::list_for(&state, "member_a", 10);
        let replaced = entries
            .iter()
            .find(|entry| entry.summary.contains(&old_id) && entry.summary.contains("已封存"))
            .expect("replace entry");
        assert_eq!(replaced.scope, "member_a");
        assert_eq!(replaced.category, updates::Category::Schedule);
        assert_eq!(replaced.source, updates::Source::Auto);
        assert!(replaced.summary.contains("city_weather@v2"), "{replaced:?}");
        assert!(replaced.summary.contains("已封存"), "{replaced:?}");
        assert!(replaced.summary.contains(new_id), "{replaced:?}");

        let block = updates::take_pending_block(&state, "member_a");
        assert!(block.contains("city_weather@v2"), "{block}");
        assert!(updates::take_pending_block(&state, "member_a").is_empty());
        assert!(updates::take_pending_block(&state, "member_b").is_empty());
        assert!(updates::get(&state, "member_b", replaced.id).is_none());

        let changed = call(
            &state,
            "factory2.params",
            json!({"scheduleId": new_id, "params": {"city": "Taichung"}, "_caller_session": member}),
        );
        assert_eq!(changed["ok"], true, "{changed}");
        let block = updates::take_pending_block(&state, "member_a");
        assert!(block.contains("Taichung"), "{block}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_inherits_deliver_and_frequency_and_carries_state_for_same_tool() {
        let dir = testkit::temp_dir("proto-replace-same");
        let state = testkit::state_with(&dir);
        let mine = add_butler(&state, "member_a");
        publish_city_weather(&dir);
        let old_id = adopt_old_schedule(&state, &dir, &mine);
        publish_tool(&dir, "f2-0-1", "city_weather");

        let resp = call(
            &state,
            "factory2.adopt",
            json!({
                "toolName": "city_weather",
                "params": {"city": "Hsinchu"},
                "deliver": {"platform": "discord", "chatId": "c9"},
                "replaceScheduleId": old_id,
                "_caller_session": mine,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["version"], 2);
        assert_eq!(resp["replacedScheduleId"], json!(old_id));
        assert_eq!(resp["stateCarried"], true);
        assert_eq!(resp["cron"], "0 7 * * *");
        assert_eq!(resp["timeoutSeconds"], 90);
        assert_eq!(
            resp["deliver"],
            json!({"platform": "telegram", "chatId": "42"})
        );
        assert!(
            resp["message"]
                .as_str()
                .unwrap_or_default()
                .contains("schedule.status"),
            "{resp}"
        );
        let new_id = resp["newScheduleId"].as_str().expect("newScheduleId");
        assert_eq!(resp["scheduleId"], json!(new_id));

        let new_schedule = state.registry.find_schedule(new_id).expect("new");
        assert_eq!(new_schedule.status, crate::model::ScheduleStatus::Active);
        assert_eq!(new_schedule.butler_id, "member_a");
        assert_eq!(new_schedule.cron.as_deref(), Some("0 7 * * *"));
        assert_eq!(new_schedule.interval_seconds, None);
        let deliver = new_schedule.deliver.expect("deliver");
        assert_eq!(
            (deliver.platform.as_str(), deliver.chat_id.as_str()),
            ("telegram", "42")
        );
        assert_eq!(
            new_schedule.script.and_then(|s| s.timeout_seconds),
            Some(90)
        );
        assert_eq!(
            status_of(&state, &old_id),
            crate::model::ScheduleStatus::Archived
        );

        let (_sd, _sf, new_state) = crate::schedule_script::paths(&dir, new_id);
        assert_eq!(
            std::fs::read_to_string(new_state.join("seen.json")).expect("seen"),
            "[1,2]"
        );
        assert_eq!(
            std::fs::read_to_string(new_state.join("nested").join("cursor.txt")).expect("cursor"),
            "c7"
        );

        let resp = call(
            &state,
            "factory2.adopt",
            json!({
                "toolName": "city_weather",
                "params": {"city": "Hsinchu"},
                "intervalSeconds": 1800,
                "replaceScheduleId": new_id,
                "_caller_session": mine,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        let newest = state
            .registry
            .find_schedule(resp["newScheduleId"].as_str().expect("id"))
            .expect("newest");
        assert_eq!(newest.interval_seconds, Some(1800));
        assert_eq!(newest.cron, None);
        assert_eq!(newest.deliver.map(|d| d.chat_id), Some(String::from("42")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_with_explicit_cron_and_different_tool_starts_with_empty_state() {
        let dir = testkit::temp_dir("proto-replace-other");
        let state = testkit::state_with(&dir);
        let mine = add_butler(&state, "member_a");
        publish_city_weather(&dir);
        publish_tool(&dir, "f2-0-1", "town_rain");
        let old_id = adopt_old_schedule(&state, &dir, &mine);

        let resp = call(
            &state,
            "factory2.adopt",
            json!({
                "toolName": "town_rain",
                "params": {"city": "Taichung"},
                "cron": "30 8 * * *",
                "replaceScheduleId": old_id,
                "_caller_session": mine,
            }),
        );
        assert_eq!(resp["ok"], true, "{resp}");
        assert_eq!(resp["stateCarried"], false);
        assert_eq!(resp["cron"], "30 8 * * *");
        let new_id = resp["newScheduleId"].as_str().expect("id");
        let new_schedule = state.registry.find_schedule(new_id).expect("new");
        assert_eq!(new_schedule.cron.as_deref(), Some("30 8 * * *"));
        assert_eq!(
            new_schedule.deliver.map(|d| d.chat_id),
            Some(String::from("42"))
        );
        assert_eq!(
            status_of(&state, &old_id),
            crate::model::ScheduleStatus::Archived
        );
        let (_sd, _sf, new_state) = crate::schedule_script::paths(&dir, new_id);
        let entries = std::fs::read_dir(&new_state)
            .map(|items| items.count())
            .unwrap_or(0);
        assert_eq!(entries, 0, "換成別支工具，狀態從空開始");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replace_failures_leave_old_schedule_active_and_untouched() {
        let dir = testkit::temp_dir("proto-replace-fail");
        let state = testkit::state_with(&dir);
        let mine = add_butler(&state, "member_a");
        let other = add_butler(&state, "member_b");
        publish_city_weather(&dir);
        let old_id = adopt_old_schedule(&state, &dir, &mine);
        let old_before = serde_json::to_value(state.registry.find_schedule(&old_id)).expect("json");
        let before = schedule_count(&state);

        for (payload, session) in [
            (
                json!({"toolName": "city_weather", "params": {"days": "two"}, "replaceScheduleId": old_id}),
                &mine,
            ),
            (
                json!({"toolName": "ghost", "params": {}, "replaceScheduleId": old_id}),
                &mine,
            ),
            (
                json!({"toolName": "city_weather", "params": {"city": "Hsinchu"}, "replaceScheduleId": "sched-none"}),
                &mine,
            ),
            (
                json!({"toolName": "city_weather", "params": {"city": "Hsinchu"}, "replaceScheduleId": old_id}),
                &other,
            ),
        ] {
            let mut payload = payload;
            payload["_caller_session"] = json!(session);
            let resp = call(&state, "factory2.adopt", payload.clone());
            assert_eq!(resp["ok"], false, "{payload} → {resp}");
        }
        assert_eq!(schedule_count(&state), before, "沒有建出任何新排程");
        assert_eq!(
            status_of(&state, &old_id),
            crate::model::ScheduleStatus::Active
        );
        assert_eq!(
            serde_json::to_value(state.registry.find_schedule(&old_id)).expect("json"),
            old_before
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

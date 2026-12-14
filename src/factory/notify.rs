use std::sync::Arc;

use super::catalog::describe_params;
use super::gates::{effective_goal, feasibility_lines};
use super::model::{CatalogEntry, Feasibility, Gate, Job, Params};
use crate::state::AppState;

pub const NO_USER_MESSAGE: &str = "NO_USER_MESSAGE";

/// 把訊息投遞到 `job.deliver`（有設才送）；送失敗只記系統事件。
pub fn notify_requester(state: &AppState, job: &Job, message: &str) {
    let Some(deliver) = job.deliver.clone() else {
        return;
    };
    if let Err(err) = crate::deliver::send_deliver(state, &deliver, message) {
        state.record_system_event(format!(
            "工具工廠通知需求者失敗（{}:{}）：{err}",
            deliver.platform, deliver.chat_id
        ));
    }
}

fn numbered(questions: &[String]) -> String {
    questions
        .iter()
        .enumerate()
        .map(|(index, question)| format!("{}. {}", index + 1, question.trim()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn json_line(params: &Params) -> String {
    serde_json::to_string(params).unwrap_or_default()
}

/// 部分不可行的告知（流程照常往下走）。
pub fn partial_infeasible_message(items: &[Feasibility]) -> String {
    format!(
        "⚠️ 你要的工具在任務審查時確認下面幾項在沙箱裡做不到：\n{}\n其餘做得到的部分照常建置，這則通知不用回覆。",
        feasibility_lines(items)
    )
}

/// 退件通知。
pub fn reject_message(gate: Gate, job: &Job, reason: &str) -> String {
    let name = job.tool_name.as_deref().unwrap_or("（未命名）");
    match gate {
        Gate::Align => format!("⚠️ 這個需求在目標審查停止：{reason}"),
        Gate::Plan => format!("⚠️ 這個需求在任務審查停止：{reason}"),
        Gate::Build => format!("⚠️ 工具「{name}」在建置時停止：{reason}"),
        Gate::Review | Gate::Verify => format!(
            "⚠️ 工具「{name}」在{}停止（已重修 {} 輪）：{reason}",
            gate.title(),
            job.repair_round.min(super::flow::MAX_REPAIR_ROUNDS)
        ),
    }
}

/// 失敗通知。
pub fn fail_message(reason: &str) -> String {
    format!("⚠️ 工具建置中止：{reason}\n需要的話請重新描述需求。")
}

/// 注入給需求者助理的補件通知。
pub fn info_request_text(job: &Job) -> String {
    let gate = match job.info_resume_status {
        Some(super::model::JobStatus::Aligning) => "目標審查",
        _ => "任務審查",
    };
    format!(
        "（系統通知：你先前請工具工廠做的工具（工作 {id}）在{gate}時需要下面的資訊，工作暫停，等補件回來就繼續：\n{questions}\n\n\
         處理方式：\n\
         - 你能從對話或已知資訊確定答案：用 answer_tool_questions（jobId: \"{id}\"，answers: 依題號順序的答案陣列）交回答案，\
         這一輪只回 `{silent}`，系統不會把這句送給使用者。\n\
         - 需要問使用者：用平常的口吻在回覆裡問（這段回覆會送給使用者，內容只談需求本身）；\
         使用者回答後，再用 answer_tool_questions 交回答案。\n\
         - 不確定的答案一律問使用者。）\n\
         目前的需求：{goal}",
        id = job.id,
        questions = numbered(&job.pending_questions),
        silent = NO_USER_MESSAGE,
        goal = effective_goal(job),
    )
}

/// 沒有助理可問、或助理回合失敗時，直接給需求者的補件訊息。
pub fn info_request_direct(job: &Job) -> String {
    format!(
        "❓ 你要的工具還需要一些資訊才能繼續：\n{}\n請直接回覆我。",
        numbered(&job.pending_questions)
    )
}

/// 注入給需求者助理的「工具已發布」通知。
pub fn publish_text_for_agent(job: &Job, entry: &CatalogEntry) -> String {
    let limits = if entry.limits.is_empty() {
        String::from("（無）")
    } else {
        entry.limits.join("；")
    };
    format!(
        "（系統通知：你先前請工具工廠做的工具（工作 {id}）已完成，發布到共享目錄：\n\
         - 工具：{name}（v{version}）\n\
         - 用途：{purpose}\n\
         - 參數：{params}\n\
         - 驗收時用的參數值（這次任務的條件，供參考）：{instance}\n\
         - 已知限制：{limits}\n\
         工具由「採用」啟動：用 adopt_tool 帶入 toolName、params 與執行頻率（cron 5 欄{local_time}，或 intervalSeconds），\
         系統建立排程並寫入參數。需求原文有寫頻率，就依原文換算；需求原文沒寫頻率，就問使用者要多久跑一次。\
         之後使用者要改條件，用 set_tool_params 帶 scheduleId 與新的 params，排程原地套用。\n\
         請用一兩句話告訴使用者：工具已完成、這次任務的參數值，以及接下來怎麼排程。）\n\
         需求：{goal}",
        id = job.id,
        name = entry.tool_name,
        version = entry.version,
        purpose = entry.purpose,
        params = describe_params(&entry.params),
        instance = json_line(&entry.instance_params),
        goal = effective_goal(job),
        local_time = crate::site_settings::local_time_phrase(),
    )
}

/// 沒有助理時直接給需求者的「工具已發布」通知。
pub fn publish_text_direct(entry: &CatalogEntry) -> String {
    format!(
        "✅ 工具「{name}」（v{version}）已完成並發布：{purpose}\n驗收用的參數值：{instance}\n要排程時，告訴助理多久跑一次，以及要用的參數值。",
        name = entry.tool_name,
        version = entry.version,
        purpose = entry.purpose,
        instance = json_line(&entry.instance_params),
    )
}

/// 注入給需求者助理的「沿用既有工具」通知。
pub fn reuse_text_for_agent(job: &Job, entry: Option<&CatalogEntry>) -> String {
    let Some(reuse) = job.reuse.as_ref() else {
        return String::new();
    };
    let (purpose, params) = entry
        .map(|e| (e.purpose.clone(), describe_params(&e.params)))
        .unwrap_or_default();
    format!(
        "（系統通知：你先前請工具工廠做的工具（工作 {id}），目錄裡已有能完成這類任務的工具，直接沿用：\n\
         - 工具：{name}（v{version}）\n\
         - 用途：{purpose}\n\
         - 參數：{params}\n\
         - 這次任務的參數值：{values}\n\
         工具由「採用」啟動：用 adopt_tool 帶入 toolName「{name}」、上面的參數值與執行頻率（cron 5 欄{local_time}，或 intervalSeconds）。\
         需求原文有寫頻率，就依原文換算；需求原文沒寫頻率，就問使用者要多久跑一次。\
         之後使用者要改條件，用 set_tool_params 帶 scheduleId 與新的 params，排程原地套用。\n\
         請用一兩句話告訴使用者：要用的工具、這次的參數值，以及接下來怎麼排程。）\n\
         需求：{goal}",
        id = job.id,
        name = reuse.tool_name,
        version = reuse.version,
        values = json_line(&reuse.params),
        goal = effective_goal(job),
        local_time = crate::site_settings::local_time_phrase(),
    )
}

/// 沒有助理時直接給需求者的「沿用既有工具」通知。
pub fn reuse_text_direct(job: &Job) -> String {
    match job.reuse.as_ref() {
        Some(reuse) => format!(
            "✅ 目錄裡已有能完成這件任務的工具「{}」（v{}），直接沿用。\n參數值：{}\n要排程時，告訴助理多久跑一次。",
            reuse.tool_name,
            reuse.version,
            json_line(&reuse.params)
        ),
        None => String::new(),
    }
}

/// 處理需求者助理這一輪的回覆：`NO_USER_MESSAGE` → 不投遞；其他回覆 → 投遞；回合失敗 → 投遞 `fallback`。
pub fn deliver_agent_reply(
    state: &AppState,
    job: &Job,
    reply: Result<String, String>,
    fallback: &str,
) {
    match reply {
        Ok(text) if text.trim() == NO_USER_MESSAGE => {
            state.record_system_event(format!(
                "工具工廠工作 {}：助理自行處理，不打擾使用者",
                job.id
            ));
        }
        Ok(text) => notify_requester(state, job, &text),
        Err(reason) => {
            state.record_system_event(format!(
                "工具工廠工作 {}：助理沒有回覆（{reason}），改直接通知需求者",
                job.id
            ));
            notify_requester(state, job, fallback);
        }
    }
}

/// 把通知注入需求者助理的 session，回覆投遞給需求者。找不到 session → 直接投遞 `fallback`。
fn hand_off(state: &Arc<AppState>, job: &Job, text: String, fallback: String) {
    let session = job
        .requester_agent_id
        .as_deref()
        .and_then(|agent_id| crate::schedule_fire::resolve_target_session(state, agent_id));
    let Some(session) = session else {
        notify_requester(state, job, &fallback);
        return;
    };
    let body = serde_json::json!({
        "kind": "message.send",
        "text": text,
        "payload": { "sessionId": session.id, "broadcast": true },
    })
    .to_string();
    let st = Arc::clone(state);
    let job = job.clone();
    std::thread::spawn(move || {
        let result = crate::protocol::execute_protocol_json(Arc::clone(&st), &body);
        let reply = crate::schedule_fire::extract_assistant_reply(&result);
        deliver_agent_reply(&st, &job, reply, &fallback);
    });
}

/// 補件：有助理 → 注入問題；沒有 → 直接投遞問題。
pub fn hand_off_info_request(state: &Arc<AppState>, job: &Job) {
    if job.requester_agent_id.is_some() {
        hand_off(state, job, info_request_text(job), info_request_direct(job));
    } else {
        notify_requester(state, job, &info_request_direct(job));
    }
}

/// 完成通知（發布）。
pub fn hand_off_published(state: &Arc<AppState>, job: &Job, entry: &CatalogEntry) {
    if job.requester_agent_id.is_some() {
        hand_off(
            state,
            job,
            publish_text_for_agent(job, entry),
            publish_text_direct(entry),
        );
    } else {
        notify_requester(state, job, &publish_text_direct(entry));
    }
}

/// 完成通知（沿用）。
pub fn hand_off_reused(state: &Arc<AppState>, job: &Job, entry: Option<&CatalogEntry>) {
    if job.requester_agent_id.is_some() {
        hand_off(
            state,
            job,
            reuse_text_for_agent(job, entry),
            reuse_text_direct(job),
        );
    } else {
        notify_requester(state, job, &reuse_text_direct(job));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::model::JobStatus;
    use crate::factory::testkit;
    use crate::model::DeliverTarget;
    use std::sync::Mutex;

    #[test]
    fn info_request_text_names_job_questions_and_answer_path() {
        let mut job = testkit::job("f2-1-0", JobStatus::AwaitingInfo);
        job.pending_questions = vec![String::from("哪個城市？"), String::from("幾點通知？")];
        job.info_resume_status = Some(JobStatus::Planning);
        let text = info_request_text(&job);
        for needle in [
            "f2-1-0",
            "任務審查",
            "1. 哪個城市？",
            "2. 幾點通知？",
            "answer_tool_questions",
            NO_USER_MESSAGE,
        ] {
            assert!(text.contains(needle), "缺「{needle}」：{text}");
        }
        assert!(!text.contains("factory2."), "{text}");
        assert!(info_request_direct(&job).contains("2. 幾點通知？"));
    }

    #[test]
    fn publish_and_reuse_texts_carry_params_and_adopt_path() {
        let job = testkit::job_with_card("f2-1-0", JobStatus::Published, "city_weather");
        let entry = CatalogEntry {
            tool_name: String::from("city_weather"),
            purpose: String::from("查天氣"),
            keywords: Vec::new(),
            params: testkit::city_spec(),
            limits: Vec::new(),
            endpoints: Vec::new(),
            version: 2,
            author_identity: None,
            source_job_id: job.id.clone(),
            created_at: 1,
            instance_params: testkit::obj(serde_json::json!({"city": "Taichung", "days": 3})),
            output_example: String::new(),
            privacy: Default::default(),
        };
        let text = publish_text_for_agent(&job, &entry);
        for needle in [
            "city_weather（v2）",
            r#"{"city":"Taichung","days":3}"#,
            "adopt_tool",
            "set_tool_params",
            "city（string，必填",
        ] {
            assert!(text.contains(needle), "缺「{needle}」：{text}");
        }
        assert!(!text.contains("factory2."), "{text}");
        assert!(publish_text_direct(&entry).contains(r#""city":"Taichung""#));

        let mut reused = job.clone();
        reused.reuse = Some(super::super::model::ReuseResult {
            tool_name: String::from("city_weather"),
            version: 2,
            params: testkit::obj(serde_json::json!({"city": "Hsinchu", "days": 3})),
        });
        let text = reuse_text_for_agent(&reused, Some(&entry));
        for needle in ["Hsinchu", "adopt_tool", "set_tool_params"] {
            assert!(text.contains(needle), "缺「{needle}」：{text}");
        }
        assert!(!text.contains("factory2."), "{text}");
        assert!(reuse_text_direct(&reused).contains("Hsinchu"));
        assert!(reuse_text_direct(&job).is_empty());
    }

    #[test]
    fn agent_reply_no_user_message_is_not_delivered() {
        let state = AppState::new(crate::config::RuntimeConfig::default());
        let sent: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let clone = Arc::clone(&sent);
        state.set_discord_send_hook(Box::new(move |_channel, content, _att| {
            clone.lock().unwrap().push(content);
            Ok(None)
        }));
        let mut job = testkit::job("f2-1-0", JobStatus::AwaitingInfo);
        job.deliver = Some(DeliverTarget {
            platform: String::from("discord"),
            chat_id: String::from("c1"),
        });
        deliver_agent_reply(
            &state,
            &job,
            Ok(format!("  {NO_USER_MESSAGE}\n")),
            "fallback",
        );
        assert!(sent.lock().unwrap().is_empty());
        deliver_agent_reply(
            &state,
            &job,
            Ok(String::from("請問要查哪個城市？")),
            "fallback",
        );
        deliver_agent_reply(&state, &job, Err(String::from("timeout")), "fallback");
        assert_eq!(
            *sent.lock().unwrap(),
            vec![String::from("請問要查哪個城市？"), String::from("fallback")]
        );
        job.deliver = None;
        deliver_agent_reply(&state, &job, Ok(String::from("x")), "fallback");
        assert_eq!(sent.lock().unwrap().len(), 2);
    }
}

pub mod catalog;
pub mod driver;
pub mod evidence;
pub mod flow;
pub mod gates;
pub mod guidance;
pub mod harness;
pub mod model;
pub mod notify;
pub mod store;
#[cfg(test)]
pub mod testkit;
pub mod verify;

use std::path::Path;

use serde_json::Value;

use crate::model::DeliverTarget;
use crate::state::AppState;
use model::{Job, JobStatus};

pub use catalog::{AdoptInput, adopt, replace, search, set_params};
pub use driver::tick;

/// 建立工作的輸入（身分、session、投遞都由 protocol 層從可信呼叫者推得）。
pub struct RequestInput {
    pub requirement: String,
    pub prior_work: Option<String>,
    pub requester_identity: Option<String>,
    pub requester_session_id: Option<String>,
    pub requester_agent_id: Option<String>,
    pub deliver: Option<DeliverTarget>,
    pub evidence: Option<Value>,
    pub evidence_files: Option<Value>,
}

/// 建立一件工作：擷取對話與佐證 → 落地 `job.json`（狀態 Aligning）。下一個 tick 由驅動接手。
pub fn request(state: &AppState, data_dir: &Path, input: RequestInput) -> Result<Job, String> {
    let captured = evidence::capture(
        state,
        input.requester_agent_id.as_deref(),
        input.requester_session_id.as_deref(),
        input.evidence.as_ref(),
        input.evidence_files.as_ref(),
    );
    let now = store::now_ms();
    let job = Job {
        id: store::new_job_id(now),
        requirement: input.requirement,
        prior_work: input.prior_work,
        requester_identity: input.requester_identity,
        requester_session_id: input.requester_session_id,
        requester_agent_id: input.requester_agent_id,
        deliver: input.deliver,
        conversation: captured.conversation,
        evidence: captured.evidence,
        status: JobStatus::Aligning,
        alignment: None,
        task_card: None,
        guidance_snapshot: Vec::new(),
        tool_name: None,
        base_version: None,
        repair_round: 0,
        last_findings: None,
        pending_questions: Vec::new(),
        info_resume_status: None,
        info_round_count: 0,
        info_rounds: Vec::new(),
        reuse: None,
        published: None,
        created_at: now,
        updated_at: now,
    };
    store::save_job(data_dir, &job).map_err(|err| format!("寫入工作失敗：{err}"))?;
    driver::record_event(state, &job, "created", "工作已建立，進入目標審查");
    Ok(job)
}

/// 呼叫者能不能看／動這件工作：沒有可信呼叫者（owner 路徑）→ 可以；有 → 必須是需求者本人。
pub fn visible_to(job: &Job, caller: Option<&str>) -> bool {
    match caller {
        None => true,
        Some(caller) => {
            job.requester_agent_id.as_deref() == Some(caller)
                || job.requester_identity.as_deref() == Some(caller)
        }
    }
}

/// 讀一件工作（含可見性檢查；看不到與不存在回同一句）。
pub fn status(data_dir: &Path, job_id: &str, caller: Option<&str>) -> Result<Job, String> {
    store::load_job(data_dir, job_id.trim())
        .ok()
        .filter(|job| visible_to(job, caller))
        .ok_or_else(|| String::from("找不到這件工作或不屬於你"))
}

/// 列出呼叫者看得到的工作（新到舊）。
pub fn list(data_dir: &Path, caller: Option<&str>) -> Vec<Job> {
    let mut jobs: Vec<Job> = store::list_jobs(data_dir)
        .into_iter()
        .filter(|job| visible_to(job, caller))
        .collect();
    jobs.reverse();
    jobs
}

/// 交回補件答案：工作回到發問的那一關，下一個 tick 繼續。
pub fn answer(
    state: &AppState,
    data_dir: &Path,
    job_id: &str,
    answers: Vec<String>,
    caller: Option<&str>,
) -> Result<Job, String> {
    let job = status(data_dir, job_id, caller)?;
    let now = store::now_ms();
    let (next, ()) = store::update_job(data_dir, &job.id, |stored| {
        let mut next = flow::apply_answers(stored, answers, now)?;
        next.updated_at = now;
        *stored = next;
        Ok(())
    })?;
    driver::record_event(
        state,
        &next,
        "answered",
        &format!("收到補件，回到{}", status_title(next.status)),
    );
    Ok(next)
}

fn status_title(status: JobStatus) -> &'static str {
    model::gate_for_status(status)
        .map(model::Gate::title)
        .unwrap_or("終態")
}

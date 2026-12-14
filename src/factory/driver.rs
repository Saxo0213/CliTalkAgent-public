use std::path::Path;
use std::sync::Arc;

use super::catalog;
use super::flow::{self, Action, Context, Outcome};
use super::gates::{self, PromptInputs};
use super::guidance;
use super::harness::compose_run_js_with;
use super::model::{CatalogEntry, Gate, Job, JobStatus, PublishedRef, gate_for_status};
use super::notify;
use super::store;
use super::verify::{self, Prepared};
use crate::state::AppState;

pub const GATE_KEY_PREFIX: &str = "factory2-gate:";

pub const STALL_TIMEOUT_MS: i64 = 6 * 60 * 60 * 1000;

pub const AWAITING_INFO_TIMEOUT_MS: i64 = 72 * 60 * 60 * 1000;

fn gate_key(job_id: &str) -> String {
    format!("{GATE_KEY_PREFIX}{job_id}")
}

/// 記一筆工廠事件（kind `factory2.job`）。
pub fn record_event(state: &AppState, job: &Job, phase: &str, detail: &str) {
    let payload = serde_json::json!({
        "jobId": job.id,
        "phase": phase,
        "status": job.status,
        "tool": job.tool_name,
        "detail": detail,
    })
    .to_string();
    state.record_agent_event(
        String::new(),
        String::from("factory2"),
        "factory2.job",
        payload,
    );
}

/// 每 tick 呼叫：先對帳逾時，再撿一件工作啟動。
pub fn tick(state: &Arc<AppState>) {
    let Some(data_dir) = state.config.data_dir.clone() else {
        return;
    };
    reconcile(state, &data_dir, store::now_ms());
    start_one(state, &data_dir);
}

/// 撿一件可推進的工作，開背景執行緒跑它所在的關卡（每 tick 最多一件）。
fn start_one(state: &Arc<AppState>, data_dir: &Path) {
    for job in store::list_jobs(data_dir) {
        let Some(gate) = gate_for_status(job.status) else {
            continue;
        };
        let key = gate_key(&job.id);
        if !state.claim_internal_turn(&key) {
            continue;
        }
        let st = Arc::clone(state);
        let dir = data_dir.to_path_buf();
        std::thread::spawn(move || {
            run_gate(&st, &dir, &job.id, gate);
            st.release_internal_turn(&key);
        });
        return;
    }
}

/// 組提示需要的輸入資料。
fn prompt_inputs(
    state: &AppState,
    data_dir: &Path,
    job: &Job,
    gate: Gate,
    catalog: Vec<CatalogEntry>,
) -> PromptInputs {
    let base_run_js = job.base_version.and_then(|_| {
        let name = job.tool_name.as_deref()?;
        std::fs::read_to_string(store::catalog_run_js(data_dir, name)).ok()
    });
    PromptInputs {
        guidance: if gate == Gate::Plan {
            guidance::read_guidance(state)
        } else {
            String::new()
        },
        guidance_index: Vec::new(),
        run_js: std::fs::read_to_string(store::job_run_js(data_dir, &job.id)).ok(),
        base_run_js,
        verify_record: None,
        catalog,
    }
}

/// EXTEND 驗收要再跑的既有參數。
fn previous_params_for(state: &AppState, data_dir: &Path, job: &Job) -> Vec<super::model::Params> {
    if job.base_version.is_none() {
        return Vec::new();
    }
    job.tool_name
        .as_deref()
        .and_then(|name| store::load_catalog_entry(data_dir, name))
        .map(|base| catalog::previous_params(state, data_dir, &base))
        .unwrap_or_default()
}

/// 跑一件工作的一個關卡：驗收前置 → 組提示 → 注入回合 → 套用結果。
pub fn run_gate(state: &Arc<AppState>, data_dir: &Path, job_id: &str, gate: Gate) {
    let Ok(job) = store::load_job(data_dir, job_id) else {
        return;
    };
    if gate_for_status(job.status) != Some(gate) {
        return;
    }
    let catalog = store::list_catalog(data_dir);
    let mut inputs = prompt_inputs(state, data_dir, &job, gate, catalog);
    if gate == Gate::Plan {
        match guidance::materialize_entries(
            data_dir,
            &job.id,
            guidance::read_guidance_entries(state),
        ) {
            Ok(entries) => inputs.guidance_index = entries,
            Err(err) => {
                apply_outcome(
                    state,
                    data_dir,
                    &job,
                    gate,
                    Outcome::Incomplete(format!("寫入方法條目失敗：{err}")),
                );
                return;
            }
        }
    }
    if gate == Gate::Verify {
        let previous = previous_params_for(state, data_dir, &job);
        match verify::prepare(state, data_dir, &job, &previous) {
            Ok(Prepared::StaticHits(hits)) => {
                apply_outcome(
                    state,
                    data_dir,
                    &job,
                    gate,
                    Outcome::StaticCheckFailed(hits),
                );
                return;
            }
            Ok(Prepared::StateHits { record, hits }) => {
                record_event(state, &job, "dryRun", &dry_run_summary(&record));
                apply_outcome(state, data_dir, &job, gate, Outcome::StateCheckFailed(hits));
                return;
            }
            Ok(Prepared::Record(record)) => {
                record_event(state, &job, "dryRun", &dry_run_summary(&record));
                inputs.verify_record = Some(record);
            }
            Err(reason) => {
                apply_outcome(
                    state,
                    data_dir,
                    &job,
                    gate,
                    Outcome::Incomplete(format!("試跑無法執行：{reason}")),
                );
                return;
            }
        }
    }
    let Some(prompt) = gates::compose_prompt(gate, &job, &inputs) else {
        apply_outcome(
            state,
            data_dir,
            &job,
            gate,
            Outcome::Incomplete(String::from(
                "組不出這一關的提示（任務卡、run.js 或試跑紀錄缺少）",
            )),
        );
        return;
    };
    let target = state.registry.ensure_active_butler_session();
    let label = format!("factory2-{}", gate.label());
    let on_behalf = requester_identity_key(&job)
        .and_then(|key| crate::caller_class::act_on_behalf(&target.id, &key));
    let outcome =
        match crate::internal_turn::inject_internal_turn(state, &target.id, &prompt, &label) {
            Ok(output) => match gate {
                Gate::Align => Outcome::Align(output),
                Gate::Plan => Outcome::Plan(output),
                Gate::Build => Outcome::Build(output),
                Gate::Review => Outcome::Review(output),
                Gate::Verify => Outcome::Verify(output),
            },
            Err(reason) => Outcome::Incomplete(reason),
        };
    drop(on_behalf);
    apply_outcome(state, data_dir, &job, gate, outcome);
}

/// 需求者的平台身分（`{platform}:{id}`）：由工作記錄的需求者 agent id 推得；非需求者發起的工作回 `None`。
fn requester_identity_key(job: &Job) -> Option<String> {
    job.requester_agent_id
        .as_deref()
        .or(job.requester_identity.as_deref())
        .and_then(crate::memory_runtime::identity_key_for_agent)
}

fn dry_run_summary(record: &serde_json::Value) -> String {
    record
        .get("runs")
        .and_then(serde_json::Value::as_array)
        .map(|runs| {
            runs.iter()
                .map(|run| {
                    let outcome = run
                        .get("outcome")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("skipped");
                    format!("第 {} 次：{outcome}", run["run"])
                })
                .collect::<Vec<_>>()
                .join("；")
        })
        .unwrap_or_default()
}

/// 套用一關的結果：推狀態機、做必要的 IO（寫 run.js、發布）、落地、記事件、通知。
///
/// `before` 是開跑時的工作快照；落地前重讀一次，狀態已被別處改掉（例如逾時判死）就丟棄這次結果。
pub fn apply_outcome(
    state: &Arc<AppState>,
    data_dir: &Path,
    before: &Job,
    gate: Gate,
    outcome: Outcome,
) {
    let catalog = store::list_catalog(data_dir);
    let reserved = catalog::reserved_names(state, data_dir);
    let guidance_index = if gate == Gate::Plan {
        guidance::load_entries_snapshot(data_dir, &before.id)
    } else {
        Vec::new()
    };
    let ctx = Context {
        catalog: &catalog,
        reserved_names: &reserved,
        guidance_index: &guidance_index,
    };
    let Ok(current) = store::load_job(data_dir, &before.id) else {
        return;
    };
    if current.status != before.status {
        record_event(
            state,
            &current,
            "staleResult",
            &format!("{} 的結果回來時工作已不在這一關，丟棄", gate.title()),
        );
        return;
    }
    let now = store::now_ms();
    let (mut next, mut action) = flow::advance(&current, outcome, &ctx);
    if let Action::RequestInfo { questions } = &action {
        if next.requester_agent_id.is_none() {
            (next, action) = flow::no_requester_for_info(next, questions);
        }
    }

    let mut published: Option<CatalogEntry> = None;
    match &action {
        Action::DispatchReview { body } => {
            let privacy = next
                .task_card
                .as_ref()
                .map(|card| card.privacy.clone())
                .unwrap_or_default();
            if let Err(err) = store::write_text(
                &store::job_run_js(data_dir, &next.id),
                &compose_run_js_with(body, &privacy),
            ) {
                let reason = format!("寫入 run.js 失敗：{err}");
                next.status = JobStatus::Failed;
                next.last_findings = Some(reason.clone());
                action = Action::Fail { reason };
            }
        }
        Action::Publish => match catalog::publish(data_dir, &next, now) {
            Ok(entry) => {
                next.published = Some(PublishedRef {
                    tool_name: entry.tool_name.clone(),
                    version: entry.version,
                });
                published = Some(entry);
            }
            Err(reason) => {
                let reason = format!("發布失敗：{reason}");
                next.status = JobStatus::Failed;
                next.last_findings = Some(reason.clone());
                action = Action::Fail { reason };
            }
        },
        _ => {}
    }

    next.updated_at = now;
    if let Err(err) = store::save_job(data_dir, &next) {
        state.record_error_event(format!("工具工廠工作 {} 寫檔失敗：{err}", next.id));
        return;
    }

    match action {
        Action::DispatchPlan => record_event(state, &next, "plan", "目標已校正，進入任務審查"),
        Action::Reused => {
            let entry = next
                .reuse
                .as_ref()
                .and_then(|reuse| catalog.iter().find(|e| e.tool_name == reuse.tool_name));
            record_event(state, &next, "reused", "目錄已有同類任務的工具，沿用");
            notify::hand_off_reused(state, &next, entry);
        }
        Action::RequestInfo { questions } => {
            record_event(
                state,
                &next,
                "awaitingInfo",
                &format!("缺資訊，暫停補件（{} 題）", questions.len()),
            );
            notify::hand_off_info_request(state, &next);
        }
        Action::DispatchBuild {
            findings,
            infeasible,
        } => {
            if !infeasible.is_empty() {
                notify::notify_requester(
                    state,
                    &next,
                    &notify::partial_infeasible_message(&infeasible),
                );
            }
            let phase = if findings.is_some() {
                "repair"
            } else {
                "build"
            };
            record_event(state, &next, phase, "進入建置");
        }
        Action::DispatchReview { .. } => {
            record_event(state, &next, "review", "run.js 已寫入，進入安全審查")
        }
        Action::DispatchVerify => {
            record_event(state, &next, "verify", "安全審查通過，進入試跑驗收")
        }
        Action::Publish => {
            if let Some(entry) = published {
                record_event(
                    state,
                    &next,
                    "published",
                    &format!("已發布 {}（v{}）", entry.tool_name, entry.version),
                );
                record_published_update(state, &entry);
                notify::hand_off_published(state, &next, &entry);
            }
        }
        Action::Reject { reason } => {
            record_event(state, &next, "rejected", &reason);
            notify::notify_requester(state, &next, &notify::reject_message(gate, &next, &reason));
        }
        Action::Fail { reason } => {
            record_event(state, &next, "failed", &reason);
            notify::notify_requester(state, &next, &notify::fail_message(&reason));
        }
    }
}

/// 發布成功 → 記一筆全體可見的工具異動（名稱、用途、資料來源）。寫入失敗只記錯誤事件。
fn record_published_update(state: &AppState, entry: &CatalogEntry) {
    let hosts = crate::system_updates::endpoint_hosts(&entry.endpoints);
    let source = if hosts.is_empty() {
        String::new()
    } else {
        format!("（資料來源：{}）", hosts.join("、"))
    };
    let summary = format!(
        "工具 {}@v{} 已發布：{}{source}",
        entry.tool_name,
        entry.version,
        entry.purpose.trim()
    );
    crate::system_updates::record(
        state,
        crate::system_updates::SCOPE_ALL,
        crate::system_updates::Category::Tool,
        &summary,
        &catalog::tool_update_detail(entry),
        crate::system_updates::Source::Auto,
    );
}

/// 逾時對帳：補件超過 72 小時、或停滯超過 [`STALL_TIMEOUT_MS`] 且沒有回合在跑 → 判失敗並通知。
/// 回傳介入的工作數。
pub fn reconcile(state: &AppState, data_dir: &Path, now_ms: i64) -> usize {
    let mut acted = 0;
    for job in store::list_jobs(data_dir) {
        let reason = match job.status {
            JobStatus::AwaitingInfo
                if now_ms.saturating_sub(job.updated_at) > AWAITING_INFO_TIMEOUT_MS =>
            {
                format!(
                    "等補件超過 {} 小時沒有回覆，先停止。還缺：\n{}",
                    AWAITING_INFO_TIMEOUT_MS / 3_600_000,
                    job.pending_questions
                        .iter()
                        .map(|q| format!("・{q}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            }
            status
                if gate_for_status(status).is_some()
                    && now_ms.saturating_sub(job.updated_at) > STALL_TIMEOUT_MS =>
            {
                let key = gate_key(&job.id);
                if !state.claim_internal_turn(&key) {
                    continue;
                }
                state.release_internal_turn(&key);
                format!(
                    "工作停在 {status:?} 超過 {} 小時沒有前進，先停止",
                    STALL_TIMEOUT_MS / 3_600_000
                )
            }
            _ => continue,
        };
        let changed = store::update_job(data_dir, &job.id, |stored| {
            if stored.status != job.status {
                return Err(String::from("狀態已改變"));
            }
            stored.status = JobStatus::Failed;
            stored.last_findings = Some(reason.clone());
            stored.pending_questions = Vec::new();
            stored.updated_at = now_ms;
            Ok(())
        });
        if let Ok((failed, ())) = changed {
            record_event(state, &failed, "timeout", &reason);
            notify::notify_requester(state, &failed, &notify::fail_message(&reason));
            acted += 1;
        }
    }
    acted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::harness::compose_run_js;
    use crate::factory::testkit;
    use crate::model::DeliverTarget;
    use std::sync::Mutex;

    type Sent = Arc<Mutex<Vec<(String, String)>>>;

    fn capture_sends(state: &AppState) -> Sent {
        let sent: Sent = Arc::new(Mutex::new(Vec::new()));
        let clone = Arc::clone(&sent);
        state.set_discord_send_hook(Box::new(move |channel_id, content, _att| {
            clone.lock().unwrap().push((channel_id, content));
            Ok(Some(String::from("msg_1")))
        }));
        sent
    }

    fn deliver() -> Option<DeliverTarget> {
        Some(DeliverTarget {
            platform: String::from("discord"),
            chat_id: String::from("c1"),
        })
    }

    fn step(state: &Arc<AppState>, dir: &Path, id: &str, gate: Gate, outcome: Outcome) -> Job {
        let before = store::load_job(dir, id).expect("load");
        apply_outcome(state, dir, &before, gate, outcome);
        store::load_job(dir, id).expect("load")
    }

    const ALIGNED_NEW: &str = "VERDICT: ALIGNED\n```json\n{\"goal\":\"每天早上告訴我台中三天的天氣\",\"items\":[{\"item\":\"城市\",\"source\":\"user\",\"evidence\":\"台中\"}],\"decision\":{\"type\":\"NEW\",\"reason\":\"目錄沒有天氣工具\"}}\n```";

    #[test]
    fn job_walks_every_gate_to_published_and_notifies_requester() {
        let dir = testkit::temp_dir("driver-walk");
        let state = testkit::state_with(&dir);
        let sent = capture_sends(&state);
        let id = store::new_job_id(1);
        let mut job = testkit::job(&id, JobStatus::Aligning);
        job.deliver = deliver();
        job.requester_identity = Some(String::from("butler_a"));
        store::save_job(&dir, &job).expect("save");

        let j = step(
            &state,
            &dir,
            &id,
            Gate::Align,
            Outcome::Align(ALIGNED_NEW.into()),
        );
        assert_eq!(j.status, JobStatus::Planning, "{:?}", j.last_findings);

        let card = serde_json::to_string(&testkit::card("city_weather")).expect("card");
        let j = step(
            &state,
            &dir,
            &id,
            Gate::Plan,
            Outcome::Plan(format!("VERDICT: PLANNED\n```json\n{card}\n```")),
        );
        assert_eq!(j.status, JobStatus::Building, "{:?}", j.last_findings);
        assert_eq!(j.tool_name.as_deref(), Some("city_weather"));

        let j = step(
            &state,
            &dir,
            &id,
            Gate::Build,
            Outcome::Build(String::from(
                "VERDICT: BUILT\n```js\nemit(params.city);\n```",
            )),
        );
        assert_eq!(j.status, JobStatus::Reviewing, "{:?}", j.last_findings);
        let run_js = std::fs::read_to_string(store::job_run_js(&dir, &id)).expect("run.js");
        assert_eq!(run_js, compose_run_js("emit(params.city);"));

        let j = step(
            &state,
            &dir,
            &id,
            Gate::Review,
            Outcome::Review(String::from("VERDICT: APPROVE\n安全")),
        );
        assert_eq!(j.status, JobStatus::Verifying);

        let j = step(
            &state,
            &dir,
            &id,
            Gate::Verify,
            Outcome::Verify(String::from("VERDICT: PASS\n目標 1：過")),
        );
        assert_eq!(j.status, JobStatus::Published, "{:?}", j.last_findings);
        assert_eq!(
            j.published,
            Some(PublishedRef {
                tool_name: String::from("city_weather"),
                version: 1
            })
        );
        let entry = store::load_catalog_entry(&dir, "city_weather").expect("catalog");
        assert_eq!(entry.author_identity.as_deref(), Some("butler_a"));
        assert_eq!(entry.source_job_id, id);
        assert_eq!(entry.instance_params, testkit::card("x").instance.params);
        assert_eq!(
            std::fs::read_to_string(store::catalog_run_js(&dir, "city_weather")).expect("run.js"),
            run_js
        );

        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "只有完成通知：{sent:?}");
        assert_eq!(sent[0].0, "c1");
        assert!(sent[0].1.contains("city_weather"), "{}", sent[0].1);
        assert!(
            sent[0].1.contains("Taichung"),
            "完成通知帶這次的參數值：{}",
            sent[0].1
        );
        assert!(state.agent_events_json().contains("factory2.job"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cited_guidance_snapshot_survives_a_mid_job_edit_of_the_record() {
        let dir = testkit::temp_dir("driver-guidance");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(12);
        let mut job = testkit::job(&id, JobStatus::Planning);
        job.alignment = testkit::job_with_card(&id, JobStatus::Planning, "x").alignment;
        store::save_job(&dir, &job).expect("save");
        let entries =
            guidance::materialize_entries(&dir, &id, guidance::read_guidance_entries(&state))
                .expect("materialize");
        assert!(
            entries
                .iter()
                .any(|e| e.name == guidance::OUTBOUND_PRIVACY_ENTRY_NAME)
        );

        let mut ghost = testkit::card("city_weather");
        ghost.guidance_used = vec![String::from("factory-guidance-ghost")];
        let ghost = serde_json::to_string(&ghost).expect("card");
        let rejected = step(
            &state,
            &dir,
            &id,
            Gate::Plan,
            Outcome::Plan(format!("VERDICT: PLANNED\n```json\n{ghost}\n```")),
        );
        assert_eq!(rejected.status, JobStatus::Rejected);
        assert!(
            rejected
                .last_findings
                .unwrap_or_default()
                .contains("factory-guidance-ghost")
        );

        store::save_job(&dir, &job).expect("save");
        let mut cited = testkit::card("city_weather");
        cited.guidance_used = vec![String::from(guidance::OUTBOUND_PRIVACY_ENTRY_NAME)];
        let cited = serde_json::to_string(&cited).expect("card");
        let building = step(
            &state,
            &dir,
            &id,
            Gate::Plan,
            Outcome::Plan(format!("VERDICT: PLANNED\n```json\n{cited}\n```")),
        );
        assert_eq!(
            building.status,
            JobStatus::Building,
            "{:?}",
            building.last_findings
        );
        assert_eq!(building.guidance_snapshot.len(), 1);
        assert_eq!(
            building.guidance_snapshot[0].content,
            guidance::OUTBOUND_PRIVACY_GUIDANCE
        );

        state.registry.upsert_imported_skill(
            String::from(guidance::OUTBOUND_PRIVACY_ENTRY_NAME),
            String::from("改過"),
            String::from("guidance"),
            String::from("EDITED_MID_JOB"),
            None,
            crate::model::SkillOrigin::User,
        );
        let reloaded = store::load_job(&dir, &id).expect("load");
        let inputs = prompt_inputs(&state, &dir, &reloaded, Gate::Build, Vec::new());
        let build = gates::compose_prompt(Gate::Build, &reloaded, &inputs).expect("build");
        assert!(build.contains("方法條目：對外隱私"));
        assert!(!build.contains("EDITED_MID_JOB"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reuse_ends_job_and_tells_requester_the_tool_and_params() {
        let dir = testkit::temp_dir("driver-reuse");
        let state = testkit::state_with(&dir);
        let sent = capture_sends(&state);
        let mut published = testkit::job_with_card("f2-0-0", JobStatus::Verifying, "city_weather");
        store::write_text(
            &store::job_run_js(&dir, &published.id),
            &compose_run_js("emit(1);"),
        )
        .expect("run.js");
        published.requester_identity = Some(String::from("butler_b"));
        catalog::publish(&dir, &published, 5).expect("publish");

        let id = store::new_job_id(2);
        let mut job = testkit::job(&id, JobStatus::Aligning);
        job.deliver = deliver();
        store::save_job(&dir, &job).expect("save");
        let output = "VERDICT: ALIGNED\n```json\n{\"goal\":\"新竹天氣\",\"items\":[{\"item\":\"城市\",\"source\":\"user\"}],\"decision\":{\"type\":\"REUSE\",\"toolName\":\"city_weather\",\"params\":{\"city\":\"Hsinchu\"}}}\n```";
        let j = step(
            &state,
            &dir,
            &id,
            Gate::Align,
            Outcome::Align(output.into()),
        );
        assert_eq!(j.status, JobStatus::Reused, "{:?}", j.last_findings);
        let reuse = j.reuse.expect("reuse");
        assert_eq!(reuse.tool_name, "city_weather");
        assert_eq!(reuse.params["days"], 3, "沿用時補上預設值");
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains("city_weather") && sent[0].1.contains("Hsinchu"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn needs_info_without_requester_agent_fails_and_lists_questions() {
        let dir = testkit::temp_dir("driver-noagent");
        let state = testkit::state_with(&dir);
        let sent = capture_sends(&state);
        let id = store::new_job_id(3);
        let mut job = testkit::job(&id, JobStatus::Aligning);
        job.deliver = deliver();
        store::save_job(&dir, &job).expect("save");
        let output = "VERDICT: NEEDS_INFO\n```json\n{\"questions\":[\"要查哪個城市？因為預報依城市而定\"]}\n```";
        let j = step(
            &state,
            &dir,
            &id,
            Gate::Align,
            Outcome::Align(output.into()),
        );
        assert_eq!(j.status, JobStatus::Failed);
        assert!(j.pending_questions.is_empty());
        assert!(j.last_findings.unwrap_or_default().contains("要查哪個城市"));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].1.contains("要查哪個城市"), "{}", sent[0].1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_result_is_discarded() {
        let dir = testkit::temp_dir("driver-stale");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(4);
        let before = testkit::job(&id, JobStatus::Aligning);
        let mut moved = before.clone();
        moved.status = JobStatus::Failed;
        store::save_job(&dir, &moved).expect("save");
        apply_outcome(
            &state,
            &dir,
            &before,
            Gate::Align,
            Outcome::Align(ALIGNED_NEW.into()),
        );
        assert_eq!(store::load_job(&dir, &id).expect("load"), moved);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn static_hits_send_job_back_to_building_with_findings() {
        let dir = testkit::temp_dir("driver-static");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(5);
        let job = testkit::job_with_card(&id, JobStatus::Verifying, "city_weather");
        store::save_job(&dir, &job).expect("save");
        store::write_text(
            &store::job_run_js(&dir, &id),
            &compose_run_js("emit('Taichung');"),
        )
        .expect("run.js");
        run_gate(&state, &dir, &id, Gate::Verify);
        let j = store::load_job(&dir, &id).expect("load");
        assert_eq!(j.status, JobStatus::Building);
        assert_eq!(j.repair_round, 1);
        assert!(
            j.last_findings
                .unwrap_or_default()
                .contains("「Taichung」（參數 city）")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn state_privacy_hits_send_job_back_to_building_without_verdict_turn() {
        if !testkit::sandbox_node_available() {
            eprintln!("skip: 需要 Node >= 24 的權限模型");
            return;
        }
        let dir = testkit::temp_dir("driver-state-privacy");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(11);
        let job = testkit::job_with_card(&id, JobStatus::Verifying, "city_weather");
        store::save_job(&dir, &job).expect("save");
        let body = "fs.writeFileSync(path.join(process.env.SCHEDULE_STATE_DIR, '__identity_x.json'), '{}');\n\
                    emit('ok ' + params.city);";
        store::write_text(&store::job_run_js(&dir, &id), &compose_run_js(body)).expect("run.js");
        run_gate(&state, &dir, &id, Gate::Verify);
        let j = store::load_job(&dir, &id).expect("load");
        assert_eq!(j.status, JobStatus::Building);
        assert_eq!(j.repair_round, 1);
        let findings = j.last_findings.unwrap_or_default();
        assert!(findings.contains("試跑後"), "{findings}");
        assert!(findings.contains("__identity_x.json"), "{findings}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reconcile_fails_expired_info_wait_and_stalled_jobs_only() {
        let dir = testkit::temp_dir("driver-reconcile");
        let state = testkit::state_with(&dir);
        let sent = capture_sends(&state);
        let now = 1_000 * 60 * 60 * 1000;

        let mut waiting = testkit::job(&store::new_job_id(6), JobStatus::AwaitingInfo);
        waiting.pending_questions = vec![String::from("哪個城市？")];
        waiting.info_resume_status = Some(JobStatus::Aligning);
        waiting.updated_at = now - AWAITING_INFO_TIMEOUT_MS - 1;
        waiting.deliver = deliver();
        let mut fresh_wait = testkit::job(&store::new_job_id(7), JobStatus::AwaitingInfo);
        fresh_wait.updated_at = now - AWAITING_INFO_TIMEOUT_MS + 60_000;
        let mut stalled = testkit::job(&store::new_job_id(8), JobStatus::Building);
        stalled.updated_at = now - STALL_TIMEOUT_MS - 1;
        let mut busy = testkit::job(&store::new_job_id(9), JobStatus::Reviewing);
        busy.updated_at = now - STALL_TIMEOUT_MS - 1;
        let mut done = testkit::job(&store::new_job_id(10), JobStatus::Published);
        done.updated_at = 0;
        for job in [&waiting, &fresh_wait, &stalled, &busy, &done] {
            store::save_job(&dir, job).expect("save");
        }
        assert!(state.claim_internal_turn(&gate_key(&busy.id)));

        assert_eq!(reconcile(&state, &dir, now), 2);
        let status = |id: &str| store::load_job(&dir, id).expect("load").status;
        assert_eq!(status(&waiting.id), JobStatus::Failed);
        assert!(
            store::load_job(&dir, &waiting.id)
                .unwrap()
                .pending_questions
                .is_empty()
        );
        assert_eq!(status(&fresh_wait.id), JobStatus::AwaitingInfo);
        assert_eq!(status(&stalled.id), JobStatus::Failed);
        assert_eq!(status(&busy.id), JobStatus::Reviewing);
        assert_eq!(status(&done.id), JobStatus::Published);
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1, "只有設了投遞目標的那件會通知");
        assert!(sent[0].1.contains("哪個城市"), "{}", sent[0].1);
        state.release_internal_turn(&gate_key(&busy.id));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

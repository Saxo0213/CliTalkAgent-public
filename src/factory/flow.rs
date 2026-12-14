use super::catalog::{validate_params, validate_spec};
use super::gates::{
    AlignOutcome, BuildOutcome, PlanOutcome, Verdict, feasibility_lines, parse_alignment,
    parse_build, parse_plan, parse_review, parse_verify, reason_after_verdict,
};
use super::model::{
    CatalogEntry, Decision, Feasibility, GuidanceEntry, InfoRound, Job, JobStatus,
    PRIVACY_INCOGNITO, PRIVACY_MAX_AGE_DAYS, PRIVACY_ROTATING, ParamSpec, Privacy, ReuseResult,
    TaskCard,
};
use super::store::sanitize_tool_name;

pub const MAX_REPAIR_ROUNDS: u32 = 3;

pub const MAX_INFO_ROUNDS: u32 = 2;

/// 一關結束後交給 [`advance`] 的結果。
#[derive(Clone, Debug)]
pub enum Outcome {
    Align(String),
    Plan(String),
    Build(String),
    Review(String),
    StaticCheckFailed(StaticHits),
    StateCheckFailed(Vec<String>),
    Verify(String),
    Incomplete(String),
}

/// 呼叫端要執行的動作。
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    DispatchPlan,
    Reused,
    RequestInfo {
        questions: Vec<String>,
    },
    DispatchBuild {
        findings: Option<String>,
        infeasible: Vec<Feasibility>,
    },
    DispatchReview {
        body: String,
    },
    DispatchVerify,
    Publish,
    Reject {
        reason: String,
    },
    Fail {
        reason: String,
    },
}

/// 驗收前置靜態檢查的命中項。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticHits {
    pub params: Vec<String>,
    pub identifiers: Vec<String>,
}

impl StaticHits {
    pub fn is_empty(&self) -> bool {
        self.params.is_empty() && self.identifiers.is_empty()
    }
}

fn bullet_list(items: &[String]) -> String {
    items
        .iter()
        .map(|item| format!("・{item}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 靜態檢查命中的重修理由。
fn static_findings(hits: &StaticHits) -> String {
    let mut parts = Vec::new();
    if !hits.params.is_empty() {
        parts.push(format!(
            "靜態檢查：程式本體出現了這次任務的參數值，這些條件要改成從 params 讀取：\n{}",
            bullet_list(&hits.params)
        ));
    }
    if !hits.identifiers.is_empty() {
        parts.push(format!(
            "隱私檢查：程式本體含有任務審查兩次無痕造訪之間會變動的訪客識別值。\
             這些值在每次執行時向來源重新取得，只留在本次執行的記憶體：\n{}",
            bullet_list(&hits.identifiers)
        ));
    }
    parts.join("\n\n")
}

/// 狀態機需要的外部資料（由呼叫端讀好）。
pub struct Context<'a> {
    pub catalog: &'a [CatalogEntry],
    pub reserved_names: &'a [String],
    pub guidance_index: &'a [GuidanceEntry],
}

fn reject(mut next: Job, reason: String) -> (Job, Action) {
    next.status = JobStatus::Rejected;
    next.last_findings = Some(reason.clone());
    (next, Action::Reject { reason })
}

fn fail(mut next: Job, reason: String) -> (Job, Action) {
    next.status = JobStatus::Failed;
    next.last_findings = Some(reason.clone());
    (next, Action::Fail { reason })
}

/// 退回 Building 重修；超過上限 → 退件。
fn repair(mut next: Job, findings: String) -> (Job, Action) {
    next.repair_round = next.repair_round.saturating_add(1);
    next.last_findings = Some(findings.clone());
    if next.repair_round <= MAX_REPAIR_ROUNDS {
        next.status = JobStatus::Building;
        (
            next,
            Action::DispatchBuild {
                findings: Some(findings),
                infeasible: Vec::new(),
            },
        )
    } else {
        next.status = JobStatus::Rejected;
        (next, Action::Reject { reason: findings })
    }
}

/// 缺資訊：補件輪數 +1；超過上限 → 退件；否則 → AwaitingInfo。
fn ask_for_info(mut next: Job, questions: Vec<String>) -> (Job, Action) {
    let asked_by = next.status;
    next.info_round_count = next.info_round_count.saturating_add(1);
    if next.info_round_count > MAX_INFO_ROUNDS {
        let reason = format!(
            "已經補件 {MAX_INFO_ROUNDS} 輪，先停止。最後還缺：\n{}",
            questions
                .iter()
                .map(|q| format!("・{q}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        next.pending_questions = Vec::new();
        next.info_resume_status = None;
        return reject(next, reason);
    }
    next.status = JobStatus::AwaitingInfo;
    next.info_resume_status = Some(asked_by);
    next.pending_questions = questions.clone();
    (next, Action::RequestInfo { questions })
}

/// 在 `taken` 之外取一個不衝突的名稱（`name`、`name_2`、`name_3`…，長度維持 40 內）。
pub fn unique_tool_name(name: &str, taken: &[String]) -> String {
    if !taken.iter().any(|t| t == name) {
        return name.to_string();
    }
    (2..)
        .map(|n| {
            let suffix = format!("_{n}");
            let head: String = name.chars().take(40 - suffix.len()).collect();
            format!("{head}{suffix}")
        })
        .find(|candidate| !taken.iter().any(|t| t == candidate))
        .unwrap_or_else(|| name.to_string())
}

/// EXTEND 相容檢查：保留舊參數（同型別、舊選填維持選填）；新參數一律選填並帶預設值。
pub fn extend_compat_errors(base: &[ParamSpec], next: &[ParamSpec]) -> Vec<String> {
    let mut errors = Vec::new();
    for old in base {
        match next.iter().find(|p| p.name == old.name) {
            None => errors.push(format!("保留舊參數「{}」", old.name)),
            Some(new) if new.kind != old.kind => errors.push(format!(
                "舊參數「{}」的型別維持 {}",
                old.name,
                old.kind.as_str()
            )),
            Some(new) if new.required && !old.required => {
                errors.push(format!("舊參數「{}」維持選填", old.name))
            }
            Some(_) => {}
        }
    }
    for new in next {
        if base.iter().any(|old| old.name == new.name) {
            continue;
        }
        if new.required || new.default.as_ref().is_none_or(|v| v.is_null()) {
            errors.push(format!("新參數「{}」要是選填並帶預設值", new.name));
        }
    }
    errors
}

const INCOGNITO_DEFAULT_REASON: &str = "每次執行都是全新的無痕訪客";

pub const PRIVACY_LIMIT_PREFIX: &str = "隱私等級";

/// 身分名稱：`[A-Za-z0-9_-]`，1–40 字。
fn valid_identity_name(name: &str) -> bool {
    (1..=40).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// 驗證並整理任務卡的隱私設定：等級 0 或 1；等級 1 要有身分名稱與 1–30 天；等級 0 清掉身分欄位。
/// 觀察到的識別值去頭尾空白、去空、去重。回傳錯誤清單（空＝合格）。
pub fn check_privacy(privacy: &mut Privacy) -> Vec<String> {
    let mut errors = Vec::new();
    privacy.reason = privacy.reason.trim().to_string();
    let mut observed: Vec<String> = Vec::new();
    for value in &privacy.observed_identifiers {
        let value = value.trim().to_string();
        if !value.is_empty() && !observed.contains(&value) {
            observed.push(value);
        }
    }
    privacy.observed_identifiers = observed;
    match privacy.level {
        PRIVACY_INCOGNITO => {
            privacy.identity_name = None;
            privacy.max_age_days = None;
            if privacy.reason.is_empty() {
                privacy.reason = String::from(INCOGNITO_DEFAULT_REASON);
            }
        }
        PRIVACY_ROTATING => {
            let name = privacy
                .identity_name
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_string();
            if valid_identity_name(&name) {
                privacy.identity_name = Some(name);
            } else {
                errors.push(String::from(
                    "privacy.level 1 要寫 identityName（英數、底線、連字號，40 字內）",
                ));
            }
            if !privacy
                .max_age_days
                .is_some_and(|days| (1..=PRIVACY_MAX_AGE_DAYS).contains(&days))
            {
                errors.push(format!(
                    "privacy.level 1 要寫 maxAgeDays（1–{PRIVACY_MAX_AGE_DAYS} 天）"
                ));
            }
            if privacy.reason.is_empty() {
                errors.push(String::from(
                    "privacy.level 1 要在 reason 寫明來源為什麼需要跨次同一位訪客",
                ));
            }
        }
        _ => errors.push(String::from("privacy.level 是 0（無痕）或 1（輪換身分）")),
    }
    errors
}

/// 驗證並整理任務卡的 `guidanceUsed`：名稱去頭尾空白、去空、去重；每個名稱都要在任務審查時的
/// 方法條目索引裡。回傳錯誤清單（空＝合格）。
pub fn check_guidance_used(used: &mut Vec<String>, index: &[GuidanceEntry]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in used.iter() {
        let name = name.trim().to_string();
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    *used = names;
    let unknown: Vec<&str> = used
        .iter()
        .filter(|name| !index.iter().any(|entry| &entry.name == *name))
        .map(String::as_str)
        .collect();
    if unknown.is_empty() {
        return Vec::new();
    }
    let known = if index.is_empty() {
        String::from("索引是空的，guidanceUsed 寫空陣列")
    } else {
        format!(
            "可引用的名稱：{}",
            index
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>()
                .join("、")
        )
    };
    vec![format!(
        "guidanceUsed 只寫任務審查時方法條目索引裡的名稱（{known}）；「{}」不在索引裡",
        unknown.join("」、「")
    )]
}

/// 引用條目的快照：依索引順序取出 `guidanceUsed` 引用的條目。
pub fn cited_guidance(used: &[String], index: &[GuidanceEntry]) -> Vec<GuidanceEntry> {
    index
        .iter()
        .filter(|entry| used.contains(&entry.name))
        .cloned()
        .collect()
}

/// 隱私等級在 `program.limits` 的標準寫法。
pub fn privacy_limit_line(privacy: &Privacy) -> String {
    match privacy.level {
        PRIVACY_ROTATING => format!(
            "{PRIVACY_LIMIT_PREFIX} 1（輪換身分「{}」，每 {} 天換新）：{}",
            privacy.identity_name.as_deref().unwrap_or_default(),
            privacy.max_age_days.unwrap_or_default(),
            privacy.reason
        ),
        _ => format!("{PRIVACY_LIMIT_PREFIX} 0（無痕）：{}", privacy.reason),
    }
}

/// 任務卡驗證的結果。
#[derive(Debug, PartialEq)]
pub enum CardCheck {
    Valid(Box<TaskCard>, String),
    Infeasible(String),
    Invalid(String),
}

/// 驗證任務卡：可判定的驗收目標、用途、參數規格、instance 與 exampleParams 都符合規格且兩組不同、
/// EXTEND 相容；決定工具名稱。
pub fn check_card(job: &Job, mut card: TaskCard, ctx: &Context) -> CardCheck {
    if !card.feasibility.is_empty() && card.feasibility.iter().all(|item| !item.feasible) {
        return CardCheck::Infeasible(format!(
            "目標的每一項都做不到：\n{}",
            feasibility_lines(&card.feasibility)
        ));
    }
    let mut errors: Vec<String> = Vec::new();
    if card.acceptance.is_empty() {
        errors.push(String::from("acceptance 至少要有一條驗收目標"));
    }
    if let Some(index) = card.acceptance.iter().position(|item| {
        item.target.trim().is_empty() || item.check.trim().is_empty() || item.pass.trim().is_empty()
    }) {
        errors.push(format!(
            "驗收目標第 {} 條要寫齊 target、check、pass",
            index + 1
        ));
    }
    if card.program.purpose.trim().is_empty() {
        errors.push(String::from("program.purpose 要寫一句話的用途"));
    }
    errors.extend(validate_spec(&card.program.params));
    errors.extend(check_privacy(&mut card.privacy));
    errors.extend(check_guidance_used(
        &mut card.guidance_used,
        ctx.guidance_index,
    ));

    let extend_base = match job.alignment.as_ref().map(|a| &a.decision) {
        Some(Decision::Extend { tool_name, .. }) => {
            match ctx.catalog.iter().find(|e| &e.tool_name == tool_name) {
                Some(base) => Some(base),
                None => {
                    return CardCheck::Invalid(format!("要升級的工具「{tool_name}」不在目錄裡"));
                }
            }
        }
        _ => None,
    };
    let tool_name = match extend_base {
        Some(base) => {
            errors.extend(extend_compat_errors(&base.params, &card.program.params));
            base.tool_name.clone()
        }
        None => match sanitize_tool_name(&card.program.name) {
            Some(name) => {
                let taken: Vec<String> = ctx
                    .catalog
                    .iter()
                    .map(|e| e.tool_name.clone())
                    .chain(ctx.reserved_names.iter().cloned())
                    .collect();
                unique_tool_name(&name, &taken)
            }
            None => {
                errors.push(String::from(
                    "program.name 要是小寫英數與底線、40 字以內的工具名稱",
                ));
                String::new()
            }
        },
    };
    if !errors.is_empty() {
        return CardCheck::Invalid(errors.join("；"));
    }

    let instance = match validate_params(&card.program.params, &card.instance.params) {
        Ok(filled) => filled,
        Err(errs) => return CardCheck::Invalid(format!("instance.params：{}", errs.join("；"))),
    };
    let example = match validate_params(&card.program.params, &card.example_params) {
        Ok(filled) => filled,
        Err(errs) => return CardCheck::Invalid(format!("exampleParams：{}", errs.join("；"))),
    };
    if example == instance {
        return CardCheck::Invalid(String::from(
            "exampleParams 要是另一組與 instance 不同的參數值",
        ));
    }
    card.program.name = tool_name.clone();
    card.program
        .limits
        .retain(|line| !line.trim_start().starts_with(PRIVACY_LIMIT_PREFIX));
    card.program.limits.push(privacy_limit_line(&card.privacy));
    card.instance.params = instance;
    card.example_params = example;
    CardCheck::Valid(Box::new(card), tool_name)
}

/// 狀態機核心。
pub fn advance(job: &Job, outcome: Outcome, ctx: &Context) -> (Job, Action) {
    let next = job.clone();
    match (job.status, outcome) {
        (_, Outcome::Incomplete(reason)) => fail(next, format!("這一關沒有完成：{reason}")),

        (JobStatus::Aligning, Outcome::Align(output)) => match parse_alignment(&output) {
            AlignOutcome::Aligned(alignment) => align(next, alignment, ctx),
            AlignOutcome::Unclear(reason) => reject(next, reason),
            AlignOutcome::NeedsInfo(questions) => ask_for_info(next, questions),
            AlignOutcome::Invalid(why) => reject(next, format!("目標審查的結果不合格：{why}")),
        },

        (JobStatus::Planning, Outcome::Plan(output)) => match parse_plan(&output) {
            PlanOutcome::Planned(card) => match check_card(job, *card, ctx) {
                CardCheck::Valid(card, tool_name) => {
                    let mut next = next;
                    let infeasible: Vec<Feasibility> = card
                        .feasibility
                        .iter()
                        .filter(|item| !item.feasible)
                        .cloned()
                        .collect();
                    next.guidance_snapshot =
                        cited_guidance(&card.guidance_used, ctx.guidance_index);
                    next.task_card = Some(*card);
                    next.tool_name = Some(tool_name);
                    next.status = JobStatus::Building;
                    (
                        next,
                        Action::DispatchBuild {
                            findings: None,
                            infeasible,
                        },
                    )
                }
                CardCheck::Infeasible(reason) => reject(next, reason),
                CardCheck::Invalid(why) => reject(next, format!("任務卡不合格：{why}")),
            },
            PlanOutcome::Infeasible(reason) => reject(next, reason),
            PlanOutcome::NeedsInfo(questions) => ask_for_info(next, questions),
            PlanOutcome::Invalid(why) => reject(next, format!("任務審查的結果不合格：{why}")),
        },

        (JobStatus::Building, Outcome::Build(output)) => match parse_build(&output) {
            BuildOutcome::Built(body) => {
                let mut next = next;
                next.status = JobStatus::Reviewing;
                (next, Action::DispatchReview { body })
            }
            BuildOutcome::CannotBuild(reason) => reject(next, reason),
            BuildOutcome::Invalid(why) => fail(next, format!("建置沒有產出可用的程式：{why}")),
        },

        (JobStatus::Reviewing, Outcome::Review(output)) => match parse_review(&output) {
            Verdict::Pass => {
                let mut next = next;
                next.status = JobStatus::Verifying;
                (next, Action::DispatchVerify)
            }
            Verdict::Fail => repair(
                next,
                format!(
                    "安全審查退件：\n{}",
                    reason_after_verdict(&output, "安全審查判定不安全")
                ),
            ),
            Verdict::ParseFailure => reject(
                next,
                String::from("安全審查的裁決無法解析（第一行要是 VERDICT: APPROVE|REJECT）"),
            ),
        },

        (JobStatus::Verifying, Outcome::StaticCheckFailed(hits)) => {
            repair(next, static_findings(&hits))
        }

        (JobStatus::Verifying, Outcome::StateCheckFailed(hits)) => repair(
            next,
            format!(
                "隱私檢查（試跑後）：每次執行都是全新的訪客；state 只存任務結果，cookie 與身分值留在本次執行的記憶體，\
                 跨次身分只經 rotatingIdentity 保存。以下項目要修正：\n{}",
                bullet_list(&hits)
            ),
        ),

        (JobStatus::Verifying, Outcome::Verify(output)) => match parse_verify(&output) {
            Verdict::Pass => {
                let mut next = next;
                next.status = JobStatus::Published;
                (next, Action::Publish)
            }
            Verdict::Fail => repair(
                next,
                format!(
                    "試跑驗收不過（逐條結果）：\n{}",
                    reason_after_verdict(&output, "試跑驗收判定不過")
                ),
            ),
            Verdict::ParseFailure => reject(
                next,
                String::from("試跑驗收的裁決無法解析（第一行要是 VERDICT: PASS|FAIL）"),
            ),
        },

        (status, _) => fail(next, format!("非預期的狀態轉換（status={status:?}）")),
    }
}

/// 目標審查通過後依沿用判斷分流。
fn align(mut next: Job, alignment: super::model::Alignment, ctx: &Context) -> (Job, Action) {
    match &alignment.decision {
        Decision::Reuse { tool_name, params } => {
            let Some(entry) = ctx.catalog.iter().find(|e| &e.tool_name == tool_name) else {
                return reject(next, format!("目標審查選了目錄裡沒有的工具「{tool_name}」"));
            };
            let filled = match validate_params(&entry.params, params) {
                Ok(filled) => filled,
                Err(errors) => {
                    return reject(
                        next,
                        format!(
                            "目標審查判定沿用「{tool_name}」，但參數不符：{}",
                            errors.join("；")
                        ),
                    );
                }
            };
            next.reuse = Some(ReuseResult {
                tool_name: entry.tool_name.clone(),
                version: entry.version,
                params: filled,
            });
            next.tool_name = Some(entry.tool_name.clone());
            next.alignment = Some(alignment);
            next.status = JobStatus::Reused;
            (next, Action::Reused)
        }
        Decision::Extend { tool_name, .. } => {
            let Some(entry) = ctx.catalog.iter().find(|e| &e.tool_name == tool_name) else {
                return reject(
                    next,
                    format!("目標審查要升級的工具「{tool_name}」不在目錄裡"),
                );
            };
            next.tool_name = Some(entry.tool_name.clone());
            next.base_version = Some(entry.version);
            next.alignment = Some(alignment);
            next.status = JobStatus::Planning;
            (next, Action::DispatchPlan)
        }
        Decision::New { .. } => {
            next.alignment = Some(alignment);
            next.status = JobStatus::Planning;
            (next, Action::DispatchPlan)
        }
    }
}

/// 套用一次補件回答：只接受 AwaitingInfo；答案不可全空；問答附進記錄，狀態回到發問的那一關。
pub fn apply_answers(job: &Job, answers: Vec<String>, now_ms: i64) -> Result<Job, String> {
    if job.status != JobStatus::AwaitingInfo {
        return Err(format!("這件工作目前不在等補件（狀態：{:?}）", job.status));
    }
    let resume = match job.info_resume_status {
        Some(status @ (JobStatus::Aligning | JobStatus::Planning)) => status,
        _ => return Err(String::from("這件工作沒有記錄發問的關卡，無法接續")),
    };
    let answers: Vec<String> = answers.into_iter().map(|a| a.trim().to_string()).collect();
    if answers.iter().all(String::is_empty) {
        return Err(String::from("answers 要有內容（依題號順序的答案陣列）"));
    }
    let mut next = job.clone();
    next.info_rounds.push(InfoRound {
        asked_by: resume,
        questions: job.pending_questions.clone(),
        answers,
        answered_at: now_ms,
    });
    next.pending_questions = Vec::new();
    next.info_resume_status = None;
    next.status = resume;
    Ok(next)
}

/// 缺資訊卻沒有可以詢問的助理 → 直接判失敗，理由列出缺的資訊。
pub fn no_requester_for_info(mut next: Job, questions: &[String]) -> (Job, Action) {
    let reason = format!(
        "需要補充資訊，這件工作沒有可以詢問的助理。補齊以下資訊後重新提出：\n{}",
        questions
            .iter()
            .enumerate()
            .map(|(i, q)| format!("{}. {}", i + 1, q.trim()))
            .collect::<Vec<_>>()
            .join("\n")
    );
    next.pending_questions = Vec::new();
    next.info_resume_status = None;
    fail(next, reason)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::model::{Acceptance, Alignment, Instance, ParamType, ToolSpec};
    use serde_json::json;

    fn job(status: JobStatus) -> Job {
        Job {
            id: String::from("f2-1-0"),
            requirement: String::from("盯機票"),
            prior_work: None,
            requester_identity: None,
            requester_session_id: None,
            requester_agent_id: None,
            deliver: None,
            conversation: None,
            evidence: Default::default(),
            status,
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
            created_at: 1,
            updated_at: 1,
        }
    }

    fn spec(name: &str, required: bool, default: Option<serde_json::Value>) -> ParamSpec {
        ParamSpec {
            name: name.to_string(),
            kind: ParamType::String,
            required,
            default,
            description: String::from("說明"),
            example: None,
        }
    }

    fn entry(name: &str) -> CatalogEntry {
        CatalogEntry {
            tool_name: name.to_string(),
            purpose: String::from("盯票價"),
            keywords: Vec::new(),
            params: vec![spec("origin", true, None)],
            limits: Vec::new(),
            endpoints: Vec::new(),
            version: 3,
            author_identity: None,
            source_job_id: String::from("f2-0-0"),
            created_at: 1,
            instance_params: Default::default(),
            output_example: String::new(),
            privacy: Privacy::default(),
        }
    }

    fn card(name: &str, instance: serde_json::Value, example: serde_json::Value) -> TaskCard {
        TaskCard {
            goal: String::from("盯 XAA 票價"),
            program: ToolSpec {
                name: name.to_string(),
                purpose: String::from("盯指定航線票價"),
                keywords: Vec::new(),
                params: vec![
                    spec("origin", true, None),
                    spec("currency", false, Some(json!("TWD"))),
                ],
                limits: Vec::new(),
                endpoints: Vec::new(),
            },
            instance: Instance {
                params: instance.as_object().cloned().unwrap_or_default(),
            },
            example_params: example.as_object().cloned().unwrap_or_default(),
            sources: Vec::new(),
            feasibility: vec![Feasibility {
                item: String::from("查票價"),
                feasible: true,
                reason: String::from("來源公開"),
            }],
            output_example: String::from("XAA→XBB 1234"),
            acceptance: vec![Acceptance {
                target: String::from("輸出票價"),
                check: String::from("看 stdout"),
                pass: String::from("含數字"),
            }],
            privacy: Privacy::default(),
            guidance_used: Vec::new(),
        }
    }

    fn aligned(decision: &str) -> String {
        format!(
            "VERDICT: ALIGNED\n```json\n{{\"goal\":\"盯 XAA\",\"items\":[{{\"item\":\"航線\",\"source\":\"user\"}}],\"decision\":{decision}}}\n```"
        )
    }

    fn planned(card: &TaskCard) -> String {
        format!(
            "VERDICT: PLANNED\n```json\n{}\n```",
            serde_json::to_string(card).unwrap()
        )
    }

    const EMPTY: Context<'static> = Context {
        catalog: &[],
        reserved_names: &[],
        guidance_index: &[],
    };

    #[test]
    fn align_new_goes_to_planning() {
        let (next, action) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(aligned(r#"{"type":"NEW","reason":"沒有同類"}"#)),
            &EMPTY,
        );
        assert_eq!(action, Action::DispatchPlan);
        assert_eq!(next.status, JobStatus::Planning);
        assert!(next.alignment.is_some());
    }

    #[test]
    fn align_reuse_ends_reused_with_validated_params() {
        let catalog = vec![entry("flight_watch")];
        let ctx = Context {
            catalog: &catalog,
            reserved_names: &[],
            guidance_index: &[],
        };
        let (next, action) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(aligned(
                r#"{"type":"REUSE","toolName":"flight_watch","params":{"origin":"XBB"}}"#,
            )),
            &ctx,
        );
        assert_eq!(action, Action::Reused);
        assert_eq!(next.status, JobStatus::Reused);
        let reuse = next.reuse.expect("reuse");
        assert_eq!(reuse.tool_name, "flight_watch");
        assert_eq!(reuse.version, 3);
        assert_eq!(reuse.params["origin"], "XBB");
        let (bad, action) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(aligned(
                r#"{"type":"REUSE","toolName":"flight_watch","params":{}}"#,
            )),
            &ctx,
        );
        assert_eq!(bad.status, JobStatus::Rejected);
        assert!(matches!(action, Action::Reject { ref reason } if reason.contains("origin")));
        let (ghost, _) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(aligned(
                r#"{"type":"REUSE","toolName":"ghost","params":{}}"#,
            )),
            &ctx,
        );
        assert_eq!(ghost.status, JobStatus::Rejected);
    }

    #[test]
    fn align_extend_goes_to_planning_with_base() {
        let catalog = vec![entry("flight_watch")];
        let ctx = Context {
            catalog: &catalog,
            reserved_names: &[],
            guidance_index: &[],
        };
        let (next, action) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(aligned(
                r#"{"type":"EXTEND","toolName":"flight_watch","addParams":[]}"#,
            )),
            &ctx,
        );
        assert_eq!(action, Action::DispatchPlan);
        assert_eq!(next.tool_name.as_deref(), Some("flight_watch"));
        assert_eq!(next.base_version, Some(3));
    }

    #[test]
    fn needs_info_pauses_and_round_cap_rejects() {
        let out = "VERDICT: NEEDS_INFO\n```json\n{\"questions\":[\"幾位成人？票價依人數計\"]}\n```";
        let (paused, action) = advance(
            &job(JobStatus::Aligning),
            Outcome::Align(out.to_string()),
            &EMPTY,
        );
        assert_eq!(paused.status, JobStatus::AwaitingInfo);
        assert_eq!(paused.info_resume_status, Some(JobStatus::Aligning));
        assert!(matches!(action, Action::RequestInfo { ref questions } if questions.len() == 1));

        let resumed = apply_answers(&paused, vec![String::from("2 位")], 9).expect("answer");
        assert_eq!(resumed.status, JobStatus::Aligning);
        assert_eq!(resumed.info_rounds.len(), 1);
        assert!(resumed.pending_questions.is_empty());

        let mut third = job(JobStatus::Planning);
        third.info_round_count = MAX_INFO_ROUNDS;
        let (rejected, action) = advance(&third, Outcome::Plan(out.to_string()), &EMPTY);
        assert_eq!(rejected.status, JobStatus::Rejected);
        assert!(matches!(action, Action::Reject { .. }));
    }

    #[test]
    fn apply_answers_rejects_wrong_state_and_empty_answers() {
        assert!(apply_answers(&job(JobStatus::Building), vec![String::from("x")], 1).is_err());
        let mut waiting = job(JobStatus::AwaitingInfo);
        waiting.info_resume_status = Some(JobStatus::Planning);
        assert!(apply_answers(&waiting, vec![String::from("  ")], 1).is_err());
        assert_eq!(
            apply_answers(&waiting, vec![String::from("a")], 1)
                .expect("ok")
                .status,
            JobStatus::Planning
        );
    }

    #[test]
    fn planning_valid_card_goes_to_building_and_fills_defaults() {
        let mut planning = job(JobStatus::Planning);
        let mut c = card(
            "Flight_Watch",
            json!({"origin": "XAA"}),
            json!({"origin": "XBB"}),
        );
        c.feasibility.push(Feasibility {
            item: String::from("查艙等"),
            feasible: false,
            reason: String::from("來源沒有艙等欄位"),
        });
        planning.status = JobStatus::Planning;
        let reserved = vec![String::from("flight_watch")];
        let ctx = Context {
            catalog: &[],
            reserved_names: &reserved,
            guidance_index: &[],
        };
        let (next, action) = advance(&planning, Outcome::Plan(planned(&c)), &ctx);
        assert_eq!(next.status, JobStatus::Building);
        assert_eq!(next.tool_name.as_deref(), Some("flight_watch_2"));
        let saved = next.task_card.expect("card");
        assert_eq!(saved.instance.params["currency"], "TWD");
        assert_eq!(saved.example_params["origin"], "XBB");
        assert!(matches!(
            action,
            Action::DispatchBuild { findings: None, ref infeasible } if infeasible.len() == 1
        ));
    }

    #[test]
    fn task_card_validation_rejects_bad_cards() {
        let ctx = EMPTY;
        let planning = job(JobStatus::Planning);
        let cases: Vec<(TaskCard, &str)> = vec![
            (
                card("x", json!({"origin": "XAA"}), json!({"origin": "XAA"})),
                "不同",
            ),
            (
                card("x", json!({}), json!({"origin": "XBB"})),
                "instance.params",
            ),
            (
                card("x", json!({"origin": "XAA"}), json!({"origin": 5})),
                "exampleParams",
            ),
            (
                card(
                    "Bad Name!",
                    json!({"origin": "XAA"}),
                    json!({"origin": "XBB"}),
                ),
                "program.name",
            ),
            (
                {
                    let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
                    c.acceptance.clear();
                    c
                },
                "acceptance",
            ),
            (
                {
                    let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
                    c.acceptance[0].pass = String::new();
                    c
                },
                "target、check、pass",
            ),
            (
                {
                    let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
                    c.program.params.clear();
                    c
                },
                "至少要有一個參數",
            ),
            (
                {
                    let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
                    c.program.purpose = String::new();
                    c
                },
                "purpose",
            ),
        ];
        for (bad, needle) in cases {
            match check_card(&planning, bad, &ctx) {
                CardCheck::Invalid(why) => assert!(why.contains(needle), "{needle} → {why}"),
                other => panic!("應判不合格（{needle}）：{other:?}"),
            }
        }
        let mut all_false = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
        all_false.feasibility[0].feasible = false;
        assert!(matches!(
            check_card(&planning, all_false.clone(), &ctx),
            CardCheck::Infeasible(_)
        ));
        let (next, _) = advance(&planning, Outcome::Plan(planned(&all_false)), &ctx);
        assert_eq!(next.status, JobStatus::Rejected);
    }

    #[test]
    fn task_card_privacy_defaults_to_incognito_and_lands_in_limits() {
        let raw = json!({
            "goal": "g",
            "program": {"name": "x", "purpose": "p", "params": [], "limits": ["只查單程", "隱私等級 9：舊寫法"]},
        });
        let parsed: TaskCard = serde_json::from_value(raw).expect("card");
        assert_eq!(parsed.privacy, Privacy::default());

        let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
        c.program.limits = vec![
            String::from("只查單程"),
            String::from("隱私等級 0：模型自己寫的"),
        ];
        c.privacy.observed_identifiers = vec![
            String::from("  abc123def456  "),
            String::new(),
            String::from("abc123def456"),
        ];
        match check_card(&job(JobStatus::Planning), c, &EMPTY) {
            CardCheck::Valid(card, _) => {
                assert_eq!(card.privacy.level, PRIVACY_INCOGNITO);
                assert_eq!(card.privacy.reason, INCOGNITO_DEFAULT_REASON);
                assert_eq!(
                    card.privacy.observed_identifiers,
                    vec![String::from("abc123def456")]
                );
                assert_eq!(
                    card.program.limits,
                    vec![
                        String::from("只查單程"),
                        format!("隱私等級 0（無痕）：{INCOGNITO_DEFAULT_REASON}"),
                    ]
                );
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn task_card_privacy_validation() {
        let planning = job(JobStatus::Planning);
        let with = |privacy: Privacy| {
            let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
            c.privacy = privacy;
            check_card(&planning, c, &EMPTY)
        };
        let rotating = |name: Option<&str>, days: Option<u32>, reason: &str| Privacy {
            level: PRIVACY_ROTATING,
            reason: reason.to_string(),
            identity_name: name.map(String::from),
            max_age_days: days,
            observed_identifiers: Vec::new(),
        };
        match with(rotating(Some(" visitor "), Some(7), "來源要求同一位訪客")) {
            CardCheck::Valid(card, _) => {
                assert_eq!(card.privacy.identity_name.as_deref(), Some("visitor"));
                assert!(card.program.limits.contains(&String::from(
                    "隱私等級 1（輪換身分「visitor」，每 7 天換新）：來源要求同一位訪客"
                )));
            }
            other => panic!("{other:?}"),
        }
        for days in [1, PRIVACY_MAX_AGE_DAYS] {
            assert!(matches!(
                with(rotating(Some("v"), Some(days), "r")),
                CardCheck::Valid(..)
            ));
        }
        let bad: Vec<(Privacy, &str)> = vec![
            (
                Privacy {
                    level: 2,
                    ..Privacy::default()
                },
                "privacy.level 是 0",
            ),
            (rotating(None, Some(7), "r"), "identityName"),
            (rotating(Some("a/b"), Some(7), "r"), "identityName"),
            (
                rotating(Some(&"x".repeat(41)), Some(7), "r"),
                "identityName",
            ),
            (rotating(Some("v"), None, "r"), "maxAgeDays"),
            (rotating(Some("v"), Some(0), "r"), "maxAgeDays"),
            (rotating(Some("v"), Some(31), "r"), "maxAgeDays"),
            (rotating(Some("v"), Some(7), "  "), "reason"),
        ];
        for (privacy, needle) in bad {
            match with(privacy.clone()) {
                CardCheck::Invalid(why) => assert!(why.contains(needle), "{needle} → {why}"),
                other => panic!("應判不合格（{privacy:?}）：{other:?}"),
            }
        }
        match with(Privacy {
            level: PRIVACY_INCOGNITO,
            reason: String::from("公開 API"),
            identity_name: Some(String::from("v")),
            max_age_days: Some(3),
            observed_identifiers: Vec::new(),
        }) {
            CardCheck::Valid(card, _) => {
                assert!(card.privacy.identity_name.is_none());
                assert!(card.privacy.max_age_days.is_none());
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn guidance_used_is_checked_against_the_planning_index_and_snapshotted() {
        let index = vec![
            GuidanceEntry {
                name: String::from("factory-guidance-outbound-privacy"),
                description: String::from("連線外部服務時適用"),
                content: String::from("PRIVACY_SNAPSHOT_TEXT"),
                path: String::from("/abs/privacy.md"),
            },
            GuidanceEntry {
                name: String::from("factory-guidance-x"),
                description: String::from("X 時適用"),
                content: String::from("X_SNAPSHOT_TEXT"),
                path: String::from("/abs/x.md"),
            },
        ];
        let ctx = Context {
            catalog: &[],
            reserved_names: &[],
            guidance_index: &index,
        };
        let planning = job(JobStatus::Planning);
        let with = |used: &[&str]| {
            let mut c = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
            c.guidance_used = used.iter().map(|s| s.to_string()).collect();
            c
        };

        match check_card(&planning, with(&["factory-guidance-ghost"]), &ctx) {
            CardCheck::Invalid(why) => {
                assert!(why.contains("guidanceUsed"), "{why}");
                assert!(why.contains("factory-guidance-ghost"), "{why}");
                assert!(why.contains("factory-guidance-outbound-privacy"), "{why}");
            }
            other => panic!("{other:?}"),
        }
        let (rejected, action) = advance(
            &planning,
            Outcome::Plan(planned(&with(&["factory-guidance-ghost"]))),
            &ctx,
        );
        assert_eq!(rejected.status, JobStatus::Rejected);
        assert!(
            matches!(action, Action::Reject { ref reason } if reason.contains("任務卡不合格") && reason.contains("factory-guidance-ghost"))
        );
        assert!(matches!(
            check_card(&planning, with(&["factory-guidance-x"]), &EMPTY),
            CardCheck::Invalid(ref why) if why.contains("索引是空的")
        ));

        let (next, _) = advance(
            &planning,
            Outcome::Plan(planned(&with(&[
                " factory-guidance-outbound-privacy ",
                "factory-guidance-outbound-privacy",
                "",
            ]))),
            &ctx,
        );
        assert_eq!(next.status, JobStatus::Building, "{:?}", next.last_findings);
        assert_eq!(
            next.task_card.as_ref().expect("card").guidance_used,
            vec![String::from("factory-guidance-outbound-privacy")]
        );
        assert_eq!(next.guidance_snapshot, vec![index[0].clone()]);

        let (none, _) = advance(&planning, Outcome::Plan(planned(&with(&[]))), &ctx);
        assert_eq!(none.status, JobStatus::Building);
        assert!(none.guidance_snapshot.is_empty());
        assert_eq!(
            none.task_card.expect("card").privacy.level,
            PRIVACY_INCOGNITO
        );
    }

    #[test]
    fn extend_card_keeps_old_params_and_requires_defaults() {
        let catalog = vec![entry("flight_watch")];
        let ctx = Context {
            catalog: &catalog,
            reserved_names: &[],
            guidance_index: &[],
        };
        let mut planning = job(JobStatus::Planning);
        planning.alignment = Some(Alignment {
            goal: String::from("g"),
            items: Vec::new(),
            assumptions: Vec::new(),
            decision: Decision::Extend {
                tool_name: String::from("flight_watch"),
                add_params: Vec::new(),
                reason: String::new(),
            },
        });
        match check_card(
            &planning,
            card(
                "whatever",
                json!({"origin": "XAA"}),
                json!({"origin": "XBB"}),
            ),
            &ctx,
        ) {
            CardCheck::Valid(card, name) => {
                assert_eq!(name, "flight_watch");
                assert_eq!(card.program.name, "flight_watch");
            }
            other => panic!("{other:?}"),
        }
        let mut strict = card("x", json!({"origin": "XAA"}), json!({"origin": "XBB"}));
        strict.program.params[1] = spec("currency", true, None);
        assert!(matches!(
            check_card(&planning, strict, &ctx),
            CardCheck::Invalid(ref why) if why.contains("currency")
        ));
        let mut dropped = card("x", json!({"cabin": "Y"}), json!({"cabin": "C"}));
        dropped.program.params = vec![spec("cabin", true, None)];
        assert!(matches!(
            check_card(&planning, dropped, &ctx),
            CardCheck::Invalid(ref why) if why.contains("origin")
        ));
    }

    #[test]
    fn build_review_verify_transitions_and_repair_cap() {
        let (reviewing, action) = advance(
            &job(JobStatus::Building),
            Outcome::Build(String::from(
                "VERDICT: BUILT\n```js\nemit(params.origin);\n```",
            )),
            &EMPTY,
        );
        assert_eq!(reviewing.status, JobStatus::Reviewing);
        assert_eq!(
            action,
            Action::DispatchReview {
                body: String::from("emit(params.origin);")
            }
        );
        let (failed, _) = advance(
            &job(JobStatus::Building),
            Outcome::Build(String::from("VERDICT: BUILT")),
            &EMPTY,
        );
        assert_eq!(failed.status, JobStatus::Failed);

        let (verifying, action) = advance(
            &reviewing,
            Outcome::Review(String::from("VERDICT: APPROVE\n安全")),
            &EMPTY,
        );
        assert_eq!(verifying.status, JobStatus::Verifying);
        assert_eq!(action, Action::DispatchVerify);

        let (repaired, action) = advance(
            &reviewing,
            Outcome::Review(String::from("VERDICT: REJECT\nR3 連內網")),
            &EMPTY,
        );
        assert_eq!(repaired.status, JobStatus::Building);
        assert_eq!(repaired.repair_round, 1);
        assert!(
            matches!(action, Action::DispatchBuild { findings: Some(ref f), .. } if f.contains("R3"))
        );

        let (static_repair, action) = advance(
            &verifying,
            Outcome::StaticCheckFailed(StaticHits {
                params: vec![String::from("「XAA」（參數 origin）")],
                identifiers: Vec::new(),
            }),
            &EMPTY,
        );
        assert_eq!(static_repair.status, JobStatus::Building);
        assert!(
            matches!(action, Action::DispatchBuild { findings: Some(ref f), .. } if f.contains("XAA") && !f.contains("隱私"))
        );

        let (id_repair, action) = advance(
            &verifying,
            Outcome::StaticCheckFailed(StaticHits {
                params: Vec::new(),
                identifiers: vec![String::from("observedIdentifiers 第 1 項")],
            }),
            &EMPTY,
        );
        assert_eq!(id_repair.status, JobStatus::Building);
        assert!(
            matches!(action, Action::DispatchBuild { findings: Some(ref f), .. } if f.contains("訪客識別值") && f.contains("第 1 項"))
        );

        let (state_repair, action) = advance(
            &verifying,
            Outcome::StateCheckFailed(vec![String::from("state 檔 a.json 含有 cookie 值")]),
            &EMPTY,
        );
        assert_eq!(state_repair.status, JobStatus::Building);
        assert_eq!(state_repair.repair_round, 1);
        assert!(
            matches!(action, Action::DispatchBuild { findings: Some(ref f), .. } if f.contains("試跑後") && f.contains("a.json"))
        );

        let (published, action) = advance(
            &verifying,
            Outcome::Verify(String::from("VERDICT: PASS\n目標 1：過")),
            &EMPTY,
        );
        assert_eq!(published.status, JobStatus::Published);
        assert_eq!(action, Action::Publish);

        let mut last = verifying.clone();
        last.repair_round = MAX_REPAIR_ROUNDS;
        let (rejected, action) = advance(
            &last,
            Outcome::Verify(String::from("VERDICT: FAIL\n目標 1：不過")),
            &EMPTY,
        );
        assert_eq!(rejected.status, JobStatus::Rejected);
        assert!(matches!(action, Action::Reject { .. }));

        let (parse_fail, _) = advance(&verifying, Outcome::Verify(String::from("ok")), &EMPTY);
        assert_eq!(parse_fail.status, JobStatus::Rejected);
    }

    #[test]
    fn incomplete_and_unexpected_combos_fail() {
        let (failed, action) = advance(
            &job(JobStatus::Planning),
            Outcome::Incomplete(String::from("逾時")),
            &EMPTY,
        );
        assert_eq!(failed.status, JobStatus::Failed);
        assert!(matches!(action, Action::Fail { ref reason } if reason.contains("逾時")));
        let (odd, _) = advance(
            &job(JobStatus::Aligning),
            Outcome::Verify(String::from("VERDICT: PASS")),
            &EMPTY,
        );
        assert_eq!(odd.status, JobStatus::Failed);
    }

    #[test]
    fn unique_tool_name_appends_suffix() {
        let taken = vec![String::from("a"), String::from("a_2")];
        assert_eq!(unique_tool_name("a", &taken), "a_3");
        assert_eq!(unique_tool_name("b", &taken), "b");
        let long = "x".repeat(40);
        let taken = vec![long.clone()];
        let unique = unique_tool_name(&long, &taken);
        assert!(unique.len() <= 40 && unique.ends_with("_2"));
    }
}

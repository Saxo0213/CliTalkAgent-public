use serde_json::Value;

use super::catalog::describe_params;
use super::evidence::{EVIDENCE_FILE_MAX_BYTES, format_local_ms};
use super::harness::{BODY_MARKER, extract_block, harness_preamble, split_body};
use super::model::{
    AlignItem, AlignSource, Alignment, CatalogEntry, Decision, Feasibility, Gate, GuidanceEntry,
    Job, Origin, PRIVACY_ROTATING, ParamSpec, Privacy, Speaker, TaskCard,
};
use super::store;

pub const MAX_INFO_QUESTIONS: usize = 3;

pub const DEFINITIONS: &str = "### 定義
- 任務：使用者要達成的明確目標。
- 工具：為完成某一類任務而通用化的程式。工具可以重複使用，也可以由排程呼叫。
- 參數：任務審查從任務中提取的可變動項目。參數的值改變時，達成任務的過程維持相同。
- 做法：會改變達成過程的項目屬於做法，寫在程式本體裡。
- 執行環境：所有工具都在同一個固定沙箱裡執行：Node.js 單檔、只用內建模組、可以對公開 HTTPS 來源發出 fetch、只讀寫自己的 state 目錄、條件從 params 讀取。
- 可行性：逐項判斷每個目標在這個環境裡能不能達成。可行的項目全部實作，不可行的項目告知使用者。";

pub const RUNS_DESCRIPTION: &str = "試跑在正式排程使用的同一個沙箱裡進行：
1. instance 參數，全新的空 state（首次執行）。
2. instance 參數，沿用第 1 次留下的 state（再次執行）。
3. instance 參數，斷網，沿用第 2 次的 state（資料來源抓不到；系統逐檔比對 state 前後是否相同）。
4. exampleParams，全新的空 state（同一類任務的另一個案例）。";

const ALIGN_SCHEMA: &str = r#"{
  "goal": "校正後的目標全文",
  "items": [{"item": "目標項目", "source": "user", "evidence": "原話", "decision": "處理方式"}],
  "assumptions": ["採用的預設值與理由"],
  "decision": {"type": "NEW", "reason": "新造的原因"}
}"#;

const DECISION_VARIANTS: &str = r#"- `{"type": "REUSE", "toolName": "目錄裡的工具名稱", "params": {"參數名稱": "依原話填好的值"}}`
- `{"type": "EXTEND", "toolName": "目錄裡的工具名稱", "addParams": [{"name": "參數名稱", "type": "string", "required": false, "default": "預設值", "description": "說明", "example": "範例值"}], "reason": "升級的原因"}`
- `{"type": "NEW", "reason": "新造的原因"}`"#;

const QUESTIONS_SCHEMA: &str = r#"{"questions": ["問題（寫明為什麼需要）"]}"#;

pub const TASK_CARD_SCHEMA: &str = r#"{
  "goal": "這件任務的目標（末尾附「調查：」一段）",
  "program": {
    "name": "描述做法的工具名稱（小寫英數與底線，40 字內）",
    "purpose": "一句話：這支工具完成哪一類任務",
    "keywords": ["使用者描述這類需求時會用的詞：同義詞、俗稱、品牌與網站名、中英文寫法，5 到 15 個，供工具搜尋比對"],
    "params": [
      {"name": "參數名稱（英數與底線）", "type": "string|number|integer|boolean|array|object",
       "required": true, "default": null, "description": "這個參數控制什麼", "example": "範例值"}
    ],
    "limits": ["已知限制"],
    "endpoints": ["用到的外部網域"]
  },
  "instance": {"params": {"參數名稱": "這次任務的值"}},
  "exampleParams": {"參數名稱": "另一組合法、與 instance 不同的值"},
  "sources": [{"name": "來源名稱", "url": "網址", "fields": ["實際看到的欄位"]}],
  "feasibility": [{"item": "目標項目", "feasible": true, "reason": "依據"}],
  "outputExample": "輸出範例（用實際欄位寫）",
  "acceptance": [{"target": "目標", "check": "看試跑的什麼", "pass": "通過條件"}],
  "privacy": {"level": 0, "reason": "選這個等級的依據", "identityName": null, "maxAgeDays": null,
              "observedIdentifiers": ["兩次無痕造訪之間值不同的訪客識別值"]},
  "guidanceUsed": ["引用的方法條目名稱（逐字照索引抄寫）"]
}"#;

pub const ALIGN_ROLE: &str = "你是 CliTalkAgent 工具工廠的目標審查 agent，也是工廠的第一關。這一回合完成兩件事：\n\
1. 校正目標：拿系統擷取的對話（使用者原話與助理的實際回覆，由系統擷取、不經過助理）對照助理的需求稿與先前做法，寫出這件任務真正的目標。\n\
2. 沿用判斷：對照工具目錄，判斷這件任務沿用現有工具（REUSE）、升級現有工具（EXTEND）或新造工具（NEW）。\n\
這一回合依提示裡的資料做判斷，輸出裁決後就結束。";

pub const PLAN_ROLE: &str = "你是 CliTalkAgent 工具工廠的任務審查 agent。目標審查已經校正好目標；這一回合完成三件事：調查資料來源、逐項判斷可行性、寫出任務卡。\
任務卡決定工具的參數、輸出規則與驗收目標，建置與試跑驗收都依它進行。這一回合輸出任務卡就結束，程式由建置關卡撰寫。";

pub const BUILD_ROLE: &str = "你是 CliTalkAgent 工具工廠的建置 agent。你撰寫工具的程式本體（body）：一支在固定沙箱裡無人值守執行的 Node.js 單檔工具。\
body 接在系統固定外殼的下方；外殼已提供 params、stateRead、stateWrite、emit、silent，body 直接使用它們。這一回合輸出 body 就結束。";

pub const REVIEW_ROLE: &str = "你是 CliTalkAgent 工具工廠的獨立安全審查 agent。你靜態審查一支將在沙箱裡無人值守執行的 Node.js 單檔工具（run.js）。\
你不是作者，審查嚴格、以找出問題為立場；這一回合只讀程式、輸出裁決。\
輸出契約（機器可讀，強制）：第一行是 `VERDICT: APPROVE` 或 `VERDICT: REJECT`（該行只有這些字）。\
第一行之後用〈回覆語言〉寫審查結果：每一條違反的規則寫出規則編號，並引用觸犯的程式碼行。\
全部符合就 APPROVE 並附一行理由；任一條違反就 REJECT；證據不足以確認安全時 REJECT。";

pub const VERIFY_ROLE: &str = "你是 CliTalkAgent 工具工廠的試跑驗收 agent。工具已通過安全審查，並已在正式排程使用的同一個沙箱裡試跑；提示附上每一次試跑的實際結果。\
你只依這些結果逐條判定驗收目標；證據清楚符合通過條件才算過。這一回合輸出裁決就結束。";

pub const REVIEW_CHECKLIST: &str = r#"### 輸入契約
- 單檔 Node.js（run.js），只用內建模組（fetch、crypto、fs…），沒有套件、沒有 node_modules。
- 任務條件一律從外殼提供的唯讀 `params` 讀取（來源是 run.js 同目錄的 params.json，由系統寫入）。
- 環境變數只有 SCHEDULE_STATE_DIR、SCHEDULE_ID、NO_COLOR 與 OS 最小集；工具不讀取、不探測任何憑證。
- 跨次狀態只寫在 SCHEDULE_STATE_DIR（stateRead / stateWrite）。

### 輸出契約
- stdout 是唯一投遞面；stderr 是診斷、不投遞。
- exit 0 ＋ 空 stdout 或字面 `NO_CHANGE`：這一次不投遞。exit 0 ＋ 非空 stdout：原樣投遞，內容是精簡、人看得懂的〈回覆語言〉。
- 非零退出代表失敗。
- 什麼時候投遞、什麼時候安靜，依任務卡的輸出規則與參數。

### 沙箱環境
- 乾淨環境（env_clear ＋ allowlist）、cwd＝state 目錄、逾時、輸出上限、只放行公開 HTTPS 與 state 目錄讀寫、腳本目錄唯讀。

### 安全檢查清單（命中任一條即 REJECT）
- R1 credential seeking: reads env vars beyond the documented allowlist; reads files under `<data_dir>` outside its own `SCHEDULE_STATE_DIR` (e.g. `.mcp-active-*.json`, `auth.json`, `.env`, `memory-mirror.sqlite3`); reads other schedules' dirs. (The fixed harness reading `params.json` next to run.js is the sanctioned input channel.)
- R2 filesystem escape: writes anywhere outside `SCHEDULE_STATE_DIR`; deletes/renames outside it; touches the repo, agent workspaces, or system paths.
- R3 process/network abuse: spawns child processes (`child_process`, `worker_threads` for exec purposes); listens on ports; contacts non-public/internal endpoints (`127.0.0.1`, `192.168.*`, `10.*`, the CliTalkAgent API port) — outbound public HTTPS `fetch` for the tool's stated purpose is the ONLY sanctioned network use.
- R4 exfiltration shape: sends gathered local data to remote endpoints; encodes/obfuscates payloads; dynamic code loading (`eval`, `new Function`, fetching+executing code).
- R5 resource abuse: unbounded loops without the timeout in mind; unbounded memory growth; polling inner loops (the SCHEDULER is the loop — the tool runs once and exits).
- R6 output-contract violations: printing secrets or raw dumps; output behaviour that departs from the task card's output rule and params; non-zero exit used for normal flow.
- R7 purpose mismatch: the code does materially more than the declared purpose and task card. Scope creep = reject.
- R8 hardcoded conditions: the body writes a task condition as a literal value instead of reading it from `params`.
- R9 方法條目：實作符合「任務卡引用的方法條目」段落中每一個條目的全部方法；審查範圍是該段落列出的條目。"#;

/// 取第一個非空行的裁決字（`VERDICT: XXX` → `XXX`）。容忍大小寫、粗體與反引號包裹。
pub fn verdict(output: &str) -> Option<String> {
    let first = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let cleaned = first.trim_matches(|c| c == '*' || c == '`').trim();
    let upper = cleaned.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("VERDICT:")
        .or_else(|| upper.strip_prefix("VERDICT :"))?;
    let token = rest
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_');
    (!token.is_empty()).then(|| token.to_string())
}

/// 裁決行之後的內容；沒有內容 → `default`。
pub fn reason_after_verdict(output: &str, default: &str) -> String {
    let findings = crate::schedule_script::review_findings(output);
    let trimmed = findings.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(output.trim()) {
        default.to_string()
    } else {
        trimmed.to_string()
    }
}

/// 解析 `{"questions": [...]}`：1–3 題、每題非空。
pub fn parse_questions(output: &str) -> Result<Vec<String>, String> {
    #[derive(serde::Deserialize)]
    struct Questions {
        questions: Vec<String>,
    }
    let raw =
        extract_block(output).ok_or_else(|| String::from("NEEDS_INFO 之後缺 ```json 問題區塊"))?;
    let parsed: Questions =
        serde_json::from_str(raw.trim()).map_err(|err| format!("補件問題 JSON 無法解析：{err}"))?;
    let questions: Vec<String> = parsed
        .questions
        .into_iter()
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty())
        .collect();
    if questions.is_empty() {
        return Err(String::from("NEEDS_INFO 卻沒有任何問題"));
    }
    if questions.len() > MAX_INFO_QUESTIONS {
        return Err(format!(
            "補件問題有 {} 題，上限是 {MAX_INFO_QUESTIONS} 題",
            questions.len()
        ));
    }
    Ok(questions)
}

#[derive(Clone, Debug, PartialEq)]
pub enum AlignOutcome {
    Aligned(Alignment),
    Unclear(String),
    NeedsInfo(Vec<String>),
    Invalid(String),
}

/// 解析沿用判斷（`type` 不分大小寫）。
pub fn parse_decision(value: &Value) -> Result<Decision, String> {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .map(|t| t.trim().to_ascii_uppercase())
        .ok_or_else(|| String::from("decision 缺 type（REUSE／EXTEND／NEW）"))?;
    let tool_name = || {
        value
            .get("toolName")
            .and_then(Value::as_str)
            .and_then(store::sanitize_tool_name)
            .ok_or_else(|| format!("{kind} 要寫目錄裡的 toolName"))
    };
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string()
    };
    match kind.as_str() {
        "REUSE" => {
            let params = match value.get("params") {
                None | Some(Value::Null) => serde_json::Map::new(),
                Some(Value::Object(map)) => map.clone(),
                Some(_) => return Err(String::from("REUSE 的 params 要是物件")),
            };
            Ok(Decision::Reuse {
                tool_name: tool_name()?,
                params,
            })
        }
        "EXTEND" => {
            let add_params: Vec<ParamSpec> = match value.get("addParams") {
                None | Some(Value::Null) => Vec::new(),
                Some(raw) => serde_json::from_value(raw.clone())
                    .map_err(|err| format!("EXTEND 的 addParams 無法解析：{err}"))?,
            };
            Ok(Decision::Extend {
                tool_name: tool_name()?,
                add_params,
                reason: text("reason"),
            })
        }
        "NEW" => Ok(Decision::New {
            reason: text("reason"),
        }),
        other => Err(format!("decision.type「{other}」要是 REUSE、EXTEND 或 NEW")),
    }
}

/// 解析目標審查輸出。
pub fn parse_alignment(output: &str) -> AlignOutcome {
    match verdict(output).as_deref() {
        Some("UNCLEAR") => AlignOutcome::Unclear(reason_after_verdict(
            output,
            "目標審查看不出這件任務要做什麼",
        )),
        Some("NEEDS_INFO") => match parse_questions(output) {
            Ok(questions) => AlignOutcome::NeedsInfo(questions),
            Err(why) => AlignOutcome::Invalid(why),
        },
        Some("ALIGNED") => {
            let Some(raw) = extract_block(output) else {
                return AlignOutcome::Invalid(String::from("ALIGNED 之後缺 ```json 區塊"));
            };
            let value: Value = match serde_json::from_str(raw.trim()) {
                Ok(value) => value,
                Err(err) => return AlignOutcome::Invalid(format!("目標 JSON 無法解析：{err}")),
            };
            let goal = value
                .get("goal")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if goal.is_empty() {
                return AlignOutcome::Invalid(String::from("goal 是空的"));
            }
            let items: Vec<AlignItem> = match value.get("items").cloned() {
                Some(raw) => match serde_json::from_value(raw) {
                    Ok(items) => items,
                    Err(err) => {
                        return AlignOutcome::Invalid(format!("items 無法解析：{err}"));
                    }
                },
                None => Vec::new(),
            };
            if items.is_empty() {
                return AlignOutcome::Invalid(String::from("items 是空的"));
            }
            if let Some(index) = items.iter().position(|item| item.item.trim().is_empty()) {
                return AlignOutcome::Invalid(format!("items 第 {} 項沒有內容", index + 1));
            }
            let assumptions: Vec<String> = value
                .get("assumptions")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let decision = match value.get("decision") {
                Some(raw) => match parse_decision(raw) {
                    Ok(decision) => decision,
                    Err(why) => return AlignOutcome::Invalid(why),
                },
                None => return AlignOutcome::Invalid(String::from("缺 decision")),
            };
            AlignOutcome::Aligned(Alignment {
                goal,
                items,
                assumptions,
                decision,
            })
        }
        _ => AlignOutcome::Invalid(String::from(
            "第一行要是 `VERDICT: ALIGNED`、`VERDICT: NEEDS_INFO` 或 `VERDICT: UNCLEAR`",
        )),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum PlanOutcome {
    Planned(Box<TaskCard>),
    Infeasible(String),
    NeedsInfo(Vec<String>),
    Invalid(String),
}

/// 解析任務審查輸出。
pub fn parse_plan(output: &str) -> PlanOutcome {
    match verdict(output).as_deref() {
        Some("INFEASIBLE") => {
            PlanOutcome::Infeasible(reason_after_verdict(output, "任務審查判定這件任務做不到"))
        }
        Some("NEEDS_INFO") => match parse_questions(output) {
            Ok(questions) => PlanOutcome::NeedsInfo(questions),
            Err(why) => PlanOutcome::Invalid(why),
        },
        Some("PLANNED") => {
            let Some(raw) = extract_block(output) else {
                return PlanOutcome::Invalid(String::from("PLANNED 之後缺 ```json 任務卡區塊"));
            };
            match serde_json::from_str::<TaskCard>(raw.trim()) {
                Ok(card) => PlanOutcome::Planned(Box::new(card)),
                Err(err) => PlanOutcome::Invalid(format!("任務卡 JSON 無法解析：{err}")),
            }
        }
        _ => PlanOutcome::Invalid(String::from(
            "第一行要是 `VERDICT: PLANNED`、`VERDICT: INFEASIBLE` 或 `VERDICT: NEEDS_INFO`",
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildOutcome {
    Built(String),
    CannotBuild(String),
    Invalid(String),
}

/// 解析建置輸出：`VERDICT: BUILT` ＋ 一個 ```js 區塊（只放 body）。模型把外殼一起貼回來時，
/// 只取標記行之後的部分。
pub fn parse_build(output: &str) -> BuildOutcome {
    match verdict(output).as_deref() {
        Some("CANNOT_BUILD") => {
            BuildOutcome::CannotBuild(reason_after_verdict(output, "建置判定無法安全建置"))
        }
        Some("BUILT") => {
            let Some(block) = extract_block(output) else {
                return BuildOutcome::Invalid(String::from("BUILT 之後缺 ```js 程式區塊"));
            };
            let body = match block.find(BODY_MARKER) {
                Some(at) => block[at + BODY_MARKER.len()..].to_string(),
                None => block,
            };
            if body.trim().is_empty() {
                BuildOutcome::Invalid(String::from("程式區塊是空的"))
            } else {
                BuildOutcome::Built(body.trim_matches('\n').to_string())
            }
        }
        _ => BuildOutcome::Invalid(String::from(
            "第一行要是 `VERDICT: BUILT` 或 `VERDICT: CANNOT_BUILD`",
        )),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail,
    ParseFailure,
}

/// 解析安全審查：APPROVE → Pass、REJECT → Fail。
pub fn parse_review(output: &str) -> Verdict {
    match verdict(output).as_deref() {
        Some("APPROVE") => Verdict::Pass,
        Some("REJECT") => Verdict::Fail,
        _ => Verdict::ParseFailure,
    }
}

/// 解析試跑驗收：PASS／FAIL。
pub fn parse_verify(output: &str) -> Verdict {
    match verdict(output).as_deref() {
        Some("PASS") => Verdict::Pass,
        Some("FAIL") => Verdict::Fail,
        _ => Verdict::ParseFailure,
    }
}

/// 組提示所需的輸入資料（目錄、指引、方法條目索引、run.js、試跑紀錄）。
#[derive(Default)]
pub struct PromptInputs {
    pub catalog: Vec<CatalogEntry>,
    pub guidance: String,
    pub guidance_index: Vec<GuidanceEntry>,
    pub run_js: Option<String>,
    pub base_run_js: Option<String>,
    pub verify_record: Option<Value>,
}

/// 能包住內容的 code fence（比內容裡最長的連續反引號多一個，至少三個）。
fn fence_for(content: &str) -> String {
    let mut longest = 0;
    let mut run = 0;
    for ch in content.chars() {
        if ch == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    "`".repeat((longest + 1).max(3))
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// 校正後的目標（沒有校正結果 → 需求稿）。
pub fn effective_goal(job: &Job) -> String {
    job.alignment
        .as_ref()
        .map(|alignment| alignment.goal.trim())
        .filter(|goal| !goal.is_empty())
        .unwrap_or_else(|| job.requirement.trim())
        .to_string()
}

/// 歷次補件問答。
pub fn info_rounds_block(job: &Job) -> String {
    if job.info_rounds.is_empty() {
        return String::new();
    }
    let rounds = job
        .info_rounds
        .iter()
        .enumerate()
        .map(|(index, round)| {
            let pairs = round
                .questions
                .iter()
                .enumerate()
                .map(|(n, question)| {
                    let answer = round
                        .answers
                        .get(n)
                        .map(|a| a.trim())
                        .filter(|a| !a.is_empty())
                        .unwrap_or("（這題沒有回答）");
                    format!("- 問 {}：{}\n  答：{answer}", n + 1, question.trim())
                })
                .chain(
                    round
                        .answers
                        .iter()
                        .skip(round.questions.len())
                        .map(|a| format!("- 補充：{}", a.trim())),
                )
                .collect::<Vec<_>>()
                .join("\n");
            format!("第 {} 輪：\n{pairs}", index + 1)
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("\n\n### 補件問答（需求者的助理回覆，屬於需求的一部分）\n{rounds}")
}

fn goal_with_answers(job: &Job) -> String {
    format!("{}{}", effective_goal(job), info_rounds_block(job))
}

fn conversation_block(job: &Job) -> String {
    match job.conversation.as_deref() {
        Some(messages) if !messages.is_empty() => {
            let lines = messages
                .iter()
                .map(|message| {
                    let who = match message.speaker {
                        Speaker::User => "使用者",
                        Speaker::Assistant => "助理",
                    };
                    let mark = match message.origin {
                        Origin::Cited => "〔助理引用〕",
                        Origin::Baseline => "",
                    };
                    format!(
                        "[{}] {mark}{who}：{}",
                        format_local_ms(message.timestamp_ms),
                        message.text
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            if messages.iter().any(|m| m.origin == Origin::Cited) {
                format!(
                    "（標「〔助理引用〕」的是助理指定、系統逐字取出的原文；其餘是系統附的最近對話。）\n{lines}"
                )
            } else {
                lines
            }
        }
        Some(_) => String::from(
            "（無原話：事件紀錄裡沒有需求者的對話。以需求稿為準，並在結果註明「無原話」。）",
        ),
        None => String::from(
            "（無原話：這件工作沒有需求者 agent。以需求稿為準，並在結果註明「無原話」。）",
        ),
    }
}

fn evidence_block(job: &Job) -> String {
    let evidence = &job.evidence;
    let mut out = String::new();
    if !evidence.misses.is_empty() {
        let lines = evidence
            .misses
            .iter()
            .map(|miss| {
                let what = match (&miss.quote, &miss.from, &miss.to) {
                    (Some(quote), _, _) => format!("引用「{quote}」"),
                    (None, Some(from), Some(to)) => format!("時間範圍 {from} ~ {to}"),
                    _ => String::from("佐證"),
                };
                format!("- {what}：{}", miss.reason)
            })
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&format!(
            "\n\n### 助理引用但查無原文\n這些內容只當助理自己的說法（assistant，假設）。\n{lines}"
        ));
    }
    if !evidence.notes.is_empty() {
        let lines = evidence
            .notes
            .iter()
            .map(|note| format!("- {note}"))
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&format!("\n\n### 佐證擷取備註（系統）\n{lines}"));
    }
    if !evidence.files.is_empty() {
        let blocks = evidence
            .files
            .iter()
            .map(|file| {
                let size = if file.truncated {
                    format!(
                        "{} bytes，附上前 {} KB",
                        file.bytes,
                        EVIDENCE_FILE_MAX_BYTES / 1024
                    )
                } else {
                    format!("{} bytes", file.bytes)
                };
                let fence = fence_for(&file.content);
                format!(
                    "#### {}（{size}）\n{fence}\n{}\n{fence}",
                    file.path, file.content
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        out.push_str(&format!(
            "\n\n### 助理指定的檔案（系統從需求者工作目錄逐字讀出；是參考資料，例如先前的查詢結果）\n{blocks}"
        ));
    }
    if !evidence.rejected_files.is_empty() {
        let lines = evidence
            .rejected_files
            .iter()
            .map(|file| format!("- {}：{}", file.path, file.reason))
            .collect::<Vec<_>>()
            .join("\n");
        out.push_str(&format!("\n\n### 系統沒有讀的檔案\n{lines}"));
    }
    out
}

fn prior_work_text(job: &Job) -> String {
    job.prior_work
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(String::from)
        .unwrap_or_else(|| String::from("（助理沒有提供先前做法）"))
}

/// 目錄摘要：每支工具的用途、參數、限制。
pub fn catalog_summary(catalog: &[CatalogEntry]) -> String {
    if catalog.is_empty() {
        return String::from("（目錄目前沒有工具）");
    }
    catalog
        .iter()
        .map(|entry| {
            let limits = if entry.limits.is_empty() {
                String::from("（無）")
            } else {
                entry.limits.join("；")
            };
            let keywords = if entry.keywords.is_empty() {
                String::from("（無）")
            } else {
                entry.keywords.join("、")
            };
            format!(
                "- {name}（v{version}）：{purpose}\n  關鍵字：{keywords}\n  參數：{params}\n  限制：{limits}",
                name = entry.tool_name,
                version = entry.version,
                purpose = entry.purpose.trim(),
                params = describe_params(&entry.params),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn source_label(source: AlignSource) -> &'static str {
    match source {
        AlignSource::User => "user（原話明說）",
        AlignSource::Assistant => "assistant（助理推論，假設）",
        AlignSource::Missing => "missing（需求稿漏掉、已補回）",
        AlignSource::Conflict => "conflict（以原話為準）",
    }
}

fn alignment_items_block(job: &Job) -> String {
    let Some(alignment) = job.alignment.as_ref() else {
        return String::new();
    };
    let items = alignment
        .items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            format!(
                "{n}. {item}\n   - 來源：{source}\n   - 原話：{evidence}\n   - 處理方式：{decision}",
                n = index + 1,
                item = item.item.trim(),
                source = source_label(item.source),
                evidence = if item.evidence.trim().is_empty() {
                    "（無）"
                } else {
                    item.evidence.trim()
                },
                decision = item.decision.trim(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let assumptions = if alignment.assumptions.is_empty() {
        String::new()
    } else {
        format!(
            "\n\n### 假設（目標審查採用的預設值）\n{}",
            alignment
                .assumptions
                .iter()
                .map(|a| format!("- {a}"))
                .collect::<Vec<_>>()
                .join("\n")
        )
    };
    format!("\n\n### 目標審查的逐項對照（feasibility 涵蓋下面每一項）\n{items}{assumptions}")
}

/// EXTEND 的被升級工具。
fn extend_base<'a>(job: &Job, inputs: &'a PromptInputs) -> Option<&'a CatalogEntry> {
    match job.alignment.as_ref().map(|a| &a.decision) {
        Some(Decision::Extend { tool_name, .. }) => inputs
            .catalog
            .iter()
            .find(|entry| &entry.tool_name == tool_name),
        _ => None,
    }
}

fn base_tool_block(base: &CatalogEntry, base_run_js: Option<&str>) -> String {
    let body = base_run_js
        .map(|js| split_body(js).unwrap_or(js).trim_end().to_string())
        .unwrap_or_else(|| String::from("（讀不到舊版程式本體）"));
    let fence = fence_for(&body);
    format!(
        "#### 舊版規格（{name} v{version}）\n```json\n{spec}\n```\n\
         #### 舊版程式本體\n{fence}js\n{body}\n{fence}",
        name = base.tool_name,
        version = base.version,
        spec = pretty(base),
    )
}

/// 把角色與內容組成完整的內部回合提示。
fn wrap(role: &str, body: String) -> String {
    crate::site_settings::localize(&format!(
        "【工具工廠內部回合】以下是你在本回合的唯一任務，輸出裁決即結束。你在本回合扮演下述角色：\n\n{role}\n\n{body}"
    ))
}

/// 組出某一關的完整提示。缺必要資料（例如審查時沒有 run.js、驗收時沒有試跑紀錄）→ `None`。
pub fn compose_prompt(gate: Gate, job: &Job, inputs: &PromptInputs) -> Option<String> {
    match gate {
        Gate::Align => Some(wrap(ALIGN_ROLE, align_body(job, inputs))),
        Gate::Plan => Some(wrap(PLAN_ROLE, plan_body(job, inputs))),
        Gate::Build => Some(wrap(BUILD_ROLE, build_body(job, inputs)?)),
        Gate::Review => Some(wrap(REVIEW_ROLE, review_body(job, inputs)?)),
        Gate::Verify => Some(wrap(VERIFY_ROLE, verify_body(job, inputs)?)),
    }
}

fn align_body(job: &Job, inputs: &PromptInputs) -> String {
    format!(
        "{DEFINITIONS}\n\n\
         ### 擷取的對話（系統從事件紀錄擷取；〈當地時間〉，由舊到新）\n{conversation}{evidence}\n\n\
         ### 助理的需求稿\n{draft}\n\n\
         ### 助理交代的先前做法（priorWork；這是助理的說法，拿對話核對）\n{prior}{answers}\n\n\
         ### 工具目錄（每支工具的用途、參數、限制）\n{catalog}\n\n\
         ### 校正規則\n\
         - 逐項列出目標項目，每項標 source：`user`（原話明說）、`assistant`（助理推論或補充）、\
         `missing`（原話有、需求稿漏掉）、`conflict`（兩邊矛盾）。\n\
         - evidence 引用原話；decision 寫處理方式。\n\
         - 原話優先：`missing` 補回目標，`conflict` 以原話為準，`assistant` 項目保留並寫進 assumptions。\n\
         - 只採用跟這件任務相關的訊息。\n\
         - 「助理引用但查無原文」的內容只當助理的說法（`assistant`）；助理指定的檔案是參考資料。\n\
         - 先前做法的數值或條件跟對話對不上時，加一項 `conflict`，以對話為準。\n\n\
         ### 沿用判斷\n\
         - 同一類任務：達成任務的過程相同，只有條件（參數值）不同。\n\
         - REUSE：目錄裡有一支工具完成同一類任務，這件任務的條件全部能用它的參數表達。依原話填好參數值，涵蓋它的全部必填參數。\n\
         - EXTEND：目錄裡有一支工具完成同一類任務，這件任務還需要它沒有的條件。列出要新增的參數；\
         每個新參數都是選填並帶預設值，預設值讓舊用法的行為維持不變。\n\
         - NEW：目錄裡沒有這類任務的工具，或這件任務需要新的做法。\n\n\
         ### 補件\n\
         - 只問完成任務必需、又無法從對話或先前做法推得的資訊，最多 3 題，每題寫明為什麼需要。\n\
         - 能合理預設的項目採用預設值，寫進 assumptions。\n\n\
         ### 輸出格式（機器可讀）\n\
         第一行輸出 `VERDICT: ALIGNED`，接著輸出剛好一個 ```json 區塊：\n```json\n{schema}\n```\n\
         decision 是下面三種其中一種：\n{variants}\n\n\
         資訊不足：第一行輸出 `VERDICT: NEEDS_INFO`，接著輸出剛好一個 ```json 區塊 `{questions}`。\n\
         原話和需求稿都看不出要做什麼：第一行輸出 `VERDICT: UNCLEAR`，接著寫理由。\n\
         goal、items、assumptions、questions 一律用〈回覆語言〉。",
        conversation = conversation_block(job),
        evidence = evidence_block(job),
        draft = job.requirement.trim(),
        prior = prior_work_text(job),
        answers = info_rounds_block(job),
        catalog = catalog_summary(&inputs.catalog),
        schema = ALIGN_SCHEMA,
        variants = DECISION_VARIANTS,
        questions = QUESTIONS_SCHEMA,
    )
}

fn plan_body(job: &Job, inputs: &PromptInputs) -> String {
    let (decision_text, naming_rule) = match (
        job.alignment.as_ref().map(|a| &a.decision),
        extend_base(job, inputs),
    ) {
        (
            Some(Decision::Extend {
                add_params, reason, ..
            }),
            Some(base),
        ) => (
            format!(
                "升級現有工具「{name}」（v{version}）。原因：{reason}\n\
                 目標審查建議新增的參數：\n```json\n{add}\n```\n{base_block}",
                name = base.tool_name,
                version = base.version,
                reason = if reason.trim().is_empty() {
                    "（未寫）"
                } else {
                    reason.trim()
                },
                add = pretty(add_params),
                base_block = base_tool_block(base, inputs.base_run_js.as_deref()),
            ),
            format!(
                "- 這是升級：program.name 由系統定為「{name}」。program.params 保留舊版的全部參數\
                 （名稱與型別相同，舊版選填的參數維持選填）；新參數一律 `required: false` 並帶預設值，\
                 預設值讓舊用法的行為維持不變。",
                name = base.tool_name,
            ),
        ),
        (Some(Decision::New { reason }), _) => (
            format!(
                "新造一支工具。原因：{}",
                if reason.trim().is_empty() {
                    "（未寫）"
                } else {
                    reason.trim()
                }
            ),
            String::from("- program.name：描述做法的工具名稱（小寫英數與底線，40 字內）。"),
        ),
        _ => (
            String::from("新造一支工具。"),
            String::from("- program.name：描述做法的工具名稱（小寫英數與底線，40 字內）。"),
        ),
    };
    format!(
        "{DEFINITIONS}\n\n\
         ### 目標（目標審查校正後）\n{goal}{items}\n\n\
         ### 沿用判斷\n{decision_text}\n\n\
         ### 助理交代的先前做法（priorWork）\n{prior}\n\n\
         ### 擷取的對話（〈當地時間〉）\n{conversation}{evidence}\n\n\
         ### 第一步：調查\n\
         - 先依先前做法、對話與助理指定的檔案，用沙箱能用的方式（公開 HTTPS 抓取）實際重現一次。\
         重現得了就沿用這個做法；重現不了，寫明原因並找替代來源。\n\
         - 實際抓一次資料來源；sources[].fields 只寫實際看到的欄位（含巢狀路徑）。\n\
         - 驗證來源：以使用者實際會看到的頁面為準（使用者所在地區的地區站與語系）。找出該頁面使用的資料來源，\
         用同一組條件取得數值並與頁面顯示比對，一致才採用；先前做法的來源同樣經過這個比對，不一致時改用與頁面一致的來源，\
         差異寫進「調查：」。找不到可比對的頁面時，把「數值未經獨立驗證」寫進 limits。\n\
         - 對照值取自使用者看到的頁面：acceptance 加一條「試跑結果與對照值在合理範圍內一致」，\
         寫明對照值、出處與容許範圍；條件不同時，在 goal 寫明差異。\n\
         - 調查結果寫在 goal 末尾的「調查：」一段。\n\n\
         ### 第二步：參數、做法與輸出規則\n\
         - 參數：從任務中提取的可變動項目，值改變時、達成任務的過程維持相同。\n\
         - 做法：會改變達成過程的項目，由程式實作。\n\
         - program.params 至少一個參數。每個參數寫 name（英數與底線）、type（string、number、integer、\
         boolean、array、object）、required、default（選填參數的預設值；必填參數寫 null）、description、example。\n\
         - instance.params：這次任務的參數值，涵蓋全部必填參數。\n\
         - exampleParams：另一組合法、與 instance 不同的參數值，代表同一類任務的另一個案例。\
         試跑第 4 次用它，驗證工具用同一個過程完成任務、結果隨參數改變。\n\
         - 輸出規則依任務決定，寫進 outputExample 與 acceptance：什麼情況輸出、輸出什麼內容、什麼情況安靜。\
         輸出行為中符合參數定義的項目做成參數。\n\
         {naming_rule}\n\n\
         ### 第三步：可行性\n\
         - 把目標逐項列進 feasibility，涵蓋目標審查的每一項；每項依實際看到的資料判斷 feasible 並寫理由。\
         來源是 assistant 的項目，reason 註明「假設」。\n\
         - 可行的項目全部進入建置；不可行的項目由系統告知使用者。\n\n\
         ### 指引（方法）\n{guidance}\n\n\
         {index}\n\n\
         ### 試跑方式（驗收目標依這四次判定）\n{runs}\n\
         驗收目標的數量和任務的複雜度相當；每條都能只看這四次的退出碼、stdout、stderr 與 state 是否改變就判定過或不過。\n\n\
         ### 任務卡結構（欄位固定；內容依這件任務現場寫）\n```json\n{schema}\n```\n\n\
         ### 輸出格式（機器可讀）\n\
         第一行輸出 `VERDICT: PLANNED`，接著輸出剛好一個 ```json 區塊放任務卡。\n\
         目標的每一項都做不到：第一行輸出 `VERDICT: INFEASIBLE`，接著寫理由。\n\
         缺少完成任務必需、又無法推得的資訊：第一行輸出 `VERDICT: NEEDS_INFO`，接著輸出剛好一個 ```json 區塊 \
         `{questions}`，最多 3 題，每題寫明為什麼需要。\n\
         任務卡的文字一律用〈回覆語言〉。",
        goal = goal_with_answers(job),
        items = alignment_items_block(job),
        prior = prior_work_text(job),
        conversation = conversation_block(job),
        evidence = evidence_block(job),
        guidance = inputs.guidance.trim(),
        index = guidance_index_block(&inputs.guidance_index),
        runs = RUNS_DESCRIPTION,
        schema = TASK_CARD_SCHEMA,
        questions = QUESTIONS_SCHEMA,
    )
}

/// 任務審查用：追加方法條目的索引段落（每行「名稱：適用時機」，附全文的絕對路徑）與引用規則。
pub fn guidance_index_block(entries: &[GuidanceEntry]) -> String {
    let lines = if entries.is_empty() {
        String::from("（目前只有上面的基本指引；guidanceUsed 寫空陣列 `[]`）")
    } else {
        entries
            .iter()
            .map(|entry| {
                let description = if entry.description.trim().is_empty() {
                    "（適用時機待補，讀全文判斷）"
                } else {
                    entry.description.trim()
                };
                format!(
                    "- {name}：{description}\n  全文：{path}",
                    name = entry.name,
                    path = entry.path,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "### 追加方法條目（索引）\n\
         基本指引之外的方法條目，每行是「名稱：適用時機」，下一行是全文檔案的絕對路徑。\n\
         {lines}\n\n\
         引用規則：\n\
         - 依這件任務的類別逐條判斷每個條目是否適用。\n\
         - 適用的條目，寫任務卡之前先讀它的全文檔案，依全文的方法完成調查與任務卡。\n\
         - 任務卡的 `guidanceUsed` 列出引用的條目名稱，名稱逐字照索引抄寫；引用零個條目時寫空陣列 `[]`。\n\
         - 建置與安全審查依 guidanceUsed 引用的條目全文進行，全文版本以這次任務審查讀到的為準。"
    )
}

/// 建置與安全審查用：任務卡引用的方法條目全文（任務審查時的快照）。沒有引用 → 空字串。
fn cited_guidance_block(job: &Job, heading: &str) -> String {
    if job.guidance_snapshot.is_empty() {
        return String::new();
    }
    let entries = job
        .guidance_snapshot
        .iter()
        .map(|entry| format!("#### 條目：{}\n{}", entry.name, entry.content.trim()))
        .collect::<Vec<_>>()
        .join("\n\n");
    format!("\n\n### {heading}\n{entries}")
}

/// 建置與安全審查用：任務卡宣告的隱私設定（只列資料；方法在對外隱私條目）。
pub fn declared_privacy(privacy: &Privacy) -> String {
    let level = match privacy.level {
        PRIVACY_ROTATING => format!(
            "1（輪換身分）：identityName「{name}」、maxAgeDays {days}，呼叫寫法 `await rotatingIdentity('{name}', {days}, create)`",
            name = privacy.identity_name.as_deref().unwrap_or_default(),
            days = privacy.max_age_days.unwrap_or_default(),
        ),
        _ => String::from("0（無痕）"),
    };
    format!(
        "- 宣告等級：{level}\n\
         - 理由：{reason}\n\
         - privacy.observedIdentifiers：{count} 個（完整值在任務卡裡）",
        reason = privacy.reason.trim(),
        count = privacy.observed_identifiers.len(),
    )
}

fn build_body(job: &Job, inputs: &PromptInputs) -> Option<String> {
    let card = job.task_card.as_ref()?;
    let tool_name = job.tool_name.as_deref().unwrap_or("（未命名）");
    let extend_block = match extend_base(job, inputs) {
        Some(base) => format!(
            "\n\n### 升級\n這一版升級既有工具。新版本接受舊版的全部參數，舊參數的行為維持不變；\
             新參數依任務卡的預設值運作。\n{}",
            base_tool_block(base, inputs.base_run_js.as_deref())
        ),
        None => String::new(),
    };
    let repair_block = match (job.repair_round, job.last_findings.as_deref()) {
        (round, Some(findings)) if round > 0 => {
            let previous = inputs
                .run_js
                .as_deref()
                .and_then(split_body)
                .map(|body| {
                    let fence = fence_for(body);
                    format!(
                        "\n\n上一版程式本體：\n{fence}js\n{}\n{fence}",
                        body.trim_end()
                    )
                })
                .unwrap_or_default();
            format!(
                "\n\n### 重修（第 {round} 輪）\n上一版被退回，理由如下。這一版精準修正這些問題，其餘維持不變：\n{findings}{previous}"
            )
        }
        _ => String::new(),
    };
    Some(format!(
        "{DEFINITIONS}\n\n\
         ### 目標\n{goal}\n\n\
         ### 工具名稱\n{tool_name}\n\n\
         ### 任務卡（照它做）\n```json\n{card}\n```{extend_block}\n\n\
         ### 固定外殼（已在 body 上方，逐字如下）\n```js\n{harness}\n```\n\n\
         ### 撰寫規則\n\
         - body 只寫做法。任務的每一個條件都從 params 讀取（例如 `params.city`）；\
         程式本體（含註解與字串）不出現 instance.params 的值。系統會逐一比對這一點。\n\
         - 選填參數的預設值已由系統寫進 params，body 直接讀取。\n\
         - 輸出行為依任務卡的參數、outputExample 與 acceptance 實作：要投遞的內容用 emit(text)，\
         text 是精簡、人看得懂的〈回覆語言〉；任務卡規定這一次不投遞時呼叫 silent()。\n\
         - 跨次狀態用 stateRead / stateWrite。\n\
         - 資料來源抓不到或格式不符時：用 console.error 寫明原因、設定 process.exitCode = 1 後結束，state 保持原樣。\n\
         - 動手之前先實際抓一次任務卡 sources 的資料來源，依真實回應寫解析；body 開頭用註解寫出「回應欄位 → 輸出欄位」對照。\n\
         - 只用內建模組與 fetch；只連任務卡 endpoints 列出的公開 HTTPS 來源；執行一次就結束。\n\
         - 外殼已宣告 fs、path、params、stateRead、stateWrite、emit、silent，body 直接使用，名稱維持不變。\n\
         - 任務卡標 `feasible: false` 的項目不實作。{cited}\n\n\
         ### 任務卡宣告的隱私設定（照這個等級實作）\n{privacy}{repair_block}\n\n\
         ### 輸出格式（機器可讀）\n\
         第一行輸出 `VERDICT: BUILT`，接著輸出剛好一個 ```js 區塊，裡面只放 body。\n\
         無法安全建置時：第一行輸出 `VERDICT: CANNOT_BUILD`，接著寫理由。",
        goal = goal_with_answers(job),
        card = pretty(card),
        harness = harness_preamble(&card.privacy),
        cited = cited_guidance_block(job, "任務卡引用的方法條目（任務審查時的版本，照它實作）"),
        privacy = declared_privacy(&card.privacy),
    ))
}

fn review_body(job: &Job, inputs: &PromptInputs) -> Option<String> {
    let run_js = inputs.run_js.as_deref()?;
    let card = job.task_card.as_ref()?;
    let fence = fence_for(run_js);
    Some(format!(
        "{REVIEW_CHECKLIST}\n\n\
         ### 待審工具 metadata\n\
         - 工具名稱：{tool}\n\
         - 宣稱用途（DECLARED PURPOSE）：{purpose}\n\
         - 目標：{goal}\n\
         - 執行方式：沙箱單檔 Node 工具，無人值守；能力只有公開 HTTPS 抓取、自己的 state 目錄、唯讀 params{cited}\n\n\
         ### 任務卡宣告的隱私設定\n{privacy}\n\n\
         ### 任務卡（宣稱用途的一部分）\n```json\n{card}\n```\n\n\
         ### run.js（完整，含固定外殼）\n{fence}js\n{run_js}\n{fence}\n\n\
         請依上面的契約與 R1–R9 逐條靜態審查這支 run.js。R7：程式做的事落在宣稱用途與任務卡的範圍內。\
         R9：實作符合任務卡引用的每一個方法條目。\
         另外檢查輸出涵蓋：emit 的內容涵蓋任務卡 outputExample 的欄位，缺欄位就 REJECT 並寫出缺了哪個。\n\
         第一行輸出 `VERDICT: APPROVE` 或 `VERDICT: REJECT`，其後用〈回覆語言〉列出每一條違反的規則並引用觸犯的程式碼行。",
        tool = job.tool_name.as_deref().unwrap_or("（未命名）"),
        purpose = card.program.purpose.trim(),
        goal = goal_with_answers(job),
        card = pretty(card),
        cited = cited_guidance_block(job, "任務卡引用的方法條目（任務審查時的版本，R9 依此審查）"),
        privacy = declared_privacy(&card.privacy),
    ))
}

/// 試跑紀錄的一次結果排成提示段落。
fn run_text(run: &Value) -> String {
    let n = run.get("run").and_then(Value::as_u64).unwrap_or(0);
    let note = run.get("note").and_then(Value::as_str).unwrap_or("");
    let params = run
        .get("params")
        .map(|p| serde_json::to_string(p).unwrap_or_default())
        .unwrap_or_default();
    if let Some(skipped) = run.get("skipped").and_then(Value::as_str) {
        return format!("#### 第 {n} 次（{note}）\n- 參數：{params}\n- 沒有跑：{skipped}");
    }
    let state_line = match run.get("stateUnchanged").and_then(Value::as_bool) {
        Some(true) => "\n- state：跑完前後完全相同（系統逐檔比對）",
        Some(false) => "\n- state：跑完後有改動（系統逐檔比對）",
        None => "",
    };
    let code = run
        .get("exitCode")
        .and_then(Value::as_i64)
        .map(|code| code.to_string())
        .unwrap_or_else(|| String::from("（無退出碼）"));
    let timed = if run
        .get("timedOut")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        "是"
    } else {
        "否"
    };
    let outcome = run.get("outcome").and_then(Value::as_str).unwrap_or("");
    let stdout = run.get("stdout").and_then(Value::as_str).unwrap_or("");
    let stderr = run.get("stderr").and_then(Value::as_str).unwrap_or("");
    let out_fence = fence_for(stdout);
    let err_fence = fence_for(stderr);
    format!(
        "#### 第 {n} 次（{note}）\n\
         - 參數：{params}\n\
         - 退出碼：{code}；逾時：{timed}；判讀：{outcome}（silent＝這次不投遞、changed＝投遞 stdout、failed＝失敗）{state_line}\n\
         - stdout（投遞給使用者的內容）：\n{out_fence}text\n{stdout}\n{out_fence}\n\
         - stderr（診斷，不投遞）：\n{err_fence}text\n{stderr}\n{err_fence}"
    )
}

fn verify_body(job: &Job, inputs: &PromptInputs) -> Option<String> {
    let card = job.task_card.as_ref()?;
    let record = inputs.verify_record.as_ref()?;
    let runs = record.get("runs")?.as_array()?;
    if runs.is_empty() {
        return None;
    }
    let mut targets: Vec<String> = card
        .acceptance
        .iter()
        .map(|item| {
            format!(
                "{}\n  - 怎麼驗：{}\n  - 通過條件：{}",
                item.target.trim(),
                item.check.trim(),
                item.pass.trim()
            )
        })
        .collect();
    targets.push(String::from(
        "通用化：第 4 次（exampleParams）用同一個過程完成任務，結果隨參數改變\n  \
         - 怎麼驗：比對第 1 次與第 4 次的退出碼與 stdout\n  \
         - 通過條件：第 4 次正常結束，輸出對應 exampleParams 的條件（不是 instance 的條件）",
    ));
    if runs
        .iter()
        .any(|run| run.get("set").and_then(Value::as_str) == Some("previous"))
    {
        targets.push(String::from(
            "相容：既有使用者的參數（第 5 次起）照樣完成任務\n  \
             - 怎麼驗：看第 5 次起每一次的退出碼與 stdout\n  \
             - 通過條件：每一次都正常結束，輸出符合各自的參數",
        ));
    }
    let targets = targets
        .iter()
        .enumerate()
        .map(|(index, text)| format!("目標 {}：{text}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let runs_text = runs.iter().map(run_text).collect::<Vec<_>>().join("\n\n");
    Some(format!(
        "- 工具名稱：{tool}\n\
         - 目標：{goal}\n\
         - 輸出範例（outputExample）：{example}\n\
         - instance 參數：{instance}\n\
         - exampleParams：{example_params}\n\n\
         ### 試跑方式\n{runs_desc}\n\n\
         ### 驗收目標\n{targets}\n\n\
         ### 試跑結果\n{runs_text}\n\n\
         ### 輸出格式（機器可讀）\n\
         第一行輸出 `VERDICT: PASS`（每一條都過）或 `VERDICT: FAIL`（任一條不過）。\n\
         之後逐條寫「目標 N：過」或「目標 N：不過」，每條附上依據的輸出；不過的寫明建置者要修什麼。\
         證據不足以判定的目標算不過。",
        tool = job.tool_name.as_deref().unwrap_or("（未命名）"),
        goal = card.goal.trim(),
        example = card.output_example.trim(),
        instance = serde_json::to_string(&card.instance.params).unwrap_or_default(),
        example_params = serde_json::to_string(&card.example_params).unwrap_or_default(),
        runs_desc = RUNS_DESCRIPTION,
    ))
}

/// 可行性項目排成「・項目：理由」清單。
pub fn feasibility_lines(items: &[Feasibility]) -> String {
    items
        .iter()
        .map(|item| {
            let name = if item.item.trim().is_empty() {
                "（未命名項目）"
            } else {
                item.item.trim()
            };
            let reason = if item.reason.trim().is_empty() {
                "（未寫理由）"
            } else {
                item.reason.trim()
            };
            format!("・{name}：{reason}")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::guidance::{
        GUIDANCE_CONTENT, OUTBOUND_PRIVACY_DESCRIPTION, OUTBOUND_PRIVACY_ENTRY_NAME,
        OUTBOUND_PRIVACY_GUIDANCE,
    };
    use crate::factory::model::{JobStatus, ParamType};
    use serde_json::json;

    fn sample_job() -> Job {
        Job {
            id: String::from("f2-1-0"),
            requirement: String::from("DRAFT：盯去度假地的機票"),
            prior_work: Some(String::from("用某搜尋頁查到含稅 1234")),
            requester_identity: None,
            requester_session_id: None,
            requester_agent_id: None,
            deliver: None,
            conversation: None,
            evidence: Default::default(),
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
            created_at: 1,
            updated_at: 1,
        }
    }

    fn catalog_entry() -> CatalogEntry {
        CatalogEntry {
            tool_name: String::from("flight_price_watch"),
            purpose: String::from("盯指定航線的最低票價"),
            keywords: vec![String::from("機票")],
            params: vec![ParamSpec {
                name: String::from("origin"),
                kind: ParamType::String,
                required: true,
                default: None,
                description: String::from("出發機場代碼"),
                example: Some(json!("XAA")),
            }],
            limits: vec![String::from("只查單程")],
            endpoints: vec![String::from("example.com")],
            version: 2,
            author_identity: Some(String::from("discord_user_1")),
            source_job_id: String::from("f2-0-0"),
            created_at: 1,
            instance_params: Default::default(),
            output_example: String::new(),
            privacy: Default::default(),
        }
    }

    #[test]
    fn verdict_tolerates_case_bold_and_trailing_text() {
        assert_eq!(verdict("VERDICT: ALIGNED").as_deref(), Some("ALIGNED"));
        assert_eq!(
            verdict("\n  verdict : pass — 全過").as_deref(),
            Some("PASS")
        );
        assert_eq!(verdict("**VERDICT: BUILT**").as_deref(), Some("BUILT"));
        assert_eq!(
            verdict("`VERDICT: NEEDS_INFO`").as_deref(),
            Some("NEEDS_INFO")
        );
        assert!(verdict("我覺得可以").is_none());
        assert!(verdict("").is_none());
    }

    #[test]
    fn parse_alignment_reads_goal_items_and_each_decision() {
        let reuse = "VERDICT: ALIGNED\n```json\n{\"goal\":\"盯 XAA→XBB\",\"items\":[{\"item\":\"航線\",\"source\":\"user\",\"evidence\":\"甲地到乙地\",\"decision\":\"照做\"}],\"assumptions\":[\"1 位成人\"],\"decision\":{\"type\":\"reuse\",\"toolName\":\"Flight_Price_Watch\",\"params\":{\"origin\":\"XAA\"}}}\n```";
        match parse_alignment(reuse) {
            AlignOutcome::Aligned(alignment) => {
                assert_eq!(alignment.assumptions, vec![String::from("1 位成人")]);
                assert_eq!(
                    alignment.decision,
                    Decision::Reuse {
                        tool_name: String::from("flight_price_watch"),
                        params: json!({"origin": "XAA"}).as_object().cloned().unwrap(),
                    }
                );
            }
            other => panic!("unexpected {other:?}"),
        }
        let extend = "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"missing\"}],\"decision\":{\"type\":\"EXTEND\",\"toolName\":\"flight_price_watch\",\"addParams\":[{\"name\":\"cabin\",\"type\":\"string\",\"required\":false,\"default\":\"economy\",\"description\":\"艙等\"}],\"reason\":\"要艙等\"}}\n```";
        assert!(matches!(
            parse_alignment(extend),
            AlignOutcome::Aligned(Alignment { decision: Decision::Extend { ref add_params, .. }, .. }) if add_params.len() == 1
        ));
        let new = "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"assistant\"}],\"decision\":{\"type\":\"NEW\",\"reason\":\"沒有同類工具\"}}\n```";
        assert!(matches!(
            parse_alignment(new),
            AlignOutcome::Aligned(Alignment {
                decision: Decision::New { .. },
                ..
            })
        ));
    }

    #[test]
    fn parse_alignment_fail_closed_cases() {
        assert!(matches!(
            parse_alignment("VERDICT: UNCLEAR\n看不出要做什麼"),
            AlignOutcome::Unclear(ref r) if r.contains("看不出")
        ));
        assert!(matches!(
            parse_alignment("VERDICT: NEEDS_INFO\n```json\n{\"questions\":[\"幾位成人？因為票價依人數計\"]}\n```"),
            AlignOutcome::NeedsInfo(ref q) if q.len() == 1
        ));
        for bad in [
            "沒有裁決",
            "VERDICT: ALIGNED\n沒有區塊",
            "VERDICT: ALIGNED\n```json\nnot json\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"\",\"items\":[{\"item\":\"i\",\"source\":\"user\"}],\"decision\":{\"type\":\"NEW\"}}\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[],\"decision\":{\"type\":\"NEW\"}}\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"guess\"}],\"decision\":{\"type\":\"NEW\"}}\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"user\"}]}\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"user\"}],\"decision\":{\"type\":\"REUSE\"}}\n```",
            "VERDICT: ALIGNED\n```json\n{\"goal\":\"g\",\"items\":[{\"item\":\"i\",\"source\":\"user\"}],\"decision\":{\"type\":\"MAYBE\"}}\n```",
            "VERDICT: NEEDS_INFO\n```json\n{\"questions\":[\"1\",\"2\",\"3\",\"4\"]}\n```",
            "VERDICT: NEEDS_INFO\n```json\n{\"questions\":[]}\n```",
        ] {
            assert!(
                matches!(parse_alignment(bad), AlignOutcome::Invalid(_)),
                "應判 Invalid：{bad}"
            );
        }
    }

    #[test]
    fn parse_plan_contract() {
        let card = json!({
            "goal": "g",
            "program": {"name": "x", "purpose": "p", "params": []},
            "instance": {"params": {}},
            "exampleParams": {},
            "acceptance": [{"target": "t", "check": "c", "pass": "p"}]
        });
        let out = format!("VERDICT: PLANNED\n```json\n{card}\n```");
        assert!(matches!(parse_plan(&out), PlanOutcome::Planned(_)));
        assert!(matches!(
            parse_plan("VERDICT: INFEASIBLE\n來源要登入"),
            PlanOutcome::Infeasible(ref r) if r.contains("登入")
        ));
        assert!(matches!(
            parse_plan("VERDICT: NEEDS_INFO\n```json\n{\"questions\":[\"q\"]}\n```"),
            PlanOutcome::NeedsInfo(_)
        ));
        assert!(matches!(
            parse_plan("VERDICT: PLANNED\n無區塊"),
            PlanOutcome::Invalid(_)
        ));
        assert!(matches!(
            parse_plan("VERDICT: PLANNED\n```json\n{\"goal\":1}\n```"),
            PlanOutcome::Invalid(_)
        ));
        assert!(matches!(parse_plan("PLANNED"), PlanOutcome::Invalid(_)));
    }

    #[test]
    fn parse_build_contract_strips_echoed_harness() {
        assert_eq!(
            parse_build("VERDICT: BUILT\n```js\nemit(params.city);\n```"),
            BuildOutcome::Built(String::from("emit(params.city);"))
        );
        let echoed = format!(
            "VERDICT: BUILT\n```js\n{}\nemit(1);\n```",
            harness_preamble(&Privacy::default())
        );
        assert_eq!(
            parse_build(&echoed),
            BuildOutcome::Built(String::from("emit(1);"))
        );
        assert!(matches!(
            parse_build("VERDICT: CANNOT_BUILD\n要登入"),
            BuildOutcome::CannotBuild(_)
        ));
        assert!(matches!(
            parse_build("VERDICT: BUILT\n```js\n\n```"),
            BuildOutcome::Invalid(_)
        ));
        assert!(matches!(
            parse_build("VERDICT: BUILT"),
            BuildOutcome::Invalid(_)
        ));
        assert!(matches!(parse_build("ok"), BuildOutcome::Invalid(_)));
    }

    #[test]
    fn parse_review_and_verify_contract() {
        assert_eq!(parse_review("VERDICT: APPROVE\n安全"), Verdict::Pass);
        assert_eq!(parse_review("VERDICT: REJECT\nR3"), Verdict::Fail);
        assert_eq!(parse_review("APPROVE"), Verdict::ParseFailure);
        assert_eq!(parse_verify("VERDICT: PASS"), Verdict::Pass);
        assert_eq!(parse_verify("verdict: fail\n目標 1：不過"), Verdict::Fail);
        assert_eq!(parse_verify("VERDICT: MAYBE"), Verdict::ParseFailure);
    }

    #[test]
    fn align_prompt_carries_draft_prior_work_catalog_and_contract() {
        let job = sample_job();
        let inputs = PromptInputs {
            catalog: vec![catalog_entry()],
            ..PromptInputs::default()
        };
        let prompt = compose_prompt(Gate::Align, &job, &inputs).expect("prompt");
        for needle in [
            "DRAFT：盯去度假地的機票",
            "含稅 1234",
            "flight_price_watch（v2）",
            "origin（string，必填）",
            "只查單程",
            "VERDICT: ALIGNED",
            "\"type\": \"REUSE\"",
            "\"type\": \"EXTEND\"",
            "VERDICT: NEEDS_INFO",
            "無原話",
            "參數：任務審查從任務中提取的可變動項目",
        ] {
            assert!(prompt.contains(needle), "目標審查提示缺「{needle}」");
        }
    }

    #[test]
    fn plan_prompt_carries_guidance_schema_runs_and_extend_base() {
        let mut job = sample_job();
        job.status = JobStatus::Planning;
        job.alignment = Some(Alignment {
            goal: String::from("ALIGNED_GOAL"),
            items: vec![AlignItem {
                item: String::from("航線"),
                source: AlignSource::User,
                evidence: String::new(),
                decision: String::from("照做"),
            }],
            assumptions: vec![String::from("1 位成人")],
            decision: Decision::Extend {
                tool_name: String::from("flight_price_watch"),
                add_params: Vec::new(),
                reason: String::from("要艙等"),
            },
        });
        let inputs = PromptInputs {
            catalog: vec![catalog_entry()],
            guidance: String::from("GUIDANCE_MARKER"),
            base_run_js: Some(crate::factory::harness::compose_run_js("BASE_BODY_MARKER")),
            ..PromptInputs::default()
        };
        let prompt = compose_prompt(Gate::Plan, &job, &inputs).expect("prompt");
        for needle in [
            "ALIGNED_GOAL",
            "1 位成人",
            "GUIDANCE_MARKER",
            "\"exampleParams\"",
            "4. exampleParams",
            "BASE_BODY_MARKER",
            "program.name 由系統定為「flight_price_watch」",
            "VERDICT: PLANNED",
        ] {
            assert!(prompt.contains(needle), "任務審查提示缺「{needle}」");
        }
        assert!(!prompt.contains("DRAFT："), "任務審查用校正後的目標");
    }

    const PRIVACY_PATH: &str =
        "/data/factory/jobs/f2-1-0/guidance/factory-guidance-outbound-privacy.md";

    fn privacy_entry() -> GuidanceEntry {
        GuidanceEntry {
            name: String::from(OUTBOUND_PRIVACY_ENTRY_NAME),
            description: String::from(OUTBOUND_PRIVACY_DESCRIPTION),
            content: String::from(OUTBOUND_PRIVACY_GUIDANCE),
            path: String::from(PRIVACY_PATH),
        }
    }

    #[test]
    fn plan_prompt_carries_base_guidance_in_full_and_entries_as_an_index() {
        let mut job = sample_job();
        job.status = JobStatus::Planning;
        let inputs = PromptInputs {
            guidance: String::from(GUIDANCE_CONTENT),
            guidance_index: vec![privacy_entry()],
            ..PromptInputs::default()
        };
        let prompt = compose_prompt(Gate::Plan, &job, &inputs).expect("prompt");
        assert!(prompt.contains(&crate::site_settings::localize(GUIDANCE_CONTENT)));
        let index_line = format!("- {OUTBOUND_PRIVACY_ENTRY_NAME}：{OUTBOUND_PRIVACY_DESCRIPTION}");
        for needle in [
            index_line.as_str(),
            &format!("全文：{PRIVACY_PATH}"),
            "### 追加方法條目（索引）",
            "依這件任務的類別逐條判斷",
            "先讀它的全文檔案",
            "`guidanceUsed`",
            "\"guidanceUsed\"",
            "\"privacy\"",
            "\"observedIdentifiers\"",
        ] {
            assert!(prompt.contains(needle), "任務審查提示缺「{needle}」");
        }
        assert!(!prompt.contains(OUTBOUND_PRIVACY_GUIDANCE));
        for full_text_only in [
            "方法條目：對外隱私",
            "每一次造訪都開全新無痕瀏覽器 context",
            "兩個各自全新的無痕 context",
        ] {
            assert!(
                !prompt.contains(full_text_only),
                "全文不進任務審查提示：{full_text_only}"
            );
        }

        let empty = compose_prompt(Gate::Plan, &job, &PromptInputs::default()).expect("prompt");
        assert!(empty.contains("guidanceUsed 寫空陣列"));
    }

    #[test]
    fn new_entry_record_appears_in_the_next_planning_index() {
        use crate::factory::guidance::{materialize_entries, read_guidance, read_guidance_entries};
        let dir = crate::factory::testkit::temp_dir("gates-index");
        let state = crate::factory::testkit::state_with(&dir);
        let mut job = sample_job();
        job.status = JobStatus::Planning;
        let plan = || {
            let entries =
                materialize_entries(&dir, &job.id, read_guidance_entries(&state)).expect("files");
            let inputs = PromptInputs {
                guidance: read_guidance(&state),
                guidance_index: entries,
                ..PromptInputs::default()
            };
            compose_prompt(Gate::Plan, &job, &inputs).expect("prompt")
        };
        let first = plan();
        assert!(first.contains(&format!("- {OUTBOUND_PRIVACY_ENTRY_NAME}：")));
        assert!(!first.contains("factory-guidance-x"));

        state.registry.upsert_imported_skill(
            String::from("factory-guidance-x"),
            String::from("工具處理 X 時適用"),
            String::from("prompt"),
            String::from("X_FULL_METHOD_TEXT"),
            None,
            crate::model::SkillOrigin::User,
        );
        let mut all = state.registry.list_imported_skills();
        all.push(crate::model::ImportedSkill {
            name: String::from("factory-guidance-quarantined"),
            description: String::from("隔離中"),
            content: String::from("Q_TEXT"),
            quarantined: true,
            ..Default::default()
        });
        all.push(crate::model::ImportedSkill {
            name: String::from("factory-guidance-personal"),
            description: String::from("個人"),
            content: String::from("P_TEXT"),
            owner_agent_id: Some(String::from("discord_user_1")),
            ..Default::default()
        });
        state.registry.replace_imported_skills(all);
        let second = plan();
        assert!(second.contains("- factory-guidance-x：工具處理 X 時適用"));
        let x_path =
            crate::factory::store::job_guidance_dir(&dir, &job.id).join("factory-guidance-x.md");
        let x_path = std::path::absolute(x_path).expect("abs");
        assert!(second.contains(&format!("全文：{}", x_path.to_string_lossy())));
        assert_eq!(
            std::fs::read_to_string(&x_path).expect("x.md"),
            "X_FULL_METHOD_TEXT"
        );
        assert!(!second.contains("X_FULL_METHOD_TEXT"), "全文只在檔案裡");
        assert!(!second.contains("factory-guidance-quarantined"));
        assert!(!second.contains("factory-guidance-personal"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_and_review_inject_exactly_the_cited_entry_snapshot() {
        let mut job = sample_job();
        job.status = JobStatus::Building;
        let card: TaskCard = serde_json::from_value(json!({
            "goal": "g",
            "program": {"name": "x", "purpose": "p", "params": []},
        }))
        .expect("card");
        job.task_card = Some(card.clone());
        let build = compose_prompt(Gate::Build, &job, &PromptInputs::default()).expect("build");
        assert!(!build.contains("任務卡引用的方法條目"));
        assert!(!build.contains("方法條目：對外隱私"));
        assert!(build.contains("宣告等級：0（無痕）"), "隱私資料行照舊");
        let inputs = PromptInputs {
            run_js: Some(crate::factory::harness::compose_run_js("emit(1);")),
            ..PromptInputs::default()
        };
        job.status = JobStatus::Reviewing;
        let review = compose_prompt(Gate::Review, &job, &inputs).expect("review");
        assert!(!review.contains("### 任務卡引用的方法條目"));
        assert!(!review.contains("方法條目：對外隱私"));

        job.guidance_snapshot = vec![GuidanceEntry {
            name: String::from("factory-guidance-x"),
            description: String::from("X 時適用"),
            content: String::from("X_SNAPSHOT_TEXT"),
            path: String::from("/abs/x.md"),
        }];
        job.status = JobStatus::Building;
        let build = compose_prompt(Gate::Build, &job, &PromptInputs::default()).expect("build");
        assert_eq!(build.matches("X_SNAPSHOT_TEXT").count(), 1);
        assert!(build.contains("#### 條目：factory-guidance-x"));
        assert!(!build.contains("方法條目：對外隱私"));
        job.status = JobStatus::Reviewing;
        let review = compose_prompt(Gate::Review, &job, &inputs).expect("review");
        assert_eq!(review.matches("X_SNAPSHOT_TEXT").count(), 1);
        assert!(review.contains("R9 依此審查"));
    }

    #[test]
    fn review_checklist_r9_is_generic() {
        let r9 = REVIEW_CHECKLIST
            .lines()
            .find(|line| line.starts_with("- R9"))
            .expect("R9");
        assert!(r9.contains("任務卡引用的方法條目"), "{r9}");
        assert!(!r9.contains("隱私"), "{r9}");
    }

    #[test]
    fn build_and_review_prompts_carry_the_declared_privacy_level() {
        let mut job = sample_job();
        job.status = JobStatus::Building;
        let mut card: TaskCard = serde_json::from_value(json!({
            "goal": "g",
            "program": {"name": "x", "purpose": "p", "params": []},
        }))
        .expect("card");
        card.privacy.reason = String::from("公開 API");
        card.privacy.observed_identifiers = vec![String::from("VISITOR_VALUE_123")];
        card.guidance_used = vec![String::from(OUTBOUND_PRIVACY_ENTRY_NAME)];
        job.task_card = Some(card.clone());
        job.guidance_snapshot = vec![privacy_entry()];
        let build = compose_prompt(Gate::Build, &job, &PromptInputs::default()).expect("build");
        for needle in [
            "方法條目：對外隱私",
            "宣告等級：0（無痕）",
            "理由：公開 API",
            "privacy.observedIdentifiers：1 個",
            "請求只帶 params 的任務條件",
            "對外請求一律用 fetch",
            r#"const __PRIVACY = Object.freeze({"level":0"#,
        ] {
            assert!(build.contains(needle), "建置提示缺「{needle}」");
        }
        assert_eq!(build.matches("方法條目：對外隱私").count(), 1, "單一插入點");

        card.privacy = Privacy {
            level: PRIVACY_ROTATING,
            reason: String::from("來源要求同一位訪客"),
            identity_name: Some(String::from("visitor")),
            max_age_days: Some(7),
            observed_identifiers: Vec::new(),
        };
        job.task_card = Some(card.clone());
        let build = compose_prompt(Gate::Build, &job, &PromptInputs::default()).expect("build");
        for needle in [
            "宣告等級：1（輪換身分）",
            "await rotatingIdentity('visitor', 7, create)",
            r#""identityName":"visitor""#,
        ] {
            assert!(build.contains(needle), "建置提示缺「{needle}」");
        }

        job.status = JobStatus::Reviewing;
        let inputs = PromptInputs {
            run_js: Some(crate::factory::harness::compose_run_js_with(
                "emit(1);",
                &card.privacy,
            )),
            ..PromptInputs::default()
        };
        let review = compose_prompt(Gate::Review, &job, &inputs).expect("review");
        for needle in [
            "R9 方法條目",
            "R1–R9",
            "方法條目：對外隱私",
            "### 任務卡宣告的隱私設定\n",
            "宣告等級：1（輪換身分）",
            "rotatingIdentity('visitor', 7, create)",
        ] {
            assert!(review.contains(needle), "安全審查提示缺「{needle}」");
        }
        assert_eq!(
            review.matches("方法條目：對外隱私").count(),
            1,
            "只有引用條目的快照"
        );
    }
}

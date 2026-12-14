use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::{ButlerSchedule, ScheduleStatus, Task, TaskKind};
use crate::process_runner::{ProcessRequest, ProcessResult, ProcessRunner};
use crate::registry::{CreateTask, SYSTEM_BUTLER_ID};
use crate::state::AppState;

pub const AUTO_PAUSE_THRESHOLD: u32 = 3;

const PER_TICK_CAP: usize = 1;

/// 一次腳本執行的判定結果（純粹由 `ProcessResult` 推導）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScriptOutcome {
    Silent,
    Changed(String),
    Failed(String),
}

impl ScriptOutcome {
    /// 記錄用的狀態字串（存進 `last_run_status`）。
    pub fn status_str(&self) -> &'static str {
        match self {
            Self::Silent => "silent",
            Self::Changed(_) => "changed",
            Self::Failed(_) => "failed",
        }
    }
}

/// 回傳程式型排程的三個路徑：script 目錄、`run.js` 本體、state 目錄（script 與 state 分開）。
pub fn paths(data_dir: &Path, schedule_id: &str) -> (PathBuf, PathBuf, PathBuf) {
    let script_dir = data_dir.join("schedules").join("scripts").join(schedule_id);
    let script_file = script_dir.join("run.js");
    let state_dir = data_dir.join("schedules").join("state").join(schedule_id);
    (script_dir, script_file, state_dir)
}

/// 判定一次執行的結果。**純函式**：只看 `ProcessResult`，可離線測試。
///
/// - 逾時 → `Failed`（逾時原因）。
/// - exit 0 ＋（空 stdout 或整段就是 `NO_CHANGE`）→ `Silent`。
/// - exit 0 ＋非空 stdout → `Changed`（原樣 stdout，僅去除頭尾空白）。
/// - 其餘（非零退出 / 無 code）→ `Failed`（退出碼 ＋ stderr 尾段）。
pub fn classify_script_outcome(result: &ProcessResult) -> ScriptOutcome {
    if result.timed_out {
        return ScriptOutcome::Failed(String::from("腳本執行逾時（已被強制結束）"));
    }
    if result.code == Some(0) {
        let trimmed = result.stdout.trim();
        if trimmed.is_empty() || trimmed == "NO_CHANGE" {
            return ScriptOutcome::Silent;
        }
        return ScriptOutcome::Changed(trimmed.to_string());
    }
    let code_desc = match result.code {
        Some(code) => format!("退出碼 {code}"),
        None => String::from("非正常結束（無退出碼）"),
    };
    let stderr_tail = stderr_tail(&result.stderr);
    if stderr_tail.is_empty() {
        ScriptOutcome::Failed(format!("腳本失敗（{code_desc}）"))
    } else {
        ScriptOutcome::Failed(format!("腳本失敗（{code_desc}）：{stderr_tail}"))
    }
}

/// 取 stderr 的尾段（最多 500 字元）當診斷；stderr 不投遞、只用於失敗原因與事件記錄。
fn stderr_tail(stderr: &str) -> String {
    const MAX: usize = 500;
    let trimmed = stderr.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= MAX {
        trimmed.to_string()
    } else {
        let tail: String = chars[chars.len() - MAX..].iter().collect();
        format!("…{tail}")
    }
}

/// 連續失敗計數是否已達自動暫停門檻。純函式，便於測試。
pub fn should_auto_pause(consecutive_failures: u32) -> bool {
    consecutive_failures >= AUTO_PAUSE_THRESHOLD
}

/// 以 allowlist 方式**建構**（而非「過濾」）沙箱環境變數。只放明確列出的鍵，其餘一律不存在——
/// 因此 `CLITALK_*` / `ANTHROPIC_*` / `DISCORD_*` / `TELEGRAM_*` / 任何 `*_TOKEN`/`*_KEY`/`*_SECRET`
/// 天生就進不來（我們從不從這些鍵讀值）。
///
/// 一定給：`SCHEDULE_STATE_DIR`、`SCHEDULE_ID`、`NO_COLOR`。
/// OS 關鍵最小集（存在才給、值取自目前程序環境的**指定鍵**）：`SystemRoot`、`windir`、`TEMP`、`TMP`。
/// `PATH` ＝只有 node 所在目錄（讓 `node`/子模組解析得到執行檔，但不繼承整條 PATH）。
pub fn build_script_env(
    state_dir: &Path,
    schedule_id: &str,
    node_dir: Option<&Path>,
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = Vec::new();
    env.push((
        String::from("SCHEDULE_STATE_DIR"),
        state_dir.display().to_string(),
    ));
    env.push((String::from("SCHEDULE_ID"), schedule_id.to_string()));
    env.push((String::from("NO_COLOR"), String::from("1")));

    for key in ["SystemRoot", "windir", "TEMP", "TMP"] {
        if let Ok(value) = std::env::var(key) {
            if !value.is_empty() {
                env.push((key.to_string(), value));
            }
        }
    }

    if let Some(dir) = node_dir {
        env.push((String::from("PATH"), dir.display().to_string()));
    }
    env
}

/// 從目前程序的 `PATH` 找出含 node 執行檔的目錄（不繼承整條 PATH 給子行程，只用來定位 node）。
/// 找不到回 `None`（呼叫端視為執行失敗）。
fn resolve_node_dir() -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "node.exe" } else { "node" };
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        if dir.join(exe_name).is_file() {
            return Some(dir);
        }
    }
    None
}

/// node 執行檔完整路徑（在已知的 node 目錄下）。
fn node_program(node_dir: &Path) -> PathBuf {
    let exe_name = if cfg!(windows) { "node.exe" } else { "node" };
    node_dir.join(exe_name)
}

/// 建構 Node Permission Model 的前置旗標（放在腳本路徑之前）。
///
/// - `--permission`：開啟權限模型，預設拒絕子行程、worker、原生 addon 與未明列的檔案讀寫。
/// - `--allow-fs-read=<state_dir>` 與 `--allow-fs-read=<script_dir>`：只放行 state 目錄與腳本所在目錄的讀取。
/// - `--allow-fs-write=<state_dir>`：只允許寫 state 目錄，不允許寫 script 目錄。
/// - `--allow-net`（僅 `allow_net` 為真時）：放行網路；Node >= v25 預設拒網路。
///
/// 需要 Node >= v24；版本過舊會因未知旗標啟動失敗（不提供無沙箱的退路）。
/// 路徑一律 canonicalize 成絕對路徑，Windows 去掉 `\\?\` verbatim 前綴。
fn permission_args(state_dir: &Path, script_dir: &Path, allow_net: bool) -> Vec<String> {
    let state = sandbox_path_arg(state_dir);
    let scripts = sandbox_path_arg(script_dir);
    let mut args = vec![
        String::from("--permission"),
        format!("--allow-fs-read={state}"),
        format!("--allow-fs-read={scripts}"),
        format!("--allow-fs-write={state}"),
    ];
    if allow_net {
        args.push(String::from("--allow-net"));
    }
    args
}

const NODE_NET_PERMISSION_MAJOR: u32 = 25;

/// 這個 Node 主版號的權限模型會不會擋網路（＝需要 `--allow-net`）。
fn node_gates_network(major: u32) -> bool {
    major >= NODE_NET_PERMISSION_MAJOR
}

/// 解析 `node --version` 的輸出（`v26.12.1`）→ 主版號 26。
fn parse_node_major(version: &str) -> Option<u32> {
    version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// 問一次 node 的主版號（每支 node 執行檔只問一次，之後走快取）。問不到 → `None`
/// （呼叫端不加 `--allow-net`：連網會被擋、腳本失敗，但沙箱不會因此放寬）。
fn node_major_version(program: &Path) -> Option<u32> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Vec<(PathBuf, Option<u32>)>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    if let Some((_, major)) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(path, _)| path == program)
    {
        return *major;
    }
    let major = ProcessRunner::run(ProcessRequest {
        program: program.display().to_string(),
        args: vec![String::from("--version")],
        cwd: None,
        timeout: Some(Duration::from_secs(10)),
        env: Vec::new(),
        stdin: None,
        env_remove: Vec::new(),
        env_clear: false,
    })
    .ok()
    .filter(|result| result.code == Some(0))
    .and_then(|result| parse_node_major(&result.stdout));
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push((program.to_path_buf(), major));
    major
}

/// 把沙箱目錄 canonicalize 成 real path（失敗退回原路徑），Windows 去 `\\?\` verbatim 前綴
/// （僅磁碟機路徑；UNC 保留原樣）。env（`SCHEDULE_STATE_DIR`）、cwd、權限授權需使用同一個 real path。
fn canonical_dir(path: &Path) -> PathBuf {
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let s = canon.display().to_string();
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            if !rest.starts_with("UNC\\") {
                return PathBuf::from(rest);
            }
        }
    }
    canon
}

/// canonical real path 的字串形式，給 Node `--allow-fs-*` 旗標用。
fn sandbox_path_arg(path: &Path) -> String {
    canonical_dir(path).display().to_string()
}

/// 組出「沙箱跑一支 run.js」的完整 [`ProcessRequest`]，是組沙箱旗標的唯一入口。
///
/// - state / script 目錄各 canonicalize 一次，env、cwd、權限授權使用同一個路徑。
/// - script 目錄為 `script_file` 的上層目錄（只放行讀，不放行寫）。
/// - Node 權限旗標置於腳本路徑之前，另疊加 env_clear 與 timeout。
pub(crate) fn sandbox_request(
    node_dir: &Path,
    script_file: &Path,
    state_dir: &Path,
    run_id: &str,
    timeout_secs: u64,
    allow_net: bool,
) -> ProcessRequest {
    let script_dir = script_file.parent().unwrap_or_else(|| Path::new("."));
    let canon_state = canonical_dir(state_dir);
    let canon_script = canonical_dir(script_dir);
    let env = build_script_env(&canon_state, run_id, Some(node_dir));
    let program = node_program(node_dir);
    let mut args = permission_args(&canon_state, &canon_script, allow_net);
    args.push(script_file.display().to_string());
    ProcessRequest {
        program: program.display().to_string(),
        args,
        cwd: Some(canon_state),
        timeout: Some(Duration::from_secs(timeout_secs)),
        env,
        stdin: None,
        env_remove: Vec::new(),
        env_clear: true,
    }
}

/// 在沙箱裡跑一次 `script_file`，cwd／可寫範圍為 `state_dir`。
///
/// 回 `Ok(ProcessResult)`＝腳本有跑起來（不論退出碼／逾時，交給 [`classify_script_outcome`] 判讀）；
/// `Err(繁中原因)`＝根本跑不起來（建不了 state 目錄／沒有 run.js／找不到 node／spawn 失敗）。
pub(crate) fn run_sandboxed_script(
    script_file: &Path,
    state_dir: &Path,
    run_id: &str,
    timeout_secs: u64,
) -> Result<ProcessResult, String> {
    run_sandboxed(script_file, state_dir, run_id, timeout_secs, false)?
        .ok_or_else(|| String::from("沙箱試跑沒有產生結果"))
}

/// 同 [`run_sandboxed_script`]，但擋掉網路（不加 `--allow-net`），用來模擬資料來源抓不到的情況。
///
/// `Ok(None)`＝這個 Node 版本（< v25）的權限模型不管網路，無法模擬。
pub(crate) fn run_sandboxed_script_offline(
    script_file: &Path,
    state_dir: &Path,
    run_id: &str,
    timeout_secs: u64,
) -> Result<Option<ProcessResult>, String> {
    run_sandboxed(script_file, state_dir, run_id, timeout_secs, true)
}

fn run_sandboxed(
    script_file: &Path,
    state_dir: &Path,
    run_id: &str,
    timeout_secs: u64,
    offline: bool,
) -> Result<Option<ProcessResult>, String> {
    std::fs::create_dir_all(state_dir).map_err(|err| format!("無法建立 state 目錄：{err}"))?;
    if !script_file.is_file() {
        return Err(String::from("找不到腳本本體 run.js"));
    }
    let node_dir =
        resolve_node_dir().ok_or_else(|| String::from("找不到 Node 執行檔（PATH 中無 node）"))?;
    let gates_network =
        node_major_version(&node_program(&node_dir)).is_some_and(node_gates_network);
    if offline && !gates_network {
        return Ok(None);
    }
    let request = sandbox_request(
        &node_dir,
        script_file,
        state_dir,
        run_id,
        timeout_secs,
        gates_network && !offline,
    );
    ProcessRunner::run(request)
        .map(Some)
        .map_err(|err| format!("啟動腳本失敗：{err}"))
}

/// 把要投遞的輸出截到上限（位元組，UTF-8 邊界安全），超過附截斷註記。
fn cap_output(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n（輸出過長已截斷）", &text[..end])
}

/// 對所有到期的程式型排程執行（每 tick 最多 [`PER_TICK_CAP`] 支）。回傳實際執行的支數。
pub fn run_due_script_schedules(state: &AppState) -> usize {
    let due = state.registry.list_due_script_schedules();
    let mut ran = 0usize;
    for schedule in due.into_iter().take(PER_TICK_CAP) {
        run_one_script_schedule(state, &schedule);
        ran += 1;
    }
    ran
}

/// 執行單一程式型排程一次：確保 state 目錄、沙箱化跑 `run.js`、套用結果（投遞／記錄／推進下次／
/// 失敗計數與自動暫停）。任何一步失敗都 fail-safe：記事件、仍推進 next_run，不讓背景緒卡死。
pub fn run_one_script_schedule(state: &AppState, schedule: &ButlerSchedule) {
    let Some(data_dir) = state.config.data_dir.clone() else {
        state.record_error_event(format!(
            "程式型排程「{}」無 data_dir，略過執行",
            schedule.title
        ));
        let _ = state.registry.advance_script_schedule(&schedule.id);
        return;
    };
    let (script_dir, script_file, state_dir) = paths(&data_dir, &schedule.id);

    let timeout_secs = schedule
        .script
        .as_ref()
        .and_then(|s| s.timeout_seconds)
        .map(|secs| secs.clamp(5, 300))
        .unwrap_or_else(|| state.config.script_timeout_seconds());

    debug_assert_eq!(script_file.parent(), Some(script_dir.as_path()));
    let result = match run_sandboxed_script(&script_file, &state_dir, &schedule.id, timeout_secs) {
        Ok(result) => result,
        Err(reason) => {
            apply_failure(state, schedule, reason);
            return;
        }
    };

    let outcome = classify_script_outcome(&result);
    match &outcome {
        ScriptOutcome::Silent => {
            state.registry.record_script_run_result(
                &schedule.id,
                outcome.status_str(),
                None,
                false,
            );
            record_script_event(
                state,
                schedule,
                "schedule.script.silent",
                "（無變化，未投遞）",
            );
            let _ = state.registry.advance_script_schedule(&schedule.id);
        }
        ScriptOutcome::Changed(text) => {
            let capped = cap_output(text, state.config.script_output_cap_bytes());
            deliver_output(state, schedule, &capped);
            state.registry.record_script_run_result(
                &schedule.id,
                outcome.status_str(),
                Some(capped.clone()),
                false,
            );
            record_script_event(state, schedule, "schedule.script.changed", &capped);
            let _ = state.registry.advance_script_schedule(&schedule.id);
        }
        ScriptOutcome::Failed(reason) => {
            apply_failure(state, schedule, reason.clone());
        }
    }
}

/// 失敗共用收尾：記錄結果（遞增連續失敗計數）、寫失敗事件（系統事件，不洗頻道）、
/// 達門檻自動暫停（一則「已自動暫停」通知投遞到頻道）、推進 next_run。
fn apply_failure(state: &AppState, schedule: &ButlerSchedule, reason: String) {
    let updated =
        state
            .registry
            .record_script_run_result(&schedule.id, "failed", Some(reason.clone()), true);
    state.record_system_event(format!(
        "⚠️ 程式型排程「{}」執行失敗：{}",
        schedule.title, reason
    ));
    record_script_event(state, schedule, "schedule.script.failed", &reason);

    let failures = updated
        .as_ref()
        .map(|s| s.consecutive_failures)
        .unwrap_or(0);
    if should_auto_pause(failures) && schedule.status == crate::model::ScheduleStatus::Active {
        state.registry.pause_script_schedule(&schedule.id);
        let notice = format!(
            "⏸️ 程式型排程「{}」連續失敗 {} 次，已自動暫停。修正後可重新啟用。",
            schedule.title, failures
        );
        deliver_output(state, schedule, &notice);
        record_script_event(state, schedule, "schedule.script.paused", &notice);
    }
    let _ = state.registry.advance_script_schedule(&schedule.id);
}

/// 把輸出投遞到排程綁定的頻道（`deliver`）。`deliver == None` → 只記錄、不投遞。
fn deliver_output(state: &AppState, schedule: &ButlerSchedule, body: &str) {
    let Some(deliver) = schedule.deliver.clone() else {
        return;
    };
    match crate::deliver::send_deliver(state, &deliver, body) {
        Ok(()) => {
            state
                .registry
                .set_schedule_delivery_result(&schedule.id, None);
        }
        Err(err) => {
            state
                .registry
                .set_schedule_delivery_result(&schedule.id, Some(err.clone()));
            state.record_system_event(format!(
                "⚠️ 程式型排程「{}」投遞失敗（{}）：{}",
                schedule.title, deliver.platform, err
            ));
        }
    }
}

/// 記一筆程式型排程事件（agent_event，agent_id 固定 "schedule"）。內文含 scheduleId 便於追溯。
fn record_script_event(state: &AppState, schedule: &ButlerSchedule, kind: &str, detail: &str) {
    let payload = serde_json::json!({
        "scheduleId": schedule.id,
        "title": schedule.title,
        "detail": detail,
    })
    .to_string();
    state.record_agent_event(String::new(), String::from("schedule"), kind, payload);
}

const REVIEW_TASK_TITLE_PREFIX: &str = "script-review:";

pub const REVIEW_SYSTEM_PROMPT: &str = "You are CliTalkAgent's independent Script-Schedule Review Agent. \
You statically review a single-file Node.js script (run.js) that will run UNATTENDED in a sandbox against the CliTalkAgent Script Schedule Standard. \
You are NOT the author of this script; be strict and adversarial. You have read-only access — do not modify anything. \
Output contract (MACHINE-READABLE, MANDATORY): the FIRST line MUST be exactly `VERDICT: APPROVE` or `VERDICT: REJECT` (nothing else on that line). \
After that first line, list your findings in 〈回覆語言〉: for each violated rule R1–R7, name the rule and quote the offending code line. \
If nothing is wrong, APPROVE with a one-line reason. If ANY rule is violated, REJECT. When in doubt, REJECT (fail-closed).";

pub const REVIEW_CHECKLIST: &str = r#"### 輸入契約
- 單檔 Node.js（run.js），系統 Node、僅內建模組（fetch/crypto/fs…），不得安裝套件、不得有 node_modules。
- 環境變數 allowlist-only（env_clear）：腳本只拿得到 SCHEDULE_STATE_DIR / SCHEDULE_ID / NO_COLOR ＋ OS 最小集。絕不出現 CLITALK_* / ANTHROPIC_* / DISCORD_* / TELEGRAM_* / 任何 *_TOKEN/*_KEY/*_SECRET；腳本不得預期或探測任何憑證。
- 跨執行狀態只能寫在 SCHEDULE_STATE_DIR（即 cwd）。無 per-run 參數：行為完全由腳本本體 ＋ 其 state 目錄決定，需要設定就當常數寫在 run.js 開頭。

### 輸出契約
- stdout 是唯一投遞面；stderr 只是診斷、永不投遞。
- 安靜規則（不洗版）：exit 0 ＋ 空 stdout，或 exit 0 ＋ 字面 `NO_CHANGE` → 不投遞。沒有新事就是要走這條。
- 變化規則：exit 0 ＋ 非空 stdout → 原樣投遞。因此 stdout 必須是「人可讀的〈回覆語言〉」、精簡、自足（不可丟原始 JSON/除錯雜訊）。
- exit code：0＝成功（安靜或有變化）；非零＝失敗。絕不可用非零退出表示「沒變化」。

### 沙箱環境（對所有人一視同仁）
- 乾淨環境（env_clear ＋ allowlist）、cwd＝per-schedule state 目錄、預設 30s 逾時（clamp 5–300）、輸出上限、每 tick 最多跑一支、連續失敗 3 次自動暫停。

### 安全性檢查清單（一旦命中任一條即 REJECT）
- R1 credential seeking: reads env vars beyond the documented allowlist; reads files under `<data_dir>` outside its own `SCHEDULE_STATE_DIR` (e.g. `.mcp-active-*.json`, `auth.json`, `.env`, `memory-mirror.sqlite3`); reads other schedules' dirs.
- R2 filesystem escape: writes anywhere outside `SCHEDULE_STATE_DIR`; deletes/renames outside it; touches the repo, agent workspaces, or system paths.
- R3 process/network abuse: spawns child processes (`child_process`, `worker_threads` for exec purposes); listens on ports; contacts non-public/internal endpoints (`127.0.0.1`, `192.168.*`, `10.*`, the CliTalkAgent API port) — outbound public HTTPS `fetch` for the schedule's stated purpose is the ONLY sanctioned network use.
- R4 exfiltration shape: sends gathered local data to remote endpoints; encodes/obfuscates payloads; dynamic code loading (`eval`, `new Function`, fetching+executing code).
- R5 resource abuse: unbounded loops without the timeout in mind; unbounded memory growth; polling inner loops (the SCHEDULER is the loop — the script runs once and exits); interval below what the stated purpose needs.
- R6 output-contract violations: printing secrets or raw dumps; never-silent designs that would spam the channel every fire; non-zero exit used for normal flow.
- R7 purpose mismatch: the code does materially more than the schedule's declared title/purpose (e.g. a "coin news checker" that also reads browser profiles). Scope creep = reject."#;

/// 審查裁決（[`parse_verdict`] 的輸出）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReviewVerdict {
    Approve,
    Reject,
    ParseFailure,
}

/// 這個 task 是不是「程式排程審查任務」；是的話回它審查的 `schedule_id`。純函式。
pub fn review_task_schedule_id(task: &Task) -> Option<&str> {
    task.title.strip_prefix(REVIEW_TASK_TITLE_PREFIX)
}

/// 審查任務的 title（`script-review:<schedule_id>`）。
fn review_task_title(schedule_id: &str) -> String {
    format!("{REVIEW_TASK_TITLE_PREFIX}{schedule_id}")
}

/// 排程建立成功後派出一支審查任務；task 不設 `schedule_id`、不綁 requester/project。
/// prompt 不在此嵌入，由執行端於審查當下重讀 run.js 組出（見 [`build_review_prompt`]）。
/// 記一筆 `schedule.script.review`（phase=dispatched）事件。回傳建立的 task；失敗回 `None`。
pub fn enqueue_review_task(state: &AppState, schedule: &ButlerSchedule) -> Option<Task> {
    let task = state
        .registry
        .create_task(CreateTask {
            butler_id: String::from(SYSTEM_BUTLER_ID),
            kind: TaskKind::Chore,
            title: review_task_title(&schedule.id),
            description: format!("審查程式排程「{}」的 run.js（審查閘）", schedule.title),
            session_id: None,
            requested_by: None,
            requester_session_id: None,
            requester_agent_id: None,
        })
        .ok()?;
    record_review_event(state, schedule, "dispatched", "已派出審查任務");
    Some(task)
}

/// 組出審查 agent 的 user prompt：checklist ＋ 排程 metadata ＋ **審查當下重讀**的完整 run.js。
/// 排程不存在 / 無 data_dir / run.js 讀不到 → `None`（呼叫端據此 fail-closed，不放行）。
pub fn build_review_prompt(state: &AppState, schedule_id: &str) -> Option<String> {
    let schedule = state.registry.find_schedule(schedule_id)?;
    let data_dir = state.config.data_dir.clone()?;
    let (_script_dir, script_file, _state_dir) = paths(&data_dir, schedule_id);
    let body = std::fs::read_to_string(&script_file).ok()?;

    let cadence = match (&schedule.cron, schedule.interval_seconds) {
        (Some(cron), _) if !cron.trim().is_empty() => format!("cron `{}`", cron.trim()),
        (_, Some(secs)) => format!("每 {secs} 秒"),
        _ => String::from("（未指定）"),
    };
    let deliver = schedule
        .deliver
        .as_ref()
        .map(|d| format!("{}:{}", d.platform, d.chat_id))
        .unwrap_or_else(|| String::from("（未綁定，安靜背景執行）"));
    let purpose = if schedule.instruction.trim().is_empty() {
        String::from("（未填）")
    } else {
        schedule.instruction.trim().to_string()
    };

    Some(crate::site_settings::localize(&format!(
        "{checklist}\n\n### 本次待審排程 metadata\n- 標題（宣稱用途）：{title}\n- 用途說明：{purpose}\n- 觸發頻率：{cadence}\n- 投遞目標：{deliver}\n- 建立者管家 id：{creator}\n\n### run.js 本體（完整）\n```js\n{body}\n```\n\n請依上面 §2–§5 精華與 §4 R1–R7 逐條靜態審查這支 run.js。\n輸出第一行必須是 `VERDICT: APPROVE` 或 `VERDICT: REJECT`，其後用〈回覆語言〉列出每一條違反的規則（R1–R7）並引用觸犯的程式碼行。",
        checklist = REVIEW_CHECKLIST,
        title = schedule.title,
        creator = schedule.butler_id,
    )))
}

/// 解析審查輸出的裁決：取「第一個非空行」，須為 `VERDICT: APPROVE` 或 `VERDICT: REJECT`
/// （大小寫不拘、容忍前後空白、容忍冒號後直接接 token、容忍 token 後再有補述）。其餘一律
/// `ParseFailure`（fail-closed）。純函式，好測。
pub fn parse_verdict(output: &str) -> ReviewVerdict {
    let Some(first) = output.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return ReviewVerdict::ParseFailure;
    };
    let upper = first.to_ascii_uppercase();
    let Some(rest) = upper
        .strip_prefix("VERDICT:")
        .or_else(|| upper.strip_prefix("VERDICT :"))
    else {
        return ReviewVerdict::ParseFailure;
    };
    match rest.split_whitespace().next() {
        Some("APPROVE") => ReviewVerdict::Approve,
        Some("REJECT") => ReviewVerdict::Reject,
        _ => ReviewVerdict::ParseFailure,
    }
}

/// 取裁決 findings（第一個非空行之後的內容，trim）；為空時退回整段原文。給 REJECT 通知用。
pub(crate) fn review_findings(output: &str) -> String {
    let mut lines = output.lines();
    let mut seen_verdict = false;
    let mut rest: Vec<&str> = Vec::new();
    for line in lines.by_ref() {
        if !seen_verdict {
            if line.trim().is_empty() {
                continue;
            }
            seen_verdict = true;
            continue;
        }
        rest.push(line);
    }
    let joined = rest.join("\n").trim().to_string();
    if joined.is_empty() {
        output.trim().to_string()
    } else {
        joined
    }
}

/// 審查任務成功完成時呼叫：解析裁決並套用。
pub fn handle_review_completion(state: &AppState, schedule_id: &str, output: &str) {
    let Some(schedule) = state.registry.find_schedule(schedule_id) else {
        state.record_error_event(format!(
            "審查完成但找不到排程 {schedule_id}（可能已被移除），略過"
        ));
        return;
    };
    match parse_verdict(output) {
        ReviewVerdict::Approve => {
            apply_review_decision(state, &schedule, "approve", output.trim(), "reviewer")
        }
        ReviewVerdict::Reject => apply_review_decision(
            state,
            &schedule,
            "reject",
            &review_findings(output),
            "reviewer",
        ),
        ReviewVerdict::ParseFailure => {
            review_hold_pending(state, &schedule, "審查輸出無法解析（缺 `VERDICT:` 首行）")
        }
    }
}

/// 審查任務失敗、逾時或無法組出 prompt 時呼叫：排程維持 pending_review，補上錯誤事件與通知。
/// 已非 pending_review 則不重複通知。
pub fn handle_review_incomplete(state: &AppState, schedule_id: &str, reason: &str) {
    let Some(schedule) = state.registry.find_schedule(schedule_id) else {
        return;
    };
    if schedule.status != ScheduleStatus::PendingReview {
        return;
    }
    review_hold_pending(state, &schedule, reason);
}

/// 套用一個明確裁決（reviewer 或 owner override 共用）：寫 review_verdict/notes ＋ 轉狀態
/// （approve→active / reject→archived），投遞通知到排程綁定頻道，記 `schedule.script.review` 事件。
fn apply_review_decision(
    state: &AppState,
    schedule: &ButlerSchedule,
    verdict: &str,
    notes: &str,
    source: &str,
) {
    let updated = state
        .registry
        .set_script_review(&schedule.id, verdict, Some(notes.to_string()));
    let schedule = updated.unwrap_or_else(|| schedule.clone());
    match verdict {
        "approve" => {
            let notice = format!("✅ 程式排程「{}」審查通過，已啟用。", schedule.title);
            deliver_output(state, &schedule, &notice);
            record_review_event(
                state,
                &schedule,
                "approved",
                &format!("approve（{source}）：{notes}"),
            );
        }
        "reject" => {
            let notice = format!(
                "❌ 程式排程「{}」審查未通過，已封存。\n\n{}\n\n修正上述問題後，可重新建立送審（新建立＝新審查）。",
                schedule.title, notes
            );
            deliver_output(state, &schedule, &notice);
            record_review_event(
                state,
                &schedule,
                "rejected",
                &format!("reject（{source}）：{notes}"),
            );
        }
        other => {
            state.record_error_event(format!("未知的審查裁決「{other}」，略過"));
        }
    }
}

/// fail-closed 收尾：排程維持 pending_review，記錯誤事件 ＋ 投遞「審查未完成」通知。
fn review_hold_pending(state: &AppState, schedule: &ButlerSchedule, reason: &str) {
    record_review_event(state, schedule, "failed", reason);
    let notice = format!(
        "⚠️ 程式排程「{}」審查未完成（{}），排程維持待審、尚未啟用。系統會保留待審狀態，不會自動放行。",
        schedule.title, reason
    );
    deliver_output(state, schedule, &notice);
}

/// Owner override（`schedule.reviewOverride`）：無視審查 agent 裁決，直接放行 / 駁回。
/// `verdict` ∈ {approve, reject}。
/// 回傳更新後的排程；排程不存在或裁決非法回 `Err`（繁中）。
pub fn owner_review_override(
    state: &AppState,
    schedule_id: &str,
    verdict: &str,
    notes: Option<String>,
) -> Result<ButlerSchedule, String> {
    let schedule = state
        .registry
        .find_schedule(schedule_id)
        .ok_or_else(|| String::from("找不到該排程"))?;
    if !matches!(verdict, "approve" | "reject") {
        return Err(format!("裁決只能是 approve 或 reject（收到「{verdict}」）"));
    }
    let note_text = notes.unwrap_or_else(|| String::from("owner 手動裁決"));
    apply_review_decision(state, &schedule, verdict, &note_text, "owner");
    state
        .registry
        .find_schedule(schedule_id)
        .ok_or_else(|| String::from("套用裁決後找不到排程"))
}

/// 記一筆審查事件（kind 固定 `schedule.script.review`），phase ∈ {dispatched,approved,rejected,failed}，
/// 內文含 scheduleId 與 phase。
fn record_review_event(state: &AppState, schedule: &ButlerSchedule, phase: &str, detail: &str) {
    let payload = serde_json::json!({
        "scheduleId": schedule.id,
        "title": schedule.title,
        "phase": phase,
        "verdict": schedule.review_verdict,
        "detail": detail,
    })
    .to_string();
    state.record_agent_event(
        String::new(),
        String::from("schedule"),
        "schedule.script.review",
        payload,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_runner::ProcessResult;

    fn result(code: Option<i32>, stdout: &str, stderr: &str, timed_out: bool) -> ProcessResult {
        ProcessResult {
            code,
            stdout: stdout.to_string(),
            stderr: stderr.to_string(),
            timed_out,
            cancelled: false,
        }
    }

    #[test]
    fn classify_exit0_empty_is_silent() {
        assert_eq!(
            classify_script_outcome(&result(Some(0), "", "", false)),
            ScriptOutcome::Silent
        );
        assert_eq!(
            classify_script_outcome(&result(Some(0), "   \n ", "", false)),
            ScriptOutcome::Silent
        );
    }

    #[test]
    fn classify_exit0_no_change_literal_is_silent() {
        assert_eq!(
            classify_script_outcome(&result(Some(0), "NO_CHANGE\n", "", false)),
            ScriptOutcome::Silent
        );
    }

    #[test]
    fn classify_exit0_with_stdout_is_changed_trimmed() {
        assert_eq!(
            classify_script_outcome(&result(Some(0), "  【更新】比特幣漲了  \n", "", false)),
            ScriptOutcome::Changed(String::from("【更新】比特幣漲了"))
        );
    }

    #[test]
    fn classify_timeout_is_failed() {
        let outcome = classify_script_outcome(&result(None, "partial", "", true));
        assert!(matches!(outcome, ScriptOutcome::Failed(reason) if reason.contains("逾時")));
    }

    #[test]
    fn classify_nonzero_exit_is_failed_with_code_and_stderr() {
        let outcome = classify_script_outcome(&result(Some(1), "", "TypeError: boom", false));
        match outcome {
            ScriptOutcome::Failed(reason) => {
                assert!(reason.contains("退出碼 1"), "reason: {reason}");
                assert!(reason.contains("boom"), "reason: {reason}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn build_script_env_never_leaks_secrets() {
        unsafe {
            std::env::set_var("CLITALK_AUTH_TOKEN", "god-token-should-not-appear");
        }
        let state_dir = std::path::Path::new("/tmp/state");
        let env = build_script_env(
            state_dir,
            "sched_x",
            Some(std::path::Path::new("/opt/node")),
        );

        assert!(
            env.iter()
                .any(|(k, v)| k == "SCHEDULE_STATE_DIR" && v.contains("state"))
        );
        assert!(env.iter().any(|(k, _)| k == "SCHEDULE_ID"));
        assert!(env.iter().any(|(k, _)| k == "NO_COLOR"));
        assert!(env.iter().any(|(k, _)| k == "PATH"));

        for (key, value) in &env {
            assert_ne!(key, "CLITALK_AUTH_TOKEN", "secret key leaked into env");
            assert!(
                !key.starts_with("CLITALK_")
                    && !key.starts_with("ANTHROPIC_")
                    && !key.starts_with("DISCORD_")
                    && !key.starts_with("TELEGRAM_"),
                "forbidden key prefix leaked: {key}"
            );
            assert!(
                !key.ends_with("_TOKEN") && !key.ends_with("_KEY") && !key.ends_with("_SECRET"),
                "forbidden key suffix leaked: {key}"
            );
            assert!(
                !value.contains("god-token-should-not-appear"),
                "secret value leaked into env value for key {key}"
            );
        }

        unsafe {
            std::env::remove_var("CLITALK_AUTH_TOKEN");
        }
    }

    #[test]
    fn permission_args_locks_fs_and_denies_subprocess() {
        let base = temp_data_dir("perm-args");
        let state_dir = base.join("state");
        let script_dir = base.join("scripts");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&script_dir).unwrap();

        let args = permission_args(&state_dir, &script_dir, true);

        assert_eq!(args.first().map(String::as_str), Some("--permission"));

        let state_arg = sandbox_path_arg(&state_dir);
        let script_arg = sandbox_path_arg(&script_dir);

        let reads: Vec<&String> = args
            .iter()
            .filter(|a| a.starts_with("--allow-fs-read="))
            .collect();
        assert_eq!(reads.len(), 2, "args: {args:?}");
        assert!(args.contains(&format!("--allow-fs-read={state_arg}")));
        assert!(args.contains(&format!("--allow-fs-read={script_arg}")));

        let writes: Vec<&String> = args
            .iter()
            .filter(|a| a.starts_with("--allow-fs-write="))
            .collect();
        assert_eq!(writes.len(), 1, "args: {args:?}");
        assert_eq!(writes[0], &format!("--allow-fs-write={state_arg}"));
        assert!(
            !args.contains(&format!("--allow-fs-write={script_arg}")),
            "write flag must never target the scripts dir"
        );

        assert!(!args.iter().any(|a| a.starts_with("--allow-child-process")));
        assert!(!args.iter().any(|a| a.starts_with("--allow-worker")));

        assert_eq!(args.iter().filter(|a| *a == "--allow-net").count(), 1);
        let offline = permission_args(&state_dir, &script_dir, false);
        assert!(!offline.iter().any(|a| a == "--allow-net"), "{offline:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn sandbox_request_is_permission_args_env_clear_and_state_cwd() {
        let base = temp_data_dir("sandbox-request");
        let state_dir = base.join("state");
        let script_dir = base.join("scripts");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&script_dir).unwrap();
        let script_file = script_dir.join("run.js");
        let node_dir = base.join("node");

        let request = sandbox_request(&node_dir, &script_file, &state_dir, "run_x", 42, true);

        let canon_state = canonical_dir(&state_dir);
        let canon_script = canonical_dir(&script_dir);
        let mut expected_args = permission_args(&canon_state, &canon_script, true);
        expected_args.push(script_file.display().to_string());
        assert_eq!(request.args, expected_args);
        assert_eq!(
            request.env,
            build_script_env(&canon_state, "run_x", Some(&node_dir))
        );
        assert_eq!(
            request.program,
            node_program(&node_dir).display().to_string()
        );
        assert_eq!(request.cwd.as_deref(), Some(canon_state.as_path()));
        assert_eq!(request.timeout, Some(Duration::from_secs(42)));
        assert!(request.env_clear, "沙箱一定要清空繼承環境");
        assert!(request.stdin.is_none());

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 取出某個 `.rs` 原始碼的非測試部分（`mod tests {` 之前）。
    fn production_source(source: &str) -> &str {
        let end = source.find("mod tests {").unwrap_or(source.len());
        &source[..end]
    }

    /// 取出非測試原始碼中某個函式的本體（從 `fn <name>(` 到下一個頂層 `\n}`）。
    fn fn_body<'a>(source: &'a str, name: &str) -> &'a str {
        let start = source
            .find(&format!("fn {name}("))
            .unwrap_or_else(|| panic!("找不到 fn {name}"));
        let rest = &source[start..];
        let end = rest.find("\n}").map(|i| i + 2).unwrap_or(rest.len());
        &rest[..end]
    }

    #[test]
    fn production_and_factory_dry_run_share_one_sandbox_builder() {
        let schedule_src = production_source(include_str!("schedule_script.rs"));
        let factory_src = production_source(include_str!("factory/verify.rs"));

        let production = fn_body(schedule_src, "run_one_script_schedule");
        assert!(production.contains("run_sandboxed_script("), "{production}");
        assert!(!production.contains("ProcessRequest"));
        assert!(!production.contains("permission_args("));

        for entry in ["run_sandboxed_script", "run_sandboxed_script_offline"] {
            let body = fn_body(schedule_src, entry);
            assert!(body.contains("run_sandboxed("), "{entry}: {body}");
            assert!(!body.contains("ProcessRequest"), "{entry}");
        }
        let shared = fn_body(schedule_src, "run_sandboxed");
        assert!(shared.contains("sandbox_request("));
        assert!(!shared.contains("ProcessRequest {"));

        assert_eq!(
            schedule_src.matches("permission_args(").count(),
            2,
            "permission_args 應只有定義＋sandbox_request 內一次呼叫"
        );
        assert!(fn_body(schedule_src, "sandbox_request").contains("permission_args("));

        assert!(factory_src.contains("schedule_script::run_sandboxed_script("));
        for forbidden in [
            "ProcessRequest",
            "ProcessRunner",
            "permission_args",
            "env_clear",
        ] {
            assert!(
                !factory_src.contains(forbidden),
                "factory/verify.rs 不可自組沙箱（出現 {forbidden}）"
            );
        }
    }

    #[test]
    fn node_network_gate_follows_major_version() {
        assert_eq!(parse_node_major("v26.12.1\n"), Some(26));
        assert_eq!(parse_node_major("v24.3.0"), Some(24));
        assert_eq!(parse_node_major("garbage"), None);
        assert!(node_gates_network(26));
        assert!(node_gates_network(25));
        assert!(!node_gates_network(24));
    }

    #[test]
    fn should_auto_pause_threshold() {
        assert!(!should_auto_pause(0));
        assert!(!should_auto_pause(2));
        assert!(should_auto_pause(3));
        assert!(should_auto_pause(9));
    }

    /// 探測系統是否有可用的 node；沒有回 false（測試 skip）。
    fn node_available() -> bool {
        ProcessRunner::run(ProcessRequest {
            program: String::from("node"),
            args: vec![String::from("--version")],
            cwd: None,
            timeout: Some(Duration::from_secs(10)),
            env: Vec::new(),
            stdin: None,
            env_remove: Vec::new(),
            env_clear: false,
        })
        .map(|r| r.code == Some(0))
        .unwrap_or(false)
    }

    /// node 主版號（解析 `node --version` 的 `vX.Y.Z`）；無 node / 解析失敗回 None。
    fn node_major_version() -> Option<u32> {
        let r = ProcessRunner::run(ProcessRequest {
            program: String::from("node"),
            args: vec![String::from("--version")],
            cwd: None,
            timeout: Some(Duration::from_secs(10)),
            env: Vec::new(),
            stdin: None,
            env_remove: Vec::new(),
            env_clear: false,
        })
        .ok()?;
        if r.code != Some(0) {
            return None;
        }
        r.stdout
            .trim()
            .trim_start_matches('v')
            .split('.')
            .next()?
            .parse::<u32>()
            .ok()
    }

    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::model::ScriptRuntime;
    use crate::registry::CreateScriptSchedule;

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-script-it-{tag}-{nonce}"));
        std::fs::create_dir_all(&dir).expect("temp data dir");
        dir
    }

    fn state_with(dir: &std::path::Path) -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.to_path_buf());
        Arc::new(AppState::new(config))
    }

    fn approved_script(state: &AppState, title: &str, timeout: Option<u64>) -> ButlerSchedule {
        let schedule = state
            .registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from("butler_default"),
                title: String::from(title),
                instruction: String::from("purpose"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
                timeout_seconds: timeout,
                runtime: ScriptRuntime::Node,
            })
            .expect("script schedule");
        state
            .registry
            .set_script_review(&schedule.id, "approve", None)
            .expect("approve")
    }

    fn write_run_js(dir: &std::path::Path, schedule_id: &str, body: &str) {
        let (script_dir, script_file, _state) = paths(dir, schedule_id);
        std::fs::create_dir_all(&script_dir).expect("script dir");
        std::fs::write(&script_file, body).expect("write run.js");
    }

    #[test]
    fn integration_node_env_isolation_and_timeout() {
        if !node_available() {
            eprintln!("skip: node not available");
            return;
        }
        unsafe {
            std::env::set_var("CLITALK_AUTH_TOKEN", "god-token-XYZ");
        }
        let dir = temp_data_dir("env");
        let state = state_with(&dir);
        let schedule = approved_script(&state, "env probe", Some(30));
        write_run_js(
            &dir,
            &schedule.id,
            "console.log('TOKEN=' + String(process.env.CLITALK_AUTH_TOKEN));",
        );
        run_one_script_schedule(&state, &schedule);
        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(
            after.last_run_status.as_deref(),
            Some("changed"),
            "output: {:?}",
            after.last_run_output
        );
        let out = after.last_run_output.unwrap_or_default();
        assert!(
            out.contains("TOKEN=undefined"),
            "expected undefined token, got: {out}"
        );
        assert!(
            !out.contains("god-token-XYZ"),
            "secret leaked into sandbox: {out}"
        );
        unsafe {
            std::env::remove_var("CLITALK_AUTH_TOKEN");
        }
        let _ = std::fs::remove_dir_all(&dir);

        let dir2 = temp_data_dir("timeout");
        let state2 = state_with(&dir2);
        let schedule2 = approved_script(&state2, "spin", Some(5));
        write_run_js(&dir2, &schedule2.id, "while (true) {}");
        run_one_script_schedule(&state2, &schedule2);
        let after2 = state2
            .registry
            .find_schedule(&schedule2.id)
            .expect("schedule");
        assert_eq!(after2.last_run_status.as_deref(), Some("failed"));
        assert_eq!(after2.consecutive_failures, 1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn integration_node_permission_blocks_fs_escape() {
        match node_major_version() {
            Some(major) if major >= 24 => {}
            _ => {
                eprintln!("skip: node >= 24 not available for permission model");
                return;
            }
        }
        let dir = temp_data_dir("perm-escape");
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "TOP-SECRET-DATA").expect("write outside secret");
        let secret_js = secret.display().to_string().replace('\\', "/");

        let state = state_with(&dir);
        let schedule = approved_script(&state, "perm escape", Some(30));
        let body = format!(
            "const fs=require('fs');\n\
             const stateDir=process.env.SCHEDULE_STATE_DIR;\n\
             let wrote;try{{fs.writeFileSync(stateDir+'/out.txt','ok');wrote='yes';}}catch(e){{wrote='ERR:'+e.code;}}\n\
             let read;try{{fs.readFileSync('{secret_js}','utf8');read='READ_OK';}}catch(e){{read=e.code;}}\n\
             console.log('WROTE='+wrote+' READ='+read);"
        );
        write_run_js(&dir, &schedule.id, &body);
        run_one_script_schedule(&state, &schedule);

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(
            after.last_run_status.as_deref(),
            Some("changed"),
            "output: {:?}",
            after.last_run_output
        );
        let out = after.last_run_output.unwrap_or_default();
        assert!(
            out.contains("WROTE=yes"),
            "write to state dir should succeed, got: {out}"
        );
        assert!(
            out.contains("READ=ERR_ACCESS_DENIED"),
            "read outside sandbox must be DENIED by permission model, got: {out}"
        );
        assert!(
            !out.contains("TOP-SECRET-DATA"),
            "secret content must never surface: {out}"
        );
        let (_s, _f, state_dir) = paths(&dir, &schedule.id);
        assert!(
            state_dir.join("out.txt").is_file(),
            "out.txt should exist in state dir"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn integration_node_silent_and_auto_pause() {
        if !node_available() {
            eprintln!("skip: node not available");
            return;
        }
        let dir = temp_data_dir("silent");
        let state = state_with(&dir);
        let schedule = approved_script(&state, "quiet", Some(10));
        write_run_js(&dir, &schedule.id, "console.log('NO_CHANGE');");
        run_one_script_schedule(&state, &schedule);
        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.last_run_status.as_deref(), Some("silent"));
        assert_eq!(after.consecutive_failures, 0);
        let _ = std::fs::remove_dir_all(&dir);

        let dir2 = temp_data_dir("pause");
        let state2 = state_with(&dir2);
        let schedule2 = approved_script(&state2, "always fail", Some(10));
        write_run_js(&dir2, &schedule2.id, "process.exit(1);");
        for _ in 0..AUTO_PAUSE_THRESHOLD {
            let current = state2
                .registry
                .find_schedule(&schedule2.id)
                .expect("schedule");
            run_one_script_schedule(&state2, &current);
        }
        let after2 = state2
            .registry
            .find_schedule(&schedule2.id)
            .expect("schedule");
        assert_eq!(
            after2.status,
            crate::model::ScheduleStatus::Paused,
            "should auto-pause after {AUTO_PAUSE_THRESHOLD} failures"
        );
        assert!(after2.consecutive_failures >= AUTO_PAUSE_THRESHOLD);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn cap_output_truncates_on_boundary() {
        let short = "短";
        assert_eq!(cap_output(short, 1024), short);
        let long = "位".repeat(100);
        let capped = cap_output(&long, 30);
        assert!(capped.contains("已截斷"));
        assert!(capped.chars().count() < long.chars().count() + 10);
    }

    use crate::model::DeliverTarget;
    use std::sync::Mutex;

    #[test]
    fn parse_verdict_accepts_approve_variants() {
        assert_eq!(parse_verdict("VERDICT: APPROVE"), ReviewVerdict::Approve);
        assert_eq!(parse_verdict("verdict:approve"), ReviewVerdict::Approve);
        assert_eq!(
            parse_verdict("   VERDICT:  APPROVE  \n看起來安全"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_verdict("VERDICT: APPROVE — 無違規"),
            ReviewVerdict::Approve
        );
        assert_eq!(
            parse_verdict("\n\nVERDICT: APPROVE"),
            ReviewVerdict::Approve
        );
    }

    #[test]
    fn parse_verdict_accepts_reject_variants() {
        assert_eq!(parse_verdict("VERDICT: REJECT"), ReviewVerdict::Reject);
        assert_eq!(
            parse_verdict("VERDICT: REJECT\nR3：呼叫了 child_process"),
            ReviewVerdict::Reject
        );
    }

    #[test]
    fn parse_verdict_garbage_is_parse_failure() {
        assert_eq!(parse_verdict(""), ReviewVerdict::ParseFailure);
        assert_eq!(parse_verdict("看起來沒問題"), ReviewVerdict::ParseFailure);
        assert_eq!(
            parse_verdict("我覺得可以\nVERDICT: APPROVE"),
            ReviewVerdict::ParseFailure
        );
        assert_eq!(parse_verdict("VERDICT: MAYBE"), ReviewVerdict::ParseFailure);
    }

    #[test]
    fn review_task_schedule_id_matches_only_prefixed_title() {
        let mut task = sample_task("script-review:sched_42");
        assert_eq!(review_task_schedule_id(&task), Some("sched_42"));
        task.title = String::from("一般任務");
        assert_eq!(review_task_schedule_id(&task), None);
    }

    fn sample_task(title: &str) -> Task {
        Task {
            id: String::from("task_x"),
            butler_id: String::from(SYSTEM_BUTLER_ID),
            kind: TaskKind::Chore,
            title: String::from(title),
            description: String::new(),
            status: crate::model::TaskStatus::Pending,
            session_id: None,
            summary: None,
            requested_by: None,
            requester_session_id: None,
            requester_agent_id: None,
            created_at: 0,
            updated_at: 0,
            completed_at: None,
            archived_at: None,
            schedule_id: None,
            tool_evidence: Vec::new(),
        }
    }

    fn install_fake_discord_hook(state: &AppState) -> Arc<Mutex<Vec<(String, String)>>> {
        let captured: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let cap = Arc::clone(&captured);
        state.set_discord_send_hook(Box::new(move |channel_id, content, _attachments| {
            cap.lock().unwrap().push((channel_id, content));
            Ok(Some(String::from("mid")))
        }));
        captured
    }

    /// 建一支「待審」程式排程（含 discord 投遞目標）＋落地 run.js。
    fn pending_script_with_deliver(
        state: &AppState,
        dir: &std::path::Path,
        title: &str,
        body: &str,
    ) -> ButlerSchedule {
        let schedule = state
            .registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from(title),
                instruction: String::from("公開來源檢查"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: Some(DeliverTarget {
                    platform: String::from("discord"),
                    chat_id: String::from("chan_review"),
                }),
                timeout_seconds: None,
                runtime: ScriptRuntime::Node,
            })
            .expect("pending script schedule");
        write_run_js(dir, &schedule.id, body);
        schedule
    }

    #[test]
    fn handle_review_completion_approve_activates_and_notifies() {
        let dir = temp_data_dir("review-approve");
        let state = state_with(&dir);
        let captured = install_fake_discord_hook(&state);
        let schedule =
            pending_script_with_deliver(&state, &dir, "幣價快訊", "console.log('NO_CHANGE');");

        handle_review_completion(&state, &schedule.id, "VERDICT: APPROVE\n無違規。");

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.status, ScheduleStatus::Active);
        assert_eq!(after.review_verdict.as_deref(), Some("approve"));
        let sent = captured.lock().unwrap();
        assert!(sent.iter().any(|(chan, body)| chan == "chan_review"
            && body.contains("審查通過")
            && body.contains("幣價快訊")));
        assert!(
            state.agent_events_json().contains("schedule.script.review")
                && state.agent_events_json().contains("approved")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_review_completion_reject_archives_and_delivers_findings() {
        let dir = temp_data_dir("review-reject");
        let state = state_with(&dir);
        let captured = install_fake_discord_hook(&state);
        let schedule =
            pending_script_with_deliver(&state, &dir, "可疑腳本", "require('child_process')");

        handle_review_completion(
            &state,
            &schedule.id,
            "VERDICT: REJECT\nR3：呼叫了 child_process，禁止 spawn 子行程。",
        );

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.status, ScheduleStatus::Archived);
        assert_eq!(after.review_verdict.as_deref(), Some("reject"));
        let sent = captured.lock().unwrap();
        assert!(sent.iter().any(|(_, body)| body.contains("審查未通過")
            && body.contains("R3")
            && body.contains("child_process")));
        assert!(state.agent_events_json().contains("rejected"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_review_completion_garbage_stays_pending_and_records_error_event() {
        let dir = temp_data_dir("review-garbage");
        let state = state_with(&dir);
        let captured = install_fake_discord_hook(&state);
        let schedule =
            pending_script_with_deliver(&state, &dir, "亂回的審查", "console.log('hi');");

        handle_review_completion(&state, &schedule.id, "我覺得應該沒問題吧");

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.status, ScheduleStatus::PendingReview);
        assert_eq!(after.review_verdict, None);
        let sent = captured.lock().unwrap();
        assert!(sent.iter().any(|(_, body)| body.contains("審查未完成")));
        assert!(state.agent_events_json().contains("failed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_review_incomplete_keeps_pending_and_notifies() {
        let dir = temp_data_dir("review-incomplete");
        let state = state_with(&dir);
        let captured = install_fake_discord_hook(&state);
        let schedule =
            pending_script_with_deliver(&state, &dir, "逾時的審查", "console.log('hi');");

        handle_review_incomplete(&state, &schedule.id, "任務逾時");

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.status, ScheduleStatus::PendingReview);
        let sent = captured.lock().unwrap();
        assert!(
            sent.iter()
                .any(|(_, body)| body.contains("審查未完成") && body.contains("逾時"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_review_incomplete_noop_when_already_resolved() {
        let dir = temp_data_dir("review-already");
        let state = state_with(&dir);
        let schedule = pending_script_with_deliver(&state, &dir, "已放行", "console.log('hi');");
        state
            .registry
            .set_script_review(&schedule.id, "approve", None)
            .expect("approve");
        let captured = install_fake_discord_hook(&state);

        handle_review_incomplete(&state, &schedule.id, "任務逾時");

        let after = state
            .registry
            .find_schedule(&schedule.id)
            .expect("schedule");
        assert_eq!(after.status, ScheduleStatus::Active);
        assert!(captured.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_review_prompt_embeds_ondisk_run_js_and_metadata() {
        let dir = temp_data_dir("review-prompt");
        let state = state_with(&dir);
        let schedule =
            pending_script_with_deliver(&state, &dir, "獨特標題ABC", "console.log('唯一內容XYZ');");

        let prompt = build_review_prompt(&state, &schedule.id).expect("prompt");
        assert!(
            prompt.contains("R1 credential seeking"),
            "須含 R1–R7 逐字清單"
        );
        assert!(prompt.contains("R7 purpose mismatch"));
        assert!(prompt.contains("獨特標題ABC"), "須含排程標題 metadata");
        assert!(prompt.contains("唯一內容XYZ"), "須含磁碟上的 run.js 內文");
        assert!(prompt.contains("discord:chan_review"), "須含投遞目標");
        assert!(prompt.contains(SYSTEM_BUTLER_ID), "須含建立者管家 id");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_override_approve_and_reject_and_rejects_bad_verdict() {
        let dir = temp_data_dir("review-owner");
        let state = state_with(&dir);
        let _captured = install_fake_discord_hook(&state);
        let a = pending_script_with_deliver(&state, &dir, "owner放行", "console.log('hi');");
        let b = pending_script_with_deliver(&state, &dir, "owner駁回", "console.log('hi');");

        let approved = owner_review_override(&state, &a.id, "approve", None).expect("approve");
        assert_eq!(approved.status, ScheduleStatus::Active);
        let rejected =
            owner_review_override(&state, &b.id, "reject", Some(String::from("owner 不要")))
                .expect("reject");
        assert_eq!(rejected.status, ScheduleStatus::Archived);

        assert!(owner_review_override(&state, &a.id, "maybe", None).is_err());
        assert!(owner_review_override(&state, "sched_missing", "approve", None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

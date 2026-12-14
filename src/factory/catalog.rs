use std::fs;
use std::path::Path;

use serde_json::Value;

use super::model::{CatalogEntry, Job, ParamSpec, Params};
use super::store;
use crate::model::{ButlerSchedule, DeliverTarget, ScheduleStatus, ScriptRuntime};
use crate::registry::CreateScriptSchedule;
use crate::state::AppState;

const MAX_PARAM_NAME_LEN: usize = 40;

pub const MAX_PREVIOUS_PARAM_SETS: usize = 3;

pub const ADOPT_NOTE_PREFIX: &str = "factory2:";

/// 參數名稱：英文字母或底線開頭，其後是英數或底線，1..=40 字。
pub fn valid_param_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= MAX_PARAM_NAME_LEN
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 驗證參數規格本身：至少一個參數、名稱合法且不重複、有說明、預設值與範例符合型別。
pub fn validate_spec(spec: &[ParamSpec]) -> Vec<String> {
    let mut errors = Vec::new();
    if spec.is_empty() {
        errors.push(String::from("program.params 至少要有一個參數"));
    }
    let mut seen: Vec<&str> = Vec::new();
    for param in spec {
        let name = param.name.as_str();
        if !valid_param_name(name) {
            errors.push(format!(
                "參數名稱「{name}」要用英文字母或底線開頭、只含英數與底線，40 字以內"
            ));
            continue;
        }
        if seen.contains(&name) {
            errors.push(format!("參數「{name}」重複"));
        }
        seen.push(name);
        if param.description.trim().is_empty() {
            errors.push(format!("參數「{name}」要寫 description"));
        }
        if let Some(default) = param.default.as_ref().filter(|v| !v.is_null()) {
            if !param.kind.accepts(default) {
                errors.push(format!(
                    "參數「{name}」的 default 要是 {}",
                    param.kind.as_str()
                ));
            }
        }
        if let Some(example) = param.example.as_ref().filter(|v| !v.is_null()) {
            if !param.kind.accepts(example) {
                errors.push(format!(
                    "參數「{name}」的 example 要是 {}",
                    param.kind.as_str()
                ));
            }
        }
    }
    errors
}

/// 依規格驗證一組參數值：必填、型別、未知名稱。通過時回「補上預設值」後的參數。
pub fn validate_params(spec: &[ParamSpec], params: &Params) -> Result<Params, Vec<String>> {
    let mut errors = Vec::new();
    for key in params.keys() {
        if !spec.iter().any(|param| &param.name == key) {
            errors.push(format!("未知參數「{key}」"));
        }
    }
    let mut filled = Params::new();
    for param in spec {
        match params.get(&param.name).filter(|value| !value.is_null()) {
            Some(value) if param.kind.accepts(value) => {
                filled.insert(param.name.clone(), value.clone());
            }
            Some(_) => errors.push(format!(
                "參數「{}」要是 {}",
                param.name,
                param.kind.as_str()
            )),
            None if param.required => errors.push(format!("缺少必填參數「{}」", param.name)),
            None => {
                if let Some(default) = param.default.as_ref().filter(|v| !v.is_null()) {
                    filled.insert(param.name.clone(), default.clone());
                }
            }
        }
    }
    if errors.is_empty() {
        Ok(filled)
    } else {
        Err(errors)
    }
}

/// 把 payload 裡的 `params` 轉成參數物件：省略／null → 空物件；不是物件 → 錯誤。
pub fn params_from_value(value: Option<&Value>) -> Result<Params, String> {
    match value {
        None | Some(Value::Null) => Ok(Params::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(String::from("params 要是物件（參數名稱 → 值）")),
    }
}

/// 參數規格排成給人看的一行一參數。
pub fn describe_params(spec: &[ParamSpec]) -> String {
    spec.iter()
        .map(|param| {
            let need = if param.required {
                String::from("必填")
            } else {
                match param.default.as_ref().filter(|v| !v.is_null()) {
                    Some(default) => format!("選填，預設 {default}"),
                    None => String::from("選填"),
                }
            };
            format!(
                "{}（{}，{need}）：{}",
                param.name,
                param.kind.as_str(),
                param.description.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("；")
}

/// 新工具要避開的名稱：舊工廠目錄（磁碟上沒有 tool.json 的目錄 ＋ registry 的舊目錄記錄）。
pub fn reserved_names(state: &AppState, data_dir: &Path) -> Vec<String> {
    let mut names = store::legacy_catalog_names(data_dir);
    names.extend(
        state
            .registry
            .list_catalog_tools()
            .into_iter()
            .map(|record| record.tool_name),
    );
    names.sort();
    names.dedup();
    names
}

/// 發布：把工作目錄裡通過驗收的 run.js 與規格寫進目錄。同名 → 版本 +1；作者＝需求者。
pub fn publish(data_dir: &Path, job: &Job, now_ms: i64) -> Result<CatalogEntry, String> {
    let card = job
        .task_card
        .as_ref()
        .ok_or_else(|| String::from("缺任務卡，無法發布"))?;
    let tool_name = job
        .tool_name
        .as_deref()
        .and_then(store::sanitize_tool_name)
        .ok_or_else(|| String::from("缺工具名稱，無法發布"))?;
    let dir = store::catalog_dir(data_dir, &tool_name);
    if dir.is_dir() && !store::catalog_tool_json(data_dir, &tool_name).is_file() {
        return Err(format!("名稱「{tool_name}」已被舊目錄的工具使用"));
    }
    let run_js = fs::read_to_string(store::job_run_js(data_dir, &job.id))
        .map_err(|err| format!("讀不到通過驗收的 run.js：{err}"))?;
    let existing = store::load_catalog_entry(data_dir, &tool_name);
    let version = existing
        .as_ref()
        .map(|existing| existing.version.saturating_add(1))
        .unwrap_or(1);
    let previous_keywords = existing.map(|e| e.keywords).unwrap_or_default();
    let entry = CatalogEntry {
        tool_name: tool_name.clone(),
        purpose: card.program.purpose.trim().to_string(),
        keywords: merge_keywords(&card.program.keywords, &previous_keywords),
        params: card.program.params.clone(),
        limits: card.program.limits.clone(),
        endpoints: card.program.endpoints.clone(),
        version,
        author_identity: job.requester_identity.clone(),
        source_job_id: job.id.clone(),
        created_at: now_ms,
        instance_params: card.instance.params.clone(),
        output_example: card.output_example.clone(),
        privacy: super::model::Privacy {
            observed_identifiers: Vec::new(),
            ..card.privacy.clone()
        },
    };
    store::write_text(&store::catalog_run_js(data_dir, &tool_name), &run_js)
        .map_err(|err| format!("寫入目錄 run.js 失敗：{err}"))?;
    store::write_json(&store::catalog_tool_json(data_dir, &tool_name), &entry)
        .map_err(|err| format!("寫入目錄 tool.json 失敗：{err}"))?;
    Ok(entry)
}

const MAX_KEYWORDS: usize = 24;
const MAX_KEYWORD_CHARS: usize = 30;

/// 合併關鍵字：新版在前、舊版在後；去頭尾空白、去重（不分大小寫）、略過空詞與過長的詞，最多保留 [`MAX_KEYWORDS`] 個。
pub fn merge_keywords(fresh: &[String], previous: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    fresh
        .iter()
        .chain(previous.iter())
        .map(|word| word.trim())
        .filter(|word| !word.is_empty() && word.chars().count() <= MAX_KEYWORD_CHARS)
        .filter(|word| seen.insert(word.to_lowercase()))
        .take(MAX_KEYWORDS)
        .map(String::from)
        .collect()
}

/// 查詢目錄：`query` 為空 → 全部；否則以空白分詞，每個詞都要出現在名稱、用途、關鍵字、參數名稱或說明裡（不分大小寫）。
pub fn search(data_dir: &Path, query: Option<&str>) -> Vec<CatalogEntry> {
    let query = query
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .map(str::to_lowercase);
    store::list_catalog(data_dir)
        .into_iter()
        .filter(|entry| match &query {
            None => true,
            Some(q) => {
                let haystack = format!(
                    "{} {} {} {}",
                    entry.tool_name,
                    entry.purpose,
                    entry.keywords.join(" "),
                    describe_params(&entry.params)
                )
                .to_lowercase();
                q.split_whitespace().all(|word| haystack.contains(word))
            }
        })
        .collect()
}

/// 列出全部排程（含程式型）。
fn list_schedules(state: &AppState) -> Vec<ButlerSchedule> {
    serde_json::from_str(&state.registry.list_schedules_json_filtered(false, None))
        .unwrap_or_default()
}

/// 這支排程是不是新工廠採用的工具；是的話回工具名稱。
pub fn adopted_tool_name(schedule: &ButlerSchedule) -> Option<String> {
    let note = schedule
        .review_notes
        .as_deref()?
        .strip_prefix(ADOPT_NOTE_PREFIX)?;
    let name = note.split('@').next()?;
    store::sanitize_tool_name(name)
}

/// EXTEND 驗收要再跑的既有參數：發布這一版時的驗收參數 ＋ 採用者現在用的參數（去重，最多
/// [`MAX_PREVIOUS_PARAM_SETS`] 組）。
pub fn previous_params(state: &AppState, data_dir: &Path, base: &CatalogEntry) -> Vec<Params> {
    let mut sets: Vec<Params> = Vec::new();
    if !base.instance_params.is_empty() {
        sets.push(base.instance_params.clone());
    }
    for schedule in list_schedules(state) {
        if schedule.status == ScheduleStatus::Archived
            || adopted_tool_name(&schedule).as_deref() != Some(base.tool_name.as_str())
        {
            continue;
        }
        let (script_dir, _script_file, _state_dir) =
            crate::schedule_script::paths(data_dir, &schedule.id);
        let Ok(raw) = fs::read_to_string(script_dir.join("params.json")) else {
            continue;
        };
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
            if !sets.contains(&map) {
                sets.push(map);
            }
        }
    }
    sets.truncate(MAX_PREVIOUS_PARAM_SETS);
    sets
}

/// 採用的輸入（身分與投遞都由 protocol 層從可信呼叫者推得）。
pub struct AdoptInput {
    pub tool_name: String,
    pub params: Params,
    pub interval_seconds: Option<u64>,
    pub cron: Option<String>,
    pub timeout_seconds: Option<u64>,
    pub deliver: Option<DeliverTarget>,
    pub deliver_chosen: bool,
    pub butler_id: String,
}

/// 採用結果。
pub struct Adopted {
    pub schedule: ButlerSchedule,
    pub params: Params,
    pub entry: CatalogEntry,
    pub replaced: Option<ButlerSchedule>,
    pub state_carried: bool,
}

/// 狀態沿用的來源：舊排程記錄的工具名稱與它的狀態目錄。
struct StateSource {
    tool_name: Option<String>,
    state_dir: std::path::PathBuf,
}

/// 排程 script 目錄裡 `tool.json` 記錄的工具名稱（採用當下的目錄規格複本）；沒有記錄 → `None`。
fn recorded_tool_name(data_dir: &Path, schedule_id: &str) -> Option<String> {
    let (script_dir, _script_file, _state_dir) =
        crate::schedule_script::paths(data_dir, schedule_id);
    let raw = fs::read_to_string(script_dir.join("tool.json")).ok()?;
    let spec: CatalogEntry = serde_json::from_str(&raw).ok()?;
    Some(spec.tool_name)
}

/// 遞迴複製目錄內容；來源不存在時視為沒有東西要複製。
fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(to)?;
    for item in fs::read_dir(from)? {
        let item = item?;
        let target = to.join(item.file_name());
        if item.file_type()?.is_dir() {
            copy_dir(&item.path(), &target)?;
        } else {
            fs::copy(item.path(), &target)?;
        }
    }
    Ok(())
}

/// 採用：驗證參數 → 建 Active 程式型排程 → 複製 run.js、寫 params.json 與 tool.json。
pub fn adopt(state: &AppState, data_dir: &Path, input: AdoptInput) -> Result<Adopted, String> {
    let adopted = adopt_from(state, data_dir, input, None)?;
    record_adopt_update(state, &adopted);
    Ok(adopted)
}

/// 換工具：以新工具建排程取代 `schedule_id` 指向的舊排程。
///
/// - 舊排程要存在，且 `caller` 有值時要是呼叫者名下的（與 [`set_params`] 同一條規則）；
///   新排程的擁有者沿用舊排程的擁有者。
/// - 投遞目標沿用舊排程；`input.deliver_chosen` 為真時改用 `input.deliver`（呼叫者明確指定的頻道）。
/// - 頻率（intervalSeconds／cron）與逾時在 `input` 沒給時沿用舊排程，
///   `input` 給了就以 `input` 為準（頻率整組取代）。
/// - 舊排程 `tool.json` 記錄的工具名稱與新工具相同 → 複製舊狀態目錄；不同或沒有記錄 → 新狀態從空開始。
/// - 新排程建立並啟用成功後才封存舊排程；任何一步失敗都回錯誤，舊排程維持原狀。
pub fn replace(
    state: &AppState,
    data_dir: &Path,
    mut input: AdoptInput,
    schedule_id: &str,
    caller: Option<&str>,
) -> Result<Adopted, String> {
    let not_found = || String::from("找不到要換掉的排程或不屬於你");
    let old = state
        .registry
        .find_schedule(schedule_id)
        .ok_or_else(not_found)?;
    if caller.is_some_and(|caller| caller != old.butler_id) {
        return Err(not_found());
    }
    input.butler_id = old.butler_id.clone();
    if !input.deliver_chosen {
        input.deliver = old.deliver.clone();
    }
    let has_frequency = input.interval_seconds.is_some()
        || input
            .cron
            .as_deref()
            .is_some_and(|cron| !cron.trim().is_empty());
    if !has_frequency {
        input.interval_seconds = old.interval_seconds;
        input.cron = old.cron.clone();
    }
    if input.timeout_seconds.is_none() {
        input.timeout_seconds = old.script.as_ref().and_then(|s| s.timeout_seconds);
    }
    let (_script_dir, _script_file, old_state_dir) =
        crate::schedule_script::paths(data_dir, &old.id);
    let source = StateSource {
        tool_name: recorded_tool_name(data_dir, &old.id),
        state_dir: old_state_dir,
    };
    let mut adopted = adopt_from(state, data_dir, input, Some(source))?;
    match state
        .registry
        .set_schedule_status(&old.id, ScheduleStatus::Archived)
    {
        Some(archived) => {
            adopted.replaced = Some(archived);
            record_adopt_update(state, &adopted);
            Ok(adopted)
        }
        None => {
            let _ = state
                .registry
                .set_schedule_status(&adopted.schedule.id, ScheduleStatus::Archived);
            Err(String::from("封存舊排程失敗，新排程已撤回"))
        }
    }
}

fn adopt_from(
    state: &AppState,
    data_dir: &Path,
    input: AdoptInput,
    source: Option<StateSource>,
) -> Result<Adopted, String> {
    let entry = store::load_catalog_entry(data_dir, &input.tool_name)
        .ok_or_else(|| format!("找不到工具「{}」", input.tool_name.trim()))?;
    let params = validate_params(&entry.params, &input.params)
        .map_err(|errors| format!("參數不符：{}", errors.join("；")))?;
    let has_cron = input
        .cron
        .as_deref()
        .is_some_and(|cron| !cron.trim().is_empty());
    if input.interval_seconds.is_none() && !has_cron {
        return Err(format!(
            "採用工具需要 intervalSeconds（每隔幾秒）或 cron（5 欄、{}）其中一個",
            crate::site_settings::local_time_phrase()
        ));
    }
    let catalog_run = store::catalog_run_js(data_dir, &entry.tool_name);
    if !catalog_run.is_file() {
        return Err(format!("工具「{}」的本體不在目錄裡", entry.tool_name));
    }
    let schedule = state
        .registry
        .create_script_schedule(CreateScriptSchedule {
            butler_id: input.butler_id,
            title: format!("{}（採用）", entry.tool_name),
            instruction: entry.purpose.clone(),
            interval_seconds: input.interval_seconds,
            cron: input.cron,
            deliver: input.deliver,
            timeout_seconds: input.timeout_seconds,
            runtime: ScriptRuntime::Node,
        })
        .map_err(|err| err.message().to_string())?;
    let (script_dir, script_file, new_state_dir) =
        crate::schedule_script::paths(data_dir, &schedule.id);
    let carry_from = source
        .filter(|source| source.tool_name.as_deref() == Some(entry.tool_name.as_str()))
        .map(|source| source.state_dir);
    let state_carried = carry_from.is_some();
    let written = fs::create_dir_all(&script_dir)
        .and_then(|_| fs::copy(&catalog_run, &script_file).map(|_| ()))
        .and_then(|_| {
            fs::copy(
                store::catalog_tool_json(data_dir, &entry.tool_name),
                script_dir.join("tool.json"),
            )
            .map(|_| ())
        })
        .and_then(|_| store::write_json(&script_dir.join("params.json"), &params))
        .and_then(|_| match &carry_from {
            Some(from) => copy_dir(from, &new_state_dir),
            None => Ok(()),
        });
    if let Err(err) = written {
        let _ = state
            .registry
            .set_schedule_status(&schedule.id, ScheduleStatus::Archived);
        return Err(format!("寫入排程本體失敗：{err}"));
    }
    let approved = state
        .registry
        .set_script_review(
            &schedule.id,
            "approve",
            Some(format!(
                "{ADOPT_NOTE_PREFIX}{}@v{}",
                entry.tool_name, entry.version
            )),
        )
        .unwrap_or(schedule);
    Ok(Adopted {
        schedule: approved,
        params,
        entry,
        replaced: None,
        state_carried,
    })
}

/// 改採用排程的參數：驗證後覆寫 `params.json`。`caller` 有值時只能改自己名下的排程。
pub fn set_params(
    state: &AppState,
    data_dir: &Path,
    schedule_id: &str,
    params: &Params,
    caller: Option<&str>,
) -> Result<(ButlerSchedule, Params), String> {
    let (schedule, filled) = check_params(state, data_dir, schedule_id, params, caller)?;
    write_params(data_dir, &schedule.id, &filled)?;
    record_params_update(state, &schedule, &filled);
    Ok((schedule, filled))
}

/// 驗證要給採用排程的新參數，檔案維持原樣：排程存在、`caller` 有值時屬於呼叫者、是新工廠採用的
/// 工具，且參數符合排程裡 `tool.json` 的規格。通過時回排程與補上預設值後的參數。
/// [`set_params`] 與 `schedule.update` 共用這一套驗證。
pub fn check_params(
    state: &AppState,
    data_dir: &Path,
    schedule_id: &str,
    params: &Params,
    caller: Option<&str>,
) -> Result<(ButlerSchedule, Params), String> {
    let not_found = || String::from("找不到這個排程或不屬於你");
    let schedule = state
        .registry
        .find_schedule(schedule_id)
        .ok_or_else(not_found)?;
    if caller.is_some_and(|caller| caller != schedule.butler_id) {
        return Err(not_found());
    }
    if adopted_tool_name(&schedule).is_none() {
        return Err(String::from("這個排程不是由工具工廠採用的工具"));
    }
    let (script_dir, _script_file, _state_dir) =
        crate::schedule_script::paths(data_dir, &schedule.id);
    let spec: CatalogEntry = fs::read_to_string(script_dir.join("tool.json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| String::from("排程裡找不到工具規格（tool.json）"))?;
    let filled = validate_params(&spec.params, params)
        .map_err(|errors| format!("參數不符：{}", errors.join("；")))?;
    Ok((schedule, filled))
}

/// 把驗證過的參數（[`check_params`] 的結果）寫進排程的 `params.json`。
pub fn write_params(data_dir: &Path, schedule_id: &str, params: &Params) -> Result<(), String> {
    let (script_dir, _script_file, _state_dir) =
        crate::schedule_script::paths(data_dir, schedule_id);
    store::write_json(&script_dir.join("params.json"), params)
        .map_err(|err| format!("寫入 params.json 失敗：{err}"))
}

/// 工具的完整說明（用途、參數、資料來源、限制），給異動紀錄的 detail 用。
pub fn tool_update_detail(entry: &CatalogEntry) -> String {
    let hosts = crate::system_updates::endpoint_hosts(&entry.endpoints);
    let mut lines = vec![
        format!("工具：{}@v{}", entry.tool_name, entry.version),
        format!("用途：{}", entry.purpose.trim()),
    ];
    if !entry.params.is_empty() {
        lines.push(format!("參數：{}", describe_params(&entry.params)));
    }
    if !hosts.is_empty() {
        lines.push(format!("資料來源：{}", hosts.join("、")));
    }
    if !entry.endpoints.is_empty() {
        lines.push(format!("端點：{}", entry.endpoints.join("；")));
    }
    if !entry.limits.is_empty() {
        lines.push(format!("已知限制：{}", entry.limits.join("；")));
    }
    lines.join("\n")
}

fn frequency_text(schedule: &ButlerSchedule) -> String {
    match (schedule.cron.as_deref(), schedule.interval_seconds) {
        (Some(cron), _) if !cron.trim().is_empty() => format!(
            "cron {cron}（{}）",
            crate::site_settings::local_time_phrase()
        ),
        (_, Some(seconds)) => format!("每 {seconds} 秒"),
        _ => String::from("未設定"),
    }
}

fn params_text(params: &Params) -> String {
    serde_json::to_string(params).unwrap_or_default()
}

fn record_adopt_update(state: &AppState, adopted: &Adopted) {
    let schedule = &adopted.schedule;
    let entry = &adopted.entry;
    let summary = match &adopted.replaced {
        Some(old) => format!(
            "排程「{}」（{}）現在改由工具 {}@v{} 執行，新排程 {} 接手；舊排程 {} 已封存",
            old.title, old.id, entry.tool_name, entry.version, schedule.id, old.id
        ),
        None => format!(
            "新排程 {} 採用工具 {}@v{}：{}",
            schedule.id,
            entry.tool_name,
            entry.version,
            entry.purpose.trim()
        ),
    };
    let mut detail = vec![
        format!("排程：{}（{}）", schedule.title, schedule.id),
        format!("執行頻率：{}", frequency_text(schedule)),
        format!("參數：{}", params_text(&adopted.params)),
    ];
    if let Some(old) = &adopted.replaced {
        detail.push(format!(
            "舊排程：{}（{}）已封存；這支排程的結果以新工具 {}@v{} 的輸出為準。",
            old.title, old.id, entry.tool_name, entry.version
        ));
        detail.push(if adopted.state_carried {
            String::from("狀態：沿用舊排程的狀態")
        } else {
            String::from("狀態：新排程從空狀態開始")
        });
    }
    detail.push(tool_update_detail(entry));
    crate::system_updates::record(
        state,
        &schedule.butler_id,
        crate::system_updates::Category::Schedule,
        &summary,
        &detail.join("\n"),
        crate::system_updates::Source::Auto,
    );
}

fn record_params_update(state: &AppState, schedule: &ButlerSchedule, params: &Params) {
    let tool = adopted_tool_name(schedule).unwrap_or_default();
    let summary = format!(
        "排程「{}」（{}）的參數已更新為 {}",
        schedule.title,
        schedule.id,
        params_text(params)
    );
    let detail = format!(
        "排程：{}（{}）\n工具：{tool}\n新參數（整組取代舊參數，下一次執行套用）：{}",
        schedule.title,
        schedule.id,
        params_text(params)
    );
    crate::system_updates::record(
        state,
        &schedule.butler_id,
        crate::system_updates::Category::Schedule,
        &summary,
        &detail,
        crate::system_updates::Source::Auto,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::model::ParamType;
    use serde_json::json;

    fn param(name: &str, kind: ParamType, required: bool, default: Option<Value>) -> ParamSpec {
        ParamSpec {
            name: name.to_string(),
            kind,
            required,
            default,
            description: format!("{name} 說明"),
            example: None,
        }
    }

    #[test]
    fn publish_stores_privacy_level_without_observed_identifiers() {
        use crate::factory::model::{JobStatus, PRIVACY_ROTATING, Privacy};
        use crate::factory::testkit;
        let dir = testkit::temp_dir("catalog-privacy");
        let mut job = testkit::job_with_card("f2-9-0", JobStatus::Verifying, "city_weather");
        let privacy = Privacy {
            level: PRIVACY_ROTATING,
            reason: String::from("來源要求同一位訪客"),
            identity_name: Some(String::from("visitor")),
            max_age_days: Some(7),
            observed_identifiers: vec![String::from("VISITOR-9f8e7d6c5b4a")],
        };
        if let Some(card) = job.task_card.as_mut() {
            card.privacy = privacy.clone();
        }
        store::write_text(
            &store::job_run_js(&dir, &job.id),
            &crate::factory::harness::compose_run_js_with("emit(1);", &privacy),
        )
        .expect("run.js");
        let entry = publish(&dir, &job, 5).expect("publish");
        assert_eq!(entry.privacy.level, PRIVACY_ROTATING);
        assert_eq!(entry.privacy.identity_name.as_deref(), Some("visitor"));
        assert!(entry.privacy.observed_identifiers.is_empty());
        let raw = fs::read_to_string(store::catalog_tool_json(&dir, "city_weather")).expect("json");
        assert!(raw.contains("\"privacy\""), "{raw}");
        assert!(!raw.contains("VISITOR-9f8e7d6c5b4a"), "{raw}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn publish_stores_keywords_merges_them_on_upgrade_and_search_matches_them() {
        use crate::factory::model::JobStatus;
        use crate::factory::testkit;
        let dir = testkit::temp_dir("catalog-keywords");
        let publish_with = |job_id: &str, keywords: &[&str], at: i64| {
            let mut job = testkit::job_with_card(job_id, JobStatus::Verifying, "city_weather");
            if let Some(card) = job.task_card.as_mut() {
                card.program.keywords = keywords.iter().map(|k| k.to_string()).collect();
            }
            store::write_text(
                &store::job_run_js(&dir, &job.id),
                &crate::factory::harness::compose_run_js("emit(params.city);"),
            )
            .expect("run.js");
            publish(&dir, &job, at).expect("publish")
        };

        let v1 = publish_with("f2-10-0", &["氣象", " 下雨 ", "", "氣象"], 10);
        assert_eq!(v1.keywords, vec!["氣象", "下雨"], "去空白、去空詞、去重");
        let names = |q: &str| -> Vec<String> {
            search(&dir, Some(q))
                .into_iter()
                .map(|e| e.tool_name)
                .collect()
        };
        assert_eq!(names("下雨"), vec!["city_weather"]);
        assert!(names("颱風").is_empty());

        let v2 = publish_with("f2-11-0", &["颱風", "下雨", "Rain"], 11);
        assert_eq!(v2.version, 2);
        assert_eq!(v2.keywords, vec!["颱風", "下雨", "Rain", "氣象"]);
        assert_eq!(names("颱風"), vec!["city_weather"]);
        assert_eq!(names("rain"), vec!["city_weather"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_keywords_caps_count_and_length() {
        let long = "字".repeat(MAX_KEYWORD_CHARS + 1);
        let many: Vec<String> = (0..40).map(|i| format!("k{i}")).collect();
        let merged = merge_keywords(&many, &[long.clone(), String::from("K0")]);
        assert_eq!(merged.len(), MAX_KEYWORDS);
        assert!(!merged.contains(&long));
        assert_eq!(merged[0], "k0");
    }

    fn spec() -> Vec<ParamSpec> {
        vec![
            param("origin", ParamType::String, true, None),
            param("passengers", ParamType::Integer, false, Some(json!(1))),
            param("maxPrice", ParamType::Number, false, None),
            param("tags", ParamType::Array, false, None),
            param(
                "notifyAlways",
                ParamType::Boolean,
                false,
                Some(json!(false)),
            ),
        ]
    }

    fn obj(value: Value) -> Params {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn validate_params_fills_defaults_and_accepts_valid_values() {
        let filled = validate_params(&spec(), &obj(json!({"origin": "XAA", "maxPrice": 1234.5})))
            .expect("valid");
        assert_eq!(filled["origin"], "XAA");
        assert_eq!(filled["passengers"], 1);
        assert_eq!(filled["notifyAlways"], false);
        assert_eq!(filled["maxPrice"], 1234.5);
        assert!(!filled.contains_key("tags"), "沒有預設值的選填參數維持缺席");
    }

    #[test]
    fn validate_params_reports_required_type_and_unknown_keys() {
        let errors = validate_params(
            &spec(),
            &obj(json!({"passengers": 1.5, "tags": "x", "colour": "red"})),
        )
        .expect_err("invalid");
        let joined = errors.join("\n");
        assert!(joined.contains("缺少必填參數「origin」"), "{joined}");
        assert!(
            joined.contains("參數「passengers」要是 integer"),
            "{joined}"
        );
        assert!(joined.contains("參數「tags」要是 array"), "{joined}");
        assert!(joined.contains("未知參數「colour」"), "{joined}");
        let errors = validate_params(&spec(), &obj(json!({"origin": null}))).expect_err("null");
        assert!(errors[0].contains("origin"));
        assert!(validate_params(&spec(), &obj(json!({"origin": "A", "passengers": 3.0}))).is_ok());
    }

    #[test]
    fn validate_spec_checks_names_duplicates_defaults_and_emptiness() {
        assert!(validate_spec(&spec()).is_empty());
        assert_eq!(validate_spec(&[]).len(), 1);
        let mut bad = spec();
        bad.push(param("origin", ParamType::String, false, None));
        bad.push(param("9lives", ParamType::String, false, None));
        bad.push(param(
            "limit",
            ParamType::Integer,
            false,
            Some(json!("ten")),
        ));
        let mut no_desc = param("city", ParamType::String, true, None);
        no_desc.description = String::new();
        bad.push(no_desc);
        let joined = validate_spec(&bad).join("\n");
        assert!(joined.contains("重複"), "{joined}");
        assert!(joined.contains("9lives"), "{joined}");
        assert!(joined.contains("default 要是 integer"), "{joined}");
        assert!(joined.contains("city"), "{joined}");
    }

    #[test]
    fn params_from_value_accepts_object_or_absent() {
        assert!(params_from_value(None).expect("none").is_empty());
        assert!(
            params_from_value(Some(&Value::Null))
                .expect("null")
                .is_empty()
        );
        assert_eq!(
            params_from_value(Some(&json!({"a": 1}))).expect("obj")["a"],
            1
        );
        assert!(params_from_value(Some(&json!([1]))).is_err());
    }
}

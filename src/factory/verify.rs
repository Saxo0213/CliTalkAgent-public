use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::catalog::validate_params;
use super::flow::StaticHits;
use super::harness::{
    COOKIE_MIN_LEN, IDENTITY_PREFIX, PRIVACY_MARKER, harness_preamble, identity_file_name,
    split_body,
};
use super::model::{Job, PRIVACY_ROTATING, ParamSpec, Params, Privacy};
use super::store;
use crate::schedule_script;
use crate::state::AppState;

const OUTPUT_MAX_CHARS: usize = 4000;

/// 這個葉節點值算不算非平凡（要檢查有沒有寫死在程式本體）。
fn nontrivial(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (trimmed.chars().count() >= 3).then(|| trimmed.to_string())
        }
        Value::Number(number) => {
            let as_f64 = number.as_f64()?;
            if as_f64 == 0.0 || as_f64 == 1.0 {
                return None;
            }
            Some(if as_f64.fract() == 0.0 && as_f64.abs() < 1e15 {
                format!("{}", as_f64 as i64)
            } else {
                number.to_string()
            })
        }
        _ => None,
    }
}

/// 收集非平凡的葉節點：(參數路徑, 值文字, 是不是數字)。
fn collect_leaves(path: &str, value: &Value, out: &mut Vec<(String, String, bool)>) {
    match value {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                collect_leaves(&format!("{path}[{index}]"), item, out);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                collect_leaves(&format!("{path}.{key}"), item, out);
            }
        }
        other => {
            if let Some(text) = nontrivial(other) {
                out.push((path.to_string(), text, other.is_number()));
            }
        }
    }
}

/// 程式本體裡有沒有「獨立的」這個數字（前後不緊鄰英數、底線或小數點）。
fn contains_number_token(body: &str, needle: &str) -> bool {
    let is_glue = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
    body.match_indices(needle).any(|(at, _)| {
        let before = body[..at].chars().next_back();
        let after = body[at + needle.len()..].chars().next();
        !before.is_some_and(is_glue) && !after.is_some_and(is_glue)
    })
}

/// 靜態檢查：回傳命中的項目（空＝通過）。
/// 參數值等於規格宣告的預設值時，它屬於工具本身的預設，程式本體可以寫它，所以略過。
pub fn static_check(body: &str, instance: &Params, specs: &[ParamSpec]) -> Vec<String> {
    let mut leaves = Vec::new();
    for (key, value) in instance {
        let is_default = specs
            .iter()
            .any(|spec| spec.name == *key && spec.default.as_ref() == Some(value));
        if is_default {
            continue;
        }
        collect_leaves(key, value, &mut leaves);
    }
    let mut hits: Vec<String> = Vec::new();
    for (path, text, is_number) in leaves {
        let found = if is_number {
            contains_number_token(body, &text)
        } else {
            body.contains(&text)
        };
        if found {
            let hit = format!("「{text}」（參數 {path}）");
            if !hits.contains(&hit) {
                hits.push(hit);
            }
        }
    }
    hits
}

pub const IDENTIFIER_MIN_CHARS: usize = 8;

const STATE_SCAN_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 遮住識別值：只露前 3 個字元與長度，findings 不轉述完整值。
fn mask_identifier(value: &str) -> String {
    let head: String = value.chars().take(3).collect();
    format!("{head}…，{} 字元", value.chars().count())
}

/// 訪客識別值檢查：程式本體出現 `privacy.observedIdentifiers` 的值（長度 ≥ 8 字元）→ 命中。
pub fn identifier_check(body: &str, observed: &[String]) -> Vec<String> {
    observed
        .iter()
        .enumerate()
        .filter_map(|(index, value)| {
            let value = value.trim();
            (value.chars().count() >= IDENTIFIER_MIN_CHARS && body.contains(value)).then(|| {
                format!(
                    "privacy.observedIdentifiers 第 {} 項（{}）",
                    index + 1,
                    mask_identifier(value)
                )
            })
        })
        .collect()
}

/// 外殼回報的一個 cookie 值：SHA-256 與 UTF-8 位元組長度。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ObservedCookie {
    pub sha256: Vec<u8>,
    pub bytes: usize,
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

/// 從 stderr 取出外殼的隱私回報行：回傳（去掉回報行的 stderr, 回報的 cookie 值）。
pub fn split_privacy_marker(stderr: &str) -> (String, Vec<ObservedCookie>) {
    let mut kept: Vec<&str> = Vec::new();
    let mut observed = Vec::new();
    for line in stderr.lines() {
        let Some(raw) = line.trim_start().strip_prefix(PRIVACY_MARKER) else {
            kept.push(line);
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(raw.trim()) else {
            kept.push(line);
            continue;
        };
        for item in value
            .get("observed")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let sha = item
                .get("sha256")
                .and_then(Value::as_str)
                .and_then(decode_hex);
            let bytes = item.get("bytes").and_then(Value::as_u64);
            if let (Some(sha256), Some(bytes)) = (sha, bytes) {
                if bytes >= COOKIE_MIN_LEN as u64 {
                    observed.push(ObservedCookie {
                        sha256,
                        bytes: bytes as usize,
                    });
                }
            }
        }
    }
    let mut cleaned = kept.join("\n");
    if stderr.ends_with('\n') && !cleaned.is_empty() {
        cleaned.push('\n');
    }
    (cleaned, observed)
}

/// 這段內容有沒有任何一段同長度位元組的 SHA-256 等於回報的 cookie 值。
fn contains_observed(content: &[u8], observed: &[ObservedCookie]) -> bool {
    let content = &content[..content.len().min(STATE_SCAN_MAX_BYTES)];
    let mut by_len: HashMap<usize, HashSet<&[u8]>> = HashMap::new();
    for item in observed {
        by_len
            .entry(item.bytes)
            .or_default()
            .insert(item.sha256.as_slice());
    }
    by_len.iter().any(|(len, targets)| {
        *len <= content.len()
            && content.windows(*len).any(|window| {
                let digest = Sha256::digest(window);
                targets.contains(&digest[..])
            })
    })
}

/// 掃一組試跑的 state 目錄：身分檔規則 ＋ cookie 值雜湊比對。`label` 用來標示是哪一組試跑。
pub fn scan_state_dir(
    label: &str,
    state_dir: &Path,
    privacy: &Privacy,
    observed: &[ObservedCookie],
) -> Vec<String> {
    let declared = (privacy.level == PRIVACY_ROTATING)
        .then(|| privacy.identity_name.as_deref().map(identity_file_name))
        .flatten();
    let mut hits = Vec::new();
    for (rel, bytes) in snapshot_dir(state_dir) {
        let file_name = Path::new(&rel)
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| rel.clone());
        let is_declared = declared.as_deref() == Some(rel.as_str());
        if is_declared {
            continue;
        }
        if file_name.to_lowercase().starts_with(IDENTITY_PREFIX) {
            hits.push(match declared.as_deref() {
                Some(expected) => format!(
                    "{label} 的 state 有身分檔「{rel}」：等級 1 只保存宣告的身分檔「{expected}」，經 rotatingIdentity 建立"
                ),
                None => format!(
                    "{label} 的 state 有身分檔「{rel}」：等級 0（無痕）每次執行都是全新的訪客，state 只存任務結果"
                ),
            });
            continue;
        }
        if !observed.is_empty() && contains_observed(&bytes, observed) {
            hits.push(format!(
                "{label} 的 state 檔「{rel}」含有本次執行收送過的 cookie 值：cookie 只留在本次執行的記憶體，state 只存任務結果"
            ));
        }
    }
    hits
}

/// 等級 1 的身分檔檢查：第 1 次試跑正常結束後要存在且格式正確；第 2 次試跑後內容不變。
pub fn identity_checks(
    file_name: &str,
    run1_ok: bool,
    after_run1: Option<&[u8]>,
    after_run2: Option<&[u8]>,
) -> Vec<String> {
    let mut hits = Vec::new();
    match after_run1 {
        None if run1_ok => hits.push(format!(
            "第 1 次試跑正常結束，state 沒有宣告的身分檔「{file_name}」：等級 1 經 rotatingIdentity 建立身分值"
        )),
        None => {}
        Some(bytes) => {
            let parsed: Option<Value> = serde_json::from_slice(bytes).ok();
            let well_formed = parsed.as_ref().is_some_and(|value| {
                value
                    .get("value")
                    .and_then(Value::as_str)
                    .is_some_and(|v| !v.is_empty())
                    && value.get("createdAt").is_some_and(Value::is_number)
            });
            if !well_formed {
                hits.push(format!(
                    "身分檔「{file_name}」的內容是 rotatingIdentity 寫入的 {{value, createdAt}}"
                ));
            }
            if after_run2 != Some(bytes) {
                hits.push(format!(
                    "第 2 次試跑改動了身分檔「{file_name}」：身分值在 maxAgeDays 天內沿用同一個"
                ));
            }
        }
    }
    hits
}

fn cap(text: &str) -> String {
    if text.chars().count() <= OUTPUT_MAX_CHARS {
        return text.to_string();
    }
    let head: String = text.chars().take(OUTPUT_MAX_CHARS).collect();
    format!("{head}\n（輸出過長，記錄前段）")
}

/// 目錄底下所有檔案的（相對路徑, 內容）快照。
fn snapshot_dir(dir: &Path) -> Vec<(String, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else if let Ok(bytes) = fs::read(&path) {
                let rel = path.strip_prefix(base).unwrap_or(&path);
                out.push((rel.display().to_string(), bytes));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

/// 一組試跑目錄：script（run.js ＋ params.json，沙箱唯讀）與 state（全新）。
struct RunSet {
    script_file: PathBuf,
    state_dir: PathBuf,
}

/// 回傳目錄的 real path（Windows 去掉 `\\?\` 前綴）。
fn real_dir(path: &Path) -> PathBuf {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    #[cfg(windows)]
    {
        let text = canon.display().to_string();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if !rest.starts_with("UNC\\") {
                return PathBuf::from(rest);
            }
        }
    }
    canon
}

fn prepare_set(
    verify_dir: &Path,
    name: &str,
    run_js: &str,
    params: &Params,
) -> Result<RunSet, String> {
    let script_dir = verify_dir.join(name).join("script");
    let state_dir = verify_dir.join(name).join("state");
    fs::create_dir_all(&script_dir).map_err(|err| format!("建不了試跑目錄：{err}"))?;
    fs::create_dir_all(&state_dir).map_err(|err| format!("建不了試跑 state 目錄：{err}"))?;
    let script_dir = real_dir(&script_dir);
    let script_file = script_dir.join("run.js");
    fs::write(&script_file, run_js).map_err(|err| format!("寫不了試跑 run.js：{err}"))?;
    let raw = serde_json::to_string_pretty(params).map_err(|err| err.to_string())?;
    fs::write(script_dir.join("params.json"), raw)
        .map_err(|err| format!("寫不了試跑 params.json：{err}"))?;
    Ok(RunSet {
        script_file,
        state_dir,
    })
}

fn run_record(
    run: u32,
    set: &str,
    note: &str,
    params: &Params,
    result: &crate::process_runner::ProcessResult,
    observed: &mut Vec<ObservedCookie>,
) -> Value {
    let outcome = schedule_script::classify_script_outcome(result);
    let (stderr, cookies) = split_privacy_marker(&result.stderr);
    let count = cookies.len();
    for cookie in cookies {
        if !observed.contains(&cookie) {
            observed.push(cookie);
        }
    }
    json!({
        "run": run,
        "set": set,
        "note": note,
        "params": params,
        "exitCode": result.code,
        "timedOut": result.timed_out,
        "outcome": outcome.status_str(),
        "stdout": cap(&result.stdout),
        "stderr": cap(&stderr),
        "observedCookieHashes": count,
    })
}

/// 跑完全部試跑、寫 `<job>/verify-run.json`，回傳同一份紀錄。
///
/// `previous`：EXTEND 時既有使用者的參數（依新規格驗證並補預設值；不符的記為沒跑並附原因）。
/// `Err`＝根本跑不起來（沒有任務卡、讀不到 run.js、找不到 node…）；腳本自己失敗是證據、不是 Err。
pub fn run_dry_runs(
    data_dir: &Path,
    job: &Job,
    previous: &[Params],
    timeout_secs: u64,
    now_ms: i64,
) -> Result<Value, String> {
    let card = job
        .task_card
        .as_ref()
        .ok_or_else(|| String::from("沒有任務卡，無法試跑"))?;
    let run_js = fs::read_to_string(store::job_run_js(data_dir, &job.id))
        .map_err(|err| format!("讀不到 run.js：{err}"))?;
    let verify_dir = store::verify_dir(data_dir, &job.id);
    if verify_dir.exists() {
        fs::remove_dir_all(&verify_dir).map_err(|err| format!("清不掉上一輪試跑目錄：{err}"))?;
    }
    let instance = &card.instance.params;
    let privacy = &card.privacy;
    let mut runs = Vec::new();
    let mut observed: Vec<ObservedCookie> = Vec::new();
    let mut state_dirs: Vec<(String, PathBuf)> = Vec::new();
    let identity_file = (privacy.level == PRIVACY_ROTATING)
        .then(|| privacy.identity_name.as_deref().map(identity_file_name))
        .flatten();

    let main = prepare_set(&verify_dir, "instance", &run_js, instance)?;
    state_dirs.push((
        String::from("第 1–3 次試跑（instance）"),
        main.state_dir.clone(),
    ));
    let mut run1_ok = false;
    let mut identity_after: Vec<Option<Vec<u8>>> = Vec::new();
    for (run, note) in [
        (1u32, "instance 參數，全新的空 state"),
        (2u32, "instance 參數，沿用第 1 次的 state"),
    ] {
        let result = schedule_script::run_sandboxed_script(
            &main.script_file,
            &main.state_dir,
            &job.id,
            timeout_secs,
        )?;
        if run == 1 {
            run1_ok = result.code == Some(0) && !result.timed_out;
        }
        if let Some(file) = identity_file.as_deref() {
            identity_after.push(fs::read(main.state_dir.join(file)).ok());
        }
        runs.push(run_record(
            run,
            "instance",
            note,
            instance,
            &result,
            &mut observed,
        ));
    }

    let offline_note = "instance 參數，斷網，沿用第 2 次的 state";
    let before = snapshot_dir(&main.state_dir);
    match schedule_script::run_sandboxed_script_offline(
        &main.script_file,
        &main.state_dir,
        &job.id,
        timeout_secs,
    )? {
        Some(result) => {
            let mut record = run_record(
                3,
                "instance",
                offline_note,
                instance,
                &result,
                &mut observed,
            );
            record["stateUnchanged"] = Value::Bool(snapshot_dir(&main.state_dir) == before);
            runs.push(record);
        }
        None => runs.push(json!({
            "run": 3,
            "set": "instance",
            "note": offline_note,
            "params": instance,
            "skipped": "這個 Node 版本的沙箱不管網路，無法模擬資料來源抓不到",
        })),
    }

    let example = &card.example_params;
    let set = prepare_set(&verify_dir, "example", &run_js, example)?;
    state_dirs.push((
        String::from("第 4 次試跑（example）"),
        set.state_dir.clone(),
    ));
    let result = schedule_script::run_sandboxed_script(
        &set.script_file,
        &set.state_dir,
        &job.id,
        timeout_secs,
    )?;
    runs.push(run_record(
        4,
        "example",
        "exampleParams，全新的空 state",
        example,
        &result,
        &mut observed,
    ));

    for (index, params) in previous.iter().enumerate() {
        let run = 5 + index as u32;
        let note = "既有使用者的參數，全新的空 state";
        match validate_params(&card.program.params, params) {
            Ok(filled) => {
                let set = prepare_set(
                    &verify_dir,
                    &format!("previous-{}", index + 1),
                    &run_js,
                    &filled,
                )?;
                state_dirs.push((
                    format!("第 {run} 次試跑（previous）"),
                    set.state_dir.clone(),
                ));
                let result = schedule_script::run_sandboxed_script(
                    &set.script_file,
                    &set.state_dir,
                    &job.id,
                    timeout_secs,
                )?;
                runs.push(run_record(
                    run,
                    "previous",
                    note,
                    &filled,
                    &result,
                    &mut observed,
                ));
            }
            Err(errors) => runs.push(json!({
                "run": run,
                "set": "previous",
                "note": note,
                "params": params,
                "skipped": format!("這組參數不符新版規格：{}", errors.join("；")),
            })),
        }
    }

    let mut privacy_hits: Vec<String> = Vec::new();
    if let Some(file) = identity_file.as_deref() {
        privacy_hits.extend(identity_checks(
            file,
            run1_ok,
            identity_after.first().cloned().flatten().as_deref(),
            identity_after.get(1).cloned().flatten().as_deref(),
        ));
    }
    for (label, dir) in &state_dirs {
        privacy_hits.extend(scan_state_dir(label, dir, privacy, &observed));
    }

    let record = json!({
        "jobId": job.id,
        "ranAt": now_ms,
        "timeoutSeconds": timeout_secs,
        "runs": runs,
        "privacyHits": privacy_hits,
    });
    store::write_json(&store::verify_record_path(data_dir, &job.id), &record)
        .map_err(|err| format!("寫不了 verify-run.json：{err}"))?;
    Ok(record)
}

/// 驗收前置的結果。
pub enum Prepared {
    StaticHits(StaticHits),
    StateHits { record: Value, hits: Vec<String> },
    Record(Value),
}

/// 驗收前置：先靜態檢查，通過才試跑；試跑後先做 state 隱私檢查，通過才交給裁決回合。
pub fn prepare(
    state: &AppState,
    data_dir: &Path,
    job: &Job,
    previous: &[Params],
) -> Result<Prepared, String> {
    let card = job
        .task_card
        .as_ref()
        .ok_or_else(|| String::from("沒有任務卡，無法驗收"))?;
    let run_js = fs::read_to_string(store::job_run_js(data_dir, &job.id))
        .map_err(|err| format!("讀不到 run.js：{err}"))?;
    let body = split_body(&run_js).ok_or_else(|| String::from("run.js 的固定外殼不完整"))?;
    if !run_js.starts_with(&harness_preamble(&card.privacy)) {
        return Err(String::from("run.js 外殼內嵌的隱私等級與任務卡不一致"));
    }
    let hits = StaticHits {
        params: static_check(body, &card.instance.params, &card.program.params),
        identifiers: identifier_check(body, &card.privacy.observed_identifiers),
    };
    if !hits.is_empty() {
        return Ok(Prepared::StaticHits(hits));
    }
    let record = run_dry_runs(
        data_dir,
        job,
        previous,
        state.config.script_timeout_seconds(),
        store::now_ms(),
    )?;
    let privacy_hits: Vec<String> = record
        .get("privacyHits")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if privacy_hits.is_empty() {
        Ok(Prepared::Record(record))
    } else {
        Ok(Prepared::StateHits {
            record,
            hits: privacy_hits,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(value: Value) -> Params {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn static_check_rule_strings_numbers_and_trivial_values() {
        let instance = params(json!({
            "origin": "XAA",
            "to": "某地",
            "code": "ab",
            "maxPrice": 3000,
            "ratio": 0.05,
            "adults": 1,
            "zero": 0,
            "flag": true,
            "dates": ["2030-01-20", {"back": "2030-01-27"}]
        }));
        let clean = "const p = params; emit(p.origin + p.to + p.maxPrice); if (x > 1) silent(); const y = arr[0];";
        assert!(static_check(clean, &instance, &[]).is_empty());

        let dirty = "const from = 'XAA'; // 某地\nif (price < 3000) emit(price * 0.05);\nconst d = '2030-01-27';";
        let hits = static_check(dirty, &instance, &[]);
        let joined = hits.join("\n");
        assert!(joined.contains("「XAA」（參數 origin）"), "{joined}");
        assert!(
            !joined.contains("（參數 to）"),
            "「某地」只有 2 字，平凡：{joined}"
        );
        assert!(joined.contains("「3000」（參數 maxPrice）"), "{joined}");
        assert!(joined.contains("「0.05」（參數 ratio）"), "{joined}");
        assert!(
            joined.contains("「2030-01-27」（參數 dates[1].back）"),
            "{joined}"
        );
        assert!(!joined.contains("ab"), "2 字字串平凡：{joined}");
        assert!(
            !joined.contains("adults") && !joined.contains("zero"),
            "0／1 平凡：{joined}"
        );
    }

    #[test]
    fn static_check_number_needs_token_boundary() {
        let instance = params(json!({"limit": 3000, "count": 25}));
        assert!(
            static_check(
                "const big = 30000; const v = 'x3000'; a.3000;",
                &instance,
                &[]
            )
            .is_empty()
        );
        assert_eq!(static_check("if (n > 3000) {}", &instance, &[]).len(), 1);
        assert_eq!(static_check("slice(0, 25)", &instance, &[]).len(), 1);
        assert!(static_check("const x = 250;", &instance, &[]).is_empty());
        let float_int = params(json!({"limit": 3000.0}));
        assert_eq!(static_check("n > 3000", &float_int, &[]).len(), 1);
    }

    #[test]
    fn static_check_skips_values_equal_to_declared_default() {
        let spec = |name: &str, default: Value| ParamSpec {
            name: name.to_string(),
            kind: serde_json::from_value(json!("number")).expect("type"),
            required: false,
            default: Some(default),
            description: String::new(),
            example: None,
        };
        let specs = vec![spec("dropPercent", json!(5)), spec("limit", json!(100))];
        let body = "const dp = Number.isFinite(x) ? x : 5; if (n > 3000) {}";
        let instance = params(json!({"dropPercent": 5, "limit": 3000}));
        let hits = static_check(body, &instance, &specs).join("\n");
        assert!(!hits.contains("dropPercent"), "{hits}");
        assert!(hits.contains("「3000」（參數 limit）"), "{hits}");
        let custom = params(json!({"dropPercent": 7}));
        assert_eq!(static_check("const dp = 7;", &custom, &specs).len(), 1);
    }

    use crate::factory::harness::compose_run_js;
    use crate::factory::model::JobStatus;
    use crate::factory::testkit;

    #[test]
    fn harness_loads_params_json_inside_real_sandbox() {
        if !testkit::sandbox_node_available() {
            eprintln!("skip: 需要 Node >= 24 的權限模型");
            return;
        }
        let dir = testkit::temp_dir("params-sandbox");
        let body = "emit(JSON.stringify({ p: params, frozen: Object.isFrozen(params) }));\n\
                    try { params.city = 'changed'; } catch (e) { emit('WRITE_BLOCKED'); }";
        let run_js = compose_run_js(body);

        let set = prepare_set(
            &dir,
            "with",
            &run_js,
            &params(json!({"city": "Taichung", "days": 3})),
        )
        .expect("prepare");
        let result =
            schedule_script::run_sandboxed_script(&set.script_file, &set.state_dir, "t1", 30)
                .expect("run");
        assert_eq!(result.code, Some(0), "stderr: {}", result.stderr);
        let first = result.stdout.lines().next().unwrap_or_default();
        let parsed: Value = serde_json::from_str(first).expect("json line");
        assert_eq!(parsed["p"], json!({"city": "Taichung", "days": 3}));
        assert_eq!(parsed["frozen"], true);
        assert!(result.stdout.contains("WRITE_BLOCKED"), "{}", result.stdout);

        let bare_dir = dir.join("bare").join("script");
        let bare_state = dir.join("bare").join("state");
        fs::create_dir_all(&bare_dir).expect("dir");
        fs::create_dir_all(&bare_state).expect("dir");
        let bare_dir = real_dir(&bare_dir);
        let bare_file = bare_dir.join("run.js");
        fs::write(&bare_file, &run_js).expect("write");
        let result =
            schedule_script::run_sandboxed_script(&bare_file, &bare_state, "t2", 30).expect("run");
        assert_eq!(result.code, Some(0), "stderr: {}", result.stderr);
        assert!(
            result.stdout.contains(r#"{"p":{},"frozen":true}"#),
            "{}",
            result.stdout
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dry_runs_record_instance_reuse_offline_example_and_previous() {
        if !testkit::sandbox_node_available() {
            eprintln!("skip: 需要 Node >= 24 的權限模型");
            return;
        }
        let dir = testkit::temp_dir("dry-runs");
        let id = store::new_job_id(1);
        let job = testkit::job_with_card(&id, JobStatus::Verifying, "city_weather");
        let body = "const seen = stateRead('seen.json') || { runs: 0 };\n\
                    seen.runs += 1;\n\
                    stateWrite('seen.json', seen);\n\
                    emit(params.city + ' runs=' + seen.runs + ' days=' + params.days);";
        store::write_text(&store::job_run_js(&dir, &id), &compose_run_js(body)).expect("run.js");
        let previous = vec![
            params(json!({"city": "Hsinchu"})),
            params(json!({"nope": 1})),
        ];
        let record = run_dry_runs(&dir, &job, &previous, 30, 42).expect("dry runs");
        let runs = record["runs"].as_array().expect("runs");
        assert_eq!(runs.len(), 6, "{record}");

        let stdout = |i: usize| {
            runs[i]["stdout"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        assert_eq!(runs[0]["set"], "instance");
        assert_eq!(stdout(0), "Taichung runs=1 days=3");
        assert_eq!(
            stdout(1),
            "Taichung runs=2 days=3",
            "第 2 次沿用第 1 次的 state"
        );
        assert_eq!(runs[2]["run"], 3);
        if runs[2].get("skipped").is_none() {
            assert_eq!(stdout(2), "Taichung runs=3 days=3");
            assert_eq!(
                runs[2]["stateUnchanged"], false,
                "本體寫了 state，要如實記下"
            );
        }
        assert_eq!(runs[3]["set"], "example");
        assert_eq!(
            stdout(3),
            "Chiayi runs=1 days=5",
            "第 4 次全新 state、參數換成 exampleParams"
        );
        assert_eq!(runs[4]["set"], "previous");
        assert_eq!(stdout(4), "Hsinchu runs=1 days=3", "既有參數補上預設值");
        assert!(
            runs[5]["skipped"]
                .as_str()
                .unwrap_or_default()
                .contains("未知參數「nope」"),
            "{}",
            runs[5]
        );

        let on_disk: Value = serde_json::from_str(
            &fs::read_to_string(store::verify_record_path(&dir, &id)).expect("verify-run.json"),
        )
        .expect("json");
        assert_eq!(on_disk, record);
        assert_eq!(on_disk["ranAt"], 42);
        let _ = fs::remove_dir_all(&dir);
    }

    fn sha256_hex(text: &str) -> String {
        Sha256::digest(text.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn observed_of(values: &[&str]) -> Vec<ObservedCookie> {
        values
            .iter()
            .map(|v| ObservedCookie {
                sha256: Sha256::digest(v.as_bytes()).to_vec(),
                bytes: v.len(),
            })
            .collect()
    }

    fn rotating(name: &str, days: u32) -> Privacy {
        Privacy {
            level: PRIVACY_ROTATING,
            reason: String::from("來源要求同一位訪客"),
            identity_name: Some(name.to_string()),
            max_age_days: Some(days),
            observed_identifiers: Vec::new(),
        }
    }

    #[test]
    fn identifier_check_flags_observed_values_and_allows_public_constants() {
        let observed = vec![
            String::from("VISITOR-9f8e7d6c5b4a"),
            String::from(" 1700000000123.abcd "),
            String::from("short12"),
        ];
        let clean = "const APP_KEY = 'PUBLIC_APP_KEY_1234567890';\n\
                     const res = await fetch(url, { headers: { 'x-app-key': APP_KEY } });\n\
                     const vid = res.headers.get('x-visitor');";
        assert!(identifier_check(clean, &observed).is_empty());
        assert!(identifier_check("const s = 'short12';", &observed).is_empty());
        assert!(identifier_check("const v = 'visitor-9F8E7D6C5B4A';", &observed).is_empty());

        let dirty = "const body = { vid: 'VISITOR-9f8e7d6c5b4a' };\n\
                     // 調查時看到 1700000000123.abcd";
        let hits = identifier_check(dirty, &observed);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits[0].contains("第 1 項") && hits[0].contains("VIS…，20 字元"));
        assert!(hits[1].contains("第 2 項"));
        assert!(
            !hits.join("").contains("9f8e7d6c5b4a"),
            "findings 不轉述完整值"
        );
    }

    #[test]
    fn privacy_marker_is_parsed_and_stripped_from_stderr() {
        let sha = sha256_hex("SESSIONVALUE0123456789");
        let stderr = format!(
            "[fetch] HTTP 500 https://a.test/x\n[factory-privacy] {{\"observed\":[{{\"sha256\":\"{sha}\",\"bytes\":22}},{{\"sha256\":\"zz\",\"bytes\":3}}]}}\n"
        );
        let (cleaned, observed) = split_privacy_marker(&stderr);
        assert_eq!(cleaned, "[fetch] HTTP 500 https://a.test/x\n");
        assert_eq!(observed, observed_of(&["SESSIONVALUE0123456789"]));
        let (same, none) = split_privacy_marker("plain\n[factory-privacy] not json");
        assert_eq!(same, "plain\n[factory-privacy] not json");
        assert!(none.is_empty());
    }

    #[test]
    fn state_scan_hits_and_non_hits() {
        let dir = testkit::temp_dir("state-scan");
        let observed = observed_of(&["SESSIONVALUE0123456789", "tok\\\"quoted-value"]);
        let write = |name: &str, text: &str| fs::write(dir.join(name), text).expect("write");
        write(
            "result.json",
            r#"{"price":1234,"lang":"zh-TW","currency":"TWD"}"#,
        );
        write("notes.txt", "SESSIONVALUE012345678 少一個字元，不算");
        let level0 = Privacy::default();
        assert!(
            scan_state_dir("第 1 次", &dir, &level0, &observed).is_empty(),
            "沒有 cookie 值、沒有身分檔"
        );

        write(
            "cache.json",
            r#"{"jar":"sid=SESSIONVALUE0123456789; lang=zh-TW"}"#,
        );
        write("escaped.json", r#"{"t":"tok\"quoted-value"}"#);
        write("__Identity_visitor.json", r#"{"value":"v","createdAt":1}"#);
        let hits = scan_state_dir("第 1 次", &dir, &level0, &observed);
        let joined = hits.join("\n");
        assert_eq!(hits.len(), 3, "{joined}");
        assert!(joined.contains("「cache.json」含有本次執行收送過的 cookie 值"));
        assert!(
            joined.contains("「escaped.json」"),
            "JSON 跳脫後的值也比對：{joined}"
        );
        assert!(joined.contains("身分檔「__Identity_visitor.json」：等級 0"));
        assert!(!joined.contains("SESSIONVALUE"), "findings 不轉述值");

        fs::remove_file(dir.join("__Identity_visitor.json")).expect("rm");
        write(
            "__identity_visitor.json",
            r#"{"value":"SESSIONVALUE0123456789","createdAt":1}"#,
        );
        write("__identity_other.json", "{}");
        let hits = scan_state_dir("第 4 次", &dir, &rotating("visitor", 7), &observed);
        let joined = hits.join("\n");
        assert_eq!(hits.len(), 3, "{joined}");
        assert!(
            !joined.contains("身分檔「__identity_visitor.json」："),
            "宣告的身分檔放行：{joined}"
        );
        assert!(joined.contains(
            "身分檔「__identity_other.json」：等級 1 只保存宣告的身分檔「__identity_visitor.json」"
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_checks_level_one_rules() {
        let good = br#"{"value":"v-123","createdAt":1700000000000}"#;
        let name = "__identity_visitor.json";
        assert!(identity_checks(name, true, Some(good), Some(good)).is_empty());
        assert!(identity_checks(name, false, None, None).is_empty());
        let missing = identity_checks(name, true, None, None);
        assert!(missing[0].contains("沒有宣告的身分檔"), "{missing:?}");
        let changed = identity_checks(
            name,
            true,
            Some(good),
            Some(br#"{"value":"v-456","createdAt":1700000000001}"#),
        );
        assert!(
            changed[0].contains("第 2 次試跑改動了身分檔"),
            "{changed:?}"
        );
        let malformed = identity_checks(
            name,
            true,
            Some(br#"{"value":"v"}"#),
            Some(br#"{"value":"v"}"#),
        );
        assert!(malformed[0].contains("{value, createdAt}"), "{malformed:?}");
    }

    #[test]
    fn rotating_identity_creates_reuses_and_expires_inside_real_sandbox() {
        if !testkit::sandbox_node_available() {
            eprintln!("skip: 需要 Node >= 24 的權限模型");
            return;
        }
        let dir = testkit::temp_dir("rotating-identity");
        let body = "(async () => {\n\
            const id = await rotatingIdentity('visitor', 7, () => 'v-' + globalThis.crypto.randomUUID());\n\
            emit('ID ' + id);\n\
            try { await rotatingIdentity('other', 7, () => 'zzzzzzzzzzzzzzzz'); } catch (e) { emit('NAME_REFUSED'); }\n\
            try { await rotatingIdentity('visitor', 3, () => 'zzzzzzzzzzzzzzzz'); } catch (e) { emit('DAYS_REFUSED'); }\n\
            try { stateWrite('copy.json', { id: id }); emit('COPY_OK'); } catch (e) { emit('COPY_REFUSED'); }\n\
            try { stateWrite('__identity_visitor.json', { value: 'x', createdAt: 1 }); emit('RESERVED_WRITE_OK'); } catch (e) { emit('RESERVED_WRITE_REFUSED'); }\n\
            try { stateRead('__IDENTITY_visitor.json'); emit('RESERVED_READ_OK'); } catch (e) { emit('RESERVED_READ_REFUSED'); }\n\
          })().catch((e) => { console.error(e && e.message); process.exitCode = 1; });";
        let privacy = rotating("visitor", 7);
        let run_js = super::super::harness::compose_run_js_with(body, &privacy);
        let set = prepare_set(&dir, "rot", &run_js, &params(json!({}))).expect("prepare");
        let identity = set.state_dir.join("__identity_visitor.json");
        let run = || {
            let result =
                schedule_script::run_sandboxed_script(&set.script_file, &set.state_dir, "t", 30)
                    .expect("run");
            assert_eq!(result.code, Some(0), "stderr: {}", result.stderr);
            result.stdout
        };
        let id_of = |stdout: &str| {
            stdout
                .lines()
                .find_map(|line| line.strip_prefix("ID "))
                .expect("ID line")
                .to_string()
        };
        let saved =
            |bytes: &[u8]| -> Value { serde_json::from_slice(bytes).expect("identity json") };

        let out1 = run();
        for marker in [
            "NAME_REFUSED",
            "DAYS_REFUSED",
            "COPY_REFUSED",
            "RESERVED_WRITE_REFUSED",
            "RESERVED_READ_REFUSED",
        ] {
            assert!(out1.contains(marker), "缺 {marker}：{out1}");
        }
        let id1 = id_of(&out1);
        assert!(id1.starts_with("v-"), "{out1}");
        let bytes1 = fs::read(&identity).expect("identity file");
        let file1 = saved(&bytes1);
        assert_eq!(file1["value"], id1.as_str());
        assert!(file1["createdAt"].is_number());
        assert!(!set.state_dir.join("copy.json").exists());

        let out2 = run();
        assert_eq!(id_of(&out2), id1);
        let bytes2 = fs::read(&identity).expect("identity file");
        assert_eq!(bytes1, bytes2);
        assert!(
            identity_checks(
                "__identity_visitor.json",
                true,
                Some(&bytes1),
                Some(&bytes2)
            )
            .is_empty()
        );
        assert!(scan_state_dir("rot", &set.state_dir, &privacy, &[]).is_empty());

        let old_created = file1["createdAt"].as_i64().expect("ms") - 8 * 86_400_000;
        fs::write(
            &identity,
            json!({"value": "old-identity-value", "createdAt": old_created}).to_string(),
        )
        .expect("age identity");
        let id3 = id_of(&run());
        assert_ne!(id3, "old-identity-value");
        assert_ne!(id3, id1);
        let file3 = saved(&fs::read(&identity).expect("identity file"));
        assert_eq!(file3["value"], id3.as_str());
        assert!(file3["createdAt"].as_i64() > Some(old_created));

        let incognito = super::super::harness::compose_run_js(
            "rotatingIdentity('visitor', 7, () => 'x').then(() => emit('ROTATE_OK'), () => emit('ROTATE_REFUSED'));",
        );
        let set0 = prepare_set(&dir, "zero", &incognito, &params(json!({}))).expect("prepare");
        let result =
            schedule_script::run_sandboxed_script(&set0.script_file, &set0.state_dir, "t0", 30)
                .expect("run");
        assert!(
            result.stdout.contains("ROTATE_REFUSED"),
            "{}",
            result.stdout
        );
        assert!(snapshot_dir(&set0.state_dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 本機 HTTP 假伺服器：每個回應都發 Set-Cookie（一長一短），本體回傳請求帶來的 cookie 標頭。
    fn cookie_server() -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let request = String::from_utf8_lossy(&buf).to_string();
                let cookie = request
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.trim()
                            .eq_ignore_ascii_case("cookie")
                            .then(|| value.trim().to_string())
                    })
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\
                     Set-Cookie: sid=SESSIONVALUE0123456789; Path=/; HttpOnly\r\n\
                     Set-Cookie: lang=zh-TW; Path=/\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{cookie}",
                    cookie.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn harness_guards_cookie_values_inside_real_sandbox() {
        if !testkit::sandbox_node_available() {
            eprintln!("skip: 需要 Node >= 24 的權限模型");
            return;
        }
        let dir = testkit::temp_dir("cookie-guard");
        let base = cookie_server();
        let body = "(async () => {\n\
            const first = await fetch(params.base + '/start');\n\
            const jar = first.headers.getSetCookie().map((c) => c.split(';')[0]).join('; ');\n\
            const second = await fetch(params.base + '/data', { headers: { cookie: jar } });\n\
            const echoed = await second.text();\n\
            emit('ECHO ' + (echoed.indexOf('sid=') !== -1 && echoed.indexOf('lang=zh-TW') !== -1));\n\
            const sid = jar.split('; ')[0].split('=')[1];\n\
            try { stateWrite('session.json', { sid: sid }); emit('SID_WRITE_OK'); }\n\
            catch (e) { emit('SID_REFUSED ' + (e.message.indexOf(sid) === -1)); }\n\
            const own = ['OUT', 'GOING', 'VALUE', '1234'].join('');\n\
            await fetch(params.base + '/pref', { headers: new Headers([['Cookie', 'pref=' + own]]) });\n\
            try { stateWrite('own.json', [own]); emit('OWN_WRITE_OK'); } catch (e) { emit('OWN_REFUSED'); }\n\
            stateWrite('prefs.json', { lang: 'zh-TW', seen: 2 });\n\
            emit('SHORT_OK');\n\
            if (params.leak) fs.writeFileSync(path.join(process.env.SCHEDULE_STATE_DIR, 'leak.txt'), 'x' + sid + 'y');\n\
          })().catch((e) => { console.error(e && e.message); process.exitCode = 1; });";
        let run_js = super::super::harness::compose_run_js(body);
        let set = prepare_set(
            &dir,
            "cookies",
            &run_js,
            &params(json!({"base": base, "leak": true})),
        )
        .expect("prepare");
        let result =
            schedule_script::run_sandboxed_script(&set.script_file, &set.state_dir, "c", 30)
                .expect("run");
        assert_eq!(result.code, Some(0), "stderr: {}", result.stderr);
        for marker in ["ECHO true", "SID_REFUSED true", "OWN_REFUSED", "SHORT_OK"] {
            assert!(
                result.stdout.contains(marker),
                "缺 {marker}：{}",
                result.stdout
            );
        }
        assert!(!set.state_dir.join("session.json").exists());
        assert!(
            set.state_dir.join("prefs.json").exists(),
            "短偏好值照常寫入"
        );

        assert!(
            !result.stderr.contains("SESSIONVALUE0123456789"),
            "{}",
            result.stderr
        );
        let (cleaned, observed) = split_privacy_marker(&result.stderr);
        assert!(!cleaned.contains(PRIVACY_MARKER.trim_end()));
        assert!(observed.contains(&observed_of(&["SESSIONVALUE0123456789"])[0]));
        assert!(observed.contains(&observed_of(&["OUTGOINGVALUE1234"])[0]));
        assert!(observed.iter().all(|item| item.bytes >= 12), "{observed:?}");

        let hits = scan_state_dir("第 1 次", &set.state_dir, &Privacy::default(), &observed);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert!(hits[0].contains("「leak.txt」"), "{hits:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_flags_observed_identifier_in_body_before_any_run() {
        let dir = testkit::temp_dir("prepare-identifier");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(3);
        let mut job = testkit::job_with_card(&id, JobStatus::Verifying, "city_weather");
        if let Some(card) = job.task_card.as_mut() {
            card.privacy.observed_identifiers = vec![String::from("VISITOR-9f8e7d6c5b4a")];
        }
        store::write_text(
            &store::job_run_js(&dir, &id),
            &compose_run_js("emit(params.city + ' VISITOR-9f8e7d6c5b4a');"),
        )
        .expect("run.js");
        match prepare(&state, &dir, &job, &[]).expect("prepare") {
            Prepared::StaticHits(hits) => {
                assert!(hits.params.is_empty(), "{hits:?}");
                assert_eq!(hits.identifiers.len(), 1, "{hits:?}");
            }
            _ => panic!("訪客識別值要在試跑前擋下"),
        }
        assert!(!store::verify_dir(&dir, &id).exists(), "沒有試跑");

        if let Some(card) = job.task_card.as_mut() {
            card.privacy = rotating("visitor", 7);
        }
        store::write_text(
            &store::job_run_js(&dir, &id),
            &compose_run_js("emit(params.city);"),
        )
        .expect("run.js");
        assert!(
            prepare(&state, &dir, &job, &[])
                .err()
                .unwrap_or_default()
                .contains("隱私等級")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_stops_at_static_hits_before_any_run() {
        let dir = testkit::temp_dir("prepare-static");
        let state = testkit::state_with(&dir);
        let id = store::new_job_id(2);
        let job = testkit::job_with_card(&id, JobStatus::Verifying, "city_weather");
        store::write_text(
            &store::job_run_js(&dir, &id),
            &compose_run_js("emit('Taichung 天氣');"),
        )
        .expect("run.js");
        match prepare(&state, &dir, &job, &[]).expect("prepare") {
            Prepared::StaticHits(hits) => {
                assert_eq!(hits.params.len(), 1, "{hits:?}");
                assert!(
                    hits.params[0].contains("「Taichung」（參數 city）"),
                    "{hits:?}"
                );
                assert!(hits.identifiers.is_empty(), "{hits:?}");
            }
            _ => panic!("寫死參數值要在試跑前擋下"),
        }
        assert!(!store::verify_dir(&dir, &id).exists(), "沒有試跑");
        let _ = fs::remove_dir_all(&dir);
    }
}

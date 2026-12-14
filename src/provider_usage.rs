use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapters::{AdapterHealth, check_health, provider_name};
use crate::model::Provider;
use crate::process_runner::{ProcessRequest, ProcessRunner};
use crate::state::AppState;

const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CLAUDE_BETA: &str = "oauth-2025-04-20";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/codex/settings/usage";
const CODEX_APP_SERVER_USAGE_NOTE: &str = "Codex 額度由 Codex app-server 的 account/rateLimits/read 自動查詢；互動式 Codex 裡輸入 /status 也看得到。";
const DEFAULT_REFRESH_SECONDS: u64 = 300;
const BACKOFF_SECONDS: u64 = 600;
const CLAUDE_USAGE_NOTE: &str = "自動查詢使用 Anthropic OAuth usage API；Claude Code 互動對話內也可輸入 /usage 或 /status 查額度。ccusage 可做本機 JSONL token/cost 統計，但不是剩餘額度。";
const CODEX_USAGE_NOTE: &str = "後端沒有資料目錄，Codex 額度不自動查詢（查詢結果與失敗退避都要存檔）。請在互動式 Codex 裡輸入 /status 查看剩餘額度與重置時間。";
const CODEX_NOT_LOGGED_IN_NOTE: &str =
    "Codex 尚未登入（找不到 auth.json），不查詢額度。到「LLM 來源」按「登入」完成後再檢查。";

const CODEX_FAILURE_BACKOFF_MIN_SECONDS: u64 = 300;
const CODEX_FORCED_RETRY_MIN_SECONDS: u64 = 30;
const CODEX_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(5);
const CODEX_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CODEX_EXIT_GRACE: Duration = Duration::from_secs(3);
const HEALTH_CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageSnapshot {
    pub providers: Vec<ProviderUsageStatus>,
    pub active_provider: String,
    pub refresh_seconds: u64,
    pub updated_at: u128,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderUsageStatus {
    pub source_id: String,
    pub provider: String,
    pub label: String,
    pub available: bool,
    pub version: Option<String>,
    pub error: Option<String>,
    pub source: String,
    pub status: String,
    pub note: Option<String>,
    pub usage_url: Option<String>,
    pub fetched_at: u128,
    pub stale: bool,
    pub last_error: Option<String>,
    pub five_hour: Option<UsageWindow>,
    pub seven_day: Option<UsageWindow>,
    pub windows: Vec<UsageWindowView>,
    pub last_failure: Option<ProviderFailureRecord>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindow {
    pub utilization: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct UsageWindowView {
    pub key: String,
    pub label: String,
    pub duration_mins: Option<u64>,
    pub utilization: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceQuotaDecision {
    Available,
    Limited,
    Exhausted { resets_at_ms: Option<u128> },
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderFailureRecord {
    pub provider: String,
    pub detail: String,
    pub recorded_at: u128,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeUsageCache {
    fetched_at: u128,
    usage: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodexUsageCache {
    fetched_at: u128,
    usage: Value,
}

/// Codex 用量查詢最近一次失敗（退避依據）。成功查詢後刪除。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CodexUsageFailure {
    failed_at: u128,
    error: String,
}

pub fn snapshot(state: &AppState, force_refresh: bool) -> ProviderUsageSnapshot {
    let active_provider = state.config.default_provider.clone();
    let refresh_seconds = state
        .config
        .provider_usage_refresh_seconds
        .max(60)
        .max(DEFAULT_REFRESH_SECONDS.min(60));
    ProviderUsageSnapshot {
        providers: vec![
            provider_status(state, Provider::Claude, force_refresh),
            provider_status(state, Provider::Codex, force_refresh),
        ],
        active_provider,
        refresh_seconds,
        updated_at: now_ms(),
    }
}

pub fn record_provider_failure(state: &AppState, provider: &Provider, detail: &str) {
    record_source_failure(state, provider, provider_name(provider), detail);
}

pub fn record_source_failure(state: &AppState, provider: &Provider, source_id: &str, detail: &str) {
    let Some(dir) = usage_dir(state) else {
        return;
    };
    let _ = fs::create_dir_all(&dir);
    let record = ProviderFailureRecord {
        provider: provider_name(provider).to_string(),
        detail: crate::provider_failover::redact_sensitive_detail(detail),
        recorded_at: now_ms(),
    };
    let path = dir.join(format!("{source_id}-last-failure.json"));
    if let Ok(raw) = serde_json::to_string_pretty(&record) {
        let _ = fs::write(path, raw);
    }
}

fn provider_status(
    state: &AppState,
    provider: Provider,
    force_refresh: bool,
) -> ProviderUsageStatus {
    let sources = state.registry.llm_sources_state();
    let provider_id = match provider {
        Provider::Claude => crate::llm_sources::SYSTEM_CLAUDE_ID,
        Provider::Codex => crate::llm_sources::SYSTEM_CODEX_ID,
    };
    let source_id = crate::llm_sources::effective_default(&sources, provider_id);
    let status = source_status(state, &source_id, force_refresh);
    crate::maintenance::record_usage_observation(
        state,
        &source_id,
        &status,
        u128::from(crate::llm_sources::now_ms()),
    );
    status
}

pub fn source_status(
    state: &AppState,
    source_id: &str,
    force_refresh: bool,
) -> ProviderUsageStatus {
    let sources = state.registry.llm_sources_state();
    let Some(source) = crate::llm_sources::find_source(&sources, source_id) else {
        return ProviderUsageStatus {
            source_id: source_id.to_string(),
            provider: String::new(),
            label: source_id.to_string(),
            available: false,
            version: None,
            error: Some(String::from("找不到 LLM 來源")),
            source: String::from("source-lookup"),
            status: String::from("unavailable"),
            note: None,
            usage_url: None,
            fetched_at: 0,
            stale: true,
            last_error: Some(String::from("找不到 LLM 來源")),
            five_hour: None,
            seven_day: None,
            windows: Vec::new(),
            last_failure: None,
        };
    };
    match source.provider.as_str() {
        crate::llm_sources::SYSTEM_CLAUDE_ID => claude_status(state, source_id, force_refresh),
        crate::llm_sources::SYSTEM_CODEX_ID => codex_status(state, source_id, force_refresh),
        _ => ProviderUsageStatus {
            source_id: source_id.to_string(),
            provider: source.provider,
            label: source.label,
            available: false,
            version: None,
            error: Some(String::from("未知 provider")),
            source: String::from("source-lookup"),
            status: String::from("unavailable"),
            note: None,
            usage_url: None,
            fetched_at: 0,
            stale: true,
            last_error: Some(String::from("未知 provider")),
            five_hour: None,
            seven_day: None,
            windows: Vec::new(),
            last_failure: None,
        },
    }
}

/// Force-refresh one explicit CLI source for the background failover recovery loop.
/// This reads provider usage only; it never sends a model prompt.
pub fn refresh_source_status(state: &AppState, source_id: &str) -> ProviderUsageStatus {
    source_status(state, source_id, true)
}

/// `--version` 健康檢查，帶 [`HEALTH_CACHE_TTL`] 的記憶體快取；`force` 一律重查。
fn cached_health(provider: Provider, force: bool) -> AdapterHealth {
    static CACHE: OnceLock<Mutex<Vec<(Instant, AdapterHealth)>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if !force {
        let entries = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((_, health)) = entries.iter().find(|(checked, health)| {
            health.provider == provider && checked.elapsed() < HEALTH_CACHE_TTL
        }) {
            return health.clone();
        }
    }
    let health = check_health(provider.clone());
    let mut entries = cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    entries.retain(|(_, cached)| cached.provider != provider);
    entries.push((Instant::now(), health.clone()));
    health
}

fn claude_status(state: &AppState, source_id: &str, force_refresh: bool) -> ProviderUsageStatus {
    let health = cached_health(Provider::Claude, force_refresh);
    let mut status = ProviderUsageStatus {
        source_id: source_id.to_string(),
        provider: String::from("claude"),
        label: String::from("Claude"),
        available: health.available,
        version: health.version,
        error: health.error,
        source: String::from("claude-oauth-usage"),
        status: String::from("unknown"),
        note: None,
        usage_url: None,
        fetched_at: 0,
        stale: false,
        last_error: None,
        five_hour: None,
        seven_day: None,
        windows: Vec::new(),
        last_failure: read_last_failure(state, source_id),
    };

    let Some(dir) = source_usage_dir(state, source_id) else {
        status.status = String::from("unconfigured");
        status.note = Some(String::from(
            "data dir is disabled; usage cache unavailable",
        ));
        return status;
    };
    let _ = fs::create_dir_all(&dir);
    let cache_path = dir.join("claude-usage-cache.json");
    let backoff_path = dir.join("claude-usage-backoff");
    let ttl_ms = state.config.provider_usage_refresh_seconds.max(60) as u128 * 1000;

    let cached = read_claude_cache(&cache_path);
    let fresh_cache = cached
        .as_ref()
        .filter(|cache| now_ms().saturating_sub(cache.fetched_at) <= ttl_ms);
    let backoff_active = file_age_ms(&backoff_path)
        .map(|age| age < (BACKOFF_SECONDS as u128 * 1000))
        .unwrap_or(false);

    let usage = if !force_refresh {
        fresh_cache.map(|cache| cache.usage.clone())
    } else {
        None
    };
    let usage = usage.or_else(|| {
        if backoff_active {
            status.stale = true;
            status.note = Some(String::from(
                "Claude usage API is in 429 backoff; showing cached data if available",
            ));
            return cached.as_ref().map(|cache| cache.usage.clone());
        }
        match fetch_claude_usage(state, source_id) {
            Ok(value) => {
                let cache = ClaudeUsageCache {
                    fetched_at: now_ms(),
                    usage: value.clone(),
                };
                if let Ok(raw) = serde_json::to_string_pretty(&cache) {
                    let _ = fs::write(&cache_path, raw);
                }
                let _ = fs::remove_file(&backoff_path);
                Some(value)
            }
            Err(err) => {
                if err.contains("429") {
                    let _ = fs::write(&backoff_path, now_ms().to_string());
                }
                status.stale = cached.is_some();
                status.last_error = Some(err.clone());
                status.note = Some(err);
                cached.as_ref().map(|cache| cache.usage.clone())
            }
        }
    });

    if let Some(usage) = usage {
        let cache_time = read_claude_cache(&cache_path)
            .map(|cache| cache.fetched_at)
            .unwrap_or_else(now_ms);
        status.fetched_at = cache_time;
        apply_claude_usage(&mut status, &usage);
        if status.note.is_none() {
            status.note = Some(String::from(CLAUDE_USAGE_NOTE));
        }
    } else if status.note.is_none() {
        status.status = String::from("unconfigured");
        status.note = Some(String::from(
            "Claude OAuth token not found. Login with Claude Code to enable automatic quota display, or open Claude Code and use /usage or /status manually.",
        ));
    }
    status
}

/// Claude OAuth usage 回應 → 相容欄位＋`windows`＋額度狀態。
fn apply_claude_usage(status: &mut ProviderUsageStatus, usage: &Value) {
    status.five_hour = parse_usage_window(usage.get("five_hour"));
    status.seven_day = parse_usage_window(usage.get("seven_day"));
    status.windows = [
        (300_u64, status.five_hour.as_ref()),
        (10_080_u64, status.seven_day.as_ref()),
    ]
    .into_iter()
    .filter_map(|(mins, window)| {
        let window = window?;
        Some(window_view(
            Some(mins),
            "",
            window.utilization,
            window.resets_at.clone(),
        ))
    })
    .collect();
    status.status = quota_status(&status.windows);
}

fn codex_status(state: &AppState, source_id: &str, force_refresh: bool) -> ProviderUsageStatus {
    let health = cached_health(Provider::Codex, force_refresh);
    let mut status = ProviderUsageStatus {
        source_id: source_id.to_string(),
        provider: String::from("codex"),
        label: String::from("Codex"),
        available: health.available,
        version: health.version.clone(),
        error: health.error.clone(),
        source: String::from("codex-app-server-rate-limits"),
        status: String::from(if health.available {
            "available"
        } else {
            "unavailable"
        }),
        note: Some(String::from(CODEX_APP_SERVER_USAGE_NOTE)),
        usage_url: Some(String::from(CODEX_USAGE_URL)),
        fetched_at: 0,
        stale: false,
        last_error: None,
        five_hour: None,
        seven_day: None,
        windows: Vec::new(),
        last_failure: read_last_failure(state, source_id),
    };

    let Some(dir) = source_usage_dir(state, source_id) else {
        status.source = String::from("codex-cli-health");
        status.note = Some(String::from(CODEX_USAGE_NOTE));
        return status;
    };
    let _ = fs::create_dir_all(&dir);

    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    let acquired = IN_FLIGHT
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok();
    let sources = state.registry.llm_sources_state();
    let runtime_env = crate::llm_sources::provider_runtime_env_for_source(
        &sources,
        &Provider::Codex,
        source_id,
        state.config.data_dir.as_deref(),
    );
    let auth_present = runtime_env
        .as_ref()
        .ok()
        .and_then(|env| env.iter().find(|(key, _)| key == "CODEX_HOME"))
        .is_some_and(|(_, home)| Path::new(home).join("auth.json").is_file());
    let request = CodexUsageRequest {
        auth_present,
        cli_error: (!health.available).then(|| {
            health
                .error
                .clone()
                .unwrap_or_else(|| String::from("Codex CLI 無法執行"))
        }),
        spawn_allowed: acquired,
        ttl_ms: state.config.provider_usage_refresh_seconds.max(60) as u128 * 1000,
        force_refresh,
        now: now_ms(),
    };
    let outcome = resolve_codex_usage(&dir, &request, &mut || {
        fetch_codex_rate_limits(state, runtime_env.as_deref().unwrap_or(&[]))
    });
    if acquired {
        IN_FLIGHT.store(false, Ordering::SeqCst);
    }
    apply_codex_outcome(&mut status, &outcome);
    status
}

/// [`resolve_codex_usage`] 的輸入。全部由呼叫端算好（不讀時鐘、不找 auth.json、不起行程）。
struct CodexUsageRequest {
    auth_present: bool,
    cli_error: Option<String>,
    spawn_allowed: bool,
    ttl_ms: u128,
    force_refresh: bool,
    now: u128,
}

#[derive(Debug, Default, PartialEq)]
struct CodexUsageOutcome {
    usage: Option<Value>,
    fetched_at: u128,
    stale: bool,
    last_error: Option<String>,
    logged_in: bool,
    attempted: bool,
}

/// Codex 用量的快取／退避決策。`fetch` 只在真的需要查的時候才被呼叫。
///
/// - 沒登入（無 auth.json）→ 不查，回報未登入。
/// - 快取還在刷新間隔內、又不是強制刷新 → 直接用快取。
/// - 上次查詢失敗 → `max(刷新間隔, 5 分鐘)` 內不自動重查；強制刷新至少隔 30 秒。
/// - 查詢失敗時**不**把錯誤吞掉：保留舊快取、標 `stale`，同時帶出錯誤原因。
fn resolve_codex_usage(
    dir: &Path,
    request: &CodexUsageRequest,
    fetch: &mut dyn FnMut() -> Result<Value, String>,
) -> CodexUsageOutcome {
    let cache_path = dir.join("codex-rate-limits-cache.json");
    let failure_path = dir.join("codex-rate-limits-failure.json");
    let cache = read_json_file::<CodexUsageCache>(&cache_path);
    let failure = read_json_file::<CodexUsageFailure>(&failure_path).filter(|failure| {
        cache
            .as_ref()
            .map(|cache| failure.failed_at > cache.fetched_at)
            .unwrap_or(true)
    });

    if !request.auth_present {
        return CodexUsageOutcome {
            logged_in: false,
            ..CodexUsageOutcome::default()
        };
    }

    let from_cache = |error: Option<String>| {
        let expired = cache
            .as_ref()
            .map(|cache| request.now.saturating_sub(cache.fetched_at) > request.ttl_ms)
            .unwrap_or(false);
        CodexUsageOutcome {
            usage: cache.as_ref().map(|cache| cache.usage.clone()),
            fetched_at: cache.as_ref().map(|cache| cache.fetched_at).unwrap_or(0),
            stale: cache.is_some() && (expired || error.is_some()),
            last_error: error,
            logged_in: true,
            attempted: false,
        }
    };

    let fresh = cache
        .as_ref()
        .is_some_and(|cache| request.now.saturating_sub(cache.fetched_at) <= request.ttl_ms);
    if fresh && !request.force_refresh {
        return from_cache(None);
    }
    if let Some(cli_error) = &request.cli_error {
        return from_cache(Some(cli_error.clone()));
    }
    if let Some(failure) = &failure {
        let age = request.now.saturating_sub(failure.failed_at);
        let backoff_ms = request
            .ttl_ms
            .max(u128::from(CODEX_FAILURE_BACKOFF_MIN_SECONDS) * 1000);
        let forced_gap_ms = u128::from(CODEX_FORCED_RETRY_MIN_SECONDS) * 1000;
        let blocked = if request.force_refresh {
            age < forced_gap_ms
        } else {
            age < backoff_ms
        };
        if blocked {
            return from_cache(Some(failure.error.clone()));
        }
    }
    if !request.spawn_allowed {
        return from_cache(failure.map(|failure| failure.error));
    }

    match fetch() {
        Ok(value) => {
            let record = CodexUsageCache {
                fetched_at: request.now,
                usage: value.clone(),
            };
            if let Ok(raw) = serde_json::to_string_pretty(&record) {
                let _ = fs::write(&cache_path, raw);
            }
            let _ = fs::remove_file(&failure_path);
            CodexUsageOutcome {
                usage: Some(value),
                fetched_at: request.now,
                stale: false,
                last_error: None,
                logged_in: true,
                attempted: true,
            }
        }
        Err(err) => {
            let record = CodexUsageFailure {
                failed_at: request.now,
                error: compact(&err, 500),
            };
            if let Ok(raw) = serde_json::to_string_pretty(&record) {
                let _ = fs::write(&failure_path, raw);
            }
            CodexUsageOutcome {
                attempted: true,
                ..from_cache(Some(record.error))
            }
        }
    }
}

/// 把決策結果套到狀態上。錯誤原因放在 `last_error`／`note`，不會被一般說明文字蓋掉。
fn apply_codex_outcome(status: &mut ProviderUsageStatus, outcome: &CodexUsageOutcome) {
    status.fetched_at = outcome.fetched_at;
    status.stale = outcome.stale;
    status.last_error = outcome.last_error.clone();
    if !outcome.logged_in {
        if status.available {
            status.status = String::from("not-logged-in");
        }
        status.note = Some(String::from(CODEX_NOT_LOGGED_IN_NOTE));
        return;
    }
    if let Some(usage) = &outcome.usage {
        if let Some(limit) = codex_limit_snapshot(usage) {
            status.windows = codex_rate_limit_windows(limit);
            status.five_hour = compat_window(&status.windows, 300);
            status.seven_day = compat_window(&status.windows, 10_080);
            if status.available {
                status.status = quota_status(&status.windows);
            }
        }
    }
    if let Some(error) = &outcome.last_error {
        status.note = Some(if outcome.usage.is_some() {
            format!("查詢失敗，顯示的是上次成功查到的資料：{error}")
        } else {
            format!("查詢失敗：{error}")
        });
    }
}

fn fetch_claude_usage(state: &AppState, source_id: &str) -> Result<Value, String> {
    let Some(token) = claude_oauth_token_for_source(state, source_id) else {
        return Err(String::from("Claude OAuth token not found"));
    };
    let result = ProcessRunner::run(ProcessRequest {
        program: String::from("curl.exe"),
        args: vec![
            String::from("-fsS"),
            String::from("--max-time"),
            String::from("8"),
            String::from("-H"),
            format!("Authorization: Bearer {token}"),
            String::from("-H"),
            format!("anthropic-beta: {CLAUDE_BETA}"),
            String::from("-H"),
            String::from("User-Agent: claude-code/2.1.76"),
            String::from("-H"),
            String::from("Accept: application/json"),
            String::from(CLAUDE_USAGE_URL),
        ],
        cwd: None,
        timeout: Some(Duration::from_secs(8)),
        env: Vec::new(),
        stdin: None,
        env_remove: Vec::new(),
        env_clear: false,
    })
    .map_err(|err| err.to_string())?;
    if result.code != Some(0) {
        let detail = if result.timed_out {
            String::from("Claude usage API timed out")
        } else {
            first_non_empty(&result.stderr)
                .or_else(|| first_non_empty(&result.stdout))
                .unwrap_or("Claude usage API failed")
                .to_string()
        };
        state.record_system_event(format!("Claude usage refresh failed: {detail}"));
        return Err(detail);
    }
    serde_json::from_str(result.stdout.trim())
        .map_err(|err| format!("invalid Claude usage JSON: {err}"))
}

fn fetch_codex_rate_limits(state: &AppState, env: &[(String, String)]) -> Result<Value, String> {
    let (program, mut args) = crate::adapters::provider_executable(Provider::Codex);
    args.extend(["app-server", "--listen", "stdio://"].map(String::from));
    let result = query_codex_app_server(&program, &args, env);
    if let Err(err) = &result {
        state.record_system_event(format!("Codex usage refresh failed: {err}"));
    }
    result
}

const CODEX_INITIALIZE_REQUEST: &str = r#"{"id":1,"method":"initialize","params":{"clientInfo":{"name":"clitalk","version":"0.1.0"},"capabilities":null}}"#;
const CODEX_INITIALIZED_NOTIFICATION: &str = r#"{"method":"initialized"}"#;
const CODEX_RATE_LIMITS_REQUEST: &str = r#"{"id":2,"method":"account/rateLimits/read"}"#;

/// 起一隻 `codex app-server`，送 `initialize` → `initialized` → `account/rateLimits/read`。
///
/// 收尾時先關 stdin 讓 app-server 自行結束，逾時才用 `taskkill /T` 結束整棵行程樹。
fn query_codex_app_server(
    program: &str,
    args: &[String],
    env: &[(String, String)],
) -> Result<Value, String> {
    let mut child = Command::new(program)
        .args(args)
        .envs(env.iter().cloned())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Codex app-server 無法啟動：{err}"))?;

    let (line_tx, line_rx) = mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
    }
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    if let Some(mut pipe) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut stderr = String::new();
            let _ = pipe.read_to_string(&mut stderr);
            let _ = stderr_tx.send(stderr);
        });
    }

    let exchange = match child.stdin.take() {
        Some(mut stdin) => {
            let result = (|| {
                write_json_line(&mut stdin, CODEX_INITIALIZE_REQUEST)?;
                wait_for_codex_response(&line_rx, 1, CODEX_INITIALIZE_TIMEOUT)?;
                write_json_line(&mut stdin, CODEX_INITIALIZED_NOTIFICATION)?;
                write_json_line(&mut stdin, CODEX_RATE_LIMITS_REQUEST)?;
                wait_for_codex_response(&line_rx, 2, CODEX_REQUEST_TIMEOUT)
            })();
            drop(stdin);
            result
        }
        None => Err(String::from("Codex app-server stdin unavailable")),
    };

    if !wait_for_exit(&mut child, CODEX_EXIT_GRACE) {
        kill_process_tree(&mut child);
    }

    exchange.map_err(|err| {
        let stderr = stderr_rx
            .recv_timeout(Duration::from_millis(500))
            .unwrap_or_default();
        match first_non_empty(&stderr) {
            Some(line) => format!("{err}（{}）", compact(line, 200)),
            None => err,
        }
    })
}

fn write_json_line(stdin: &mut impl Write, line: &str) -> Result<(), String> {
    stdin
        .write_all(line.as_bytes())
        .and_then(|_| stdin.write_all(b"\n"))
        .and_then(|_| stdin.flush())
        .map_err(|err| format!("寫入 Codex app-server 失敗：{err}"))
}

fn wait_for_exit(child: &mut Child, grace: Duration) -> bool {
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if started.elapsed() < grace => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => return false,
        }
    }
}

fn kill_process_tree(child: &mut Child) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &child.id().to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn wait_for_codex_response(
    line_rx: &mpsc::Receiver<String>,
    id: i64,
    timeout: Duration,
) -> Result<Value, String> {
    let started = Instant::now();
    while started.elapsed() < timeout {
        let remaining = timeout.saturating_sub(started.elapsed());
        match line_rx.recv_timeout(remaining.min(Duration::from_millis(200))) {
            Ok(line) => {
                let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if value.get("id").and_then(Value::as_i64) != Some(id) {
                    continue;
                }
                if let Some(error) = value.get("error") {
                    return Err(format!(
                        "Codex app-server error: {}",
                        error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown error")
                    ));
                }
                return value
                    .get("result")
                    .cloned()
                    .ok_or_else(|| String::from("Codex app-server response was missing result"));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(format!("Codex app-server 在回應 {id} 之前就結束了"));
            }
        }
    }
    Err(format!("Codex app-server response {id} timed out"))
}

fn claude_oauth_token() -> Option<String> {
    if let Ok(token) = std::env::var("CLAUDE_CODE_OAUTH_TOKEN") {
        let trimmed = token.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    let path = home.join(".claude").join(".credentials.json");
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value
        .get("claudeAiOauth")
        .and_then(|oauth| oauth.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

fn parse_usage_window(value: Option<&Value>) -> Option<UsageWindow> {
    let value = value?;
    let utilization = value.get("utilization").and_then(Value::as_f64)?;
    Some(UsageWindow {
        utilization,
        remaining_percent: (100.0 - utilization).clamp(0.0, 100.0),
        resets_at: value
            .get("resets_at")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn codex_limit_snapshot(value: &Value) -> Option<&Value> {
    value
        .get("rateLimitsByLimitId")
        .and_then(|limits| limits.get("codex"))
        .or_else(|| value.get("rateLimits"))
}

/// Codex 的 `primary`／`secondary` 只是槽位，**不代表**窗口長度：付費方案是 300／10080 分鐘，
/// free 方案只有一個 43200 分鐘（30 天）的 `primary`。一律看 `windowDurationMins` 分類。
fn codex_rate_limit_windows(limit: &Value) -> Vec<UsageWindowView> {
    let mut windows = ["primary", "secondary"]
        .into_iter()
        .filter_map(|slot| {
            let value = limit.get(slot)?;
            let utilization = value
                .get("usedPercent")
                .and_then(Value::as_f64)?
                .clamp(0.0, 100.0);
            let duration = value.get("windowDurationMins").and_then(Value::as_u64);
            let resets_at = value
                .get("resetsAt")
                .and_then(Value::as_i64)
                .and_then(unix_seconds_to_utc_iso);
            Some(window_view(duration, slot, utilization, resets_at))
        })
        .collect::<Vec<_>>();
    windows.sort_by_key(|window| window.duration_mins.unwrap_or(u64::MAX));
    windows
}

fn window_view(
    duration_mins: Option<u64>,
    slot: &str,
    utilization: f64,
    resets_at: Option<String>,
) -> UsageWindowView {
    let (key, label) = match duration_mins {
        Some(mins) => window_names(mins),
        None => (
            slot.to_string(),
            String::from(if slot == "secondary" {
                "次要額度"
            } else {
                "主要額度"
            }),
        ),
    };
    UsageWindowView {
        key,
        label,
        duration_mins,
        utilization,
        remaining_percent: (100.0 - utilization).clamp(0.0, 100.0),
        resets_at,
    }
}

/// 窗口長度（分鐘）→（短代號, 名稱）。300→「5 小時」、10080→「7 天」、43200→「30 天」。
fn window_names(mins: u64) -> (String, String) {
    if mins > 0 && mins % 1440 == 0 {
        let days = mins / 1440;
        (format!("{days}d"), format!("{days} 天"))
    } else if mins > 0 && mins % 60 == 0 {
        let hours = mins / 60;
        (format!("{hours}h"), format!("{hours} 小時"))
    } else {
        (format!("{mins}m"), format!("{mins} 分鐘"))
    }
}

fn compat_window(windows: &[UsageWindowView], duration_mins: u64) -> Option<UsageWindow> {
    windows
        .iter()
        .find(|window| window.duration_mins == Some(duration_mins))
        .map(|window| UsageWindow {
            utilization: window.utilization,
            remaining_percent: window.remaining_percent,
            resets_at: window.resets_at.clone(),
        })
}

fn unix_seconds_to_utc_iso(seconds: i64) -> Option<String> {
    if seconds < 0 {
        return None;
    }
    let days = seconds / 86_400;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    Some(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m, d)
}

/// 額度狀態看每一個窗口的最高使用率。
fn quota_status(windows: &[UsageWindowView]) -> String {
    let max_used = windows
        .iter()
        .map(|window| window.utilization)
        .fold(0.0, f64::max);
    if max_used >= 98.0 {
        String::from("exhausted")
    } else if max_used >= 90.0 {
        String::from("limited")
    } else {
        String::from("available")
    }
}

pub fn quota_decision(status: &ProviderUsageStatus) -> SourceQuotaDecision {
    if status.stale || status.windows.is_empty() {
        return SourceQuotaDecision::Unknown;
    }
    let max_used = status
        .windows
        .iter()
        .map(|window| window.utilization)
        .fold(0.0, f64::max);
    if max_used >= 98.0 {
        let resets_at_ms = status
            .windows
            .iter()
            .filter(|window| window.utilization >= 98.0)
            .filter_map(|window| window.resets_at.as_deref())
            .filter_map(parse_utc_iso_ms)
            .min();
        SourceQuotaDecision::Exhausted { resets_at_ms }
    } else if max_used >= 90.0 {
        SourceQuotaDecision::Limited
    } else {
        SourceQuotaDecision::Available
    }
}

/// ISO-8601 → epoch ms。接受 `Z` 或 `±HH:MM` 時區、可帶小數秒。
pub(crate) fn parse_utc_iso_ms(value: &str) -> Option<u128> {
    let value = value.trim();
    let (value, offset_secs) = if let Some(rest) = value.strip_suffix('Z') {
        (rest, 0_i64)
    } else {
        let split = value.len().checked_sub(6)?;
        let (rest, offset) = value.split_at(split);
        let sign = match offset.as_bytes().first()? {
            b'+' => 1_i64,
            b'-' => -1_i64,
            _ => return None,
        };
        let (hours, minutes) = offset[1..].split_once(':')?;
        let hours = hours.parse::<i64>().ok()?;
        let minutes = minutes.parse::<i64>().ok()?;
        if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
            return None;
        }
        (rest, sign * (hours * 3_600 + minutes * 60))
    };
    let (date, time) = value.split_once('T')?;
    let mut date_parts = date.split('-');
    let year = date_parts.next()?.parse::<i64>().ok()?;
    let month = date_parts.next()?.parse::<i64>().ok()?;
    let day = date_parts.next()?.parse::<i64>().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    let mut time_parts = time.split(':');
    let hour = time_parts.next()?.parse::<i64>().ok()?;
    let minute = time_parts.next()?.parse::<i64>().ok()?;
    let second_field = time_parts.next()?;
    let (second, fraction) = second_field.split_once('.').unwrap_or((second_field, ""));
    let second = second.parse::<i64>().ok()?;
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let millis = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(3)
        .fold(0_i64, |acc, digit| acc * 10 + i64::from(digit - b'0'));
    if time_parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let adjusted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?
        .checked_sub(offset_secs)?;
    u128::try_from(seconds.checked_mul(1000)?.checked_add(millis)?).ok()
}

fn source_usage_dir(state: &AppState, source_id: &str) -> Option<PathBuf> {
    if !crate::llm_sources::is_valid_source_id(source_id) {
        return None;
    }
    usage_dir(state).map(|dir| dir.join(source_id))
}

fn oauth_token_from_path(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&raw).ok()?;
    value
        .get("claudeAiOauth")
        .and_then(|oauth| oauth.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

fn claude_oauth_token_for_source(state: &AppState, source_id: &str) -> Option<String> {
    if source_id == crate::llm_sources::SYSTEM_CLAUDE_ID {
        return claude_oauth_token();
    }
    let data_dir = state.config.data_dir.as_deref()?;
    oauth_token_from_path(
        &crate::llm_sources::account_dir(data_dir, source_id).join(".credentials.json"),
    )
}

fn read_claude_cache(path: &Path) -> Option<ClaudeUsageCache> {
    read_json_file(path)
}

fn read_json_file<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn read_last_failure(state: &AppState, source_id: &str) -> Option<ProviderFailureRecord> {
    let path = usage_dir(state)?.join(format!("{source_id}-last-failure.json"));
    read_json_file(&path)
}

fn usage_dir(state: &AppState) -> Option<PathBuf> {
    state
        .config
        .data_dir
        .as_ref()
        .map(|dir| dir.join("provider-usage"))
}

fn file_age_ms(path: &Path) -> Option<u128> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = SystemTime::now().duration_since(modified).ok()?;
    Some(elapsed.as_millis())
}

fn first_non_empty(value: &str) -> Option<&str> {
    value.lines().map(str::trim).find(|line| !line.is_empty())
}

fn compact(text: &str, max_chars: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let mut out = cleaned
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    out.push('…');
    out
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

impl ProviderUsageSnapshot {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!(null))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;
    use crate::config::RuntimeConfig;
    use serde_json::json;

    const MINUTE: u128 = 60 * 1000;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-provider-usage-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn request(now: u128) -> CodexUsageRequest {
        CodexUsageRequest {
            auth_present: true,
            cli_error: None,
            spawn_allowed: true,
            ttl_ms: 5 * MINUTE,
            force_refresh: false,
            now,
        }
    }

    fn free_plan_response() -> Value {
        json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "planType": "free",
                    "primary": { "usedPercent": 0, "windowDurationMins": 43200, "resetsAt": 1700000000 },
                    "secondary": null
                }
            }
        })
    }

    fn blank_status() -> ProviderUsageStatus {
        ProviderUsageStatus {
            source_id: String::from("codex"),
            provider: String::from("codex"),
            label: String::from("Codex"),
            available: true,
            version: None,
            error: None,
            source: String::from("codex-app-server-rate-limits"),
            status: String::from("available"),
            note: Some(String::from(CODEX_APP_SERVER_USAGE_NOTE)),
            usage_url: None,
            fetched_at: 0,
            stale: false,
            last_error: None,
            five_hour: None,
            seven_day: None,
            windows: Vec::new(),
            last_failure: None,
        }
    }

    fn status_with_usage(
        utilization: f64,
        stale: bool,
        resets_at: Option<&str>,
    ) -> ProviderUsageStatus {
        let mut status = blank_status();
        status.stale = stale;
        status.windows = vec![UsageWindowView {
            key: String::from("5h"),
            label: String::from("5 小時"),
            duration_mins: Some(300),
            utilization,
            remaining_percent: (100.0 - utilization).max(0.0),
            resets_at: resets_at.map(str::to_string),
        }];
        status
    }

    #[test]
    fn quota_decision_uses_hysteresis_boundaries_and_preserves_reset_time() {
        assert_eq!(
            quota_decision(&status_with_usage(0.0, false, None)),
            SourceQuotaDecision::Available
        );
        assert_eq!(
            quota_decision(&status_with_usage(89.9, false, None)),
            SourceQuotaDecision::Available
        );
        assert_eq!(
            quota_decision(&status_with_usage(90.0, false, None)),
            SourceQuotaDecision::Limited
        );
        assert_eq!(
            quota_decision(&status_with_usage(97.9, false, None)),
            SourceQuotaDecision::Limited
        );
        assert_eq!(
            quota_decision(&status_with_usage(
                98.0,
                false,
                Some("1970-01-01T00:02:03Z")
            )),
            SourceQuotaDecision::Exhausted {
                resets_at_ms: Some(123_000)
            }
        );
        assert!(matches!(
            quota_decision(&status_with_usage(100.0, false, None)),
            SourceQuotaDecision::Exhausted { resets_at_ms: None }
        ));
    }

    #[test]
    fn quota_decision_never_unblocks_from_stale_or_missing_usage() {
        assert_eq!(
            quota_decision(&blank_status()),
            SourceQuotaDecision::Unknown
        );
        assert_eq!(
            quota_decision(&status_with_usage(10.0, true, None)),
            SourceQuotaDecision::Unknown
        );
    }

    #[test]
    fn source_usage_cache_and_managed_claude_credentials_are_isolated() {
        let dir = std::env::temp_dir().join(format!("clitalk-source-usage-{}", now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let home_a = crate::llm_sources::create_account_dir(&dir, "acct-a").unwrap();
        let home_b = crate::llm_sources::create_account_dir(&dir, "acct-b").unwrap();
        fs::write(
            home_a.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"token-a"}}"#,
        )
        .unwrap();
        fs::write(
            home_b.join(".credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"token-b"}}"#,
        )
        .unwrap();

        assert_ne!(
            source_usage_dir(&state, "acct-a"),
            source_usage_dir(&state, "acct-b")
        );
        assert_eq!(
            claude_oauth_token_for_source(&state, "acct-a").as_deref(),
            Some("token-a")
        );
        assert_eq!(
            claude_oauth_token_for_source(&state, "acct-b").as_deref(),
            Some("token-b")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failure_records_are_source_scoped_and_redact_secrets() {
        let dir = temp_dir("failure-scope");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        record_source_failure(
            &state,
            &Provider::Claude,
            "claude-a",
            "Authorization: Bearer secret-token-value",
        );

        let a = read_last_failure(&state, "claude-a").expect("A failure");
        assert!(a.detail.contains("redacted"));
        assert!(!a.detail.contains("secret-token-value"));
        assert!(read_last_failure(&state, "claude-b").is_none());
        let persisted = fs::read_to_string(
            usage_dir(&state)
                .unwrap()
                .join("claude-a-last-failure.json"),
        )
        .unwrap();
        assert!(!persisted.contains("secret-token-value"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn source_status_reads_only_the_requested_accounts_fresh_cache() {
        let dir = std::env::temp_dir().join(format!("clitalk-source-status-{}", now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        state.registry.update_llm_sources(|sources| {
            for (id, created_at) in [("acct-usage-a", 1), ("acct-usage-b", 2)] {
                sources.sources.push(crate::llm_sources::LlmSource {
                    id: String::from(id),
                    provider: String::from("claude"),
                    kind: String::from(crate::llm_sources::KIND_ACCOUNT),
                    label: String::from(id),
                    fallback_enabled: true,
                    base_url: String::new(),
                    auth_style: String::new(),
                    model_map: Default::default(),
                    created_at,
                    updated_at: created_at,
                });
            }
            true
        });
        for (id, utilization, fetched_at) in [
            ("acct-usage-a", 12.0, now_ms()),
            ("acct-usage-b", 88.0, now_ms().saturating_sub(1)),
        ] {
            let cache_dir = source_usage_dir(&state, id).expect("source cache dir");
            fs::create_dir_all(&cache_dir).unwrap();
            let cache = ClaudeUsageCache {
                fetched_at,
                usage: json!({
                    "five_hour": {"utilization": utilization, "resets_at": "2026-11-01T00:00:00Z"}
                }),
            };
            fs::write(
                cache_dir.join("claude-usage-cache.json"),
                serde_json::to_string(&cache).unwrap(),
            )
            .unwrap();
        }

        let a = source_status(&state, "acct-usage-a", false);
        let b = source_status(&state, "acct-usage-b", false);

        assert_eq!(a.source_id, "acct-usage-a");
        assert_eq!(b.source_id, "acct-usage-b");
        assert_eq!(a.windows[0].utilization, 12.0);
        assert_eq!(b.windows[0].utilization, 88.0);
        assert_ne!(a.fetched_at, b.fetched_at);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn parses_claude_usage_window() {
        let value = json!({"utilization": 39.0, "resets_at": "2026-03-14T11:00:00Z"});
        let window = parse_usage_window(Some(&value)).expect("window");
        assert_eq!(window.utilization, 39.0);
        assert_eq!(window.remaining_percent, 61.0);
        assert_eq!(window.resets_at.as_deref(), Some("2026-03-14T11:00:00Z"));
    }

    #[test]
    fn claude_usage_builds_windows_from_five_hour_and_seven_day() {
        let mut status = blank_status();
        apply_claude_usage(
            &mut status,
            &json!({
                "five_hour": {"utilization": 12.0, "resets_at": "2026-09-15T05:00:00Z"},
                "seven_day": {"utilization": 91.0, "resets_at": null}
            }),
        );
        let labels: Vec<_> = status.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["5 小時", "7 天"]);
        assert_eq!(status.windows[0].key, "5h");
        assert_eq!(status.windows[1].duration_mins, Some(10_080));
        assert!(status.five_hour.is_some() && status.seven_day.is_some());
        assert_eq!(status.status, "limited");
    }

    #[test]
    fn quota_status_considers_every_window() {
        let windows = vec![
            window_view(Some(300), "primary", 10.0, None),
            window_view(Some(43_200), "secondary", 99.0, None),
        ];
        assert_eq!(quota_status(&windows), "exhausted");
        assert_eq!(quota_status(&windows[..1]), "available");
    }

    #[test]
    fn window_labels_follow_the_duration() {
        assert_eq!(
            window_names(300),
            (String::from("5h"), String::from("5 小時"))
        );
        assert_eq!(
            window_names(10_080),
            (String::from("7d"), String::from("7 天"))
        );
        assert_eq!(
            window_names(43_200),
            (String::from("30d"), String::from("30 天"))
        );
        assert_eq!(
            window_names(120),
            (String::from("2h"), String::from("2 小時"))
        );
        assert_eq!(
            window_names(90),
            (String::from("90m"), String::from("90 分鐘"))
        );
    }

    #[test]
    fn parses_paid_plan_windows_into_compat_fields() {
        let value = json!({
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": { "usedPercent": 37, "windowDurationMins": 300, "resetsAt": 1700000000 },
                    "secondary": { "usedPercent": 60, "windowDurationMins": 10080, "resetsAt": 1700000100 }
                }
            }
        });
        let mut status = blank_status();
        apply_codex_outcome(
            &mut status,
            &CodexUsageOutcome {
                usage: Some(value),
                fetched_at: 1,
                logged_in: true,
                ..CodexUsageOutcome::default()
            },
        );
        let five = status.five_hour.as_ref().expect("5h");
        assert_eq!(five.utilization, 37.0);
        assert_eq!(five.remaining_percent, 63.0);
        assert_eq!(five.resets_at.as_deref(), Some("2023-11-14T22:13:20Z"));
        assert_eq!(status.seven_day.as_ref().expect("7d").utilization, 60.0);
        let keys: Vec<_> = status.windows.iter().map(|w| w.key.as_str()).collect();
        assert_eq!(keys, ["5h", "7d"]);
    }

    #[test]
    fn free_plan_single_window_is_labelled_30_days_not_5_hours() {
        let mut status = blank_status();
        apply_codex_outcome(
            &mut status,
            &CodexUsageOutcome {
                usage: Some(free_plan_response()),
                fetched_at: 1,
                logged_in: true,
                ..CodexUsageOutcome::default()
            },
        );
        assert_eq!(status.windows.len(), 1);
        assert_eq!(status.windows[0].key, "30d");
        assert_eq!(status.windows[0].label, "30 天");
        assert_eq!(status.windows[0].duration_mins, Some(43_200));
        assert!(status.five_hour.is_none(), "30 天窗口不可以塞進 fiveHour");
        assert!(status.seven_day.is_none());
        assert_eq!(status.status, "available");
    }

    #[test]
    fn unknown_window_duration_keeps_the_slot_name() {
        let windows = codex_rate_limit_windows(&json!({
            "primary": { "usedPercent": 5, "windowDurationMins": null, "resetsAt": null }
        }));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].key, "primary");
        assert_eq!(windows[0].label, "主要額度");
        assert_eq!(windows[0].duration_mins, None);
    }

    #[test]
    fn missing_auth_json_never_spawns_codex() {
        let dir = temp_dir("no-auth");
        let mut calls = 0;
        let outcome = resolve_codex_usage(
            &dir,
            &CodexUsageRequest {
                auth_present: false,
                force_refresh: true,
                ..request(10 * MINUTE)
            },
            &mut || {
                calls += 1;
                Ok(free_plan_response())
            },
        );
        assert_eq!(calls, 0);
        assert!(!outcome.logged_in);
        let mut status = blank_status();
        apply_codex_outcome(&mut status, &outcome);
        assert_eq!(status.status, "not-logged-in");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn success_is_cached_until_the_refresh_interval_passes() {
        let dir = temp_dir("cache");
        let mut calls = 0;
        let mut fetch = || {
            calls += 1;
            Ok(free_plan_response())
        };
        let first = resolve_codex_usage(&dir, &request(10 * MINUTE), &mut fetch);
        assert!(first.attempted && !first.stale);
        let second = resolve_codex_usage(&dir, &request(12 * MINUTE), &mut fetch);
        assert!(!second.attempted);
        assert_eq!(second.fetched_at, 10 * MINUTE);
        let third = resolve_codex_usage(&dir, &request(16 * MINUTE), &mut fetch);
        assert!(third.attempted, "過了刷新間隔要重查");
        assert_eq!(calls, 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failure_serves_stale_cache_with_the_error_and_backs_off() {
        let dir = temp_dir("backoff");
        let ok = resolve_codex_usage(
            &dir,
            &request(10 * MINUTE),
            &mut || Ok(free_plan_response()),
        );
        assert!(ok.attempted);

        let calls = std::cell::Cell::new(0);
        let mut failing = || {
            calls.set(calls.get() + 1);
            Err(String::from("Codex app-server error: not authenticated"))
        };
        let failed = resolve_codex_usage(&dir, &request(20 * MINUTE), &mut failing);
        assert!(failed.attempted && failed.stale);
        assert_eq!(failed.fetched_at, 10 * MINUTE);
        assert!(
            failed
                .last_error
                .as_deref()
                .unwrap()
                .contains("not authenticated")
        );
        assert!(failed.usage.is_some());

        for minute in [21, 23, 24] {
            let held = resolve_codex_usage(&dir, &request(minute * MINUTE), &mut failing);
            assert!(!held.attempted, "第 {minute} 分鐘還在退避");
            assert!(held.stale);
            assert!(held.last_error.is_some());
        }
        assert_eq!(calls.get(), 1);

        let retried = resolve_codex_usage(&dir, &request(26 * MINUTE), &mut failing);
        assert!(retried.attempted);
        assert_eq!(calls.get(), 2);

        let recovered =
            resolve_codex_usage(
                &dir,
                &request(40 * MINUTE),
                &mut || Ok(free_plan_response()),
            );
        assert!(recovered.attempted && !recovered.stale && recovered.last_error.is_none());
        assert!(!dir.join("codex-rate-limits-failure.json").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn backoff_is_at_least_the_refresh_interval() {
        let dir = temp_dir("backoff-ttl");
        let slow = |now| CodexUsageRequest {
            ttl_ms: 20 * MINUTE,
            ..request(now)
        };
        let mut calls = 0;
        let mut failing = || {
            calls += 1;
            Err(String::from("boom"))
        };
        resolve_codex_usage(&dir, &slow(0), &mut failing);
        assert!(!resolve_codex_usage(&dir, &slow(10 * MINUTE), &mut failing).attempted);
        assert!(resolve_codex_usage(&dir, &slow(21 * MINUTE), &mut failing).attempted);
        assert_eq!(calls, 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn forced_refresh_skips_backoff_but_not_back_to_back() {
        let dir = temp_dir("forced");
        let forced = |now| CodexUsageRequest {
            force_refresh: true,
            ..request(now)
        };
        let mut calls = 0;
        let mut failing = || {
            calls += 1;
            Err(String::from("boom"))
        };
        resolve_codex_usage(&dir, &request(0), &mut failing);
        let too_soon = resolve_codex_usage(&dir, &forced(10 * 1000), &mut failing);
        assert!(!too_soon.attempted, "連點 30 秒內不重查");
        assert!(resolve_codex_usage(&dir, &forced(40 * 1000), &mut failing).attempted);
        assert_eq!(calls, 2);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn busy_or_broken_cli_uses_the_cache_without_spawning() {
        let dir = temp_dir("busy");
        resolve_codex_usage(&dir, &request(0), &mut || Ok(free_plan_response()));
        let mut calls = 0;
        let mut fetch = || {
            calls += 1;
            Ok(free_plan_response())
        };
        let busy = resolve_codex_usage(
            &dir,
            &CodexUsageRequest {
                spawn_allowed: false,
                ..request(30 * MINUTE)
            },
            &mut fetch,
        );
        assert!(!busy.attempted && busy.stale);
        let broken = resolve_codex_usage(
            &dir,
            &CodexUsageRequest {
                cli_error: Some(String::from("program not found")),
                ..request(30 * MINUTE)
            },
            &mut fetch,
        );
        assert!(!broken.attempted && broken.stale);
        assert_eq!(broken.last_error.as_deref(), Some("program not found"));
        assert_eq!(calls, 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_note_keeps_the_error_instead_of_the_generic_note() {
        let mut status = blank_status();
        apply_codex_outcome(
            &mut status,
            &CodexUsageOutcome {
                usage: Some(free_plan_response()),
                fetched_at: 123,
                stale: true,
                last_error: Some(String::from("Codex app-server 無法啟動：program not found")),
                logged_in: true,
                attempted: true,
            },
        );
        assert!(status.stale);
        assert_eq!(status.fetched_at, 123);
        assert_eq!(status.source, "codex-app-server-rate-limits");
        assert!(
            status
                .note
                .as_deref()
                .unwrap()
                .contains("program not found")
        );
        assert!(
            status
                .last_error
                .as_deref()
                .unwrap()
                .contains("program not found")
        );
    }

    /// 起一隻 `codex app-server` 查額度（唯讀，不送模型回合）。
    #[test]
    #[ignore]
    fn live_codex_rate_limits_through_the_app_server() {
        let (program, mut args) = crate::adapters::provider_executable(Provider::Codex);
        args.extend(["app-server", "--listen", "stdio://"].map(String::from));
        println!("program={program} args={args:?}");
        let started = Instant::now();
        let value = query_codex_app_server(&program, &args, &[]).expect("codex rate limits");
        println!("elapsed={}ms", started.elapsed().as_millis());
        let mut status = blank_status();
        apply_codex_outcome(
            &mut status,
            &CodexUsageOutcome {
                usage: Some(value.clone()),
                fetched_at: now_ms(),
                logged_in: true,
                ..CodexUsageOutcome::default()
            },
        );
        println!(
            "planType={:?}",
            codex_limit_snapshot(&value).and_then(|limit| limit.get("planType"))
        );
        for window in &status.windows {
            println!(
                "window key={} label={} durationMins={:?} used={}% resetsAt={:?}",
                window.key,
                window.label,
                window.duration_mins,
                window.utilization,
                window.resets_at
            );
        }
        println!(
            "status={} fiveHour={} sevenDay={}",
            status.status,
            status.five_hour.is_some(),
            status.seven_day.is_some()
        );
        assert!(!status.windows.is_empty());
    }

    #[test]
    fn parses_reset_times_with_offsets_and_fractions() {
        let z = parse_utc_iso_ms("2026-11-02T16:00:00Z").expect("z");
        assert_eq!(
            parse_utc_iso_ms("2026-11-02T16:00:00.462757+00:00"),
            Some(z + 462)
        );
        assert_eq!(parse_utc_iso_ms("2026-11-03T00:00:00+08:00"), Some(z));
        assert_eq!(parse_utc_iso_ms("2026-11-02T11:00:00-05:00"), Some(z));
        assert_eq!(parse_utc_iso_ms("2026-11-02T16:00:00"), None);
        assert_eq!(parse_utc_iso_ms("2026-11-02T16:00:00.4x+00:00"), None);
    }
}

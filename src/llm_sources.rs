use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::adapters::{check_health, provider_executable};
use crate::model::Provider;
use crate::process_runner::{ProcessRequest, ProcessRunner};

pub const SYSTEM_CLAUDE_ID: &str = "claude";
pub const SYSTEM_CODEX_ID: &str = "codex";
pub const KIND_SYSTEM: &str = "system";
pub const KIND_ACCOUNT: &str = "account";
pub const KIND_API_KEY: &str = "apiKey";
pub const CLAUDE_HOST_AUTH_ENV: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
];
pub const AUTH_STYLE_API_KEY: &str = "x-api-key";
pub const AUTH_STYLE_BEARER: &str = "bearer";
pub const MODEL_ALIASES: [&str; 3] = ["opus", "sonnet", "haiku"];

const ACCOUNTS_DIR: &str = "llm-accounts";
const SECRETS_DIR: &str = "llm-secrets";
const ACCOUNT_MARKER: &str = ".clitalk-managed-account";
const DEFAULT_ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const CLAUDE_AUTH_ENV_VARS: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "AWS_BEARER_TOKEN_BEDROCK",
];
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
const ENDPOINT_TIMEOUT: Duration = Duration::from_secs(12);

/// 使用者登錄的來源（`account`／`apiKey`）。`system` 兩筆不存這裡。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmSource {
    pub id: String,
    pub provider: String,
    pub kind: String,
    pub label: String,
    #[serde(default = "default_true")]
    pub fallback_enabled: bool,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub auth_style: String,
    #[serde(default)]
    pub model_map: BTreeMap<String, String>,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub updated_at: u64,
}

/// 最近一次「檢查」的結果（快取；真相永遠是重新檢查）。
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmSourceStatus {
    #[serde(default)]
    pub installed: Option<bool>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub logged_in: Option<bool>,
    #[serde(default)]
    pub auth_method: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub org_id: Option<String>,
    #[serde(default)]
    pub org_name: Option<String>,
    #[serde(default)]
    pub plan: Option<String>,
    #[serde(default)]
    pub checked_at: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub duplicate_of: Option<String>,
    #[serde(default)]
    pub credentials_updated_at: Option<u64>,
}

/// registry 裡這個功能的整份資料（一次鎖內取出，避免多次加鎖看到不一致的中間態）。
#[derive(Clone, Debug, Default)]
pub struct LlmSourcesState {
    pub sources: Vec<LlmSource>,
    pub defaults: BTreeMap<String, String>,
    pub status: BTreeMap<String, LlmSourceStatus>,
    pub fallback_order: Vec<String>,
    pub fallback_overrides: BTreeMap<String, bool>,
}

fn default_true() -> bool {
    true
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_millis() as u64)
        .unwrap_or(0)
}

pub fn is_known_provider(provider: &str) -> bool {
    matches!(provider, SYSTEM_CLAUDE_ID | SYSTEM_CODEX_ID)
}

/// 來源 id 會拿去組路徑，只收英數、`-`、`_`。
pub fn is_valid_source_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

pub fn new_source_id(kind: &str) -> String {
    let prefix = if kind == KIND_API_KEY { "api" } else { "acct" };
    let mut bytes = [0u8; 5];
    if getrandom::getrandom(&mut bytes).is_err() {
        let stamp = now_ms().to_le_bytes();
        bytes.copy_from_slice(&stamp[..5]);
    }
    let hex = bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("{prefix}-{hex}")
}

pub fn system_sources() -> Vec<LlmSource> {
    [
        (SYSTEM_CLAUDE_ID, "Claude 系統預設"),
        (SYSTEM_CODEX_ID, "Codex 系統預設"),
    ]
    .into_iter()
    .map(|(id, label)| LlmSource {
        id: id.to_string(),
        provider: id.to_string(),
        kind: KIND_SYSTEM.to_string(),
        label: label.to_string(),
        fallback_enabled: true,
        base_url: String::new(),
        auth_style: String::new(),
        model_map: BTreeMap::new(),
        created_at: 0,
        updated_at: 0,
    })
    .collect()
}

/// 系統預設在前、使用者登錄的依建立時間在後。
pub fn all_sources(state: &LlmSourcesState) -> Vec<LlmSource> {
    let mut sources = system_sources();
    let mut registered = state.sources.clone();
    registered.sort_by_key(|source| source.created_at);
    sources.extend(registered);
    sources
}

pub fn find_source(state: &LlmSourcesState, id: &str) -> Option<LlmSource> {
    all_sources(state)
        .into_iter()
        .find(|source| source.id == id)
}

pub fn fallback_enabled(state: &LlmSourcesState, source: &LlmSource) -> bool {
    state
        .fallback_overrides
        .get(&source.id)
        .copied()
        .unwrap_or(source.fallback_enabled)
}

/// Return a stable, valid rotation order. Explicit entries keep their relative order; missing
/// eligible sources are appended provider-by-provider with each provider default first.
pub fn normalized_fallback_order(state: &LlmSourcesState) -> Vec<String> {
    let eligible = all_sources(state)
        .into_iter()
        .filter(|source| {
            matches!(source.kind.as_str(), KIND_SYSTEM | KIND_ACCOUNT)
                && fallback_enabled(state, source)
        })
        .collect::<Vec<_>>();
    let eligible_ids = eligible
        .iter()
        .map(|source| source.id.as_str())
        .collect::<BTreeSet<_>>();
    let mut seen = BTreeSet::<String>::new();
    let mut order = Vec::<String>::new();

    for id in &state.fallback_order {
        if eligible_ids.contains(id.as_str()) && seen.insert(id.clone()) {
            order.push(id.clone());
        }
    }

    for provider in [SYSTEM_CLAUDE_ID, SYSTEM_CODEX_ID] {
        let default_id = effective_default(state, provider);
        if eligible_ids.contains(default_id.as_str()) && seen.insert(default_id.clone()) {
            order.push(default_id);
        }
        let mut remaining = eligible
            .iter()
            .filter(|source| source.provider == provider && !seen.contains(&source.id))
            .collect::<Vec<_>>();
        remaining.sort_by_key(|source| (source.created_at, source.id.as_str()));
        for source in remaining {
            if seen.insert(source.id.clone()) {
                order.push(source.id.clone());
            }
        }
    }
    order
}

/// 某 provider 的選用來源：記錄的 id 必須還存在且屬於該 provider，否則退回系統預設。
pub fn effective_default(state: &LlmSourcesState, provider: &str) -> String {
    state
        .defaults
        .get(provider)
        .filter(|id| {
            state
                .sources
                .iter()
                .any(|source| &source.id == *id && source.provider == provider)
        })
        .cloned()
        .unwrap_or_else(|| provider.to_string())
}

pub fn account_dir(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join(ACCOUNTS_DIR).join(id)
}

/// Resolve one explicit CLI account source into subprocess environment variables.
pub fn provider_runtime_env_for_source(
    state: &LlmSourcesState,
    provider: &Provider,
    source_id: &str,
    data_dir: Option<&Path>,
) -> Result<Vec<(String, String)>, String> {
    if !is_valid_source_id(source_id) {
        return Err(String::from("CLI 帳號來源 id 無效"));
    }
    let source =
        find_source(state, source_id).ok_or_else(|| format!("找不到 CLI 帳號來源：{source_id}"))?;
    let expected_provider = match provider {
        Provider::Claude => SYSTEM_CLAUDE_ID,
        Provider::Codex => SYSTEM_CODEX_ID,
    };
    if source.provider != expected_provider {
        return Err(format!(
            "來源「{}」不屬於 {} provider",
            source.label, expected_provider
        ));
    }

    match (provider, source.kind.as_str()) {
        (Provider::Claude, KIND_SYSTEM) => Ok(Vec::new()),
        (Provider::Codex, KIND_SYSTEM) => Ok(vec![(
            String::from("CODEX_HOME"),
            default_codex_home().display().to_string(),
        )]),
        (provider, KIND_ACCOUNT) => {
            let data_dir = data_dir.ok_or_else(|| String::from("受管 CLI 帳號需要 data_dir"))?;
            let home = account_dir(data_dir, &source.id);
            let (credential, variable) = match provider {
                Provider::Claude => (".credentials.json", "CLAUDE_CONFIG_DIR"),
                Provider::Codex => ("auth.json", "CODEX_HOME"),
            };
            if !home.join(credential).is_file() {
                return Err(format!("CLI 帳號「{}」尚未登入", source.label));
            }
            Ok(vec![(String::from(variable), home.display().to_string())])
        }
        (_, _) => Err(String::from("這個來源類型不支援 CLI runtime")),
    }
}

/// Parent-process credentials override Claude's account directory. Managed Claude accounts must
/// therefore remove them explicitly instead of inheriting the backend service environment.
pub fn provider_runtime_env_remove_for_source(
    state: &LlmSourcesState,
    provider: &Provider,
    source_id: &str,
) -> Result<Vec<String>, String> {
    let source =
        find_source(state, source_id).ok_or_else(|| format!("找不到 CLI 帳號來源：{source_id}"))?;
    let expected_provider = match provider {
        Provider::Claude => SYSTEM_CLAUDE_ID,
        Provider::Codex => SYSTEM_CODEX_ID,
    };
    if source.provider != expected_provider {
        return Err(format!(
            "來源「{}」不屬於 {} provider",
            source.label, expected_provider
        ));
    }
    if *provider == Provider::Claude && source.kind == KIND_ACCOUNT {
        Ok(CLAUDE_HOST_AUTH_ENV
            .iter()
            .map(|key| (*key).to_string())
            .collect())
    } else {
        Ok(Vec::new())
    }
}

pub fn provider_runtime_env_remove(
    state: &LlmSourcesState,
    provider: &Provider,
) -> Result<Vec<String>, String> {
    let provider_id = match provider {
        Provider::Claude => SYSTEM_CLAUDE_ID,
        Provider::Codex => SYSTEM_CODEX_ID,
    };
    let source_id = effective_default(state, provider_id);
    provider_runtime_env_remove_for_source(state, provider, &source_id)
}

/// Resolve the provider's selected default source. Legacy callers use this until they carry an
/// explicit session/source identity.
pub fn provider_runtime_env(
    state: &LlmSourcesState,
    provider: &Provider,
    data_dir: Option<&Path>,
) -> Result<Vec<(String, String)>, String> {
    let provider_id = match provider {
        Provider::Claude => SYSTEM_CLAUDE_ID,
        Provider::Codex => SYSTEM_CODEX_ID,
    };
    let selected_id = effective_default(state, provider_id);
    provider_runtime_env_for_source(state, provider, &selected_id, data_dir)
}

fn secret_path(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join(SECRETS_DIR).join(format!("{id}.dpapi"))
}

pub fn key_set(data_dir: Option<&Path>, id: &str) -> bool {
    data_dir
        .map(|dir| secret_path(dir, id).is_file())
        .unwrap_or(false)
}

/// 給網頁的檢視：絕不含金鑰原文。
pub fn source_view(source: &LlmSource, state: &LlmSourcesState, data_dir: Option<&Path>) -> Value {
    let is_default = effective_default(state, &source.provider) == source.id;
    let status = state.status.get(&source.id).cloned().unwrap_or_default();
    let managed_dir = (source.kind == KIND_ACCOUNT)
        .then(|| data_dir.map(|dir| account_dir(dir, &source.id).display().to_string()))
        .flatten();
    json!({
        "id": source.id,
        "provider": source.provider,
        "kind": source.kind,
        "label": source.label,
        "builtIn": source.kind == KIND_SYSTEM,
        "isDefault": is_default,
        "inUseByAssistants": false,
        "baseUrl": (source.kind == KIND_API_KEY).then(|| source.base_url.clone()),
        "authStyle": (source.kind == KIND_API_KEY).then(|| source.auth_style.clone()),
        "modelMap": (source.kind == KIND_API_KEY).then(|| source.model_map.clone()),
        "keySet": source.kind == KIND_API_KEY && key_set(data_dir, &source.id),
        "managedDir": managed_dir,
        "createdAt": source.created_at,
        "updatedAt": source.updated_at,
        "status": status,
    })
}

pub fn list_views(state: &LlmSourcesState, data_dir: Option<&Path>) -> Value {
    Value::Array(
        all_sources(state)
            .iter()
            .map(|source| source_view(source, state, data_dir))
            .collect(),
    )
}

pub fn defaults_view(state: &LlmSourcesState) -> Value {
    json!({
        "claude": effective_default(state, SYSTEM_CLAUDE_ID),
        "codex": effective_default(state, SYSTEM_CODEX_ID),
    })
}

pub fn normalize_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let lower = trimmed.to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://")) {
        return Err(String::from("Base URL 要以 https:// 或 http:// 開頭"));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(String::from("Base URL 不能含空白"));
    }
    Ok(trimmed.to_string())
}

pub fn normalize_model_map(raw: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    MODEL_ALIASES
        .iter()
        .filter_map(|alias| {
            let value = raw.get(*alias)?.trim();
            (!value.is_empty()).then(|| (alias.to_string(), value.to_string()))
        })
        .collect()
}

pub fn create_account_dir(data_dir: &Path, id: &str) -> Result<PathBuf, String> {
    if !is_valid_source_id(id) {
        return Err(String::from("invalid source id"));
    }
    let dir = account_dir(data_dir, id);
    fs::create_dir_all(&dir).map_err(|err| format!("建立帳號目錄失敗：{err}"))?;
    fs::write(dir.join(ACCOUNT_MARKER), id).map_err(|err| format!("寫入帳號標記失敗：{err}"))?;
    Ok(dir)
}

/// 刪除受管帳號目錄。只刪帶有正確擁有者標記、且位於 `llm-accounts/` 底下的目錄。
pub fn remove_account_dir(data_dir: &Path, id: &str) -> Result<(), String> {
    if !is_valid_source_id(id) {
        return Err(String::from("invalid source id"));
    }
    let dir = account_dir(data_dir, id);
    if !dir.exists() {
        return Ok(());
    }
    let marker = fs::read_to_string(dir.join(ACCOUNT_MARKER)).unwrap_or_default();
    if marker.trim() != id {
        return Err(String::from("帳號目錄缺少擁有者標記，為安全起見不自動刪除"));
    }
    fs::remove_dir_all(&dir).map_err(|err| format!("刪除帳號目錄失敗：{err}"))
}

pub fn store_api_key(data_dir: &Path, id: &str, key: &str) -> Result<(), String> {
    if !is_valid_source_id(id) {
        return Err(String::from("invalid source id"));
    }
    let blob = dpapi::protect(key.trim().as_bytes())?;
    let path = secret_path(data_dir, id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("建立金鑰目錄失敗：{err}"))?;
    }
    crate::atomic_write::write_atomic(&path, &blob).map_err(|err| format!("寫入金鑰失敗：{err}"))
}

pub fn load_api_key(data_dir: &Path, id: &str) -> Result<Option<String>, String> {
    let path = secret_path(data_dir, id);
    if !path.is_file() {
        return Ok(None);
    }
    let blob = fs::read(&path).map_err(|err| format!("讀取金鑰失敗：{err}"))?;
    let plain = dpapi::unprotect(&blob)?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| String::from("金鑰內容無法解讀"))
}

pub fn clear_api_key(data_dir: &Path, id: &str) -> Result<(), String> {
    let path = secret_path(data_dir, id);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("刪除金鑰失敗：{err}")),
    }
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    const ENTROPY: &[u8] = b"CliTalkAgent/llm-source-api-key/v1";

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }

    fn run(input: &[u8], encrypt: bool) -> Result<Vec<u8>, String> {
        let mut input_copy = input.to_vec();
        let mut entropy_copy = ENTROPY.to_vec();
        let data_in = DataBlob {
            cb_data: input_copy.len() as u32,
            pb_data: input_copy.as_mut_ptr(),
        };
        let entropy = DataBlob {
            cb_data: entropy_copy.len() as u32,
            pb_data: entropy_copy.as_mut_ptr(),
        };
        let mut data_out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            if encrypt {
                CryptProtectData(
                    &data_in,
                    std::ptr::null(),
                    &entropy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut data_out,
                )
            } else {
                CryptUnprotectData(
                    &data_in,
                    std::ptr::null_mut(),
                    &entropy,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    CRYPTPROTECT_UI_FORBIDDEN,
                    &mut data_out,
                )
            }
        };
        if ok == 0 || data_out.pb_data.is_null() {
            return Err(String::from(if encrypt {
                "Windows DPAPI 加密失敗"
            } else {
                "Windows DPAPI 解密失敗（可能是換了 Windows 使用者）"
            }));
        }
        let output = unsafe {
            let bytes =
                std::slice::from_raw_parts(data_out.pb_data, data_out.cb_data as usize).to_vec();
            LocalFree(data_out.pb_data.cast());
            bytes
        };
        input_copy.fill(0);
        Ok(output)
    }

    pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
        run(plain, true)
    }

    pub fn unprotect(blob: &[u8]) -> Result<Vec<u8>, String> {
        run(blob, false)
    }
}

#[cfg(not(windows))]
mod dpapi {
    pub fn protect(_plain: &[u8]) -> Result<Vec<u8>, String> {
        Err(String::from("API 金鑰加密儲存目前只支援 Windows"))
    }

    pub fn unprotect(_blob: &[u8]) -> Result<Vec<u8>, String> {
        Err(String::from("API 金鑰加密儲存目前只支援 Windows"))
    }
}

fn provider_of(source: &LlmSource) -> Provider {
    if source.provider == SYSTEM_CODEX_ID {
        Provider::Codex
    } else {
        Provider::Claude
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// 跑一次檢查。系統預設多做版本檢查；受管帳號在登入檔出現前不另開行程（登入期間網頁每幾秒輪詢一次）。
pub fn check_source(source: &LlmSource, data_dir: Option<&Path>) -> LlmSourceStatus {
    let mut status = match (source.kind.as_str(), source.provider.as_str()) {
        (KIND_SYSTEM, provider) => {
            let health = check_health(provider_of(source));
            let mut status = if provider == SYSTEM_CODEX_ID {
                codex_auth_from_home(&default_codex_home())
            } else if health.available {
                claude_auth_status(None)
            } else {
                LlmSourceStatus::default()
            };
            status.installed = Some(health.available);
            status.version = health.version;
            if !health.available && status.error.is_none() {
                status.error = health.error;
            }
            status
        }
        (KIND_ACCOUNT, provider) => match data_dir {
            None => LlmSourceStatus {
                error: Some(String::from("後端沒有資料目錄，無法使用受管帳號")),
                ..LlmSourceStatus::default()
            },
            Some(data_dir) => {
                let dir = account_dir(data_dir, &source.id);
                if provider == SYSTEM_CODEX_ID {
                    codex_auth_from_home(&dir)
                } else if !dir.join(".credentials.json").is_file() {
                    LlmSourceStatus {
                        logged_in: Some(false),
                        ..LlmSourceStatus::default()
                    }
                } else {
                    claude_auth_status(Some(&dir))
                }
            }
        },
        (KIND_API_KEY, _) => LlmSourceStatus {
            logged_in: Some(key_set(data_dir, &source.id)),
            ..LlmSourceStatus::default()
        },
        _ => LlmSourceStatus {
            error: Some(String::from("未知的來源種類")),
            ..LlmSourceStatus::default()
        },
    };
    status.credentials_updated_at = credentials_file(source, data_dir).and_then(|path| {
        let modified = fs::metadata(path).ok()?.modified().ok()?;
        Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
    });
    status.checked_at = Some(now_ms());
    status
}

fn credentials_file(source: &LlmSource, data_dir: Option<&Path>) -> Option<PathBuf> {
    let home = match source.kind.as_str() {
        KIND_ACCOUNT => account_dir(data_dir?, &source.id),
        KIND_SYSTEM if source.provider == SYSTEM_CODEX_ID => default_codex_home(),
        KIND_SYSTEM => default_claude_config_dir(),
        _ => return None,
    };
    Some(if source.provider == SYSTEM_CODEX_ID {
        home.join("auth.json")
    } else {
        home.join(".credentials.json")
    })
}

fn user_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn default_claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| user_home().join(".claude"))
}

/// 同一 provider 下 email（＋組織）相同的來源互相標成重複。
pub fn mark_duplicates(state: &mut LlmSourcesState) {
    let sources = all_sources(state);
    let identity = |id: &str| -> Option<(String, String)> {
        let status = state.status.get(id)?;
        let email = status.email.as_deref()?.trim().to_ascii_lowercase();
        (!email.is_empty() && status.logged_in == Some(true))
            .then(|| (email, status.org_id.clone().unwrap_or_default()))
    };
    let mut duplicate_of = BTreeMap::new();
    for (index, source) in sources.iter().enumerate() {
        let Some(mine) = identity(&source.id) else {
            continue;
        };
        let earlier = sources[..index].iter().find(|other| {
            other.provider == source.provider
                && other.kind != KIND_API_KEY
                && identity(&other.id).as_ref() == Some(&mine)
        });
        if let Some(other) = earlier {
            duplicate_of.insert(source.id.clone(), other.id.clone());
        }
    }
    for (id, status) in state.status.iter_mut() {
        status.duplicate_of = duplicate_of.get(id).cloned();
    }
}

fn claude_auth_status(config_dir: Option<&Path>) -> LlmSourceStatus {
    let result = ProcessRunner::run(claude_auth_status_request(config_dir));
    match result {
        Ok(result) if result.timed_out => LlmSourceStatus {
            error: Some(String::from("claude auth status 逾時")),
            ..LlmSourceStatus::default()
        },
        Ok(result) => parse_claude_auth_status(&result.stdout).unwrap_or_else(|| LlmSourceStatus {
            error: Some(format!(
                "無法解讀 claude auth status 的輸出（exit {:?}）",
                result.code
            )),
            ..LlmSourceStatus::default()
        }),
        Err(err) => LlmSourceStatus {
            error: Some(format!("無法執行 claude：{err}")),
            ..LlmSourceStatus::default()
        },
    }
}

fn claude_auth_status_request(config_dir: Option<&Path>) -> ProcessRequest {
    let (program, mut args) = provider_executable(Provider::Claude);
    args.extend(["auth", "status", "--json"].map(String::from));
    let env = config_dir
        .map(|dir| vec![(String::from("CLAUDE_CONFIG_DIR"), dir.display().to_string())])
        .unwrap_or_default();
    ProcessRequest {
        program,
        args,
        cwd: None,
        timeout: Some(STATUS_TIMEOUT),
        env,
        stdin: None,
        env_remove: config_dir.map_or_else(Vec::new, |_| {
            CLAUDE_HOST_AUTH_ENV
                .iter()
                .map(|key| (*key).to_string())
                .collect()
        }),
        env_clear: false,
    }
}

/// `claude auth status --json`：`{loggedIn, authMethod, apiProvider, email, orgId, orgName, subscriptionType}`。
pub fn parse_claude_auth_status(stdout: &str) -> Option<LlmSourceStatus> {
    let start = stdout.find('{')?;
    let value = serde_json::from_str::<Value>(stdout[start..].trim()).ok()?;
    let text = |key: &str| non_empty(value.get(key).and_then(Value::as_str));
    Some(LlmSourceStatus {
        logged_in: Some(
            value
                .get("loggedIn")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        auth_method: text("authMethod"),
        email: text("email"),
        org_id: text("orgId"),
        org_name: text("orgName"),
        plan: text("subscriptionType"),
        ..LlmSourceStatus::default()
    })
}

/// `CODEX_HOME`，沒設就是 `~/.codex`。用量查詢（`provider_usage`）也用它判斷有沒有登入。
pub(crate) fn default_codex_home() -> PathBuf {
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|value| !value.is_empty()) {
        return PathBuf::from(home);
    }
    user_home().join(".codex")
}

/// Codex 的登入狀態直接讀 `<CODEX_HOME>/auth.json`，不另開 codex 行程。
fn codex_auth_from_home(home: &Path) -> LlmSourceStatus {
    match fs::read_to_string(home.join("auth.json")) {
        Ok(raw) => parse_codex_auth(&raw),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => LlmSourceStatus {
            logged_in: Some(false),
            ..LlmSourceStatus::default()
        },
        Err(err) => LlmSourceStatus {
            error: Some(format!("讀取 Codex auth.json 失敗：{err}")),
            ..LlmSourceStatus::default()
        },
    }
}

/// `auth.json`：`{auth_mode, OPENAI_API_KEY, tokens:{id_token, access_token, refresh_token, account_id}}`；
/// 身分從 `id_token`（JWT）的 claims 取：`email`、`https://api.openai.com/auth.chatgpt_plan_type`。
pub fn parse_codex_auth(raw: &str) -> LlmSourceStatus {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return LlmSourceStatus {
            error: Some(String::from("Codex auth.json 格式無法解讀")),
            ..LlmSourceStatus::default()
        };
    };
    let api_key = non_empty(value.get("OPENAI_API_KEY").and_then(Value::as_str)).is_some();
    let claims = value
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .and_then(decode_jwt_claims);
    let has_tokens = value
        .pointer("/tokens/refresh_token")
        .and_then(Value::as_str)
        .is_some_and(|token| !token.is_empty());
    let auth = claims
        .as_ref()
        .and_then(|claims| claims.get("https://api.openai.com/auth"));
    LlmSourceStatus {
        logged_in: Some(has_tokens || api_key),
        auth_method: non_empty(value.get("auth_mode").and_then(Value::as_str))
            .or_else(|| api_key.then(|| String::from("apikey"))),
        email: claims
            .as_ref()
            .and_then(|claims| non_empty(claims.get("email").and_then(Value::as_str))),
        org_id: auth
            .and_then(|auth| non_empty(auth.get("chatgpt_account_id").and_then(Value::as_str))),
        plan: auth
            .and_then(|auth| non_empty(auth.get("chatgpt_plan_type").and_then(Value::as_str))),
        ..LlmSourceStatus::default()
    }
}

fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn quote_cmd_arg(arg: &str) -> String {
    if arg.contains(' ') && !arg.starts_with('"') {
        format!("\"{arg}\"")
    } else {
        arg.to_string()
    }
}

/// 在伺服器電腦上開一個看得見的主控台跑 CLI 自己的登入指令；受管帳號以環境變數指向帳號目錄。
pub fn launch_login(source: &LlmSource, data_dir: Option<&Path>) -> Result<(), String> {
    let provider = provider_of(source);
    let (program, mut args) = provider_executable(provider.clone());
    let mut env: Vec<(&str, PathBuf)> = Vec::new();
    match provider {
        Provider::Claude => args.extend(["auth", "login", "--claudeai"].map(String::from)),
        Provider::Codex => args.push(String::from("login")),
    }
    if source.kind == KIND_ACCOUNT {
        let data_dir = data_dir.ok_or("後端沒有資料目錄，無法使用受管帳號")?;
        let dir = create_account_dir(data_dir, &source.id)?;
        env.push(match provider {
            Provider::Claude => ("CLAUDE_CONFIG_DIR", dir),
            Provider::Codex => ("CODEX_HOME", dir),
        });
    } else if source.kind != KIND_SYSTEM {
        return Err(String::from("這種來源不需要登入"));
    }

    #[cfg(windows)]
    {
        let command_line = std::iter::once(program.as_str())
            .chain(args.iter().map(String::as_str))
            .map(quote_cmd_arg)
            .collect::<Vec<_>>()
            .join(" ");
        let mut command = Command::new("cmd");
        command.args([
            "/C",
            "start",
            "CliTalkAgent Login",
            "cmd",
            "/K",
            &command_line,
        ]);
        for (key, value) in &env {
            command.env(key, value);
        }
        if source.kind == KIND_ACCOUNT && matches!(provider, Provider::Claude) {
            for var in CLAUDE_AUTH_ENV_VARS {
                command.env_remove(var);
            }
        }
        command.spawn().map(|_| ()).map_err(|err| err.to_string())
    }

    #[cfg(not(windows))]
    {
        let _ = (program, args, env, quote_cmd_arg("x"), Command::new("true"));
        Err(String::from("登入視窗目前只支援 Windows"))
    }
}

/// `GET {baseUrl}/v1/models`：只驗證「連得上＋金鑰被接受」，不送任何對話（不花 token）。
pub fn test_endpoint(source: &LlmSource, api_key: &str) -> Value {
    let base = if source.base_url.trim().is_empty() {
        DEFAULT_ANTHROPIC_BASE_URL
    } else {
        source.base_url.trim().trim_end_matches('/')
    };
    let url = format!("{base}/v1/models");
    let agent = ureq::builder()
        .timeout_connect(ENDPOINT_TIMEOUT)
        .timeout_read(ENDPOINT_TIMEOUT)
        .redirects(3)
        .build();
    let mut request = agent
        .get(&url)
        .set("anthropic-version", "2023-06-01")
        .set("accept", "application/json");
    request = if source.auth_style == AUTH_STYLE_BEARER {
        request.set("authorization", &format!("Bearer {api_key}"))
    } else {
        request.set("x-api-key", api_key)
    };
    match request.call() {
        Ok(response) => {
            let status = response.status();
            let models = response
                .into_string()
                .ok()
                .and_then(|body| serde_json::from_str::<Value>(&body).ok())
                .and_then(|body| body.get("data").and_then(Value::as_array).cloned())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("id").and_then(Value::as_str))
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            json!({
                "ok": true,
                "httpStatus": status,
                "models": models,
                "message": if models.is_empty() {
                    String::from("連線成功，金鑰被接受")
                } else {
                    format!("連線成功，端點回報 {} 個模型", models.len())
                },
            })
        }
        Err(ureq::Error::Status(code, _)) => {
            let message = match code {
                401 | 403 => format!("金鑰被拒（HTTP {code}）"),
                404 => String::from(
                    "連得上端點，但它沒有提供模型清單（/v1/models）；不代表不能用，請確認 Base URL",
                ),
                429 => String::from("端點回報請求過多（HTTP 429），金鑰應該有效，稍後再試"),
                _ => format!("端點回應 HTTP {code}"),
            };
            json!({
                "ok": code == 429,
                "httpStatus": code,
                "models": [],
                "message": message,
            })
        }
        Err(ureq::Error::Transport(transport)) => json!({
            "ok": false,
            "models": [],
            "message": format!("連不上端點：{}", transport.kind()),
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;

    #[test]
    fn claude_auth_status_json_is_parsed() {
        let status = parse_claude_auth_status(
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","email":"a@b.c","orgId":"o1","orgName":"Org","subscriptionType":"max"}"#,
        )
        .expect("parse");
        assert_eq!(status.logged_in, Some(true));
        assert_eq!(status.email.as_deref(), Some("a@b.c"));
        assert_eq!(status.org_name.as_deref(), Some("Org"));
        assert_eq!(status.plan.as_deref(), Some("max"));
        let logged_out = parse_claude_auth_status(r#"{"loggedIn":false}"#).expect("parse");
        assert_eq!(logged_out.logged_in, Some(false));
        assert!(parse_claude_auth_status("not json").is_none());
    }

    #[test]
    fn managed_claude_auth_check_removes_host_credentials() {
        let request = claude_auth_status_request(Some(Path::new("managed-claude-home")));
        assert_eq!(
            request.env_remove,
            CLAUDE_HOST_AUTH_ENV
                .iter()
                .map(|key| (*key).to_string())
                .collect::<Vec<_>>()
        );
        assert!(
            request.env.iter().any(|(key, value)| {
                key == "CLAUDE_CONFIG_DIR" && value == "managed-claude-home"
            })
        );

        assert!(claude_auth_status_request(None).env_remove.is_empty());
    }

    #[test]
    fn managed_claude_remains_eligible_when_the_host_has_an_api_key() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-managed-auth-check-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let account_home = create_account_dir(&dir, "claude-managed").expect("account dir");
        fs::write(account_home.join(".credentials.json"), "{}").expect("credential marker");
        let script_path = dir.join("claude-auth-status.cmd");
        fs::write(
            &script_path,
            "@echo off\r\necho {\"loggedIn\":true,\"authMethod\":\"claude.ai\"}\r\n",
        )
        .expect("fake Claude auth status");
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            String::from("cmd"),
            vec![String::from("/C"), script_path.display().to_string()],
        );
        let previous = std::env::var_os("ANTHROPIC_API_KEY");
        unsafe { std::env::set_var("ANTHROPIC_API_KEY", "host-key-must-not-win") };
        let source = LlmSource {
            id: String::from("claude-managed"),
            provider: String::from(SYSTEM_CLAUDE_ID),
            kind: String::from(KIND_ACCOUNT),
            label: String::from("Claude Managed"),
            fallback_enabled: true,
            base_url: String::new(),
            auth_style: String::new(),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        };
        let status = check_source(&source, Some(&dir));
        match previous {
            Some(value) => unsafe { std::env::set_var("ANTHROPIC_API_KEY", value) },
            None => unsafe { std::env::remove_var("ANTHROPIC_API_KEY") },
        }

        assert_eq!(status.logged_in, Some(true));
        assert!(status.error.is_none(), "{:?}", status.error);
        let mut sources = LlmSourcesState::default();
        sources.sources.push(source);
        sources
            .status
            .insert(String::from("claude-managed"), status);
        assert!(
            crate::provider_failover::source_candidates(&sources)
                .iter()
                .any(|candidate| candidate.source_id == "claude-managed")
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_identity_comes_from_the_id_token_claims() {
        let claims = json!({
            "email": "x@y.z",
            "https://api.openai.com/auth": {"chatgpt_plan_type": "plus", "chatgpt_account_id": "acc"}
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        let raw = json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": null,
            "tokens": {"id_token": format!("h.{payload}.s"), "refresh_token": "r", "access_token": "a"}
        })
        .to_string();
        let status = parse_codex_auth(&raw);
        assert_eq!(status.logged_in, Some(true));
        assert_eq!(status.email.as_deref(), Some("x@y.z"));
        assert_eq!(status.plan.as_deref(), Some("plus"));
        assert_eq!(status.auth_method.as_deref(), Some("chatgpt"));
        assert_eq!(parse_codex_auth("{}").logged_in, Some(false));
    }

    #[test]
    fn default_falls_back_to_system_when_the_selected_source_is_gone() {
        let mut state = LlmSourcesState::default();
        state
            .defaults
            .insert(String::from("claude"), String::from("api-gone"));
        assert_eq!(effective_default(&state, "claude"), "claude");
        state.sources.push(LlmSource {
            id: String::from("api-gone"),
            provider: String::from("claude"),
            kind: String::from(KIND_API_KEY),
            label: String::from("x"),
            fallback_enabled: false,
            base_url: String::new(),
            auth_style: String::new(),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        });
        assert_eq!(effective_default(&state, "claude"), "api-gone");
        assert_eq!(effective_default(&state, "codex"), "codex");
    }

    #[test]
    fn legacy_registered_source_defaults_to_rotation_enabled() {
        let source: LlmSource = serde_json::from_value(json!({
            "id": "acct-legacy",
            "provider": "claude",
            "kind": "account",
            "label": "Legacy"
        }))
        .expect("legacy source must load");

        assert!(source.fallback_enabled);
    }

    #[test]
    fn fallback_order_defaults_to_provider_defaults_then_creation_order() {
        let mut state = LlmSourcesState::default();
        for (id, provider, created_at) in [
            ("acct-claude-a", "claude", 10),
            ("acct-claude-b", "claude", 20),
            ("acct-codex-a", "codex", 30),
            ("acct-codex-b", "codex", 40),
            ("api-ignored", "claude", 5),
        ] {
            state.sources.push(LlmSource {
                id: String::from(id),
                provider: String::from(provider),
                kind: String::from(if id.starts_with("api-") {
                    KIND_API_KEY
                } else {
                    KIND_ACCOUNT
                }),
                label: String::from(id),
                fallback_enabled: !id.starts_with("api-"),
                base_url: String::new(),
                auth_style: String::new(),
                model_map: BTreeMap::new(),
                created_at,
                updated_at: created_at,
            });
        }
        state.defaults.insert(
            String::from(SYSTEM_CLAUDE_ID),
            String::from("acct-claude-b"),
        );
        state
            .defaults
            .insert(String::from(SYSTEM_CODEX_ID), String::from("acct-codex-b"));

        assert_eq!(
            normalized_fallback_order(&state),
            vec![
                "acct-claude-b",
                "claude",
                "acct-claude-a",
                "acct-codex-b",
                "codex",
                "acct-codex-a",
            ]
        );
    }

    #[test]
    fn fallback_order_deduplicates_and_excludes_ineligible_sources() {
        let mut state = LlmSourcesState::default();
        state.sources = vec![
            LlmSource {
                id: String::from("acct-a"),
                provider: String::from(SYSTEM_CLAUDE_ID),
                kind: String::from(KIND_ACCOUNT),
                label: String::from("A"),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: BTreeMap::new(),
                created_at: 1,
                updated_at: 1,
            },
            LlmSource {
                id: String::from("acct-b"),
                provider: String::from(SYSTEM_CODEX_ID),
                kind: String::from(KIND_ACCOUNT),
                label: String::from("B"),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: BTreeMap::new(),
                created_at: 2,
                updated_at: 2,
            },
            LlmSource {
                id: String::from("api-no-rotate"),
                provider: String::from(SYSTEM_CLAUDE_ID),
                kind: String::from(KIND_API_KEY),
                label: String::from("API"),
                fallback_enabled: false,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: BTreeMap::new(),
                created_at: 3,
                updated_at: 3,
            },
        ];
        state.fallback_order = vec![
            String::from("acct-b"),
            String::from("api-no-rotate"),
            String::from("acct-b"),
            String::from("missing"),
        ];

        assert_eq!(
            normalized_fallback_order(&state),
            vec!["acct-b", "claude", "acct-a", "codex"]
        );
    }

    #[test]
    fn system_source_rotation_can_be_disabled_by_override() {
        let mut state = LlmSourcesState::default();
        state
            .fallback_overrides
            .insert(String::from(SYSTEM_CLAUDE_ID), false);

        assert_eq!(normalized_fallback_order(&state), vec!["codex"]);
    }

    #[test]
    fn provider_runtime_env_uses_the_system_codex_home() {
        let state = LlmSourcesState::default();

        let env = provider_runtime_env(&state, &Provider::Codex, None).expect("codex env");

        assert_eq!(
            env,
            vec![(
                String::from("CODEX_HOME"),
                default_codex_home().display().to_string()
            )]
        );
        assert!(
            provider_runtime_env(&state, &Provider::Claude, None)
                .expect("claude env")
                .is_empty()
        );
    }

    #[test]
    fn provider_runtime_env_for_source_isolates_both_managed_cli_accounts() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-cli-runtime-accounts-{}",
            new_source_id("account")
        ));
        let claude_home = create_account_dir(&dir, "acct-claude").expect("claude account");
        fs::write(claude_home.join(".credentials.json"), r#"{"oauth":true}"#).unwrap();
        let codex_home = create_account_dir(&dir, "acct-codex").expect("codex account");
        fs::write(codex_home.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
        let mut state = LlmSourcesState::default();
        for (id, provider) in [("acct-claude", "claude"), ("acct-codex", "codex")] {
            state.sources.push(LlmSource {
                id: String::from(id),
                provider: String::from(provider),
                kind: String::from(KIND_ACCOUNT),
                label: String::from(id),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: BTreeMap::new(),
                created_at: 1,
                updated_at: 1,
            });
        }

        assert_eq!(
            provider_runtime_env_for_source(&state, &Provider::Claude, "acct-claude", Some(&dir))
                .expect("claude env"),
            vec![(
                String::from("CLAUDE_CONFIG_DIR"),
                claude_home.display().to_string()
            )]
        );
        assert_eq!(
            provider_runtime_env_for_source(&state, &Provider::Codex, "acct-codex", Some(&dir))
                .expect("codex env"),
            vec![(String::from("CODEX_HOME"), codex_home.display().to_string())]
        );
        assert!(
            provider_runtime_env_for_source(&state, &Provider::Claude, "claude", None)
                .expect("system claude")
                .is_empty()
        );
        assert_eq!(
            provider_runtime_env_for_source(&state, &Provider::Codex, "codex", None)
                .expect("system codex"),
            vec![(
                String::from("CODEX_HOME"),
                default_codex_home().display().to_string()
            )]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_runtime_env_for_source_rejects_mismatch_api_key_and_invalid_id() {
        let mut state = LlmSourcesState::default();
        state.sources.push(LlmSource {
            id: String::from("api-runtime"),
            provider: String::from(SYSTEM_CLAUDE_ID),
            kind: String::from(KIND_API_KEY),
            label: String::from("API"),
            fallback_enabled: false,
            base_url: String::from("https://example.com"),
            auth_style: String::from(AUTH_STYLE_API_KEY),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        });

        for (provider, source_id) in [
            (Provider::Claude, "codex"),
            (Provider::Codex, "claude"),
            (Provider::Claude, "api-runtime"),
            (Provider::Claude, "../escape"),
        ] {
            assert!(
                provider_runtime_env_for_source(&state, &provider, source_id, None).is_err(),
                "{provider:?}/{source_id} must fail closed"
            );
        }
    }

    #[test]
    fn provider_runtime_env_isolates_a_logged_in_managed_codex_account() {
        let dir = std::env::temp_dir().join("clitalk-codex-runtime-account");
        let _ = fs::remove_dir_all(&dir);
        let account = create_account_dir(&dir, "acct-runtime").expect("account dir");
        fs::write(account.join("auth.json"), r#"{"auth_mode":"chatgpt"}"#).unwrap();
        let mut state = LlmSourcesState::default();
        state.sources.push(LlmSource {
            id: String::from("acct-runtime"),
            provider: String::from(SYSTEM_CODEX_ID),
            kind: String::from(KIND_ACCOUNT),
            label: String::from("runtime"),
            fallback_enabled: true,
            base_url: String::new(),
            auth_style: String::new(),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        });
        state
            .defaults
            .insert(String::from(SYSTEM_CODEX_ID), String::from("acct-runtime"));

        let env =
            provider_runtime_env(&state, &Provider::Codex, Some(&dir)).expect("managed codex env");

        assert_eq!(
            env,
            vec![(String::from("CODEX_HOME"), account.display().to_string())]
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_runtime_env_rejects_a_managed_account_without_auth() {
        let dir = std::env::temp_dir().join("clitalk-codex-runtime-no-auth");
        let _ = fs::remove_dir_all(&dir);
        create_account_dir(&dir, "acct-no-auth").expect("account dir");
        let mut state = LlmSourcesState::default();
        state.sources.push(LlmSource {
            id: String::from("acct-no-auth"),
            provider: String::from(SYSTEM_CODEX_ID),
            kind: String::from(KIND_ACCOUNT),
            label: String::from("not logged in"),
            fallback_enabled: true,
            base_url: String::new(),
            auth_style: String::new(),
            model_map: BTreeMap::new(),
            created_at: 1,
            updated_at: 1,
        });
        state
            .defaults
            .insert(String::from(SYSTEM_CODEX_ID), String::from("acct-no-auth"));

        let error = provider_runtime_env(&state, &Provider::Codex, Some(&dir))
            .expect_err("missing auth must fail closed");

        assert!(error.contains("尚未登入"), "unexpected error: {error}");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn views_never_carry_the_key_and_source_ids_cannot_escape_the_data_dir() {
        assert!(is_valid_source_id("api-0a1b2c3d4e"));
        assert!(!is_valid_source_id("../etc"));
        assert!(!is_valid_source_id("a/b"));
        assert!(!is_valid_source_id(""));
        assert_eq!(
            normalize_base_url(" https://example.com/anthropic/ ").unwrap(),
            "https://example.com/anthropic"
        );
        assert!(normalize_base_url("file:///c:/x").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn api_keys_round_trip_through_dpapi_and_never_touch_disk_in_plaintext() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-llm-secret-{}", new_source_id("apiKey")));
        let key = "sk-test-DO-NOT-USE-1234567890";
        store_api_key(&dir, "api-test", key).expect("store");
        let raw = fs::read(secret_path(&dir, "api-test")).expect("read blob");
        assert!(
            !raw.windows(key.len())
                .any(|window| window == key.as_bytes())
        );
        assert_eq!(
            load_api_key(&dir, "api-test").unwrap().as_deref(),
            Some(key)
        );
        assert!(key_set(Some(&dir), "api-test"));
        clear_api_key(&dir, "api-test").expect("clear");
        assert!(!key_set(Some(&dir), "api-test"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// 對本機的 claude／codex 跑一次系統預設檢查（會開子行程）。
    #[test]
    #[ignore]
    fn live_system_sources_report_real_login_state() {
        for source in system_sources() {
            let status = check_source(&source, None);
            println!(
                "{}: installed={:?} version={:?} loggedIn={:?} method={:?} plan={:?} email_present={} credentials_updated_at={:?} error={:?}",
                source.id,
                status.installed,
                status.version,
                status.logged_in,
                status.auth_method,
                status.plan,
                status.email.is_some(),
                status.credentials_updated_at,
                status.error
            );
            assert!(status.checked_at.is_some());
        }
    }

    #[test]
    fn account_dirs_are_only_removed_with_the_owner_marker() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-llm-acct-{}", new_source_id("account")));
        create_account_dir(&dir, "acct-1").expect("create");
        assert!(account_dir(&dir, "acct-1").join(ACCOUNT_MARKER).is_file());
        fs::create_dir_all(account_dir(&dir, "acct-2")).unwrap();
        assert!(remove_account_dir(&dir, "acct-2").is_err());
        remove_account_dir(&dir, "acct-1").expect("remove");
        assert!(!account_dir(&dir, "acct-1").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}

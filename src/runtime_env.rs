//! 執行資料夾與環境設定：啟動時解析一次 runtime root，環境值只看程序環境變數與 `<runtime root>/.env`。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 指定執行資料夾的環境變數；沒設定時用啟動時的工作目錄。
pub const RUNTIME_DIR_ENV: &str = "CLITALK_RUNTIME_DIR";

/// 一份安裝的執行資料夾與它的 `.env` 內容。
#[derive(Debug, Default)]
pub struct RuntimeEnv {
    root: PathBuf,
    file: BTreeMap<String, String>,
}

static RUNTIME_ENV: OnceLock<RuntimeEnv> = OnceLock::new();

impl RuntimeEnv {
    /// 讀 `<root>/.env`；檔案不存在或讀不到時當成空的。
    pub fn load(root: PathBuf) -> Self {
        let file = std::fs::read_to_string(root.join(".env"))
            .map(|raw| parse_env_file(&raw))
            .unwrap_or_default();
        Self { root, file }
    }

    /// 執行資料夾。
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// 環境值：程序環境變數優先，其次 `.env`；去頭尾空白後為空的視為沒設定。
    pub fn var(&self, key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .map(|value| clean_value(&value))
            .filter(|value| !value.is_empty())
            .or_else(|| {
                self.file
                    .get(key)
                    .cloned()
                    .filter(|value| !value.is_empty())
            })
    }
}

/// 解析執行資料夾：`CLITALK_RUNTIME_DIR`（相對路徑以工作目錄為基準），沒設定時用工作目錄。
pub fn resolve_runtime_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match std::env::var(RUNTIME_DIR_ENV)
        .ok()
        .map(|value| clean_value(&value))
        .filter(|value| !value.is_empty())
    {
        Some(dir) => cwd.join(dir),
        None => cwd,
    }
}

/// 啟動時設定一次；已設定過則保留第一次的值。
pub fn init(env: RuntimeEnv) -> &'static RuntimeEnv {
    let _ = RUNTIME_ENV.set(env);
    get()
}

/// 目前的執行環境；沒呼叫過 [`init`]（例如測試）時是工作目錄、沒有 `.env`。
pub fn get() -> &'static RuntimeEnv {
    RUNTIME_ENV.get_or_init(|| RuntimeEnv {
        root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        file: BTreeMap::new(),
    })
}

/// [`RuntimeEnv::var`] 的捷徑。
pub fn var(key: &str) -> Option<String> {
    get().var(key)
}

/// 開關型環境值：`1/true/on/yes` 為真、`0/false/off/no` 為假，其他或沒設定回 `None`。
pub fn flag(key: &str) -> Option<bool> {
    parse_flag(&var(key)?)
}

fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => Some(true),
        "0" | "false" | "off" | "no" => Some(false),
        _ => None,
    }
}

/// 解析 `.env` 內容：`KEY=VALUE` 一行一筆，`#` 開頭為註解，值去掉成對的前後引號。
pub fn parse_env_file(raw: &str) -> BTreeMap<String, String> {
    raw.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            Some((key.trim().to_string(), clean_value(value)))
        })
        .collect()
}

/// 去頭尾空白與成對的前後引號（單或雙）。
pub fn clean_value(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        value[1..value.len() - 1].to_string()
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("clitalk-runtime-env-{tag}-{nonce}"))
    }

    #[test]
    fn parses_env_file_lines_quotes_and_comments() {
        let values = parse_env_file(
            "# comment\nA_KEY=\"quoted value\"\nB_KEY = 'single'\nC_KEY=bare\nnot a pair\n",
        );
        assert_eq!(
            values.get("A_KEY").map(String::as_str),
            Some("quoted value")
        );
        assert_eq!(values.get("B_KEY").map(String::as_str), Some("single"));
        assert_eq!(values.get("C_KEY").map(String::as_str), Some("bare"));
        assert_eq!(values.len(), 3);
    }

    /// 只讀執行資料夾自己的 `.env`：上一層的 `.env` 不算；程序環境變數優先。
    #[test]
    fn reads_only_the_runtime_folder_env_and_process_env_wins() {
        let parent = temp_root("only-own");
        let root = parent.join("site");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(parent.join(".env"), "CLITALK_TEST_PARENT_ONLY=parent\n").unwrap();
        std::fs::write(
            root.join(".env"),
            "CLITALK_TEST_FILE_VALUE=from-file\nCLITALK_TEST_PRECEDENCE=from-file\nCLITALK_TEST_EMPTY=\n",
        )
        .unwrap();
        unsafe {
            std::env::set_var("CLITALK_TEST_PRECEDENCE", "from-process");
        }
        let env = RuntimeEnv::load(root.clone());
        assert_eq!(env.root(), root.as_path());
        assert_eq!(
            env.var("CLITALK_TEST_FILE_VALUE").as_deref(),
            Some("from-file")
        );
        assert_eq!(
            env.var("CLITALK_TEST_PRECEDENCE").as_deref(),
            Some("from-process")
        );
        assert_eq!(env.var("CLITALK_TEST_PARENT_ONLY"), None);
        assert_eq!(env.var("CLITALK_TEST_EMPTY"), None);
        unsafe {
            std::env::remove_var("CLITALK_TEST_PRECEDENCE");
        }
        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn flags_accept_common_spellings() {
        for raw in ["1", "true", "ON", " yes "] {
            assert_eq!(parse_flag(raw), Some(true), "{raw}");
        }
        for raw in ["0", "false", "Off", "no"] {
            assert_eq!(parse_flag(raw), Some(false), "{raw}");
        }
        assert_eq!(parse_flag("maybe"), None);
    }
}

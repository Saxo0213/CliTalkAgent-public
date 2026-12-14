use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

const SITECUSTOMIZE: &str = include_str!("headless_guard_sitecustomize.py");
const GUARD_DIR: &str = "headless-guard";

pub const BROWSER_MCP_SERVER: &str = "browser";
const BROWSER_MCP_SITE_FILE: &str = "browser-mcp.json";
const BROWSER_MCP_CONFIG_FILE: &str = "playwright-mcp.json";
const CHROME_MAJOR_PLACEHOLDER: &str = "{chromeMajor}";
const FALLBACK_CHROME_MAJOR: u32 = 158;

#[cfg(windows)]
const PATH_LIST_SEPARATOR: &str = ";";
#[cfg(not(windows))]
const PATH_LIST_SEPARATOR: &str = ":";

/// 寫出守門檔（內容相同就不重寫），回傳 `PYTHONPATH` env 對：守門目錄在前，後面接後端自己繼承的
/// `PYTHONPATH`。沒有資料目錄或寫檔失敗 → `None`（不擋 spawn）。
pub fn python_env(data_dir: Option<&Path>) -> Option<(String, String)> {
    let dir = ensure_guard_file(data_dir?)?;
    let inherited = std::env::var("PYTHONPATH").unwrap_or_default();
    Some((
        String::from("PYTHONPATH"),
        join_python_path(&dir, &inherited),
    ))
}

fn ensure_guard_file(data_dir: &Path) -> Option<PathBuf> {
    let dir = data_dir.join(GUARD_DIR);
    write_if_changed(&dir.join("sitecustomize.py"), SITECUSTOMIZE)?;
    Some(dir)
}

/// 內容相同就不重寫；目錄不存在就建立。失敗回 `None`。
fn write_if_changed(path: &Path, content: &str) -> Option<()> {
    if fs::read_to_string(path).ok().as_deref() == Some(content) {
        return Some(());
    }
    fs::create_dir_all(path.parent()?).ok()?;
    crate::atomic_write::write_atomic(path, content.as_bytes()).ok()
}

/// `browser-worker` 子 agent 的 `mcpServers` 項目（`--agents` 格式：`{名稱: 設定}`）。
///
/// MCP 的啟動方式與 Playwright 設定屬於站台資料，放在 `<data_dir>/browser-mcp.json`：
/// `{"package": "<npm 套件>", "config": <Playwright MCP 設定>}`。檔案不存在時用內建範本建立一次，
/// 之後只讀不寫；設定裡的 `{chromeMajor}` 換成本機 Chrome 主版號。
/// 回傳以 `npx` 啟動該套件的設定。沒有資料目錄、站台檔格式錯或寫檔失敗 → `None`。
pub fn browser_mcp_server(data_dir: Option<&Path>) -> Option<Value> {
    let data_dir = data_dir?;
    let site = load_site_definition(&data_dir.join(BROWSER_MCP_SITE_FILE))?;
    let package = site.get("package")?.as_str()?.trim();
    if package.is_empty() {
        return None;
    }
    let chrome_major = chrome_major_version().unwrap_or(FALLBACK_CHROME_MAJOR);
    let config = fill_chrome_major(site.get("config")?.clone(), chrome_major);
    let path = data_dir.join(GUARD_DIR).join(BROWSER_MCP_CONFIG_FILE);
    write_if_changed(&path, &serde_json::to_string_pretty(&config).ok()?)?;
    Some(json!({
        BROWSER_MCP_SERVER: {
            "type": "stdio",
            "command": "npx",
            "args": ["-y", package, "--config", path.display().to_string()],
        }
    }))
}

/// 讀站台的瀏覽器 MCP 定義；檔案不存在時寫入內建範本再回傳。格式錯回 `None`。
fn load_site_definition(path: &Path) -> Option<Value> {
    if !path.exists() {
        let template = serde_json::to_string_pretty(&default_site_definition()).ok()?;
        write_if_changed(path, &template)?;
    }
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()
}

/// 新安裝的瀏覽器 MCP 範本：本機 Chrome、無頭、`isolated`、桌面版 UA。
fn default_site_definition() -> Value {
    json!({
        "package": "@playwright/mcp@0.0.86",
        "config": {
            "browser": {
                "browserName": "chromium",
                "isolated": true,
                "launchOptions": {
                    "channel": "chrome",
                    "headless": true,
                    "args": ["--disable-blink-features=AutomationControlled"],
                },
                "contextOptions": {
                    "userAgent": format!(
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                         (KHTML, like Gecko) Chrome/{CHROME_MAJOR_PLACEHOLDER}.0.0.0 Safari/537.36"
                    ),
                    "viewport": { "width": 1366, "height": 900 },
                },
            }
        }
    })
}

/// 把設定裡所有字串值的 `{chromeMajor}` 換成主版號。
fn fill_chrome_major(value: Value, chrome_major: u32) -> Value {
    match value {
        Value::String(text) => {
            Value::String(text.replace(CHROME_MAJOR_PLACEHOLDER, &chrome_major.to_string()))
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| fill_chrome_major(item, chrome_major))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, fill_chrome_major(item, chrome_major)))
                .collect(),
        ),
        other => other,
    }
}

/// 本機 Chrome 的主版號：Chrome 安裝目錄 `Application\` 底下以版本號命名的子目錄取最大者。
fn chrome_major_version() -> Option<u32> {
    let roots = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|var| std::env::var_os(var))
        .map(|dir| {
            PathBuf::from(dir)
                .join("Google")
                .join("Chrome")
                .join("Application")
        });
    roots
        .filter_map(|root| fs::read_dir(root).ok())
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| major_of_version_dir(&entry.file_name().to_string_lossy()))
        .max()
}

/// `"158.0.8127.37"` → `Some(158)`；不是四段數字的目錄名 → `None`。
fn major_of_version_dir(name: &str) -> Option<u32> {
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len() != 4 || parts.iter().any(|part| part.parse::<u32>().is_err()) {
        return None;
    }
    parts[0].parse().ok()
}

fn join_python_path(guard_dir: &Path, inherited: &str) -> String {
    let guard = guard_dir.display().to_string();
    let rest: Vec<&str> = inherited
        .split(PATH_LIST_SEPARATOR)
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && *entry != guard)
        .collect();
    std::iter::once(guard.as_str())
        .chain(rest)
        .collect::<Vec<_>>()
        .join(PATH_LIST_SEPARATOR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_guard_file_and_puts_its_dir_first_on_python_path() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-headless-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let guard_dir = ensure_guard_file(&dir).expect("guard dir");
        let written = fs::read_to_string(guard_dir.join("sitecustomize.py")).expect("guard file");
        assert_eq!(written, SITECUSTOMIZE);
        assert!(written.contains("kwargs[\"headless\"] = True"));
        assert!(written.contains("kwargs[\"channel\"] = \"chromium\""));

        assert_eq!(ensure_guard_file(&dir), Some(guard_dir.clone()));

        let joined = join_python_path(&guard_dir, "");
        assert_eq!(joined, guard_dir.display().to_string());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_mcp_server_writes_a_headless_isolated_config_and_launches_the_pinned_package() {
        let dir = std::env::temp_dir().join(format!("clitalk-browser-mcp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        let server = browser_mcp_server(Some(&dir)).expect("server");
        let entry = &server[BROWSER_MCP_SERVER];
        assert_eq!(entry["type"], "stdio");
        assert_eq!(entry["command"], "npx");
        let args: Vec<&str> = entry["args"]
            .as_array()
            .expect("args")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let package = default_site_definition()["package"].clone();
        assert!(
            args.contains(&package.as_str().expect("package")),
            "{args:?}"
        );
        assert!(dir.join(BROWSER_MCP_SITE_FILE).is_file(), "站台檔要建立");
        let config_path = args.last().expect("config path");
        assert_eq!(args[args.len() - 2], "--config");

        let config: Value =
            serde_json::from_str(&fs::read_to_string(config_path).expect("config file"))
                .expect("config json");
        let browser = &config["browser"];
        assert_eq!(browser["launchOptions"]["headless"], true);
        assert_eq!(browser["isolated"], true);
        let user_agent = browser["contextOptions"]["userAgent"].as_str().expect("ua");
        assert!(user_agent.contains("Chrome/"), "{user_agent}");
        assert!(
            !user_agent.contains(CHROME_MAJOR_PLACEHOLDER),
            "{user_agent}"
        );
        assert!(!user_agent.contains("Headless"), "{user_agent}");

        assert!(browser_mcp_server(None).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_mcp_server_uses_the_site_definition_without_overwriting_it() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-browser-mcp-site-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let site = r#"{"package":"@example/browser-mcp@1.2.3","config":{"browser":{"contextOptions":{"locale":"xx-YY","userAgent":"Agent/{chromeMajor}"}}}}"#;
        fs::write(dir.join(BROWSER_MCP_SITE_FILE), site).expect("site file");

        let server = browser_mcp_server(Some(&dir)).expect("server");
        let args: Vec<&str> = server[BROWSER_MCP_SERVER]["args"]
            .as_array()
            .expect("args")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(args.contains(&"@example/browser-mcp@1.2.3"), "{args:?}");
        let config: Value = serde_json::from_str(
            &fs::read_to_string(args.last().expect("config path")).expect("config file"),
        )
        .expect("config json");
        let context = &config["browser"]["contextOptions"];
        assert_eq!(context["locale"], "xx-YY");
        assert!(!context["userAgent"].as_str().expect("ua").contains('{'));
        assert_eq!(
            fs::read_to_string(dir.join(BROWSER_MCP_SITE_FILE)).expect("site"),
            site,
            "站台檔只讀不寫"
        );

        fs::write(dir.join(BROWSER_MCP_SITE_FILE), "{ not json").expect("broken");
        assert!(browser_mcp_server(Some(&dir)).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_the_major_version_from_chrome_version_dir_names() {
        assert_eq!(major_of_version_dir("158.0.8127.37"), Some(158));
        assert_eq!(major_of_version_dir("SetupMetrics"), None);
        assert_eq!(major_of_version_dir("158.0.8127"), None);
        assert_eq!(major_of_version_dir("chrome.exe"), None);
    }

    #[test]
    fn keeps_inherited_python_path_after_the_guard_without_duplicates() {
        let guard = PathBuf::from("G");
        let inherited =
            format!("A{PATH_LIST_SEPARATOR}G{PATH_LIST_SEPARATOR}{PATH_LIST_SEPARATOR}B");
        assert_eq!(
            join_python_path(&guard, &inherited),
            format!("G{PATH_LIST_SEPARATOR}A{PATH_LIST_SEPARATOR}B")
        );
    }
}

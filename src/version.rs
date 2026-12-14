use std::fs;
use std::path::Path;

use serde_json::Value;

/// 部署腳本寫的版本紀錄，位於執行資料夾 `.run-data\` 底下。
const VERSION_RECORD_FILE: &str = "backend-version.json";

/// 執行中的後端版本：`Cargo.toml` 的版本，加上部署腳本記下的 build 號（`0.1.0+57`）。
/// 沒有部署紀錄（例如直接 `cargo run`）時只有 Cargo 版本。
pub fn runtime_version(runtime_root: &Path) -> String {
    let record = runtime_root.join(".run-data").join(VERSION_RECORD_FILE);
    version_with_build(env!("CARGO_PKG_VERSION"), read_build(&record).as_deref())
}

fn version_with_build(package: &str, build: Option<&str>) -> String {
    match build {
        Some(build) => format!("{package}+{build}"),
        None => package.to_string(),
    }
}

/// 讀版本紀錄的 `build` 欄位；檔案裡的路徑沒跳脫反斜線而不是合法 JSON 時，退回字串擷取。
fn read_build(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let parsed =
        serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|value| match value.get("build")? {
                Value::String(text) => Some(text.trim().to_string()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            });
    parsed
        .or_else(|| extract_string_field(&raw, "build"))
        .filter(|build| !build.is_empty())
}

/// 從原始字串擷取 `"<key>"` 後第一組雙引號內容（容忍非法 JSON）。
fn extract_string_field(raw: &str, key: &str) -> Option<String> {
    let quoted_key = format!("\"{key}\"");
    let after_key = &raw[raw.find(&quoted_key)? + quoted_key.len()..];
    let after_colon = &after_key[after_key.find(':')? + 1..];
    let after_open = &after_colon[after_colon.find('"')? + 1..];
    let value = after_open[..after_open.find('"')?].trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "clitalk-version-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(root.join(".run-data")).unwrap();
        root
    }

    #[test]
    fn appends_the_deploy_build_number_to_the_package_version() {
        let root = temp_root("build");
        std::fs::write(
            root.join(".run-data").join(VERSION_RECORD_FILE),
            r#"{"version":"0.1.0","build":"57"}"#,
        )
        .unwrap();
        assert_eq!(
            runtime_version(&root),
            format!("{}+57", env!("CARGO_PKG_VERSION"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn reads_build_even_when_json_is_malformed_by_unescaped_backslashes() {
        let root = temp_root("bad-json");
        std::fs::write(
            root.join(".run-data").join(VERSION_RECORD_FILE),
            r#"{ "build": "101", "exe": "C:\SampleSite\.run-data\x.exe" }"#,
        )
        .unwrap();
        assert_eq!(
            runtime_version(&root),
            format!("{}+101", env!("CARGO_PKG_VERSION"))
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn package_version_alone_without_a_build_record() {
        let root = temp_root("missing");
        assert_eq!(runtime_version(&root), env!("CARGO_PKG_VERSION"));
        std::fs::write(
            root.join(".run-data").join(VERSION_RECORD_FILE),
            r#"{"version":"1.0.12"}"#,
        )
        .unwrap();
        assert_eq!(
            runtime_version(&root),
            env!("CARGO_PKG_VERSION"),
            "舊格式只有 version、沒有 build"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// 桌面殼的 Cargo 版本必須跟主程式一致（`tauri.conf.json` 不寫版本，取 `src-tauri/Cargo.toml`）。
    #[test]
    fn desktop_shell_uses_the_same_version() {
        let manifest = include_str!("../src-tauri/Cargo.toml");
        let declared = manifest
            .lines()
            .find_map(|line| line.trim().strip_prefix("version = "))
            .map(|value| value.trim().trim_matches('"'))
            .expect("src-tauri version");
        assert_eq!(declared, env!("CARGO_PKG_VERSION"));
        let tauri_conf: Value =
            serde_json::from_str(include_str!("../src-tauri/tauri.conf.json")).expect("conf");
        assert!(tauri_conf.get("version").is_none());
    }

    #[test]
    fn version_with_build_formats() {
        assert_eq!(version_with_build("0.2.0", Some("3")), "0.2.0+3");
        assert_eq!(version_with_build("0.2.0", None), "0.2.0");
    }
}

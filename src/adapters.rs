use std::path::PathBuf;
use std::time::Duration;

use crate::memory_distill::ToolUse;
use crate::model::Provider;
use crate::process_runner::{ProcessRequest, ProcessRunner};
use crate::state::escape_json;
use serde_json::Value;

const FILE_PATH_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "Read"];

#[derive(Clone, Debug)]
pub struct AdapterCommand {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub stdin: Option<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct AdapterPrompt {
    pub system_prompt: Option<String>,
    pub user_prompt: String,
}

#[derive(Clone, Debug)]
pub struct AdapterHealth {
    pub provider: Provider,
    pub available: bool,
    pub version: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct AdapterProfile {
    pub append_prompt: Option<String>,
    pub agents_json: Option<String>,
    pub mcp_config_path: Option<PathBuf>,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub permission_mode: Option<String>,
    pub permission_prompt_tool: Option<String>,
    pub model: Option<String>,
    pub codex_config_overrides: Vec<String>,
    pub codex_sandbox: Option<String>,
    pub codex_approve_for_me: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterTurn {
    pub text: String,
    pub provider_session_id: Option<String>,
}

/// provider 字串 → `Provider`（不分大小寫、忽略前後空白）。
pub fn parse_provider(value: &str) -> Option<Provider> {
    match value.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(Provider::Claude),
        "codex" => Some(Provider::Codex),
        _ => None,
    }
}

pub fn provider_name(provider: &Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

pub fn health_command(provider: Provider) -> AdapterCommand {
    let (program, mut args) = provider_executable(provider.clone());
    args.push(String::from("--version"));
    AdapterCommand {
        program,
        args,
        cwd: None,
        stdin: None,
        env: Vec::new(),
        env_remove: Vec::new(),
    }
}

#[cfg(test)]
pub fn turn_command_from_parts(
    prompt: AdapterPrompt,
    cwd: Option<PathBuf>,
    provider_session_id: Option<String>,
) -> AdapterCommand {
    turn_command_from_parts_with_profile(&Provider::Claude, prompt, cwd, provider_session_id, None)
}

/// Builds a provider-specific one-shot turn command. Claude uses stream-json; Codex uses
/// `exec --json` and receives the complete prompt through stdin.
pub fn turn_command_from_parts_with_profile(
    provider: &Provider,
    mut prompt: AdapterPrompt,
    cwd: Option<PathBuf>,
    provider_session_id: Option<String>,
    profile: Option<&AdapterProfile>,
) -> AdapterCommand {
    if let Some(append_prompt) = profile
        .and_then(|profile| profile.append_prompt.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        prompt.system_prompt = Some(match prompt.system_prompt {
            Some(existing) if !existing.trim().is_empty() => {
                format!("{}\n\n{}", existing.trim(), append_prompt)
            }
            _ => append_prompt.to_string(),
        });
    }
    if matches!(provider, Provider::Codex) {
        return codex_turn_command(prompt, cwd, provider_session_id, profile);
    }

    let system_prompt = prompt
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(String::from);
    let user_message = prompt.user_prompt.trim().to_string();
    let (program, mut args) = provider_executable(Provider::Claude);
    args.extend([
        String::from("-p"),
        user_message,
        String::from("--output-format"),
        String::from("stream-json"),
        String::from("--verbose"),
        String::from("--setting-sources"),
        String::from("project,local"),
    ]);
    if let Some(system_prompt) = system_prompt {
        args.push(String::from("--append-system-prompt"));
        args.push(system_prompt);
    }
    if let Some(session_id) = provider_session_id.filter(|value| !value.trim().is_empty()) {
        args.push(String::from("--resume"));
        args.push(session_id);
    }
    if let Some(profile) = profile {
        apply_claude_profile_args(&mut args, profile);
    }
    AdapterCommand {
        program,
        args,
        cwd,
        stdin: None,
        env: Vec::new(),
        env_remove: Vec::new(),
    }
}

fn codex_turn_command(
    prompt: AdapterPrompt,
    cwd: Option<PathBuf>,
    provider_session_id: Option<String>,
    profile: Option<&AdapterProfile>,
) -> AdapterCommand {
    let system_prompt = prompt.system_prompt.as_deref().map(str::trim).unwrap_or("");
    let user_prompt = prompt.user_prompt.trim();
    let stdin = match (system_prompt.is_empty(), user_prompt.is_empty()) {
        (false, false) => format!("{system_prompt}\n\n{user_prompt}"),
        (false, true) => system_prompt.to_string(),
        (true, _) => user_prompt.to_string(),
    };
    let (program, mut args) = provider_executable(Provider::Codex);
    args.extend([
        String::from("exec"),
        String::from("--json"),
        String::from("--skip-git-repo-check"),
        String::from("--ignore-user-config"),
    ]);
    if profile.is_some_and(|value| value.codex_approve_for_me) {
        args.push(String::from("--approve-for-me"));
    } else {
        args.extend([
            String::from("--sandbox"),
            profile
                .and_then(|value| value.codex_sandbox.as_deref())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("read-only")
                .to_string(),
        ]);
    }
    if let Some(model) = profile
        .and_then(|value| value.model.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.extend([String::from("-m"), model.to_string()]);
    }
    if let Some(profile) = profile {
        for value in &profile.codex_config_overrides {
            args.extend([String::from("-c"), value.clone()]);
        }
    }
    if let Some(session_id) = provider_session_id
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        args.extend([String::from("resume"), session_id]);
    }
    args.push(String::from("-"));
    AdapterCommand {
        program,
        args,
        cwd,
        stdin: Some(stdin),
        env: Vec::new(),
        env_remove: Vec::new(),
    }
}

pub fn login_command(provider: Provider) -> AdapterCommand {
    let (program, mut args) = provider_executable(provider);
    args.push(String::from("login"));
    AdapterCommand {
        program,
        args,
        cwd: None,
        stdin: None,
        env: Vec::new(),
        env_remove: Vec::new(),
    }
}

pub(crate) fn provider_executable(provider: Provider) -> (String, Vec<String>) {
    #[cfg(test)]
    if let Some(command) = TEST_PROVIDER_EXECUTABLE.with(|slot| {
        slot.borrow()
            .iter()
            .rev()
            .find(|(expected, _, _)| expected == &provider)
            .map(|(_, program, args)| (program.clone(), args.clone()))
    }) {
        return command;
    }

    #[cfg(windows)]
    {
        if matches!(provider, Provider::Codex) {
            if let Some(path) = find_windows_command("codex.cmd") {
                return (
                    String::from("cmd"),
                    vec![String::from("/C"), path.display().to_string()],
                );
            }
            if let Some(path) = find_windows_command("codex.exe") {
                return (path.display().to_string(), Vec::new());
            }
        }
    }

    (provider_name(&provider).to_string(), Vec::new())
}

#[cfg(test)]
thread_local! {
    static TEST_PROVIDER_EXECUTABLE: std::cell::RefCell<Vec<(Provider, String, Vec<String>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(crate) struct TestProviderExecutableGuard {
    provider: Provider,
}

#[cfg(test)]
impl Drop for TestProviderExecutableGuard {
    fn drop(&mut self) {
        TEST_PROVIDER_EXECUTABLE.with(|slot| {
            let mut commands = slot.borrow_mut();
            if let Some(index) = commands
                .iter()
                .rposition(|(provider, _, _)| provider == &self.provider)
            {
                commands.remove(index);
            }
        });
    }
}

#[cfg(test)]
pub(crate) fn set_test_provider_executable(
    provider: Provider,
    program: String,
    args: Vec<String>,
) -> TestProviderExecutableGuard {
    TEST_PROVIDER_EXECUTABLE.with(|slot| slot.borrow_mut().push((provider.clone(), program, args)));
    TestProviderExecutableGuard { provider }
}

#[cfg(windows)]
fn find_windows_command(name: &str) -> Option<PathBuf> {
    let mut dirs = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
        .unwrap_or_default();
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join("npm"));
    }

    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
}

/// 組「常駐 stream-json claude」的 spawn 指令（給 `stream_json_host` 用）。
/// 帶 `-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages`；
/// 人格與技能內容合併後以 `--append-system-prompt` 傳入，另依參數附 `--resume` 與 profile 旗標。
pub fn build_stream_json_claude_args(
    system_prompt: Option<&str>,
    profile: Option<&AdapterProfile>,
    provider_session_id: Option<&str>,
) -> (String, Vec<String>) {
    let (program, mut args) = provider_executable(Provider::Claude);
    args.push(String::from("-p"));
    args.push(String::from("--input-format"));
    args.push(String::from("stream-json"));
    args.push(String::from("--output-format"));
    args.push(String::from("stream-json"));
    args.push(String::from("--verbose"));
    args.push(String::from("--include-partial-messages"));
    args.push(String::from("--setting-sources"));
    args.push(String::from("project,local"));
    let merged_system_prompt = {
        let persona = system_prompt
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let skills = profile
            .and_then(|profile| profile.append_prompt.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        match (persona, skills) {
            (Some(persona), Some(skills)) => Some(format!("{persona}\n\n{skills}")),
            (Some(persona), None) => Some(persona.to_string()),
            (None, Some(skills)) => Some(skills.to_string()),
            (None, None) => None,
        }
    };
    if let Some(sys) = merged_system_prompt {
        args.push(String::from("--append-system-prompt"));
        args.push(sys);
    }
    if let Some(id) = provider_session_id
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push(String::from("--resume"));
        args.push(id.to_string());
    }
    if let Some(profile) = profile {
        apply_claude_profile_args(&mut args, profile);
    }
    (program, args)
}

/// 把 `--append-system-prompt <全文>`／`--agents <JSON>` 改成「寫檔、只傳路徑」，
/// 避免命令列超過 Windows 長度上限。
///
/// 檔名取內容雜湊：內容不變就重用同一個檔；超過 7 天沒被重寫的舊檔順手清掉。
/// 寫檔失敗回 `io::Error`。
pub fn spill_long_claude_args(args: &mut [String], dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    prune_spilled_args(dir);
    let mut index = 0;
    while index + 1 < args.len() {
        let (file_flag, prefix, ext) = match args[index].as_str() {
            "--append-system-prompt" => ("--append-system-prompt-file", "system-prompt", "md"),
            "--agents" => ("--agents", "agents", "json"),
            _ => {
                index += 1;
                continue;
            }
        };
        let content = &args[index + 1];
        let path = dir.join(format!("{prefix}-{:016x}.{ext}", content_hash(content)));
        let fresh = std::fs::read(&path).is_ok_and(|existing| existing == content.as_bytes());
        if !fresh {
            std::fs::write(&path, content)?;
        }
        args[index] = file_flag.to_string();
        args[index + 1] = path.display().to_string();
        index += 2;
    }
    Ok(())
}

/// FNV-1a 64：只拿來給內容定址檔名，跨版本穩定（`DefaultHasher` 不保證）。
fn content_hash(content: &str) -> u64 {
    content.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn prune_spilled_args(dir: &std::path::Path) {
    const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > MAX_AGE);
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn apply_claude_profile_args(args: &mut Vec<String>, profile: &AdapterProfile) {
    if let Some(model) = profile
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push(String::from("--model"));
        args.push(model.to_string());
    }
    if let Some(agents_json) = profile
        .agents_json
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push(String::from("--agents"));
        args.push(agents_json.to_string());
    }
    if let Some(path) = &profile.mcp_config_path {
        args.push(String::from("--mcp-config"));
        args.push(path.display().to_string());
        args.push(String::from("--strict-mcp-config"));
    }
    if !profile.allowed_tools.is_empty() {
        args.push(String::from("--allowed-tools"));
        args.push(profile.allowed_tools.join(","));
    }
    if !profile.disallowed_tools.is_empty() {
        args.push(String::from("--disallowed-tools"));
        args.push(profile.disallowed_tools.join(","));
    }
    if let Some(mode) = profile
        .permission_mode
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push(String::from("--permission-mode"));
        args.push(mode.to_string());
    }
    if let Some(tool) = profile
        .permission_prompt_tool
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        args.push(String::from("--permission-prompt-tool"));
        args.push(tool.to_string());
    }
}

/// Parse a completed provider turn using that provider's event contract.
pub fn parse_turn_output(provider: &Provider, stdout: &str) -> Result<AdapterTurn, String> {
    match provider {
        Provider::Claude => parse_claude_stream_output(stdout),
        Provider::Codex => parse_codex_jsonl_output(stdout),
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProviderTurnFailure {
    pub detail: String,
    pub had_tool_activity: bool,
    pub had_effective_output: bool,
}

impl std::fmt::Display for ProviderTurnFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}
impl std::error::Error for ProviderTurnFailure {}

pub fn provider_line_has_tool_activity(provider: &Provider, line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    match provider {
        Provider::Claude => {
            if !claude_stream_tool_uses(line).is_empty() {
                return true;
            }
            value
                .pointer("/event/content_block/type")
                .and_then(Value::as_str)
                == Some("tool_use")
        }
        Provider::Codex => {
            value
                .get("type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.starts_with("item."))
                && value
                    .pointer("/item/type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !matches!(t, "agent_message" | "reasoning" | "error"))
        }
    }
}

pub fn provider_line_has_effective_output(provider: &Provider, line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if value.get("error").is_some() {
        return false;
    }
    let text = match provider {
        Provider::Claude => claude_stream_text_delta(line).or_else(|| {
            (value.pointer("/event/delta/type").and_then(Value::as_str) == Some("text_delta")).then(
                || {
                    value
                        .pointer("/event/delta/text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                },
            )
        }),
        Provider::Codex => (value.pointer("/item/type").and_then(Value::as_str)
            == Some("agent_message"))
        .then(|| {
            value
                .pointer("/item/text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }),
    };
    text.is_some_and(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod failure_activity_tests {
    use super::*;
    #[test]
    fn provider_turn_failure_distinguishes_tools_text_and_quota() {
        assert!(provider_line_has_tool_activity(
            &Provider::Claude,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Write","input":{}}]}}"#
        ));
        assert!(provider_line_has_tool_activity(
            &Provider::Codex,
            r#"{"type":"item.started","item":{"type":"command_execution","command":"echo hi"}}"#
        ));
        assert!(provider_line_has_effective_output(
            &Provider::Codex,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"answer"}}"#
        ));
        assert!(!provider_line_has_effective_output(
            &Provider::Claude,
            r#"{"type":"assistant","error":"rate_limit","message":{"content":[{"type":"text","text":"You've hit your weekly limit"}]}}"#
        ));
        assert!(!provider_line_has_tool_activity(
            &Provider::Claude,
            r#"{"type":"result","is_error":true,"result":"weekly limit"}"#
        ));
    }

    #[test]
    fn provider_turn_failure_keeps_legitimate_quota_topic_output() {
        assert!(provider_line_has_effective_output(
            &Provider::Codex,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"I added a weekly limit validator."}}"#
        ));
    }

    #[test]
    fn provider_test_executables_are_independent_for_each_cli() {
        let _claude = set_test_provider_executable(Provider::Claude, "fake-claude".into(), vec![]);
        let _codex = set_test_provider_executable(Provider::Codex, "fake-codex".into(), vec![]);
        assert_eq!(provider_executable(Provider::Claude).0, "fake-claude");
        assert_eq!(provider_executable(Provider::Codex).0, "fake-codex");
    }
}

pub fn parse_codex_jsonl_output(stdout: &str) -> Result<AdapterTurn, String> {
    let mut provider_session_id = None;
    let mut assistant_messages = Vec::new();
    let mut error_text = None;

    for value in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        match value.get("type").and_then(Value::as_str) {
            Some("thread.started") if provider_session_id.is_none() => {
                provider_session_id = value
                    .get("thread_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            Some("item.completed") => {
                let item = value.get("item");
                if item
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str)
                    == Some("agent_message")
                    && let Some(text) = item
                        .and_then(|item| item.get("text"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                {
                    assistant_messages.push(text.to_string());
                }
            }
            Some("turn.failed") | Some("error") => {
                error_text = codex_error_message(&value);
            }
            _ => {}
        }
    }

    if let Some(error) = error_text.filter(|value| !value.trim().is_empty()) {
        return Err(error);
    }
    let text = assistant_messages.join("\n").trim().to_string();
    if text.is_empty() {
        return Err(String::from("provider returned no assistant text"));
    }
    Ok(AdapterTurn {
        text,
        provider_session_id,
    })
}

fn codex_error_message(value: &Value) -> Option<String> {
    value
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| value.get("error").and_then(Value::as_str))
        .or_else(|| {
            value
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
        })
        .map(str::to_string)
}

/// Convert a Codex JSONL item-start event into the existing user-facing status line.
pub fn codex_line_status(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("item.started") {
        return None;
    }
    let item = value.get("item")?;
    match item.get("type").and_then(Value::as_str) {
        Some("command_execution") => Some(String::from("執行命令")),
        Some("mcp_tool_call") => {
            let server = item.get("server").and_then(Value::as_str)?;
            let name = item.get("name").and_then(Value::as_str)?;
            Some(format!("MCP：{server}.{name}"))
        }
        _ => None,
    }
}

/// 從一行 claude stream-json 事件抽 `session_id`（init/result 事件都帶）。
/// 只認頂層 `session_id`/`sessionId`，找不到回 `None`。
pub fn claude_stream_session_id(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line.trim()).ok()?;
    for key in ["session_id", "sessionId"] {
        if let Some(id) = value.get(key).and_then(Value::as_str) {
            let id = id.trim();
            if !id.is_empty() {
                return Some(id.to_string());
            }
        }
    }
    None
}

pub fn parse_claude_stream_output(stdout: &str) -> Result<AdapterTurn, String> {
    let mut provider_session_id = None;
    let mut assistant_chunks = Vec::new();
    let mut result_text = None;
    let mut error_text = None;

    for line in stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };

        if provider_session_id.is_none() {
            provider_session_id = value
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_string);
        }

        match value.get("type").and_then(Value::as_str) {
            Some("assistant") => collect_assistant_text(&value, &mut assistant_chunks),
            Some("result") => {
                if value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    error_text = value
                        .get("result")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| {
                            value
                                .get("error")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        });
                } else {
                    result_text = value
                        .get("result")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
            Some("error") => {
                error_text = value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| {
                        value
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
            }
            _ => {}
        }
    }

    if let Some(error) = error_text.filter(|value| !value.trim().is_empty()) {
        return Err(error);
    }

    let assistant_text = assistant_chunks.join("").trim().to_string();
    let text = if !assistant_text.is_empty() {
        assistant_text
    } else {
        result_text.unwrap_or_default().trim().to_string()
    };

    if !text.is_empty() {
        return Ok(AdapterTurn {
            text,
            provider_session_id,
        });
    }

    let plain = stdout.trim();
    if !plain.is_empty() {
        return Ok(AdapterTurn {
            text: plain.to_string(),
            provider_session_id,
        });
    }

    Err(String::from("provider returned no assistant text"))
}

/// 把一行 Claude stream-json 輸出轉成「給使用者看的即時狀態文字」。
/// 沒有可回報的內容（如 system / result / user 行）就回傳 `None`。
pub fn claude_stream_status_label(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "assistant" {
        return None;
    }
    let content = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"))?;
    let blocks = content.as_array()?;
    let mut saw_text = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => {
                let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                return Some(tool_status_label(name));
            }
            Some("text") => saw_text = true,
            _ => {}
        }
    }
    if saw_text {
        Some(String::from("撰寫回覆…"))
    } else {
        None
    }
}

pub fn claude_stream_status_kind(line: &str) -> Option<&'static str> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "assistant" {
        return None;
    }
    let content = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"))?;
    let blocks = content.as_array()?;
    let mut saw_text = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("tool_use") => return Some("tool"),
            Some("text") => saw_text = true,
            _ => {}
        }
    }
    if saw_text { Some("thinking") } else { None }
}

/// 從 claude stream-json 的一行抓出「用到的 MCP server 名」。
/// 只認 `mcp__<server>__<tool>` 形式的工具，回傳 `<server>`；內建工具（Read/Bash…）回 None。
pub fn claude_stream_mcp_server(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "assistant" {
        return None;
    }
    let content = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"))?;
    for block in content.as_array()? {
        if block.get("type").and_then(Value::as_str) == Some("tool_use") {
            if let Some(name) = block.get("name").and_then(Value::as_str) {
                if let Some(rest) = name.strip_prefix("mcp__") {
                    let server = rest.split("__").next().unwrap_or("");
                    if !server.is_empty() {
                        return Some(server.to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn claude_stream_text_delta(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "assistant" {
        return None;
    }

    let mut chunks = Vec::new();
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        chunks.push(text.to_string());
    }

    let content = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"));
    match content {
        Some(Value::String(text)) => chunks.push(text.to_string()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        chunks.push(text.to_string());
                    }
                }
            }
        }
        _ => {}
    }

    let text = chunks.join("");
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// stream-json 的 `result` 事件 ＝ 回合邊界。
/// 是 result 事件就回 `Some(最終回覆文字)`（`result` 欄位；可能為空字串，呼叫端再用累積文字後備）；
/// 不是 result 事件回 `None`。
pub fn claude_stream_result_text(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "result" {
        return None;
    }
    Some(
        value
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    )
}

/// 從 Claude stream-json 的失敗 `result` 事件取出錯誤文字。
/// 非失敗 `result` 事件回 `None`；失敗但無文字時回預設錯誤訊息。
pub fn claude_stream_result_error(line: &str) -> Option<String> {
    let value = serde_json::from_str::<Value>(line.trim()).ok()?;
    if value.get("type").and_then(Value::as_str)? != "result"
        || !value
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }
    Some(
        value
            .get("result")
            .and_then(Value::as_str)
            .or_else(|| value.get("error").and_then(Value::as_str))
            .filter(|detail| !detail.trim().is_empty())
            .unwrap_or("Claude stream returned an error")
            .to_string(),
    )
}

/// stream-json：這一行是否代表「本回合正在產出」（`assistant` 區塊或 `stream_event` 增量）。
/// `system`/`result`/`user` 等非產出行回 false。
pub fn claude_stream_is_turn_activity(line: &str) -> bool {
    serde_json::from_str::<Value>(line.trim())
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(Value::as_str)
                .map(|t| t == "assistant" || t == "stream_event")
        })
        .unwrap_or(false)
}

/// stream-json：這一行是否為 harness 注入的「背景子代理完成通知」user 事件。判準（任一命中即是）：
/// ① 頂層或 `message` 底下的 `origin.kind == "task-notification"`；
/// ② user 內容（字串或 block 陣列的 text）含 `<task-notification>` 標記。
/// 非 user 行、解析失敗一律 false。
pub fn claude_stream_user_origin_is_task_notification(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return false;
    };
    if value.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let origin_kind = value
        .get("origin")
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str)
        .or_else(|| {
            value
                .get("message")
                .and_then(|message| message.get("origin"))
                .and_then(|origin| origin.get("kind"))
                .and_then(Value::as_str)
        });
    if origin_kind == Some("task-notification") {
        return true;
    }
    let content = value
        .get("message")
        .and_then(|message| message.get("content"));
    match content {
        Some(Value::String(text)) => text.contains("<task-notification>"),
        Some(Value::Array(blocks)) => blocks.iter().any(|block| {
            block
                .get("text")
                .and_then(Value::as_str)
                .map(|text| text.contains("<task-notification>"))
                .unwrap_or(false)
        }),
        _ => false,
    }
}

/// 從 claude stream-json 的一行抓出這回合用到的**所有工具呼叫**（內建 + MCP）。只認 `assistant` 事件裡的 `tool_use` 區塊；非工具行回空 Vec。
/// 未知形狀（缺 `name` 等）跳過該筆、不 panic。
///
/// `raw_command`：`Bash` 取 `input.command`；`Edit`/`Write`/`NotebookEdit`/`Read` 取
/// `input.file_path`；其他工具（含 MCP 工具）為 `None`。
pub fn claude_stream_tool_uses(line: &str) -> Vec<ToolUse> {
    let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
        return Vec::new();
    };
    if value.get("type").and_then(Value::as_str) != Some("assistant") {
        return Vec::new();
    }
    let content = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"));
    let Some(blocks) = content.and_then(Value::as_array) else {
        return Vec::new();
    };
    blocks
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("tool_use"))
        .filter_map(|block| {
            let name = block.get("name").and_then(Value::as_str)?.to_string();
            let input = block.get("input");
            let raw_command = if name == "Bash" {
                input
                    .and_then(|i| i.get("command"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else if FILE_PATH_TOOLS.contains(&name.as_str()) {
                input
                    .and_then(|i| i.get("file_path"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            } else {
                None
            };
            Some(ToolUse { name, raw_command })
        })
        .collect()
}

fn tool_status_label(name: &str) -> String {
    match name {
        "Read" => String::from("讀取檔案…"),
        "Glob" | "Grep" => String::from("搜尋中…"),
        "Bash" | "Shell" => String::from("執行指令…"),
        "Edit" | "Write" | "NotebookEdit" => String::from("編輯檔案…"),
        "WebFetch" | "WebSearch" => String::from("查詢網路…"),
        "Task" => String::from("指派子代理…"),
        other => format!("使用工具：{other}…"),
    }
}

fn collect_assistant_text(value: &Value, chunks: &mut Vec<String>) {
    if let Some(text) = value.get("text").and_then(Value::as_str) {
        chunks.push(text.to_string());
    }

    let Some(content) = value
        .get("message")
        .and_then(|message| message.get("content"))
        .or_else(|| value.get("content"))
    else {
        return;
    };

    match content {
        Value::String(text) => chunks.push(text.to_string()),
        Value::Array(blocks) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        chunks.push(text.to_string());
                    }
                }
            }
        }
        _ => {}
    }
}

pub fn check_health(provider: Provider) -> AdapterHealth {
    let command = health_command(provider.clone());
    match ProcessRunner::run(ProcessRequest {
        program: command.program,
        args: command.args,
        cwd: command.cwd,
        timeout: Some(Duration::from_secs(5)),
        env: Vec::new(),
        stdin: command.stdin,
        env_remove: Vec::new(),
        env_clear: false,
    }) {
        Ok(result) if result.code == Some(0) => AdapterHealth {
            provider,
            available: true,
            version: Some(first_non_empty_line(&result.stdout).to_string()),
            error: None,
        },
        Ok(result) => AdapterHealth {
            provider,
            available: false,
            version: first_non_empty_line(&result.stdout)
                .is_empty()
                .then(|| first_non_empty_line(&result.stderr).to_string()),
            error: Some(if result.timed_out {
                String::from("adapter health check timed out")
            } else {
                format!("adapter exited with code {:?}", result.code)
            }),
        },
        Err(err) => AdapterHealth {
            provider,
            available: false,
            version: None,
            error: Some(err.to_string()),
        },
    }
}

pub fn health_to_json(health: &AdapterHealth) -> String {
    format!(
        "{{\"provider\":\"{}\",\"available\":{},\"version\":{},\"error\":{}}}",
        provider_name(&health.provider),
        health.available,
        opt_json(health.version.as_deref()),
        opt_json(health.error.as_deref())
    )
}

fn first_non_empty_line(value: &str) -> &str {
    value
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("")
}

fn opt_json(value: Option<&str>) -> String {
    value
        .map(|value| format!("\"{}\"", escape_json(value)))
        .unwrap_or_else(|| String::from("null"))
}

#[cfg(test)]
mod tests {
    use super::{
        AdapterProfile, AdapterPrompt, build_stream_json_claude_args,
        claude_stream_is_turn_activity, claude_stream_result_text, claude_stream_status_label,
        claude_stream_text_delta, claude_stream_tool_uses,
        claude_stream_user_origin_is_task_notification, codex_line_status, health_command,
        parse_claude_stream_output, parse_codex_jsonl_output, parse_provider, parse_turn_output,
        spill_long_claude_args, turn_command_from_parts, turn_command_from_parts_with_profile,
    };
    use crate::memory_distill::ToolUse;
    use crate::model::Provider;

    #[test]
    fn result_text_only_on_result_events() {
        assert_eq!(
            claude_stream_result_text(r#"{"type":"result","result":"42","session_id":"s"}"#),
            Some(String::from("42"))
        );
        assert_eq!(
            claude_stream_result_text(r#"{"type":"result","session_id":"s"}"#),
            Some(String::new())
        );
        assert_eq!(
            claude_stream_result_text(r#"{"type":"assistant","message":{"content":[]}}"#),
            None
        );
        assert_eq!(claude_stream_result_text("not json"), None);
    }

    #[test]
    fn is_turn_activity_only_for_assistant_and_stream_event() {
        assert!(claude_stream_is_turn_activity(
            r#"{"type":"assistant","message":{"content":[]}}"#
        ));
        assert!(claude_stream_is_turn_activity(
            r#"{"type":"stream_event","event":{"type":"content_block_delta"}}"#
        ));
        assert!(!claude_stream_is_turn_activity(
            r#"{"type":"result","result":"x"}"#
        ));
        assert!(!claude_stream_is_turn_activity(
            r#"{"type":"system","subtype":"init"}"#
        ));
        assert!(!claude_stream_is_turn_activity("not json"));
    }

    #[test]
    fn detects_task_notification_user_event() {
        assert!(claude_stream_user_origin_is_task_notification(
            r#"{"type":"user","origin":{"kind":"task-notification"},"message":{"role":"user","content":"x"}}"#
        ));
        assert!(claude_stream_user_origin_is_task_notification(
            r#"{"type":"user","message":{"role":"user","origin":{"kind":"task-notification"},"content":"x"}}"#
        ));
        assert!(claude_stream_user_origin_is_task_notification(
            r#"{"type":"user","message":{"role":"user","content":"<task-notification><status>completed</status></task-notification>"}}"#
        ));
        assert!(claude_stream_user_origin_is_task_notification(
            r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<task-notification>done</task-notification>"}]}}"#
        ));
        assert!(!claude_stream_user_origin_is_task_notification(
            r#"{"type":"user","message":{"role":"user","content":"幫我查天氣"}}"#
        ));
        assert!(!claude_stream_user_origin_is_task_notification(
            r#"{"type":"assistant","message":{"content":[]}}"#
        ));
        assert!(!claude_stream_user_origin_is_task_notification("not json"));
    }

    #[test]
    fn tool_names_from_assistant_tool_use_blocks() {
        let line = r#"{"type":"assistant","message":{"content":[
            {"type":"text","text":"working"},
            {"type":"tool_use","name":"Grep"},
            {"type":"tool_use","name":"mcp__garden-site__garden_plan"}
        ]}}"#;
        let names: Vec<String> = claude_stream_tool_uses(line)
            .into_iter()
            .map(|tool_use| tool_use.name)
            .collect();
        assert_eq!(
            names,
            vec![
                String::from("Grep"),
                String::from("mcp__garden-site__garden_plan")
            ]
        );
        assert!(claude_stream_tool_uses(r#"{"type":"result","result":"x"}"#).is_empty());
    }

    #[test]
    fn tool_uses_capture_bash_command_as_raw_command() {
        let line = r#"{"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"Bash","input":{"command":"cargo test"}}
        ]}}"#;
        assert_eq!(
            claude_stream_tool_uses(line),
            vec![ToolUse {
                name: String::from("Bash"),
                raw_command: Some(String::from("cargo test")),
            }]
        );
    }

    #[test]
    fn tool_uses_capture_edit_family_file_path_as_raw_command() {
        let line = r#"{"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"Edit","input":{"file_path":"src/lib.rs","old_string":"a"}},
            {"type":"tool_use","name":"Write","input":{"file_path":"src/main.rs"}},
            {"type":"tool_use","name":"Read","input":{"file_path":"src/lib.rs"}}
        ]}}"#;
        assert_eq!(
            claude_stream_tool_uses(line),
            vec![
                ToolUse {
                    name: String::from("Edit"),
                    raw_command: Some(String::from("src/lib.rs")),
                },
                ToolUse {
                    name: String::from("Write"),
                    raw_command: Some(String::from("src/main.rs")),
                },
                ToolUse {
                    name: String::from("Read"),
                    raw_command: Some(String::from("src/lib.rs")),
                },
            ]
        );
    }

    #[test]
    fn tool_uses_unknown_shape_falls_back_to_name_only_never_errors() {
        let line = r#"{"type":"assistant","message":{"content":[
            {"type":"tool_use","name":"mcp__garden-site__garden_plan","input":{"address":"台中"}},
            {"type":"tool_use","name":"Bash"},
            {"type":"tool_use","name":"Grep","input":"not-an-object"}
        ]}}"#;
        let uses = claude_stream_tool_uses(line);
        assert_eq!(uses.len(), 3);
        assert_eq!(uses[0].name, "mcp__garden-site__garden_plan");
        assert_eq!(uses[0].raw_command, None);
        assert_eq!(uses[1].name, "Bash");
        assert_eq!(uses[1].raw_command, None);
        assert_eq!(uses[2].name, "Grep");
        assert_eq!(uses[2].raw_command, None);
        assert!(claude_stream_tool_uses("not json").is_empty());
        assert!(claude_stream_tool_uses(r#"{"type":"result","result":"x"}"#).is_empty());
    }

    #[test]
    fn stream_json_args_have_flags_and_no_reply_instruction() {
        let (_program, args) = build_stream_json_claude_args(Some("你是助理"), None, None);
        assert!(args.iter().any(|a| a == "stream-json"));
        assert!(args.iter().any(|a| a == "--input-format"));
        assert!(args.iter().any(|a| a == "--output-format"));
        assert!(args.iter().any(|a| a == "--include-partial-messages"));
        let sys = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .map(|i| args[i + 1].clone())
            .unwrap_or_default();
        assert_eq!(sys, "你是助理");
        assert!(!sys.contains("CLITALK_REPLY"));
    }

    #[test]
    fn stream_json_args_carry_skill_content_alongside_the_persona() {
        let profile = AdapterProfile {
            append_prompt: Some(String::from(
                "# 花園澆水排程\n用 Bash 跑腳本，別用 WebSearch。",
            )),
            ..AdapterProfile::default()
        };
        let (_program, args) =
            build_stream_json_claude_args(Some("你是這位使用者的助理"), Some(&profile), None);
        let sys = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .map(|i| args[i + 1].clone())
            .expect("系統提示旗標必須存在");

        assert!(sys.contains("你是這位使用者的助理"), "人格不可被蓋掉");
        assert!(sys.contains("花園澆水排程"), "技能內容必須送達: {sys}");
        assert!(sys.contains("別用 WebSearch"));
    }

    #[test]
    fn stream_json_args_use_skills_even_without_a_persona() {
        let profile = AdapterProfile {
            append_prompt: Some(String::from("技能內容")),
            ..AdapterProfile::default()
        };
        let (_program, args) = build_stream_json_claude_args(None, Some(&profile), None);
        let sys = args
            .iter()
            .position(|a| a == "--append-system-prompt")
            .map(|i| args[i + 1].clone())
            .expect("只有技能時也要有系統提示旗標");
        assert_eq!(sys, "技能內容");
    }

    #[test]
    fn builds_provider_health_commands() {
        let claude = health_command(Provider::Claude);
        assert_eq!(claude.program, "claude");
        assert_eq!(claude.args, vec!["--version"]);

        let codex = health_command(Provider::Codex);
        assert!(codex.args.iter().any(|arg| arg == "--version"));
    }

    #[test]
    fn builds_claude_turn_command_with_resume() {
        let command = turn_command_from_parts(
            AdapterPrompt {
                system_prompt: Some(String::from("Be concise.")),
                user_prompt: String::from("Ping"),
            },
            None,
            Some(String::from("abc123")),
        );

        assert_eq!(command.program, "claude");
        assert!(command.args.iter().any(|arg| arg == "stream-json"));
        assert!(command.args.iter().any(|arg| arg == "--resume"));
        assert!(command.args.iter().any(|arg| arg == "abc123"));
    }

    #[test]
    fn builds_claude_turn_command_with_profile_args() {
        let command = turn_command_from_parts_with_profile(
            &Provider::Claude,
            AdapterPrompt {
                system_prompt: Some(String::from("Base")),
                user_prompt: String::from("Ping"),
            },
            None,
            None,
            Some(&AdapterProfile {
                model: None,
                append_prompt: Some(String::from("Extra")),
                agents_json: Some(String::from(r#"{"worker":{"prompt":"do work"}}"#)),
                mcp_config_path: Some(std::path::PathBuf::from("mcp.json")),
                allowed_tools: vec![String::from("Read")],
                disallowed_tools: vec![String::from("WebFetch")],
                permission_mode: Some(String::from("bypassPermissions")),
                permission_prompt_tool: Some(String::from("mcp__clitalk__ask_permission")),
                ..AdapterProfile::default()
            }),
        );

        let sys_index = command
            .args
            .iter()
            .position(|arg| arg == "--append-system-prompt")
            .expect("claude turn passes system prompt via flag");
        assert!(command.args[sys_index + 1].contains("Base"));
        assert!(command.args[sys_index + 1].contains("Extra"));
        let p_index = command
            .args
            .iter()
            .position(|arg| arg == "-p")
            .expect("claude -p");
        assert_eq!(command.args[p_index + 1], "Ping");
        assert!(!command.args[p_index + 1].contains("Instructions"));
        assert!(command.args.iter().any(|arg| arg == "--mcp-config"));
        assert!(command.args.iter().any(|arg| arg == "--allowed-tools"));
        assert!(command.args.iter().any(|arg| arg == "--permission-mode"));
        assert!(
            command
                .args
                .iter()
                .any(|arg| arg == "--permission-prompt-tool")
        );
    }

    #[test]
    fn one_shot_turn_output_is_parsed_as_claude_stream_json() {
        let output = r#"{"type":"system","subtype":"init","session_id":"sess_1"}
{"type":"assistant","message":{"content":[{"type":"text","text":"好"}]}}
{"type":"result","is_error":false,"result":"好"}"#;
        let turn = parse_turn_output(&Provider::Claude, output).expect("turn");
        assert_eq!(turn.text, "好");
        assert_eq!(turn.provider_session_id.as_deref(), Some("sess_1"));
    }

    #[test]
    fn parses_claude_stream_json_turn() {
        let output = r#"{"type":"system","subtype":"init","session_id":"sess_1"}
{"type":"assistant","message":{"content":[{"type":"text","text":"小助收到"}]}}
{"type":"result","is_error":false,"result":"小助收到"}"#;

        let turn = parse_claude_stream_output(output).expect("turn output");

        assert_eq!(turn.text, "小助收到");
        assert_eq!(turn.provider_session_id.as_deref(), Some("sess_1"));
    }

    #[test]
    fn reports_claude_stream_errors() {
        let output = r#"{"type":"result","is_error":true,"result":"permission denied"}"#;

        let err = parse_claude_stream_output(output).expect_err("error output");

        assert_eq!(err, "permission denied");
    }

    #[test]
    fn maps_claude_stream_lines_to_status_labels() {
        let tool_use =
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read"}]}}"#;
        assert_eq!(
            claude_stream_status_label(tool_use).as_deref(),
            Some("讀取檔案…")
        );

        let unknown_tool =
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Foo"}]}}"#;
        assert_eq!(
            claude_stream_status_label(unknown_tool).as_deref(),
            Some("使用工具：Foo…")
        );

        let text_only =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        assert_eq!(
            claude_stream_status_label(text_only).as_deref(),
            Some("撰寫回覆…")
        );

        let system = r#"{"type":"system","subtype":"init","session_id":"sess_1"}"#;
        assert_eq!(claude_stream_status_label(system), None);
        assert_eq!(claude_stream_status_label("not json"), None);
    }

    #[test]
    fn extracts_claude_stream_text_delta() {
        let text_only =
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#;
        assert_eq!(claude_stream_text_delta(text_only).as_deref(), Some("hi"));

        let tool_use =
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Read"}]}}"#;
        assert_eq!(claude_stream_text_delta(tool_use), None);

        let system = r#"{"type":"system","subtype":"init","session_id":"sess_1"}"#;
        assert_eq!(claude_stream_text_delta(system), None);
    }

    #[test]
    fn parses_provider_names() {
        assert_eq!(parse_provider("claude"), Some(Provider::Claude));
        assert_eq!(parse_provider("codex"), Some(Provider::Codex));
        assert_eq!(parse_provider(" Codex "), Some(Provider::Codex));
        assert_eq!(parse_provider("CLAUDE"), Some(Provider::Claude));
        assert_eq!(parse_provider("other"), None);
    }

    #[test]
    fn spill_moves_system_prompt_and_agents_into_files() {
        let dir = std::env::temp_dir().join(format!("clitalk-spill-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let persona = "人格".repeat(20_000);
        let profile = AdapterProfile {
            agents_json: Some(String::from(
                r#"{"worker":{"description":"d","prompt":"p"}}"#,
            )),
            ..AdapterProfile::default()
        };
        let (_program, mut args) =
            build_stream_json_claude_args(Some(&persona), Some(&profile), Some("sess_1"));

        spill_long_claude_args(&mut args, &dir).expect("spill");

        assert!(!args.iter().any(|a| a == "--append-system-prompt"));
        let prompt_idx = args
            .iter()
            .position(|a| a == "--append-system-prompt-file")
            .expect("file flag");
        let prompt_path = std::path::PathBuf::from(&args[prompt_idx + 1]);
        assert_eq!(std::fs::read_to_string(&prompt_path).unwrap(), persona);
        let agents_idx = args.iter().position(|a| a == "--agents").expect("agents");
        let agents_path = &args[agents_idx + 1];
        assert!(
            agents_path.ends_with(".json"),
            "agents 應改成檔案路徑：{agents_path}"
        );
        assert_eq!(
            std::fs::read_to_string(agents_path).unwrap(),
            profile.agents_json.clone().unwrap()
        );
        let resume_idx = args.iter().position(|a| a == "--resume").expect("resume");
        assert_eq!(args[resume_idx + 1], "sess_1");
        let total: usize = args.iter().map(|a| a.encode_utf16().count() + 1).sum();
        assert!(total < 2_000, "命令列應只剩幾百字元，實得 {total}");

        let (_program, mut again) =
            build_stream_json_claude_args(Some(&persona), Some(&profile), Some("sess_1"));
        spill_long_claude_args(&mut again, &dir).expect("spill again");
        assert_eq!(again, args);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_success_fixture_preserves_thread_and_completed_messages() {
        let output = include_str!("../tests/fixtures/codex/success.jsonl");

        let turn = parse_codex_jsonl_output(output).expect("codex turn");

        assert_eq!(
            turn.provider_session_id.as_deref(),
            Some("thread_fixture_123")
        );
        assert_eq!(turn.text, "第一段\n第二段");
    }

    #[test]
    fn codex_command_status_hides_executable_paths_and_arguments() {
        let command = r#""C:\Users\demo\.cache\codex-runtimes\pwsh.exe" -Command "Get-Content -LiteralPath 'CLAUDE.md'""#;
        let event = serde_json::json!({"type": "item.started", "item": {"type": "command_execution", "command": command}});
        assert_eq!(
            codex_line_status(&event.to_string()).as_deref(),
            Some("執行命令")
        );
    }

    #[test]
    fn codex_tool_fixture_exposes_command_and_mcp_status() {
        let output = include_str!("../tests/fixtures/codex/tool-call.jsonl");
        let statuses = output
            .lines()
            .filter_map(codex_line_status)
            .collect::<Vec<_>>();

        assert!(statuses.iter().any(|status| status == "執行命令"));
        assert!(
            statuses
                .iter()
                .any(|status| status == "MCP：clitalk.search_memory")
        );
        assert_eq!(
            parse_codex_jsonl_output(output).expect("codex turn").text,
            "工具完成"
        );
    }

    #[test]
    fn codex_turn_failed_fixture_returns_the_provider_error() {
        let output = include_str!("../tests/fixtures/codex/turn-failed.jsonl");

        let error = parse_codex_jsonl_output(output).expect_err("failed turn");

        assert_eq!(error, "sandbox denied the requested write");
    }

    #[test]
    fn codex_error_fixture_returns_the_provider_error() {
        let output = include_str!("../tests/fixtures/codex/error.jsonl");

        let error = parse_codex_jsonl_output(output).expect_err("provider error");

        assert_eq!(error, "authentication required");
    }

    #[test]
    fn codex_completed_turn_without_agent_text_is_not_a_success() {
        let output = r#"{"type":"thread.started","thread_id":"thread_empty"}
{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":0}}"#;

        let error = parse_codex_jsonl_output(output).expect_err("empty turn");

        assert_eq!(error, "provider returned no assistant text");
    }

    #[test]
    fn codex_unknown_events_are_ignored_without_losing_the_answer() {
        let output = r#"{"type":"thread.started","thread_id":"thread_future"}
{"type":"item.completed","item":{"type":"future_item","text":"not an answer"}}
{"type":"item.completed","item":{"type":"agent_message","text":"still works"}}
{"type":"turn.completed"}"#;

        let turn = parse_codex_jsonl_output(output).expect("forward compatible turn");

        assert_eq!(turn.text, "still works");
        assert_eq!(turn.provider_session_id.as_deref(), Some("thread_future"));
    }

    #[test]
    fn codex_command_sends_the_composed_prompt_on_stdin() {
        let command = turn_command_from_parts_with_profile(
            &Provider::Codex,
            AdapterPrompt {
                system_prompt: Some(String::from("System rules")),
                user_prompt: String::from("Hello"),
            },
            Some(std::path::PathBuf::from("workspace")),
            None,
            Some(&AdapterProfile {
                append_prompt: Some(String::from("Skill rules")),
                model: Some(String::from("gpt-test")),
                codex_config_overrides: vec![String::from("mcp_servers.demo.command=\"demo\"")],
                codex_sandbox: Some(String::from("read-only")),
                ..AdapterProfile::default()
            }),
        );

        let exec = command
            .args
            .iter()
            .position(|arg| arg == "exec")
            .expect("codex exec");
        assert_eq!(
            &command.args[exec..],
            &[
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--ignore-user-config",
                "--sandbox",
                "read-only",
                "-m",
                "gpt-test",
                "-c",
                "mcp_servers.demo.command=\"demo\"",
                "-",
            ]
        );
        assert_eq!(
            command.stdin.as_deref(),
            Some("System rules\n\nSkill rules\n\nHello")
        );
        assert_eq!(command.cwd, Some(std::path::PathBuf::from("workspace")));
        assert!(command.env.is_empty());
        assert!(!command.args.iter().any(|arg| arg.contains("Hello")));
    }

    #[test]
    fn codex_auto_approval_uses_its_implicit_workspace_write_sandbox() {
        let command = turn_command_from_parts_with_profile(
            &Provider::Codex,
            AdapterPrompt {
                system_prompt: None,
                user_prompt: String::from("Continue"),
            },
            None,
            Some(String::from("thread_abc")),
            Some(&AdapterProfile {
                codex_sandbox: Some(String::from("workspace-write")),
                codex_approve_for_me: true,
                ..AdapterProfile::default()
            }),
        );

        let exec = command
            .args
            .iter()
            .position(|arg| arg == "exec")
            .expect("codex exec");
        assert_eq!(
            &command.args[exec..],
            &[
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--ignore-user-config",
                "--approve-for-me",
                "resume",
                "thread_abc",
                "-",
            ]
        );
        let resume = command.args.iter().position(|arg| arg == "resume").unwrap();
        let approval = command
            .args
            .iter()
            .position(|arg| arg == "--approve-for-me")
            .unwrap();
        assert!(approval < resume);
        assert!(!command.args.iter().any(|arg| arg == "--sandbox"));
        assert_eq!(command.stdin.as_deref(), Some("Continue"));
    }
}

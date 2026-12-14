use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;

use serde::Serialize;

use crate::adapters::AdapterProfile;
use crate::config::PermissionPolicyMode;
use crate::mcp_bridge::list_mcp_tools;
use crate::model::{Butler, ImportedMcpServer, McpTransport, Provider};
use crate::state::AppState;

const CLITALK_MCP_SERVER: &str = "clitalk";
const MCP_ACTIVE_FILENAME: &str = ".mcp-active.json";

const BASELINE_DISALLOWED_TOOLS: &[&str] = &["Workflow"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpConfig {
    mcp_servers: BTreeMap<String, McpServerConfig>,
}

/// 寫進 `.mcp-active.json` 的單一 MCP server 設定。可序列化成兩種形狀其一：
/// - stdio：`{ "command", "args", "env"? }`（spawn 子程序）
/// - http ：`{ "type":"http", "url" }`（連常駐 HTTP MCP server，Claude Code 原生支援）
#[derive(Serialize)]
#[serde(untagged)]
enum McpServerConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    Http {
        #[serde(rename = "type")]
        kind: &'static str,
        url: String,
    },
}

#[derive(Serialize)]
struct AgentConfig {
    description: String,
    prompt: String,
    #[serde(rename = "mcpServers", skip_serializing_if = "Vec::is_empty")]
    mcp_servers: Vec<serde_json::Value>,
}

pub fn build_adapter_profile(
    state: &AppState,
    provider: &Provider,
    butler: Option<&Butler>,
    agent_identity: Option<&str>,
    readonly: bool,
    session_id: Option<&str>,
) -> io::Result<AdapterProfile> {
    let mut profile = AdapterProfile::default();
    let viewer_agent_id: Option<String> = match butler {
        Some(butler) => Some(butler.id.clone()),
        None => session_id
            .and_then(|id| state.registry.find_session(id))
            .and_then(|session| session.root_agent_id),
    };
    let skills = match butler {
        Some(butler) => state.registry.enabled_imported_skills_for_butler(butler),
        None => state
            .registry
            .enabled_imported_skills_for_agent(viewer_agent_id.as_deref()),
    };
    let mut prompt_parts = Vec::new();
    let mut agents = BTreeMap::new();
    let mut consumed_skills = Vec::new();
    let mut subagent_mcp_servers: Vec<&str> = Vec::new();
    let has_browser_worker = matches!(provider, Provider::Claude)
        && skills.iter().any(|skill| {
            skill.name == crate::skill_defaults::BROWSER_WORKER_NAME && skill.kind == "agent"
        });

    for skill in skills {
        if crate::skill_defaults::is_reference_only_skill(&skill) {
            continue;
        }
        if skill.name == crate::skill_defaults::BROWSER_SKILL_NAME && !has_browser_worker {
            continue;
        }
        let body = crate::agent_workspace::skill_body(&skill);
        consumed_skills.push(skill.name.clone());
        if skill.kind == "agent" && matches!(provider, Provider::Claude) {
            let mcp_servers: Vec<serde_json::Value> =
                if skill.name == crate::skill_defaults::BROWSER_WORKER_NAME {
                    crate::headless_guard::browser_mcp_server(state.config.data_dir.as_deref())
                        .into_iter()
                        .collect()
                } else {
                    Vec::new()
                };
            if !mcp_servers.is_empty() {
                subagent_mcp_servers.push(crate::headless_guard::BROWSER_MCP_SERVER);
            }
            agents.insert(
                skill.name.clone(),
                AgentConfig {
                    description: skill.description,
                    prompt: body,
                    mcp_servers,
                },
            );
        } else {
            prompt_parts.push(body);
        }
    }

    if !consumed_skills.is_empty() {
        state.registry.record_skill_use(&consumed_skills);
    }

    if !prompt_parts.is_empty() {
        profile.append_prompt = Some(prompt_parts.join("\n\n"));
    }
    if !agents.is_empty() {
        profile.agents_json = Some(
            serde_json::to_string(&agents)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
        );
    }

    match provider {
        Provider::Claude => {
            if let Some(path) =
                write_mcp_config(state, butler, agent_identity, readonly, session_id)?
            {
                profile.mcp_config_path = Some(path);
            }
        }
        Provider::Codex => {
            let servers = collect_mcp_servers(state, butler, agent_identity, readonly, session_id)?;
            profile.codex_config_overrides = codex_mcp_overrides(&servers)?;
        }
    }

    let policy = state.permission_policy();
    profile.permission_mode = Some(match policy.mode {
        PermissionPolicyMode::Auto => String::from("bypassPermissions"),
        PermissionPolicyMode::Manual => String::from("default"),
    });
    profile.allowed_tools = policy.allow;
    profile.allowed_tools.extend(
        subagent_mcp_servers
            .iter()
            .map(|name| format!("mcp__{name}")),
    );
    profile.disallowed_tools = policy.deny;
    for tool in BASELINE_DISALLOWED_TOOLS {
        if !profile.disallowed_tools.iter().any(|t| t == tool) {
            profile.disallowed_tools.push((*tool).to_string());
        }
    }

    if policy.mode == PermissionPolicyMode::Manual {
        profile.permission_prompt_tool = Some(String::from("mcp__clitalk__ask_permission"));
    }
    if matches!(provider, Provider::Codex) {
        let writable = policy.mode == PermissionPolicyMode::Auto && !readonly;
        profile.codex_sandbox = Some(if writable {
            String::from("workspace-write")
        } else {
            String::from("read-only")
        });
        profile.codex_approve_for_me = writable;
    }
    if profile.mcp_config_path.is_some() {
        profile.allowed_tools.extend(
            list_mcp_tools()
                .into_iter()
                .filter(|tool| match butler {
                    Some(butler) => state
                        .registry
                        .builtin_tool_enabled_for_butler(butler, &tool.name),
                    None => state.registry.builtin_tool_enabled(&tool.name),
                })
                .map(|tool| format!("mcp__{}__{}", CLITALK_MCP_SERVER, tool.name)),
        );
        let mcps = match butler {
            Some(butler) => state.registry.enabled_imported_mcps_for_butler(butler),
            None => state.registry.enabled_imported_mcps(),
        };
        for mcp in mcps {
            if mcp.name == CLITALK_MCP_SERVER {
                continue;
            }
            profile.allowed_tools.push(format!("mcp__{}", mcp.name));
        }
        profile.allowed_tools.sort();
        profile.allowed_tools.dedup();
    }

    Ok(profile)
}

/// 寫出該 butler 的 MCP 設定檔。
///
/// - clitalk 內建 MCP **一律**寫入（每位管家都需要）。
/// - imported MCP 用 `enabled_imported_mcps_for_butler(butler)` 篩選；`butler == None`
///   時退回全域 `enabled_imported_mcps()`（向後相容）。
/// - 檔名 **per-butler**：`butler` 有值 → `.mcp-active-<sanitized id>.json`；`None` → 維持
///   `.mcp-active.json`。不同管家各讀各的，避免共用單一檔互相覆蓋。
fn write_mcp_config(
    state: &AppState,
    butler: Option<&Butler>,
    agent_identity: Option<&str>,
    readonly: bool,
    session_id: Option<&str>,
) -> io::Result<Option<PathBuf>> {
    let Some(data_dir) = &state.config.data_dir else {
        return Ok(None);
    };
    fs::create_dir_all(data_dir)?;
    let mcp_servers = collect_mcp_servers(state, butler, agent_identity, readonly, session_id)?;

    let mut base = match (agent_identity, butler) {
        (Some(identity), _) => format!("id-{}", sanitize_butler_id(identity)),
        (None, Some(butler)) => sanitize_butler_id(&butler.id),
        (None, None) => String::new(),
    };
    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        let sid = sanitize_butler_id(sid);
        if base.is_empty() {
            base = format!("s-{sid}");
        } else {
            base = format!("{base}-s-{sid}");
        }
    }
    let suffix = if readonly { "-ro" } else { "" };
    let filename = if base.is_empty() && suffix.is_empty() {
        MCP_ACTIVE_FILENAME.to_string()
    } else if base.is_empty() {
        format!(".mcp-active{suffix}.json")
    } else {
        format!(".mcp-active-{base}{suffix}.json")
    };
    let path = data_dir.join(filename);
    let payload = McpConfig { mcp_servers };
    let raw = serde_json::to_string_pretty(&payload)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let tmp = crate::atomic_write::unique_tmp_path(&path);
    fs::write(&tmp, format!("{raw}\n"))?;
    fs::rename(&tmp, &path)?;
    Ok(Some(path))
}

fn collect_mcp_servers(
    state: &AppState,
    butler: Option<&Butler>,
    agent_identity: Option<&str>,
    readonly: bool,
    session_id: Option<&str>,
) -> io::Result<BTreeMap<String, McpServerConfig>> {
    let Some(data_dir) = &state.config.data_dir else {
        return Ok(BTreeMap::new());
    };
    let mut mcp_servers = BTreeMap::new();
    mcp_servers.insert(
        CLITALK_MCP_SERVER.to_string(),
        clitalk_mcp_server(state, data_dir, agent_identity, readonly, session_id)?,
    );
    let imported = match butler {
        Some(butler) => state.registry.enabled_imported_mcps_for_butler(butler),
        None => state.registry.enabled_imported_mcps(),
    };
    for mcp in imported {
        if mcp.name == CLITALK_MCP_SERVER {
            continue;
        }
        let usable = match mcp.transport {
            McpTransport::Stdio => !mcp.command.trim().is_empty(),
            McpTransport::Http => mcp
                .url
                .as_deref()
                .map(|url| !url.trim().is_empty())
                .unwrap_or(false),
        };
        if usable {
            mcp_servers.insert(mcp.name.clone(), imported_mcp_server(mcp));
        }
    }
    Ok(mcp_servers)
}

fn codex_mcp_overrides(servers: &BTreeMap<String, McpServerConfig>) -> io::Result<Vec<String>> {
    let mut overrides = Vec::new();
    for (name, server) in servers {
        let prefix = format!("mcp_servers.{}", toml_string(name)?);
        match server {
            McpServerConfig::Stdio { command, args, env } => {
                overrides.push(format!("{prefix}.command={}", toml_string(command)?));
                overrides.push(format!(
                    "{prefix}.args={}",
                    serde_json::to_string(args)
                        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?
                ));
                for (key, value) in env {
                    overrides.push(format!(
                        "{prefix}.env.{}={}",
                        toml_string(key)?,
                        toml_string(value)?
                    ));
                }
            }
            McpServerConfig::Http { url, .. } => {
                overrides.push(format!("{prefix}.url={}", toml_string(url)?));
            }
        }
    }
    Ok(overrides)
}

fn toml_string(value: &str) -> io::Result<String> {
    serde_json::to_string(value).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

/// 把 butler id 變成可安全當檔名一部分的字串：只留英數 / 底線 / 連字號，其餘換成 `_`。
fn sanitize_butler_id(id: &str) -> String {
    let cleaned: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        String::from("_")
    } else {
        cleaned
    }
}

fn clitalk_mcp_server(
    state: &AppState,
    data_dir: &PathBuf,
    identity: Option<&str>,
    readonly: bool,
    session_id: Option<&str>,
) -> io::Result<McpServerConfig> {
    let exe = std::env::current_exe()?;
    let mut env = BTreeMap::new();
    let api_host = if state.config.host == "0.0.0.0" {
        "127.0.0.1"
    } else {
        state.config.host.as_str()
    };
    env.insert(
        String::from("CLITALK_API_URL"),
        format!("http://{}:{}", api_host, state.config.port),
    );
    env.insert(
        String::from("CLITALK_AUTH_TOKEN"),
        state.auth_token().to_string(),
    );
    env.insert(
        String::from(crate::runtime_env::RUNTIME_DIR_ENV),
        state.runtime_root.display().to_string(),
    );
    if let Some(identity) = identity.map(str::trim).filter(|key| !key.is_empty()) {
        env.insert(String::from("CLITALK_MCP_IDENTITY"), identity.to_string());
    }
    if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
        env.insert(String::from("CLITALK_MCP_SESSION"), sid.to_string());
    }
    if readonly {
        env.insert(String::from("CLITALK_MCP_READONLY"), String::from("1"));
    }
    Ok(McpServerConfig::Stdio {
        command: exe.display().to_string(),
        args: vec![
            String::from("--mcp-stdio"),
            String::from("--data-dir"),
            data_dir.display().to_string(),
        ],
        env,
    })
}

fn imported_mcp_server(mcp: ImportedMcpServer) -> McpServerConfig {
    match mcp.transport {
        McpTransport::Http => McpServerConfig::Http {
            kind: "http",
            url: mcp.url.unwrap_or_default(),
        },
        McpTransport::Stdio => McpServerConfig::Stdio {
            command: mcp.command,
            args: mcp.args,
            env: mcp.env,
        },
    }
}

/// `/api/mcps` 真正使用的合併視圖：
/// - 第一筆 = 動態計算的 built-in `clitalk`（含真實 command/args/env），標 `kind: "builtin"`。
/// - 其餘 = 註冊表中的 imported MCP，標 `kind: "imported"`。同名 `clitalk` 的 placeholder
///   略過，避免顯示誤導使用者的空 command 紀錄。
/// 若 `data_dir` 不可用（如 `--no-persist`），built-in 段落會省略，只列 imported。
pub(crate) fn live_mcp_list_json(state: &AppState) -> String {
    use serde_json::json;
    let mut out: Vec<serde_json::Value> = Vec::new();
    if let Some(data_dir) = &state.config.data_dir {
        if let Ok(McpServerConfig::Stdio { command, args, env }) =
            clitalk_mcp_server(state, data_dir, None, false, None)
        {
            out.push(json!({
                "name": CLITALK_MCP_SERVER,
                "kind": "builtin",
                "transport": "stdio",
                "command": command,
                "args": args,
                "env": env,
                "enabled": true,
            }));
        }
    }
    for mcp in state.registry.list_imported_mcps() {
        if mcp.name == CLITALK_MCP_SERVER {
            continue;
        }
        out.push(json!({
            "name": mcp.name,
            "kind": "imported",
            "transport": mcp.transport,
            "command": mcp.command,
            "args": mcp.args,
            "env": mcp.env,
            "url": mcp.url,
            "enabled": mcp.enabled,
            "sourcePath": mcp.source_path,
        }));
    }
    serde_json::to_string(&out).unwrap_or_else(|_| String::from("[]"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::fs;

    use crate::config::{PermissionPolicyMode, RuntimeConfig};
    use crate::model::{Butler, ButlerKind, ImportedMcpServer, ImportedSkill, Provider};
    use crate::state::AppState;

    use super::{build_adapter_profile, live_mcp_list_json};

    fn test_butler_with_skills(skills: Vec<String>, use_global_tools: bool) -> Butler {
        Butler {
            id: String::from("butler_test"),
            nick: String::from("測"),
            kind: ButlerKind::System,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills,
            mcps: Vec::new(),
            use_global_tools,
            builtin_tools: Vec::new(),
            created_at: 0,
        }
    }

    fn install_two_prompt_skills(state: &AppState) {
        state.registry.replace_imported_skills(vec![
            ImportedSkill {
                name: String::from("dispatch-helper"),
                description: String::from("dispatch"),
                content: String::from("DISPATCH_HELPER_CONTENT_MARKER"),
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("semantic-memory"),
                description: String::from("semantic"),
                content: String::from("SEMANTIC_MEMORY_CONTENT_MARKER"),
                ..Default::default()
            },
        ]);
    }

    #[test]
    fn builds_profile_with_clitalk_mcp_and_permission_args() {
        let dir = std::env::temp_dir().join("clitalk-profile-test");
        let _ = fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        config.permission_policy.mode = PermissionPolicyMode::Manual;
        config.permission_policy.allow = vec![String::from("Read")];
        let state = AppState::new(config);
        state.registry.replace_imported_mcps(vec![
            ImportedMcpServer {
                name: String::from("clitalk"),
                command: String::new(),
                args: Vec::new(),
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("empty-command"),
                command: String::from("   "),
                args: Vec::new(),
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("http-tool"),
                command: String::new(),
                args: Vec::new(),
                env: Default::default(),
                transport: crate::model::McpTransport::Http,
                url: Some(String::from("http://localhost:8848/mcp")),
                source_path: None,
                enabled: true,
            },
        ]);

        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");

        assert_eq!(profile.permission_mode.as_deref(), Some("default"));
        assert_eq!(
            profile.permission_prompt_tool.as_deref(),
            Some("mcp__clitalk__ask_permission")
        );
        assert!(profile.mcp_config_path.as_ref().unwrap().exists());
        let raw = fs::read_to_string(profile.mcp_config_path.unwrap()).unwrap();
        let config: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let servers = config
            .get("mcpServers")
            .and_then(|servers| servers.as_object())
            .expect("mcp servers");
        let clitalk = servers.get("clitalk").expect("clitalk mcp");
        assert!(
            !clitalk
                .get("command")
                .and_then(|command| command.as_str())
                .unwrap_or("")
                .trim()
                .is_empty()
        );
        assert!(
            clitalk
                .get("args")
                .and_then(|args| args.as_array())
                .expect("clitalk args")
                .iter()
                .any(|arg| arg.as_str() == Some("--mcp-stdio"))
        );
        assert!(servers.get("empty-command").is_none());

        let http_tool = servers.get("http-tool").expect("http-tool mcp kept");
        assert_eq!(http_tool.get("type").and_then(|t| t.as_str()), Some("http"));
        assert_eq!(
            http_tool.get("url").and_then(|u| u.as_str()),
            Some("http://localhost:8848/mcp")
        );
        assert!(http_tool.get("command").is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn baseline_disallowed_tools_always_applied() {
        let state = AppState::new(RuntimeConfig::default());
        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert_eq!(
            profile
                .disallowed_tools
                .iter()
                .filter(|t| t.as_str() == "Workflow")
                .count(),
            1
        );
    }

    #[test]
    fn disabled_builtin_tool_drops_from_allowed_tools() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-profile-builtin-toggle-{}", unique));
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state
            .registry
            .replace_imported_mcps(vec![ImportedMcpServer {
                name: String::from("clitalk"),
                command: String::new(),
                args: Vec::new(),
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            }]);

        let sample = crate::mcp_bridge::list_mcp_tools()[0].name.clone();
        let allowed_entry = format!("mcp__{}__{}", super::CLITALK_MCP_SERVER, sample);

        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert!(profile.allowed_tools.contains(&allowed_entry));

        assert!(state.registry.set_builtin_tool_enabled(&sample, false));
        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert!(!profile.allowed_tools.contains(&allowed_entry));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn folds_enabled_prompt_skills_into_profile() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        state.registry.replace_imported_skills(vec![ImportedSkill {
            name: String::from("memory"),
            description: String::from("remember"),
            content: String::from("Always remember context."),
            ..Default::default()
        }]);

        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");

        assert!(
            profile
                .append_prompt
                .as_deref()
                .unwrap()
                .contains("Always remember")
        );
    }

    #[test]
    fn factory_guidance_is_never_injected_into_agent_prompts() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        crate::skill_defaults::seed_default_skills(&state.registry);
        let marker = "GUIDANCE_MUST_NOT_BE_INJECTED_MARKER";
        state.registry.upsert_imported_skill(
            String::from(crate::skill_defaults::TOOL_FACTORY_GUIDANCE_SKILL_NAME),
            String::from("guidance"),
            String::from(crate::skill_defaults::REFERENCE_ONLY_SKILL_KIND),
            String::from(marker),
            None,
            crate::model::SkillOrigin::User,
        );

        let butler = test_butler_with_skills(Vec::new(), true);
        for (provider, butler) in [
            (Provider::Claude, None),
            (Provider::Claude, Some(&butler)),
            (Provider::Codex, None),
        ] {
            let profile = build_adapter_profile(&state, &provider, butler, None, false, None)
                .expect("profile");
            let prompt = profile.append_prompt.clone().unwrap_or_default();
            assert!(!prompt.is_empty(), "一般種子技能仍要注入");
            assert!(!prompt.contains(marker), "指引不可進 append_prompt");
            assert!(
                !profile
                    .agents_json
                    .clone()
                    .unwrap_or_default()
                    .contains(marker),
                "指引不可變成子 agent"
            );
        }
        state.registry.upsert_imported_skill(
            String::from(crate::skill_defaults::TOOL_FACTORY_GUIDANCE_SKILL_NAME),
            String::from("guidance"),
            String::from("prompt"),
            String::from(marker),
            None,
            crate::model::SkillOrigin::User,
        );
        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert!(!profile.append_prompt.unwrap_or_default().contains(marker));
        let guidance = state
            .registry
            .find_imported_skill(crate::skill_defaults::TOOL_FACTORY_GUIDANCE_SKILL_NAME)
            .expect("guidance");
        assert_eq!(guidance.use_count, 0);
    }

    #[test]
    fn factory_guidance_entries_are_never_injected_regardless_of_kind() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        crate::skill_defaults::seed_default_skills(&state.registry);
        let entry_name = format!(
            "{}from-web-panel",
            crate::skill_defaults::FACTORY_GUIDANCE_ENTRY_PREFIX
        );
        let marker = "FACTORY_GUIDANCE_ENTRY_MUST_NOT_BE_INJECTED_MARKER";
        let butler = test_butler_with_skills(Vec::new(), true);
        let names = [
            entry_name.clone(),
            String::from(crate::factory::guidance::GUIDANCE_SKILL_NAME),
        ];
        for (name, kind) in names.iter().flat_map(|name| {
            [
                "prompt",
                "agent",
                crate::skill_defaults::REFERENCE_ONLY_SKILL_KIND,
            ]
            .into_iter()
            .map(move |kind| (name, kind))
        }) {
            state.registry.upsert_imported_skill(
                name.clone(),
                String::from("工具連線外部服務時適用"),
                String::from(kind),
                String::from(marker),
                None,
                crate::model::SkillOrigin::User,
            );
            for (provider, butler) in [
                (Provider::Claude, None),
                (Provider::Claude, Some(&butler)),
                (Provider::Codex, None),
            ] {
                let profile = build_adapter_profile(&state, &provider, butler, None, false, None)
                    .expect("profile");
                let prompt = profile.append_prompt.clone().unwrap_or_default();
                assert!(!prompt.is_empty(), "一般種子技能仍要注入");
                assert!(
                    !prompt.contains(marker),
                    "kind {kind}：條目不可進 append_prompt"
                );
                assert!(
                    !profile.agents_json.unwrap_or_default().contains(marker),
                    "kind {kind}：條目不可變成子 agent"
                );
            }
        }
        let entry = state
            .registry
            .find_imported_skill(&entry_name)
            .expect("entry");
        assert!(crate::skill_defaults::is_reference_only_skill(&entry));
        assert_eq!(entry.use_count, 0);
    }

    /// skill 內容被折進 spawn profile 時 use_count +1、last_used_at 刷新；被 per-butler 過濾掉的 skill 不計數。
    #[test]
    fn build_profile_records_skill_use_only_for_injected_skills() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        install_two_prompt_skills(&state);

        let butler = test_butler_with_skills(vec![String::from("semantic-memory")], false);
        let _ = build_adapter_profile(&state, &Provider::Claude, Some(&butler), None, false, None)
            .expect("profile");

        let semantic = state
            .registry
            .find_imported_skill("semantic-memory")
            .expect("skill");
        assert_eq!(semantic.use_count, 1);
        assert!(semantic.last_used_at.is_some());
        let dispatch = state
            .registry
            .find_imported_skill("dispatch-helper")
            .expect("skill");
        assert_eq!(dispatch.use_count, 0, "filtered-out skill must not count");
        assert!(dispatch.last_used_at.is_none());

        let _ = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert_eq!(
            state
                .registry
                .find_imported_skill("semantic-memory")
                .unwrap()
                .use_count,
            2
        );
        assert_eq!(
            state
                .registry
                .find_imported_skill("dispatch-helper")
                .unwrap()
                .use_count,
            1
        );
    }

    #[test]
    fn live_mcp_list_includes_builtin_with_real_command_and_kind() {
        let dir = std::env::temp_dir().join("clitalk-live-mcps-builtin");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state.registry.replace_imported_mcps(Vec::new());

        let raw = live_mcp_list_json(&state);
        let arr: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = arr.as_array().expect("array");
        let builtin = entries
            .iter()
            .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some("clitalk"))
            .expect("clitalk builtin entry");
        assert_eq!(
            builtin.get("kind").and_then(|v| v.as_str()),
            Some("builtin")
        );
        let command = builtin
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        assert!(
            !command.trim().is_empty(),
            "built-in command should be non-empty"
        );
        let has_stdio_arg = builtin
            .get("args")
            .and_then(|v| v.as_array())
            .expect("args")
            .iter()
            .any(|arg| arg.as_str() == Some("--mcp-stdio"));
        assert!(has_stdio_arg, "built-in args should include --mcp-stdio");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn live_mcp_list_skips_placeholder_named_clitalk() {
        let dir = std::env::temp_dir().join("clitalk-live-mcps-skip");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state
            .registry
            .replace_imported_mcps(vec![ImportedMcpServer {
                name: String::from("clitalk"),
                command: String::new(),
                args: Vec::new(),
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            }]);

        let raw = live_mcp_list_json(&state);
        let arr: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = arr.as_array().expect("array");
        let clitalk_entries: Vec<_> = entries
            .iter()
            .filter(|entry| entry.get("name").and_then(|v| v.as_str()) == Some("clitalk"))
            .collect();
        assert_eq!(
            clitalk_entries.len(),
            1,
            "placeholder must be skipped, only the built-in entry remains"
        );
        assert_eq!(
            clitalk_entries[0].get("kind").and_then(|v| v.as_str()),
            Some("builtin")
        );
        assert!(
            !clitalk_entries[0]
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .is_empty()
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn live_mcp_list_includes_other_imported_with_kind_imported() {
        let dir = std::env::temp_dir().join("clitalk-live-mcps-imported");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state
            .registry
            .replace_imported_mcps(vec![ImportedMcpServer {
                name: String::from("my-tool"),
                command: String::from("node"),
                args: vec![String::from("mytool.js")],
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: Some(String::from("/path/imported")),
                enabled: true,
            }]);

        let raw = live_mcp_list_json(&state);
        let arr: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let entries = arr.as_array().expect("array");
        let my_tool = entries
            .iter()
            .find(|entry| entry.get("name").and_then(|v| v.as_str()) == Some("my-tool"))
            .expect("my-tool entry");
        assert_eq!(
            my_tool.get("kind").and_then(|v| v.as_str()),
            Some("imported")
        );
        assert_eq!(
            my_tool.get("command").and_then(|v| v.as_str()),
            Some("node")
        );
        assert_eq!(
            my_tool.get("sourcePath").and_then(|v| v.as_str()),
            Some("/path/imported")
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn build_profile_with_butler_filters_skills_to_butler_subset() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        install_two_prompt_skills(&state);

        let butler = test_butler_with_skills(vec![String::from("semantic-memory")], false);
        let profile =
            build_adapter_profile(&state, &Provider::Claude, Some(&butler), None, false, None)
                .expect("profile");

        let prompt = profile
            .append_prompt
            .expect("per-butler profile must have append_prompt with selected skill");
        assert!(
            prompt.contains("SEMANTIC_MEMORY_CONTENT_MARKER"),
            "expected semantic content, got: {prompt}"
        );
        assert!(
            !prompt.contains("DISPATCH_HELPER_CONTENT_MARKER"),
            "dispatch content must be filtered out, got: {prompt}"
        );
    }

    #[test]
    fn build_profile_without_butler_keeps_all_enabled_skills() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        install_two_prompt_skills(&state);

        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        let prompt = profile.append_prompt.expect("append_prompt");
        assert!(
            prompt.contains("SEMANTIC_MEMORY_CONTENT_MARKER"),
            "expected semantic content, got: {prompt}"
        );
        assert!(
            prompt.contains("DISPATCH_HELPER_CONTENT_MARKER"),
            "expected dispatch content (no butler filter), got: {prompt}"
        );
    }

    #[test]
    fn build_profile_with_use_global_butler_keeps_all_enabled_skills() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        install_two_prompt_skills(&state);

        let butler = test_butler_with_skills(Vec::new(), true);
        let profile =
            build_adapter_profile(&state, &Provider::Claude, Some(&butler), None, false, None)
                .expect("profile");
        let prompt = profile.append_prompt.expect("append_prompt");
        assert!(prompt.contains("SEMANTIC_MEMORY_CONTENT_MARKER"));
        assert!(prompt.contains("DISPATCH_HELPER_CONTENT_MARKER"));
    }

    #[test]
    fn browser_worker_subagent_carries_its_own_browser_mcp_and_it_is_allowed() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-browser-worker-mcp-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        crate::skill_defaults::seed_default_skills(&state.registry);

        let without = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert!(
            !without
                .append_prompt
                .unwrap_or_default()
                .contains("# 你有一個真的瀏覽器"),
            "沒裝瀏覽器手冊時不注入瀏覽器宣告"
        );

        state.registry.add_imported_skill_if_missing(
            String::from(crate::skill_defaults::BROWSER_WORKER_NAME),
            String::from("瀏覽器操作專員"),
            String::from("agent"),
            String::from("# 用真實瀏覽器操作網站"),
        );
        let profile = build_adapter_profile(&state, &Provider::Claude, None, None, false, None)
            .expect("profile");
        assert!(
            profile
                .append_prompt
                .clone()
                .unwrap_or_default()
                .contains("# 你有一個真的瀏覽器")
        );
        let agents: serde_json::Value =
            serde_json::from_str(&profile.agents_json.expect("agents json")).expect("json");
        let worker = &agents[crate::skill_defaults::BROWSER_WORKER_NAME];
        let servers = worker["mcpServers"].as_array().expect("mcpServers array");
        assert_eq!(servers.len(), 1);
        let browser = &servers[0][crate::headless_guard::BROWSER_MCP_SERVER];
        assert_eq!(browser["command"], "npx", "{worker}");
        for (name, agent) in agents.as_object().expect("agents") {
            if name != crate::skill_defaults::BROWSER_WORKER_NAME {
                assert!(agent.get("mcpServers").is_none(), "{name}: {agent}");
            }
        }
        let allowed = format!("mcp__{}", crate::headless_guard::BROWSER_MCP_SERVER);
        assert!(
            profile.allowed_tools.contains(&allowed),
            "{:?}",
            profile.allowed_tools
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_profile_writes_per_butler_mcp_config_files() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-per-butler-mcp-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        state.registry.replace_imported_mcps(vec![
            ImportedMcpServer {
                name: String::from("alpha-tool"),
                command: String::from("node"),
                args: vec![String::from("alpha.js")],
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("beta-tool"),
                command: String::from("node"),
                args: vec![String::from("beta.js")],
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            },
        ]);

        let mut butler_a = test_butler_with_skills(Vec::new(), false);
        butler_a.id = String::from("butler_a");
        butler_a.mcps = vec![String::from("alpha-tool")];
        let mut butler_b = test_butler_with_skills(Vec::new(), false);
        butler_b.id = String::from("butler_b");
        butler_b.mcps = vec![String::from("beta-tool")];

        let path_a = super::write_mcp_config(&state, Some(&butler_a), None, false, None)
            .expect("write a")
            .expect("path a");
        let path_b = super::write_mcp_config(&state, Some(&butler_b), None, false, None)
            .expect("write b")
            .expect("path b");
        let path_none = super::write_mcp_config(&state, None, None, false, None)
            .expect("write none")
            .expect("path none");

        assert_ne!(path_a, path_b);
        assert_ne!(path_a, path_none);
        assert_ne!(path_b, path_none);

        let read_servers = |path: &std::path::Path| -> Vec<String> {
            let raw = fs::read_to_string(path).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(&raw).unwrap();
            cfg.get("mcpServers")
                .and_then(|s| s.as_object())
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        };

        let servers_a = read_servers(&path_a);
        assert!(servers_a.contains(&String::from("alpha-tool")));
        assert!(!servers_a.contains(&String::from("beta-tool")));

        let servers_b = read_servers(&path_b);
        assert!(servers_b.contains(&String::from("beta-tool")));
        assert!(!servers_b.contains(&String::from("alpha-tool")));

        let servers_none = read_servers(&path_none);
        assert!(servers_none.contains(&String::from("alpha-tool")));
        assert!(servers_none.contains(&String::from("beta-tool")));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_config_carries_identity_env_and_isolates_by_identity() {
        let dir = std::env::temp_dir().join("clitalk-profile-identity-test");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);

        let with_id = super::write_mcp_config(
            &state,
            None,
            Some("discord:100000000000000001"),
            false,
            None,
        )
        .expect("write id")
        .expect("path id");
        let no_id = super::write_mcp_config(&state, None, None, false, None)
            .expect("write none")
            .expect("path none");

        assert_ne!(with_id, no_id);
        assert!(
            with_id
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("id-discord_100000000000000001")
        );

        let raw = fs::read_to_string(&with_id).unwrap();
        let cfg: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let identity_env = cfg["mcpServers"]["clitalk"]["env"]["CLITALK_MCP_IDENTITY"].as_str();
        assert_eq!(identity_env, Some("discord:100000000000000001"));

        let raw_none = fs::read_to_string(&no_id).unwrap();
        let cfg_none: serde_json::Value = serde_json::from_str(&raw_none).unwrap();
        assert!(cfg_none["mcpServers"]["clitalk"]["env"]["CLITALK_MCP_IDENTITY"].is_null());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_config_carries_session_env_and_isolates_by_session() {
        let dir = std::env::temp_dir().join("clitalk-profile-session-test");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);

        let identity = Some("discord:100000000000000001");
        let path_a = super::write_mcp_config(&state, None, identity, false, Some("sess_aaa_1"))
            .expect("write a")
            .expect("path a");
        let path_b = super::write_mcp_config(&state, None, identity, false, Some("sess_bbb_2"))
            .expect("write b")
            .expect("path b");

        assert_ne!(path_a, path_b);

        let session_env = |path: &std::path::Path| -> Option<String> {
            let raw = fs::read_to_string(path).unwrap();
            let cfg: serde_json::Value = serde_json::from_str(&raw).unwrap();
            cfg["mcpServers"]["clitalk"]["env"]["CLITALK_MCP_SESSION"]
                .as_str()
                .map(str::to_string)
        };
        assert_eq!(session_env(&path_a).as_deref(), Some("sess_aaa_1"));
        assert_eq!(session_env(&path_b).as_deref(), Some("sess_bbb_2"));

        assert!(
            path_a
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("s-sess_aaa_1")
        );

        let path_a2 = super::write_mcp_config(&state, None, identity, false, Some("sess_aaa_1"))
            .expect("rewrite a")
            .expect("path a2");
        assert_eq!(path_a, path_a2);
        assert_eq!(session_env(&path_a2).as_deref(), Some("sess_aaa_1"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_profile_without_session_is_refreshed_on_rebuild() {
        let dir = std::env::temp_dir().join("clitalk-profile-stale-test");
        let _ = fs::remove_dir_all(&dir);
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);

        let butler_none: Option<&Butler> = None;
        let old = super::write_mcp_config(&state, butler_none, None, false, None)
            .expect("write old")
            .expect("path old");
        let old_raw = fs::read_to_string(&old).unwrap();
        let old_cfg: serde_json::Value = serde_json::from_str(&old_raw).unwrap();
        assert!(old_cfg["mcpServers"]["clitalk"]["env"]["CLITALK_MCP_SESSION"].is_null());

        let fresh = super::write_mcp_config(&state, butler_none, None, false, Some("sess_new_9"))
            .expect("write fresh")
            .expect("path fresh");
        assert_ne!(old, fresh);
        let fresh_raw = fs::read_to_string(&fresh).unwrap();
        let fresh_cfg: serde_json::Value = serde_json::from_str(&fresh_raw).unwrap();
        assert_eq!(
            fresh_cfg["mcpServers"]["clitalk"]["env"]["CLITALK_MCP_SESSION"].as_str(),
            Some("sess_new_9")
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_profile_compiles_stdio_http_env_and_manual_sandbox() {
        let dir = std::env::temp_dir().join("clitalk-codex-profile-test");
        let _ = fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            ..RuntimeConfig::default()
        };
        config.permission_policy.mode = PermissionPolicyMode::Manual;
        let state = AppState::new(config);
        state.registry.replace_imported_mcps(vec![
            ImportedMcpServer {
                name: String::from("windows-tool"),
                command: String::from(r#"C:\Program Files\工具\tool.exe"#),
                args: vec![String::from("--label"), String::from("測試")],
                env: [(String::from("SPECIAL"), String::from("a\"b\\c"))]
                    .into_iter()
                    .collect(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("http-tool"),
                command: String::new(),
                args: Vec::new(),
                env: Default::default(),
                transport: crate::model::McpTransport::Http,
                url: Some(String::from("http://localhost:8848/mcp")),
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("disabled-tool"),
                command: String::from("disabled"),
                args: Vec::new(),
                env: Default::default(),
                transport: Default::default(),
                url: None,
                source_path: None,
                enabled: false,
            },
        ]);

        let profile = build_adapter_profile(
            &state,
            &Provider::Codex,
            None,
            Some("discord:user"),
            false,
            Some("sess_1"),
        )
        .expect("codex profile");

        let overrides = profile.codex_config_overrides.join("\n");
        assert!(
            overrides.contains(
                r#"mcp_servers."windows-tool".command="C:\\Program Files\\工具\\tool.exe""#
            )
        );
        assert!(overrides.contains(r#"mcp_servers."windows-tool".args=["--label","測試"]"#));
        assert!(overrides.contains(r#"mcp_servers."windows-tool".env."SPECIAL"="a\"b\\c""#));
        assert!(overrides.contains(r#"mcp_servers."http-tool".url="http://localhost:8848/mcp""#));
        assert!(overrides.contains(r#"mcp_servers."clitalk".command="#));
        assert!(!overrides.contains("disabled-tool"));
        assert_eq!(profile.codex_sandbox.as_deref(), Some("read-only"));
        assert!(!profile.codex_approve_for_me);
        assert!(profile.mcp_config_path.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn codex_auto_profile_allows_workspace_write_but_readonly_wins() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.permission_policy.mode = PermissionPolicyMode::Auto;
        let state = AppState::new(config);

        let writable = build_adapter_profile(&state, &Provider::Codex, None, None, false, None)
            .expect("writable profile");
        assert_eq!(writable.codex_sandbox.as_deref(), Some("workspace-write"));
        assert!(writable.codex_approve_for_me);

        let readonly = build_adapter_profile(&state, &Provider::Codex, None, None, true, None)
            .expect("readonly profile");
        assert_eq!(readonly.codex_sandbox.as_deref(), Some("read-only"));
        assert!(!readonly.codex_approve_for_me);
    }

    #[test]
    fn codex_profile_folds_agent_skills_into_the_prompt() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        state.registry.replace_imported_skills(vec![ImportedSkill {
            name: String::from("specialist"),
            description: String::from("specialist agent"),
            content: String::from("AGENT_SKILL_CONTENT_MARKER"),
            kind: String::from("agent"),
            ..Default::default()
        }]);

        let profile = build_adapter_profile(&state, &Provider::Codex, None, None, false, None)
            .expect("codex profile");

        assert!(
            profile
                .append_prompt
                .as_deref()
                .is_some_and(|prompt| prompt.contains("AGENT_SKILL_CONTENT_MARKER"))
        );
        assert!(profile.agents_json.is_none());
    }
}

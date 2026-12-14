mod adapters;
mod agent_workspace;
mod atomic_write;
mod backend_handoff;
mod caller_class;
mod config;
mod cron;
mod cx_tool;
mod data_catalog;
mod data_lock;
mod deliver;
mod discord;
mod discord_bridge;
mod discord_client;
mod discord_pairing;
mod discord_telemetry;
mod factory;
mod file_locks;
mod headless_guard;
mod i18n;
mod internal_turn;
mod link_code;
mod live_reflection;
mod llm_sources;
mod maintenance;
mod mcp_bridge;
mod mcp_manifest;
mod mcp_stdio;
mod memory_db;
mod memory_distill;
mod memory_embed;
mod memory_embed_fetch;
mod memory_guidance;
mod memory_inject;
mod memory_migrate;
mod memory_reflect;
mod memory_runtime;
mod memory_store;
mod model;
mod msg_coalesce;
mod panic_guard;
mod pending_failover;
mod platform;
mod process_runner;
mod process_tree;
mod protocol;
mod provider_failover;
mod provider_guard;
mod provider_profile;
mod provider_usage;
mod registry;
mod registry_backup;
mod runtime_env;
mod runtime_loop;
mod schedule_fire;
mod schedule_script;
mod self_review;
mod server;
mod session_spawn;
mod site_settings;
mod skill_audit;
mod skill_defaults;
mod skill_learn;
mod state;
mod stream_json_host;
mod system_status;
mod system_subsystems;
mod system_updates;
mod task_memory;
mod telegram_adapter;
mod telegram_client;
mod terminal;
mod tool_defaults;
mod tool_progress;
mod tools;
mod toolsets;
#[cfg(test)]
mod upgrade_check;
mod verify_gate;
mod version;
mod web_pairing;
mod websocket;

use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use config::RuntimeConfig;
use server::Server;
use state::AppState;

fn main() {
    let mcp_stdio = env::args().any(|arg| arg == "--mcp-stdio");
    let config = parse_config();
    site_settings::init(&config);

    if mcp_stdio {
        let manifest_tools = mcp_manifest::load_manifest(config.data_dir.as_deref());
        let mut bridge_config = config.clone();
        bridge_config.data_dir = None;
        let state = Arc::new(AppState::new(bridge_config));
        if let Err(err) = mcp_stdio::run_mcp_stdio(state, manifest_tools) {
            eprintln!("CliTalkAgent MCP stdio failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    panic_guard::install_panic_log_hook(config.data_dir.as_deref());

    let data_dir_lock = match config.data_dir.as_deref() {
        Some(dir) => match data_lock::acquire(dir) {
            Ok(lock) => Some(lock),
            Err(err) => {
                eprintln!("CliTalkAgent core cannot start: {err}");
                std::process::exit(1);
            }
        },
        None => None,
    };

    let state = Arc::new(AppState::new_with_lock(config.clone(), data_dir_lock));

    state.record_system_event("CliTalkAgent core started");
    state.maintenance_tick();
    skill_defaults::sync_builtin_defaults(&state);
    let butler_sessions_created = state.registry.ensure_butler_sessions();
    if butler_sessions_created > 0 {
        state.record_system_event(format!(
            "ensured butler sessions: created={butler_sessions_created}"
        ));
    }
    if let Some(summary) = backend_handoff::process_startup_marker(&state) {
        state.record_system_event(format!(
            "processed backend restart marker: tasks={} sessions={} marker={}",
            summary.task_count,
            summary.session_count,
            summary.marker_path.display()
        ));
    }
    if config.auto_start_loop {
        let tick_state = Arc::clone(&state);
        if state
            .runtime_loop
            .start(move || crate::maintenance::run_runtime_tick(&tick_state))
        {
            state.record_system_event("runtime loop auto-started");
        }
    }

    crate::stream_json_host::spawn_idle_reaper(Arc::clone(&state));

    crate::stream_json_host::spawn_autonomous_relay(Arc::clone(&state));

    crate::memory_reflect::spawn_reflection_worker(Arc::clone(&state));

    crate::skill_audit::spawn_skill_audit_worker(Arc::clone(&state));

    if state.config.embed_enabled && state.memory_db.is_some() {
        crate::memory_embed::spawn_embed_worker(Arc::clone(&state));
    }

    let _discord_client = discord_client::start_discord_client(Arc::clone(&state));
    crate::telegram_client::start_telegram_client(Arc::clone(&state));

    if let Err(err) = Server::new(config.addr(), state).run() {
        eprintln!("CliTalkAgent core failed: {err}");
        std::process::exit(1);
    }
}

/// 啟動設定：解析一次執行資料夾（[`runtime_env`]）、讀 `config.json`，再套用環境值與命令列參數。
/// 優先序：命令列 > 程序環境變數 > 執行資料夾 `.env` > `config.json` > 預設值。
/// `config.json` 存在但讀不到或解析失敗時停止啟動，不改用預設值。
fn parse_config() -> RuntimeConfig {
    let runtime = runtime_env::init(runtime_env::RuntimeEnv::load(
        runtime_env::resolve_runtime_root(),
    ));
    let mut cli_host = None::<String>;
    let mut cli_port = None::<u16>;
    let mut cli_auth_token = None::<String>;
    let mut data_dir = Some(runtime.root().join(".clitalk-rust"));
    let mut lan = false;
    let mut no_persist = false;
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--host" => {
                if let Some(value) = args.next() {
                    cli_host = Some(value);
                }
            }
            "--port" => {
                if let Some(value) = args.next().and_then(|v| v.parse::<u16>().ok()) {
                    cli_port = Some(value);
                }
            }
            "--lan" => lan = true,
            "--auth-token" => {
                if let Some(value) = args.next() {
                    cli_auth_token = Some(value);
                }
            }
            "--data-dir" => {
                if let Some(value) = args.next() {
                    data_dir = Some(PathBuf::from(value));
                }
            }
            "--no-persist" => {
                no_persist = true;
                data_dir = None;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: clitalk-rust [--host 127.0.0.1] [--port 4318] [--lan] [--auth-token TOKEN] [--data-dir .clitalk-rust] [--no-persist] [--mcp-stdio]\n\
                     Defaults to local-only. Use --lan to listen on the local network."
                );
                std::process::exit(0);
            }
            "--mcp-stdio" => {}
            _ => {}
        }
    }

    let mut config = match RuntimeConfig::load_from_data_dir(data_dir.as_deref()) {
        Ok(loaded) => loaded.unwrap_or_default(),
        Err(err) => {
            let path = data_dir
                .as_deref()
                .map(|dir| dir.join("config.json").display().to_string())
                .unwrap_or_default();
            eprintln!(
                "CliTalkAgent cannot start: {path} could not be read ({err}). \
                 Fix the file or move it away; nothing was changed."
            );
            std::process::exit(1);
        }
    };
    config.data_dir = if no_persist { None } else { data_dir };
    if let Some(host) = cli_host {
        config.host = host;
    }
    if let Some(port) = runtime_env::var("CLITALK_PORT").and_then(|value| value.parse::<u16>().ok())
    {
        config.port = port;
    }
    if let Some(port) = cli_port {
        config.port = port;
    }
    if lan {
        config.host = String::from("0.0.0.0");
    }
    if let Some(value) = runtime_env::var("CLITALK_AUTH_TOKEN") {
        config.auth_token = Some(value);
    }
    if let Some(enabled) = runtime_env::flag("CLITALK_TERMINAL_AGENTS") {
        config.terminal_agents_enabled = enabled;
    }
    if let Some(enabled) = runtime_env::flag("CLITALK_STREAM_JSON") {
        config.stream_json_enabled = enabled;
    }
    if let Some(enabled) = runtime_env::flag("CLITALK_EMBED") {
        config.embed_enabled = enabled;
    }
    if let Some(value) = cli_auth_token.map(|value| value.trim().to_string()) {
        if !value.is_empty() {
            config.auth_token = Some(value);
        }
    }
    config.database_url = runtime_env::var("DATABASE_URL");
    config
}

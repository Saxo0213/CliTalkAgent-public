use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use encoding_rs::{BIG5, GBK, WINDOWS_1252};
use serde::Deserialize;
use serde_json::json;

use crate::adapters::{check_health, health_to_json, parse_provider};
use crate::i18n::{DEFAULT_LOCALE, translate};
use crate::model::{Provider, SessionKind, TaskKind, TaskStatus};
use crate::process_runner::{ProcessRequest, ProcessRunner};
use crate::protocol::execute_protocol_json;
use crate::registry::{CreateSession, CreateTask, session_to_json, task_to_json};
use crate::state::{AppState, escape_json};
use crate::tools::list_tools;
use crate::version::runtime_version;
use crate::websocket::{handle_websocket, websocket_accept_key};
use std::time::Duration;

const SHUTDOWN_HARD_DEADLINE: Duration = Duration::from_secs(30);

/// 判斷排水是否已超過硬性期限。
fn drain_deadline_exceeded(
    started: std::time::Instant,
    now: std::time::Instant,
    deadline: Duration,
) -> bool {
    now.saturating_duration_since(started) >= deadline
}

const INDEX_HTML: &str = include_str!("../web/index.html");
const APP_CSS: &str = include_str!("../web/app.css");
const APP_JS: &str = include_str!("../web/app.js");
const I18N_JS: &str = include_str!("../web/i18n.js");
const MARKDOWN_JS: &str = include_str!("../web/markdown.js");
const MESSAGE_RENDER_JS: &str = include_str!("../web/message-render.js");
const UTILS_JS: &str = include_str!("../web/utils.js");
const SCHEDULE_MODAL_JS: &str = include_str!("../web/schedule-modal.js");
const DATABASE_MODAL_JS: &str = include_str!("../web/database-modal.js");
const LLM_SOURCES_JS: &str = include_str!("../web/llm-sources.js");
const MODEL_CHOICES_JS: &str = include_str!("../web/model-choices.js");
const TERMINAL_JS: &str = include_str!("../web/terminal.js");
const STREAM_VIEW_JS: &str = include_str!("../web/stream-view.js");
const DESKTOP_WINDOW_JS: &str = include_str!("../web/desktop-window.js");
const PAIRING_HTML: &str = include_str!("../web/pairing.html");
const PAIRING_JS: &str = include_str!("../web/pairing.js");
const SECURITY_HEADERS: &str = "Content-Security-Policy: default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; font-src 'self' data:; connect-src 'self' ws: wss:; frame-ancestors 'none'; base-uri 'self'; object-src 'none'\r\n\
     X-Content-Type-Options: nosniff\r\n\
     Referrer-Policy: same-origin\r\n";

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 8 * 1024 * 1024;
const HTTP_READ_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ACTIVE_CONNECTIONS: usize = 128;

#[derive(Deserialize)]
struct MessageInput {
    text: Option<String>,
}

#[derive(Deserialize)]
struct SessionInput {
    name: Option<String>,
    provider: Option<Provider>,
    kind: Option<SessionKind>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TaskInput {
    title: Option<String>,
    description: Option<String>,
    butler_id: Option<String>,
    session_id: Option<String>,
    requested_by: Option<String>,
    requester_session_id: Option<String>,
    requester_agent_id: Option<String>,
    kind: Option<TaskKind>,
}

#[derive(Deserialize)]
struct TaskStatusInput {
    status: TaskStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProcessRunInput {
    program: String,
    args: Option<Vec<String>>,
    cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdapterPreviewInput {
    provider: String,
    prompt: String,
    #[serde(default)]
    system_prompt: Option<String>,
    cwd: Option<String>,
    timeout_seconds: Option<u64>,
}

pub struct Server {
    addr: SocketAddr,
    state: Arc<AppState>,
}

impl Server {
    pub fn new(addr: SocketAddr, state: Arc<AppState>) -> Self {
        Self { addr, state }
    }

    pub fn run(&self) -> std::io::Result<()> {
        let listener = TcpListener::bind(self.addr)?;
        let limiter = Arc::new(ConnectionLimiter::new(MAX_ACTIVE_CONNECTIONS));
        println!(
            "CliTalkAgent core listening on http://{}",
            listener.local_addr()?
        );

        for stream in listener.incoming() {
            match stream {
                Ok(mut stream) => {
                    let Some(permit) = ConnectionLimiter::try_acquire(&limiter) else {
                        let _ = send_error(&mut stream, 503, "server busy");
                        continue;
                    };
                    let state = Arc::clone(&self.state);
                    thread::spawn(move || {
                        let _permit = permit;
                        if let Err(err) = handle_connection(stream, state) {
                            eprintln!("connection error: {err}");
                        }
                    });
                }
                Err(err) => eprintln!("accept error: {err}"),
            }
        }

        Ok(())
    }
}

struct ConnectionLimiter {
    max: usize,
    active: Mutex<usize>,
}

struct ConnectionPermit {
    limiter: Arc<ConnectionLimiter>,
}

impl ConnectionLimiter {
    fn new(max: usize) -> Self {
        Self {
            max,
            active: Mutex::new(0),
        }
    }

    fn try_acquire(limiter: &Arc<Self>) -> Option<ConnectionPermit> {
        let mut active = limiter.active.lock().unwrap_or_else(|err| err.into_inner());
        if *active >= limiter.max {
            return None;
        }
        *active += 1;
        Some(ConnectionPermit {
            limiter: Arc::clone(limiter),
        })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        let mut active = self
            .limiter
            .active
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        *active = active.saturating_sub(1);
    }
}

/// 前端模型選單的資料：可選的 claude 模型別名，以及主 agent／工具子 agent 的預設模型。
fn model_choices_json() -> String {
    json!({
        "aliases": crate::llm_sources::MODEL_ALIASES,
        "defaultModel": crate::site_settings::default_model(),
        "subagentModel": crate::site_settings::subagent_model(),
    })
    .to_string()
}

fn handle_connection(mut stream: TcpStream, state: Arc<AppState>) -> std::io::Result<()> {
    let peer_addr = stream.peer_addr().ok();
    stream.set_read_timeout(Some(HTTP_READ_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_WRITE_TIMEOUT))?;
    let request = read_http_request(&mut stream)?;
    if request.is_empty() {
        return Ok(());
    }

    let (method, path) = parse_request_line(&request);

    if tool_progress_denied(&path, peer_addr) {
        return send_error(&mut stream, 403, "tool-progress is loopback-only");
    }

    let principal = resolve_request_principal(&request, &state);
    if is_protected_request(&method, &path) {
        match &principal {
            RequestPrincipal::None => return send_error(&mut stream, 403, "forbidden"),
            RequestPrincipal::Member(_) if is_god_only(&method, &path) => {
                return send_error(&mut stream, 403, "forbidden");
            }
            _ => {}
        }
    }

    if method == "GET"
        && (path == "/ws" || path == "/ws/terminal" || path == "/ws/stream")
        && request.to_ascii_lowercase().contains("upgrade: websocket")
    {
        return upgrade_websocket(stream, &path, &request, state, principal);
    }

    match (method.as_str(), path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            if index_request_is_allowed(&state, peer_addr, &request) {
                let cookie = format!(
                    "Set-Cookie: clitalk_token={}; HttpOnly; SameSite=Strict; Path=/\r\n",
                    state.auth_token()
                );
                return send_with_extra(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    &index_html(&state),
                    &cookie,
                );
            }
            if matches!(principal, RequestPrincipal::Member(_)) {
                return send(
                    &mut stream,
                    200,
                    "text/html; charset=utf-8",
                    &index_html(&state),
                );
            }
            send(
                &mut stream,
                200,
                "text/html; charset=utf-8",
                &web_asset("pairing.html", PAIRING_HTML),
            )
        }
        ("GET", "/pairing.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("pairing.js", PAIRING_JS),
        ),
        ("GET", "/app.css") => send(
            &mut stream,
            200,
            "text/css; charset=utf-8",
            &web_asset("app.css", APP_CSS),
        ),
        ("GET", "/app.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("app.js", APP_JS),
        ),
        ("GET", "/i18n.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("i18n.js", I18N_JS),
        ),
        ("GET", "/markdown.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("markdown.js", MARKDOWN_JS),
        ),
        ("GET", "/message-render.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("message-render.js", MESSAGE_RENDER_JS),
        ),
        ("GET", "/utils.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("utils.js", UTILS_JS),
        ),
        ("GET", "/schedule-modal.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("schedule-modal.js", SCHEDULE_MODAL_JS),
        ),
        ("GET", "/database-modal.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("database-modal.js", DATABASE_MODAL_JS),
        ),
        ("GET", "/llm-sources.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("llm-sources.js", LLM_SOURCES_JS),
        ),
        ("GET", "/model-choices.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("model-choices.js", MODEL_CHOICES_JS),
        ),
        ("GET", "/terminal.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("terminal.js", TERMINAL_JS),
        ),
        ("GET", "/desktop-window.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("desktop-window.js", DESKTOP_WINDOW_JS),
        ),
        ("GET", "/stream-view.js") => send(
            &mut stream,
            200,
            "application/javascript; charset=utf-8",
            &web_asset("stream-view.js", STREAM_VIEW_JS),
        ),
        ("GET", "/api/health") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &format!(
                "{{\"ok\":true,\"service\":\"clitalk-rust\",\"version\":\"{}\"}}",
                escape_json(&runtime_version(&state.runtime_root))
            ),
        ),
        ("POST", "/api/shutdown") => {
            if !has_confirm_header(&request) {
                return send_error(
                    &mut stream,
                    403,
                    "shutdown requires x-clitalk-confirm: 1 header",
                );
            }
            send(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                "{\"ok\":true,\"message\":\"shutdown scheduled\"}",
            )?;
            let state = Arc::clone(&state);
            thread::spawn(move || {
                let watchdog_state = Arc::clone(&state);
                thread::spawn(move || {
                    thread::sleep(SHUTDOWN_HARD_DEADLINE);
                    watchdog_state.record_system_event(format!(
                        "shutdown watchdog: hard deadline {}s reached; forcing exit regardless of open connections/turns",
                        SHUTDOWN_HARD_DEADLINE.as_secs()
                    ));
                    watchdog_state.stream_json_manager.kill_all();
                    std::process::exit(0);
                });

                state.runtime_loop.stop();
                let started = std::time::Instant::now();
                loop {
                    let active = state.active_turn_session_ids();
                    if active.is_empty() {
                        break;
                    }
                    if drain_deadline_exceeded(
                        started,
                        std::time::Instant::now(),
                        SHUTDOWN_HARD_DEADLINE,
                    ) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
                let killed = state.stream_json_manager.kill_all();
                if killed > 0 {
                    state.record_system_event(format!(
                        "shutdown: ended {killed} resident agent process tree(s)"
                    ));
                }
                thread::sleep(Duration::from_millis(150));
                std::process::exit(0);
            });
            Ok(())
        }
        ("GET", "/api/config") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &format!(
                "{{\"ok\":true,\"config\":{},\"models\":{}}}",
                state.config.to_json(),
                model_choices_json()
            ),
        ),
        ("GET", "/api/permission/policy") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &format!(
                "{{\"ok\":true,\"permission\":{}}}",
                state.permission_policy_json()
            ),
        ),
        ("GET", "/api/adapters/check") => handle_adapter_check(&mut stream, &request),
        ("GET", "/api/runtime/loop") => handle_loop_status(&mut stream, &state),
        ("GET", "/api/maintenance") => handle_maintenance_status(&mut stream, &state),
        ("GET", "/api/i18n") => handle_i18n(&mut stream, &request),
        ("GET", "/api/events") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state.events_json(),
        ),
        ("GET", "/api/sessions") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state
                .registry
                .list_sessions_json(query_bool(&request, "includeArchived")),
        ),
        ("GET", "/api/activity") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &crate::live_reflection::activity_snapshot(
                &state,
                query_bool(&request, "includeArchived"),
            )
            .to_string(),
        ),
        ("GET", path) if path.starts_with("/api/session/") && path.ends_with("/transcript") => {
            let session_id = path
                .trim_start_matches("/api/session/")
                .trim_end_matches("/transcript")
                .trim_matches('/');
            if let RequestPrincipal::Member(member_id) = &principal {
                if !member_owns_session(&state, member_id, session_id) {
                    return send_error(&mut stream, 403, "forbidden");
                }
            }
            send(
                &mut stream,
                200,
                "application/json; charset=utf-8",
                &crate::live_reflection::transcript(
                    &state,
                    session_id,
                    matches!(principal, RequestPrincipal::God),
                )
                .to_string(),
            )
        }
        ("GET", path) if path.starts_with("/api/attachment/") => {
            let filename = url_decode(
                path.trim_start_matches("/api/attachment/")
                    .trim_matches('/'),
            );
            handle_attachment_get(&mut stream, Arc::clone(&state), &filename)
        }
        ("GET", "/api/principals") => handle_principals(&mut stream, Arc::clone(&state)),
        ("GET", "/api/tasks") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state
                .registry
                .list_tasks_json(query_bool(&request, "includeArchived")),
        ),
        ("GET", "/api/butlers") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state.registry.list_butlers_json(),
        ),
        ("GET", "/api/system-subsystems") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &crate::system_subsystems::snapshot(&state.registry).to_string(),
        ),
        ("GET", "/api/skills") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state.registry.list_skills_json(),
        ),
        ("GET", "/api/mcps") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &crate::provider_profile::live_mcp_list_json(&state),
        ),
        ("GET", "/api/tools") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &serde_json::to_string(&list_tools(&state.registry, state.config.data_dir.clone()))
                .unwrap_or_else(|_| String::from("[]")),
        ),
        ("GET", "/api/database") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &crate::data_catalog::snapshot(&state).to_string(),
        ),
        ("GET", "/api/schedules") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state
                .registry
                .list_schedules_json(query_bool(&request, "includeArchived")),
        ),
        ("GET", "/api/discord/routes") => send(
            &mut stream,
            200,
            "application/json; charset=utf-8",
            &state.registry.list_discord_routes_json(),
        ),
        ("POST", path) if path.starts_with("/api/session/") && path.ends_with("/send") => {
            let session_id = path
                .trim_start_matches("/api/session/")
                .trim_end_matches("/send")
                .trim_matches('/')
                .to_string();
            if let RequestPrincipal::Member(member_id) = &principal {
                if !member_owns_session(&state, member_id, &session_id) {
                    return send_error(&mut stream, 403, "forbidden");
                }
            }
            handle_session_send(
                &mut stream,
                Arc::clone(&state),
                &session_id,
                request_body(&request),
                matches!(principal, RequestPrincipal::God),
            )
        }
        ("POST", "/api/message") => handle_message(&mut stream, &state, request_body(&request)),
        ("POST", "/api/tool-progress") => {
            handle_tool_progress(&mut stream, &state, request_body(&request))
        }
        ("POST", "/api/web-pairing/request") => {
            handle_web_pairing_request(&mut stream, &state, &request)
        }
        ("GET", "/api/web-pairing/status") => {
            handle_web_pairing_status(&mut stream, &state, &request)
        }
        ("POST", "/api/command") => {
            handle_protocol_command(&mut stream, state, request_body(&request), &request)
        }
        ("POST", "/api/adapters/preview") => {
            handle_adapter_preview(&mut stream, Arc::clone(&state), request_body(&request))
        }
        ("POST", "/api/adapters/execute") => {
            if !has_confirm_header(&request) {
                return send_error(
                    &mut stream,
                    403,
                    "adapters/execute requires x-clitalk-confirm: 1 header",
                );
            }
            handle_adapter_execute(&mut stream, state, request_body(&request))
        }
        ("POST", "/api/runtime/loop/start") => handle_loop_start(&mut stream, Arc::clone(&state)),
        ("POST", "/api/runtime/loop/stop") => handle_loop_stop(&mut stream, &state),
        ("POST", "/api/maintenance/run") => handle_maintenance_run(&mut stream, &state),
        ("POST", "/api/sessions") => {
            handle_create_session(&mut stream, &state, request_body(&request))
        }
        ("POST", path) if path.starts_with("/api/sessions/") && path.ends_with("/archive") => {
            let session_id = path
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/archive")
                .trim_matches('/');
            handle_archive_session(&mut stream, &state, session_id)
        }
        ("POST", path) if path.starts_with("/api/sessions/") && path.ends_with("/complete") => {
            let session_id = path
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/complete")
                .trim_matches('/');
            handle_complete_session(&mut stream, &state, session_id)
        }
        ("POST", "/api/tasks") => handle_create_task(&mut stream, &state, request_body(&request)),
        ("POST", "/api/process/run") => handle_process_run(&mut stream, request_body(&request)),
        ("POST", path) if path.starts_with("/api/tasks/") && path.ends_with("/status") => {
            let task_id = path
                .trim_start_matches("/api/tasks/")
                .trim_end_matches("/status")
                .trim_matches('/');
            handle_task_status(&mut stream, &state, task_id, request_body(&request))
        }
        ("GET", path) if path.starts_with("/vendor/") => handle_vendor_asset(&mut stream, path),
        _ => send_error(&mut stream, 404, "not found"),
    }
}

/// 嚴格 percent-decode：只認 `%XX`，`+` 視為字面字元。
/// 殘缺或非法 hex、`%00`、非 UTF-8 結果皆回 None。
fn strict_percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let byte = (hi * 16 + lo) as u8;
            if byte == 0 {
                return None;
            }
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 從 `/vendor/...` 請求路徑解出並驗證相對路徑；不合法回 None。
/// 先 percent-decode，再要求 `vendor/` 前綴、拒 `..`、控制字元、反斜線、冒號，
/// 並限制字元集為 `[A-Za-z0-9._/-@^]`。
fn vendor_rel_from_encoded(path: &str) -> Option<String> {
    let rel = strict_percent_decode(path.trim_start_matches('/'))?;
    let charset_ok = rel
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '/' | '-' | '@' | '^'));
    let has_forbidden = rel
        .chars()
        .any(|ch| ch.is_ascii_control() || matches!(ch, '\\' | ':'));
    if !rel.starts_with("vendor/") || rel.contains("..") || has_forbidden || !charset_ok {
        return None;
    }
    Some(rel)
}

/// 以同源方式服務 `web/vendor` 下的前端資產；路徑須經 `vendor_rel_from_encoded` 驗證，
/// 且正規化後仍在 `web/vendor` 內。
fn handle_vendor_asset(stream: &mut TcpStream, path: &str) -> std::io::Result<()> {
    let Some(rel) = vendor_rel_from_encoded(path) else {
        return send_error(stream, 400, "invalid vendor path");
    };
    let content_type = if rel.ends_with(".css") {
        "text/css; charset=utf-8"
    } else {
        "application/javascript; charset=utf-8"
    };
    for base in web_asset_dirs() {
        let vendor_root = base.join("vendor");
        let candidate = base.join(&rel);
        let (Ok(root), Ok(full)) = (vendor_root.canonicalize(), candidate.canonicalize()) else {
            continue;
        };
        if !full.starts_with(&root) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&full) {
            return send_bytes(stream, 200, content_type, &bytes);
        }
    }
    send_error(stream, 404, "vendor asset not found")
}

fn handle_maintenance_status(stream: &mut TcpStream, state: &AppState) -> std::io::Result<()> {
    let report = state.registry.maintenance();
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"maintenance\":{}}}",
            serde_json::to_string(&report).unwrap_or_else(|_| String::from("null"))
        ),
    )
}

/// 外部工具回報「目前步驟」的端點。
/// body: `{ "step": "...", "user_id": "<回合進度代碼>" }`（`user_id` 別名 `userId`）；
/// 進度只送到代碼綁定的 agent，未知或已失效的代碼回 403。
fn handle_tool_progress(
    stream: &mut TcpStream,
    state: &AppState,
    body: &str,
) -> std::io::Result<()> {
    #[derive(Deserialize)]
    struct ProgressBody {
        step: String,
        #[serde(default, alias = "userId")]
        user_id: Option<String>,
    }
    let Ok(input) = parse_json::<ProgressBody>(body) else {
        return send_error(stream, 400, "invalid tool-progress body");
    };
    let Some(agent_id) = input
        .user_id
        .as_deref()
        .and_then(crate::tool_progress::resolve)
    else {
        return send_error(stream, 403, "unknown or expired progress token");
    };
    let routed = state.apply_tool_progress(&input.step, Some(agent_id.as_str()));
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!("{{\"ok\":true,\"routed\":{routed}}}"),
    )
}

fn handle_maintenance_run(stream: &mut TcpStream, state: &AppState) -> std::io::Result<()> {
    let report = crate::maintenance::run_background_tick(state);
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"maintenance\":{}}}",
            serde_json::to_string(&report).unwrap_or_else(|_| String::from("null"))
        ),
    )
}

fn handle_adapter_preview(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    body: &str,
) -> std::io::Result<()> {
    let Ok(input) = parse_json::<AdapterPreviewInput>(body) else {
        return send_error(stream, 400, "invalid adapter preview payload");
    };
    let payload = json!({
        "kind": "adapter.preview",
        "payload": {
            "provider": input.provider,
            "prompt": input.prompt,
            "systemPrompt": input.system_prompt,
            "cwd": input.cwd,
            "timeoutSeconds": input.timeout_seconds,
        }
    });
    let response = execute_protocol_json(state, &payload.to_string());
    let status = if response["ok"].as_bool() == Some(false) {
        400
    } else {
        200
    };
    send(
        stream,
        status,
        "application/json; charset=utf-8",
        &response.to_string(),
    )
}

fn handle_adapter_execute(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    body: &str,
) -> std::io::Result<()> {
    let Ok(input) = parse_json::<AdapterPreviewInput>(body) else {
        return send_error(stream, 400, "invalid adapter execution payload");
    };
    let payload = json!({
        "kind": "adapter.execute",
        "confirm": true,
        "payload": {
            "provider": input.provider,
            "prompt": input.prompt,
            "systemPrompt": input.system_prompt,
            "cwd": input.cwd,
            "timeoutSeconds": input.timeout_seconds,
        }
    });
    let response = execute_protocol_json(state, &payload.to_string());
    let status = if response["ok"].as_bool() == Some(false) {
        400
    } else {
        200
    };
    send(
        stream,
        status,
        "application/json; charset=utf-8",
        &response.to_string(),
    )
}

fn handle_adapter_check(stream: &mut TcpStream, request: &str) -> std::io::Result<()> {
    let provider = query_value(request, "provider").unwrap_or_else(|| String::from("claude"));
    let Some(provider) = parse_provider(&provider) else {
        return send_error(stream, 400, "unknown provider");
    };
    let health = check_health(provider);
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!("{{\"ok\":true,\"adapter\":{}}}", health_to_json(&health)),
    )
}

fn handle_loop_status(stream: &mut TcpStream, state: &AppState) -> std::io::Result<()> {
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"loop\":{}}}",
            state.runtime_loop.snapshot_json()
        ),
    )
}

fn handle_loop_start(stream: &mut TcpStream, state: Arc<AppState>) -> std::io::Result<()> {
    let tick_state = Arc::clone(&state);
    let changed = state
        .runtime_loop
        .start(move || crate::maintenance::run_runtime_tick(&tick_state));
    let event = state.record_system_event(if changed {
        "runtime loop started"
    } else {
        "runtime loop already running"
    });
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"changed\":{},\"loop\":{},\"event\":{}}}",
            changed,
            state.runtime_loop.snapshot_json(),
            event.to_json()
        ),
    )
}

fn handle_loop_stop(stream: &mut TcpStream, state: &AppState) -> std::io::Result<()> {
    let changed = state.runtime_loop.stop();
    let event = state.record_system_event(if changed {
        "runtime loop stopped"
    } else {
        "runtime loop already stopped"
    });
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"changed\":{},\"loop\":{},\"event\":{}}}",
            changed,
            state.runtime_loop.snapshot_json(),
            event.to_json()
        ),
    )
}

fn handle_process_run(stream: &mut TcpStream, body: &str) -> std::io::Result<()> {
    let Ok(input) = parse_json::<ProcessRunInput>(body) else {
        return send_error(stream, 400, "invalid process payload");
    };
    let program = clean_text(input.program);
    let args = input
        .args
        .unwrap_or_default()
        .into_iter()
        .map(clean_text)
        .collect::<Vec<_>>();
    if !is_allowed_diagnostic_command(&program, &args) {
        return send_error(stream, 400, "process command is not allowed");
    }
    match ProcessRunner::run(ProcessRequest {
        program,
        args,
        cwd: input
            .cwd
            .map(clean_text)
            .filter(|value| !value.is_empty())
            .map(Into::into),
        timeout: Some(Duration::from_secs(5)),
        env: Vec::new(),
        stdin: None,
        env_remove: Vec::new(),
        env_clear: false,
    }) {
        Ok(result) => send(
            stream,
            200,
            "application/json; charset=utf-8",
            &format!(
                "{{\"ok\":true,\"code\":{},\"stdout\":\"{}\",\"stderr\":\"{}\",\"timedOut\":{}}}",
                result
                    .code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| String::from("null")),
                escape_json(&result.stdout),
                escape_json(&result.stderr),
                result.timed_out
            ),
        ),
        Err(err) => send_error(stream, 400, &format!("process failed: {err}")),
    }
}

fn is_allowed_diagnostic_command(program: &str, args: &[String]) -> bool {
    let program = program.to_ascii_lowercase();
    if program == "rustc" || program == "cargo" {
        return args.iter().any(|arg| arg == "--version" || arg == "-V");
    }
    if cfg!(windows) && program == "cmd" {
        return args.len() >= 2
            && args[0].eq_ignore_ascii_case("/c")
            && args[1].to_ascii_lowercase().starts_with("echo ");
    }
    if !cfg!(windows) && program == "sh" {
        return args.len() >= 2 && args[0] == "-c" && args[1].starts_with("echo ");
    }
    false
}

fn handle_message(stream: &mut TcpStream, state: &AppState, body: &str) -> std::io::Result<()> {
    let text = parse_json::<MessageInput>(body)
        .ok()
        .and_then(|input| input.text)
        .unwrap_or_else(|| body.trim().to_string());
    let event = state.record_user_event(text);
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!("{{\"ok\":true,\"event\":{}}}", event.to_json()),
    )
}

/// UI 對話輸入閘控。回 `Ok(())` 允許送；`Err((status, msg))` 拒絕
/// （404 找不到 session、403 非 owner 可視）。God 可送進任何 session。
fn session_send_gate(
    state: &AppState,
    session_id: &str,
    requester_is_god: bool,
) -> Result<(), (u16, &'static str)> {
    let Some(session) = state.registry.find_session(session_id) else {
        return Err((404, "session not found"));
    };
    if !requester_is_god && !crate::live_reflection::is_owner_viewable(state, &session) {
        return Err((403, "not owner-viewable"));
    }
    Ok(())
}

/// 某網頁成員是否擁有指定 session（`root_agent_id == web_user_<member_id>`）。
fn member_owns_session(state: &AppState, member_id: &str, session_id: &str) -> bool {
    let expected = crate::web_pairing::web_user_agent_id(member_id);
    state
        .registry
        .find_session(session_id)
        .and_then(|session| session.root_agent_id)
        .map(|root| root == expected)
        .unwrap_or(false)
}

/// `POST /api/web-pairing/request`，body `{"displayName":"..."}`。
/// 產生 member_id、token 與 8 碼配對碼；以 HttpOnly cookie 下發 token，JSON 回 `{code}`。
/// 僅接受 same-origin 請求。
fn handle_web_pairing_request(
    stream: &mut TcpStream,
    state: &AppState,
    request: &str,
) -> std::io::Result<()> {
    if !origin_is_allowed(request) {
        return send_error(stream, 403, "cross-origin pairing request rejected");
    }
    let body = request_body(request);
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let display_name = parsed
        .get("displayName")
        .and_then(serde_json::Value::as_str)
        .map(|s| clean_message_text(s.to_string()))
        .unwrap_or_default();
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    match store.request_code(&display_name, pairing_now_ms()) {
        Ok(crate::web_pairing::WebRequestOutcome::Issued(pending)) => {
            state.record_system_event(format!(
                "web pairing requested by \"{}\" (code {})",
                pending.display_name, pending.code
            ));
            let cookie = format!(
                "Set-Cookie: clitalk_token={}; HttpOnly; SameSite=Strict; Path=/\r\n",
                pending.token
            );
            send_with_extra(
                stream,
                200,
                "application/json; charset=utf-8",
                &json!({ "ok": true, "code": pending.code }).to_string(),
                &cookie,
            )
        }
        Ok(crate::web_pairing::WebRequestOutcome::QueueFull) => {
            send_error(stream, 503, "pairing queue is full, try again later")
        }
        Err(err) => send_error(stream, 500, &err.to_string()),
    }
}

/// `GET /api/web-pairing/status`：讀 cookie/token，回此裝置的配對狀態。
/// 已核可 → `{approved:true, sessionId, displayName}`（並確保 session 存在）；
/// 仍等待 → `{approved:false, pending:true, code}`；無此 token → `{approved:false}`。
fn handle_web_pairing_status(
    stream: &mut TcpStream,
    state: &AppState,
    request: &str,
) -> std::io::Result<()> {
    if !origin_is_allowed(request) {
        return send_error(stream, 403, "cross-origin pairing status rejected");
    }
    let Some(token) = request_token(request) else {
        return send(
            stream,
            200,
            "application/json; charset=utf-8",
            &json!({ "ok": true, "approved": false }).to_string(),
        );
    };
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    if let Some(member) = store.approved_member_by_token(&token) {
        let session = state.registry.ensure_web_user_session(
            &member.member_id,
            &member.display_name,
            crate::model::Provider::Claude,
        );
        return send(
            stream,
            200,
            "application/json; charset=utf-8",
            &json!({
                "ok": true,
                "approved": true,
                "sessionId": session.id,
                "displayName": member.display_name,
            })
            .to_string(),
        );
    }
    if let Some(pending) = store.pending_member_by_token(&token, pairing_now_ms()) {
        return send(
            stream,
            200,
            "application/json; charset=utf-8",
            &json!({ "ok": true, "approved": false, "pending": true, "code": pending.code })
                .to_string(),
        );
    }
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &json!({ "ok": true, "approved": false }).to_string(),
    )
}

/// 配對用的 wall-clock 毫秒。
fn pairing_now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// `POST /api/session/<id>/send`，body `{"text":"..."}`。
/// 閘控通過後在背景執行緒經 `execute_protocol_json` 跑一回合；回覆透過 broadcast 走 /ws/stream，
/// HTTP body 立即回 `{ok:true}`。可帶 `attachments`。
fn handle_session_send(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    session_id: &str,
    body: &str,
    requester_is_god: bool,
) -> std::io::Result<()> {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or(serde_json::Value::Null);
    let mut text = parsed
        .get("text")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .map(clean_message_text)
        .unwrap_or_default();
    let attachments = parsed
        .get("attachments")
        .filter(|value| value.is_array())
        .cloned()
        .unwrap_or_else(|| json!([]));
    let has_attachments = attachments
        .as_array()
        .map(|items| !items.is_empty())
        .unwrap_or(false);
    if text.is_empty() && !has_attachments {
        return send_error(stream, 400, "message text is required");
    }
    if text.is_empty() {
        text = String::from("請查看附件。");
    }
    if let Err((status, message)) = session_send_gate(&state, session_id, requester_is_god) {
        return send_error(stream, status, message);
    }
    let payload = json!({
        "kind": "message.send",
        "text": text,
        "payload": { "sessionId": session_id, "broadcast": true, "attachments": attachments },
    })
    .to_string();
    std::thread::spawn(move || {
        let _ = execute_protocol_json(state, &payload);
    });
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        "{\"ok\":true}",
    )
}

fn handle_protocol_command(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    body: &str,
    request: &str,
) -> std::io::Result<()> {
    let body = protocol_body_for_request(body, request, &state);
    let response = execute_protocol_json(state, &body);
    let status = if response["ok"].as_bool() == Some(false) {
        400
    } else {
        200
    };
    send(
        stream,
        status,
        "application/json; charset=utf-8",
        &response.to_string(),
    )
}

fn protocol_body_for_request(body: &str, request: &str, state: &AppState) -> String {
    if !is_agent_http_request(request) {
        return body.to_string();
    }
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
        return body.to_string();
    };
    if value.get("kind").and_then(|kind| kind.as_str()) != Some("message.send") {
        return body.to_string();
    }
    let Some(text) = value
        .get("text")
        .and_then(|text| text.as_str())
        .map(str::to_string)
    else {
        return body.to_string();
    };
    let trimmed = text.trim_start();
    if trimmed.starts_with('[') {
        return value.to_string();
    }
    let label = agent_message_label(&value, state).unwrap_or_else(|| String::from("AGENT"));
    value["text"] = serde_json::Value::String(format!("[{label}]{text}"));
    value.to_string()
}

fn agent_message_label(value: &serde_json::Value, state: &AppState) -> Option<String> {
    let session_id = value
        .get("payload")
        .and_then(|payload| payload.get("sessionId"))
        .and_then(|session_id| session_id.as_str())?;
    let session = state.registry.find_session(session_id)?;
    let butler_id = session.root_agent_id.as_deref()?;
    let butler = state.registry.find_butler(butler_id)?;
    let nick = butler.nick.trim();
    (!nick.is_empty()).then(|| nick.to_string())
}

fn is_agent_http_request(request: &str) -> bool {
    let user_agent = header(request, "user-agent")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if user_agent.contains("mozilla") || user_agent.contains("electron") {
        return false;
    }
    !request
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with("sec-fetch-"))
}

fn handle_i18n(stream: &mut TcpStream, request: &str) -> std::io::Result<()> {
    let locale = query_value(request, "locale").unwrap_or_else(|| String::from(DEFAULT_LOCALE));
    let keys = [
        "app.title",
        "status.connecting",
        "status.connected",
        "status.reconnecting",
        "status.failed",
        "butler.title",
        "butler.intro",
        "action.health",
        "composer.placeholder",
        "action.send",
        "permission.auto",
        "permission.manual",
        "registry.sessions",
        "registry.tasks",
        "registry.butlers",
        "registry.recentTasks",
        "registry.recentSessions",
        "table.source",
        "defaults.untitled",
    ];
    let messages = keys
        .iter()
        .map(|key| {
            format!(
                "\"{}\":\"{}\"",
                escape_json(key),
                escape_json(translate(&locale, key))
            )
        })
        .collect::<Vec<_>>()
        .join(",");
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"locale\":\"{}\",\"messages\":{{{}}}}}",
            escape_json(&locale),
            messages
        ),
    )
}

fn handle_create_session(
    stream: &mut TcpStream,
    state: &AppState,
    body: &str,
) -> std::io::Result<()> {
    let Ok(input) = parse_json::<SessionInput>(body) else {
        return send_error(stream, 400, "invalid session payload");
    };
    let cwd = clean_text(input.cwd.unwrap_or_else(|| String::from(".")));
    let name = clean_text(input.name.unwrap_or_else(|| String::from("Untitled")));
    let provider = input.provider.unwrap_or_else(|| {
        crate::adapters::parse_provider(&state.config.default_provider).unwrap_or_else(|| {
            state.record_system_event(format!(
                "invalid default provider '{}'; falling back to claude",
                state.config.default_provider
            ));
            Provider::Claude
        })
    });
    let kind = input.kind.unwrap_or(SessionKind::Butler);
    let session = state.registry.create_session(CreateSession {
        name,
        provider,
        kind,
        cwd,
        subsystem: None,
    });
    let event = state.record_system_event(format!("session created: {}", session.id));
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"session\":{},\"event\":{}}}",
            session_to_json(&session),
            event.to_json()
        ),
    )
}

fn handle_archive_session(
    stream: &mut TcpStream,
    state: &AppState,
    session_id: &str,
) -> std::io::Result<()> {
    match state.registry.archive_session(session_id) {
        Some(session) => {
            let event = state.record_system_event(format!("session archived: {}", session.id));
            send(
                stream,
                200,
                "application/json; charset=utf-8",
                &format!(
                    "{{\"ok\":true,\"session\":{},\"event\":{}}}",
                    session_to_json(&session),
                    event.to_json()
                ),
            )
        }
        None => send_error(stream, 404, "session not found"),
    }
}

fn handle_complete_session(
    stream: &mut TcpStream,
    state: &AppState,
    session_id: &str,
) -> std::io::Result<()> {
    match state.registry.complete_session(session_id) {
        Some(session) => {
            let event = state.record_system_event(format!("session completed: {}", session.id));
            send(
                stream,
                200,
                "application/json; charset=utf-8",
                &format!(
                    "{{\"ok\":true,\"session\":{},\"event\":{}}}",
                    session_to_json(&session),
                    event.to_json()
                ),
            )
        }
        None => send_error(stream, 404, "session not found"),
    }
}

fn handle_create_task(stream: &mut TcpStream, state: &AppState, body: &str) -> std::io::Result<()> {
    let Ok(input) = parse_json::<TaskInput>(body) else {
        return send_error(stream, 400, "invalid task payload");
    };
    let title = clean_text(input.title.unwrap_or_default());
    if title.is_empty() {
        return send_error(stream, 400, "task title is required");
    }
    let description = clean_text(input.description.unwrap_or_default());
    let butler_id = clean_text(
        input
            .butler_id
            .unwrap_or_else(|| String::from("butler_default")),
    );
    let session_id = input
        .session_id
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let requested_by = input
        .requested_by
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let requester_session_id = input
        .requester_session_id
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let requester_agent_id = input
        .requester_agent_id
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let kind = input.kind.unwrap_or(TaskKind::Chore);
    let task = match state.registry.create_task(CreateTask {
        butler_id,
        kind,
        title,
        description,
        session_id,
        requested_by,
        requester_session_id,
        requester_agent_id,
    }) {
        Ok(task) => task,
        Err(err) => return send_error(stream, 400, err.message()),
    };
    let event = state.record_system_event(format!("task created: {}", task.title));
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &format!(
            "{{\"ok\":true,\"task\":{},\"event\":{}}}",
            task_to_json(&task),
            event.to_json()
        ),
    )
}

fn handle_task_status(
    stream: &mut TcpStream,
    state: &AppState,
    task_id: &str,
    body: &str,
) -> std::io::Result<()> {
    let Ok(input) = parse_json::<TaskStatusInput>(body) else {
        return send_error(stream, 400, "invalid task status payload");
    };
    match state.registry.set_task_status(task_id, input.status) {
        Some(task) => {
            let event = state.record_system_event(format!(
                "task status: {} -> {}",
                task.title,
                task.status.as_str()
            ));
            send(
                stream,
                200,
                "application/json; charset=utf-8",
                &format!(
                    "{{\"ok\":true,\"task\":{},\"event\":{}}}",
                    task_to_json(&task),
                    event.to_json()
                ),
            )
        }
        None => send_error(stream, 404, "task not found"),
    }
}

fn read_http_request(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8192];

    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() > MAX_HTTP_HEADER_BYTES && !bytes.windows(4).any(|part| part == b"\r\n\r\n")
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "http header too large",
            ));
        }

        let Some(header_end) = header_end_offset(&bytes) else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
        let content_length = header_value(&headers, "content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        if content_length > MAX_HTTP_BODY_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "http body too large",
            ));
        }
        let body_start = header_end + 4;
        if bytes.len() >= body_start + content_length {
            break;
        }
    }

    Ok(decode_http_request(&bytes))
}

fn header_end_offset(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|part| part == b"\r\n\r\n")
}

fn decode_http_request(bytes: &[u8]) -> String {
    let Some(header_end) = header_end_offset(bytes) else {
        return String::from_utf8_lossy(bytes).to_string();
    };
    let headers = String::from_utf8_lossy(&bytes[..header_end]).to_string();
    let body = decode_http_body(&headers, bytes.get(header_end + 4..).unwrap_or_default());
    format!("{headers}\r\n\r\n{body}")
}

fn decode_http_body(headers: &str, bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let content_type = header_value(headers, "content-type").unwrap_or_default();
    let lower = content_type.to_ascii_lowercase();
    if lower.contains("utf-16le") {
        return decode_utf16_body(bytes, true);
    }
    if lower.contains("utf-16be") {
        return decode_utf16_body(bytes, false);
    }
    if bytes.starts_with(&[0xff, 0xfe]) {
        return decode_utf16_body(&bytes[2..], true);
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        return decode_utf16_body(&bytes[2..], false);
    }
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    if lower.contains("big5") || lower.contains("cp950") {
        let (text, _, _) = BIG5.decode(bytes);
        return text.into_owned();
    }
    if lower.contains("gbk") || lower.contains("gb2312") || lower.contains("cp936") {
        let (text, _, _) = GBK.decode(bytes);
        return text.into_owned();
    }
    if looks_like_big5(bytes) {
        let (text, _, _) = BIG5.decode(bytes);
        return text.into_owned();
    }
    let (text, _, _) = WINDOWS_1252.decode(bytes);
    text.into_owned()
}

fn decode_utf16_body(bytes: &[u8], little_endian: bool) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|chunk| {
            if little_endian {
                u16::from_le_bytes([chunk[0], chunk[1]])
            } else {
                u16::from_be_bytes([chunk[0], chunk[1]])
            }
        })
        .collect();
    String::from_utf16_lossy(&units)
}

fn looks_like_big5(bytes: &[u8]) -> bool {
    bytes.windows(2).any(|pair| {
        (0x81..=0xfe).contains(&pair[0])
            && ((0x40..=0x7e).contains(&pair[1]) || (0xa1..=0xfe).contains(&pair[1]))
    })
}

fn header_value(headers: &str, name: &str) -> Option<String> {
    headers.lines().find_map(|line| {
        let (left, right) = line.split_once(':')?;
        left.eq_ignore_ascii_case(name)
            .then(|| right.trim().to_string())
    })
}

fn upgrade_websocket(
    mut stream: TcpStream,
    path: &str,
    request: &str,
    state: Arc<AppState>,
    principal: RequestPrincipal,
) -> std::io::Result<()> {
    let Some(key) = header(request, "sec-websocket-key") else {
        return send_error(&mut stream, 400, "missing websocket key");
    };
    let accept = websocket_accept_key(&key);
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(response.as_bytes())?;
    if path == "/ws/terminal" {
        let cwd = query_value(request, "cwd");
        crate::terminal::handle_terminal_websocket(stream, state, cwd)
    } else if path == "/ws/stream" {
        let session_id = query_value(request, "sessionId");
        if let RequestPrincipal::Member(member_id) = &principal {
            let owns = session_id
                .as_deref()
                .map(|sid| member_owns_session(&state, member_id, sid))
                .unwrap_or(false);
            if !owns {
                let _ = crate::websocket::send_text(
                    &mut stream,
                    &json!({ "type": "error", "message": "forbidden" }).to_string(),
                );
                return Ok(());
            }
        }
        crate::stream_json_host::handle_stream_events_websocket(stream, state, session_id)
    } else {
        let ws_principal = ws_principal_for(&state, &principal);
        handle_websocket(stream, state, ws_principal)
    }
}

/// 由請求 principal 推出 WS 推播範圍。God → 全量；Member → 綁定其 session（確保存在）。
fn ws_principal_for(state: &AppState, principal: &RequestPrincipal) -> crate::state::WsPrincipal {
    match principal {
        RequestPrincipal::Member(member_id) => {
            let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
            let display = store
                .list_approved()
                .into_iter()
                .find(|m| &m.member_id == member_id)
                .map(|m| m.display_name)
                .unwrap_or_default();
            let session = state.registry.ensure_web_user_session(
                member_id,
                &display,
                crate::model::Provider::Claude,
            );
            crate::state::WsPrincipal::Member {
                session_id: session.id,
                agent_id: crate::web_pairing::web_user_agent_id(member_id),
            }
        }
        _ => crate::state::WsPrincipal::God,
    }
}

fn parse_request_line(request: &str) -> (String, String) {
    let mut parts = request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts
        .next()
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_string();
    (method, path)
}

fn query_bool(request: &str, name: &str) -> bool {
    let path = request_path_with_query(request);
    let Some((_, query)) = path.split_once('?') else {
        return false;
    };
    query.split('&').any(|part| {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        key == name && matches!(value, "1" | "true" | "yes")
    })
}

fn query_value(request: &str, name: &str) -> Option<String> {
    let path = request_path_with_query(request);
    let (_, query) = path.split_once('?')?;
    query.split('&').find_map(|part| {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        (key == name).then(|| url_decode(value))
    })
}

fn url_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &value[index + 1..index + 3];
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn request_path_with_query(request: &str) -> &str {
    request
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
}

/// `index.html` 的版本標記換成執行中的後端版本；網頁比對它決定要不要重新整理。
fn index_html(state: &AppState) -> String {
    web_asset("index.html", INDEX_HTML).replace(
        "__CLITALK_VERSION__",
        &escape_json(&runtime_version(&state.runtime_root)),
    )
}

/// 取得網頁檔內容：優先讀硬碟上的 `web/` 檔案，讀不到時回退到編譯時內嵌的副本。
fn web_asset(rel: &str, embedded: &str) -> String {
    for base in web_asset_dirs() {
        if let Ok(content) = std::fs::read_to_string(base.join(rel)) {
            return content;
        }
    }
    embedded.to_string()
}

/// 由近到遠的候選 `web/` 目錄：環境變數覆寫 → 工作目錄 → 執行檔所在位置。
fn web_asset_dirs() -> Vec<std::path::PathBuf> {
    use std::path::PathBuf;
    let mut dirs = Vec::new();
    if let Some(dir) = crate::runtime_env::var("CLITALK_WEB_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    dirs.push(PathBuf::from("web"));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            dirs.push(parent.join("web"));
            dirs.push(parent.join("../../web"));
        }
    }
    dirs
}

fn is_protected_request(method: &str, path: &str) -> bool {
    if method == "GET" && (path == "/ws" || path == "/ws/terminal" || path == "/ws/stream") {
        return true;
    }
    path.starts_with("/api/")
        && path != "/api/health"
        && path != "/api/tool-progress"
        && !path.starts_with("/api/web-pairing/")
}

/// 請求的已認證 principal：God（擁有者）、Member（已核可網頁成員）、None（無有效身分）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RequestPrincipal {
    God,
    Member(String),
    None,
}

/// 解析請求 principal：先檢查 origin，再依 token（header、query、cookie）判定：
/// god token → God；已核可 member token → Member；其餘 None。
fn resolve_request_principal(request: &str, state: &AppState) -> RequestPrincipal {
    if !origin_is_allowed(request) {
        return RequestPrincipal::None;
    }
    let Some(token) = request_token(request) else {
        return RequestPrincipal::None;
    };
    if constant_time_eq(&token, state.auth_token()) {
        return RequestPrincipal::God;
    }
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    if let Some(member) = store.approved_member_by_token(&token) {
        return RequestPrincipal::Member(member.member_id);
    }
    RequestPrincipal::None
}

/// 判斷受保護路由是否開放給成員 token（其餘為 god-only）。
fn is_member_safe(method: &str, path: &str) -> bool {
    match (method, path) {
        ("GET", "/api/config") | ("GET", "/api/i18n") => true,
        ("POST", "/api/message") => true,
        ("GET", "/ws") | ("GET", "/ws/stream") => true,
        _ => {
            (method == "POST" && path.starts_with("/api/session/") && path.ends_with("/send"))
                || (method == "GET"
                    && path.starts_with("/api/session/")
                    && path.ends_with("/transcript"))
                || (method == "GET" && path.starts_with("/api/attachment/"))
        }
    }
}

/// 受保護且非成員可用的路由為 god-only；僅在 `is_protected_request` 為真時呼叫。
fn is_god_only(method: &str, path: &str) -> bool {
    !is_member_safe(method, path)
}

/// `/api/tool-progress` 是否因非 loopback 來源而應被拒。
fn tool_progress_denied(path: &str, peer_addr: Option<SocketAddr>) -> bool {
    path == "/api/tool-progress"
        && !peer_addr
            .map(|addr| addr.ip().is_loopback())
            .unwrap_or(false)
}

fn index_request_is_allowed(
    state: &AppState,
    peer_addr: Option<SocketAddr>,
    request: &str,
) -> bool {
    if !lan_index_needs_token(&state.config.host, peer_addr) {
        return true;
    }
    request_is_authorized(request, state.auth_token())
}

fn lan_index_needs_token(host: &str, peer_addr: Option<SocketAddr>) -> bool {
    if !is_lan_host(host) {
        return false;
    }
    !peer_addr
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false)
}

fn is_lan_host(host: &str) -> bool {
    matches!(host.trim(), "0.0.0.0" | "::" | "[::]")
}

fn request_is_authorized(request: &str, expected_token: &str) -> bool {
    origin_is_allowed(request)
        && request_token(request)
            .as_deref()
            .is_some_and(|token| constant_time_eq(token, expected_token))
}

fn request_token(request: &str) -> Option<String> {
    header(request, "x-clitalk-token")
        .filter(|value| !value.trim().is_empty())
        .or_else(|| query_value(request, "token"))
        .or_else(|| cookie_value(request, "clitalk_token"))
}

/// 高風險端點的二次確認：請求須帶 `x-clitalk-confirm: 1`，否則視為未確認。
fn has_confirm_header(request: &str) -> bool {
    header(request, "x-clitalk-confirm")
        .map(|value| value.trim() == "1")
        .unwrap_or(false)
}

/// 從 `Cookie:` 標頭解析指定 cookie 值（`name=value; name2=value2`）。
fn cookie_value(request: &str, name: &str) -> Option<String> {
    let raw = header(request, "cookie")?;
    raw.split(';').find_map(|part| {
        let (key, value) = part.split_once('=')?;
        (key.trim() == name)
            .then(|| value.trim().to_string())
            .filter(|value| !value.is_empty())
    })
}

fn origin_is_allowed(request: &str) -> bool {
    let Some(origin) = header(request, "origin") else {
        return true;
    };
    if origin.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = header(request, "host") else {
        return false;
    };
    let Some(origin_host) = origin_host(&origin) else {
        return false;
    };
    hosts_match(&origin_host, &host)
}

fn origin_host(origin: &str) -> Option<String> {
    let value = origin.trim();
    let without_scheme = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))?;
    let host = without_scheme.split('/').next().unwrap_or_default().trim();
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn hosts_match(left: &str, right: &str) -> bool {
    let left = normalize_host(left);
    let right = normalize_host(right);
    left == right || localhost_alias_match(&left, &right)
}

fn normalize_host(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn localhost_alias_match(left: &str, right: &str) -> bool {
    let (left_host, left_port) = split_host_port(left);
    let (right_host, right_port) = split_host_port(right);
    left_port == right_port && is_loopback_host(left_host) && is_loopback_host(right_host)
}

fn split_host_port(value: &str) -> (&str, Option<&str>) {
    if let Some((host, port)) = value.rsplit_once(':') {
        if !host.contains(':') {
            return (host, Some(port));
        }
    }
    (value, None)
}

fn is_loopback_host(value: &str) -> bool {
    matches!(value, "localhost" | "127.0.0.1" | "::1")
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    let mut diff = left.len() ^ right.len();
    let max = left.len().max(right.len());
    for index in 0..max {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        diff |= usize::from(a ^ b);
    }
    diff == 0
}

fn send(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    send_with_extra(stream, status, content_type, body, "")
}

/// 與 `send` 相同，但額外插入呼叫端提供的標頭（每行須自帶 `\r\n`，可為空）。
fn send_with_extra(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra_headers: &str,
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        503 => "Service Unavailable",
        _ => "OK",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-cache, no-store, must-revalidate\r\n\
         {SECURITY_HEADERS}\
         {extra_headers}\
         Connection: close\r\n\r\n{body}",
        body.as_bytes().len()
    );
    stream.write_all(response.as_bytes())
}

/// `GET /api/principals`：回 `{ "<platform>:<id>": "<principalId>" }`，
/// 為各平台使用者 session 的身分對應 principal。唯讀；無記憶 DB 或查不到的身分不列入。
fn handle_principals(stream: &mut TcpStream, state: Arc<AppState>) -> std::io::Result<()> {
    let mut map = serde_json::Map::new();
    if let Some(db) = state.memory_db.as_ref() {
        for session in state.registry.list_sessions(false) {
            let Some(root) = session.root_agent_id.as_deref() else {
                continue;
            };
            let Some(identity_key) = crate::memory_runtime::identity_key_for_agent(root) else {
                continue;
            };
            if map.contains_key(&identity_key) {
                continue;
            }
            if let Some(principal) =
                crate::memory_runtime::principal_for_identity(db, &identity_key)
            {
                map.insert(identity_key, serde_json::Value::String(principal));
            }
        }
    }
    send(
        stream,
        200,
        "application/json; charset=utf-8",
        &json!({ "ok": true, "principals": map }).to_string(),
    )
}

/// 二進位回應：寫 header 後直接寫 raw bytes。
fn send_bytes(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: private, max-age=86400\r\n\
         {SECURITY_HEADERS}\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)
}

/// 由副檔名推 content-type。
fn content_type_for(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

/// `GET /api/attachment/<filename>`：回 data_dir/attachments 下的圖片原始檔。
/// 只接受單純檔名（拒 `..`、路徑分隔、磁碟代號），不存在回 404。
fn handle_attachment_get(
    stream: &mut TcpStream,
    state: Arc<AppState>,
    filename: &str,
) -> std::io::Result<()> {
    let name = filename.trim();
    if name.is_empty()
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
    {
        return send_error(stream, 400, "invalid attachment name");
    }
    let dir = state
        .config
        .data_dir
        .clone()
        .unwrap_or_else(|| std::path::PathBuf::from(".clitalk-rust"))
        .join("attachments");
    match std::fs::read(dir.join(name)) {
        Ok(bytes) => send_bytes(stream, 200, content_type_for(name), &bytes),
        Err(_) => send_error(stream, 404, "attachment not found"),
    }
}

fn send_error(stream: &mut TcpStream, status: u16, message: &str) -> std::io::Result<()> {
    send(
        stream,
        status,
        "application/json; charset=utf-8",
        &format!("{{\"ok\":false,\"error\":\"{}\"}}", escape_json(message)),
    )
}

fn header(request: &str, name: &str) -> Option<String> {
    request.lines().find_map(|line| {
        let (left, right) = line.split_once(':')?;
        left.eq_ignore_ascii_case(name)
            .then(|| right.trim().to_string())
    })
}

fn request_body(request: &str) -> &str {
    request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default()
}

fn parse_json<T: for<'de> Deserialize<'de>>(body: &str) -> Result<T, serde_json::Error> {
    serde_json::from_str(body.trim())
}

fn clean_text(value: String) -> String {
    value.trim().chars().filter(|ch| !ch.is_control()).collect()
}

/// 與 `clean_text` 相同，但保留 `\n`/`\r`/`\t`，只濾掉其他控制字元。
fn clean_message_text(value: String) -> String {
    value
        .trim()
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;

    use super::{
        RequestPrincipal, constant_time_eq, decode_http_request, drain_deadline_exceeded,
        has_confirm_header, is_god_only, is_member_safe, lan_index_needs_token,
        member_owns_session, origin_is_allowed, protocol_body_for_request, request_body,
        request_is_authorized, request_token, resolve_request_principal, session_send_gate,
        tool_progress_denied, vendor_rel_from_encoded,
    };
    use crate::config::RuntimeConfig;
    use crate::memory_store::LOCAL_PRINCIPAL;
    use crate::state::AppState;
    use std::time::Duration;

    fn state_with_mirror_db(tag: &str) -> (AppState, std::path::PathBuf) {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-send-gate-{tag}-{ms}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            database_url: Some(String::new()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        assert!(state.memory_db.is_some(), "mirror DB should be present");
        (state, dir)
    }

    /// 在 state 的 data_dir 裡建立一位已核可成員，回傳 (member_id, token)。
    fn seed_approved_member(state: &AppState, name: &str) -> (String, String) {
        let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let pending = match store.request_code(name, now).unwrap() {
            crate::web_pairing::WebRequestOutcome::Issued(p) => p,
            other => panic!("{other:?}"),
        };
        let approved = store.approve_code(&pending.code, now).unwrap().unwrap();
        (approved.member_id, approved.token)
    }

    fn req_with_token(token: &str) -> String {
        format!(
            "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nOrigin: http://127.0.0.1:4318\r\nX-CLItalk-Token: {token}\r\n\r\n{{}}"
        )
    }

    #[test]
    fn resolve_principal_distinguishes_god_member_pending_unknown() {
        let (state, dir) = state_with_mirror_db("principal");
        let god = req_with_token(state.auth_token());
        assert_eq!(
            resolve_request_principal(&god, &state),
            RequestPrincipal::God
        );
        let (member_id, token) = seed_approved_member(&state, "小安");
        let member = req_with_token(&token);
        assert_eq!(
            resolve_request_principal(&member, &state),
            RequestPrincipal::Member(member_id)
        );
        let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let pending = match store.request_code("未核可", now).unwrap() {
            crate::web_pairing::WebRequestOutcome::Issued(p) => p,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            resolve_request_principal(&req_with_token(&pending.token), &state),
            RequestPrincipal::None
        );
        assert_eq!(
            resolve_request_principal(&req_with_token("bogus"), &state),
            RequestPrincipal::None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn god_only_classification_matches_design() {
        assert!(is_member_safe("GET", "/api/config"));
        assert!(is_member_safe("GET", "/api/i18n"));
        assert!(is_member_safe("POST", "/api/message"));
        assert!(is_member_safe("GET", "/ws"));
        assert!(is_member_safe("GET", "/ws/stream"));
        assert!(is_member_safe("POST", "/api/session/sess-1/send"));
        assert!(is_member_safe("GET", "/api/session/sess-1/transcript"));
        assert!(is_member_safe("GET", "/api/attachment/x.png"));
        assert!(is_god_only("POST", "/api/command"));
        assert!(is_god_only("POST", "/api/shutdown"));
        assert!(is_god_only("GET", "/api/sessions"));
        assert!(is_god_only("POST", "/api/adapters/execute"));
        assert!(is_god_only("GET", "/ws/terminal"));
    }

    #[test]
    fn drain_deadline_helper_fires_only_after_deadline() {
        let started = std::time::Instant::now();
        let deadline = Duration::from_secs(30);
        assert!(!drain_deadline_exceeded(
            started,
            started + Duration::from_secs(29),
            deadline
        ));
        assert!(drain_deadline_exceeded(
            started,
            started + Duration::from_secs(30),
            deadline
        ));
        assert!(drain_deadline_exceeded(
            started,
            started + Duration::from_secs(120),
            deadline
        ));
        assert!(!drain_deadline_exceeded(
            started + Duration::from_secs(5),
            started,
            deadline
        ));
    }

    #[test]
    fn member_owns_session_only_matches_own_web_session() {
        let (state, dir) = state_with_mirror_db("owns");
        let session =
            state
                .registry
                .ensure_web_user_session("abc", "小安", crate::model::Provider::Claude);
        assert!(member_owns_session(&state, "abc", &session.id));
        assert!(!member_owns_session(&state, "xyz", &session.id));
        let other = state
            .registry
            .insert_session_for_test("owner butler", Some("butler_default"));
        assert!(!member_owns_session(&state, "abc", &other.id));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_progress_denied_only_for_non_loopback() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        let loopback = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000));
        let lan = Some(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)),
            5000,
        ));
        assert!(!tool_progress_denied("/api/tool-progress", loopback));
        assert!(tool_progress_denied("/api/tool-progress", lan));
        assert!(tool_progress_denied("/api/tool-progress", None));
        assert!(!tool_progress_denied("/api/health", lan));
    }

    #[test]
    fn send_gate_rejects_other_users_session() {
        let (state, dir) = state_with_mirror_db("reject");
        let session = state
            .registry
            .insert_session_for_test("別人的 TG 對話", Some("telegram_user_99"));
        let decision = session_send_gate(&state, &session.id, false);
        assert_eq!(decision, Err((403, "not owner-viewable")));
        assert_eq!(session_send_gate(&state, &session.id, true), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_gate_accepts_owner_viewable_session() {
        let (state, dir) = state_with_mirror_db("accept");
        let butler = state
            .registry
            .insert_session_for_test("系統管家", Some("butler_default"));
        assert_eq!(session_send_gate(&state, &butler.id, false), Ok(()));
        crate::memory_runtime::alias_identity(
            state.memory_db.as_ref().unwrap(),
            "telegram:7",
            LOCAL_PRINCIPAL,
        );
        let owned = state
            .registry
            .insert_session_for_test("操作者自己的 TG", Some("telegram_user_7"));
        assert_eq!(session_send_gate(&state, &owned.id, false), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_gate_rejects_missing_session() {
        let (state, dir) = state_with_mirror_db("missing");
        assert_eq!(
            session_send_gate(&state, "does-not-exist", false),
            Err((404, "session not found"))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn protected_request_requires_token() {
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nOrigin: http://127.0.0.1:4318\r\n\r\n{}";
        assert!(!request_is_authorized(request, "secret"));
    }

    #[test]
    fn protected_request_accepts_same_origin_with_token() {
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nOrigin: http://localhost:4318\r\nX-CLItalk-Token: secret\r\n\r\n{}";
        assert!(request_is_authorized(request, "secret"));
    }

    #[test]
    fn origin_check_rejects_foreign_sites() {
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nOrigin: https://example.invalid\r\nX-CLItalk-Token: secret\r\n\r\n{}";
        assert!(!origin_is_allowed(request));
    }

    #[test]
    fn request_token_prefers_header_over_query_over_cookie() {
        let all = "GET /?token=q HTTP/1.1\r\nX-CLItalk-Token: h\r\nCookie: clitalk_token=c\r\n\r\n";
        assert_eq!(request_token(all).as_deref(), Some("h"));
        let no_header = "GET /?token=q HTTP/1.1\r\nCookie: clitalk_token=c\r\n\r\n";
        assert_eq!(request_token(no_header).as_deref(), Some("q"));
    }

    #[test]
    fn cookie_alone_authorizes() {
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nOrigin: http://127.0.0.1:4318\r\nCookie: clitalk_token=secret\r\n\r\n{}";
        assert_eq!(request_token(request).as_deref(), Some("secret"));
        assert!(request_is_authorized(request, "secret"));
        assert!(!constant_time_eq("wrong", "secret"));
    }

    #[test]
    fn confirm_header_gate() {
        let with =
            "POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nX-CLItalk-Confirm: 1\r\n\r\n";
        assert!(has_confirm_header(with));
        let without = "POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1:4318\r\n\r\n";
        assert!(!has_confirm_header(without));
        let wrong =
            "POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nX-CLItalk-Confirm: yes\r\n\r\n";
        assert!(!has_confirm_header(wrong));
    }

    #[test]
    fn vendor_path_traversal_rejected() {
        let ok = |p: &str| vendor_rel_from_encoded(p);

        assert_eq!(
            ok("/vendor/codemirror/state.js").as_deref(),
            Some("vendor/codemirror/state.js")
        );
        assert_eq!(
            ok("/vendor/pkg/@lezer/common@^1.0.0").as_deref(),
            Some("vendor/pkg/@lezer/common@^1.0.0")
        );
        assert_eq!(
            ok("/vendor/pkg/@lezer/common@%5E1.0.0").as_deref(),
            Some("vendor/pkg/@lezer/common@^1.0.0")
        );

        assert!(ok("/vendor/../secret.txt").is_none());
        assert!(ok("/vendor/%2e%2e/secret").is_none());
        assert!(ok("/vendor/%2E%2E/secret").is_none());
        assert!(ok("/vendor/a\\b.js").is_none());
        assert!(ok("/vendor/a%5Cb.js").is_none());
        assert!(ok("/vendor/c%3astuff").is_none());
        assert!(ok("/vendor/a%00b.js").is_none());
        assert!(ok("/vendor/a%zzb.js").is_none());
        assert!(ok("/vendor/a%1").is_none());
        assert!(ok("/notvendor/x.js").is_none());
    }

    #[test]
    fn lan_index_requires_token_for_remote_peers_only() {
        let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 50000);
        let local = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 50000);

        assert!(lan_index_needs_token("0.0.0.0", Some(remote)));
        assert!(!lan_index_needs_token("0.0.0.0", Some(local)));
        assert!(!lan_index_needs_token("127.0.0.1", Some(remote)));
    }

    #[test]
    fn agent_http_message_send_gets_butler_name_prefix() {
        let state = Arc::new(AppState::new(RuntimeConfig::default()));
        let session = state.registry.ensure_active_butler_session();
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nUser-Agent: CLItalkCLI/1.0\r\n\r\n{}";
        let body = format!(
            r#"{{"kind":"message.send","text":"系統管家測試","payload":{{"sessionId":"{}"}}}}"#,
            session.id
        );
        let patched = protocol_body_for_request(&body, request, &state);
        assert!(patched.contains(r#""text":"[系統管家]系統管家測試""#));
    }

    #[test]
    fn browser_message_send_keeps_plain_text() {
        let state = Arc::new(AppState::new(RuntimeConfig::default()));
        let request = "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nUser-Agent: Mozilla/5.0\r\nSec-Fetch-Mode: cors\r\n\r\n{}";
        let body = r#"{"kind":"message.send","text":"使用者訊息"}"#;
        let patched = protocol_body_for_request(body, request, &state);
        assert_eq!(patched, body);
    }

    #[test]
    fn request_body_decodes_big5_cli_payloads() {
        let body = r#"{"kind":"message.send","text":"系統管家測試"}"#;
        let (encoded, _, _) = encoding_rs::BIG5.encode(body);
        let mut request = format!(
            "POST /api/command HTTP/1.1\r\nHost: 127.0.0.1:4318\r\nContent-Type: application/json; charset=cp950\r\nContent-Length: {}\r\n\r\n",
            encoded.len()
        )
        .into_bytes();
        request.extend_from_slice(&encoded);
        let decoded = decode_http_request(&request);
        assert_eq!(request_body(&decoded), body);
    }
}

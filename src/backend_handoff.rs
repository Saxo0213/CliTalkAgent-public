use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::registry::SYSTEM_BUTLER_ID;
use crate::state::AppState;

const MARKER_FILE_NAME: &str = "backend-restart-pending.json";
const ALL_RESTART_SCRIPT_NAME: &str = "restart-all.bat";
const DEFAULT_DELAY_SECONDS: u64 = 2;
const DEFAULT_GRACE_SECONDS: u64 = 300;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RestartMarker {
    scheduled_at_ms: u128,
    reason: String,
}

#[derive(Clone, Debug)]
pub struct BackendRestartRequest {
    pub delay_seconds: u64,
    pub grace_seconds: u64,
    pub reason: String,
    pub ignore_active_session_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BackendRestartSchedule {
    pub delay_seconds: u64,
    pub grace_seconds: u64,
    pub log_path: PathBuf,
    pub marker_path: PathBuf,
    pub active_sessions: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct StartupSelfCheckSummary {
    pub marker_path: PathBuf,
    pub task_count: usize,
    pub session_count: usize,
}

pub fn parse_restart_request(payload: &Value) -> BackendRestartRequest {
    let delay_seconds = payload
        .get("delaySeconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_DELAY_SECONDS)
        .clamp(1, 600);
    let grace_seconds = payload
        .get("graceSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_GRACE_SECONDS)
        .clamp(1, 3600);
    let reason = payload
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("backend restart requested")
        .to_string();
    let ignore_active_session_ids = payload
        .get("ignoreActiveSessionIds")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    BackendRestartRequest {
        delay_seconds,
        grace_seconds,
        reason,
        ignore_active_session_ids,
    }
}

pub fn schedule_backend_rebuild_restart(
    state: Arc<AppState>,
    request: BackendRestartRequest,
) -> Result<BackendRestartSchedule, String> {
    if !cfg!(windows) {
        return Err(String::from("backend restart is only available on Windows"));
    }
    let script = all_restart_script_path(&state.runtime_root);
    if !script.exists() {
        return Err(String::from("CliTalkAgent all-restart script not found"));
    }

    let marker_path = marker_path(&state);
    let log_path = log_path(&state.runtime_root);
    let active_sessions = active_turn_session_ids_for_restart(&state, &request);
    let supervisor_state = Arc::clone(&state);
    let supervisor_request = request.clone();

    thread::spawn(move || {
        run_restart_supervisor(supervisor_state, supervisor_request);
    });

    Ok(BackendRestartSchedule {
        delay_seconds: request.delay_seconds,
        grace_seconds: request.grace_seconds,
        log_path,
        marker_path,
        active_sessions,
    })
}

/// 延遲 `delay_seconds` 後在背景執行執行資料夾的 `restart-all.bat`，回傳 log 路徑。
pub fn spawn_all_restart_script(
    runtime_root: &Path,
    delay_seconds: u64,
) -> Result<PathBuf, String> {
    if !cfg!(windows) {
        return Err(String::from(
            "CliTalkAgent all-restart is only available on Windows",
        ));
    }
    let script = all_restart_script_path(runtime_root);
    if !script.exists() {
        return Err(String::from("CliTalkAgent all-restart script not found"));
    }
    let log_path = log_path(runtime_root);
    if let Some(parent) = log_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(
        &log_path,
        format!(
            "[CliTalkAgent] All-restart requested at {} after handoff; script={}\n",
            now_ms(),
            script.display()
        ),
    );
    let mut command = Command::new("cmd");
    let launch = format!(
        "ping 127.0.0.1 -n {} >nul && call \"{}\" restart-all",
        delay_seconds.saturating_add(1),
        script.display()
    );
    command
        .arg("/c")
        .arg("start")
        .arg("\"\"")
        .arg("/MIN")
        .arg("cmd")
        .arg("/c")
        .arg(launch);
    command
        .spawn()
        .map(|_| log_path)
        .map_err(|err| format!("failed to start CliTalkAgent all-restart script: {err}"))
}

pub fn process_startup_marker(state: &AppState) -> Option<StartupSelfCheckSummary> {
    let marker_path = marker_path(state);
    if !marker_path.exists() {
        return None;
    }

    let marker = fs::read_to_string(&marker_path)
        .ok()
        .and_then(|raw| serde_json::from_str::<RestartMarker>(&raw).ok())
        .unwrap_or_else(|| RestartMarker {
            scheduled_at_ms: now_ms(),
            reason: String::from("backend restarted"),
        });

    let _ = fs::remove_file(&marker_path);
    state.record_system_event(format!(
        "backend restarted; silent reload on next use, reason: {}",
        marker.reason
    ));

    Some(StartupSelfCheckSummary {
        marker_path,
        task_count: 0,
        session_count: 0,
    })
}

fn run_restart_supervisor(state: Arc<AppState>, request: BackendRestartRequest) {
    notify_butlers_for_restart(&state, &request);
    let stopped_loop = state.runtime_loop.stop();
    state.record_system_event(format!(
        "backend restart handoff waiting for active sessions; runtimeLoopStopped={stopped_loop}"
    ));

    let deadline = std::time::Instant::now() + Duration::from_secs(request.grace_seconds);
    loop {
        let active = active_turn_session_ids_for_restart(&state, &request);
        if active.is_empty() {
            break;
        }
        if std::time::Instant::now() >= deadline {
            state.record_system_event(format!(
                "backend restart aborted: active sessions did not finish within {} seconds: {}",
                request.grace_seconds,
                active.join(",")
            ));
            return;
        }
        thread::sleep(Duration::from_millis(500));
    }

    let final_marker_path = marker_path(&state);
    if let Err(err) = write_marker_path(&final_marker_path, &request.reason) {
        state.record_system_event(format!(
            "CliTalkAgent all-restart aborted: failed to write restart marker: {err}"
        ));
        return;
    }

    match spawn_all_restart_script(&state.runtime_root, request.delay_seconds) {
        Ok(path) => {
            state.record_system_event(format!(
                "CliTalkAgent all-restart launched after handoff; executable/version are expected to be prepared already; log={}",
                path.display()
            ));
        }
        Err(err) => {
            let _ = fs::remove_file(final_marker_path);
            state.record_system_event(format!("backend restart aborted: {err}"));
        }
    }
}

fn active_turn_session_ids_for_restart(
    state: &AppState,
    request: &BackendRestartRequest,
) -> Vec<String> {
    let ignored = &request.ignore_active_session_ids;
    state
        .active_turn_session_ids()
        .into_iter()
        .filter(|session_id| !ignored.iter().any(|ignored_id| ignored_id == session_id))
        .collect()
}

fn notify_butlers_for_restart(state: &AppState, request: &BackendRestartRequest) {
    let mut notified = 0usize;
    for butler in state.registry.list_butlers() {
        let Some(session) = state.registry.ensure_butler_session(&butler.id) else {
            continue;
        };
        notified += 1;
        state.record_external_agent_event(
            session.id,
            SYSTEM_BUTLER_ID,
            "系統管家通知",
            format!(
                "系統即將全體重啟。執行檔與版號應已完成準備；請結束目前手邊工作，進入待命狀態。系統會等待最多 {} 秒，待所有 active session 結束後再呼叫全部重啟。原因：{}",
                request.grace_seconds, request.reason
            ),
        );
    }
    state.record_system_event(format!(
        "backend restart handoff notified {notified} butler session(s)"
    ));
}

#[cfg(test)]
fn write_marker(state: &AppState, reason: &str) -> Result<(), String> {
    let marker_path = marker_path(state);
    write_marker_path(&marker_path, reason)
}

fn write_marker_path(marker_path: &PathBuf, reason: &str) -> Result<(), String> {
    if let Some(parent) = marker_path.parent() {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let marker = RestartMarker {
        scheduled_at_ms: now_ms(),
        reason: reason.to_string(),
    };
    let raw = serde_json::to_string_pretty(&marker).map_err(|err| err.to_string())?;
    fs::write(marker_path, raw).map_err(|err| err.to_string())
}

fn marker_path(state: &AppState) -> PathBuf {
    state
        .config
        .data_dir
        .clone()
        .unwrap_or_else(|| state.runtime_root.join(".run-data"))
        .join(MARKER_FILE_NAME)
}

fn all_restart_script_path(runtime_root: &Path) -> PathBuf {
    runtime_root.join(ALL_RESTART_SCRIPT_NAME)
}

fn log_path(runtime_root: &Path) -> PathBuf {
    runtime_root
        .join(".run-data")
        .join("backend-restart.latest.log")
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use serde_json::json;

    #[test]
    fn startup_marker_is_silent_no_self_check_no_session_reset() {
        let dir = std::env::temp_dir().join(format!("clitalk-handoff-{}", now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        state.registry.ensure_butler_sessions();
        let old_default = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("default butler session");
        state.record_agent_event(
            old_default.id.clone(),
            "butler_default",
            "user",
            "請套用新的後端重啟功能",
        );
        let events_before = state.agent_events_for_session(&old_default.id).len();
        write_marker(&state, "test restart").expect("marker written");

        let summary = process_startup_marker(&state).expect("marker processed");

        assert_eq!(summary.task_count, 0);
        assert_eq!(summary.session_count, 0);
        assert!(!summary.marker_path.exists(), "marker should be consumed");
        assert!(
            !state
                .registry
                .list_tasks()
                .iter()
                .any(|task| task.requested_by.as_deref() == Some("backend-restart")),
            "no backend-restart self-check task should be created"
        );

        let same = state
            .registry
            .find_session(&old_default.id)
            .expect("session still recorded");
        assert_ne!(
            same.status,
            crate::model::SessionStatus::Archived,
            "session must NOT be archived by a restart"
        );
        let events_after = state.agent_events_for_session(&old_default.id);
        assert_eq!(
            events_after.len(),
            events_before,
            "restart must not inject events into the conversation"
        );
        assert!(
            !events_after
                .iter()
                .any(|event| event.text.contains("自檢") || event.text.contains("重啟交接摘要")),
            "no self-check / handoff text injected into conversation"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn restart_request_clamps_waits() {
        let request = parse_restart_request(&json!({
            "delaySeconds": 9999,
            "graceSeconds": 9999,
            "reason": "upgrade"
        }));
        assert_eq!(request.delay_seconds, 600);
        assert_eq!(request.grace_seconds, 3600);
        assert_eq!(request.reason, "upgrade");
    }

    #[test]
    fn restart_request_parses_ignored_active_sessions() {
        let request = parse_restart_request(&json!({
            "ignoreActiveSessionIds": ["sess_one", "", 7, "sess_two"]
        }));
        assert_eq!(
            request.ignore_active_session_ids,
            vec![String::from("sess_one"), String::from("sess_two")]
        );
    }

    #[test]
    fn handoff_uses_the_runtime_folder_restart_script() {
        let root = Path::new("site-runtime");
        assert_eq!(all_restart_script_path(root), root.join("restart-all.bat"));
        assert_eq!(
            log_path(root),
            root.join(".run-data").join("backend-restart.latest.log")
        );
    }
}

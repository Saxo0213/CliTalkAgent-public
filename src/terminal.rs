use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::state::AppState;
use crate::websocket::{read_text_frame, send_text};
use std::path::Path;

/// shell 輸出的一段資料（stdout 或 stderr）。
pub struct TerminalChunk {
    pub stream: &'static str,
    pub text: String,
}

/// 一個正在執行的 shell 子行程。輸出透過 callback 推送，結束時呼叫 on_exit。
pub struct TerminalSession {
    child: Arc<Mutex<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    shell: &'static str,
    cwd: Option<PathBuf>,
}

impl TerminalSession {
    /// 啟動 shell 子行程；`on_output` 會被各讀取執行緒以輸出片段呼叫，
    /// `on_exit` 在子行程結束時呼叫一次。
    pub fn spawn<F, G>(cwd: Option<PathBuf>, on_output: F, on_exit: G) -> io::Result<Self>
    where
        F: Fn(TerminalChunk) + Send + Sync + 'static,
        G: FnOnce(Option<i32>) + Send + 'static,
    {
        let shell = if cfg!(windows) { "cmd" } else { "sh" };
        let mut command = Command::new(shell);
        if cfg!(windows) {
            command.arg("/Q");
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(dir) = &cwd {
            command.current_dir(dir);
        }
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "shell stdout unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "shell stderr unavailable"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "shell stdin unavailable"))?;

        let on_output: Arc<dyn Fn(TerminalChunk) + Send + Sync> = Arc::new(on_output);
        spawn_output_reader(stdout, "stdout", Arc::clone(&on_output));
        spawn_output_reader(stderr, "stderr", Arc::clone(&on_output));

        let child = Arc::new(Mutex::new(child));
        spawn_exit_monitor(Arc::clone(&child), on_exit);

        let session = Self {
            child,
            stdin: Arc::new(Mutex::new(stdin)),
            shell,
            cwd,
        };
        #[cfg(windows)]
        {
            let _ = session.write_input("chcp 65001>nul\r\n");
        }
        Ok(session)
    }

    /// 把資料寫進 shell 的 stdin（通常是一整行指令加換行）。
    pub fn write_input(&self, data: &str) -> io::Result<()> {
        let mut stdin = self.stdin.lock().unwrap_or_else(|err| err.into_inner());
        stdin.write_all(data.as_bytes())?;
        stdin.flush()
    }

    /// 結束 shell 子行程並回收。
    pub fn kill(&self) {
        let mut child = self.child.lock().unwrap_or_else(|err| err.into_inner());
        let _ = child.kill();
        let _ = child.wait();
    }

    pub fn shell_label(&self) -> &'static str {
        self.shell
    }

    pub fn cwd_label(&self) -> String {
        self.cwd
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
    }
}

fn spawn_output_reader(
    mut reader: impl Read + Send + 'static,
    stream_name: &'static str,
    on_output: Arc<dyn Fn(TerminalChunk) + Send + Sync>,
) {
    thread::spawn(move || {
        let mut buffer = [0_u8; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    let text = String::from_utf8_lossy(&buffer[..read]).to_string();
                    on_output(TerminalChunk {
                        stream: stream_name,
                        text,
                    });
                }
                Err(_) => break,
            }
        }
    });
}

fn spawn_exit_monitor<G>(child: Arc<Mutex<Child>>, on_exit: G)
where
    G: FnOnce(Option<i32>) + Send + 'static,
{
    thread::spawn(move || {
        loop {
            let status = {
                let mut guard = child.lock().unwrap_or_else(|err| err.into_inner());
                guard.try_wait()
            };
            match status {
                Ok(Some(status)) => {
                    on_exit(status.code());
                    break;
                }
                Ok(None) => thread::sleep(Duration::from_millis(250)),
                Err(_) => {
                    on_exit(None);
                    break;
                }
            }
        }
    });
}

/// 處理 `/ws/terminal` WebSocket：開 shell、把 client 輸入餵進 stdin、
/// 把 shell 輸出串流回 client。
pub fn handle_terminal_websocket(
    stream: TcpStream,
    state: Arc<AppState>,
    requested_cwd: Option<String>,
) -> io::Result<()> {
    stream.set_read_timeout(None)?;
    let mut read_stream = stream.try_clone()?;
    let write_stream = stream.try_clone()?;
    let shutdown_stream = stream;

    let (tx, rx) = mpsc::channel::<String>();
    let writer = thread::spawn(move || {
        let mut write_stream = write_stream;
        while let Ok(msg) = rx.recv() {
            if send_text(&mut write_stream, &msg).is_err() {
                break;
            }
        }
    });

    let cwd = match resolve_terminal_cwd(&state, requested_cwd) {
        Ok(cwd) => cwd,
        Err(message) => {
            let _ = tx.send(
                json!({
                    "type": "error",
                    "message": message,
                })
                .to_string(),
            );
            drop(tx);
            let _ = writer.join();
            return Ok(());
        }
    };

    let output_tx = tx.clone();
    let exit_tx = tx.clone();
    let exit_shutdown = shutdown_stream.try_clone().ok();
    let session = match TerminalSession::spawn(
        Some(cwd),
        move |chunk| {
            let _ = output_tx.send(
                json!({
                    "type": "output",
                    "stream": chunk.stream,
                    "data": chunk.text,
                })
                .to_string(),
            );
        },
        move |code| {
            let _ = exit_tx.send(
                json!({
                    "type": "exit",
                    "code": code,
                })
                .to_string(),
            );
            if let Some(stream) = &exit_shutdown {
                let _ = stream.shutdown(Shutdown::Read);
            }
        },
    ) {
        Ok(session) => session,
        Err(err) => {
            let _ = tx.send(
                json!({
                    "type": "error",
                    "message": format!("terminal failed to start: {err}"),
                })
                .to_string(),
            );
            drop(tx);
            let _ = writer.join();
            return Ok(());
        }
    };

    state.record_system_event("integrated terminal opened");
    let _ = tx.send(
        json!({
            "type": "ready",
            "shell": session.shell_label(),
            "cwd": session.cwd_label(),
        })
        .to_string(),
    );

    loop {
        match read_text_frame(&mut read_stream) {
            Ok(Some(text)) => {
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(input) = parse_terminal_input(trimmed) {
                    if session.write_input(&input).is_err() {
                        break;
                    }
                }
            }
            Ok(None) | Err(_) => break,
        }
    }

    session.kill();
    drop(tx);
    let _ = writer.join();
    Ok(())
}

/// 解析 client→server 的終端機訊息，只接受 `{"type":"input","data":"..."}`。
fn parse_terminal_input(text: &str) -> Option<String> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(Value::as_str) != Some("input") {
        return None;
    }
    value
        .get("data")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// 決定終端機的起始目錄：功能旗標須開，且只允許 `<data_dir>/agents` 底下的目錄；不符回 `Err(訊息)`。
fn resolve_terminal_cwd(state: &AppState, requested: Option<String>) -> Result<PathBuf, String> {
    if !state.config.allow_integrated_terminal {
        return Err(String::from(
            "整合終端機目前已停用；請在 config.json 設定 allowIntegratedTerminal=true 後重啟",
        ));
    }
    let Some(root) = terminal_sandbox_root(state) else {
        return Err(String::from("沒有可使用的 agent workspace 目錄"));
    };
    if let Some(requested) = requested
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        let Ok(canonical) = PathBuf::from(&requested).canonicalize() else {
            return Err(String::from("指定的目錄不存在"));
        };
        if !canonical.starts_with(&root) {
            return Err(String::from("整合終端機只能開在 agent workspace 目錄底下"));
        }
        return Ok(canonical);
    }
    Ok(root)
}

/// 整合終端機的沙箱根：`<data_dir>/agents`；沒有 data_dir 回 `None`。
fn terminal_sandbox_root(state: &AppState) -> Option<PathBuf> {
    let data_dir: &Path = state.config.data_dir.as_ref()?;
    let agents = data_dir.join("agents");
    let _ = std::fs::create_dir_all(&agents);
    agents.canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::TerminalSession;
    use crate::config::RuntimeConfig;
    use crate::state::AppState;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn terminal_session_streams_real_command_output() {
        let (tx, rx) = mpsc::channel();
        let session = TerminalSession::spawn(
            None,
            move |chunk| {
                let _ = tx.send(chunk.text);
            },
            |_code| {},
        )
        .expect("spawn shell");

        let marker = "clitalk-terminal-marker-9731";
        let command = if cfg!(windows) {
            format!("echo {marker}\r\n")
        } else {
            format!("echo {marker}\n")
        };
        session.write_input(&command).expect("write input");

        let mut collected = String::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(text) => {
                    collected.push_str(&text);
                    if collected.contains(marker) {
                        break;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        session.kill();
        assert!(
            collected.contains(marker),
            "terminal output should contain the streamed command result: {collected:?}"
        );
    }

    #[test]
    fn terminal_input_parser_accepts_only_input_messages() {
        assert_eq!(
            super::parse_terminal_input(r#"{"type":"input","data":"dir\n"}"#),
            Some(String::from("dir\n"))
        );
        assert_eq!(super::parse_terminal_input(r#"{"type":"resize"}"#), None);
        assert_eq!(super::parse_terminal_input("not json"), None);
    }

    /// 功能旗標必須開，且 cwd 只能落在 `<data_dir>/agents` 底下。
    #[test]
    fn terminal_cwd_requires_feature_flag_and_workspace_sandbox() {
        let data_dir = std::env::temp_dir().join("clitalk-terminal-policy");
        let _ = std::fs::remove_dir_all(&data_dir);
        let inside = data_dir.join("agents").join("agent_a");
        std::fs::create_dir_all(&inside).expect("agent workspace dir");
        let outside = std::env::temp_dir().join("clitalk-terminal-policy-outside");
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).expect("outside dir");

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        config.allow_integrated_terminal = false;
        let state = AppState::new(config);
        let err = super::resolve_terminal_cwd(&state, Some(inside.display().to_string()))
            .expect_err("feature flag off must reject");
        assert!(err.contains("整合終端機目前已停用"), "err={err}");

        let mut enabled = RuntimeConfig::default();
        enabled.data_dir = Some(data_dir.clone());
        enabled.allow_integrated_terminal = true;
        let state = AppState::new(enabled);
        super::resolve_terminal_cwd(&state, Some(inside.display().to_string()))
            .expect("path inside the agent workspace must be allowed");
        let err = super::resolve_terminal_cwd(&state, Some(outside.display().to_string()))
            .expect_err("path outside the agent workspace must be rejected");
        assert_eq!(err, "整合終端機只能開在 agent workspace 目錄底下");

        let missing = data_dir.join("agents").join("nope-does-not-exist");
        let err = super::resolve_terminal_cwd(&state, Some(missing.display().to_string()))
            .expect_err("missing dir must be rejected");
        assert_eq!(err, "指定的目錄不存在");

        let mut no_data = RuntimeConfig::default();
        no_data.data_dir = None;
        no_data.allow_integrated_terminal = true;
        let state = AppState::new(no_data);
        let err =
            super::resolve_terminal_cwd(&state, None).expect_err("no data_dir must be rejected");
        assert_eq!(err, "沒有可使用的 agent workspace 目錄");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&outside);
    }
}

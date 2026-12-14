use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MAX_CAPTURED_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ProcessRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub timeout: Option<Duration>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    pub stdin: Option<String>,
    pub env_clear: bool,
}

#[derive(Clone, Debug)]
pub struct ProcessResult {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

pub struct ProcessRunner;

impl ProcessRunner {
    pub fn run(request: ProcessRequest) -> io::Result<ProcessResult> {
        let mut command = Command::new(&request.program);
        command.args(&request.args);
        if request.stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        if request.env_clear {
            command.env_clear();
        }
        for key in &request.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &request.env {
            command.env(key, value);
        }
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }

        let mut child = command.spawn()?;
        write_child_stdin(child.stdin.take(), request.stdin.as_deref())?;
        let stdout = child.stdout.take().map(spawn_output_reader);
        let stderr = child.stderr.take().map(spawn_output_reader);
        let started = Instant::now();

        let (code, timed_out) = loop {
            if let Some(status) = child.try_wait()? {
                break (status.code(), false);
            }
            if request
                .timeout
                .map(|timeout| started.elapsed() >= timeout)
                .unwrap_or(false)
            {
                let _ = child.kill();
                let _ = child.wait();
                break (None, true);
            }

            std::thread::sleep(Duration::from_millis(20));
        };

        let stdout = join_output(stdout)?;
        let stderr = join_output(stderr)?;
        Ok(ProcessResult {
            code,
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
            timed_out,
            cancelled: false,
        })
    }

    #[cfg(test)]
    pub fn run_streaming<F>(request: ProcessRequest, on_line: F) -> io::Result<ProcessResult>
    where
        F: FnMut(&str),
    {
        Self::run_streaming_cancellable(request, Arc::new(AtomicBool::new(false)), on_line)
    }

    pub fn run_streaming_cancellable<F>(
        request: ProcessRequest,
        cancel: Arc<AtomicBool>,
        mut on_line: F,
    ) -> io::Result<ProcessResult>
    where
        F: FnMut(&str),
    {
        let mut command = Command::new(&request.program);
        command.args(&request.args);
        if request.stdin.is_some() {
            command.stdin(Stdio::piped());
        }
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        if request.env_clear {
            command.env_clear();
        }
        for (key, value) in &request.env {
            command.env(key, value);
        }
        if let Some(cwd) = &request.cwd {
            command.current_dir(cwd);
        }

        let mut child = command.spawn()?;
        write_child_stdin(child.stdin.take(), request.stdin.as_deref())?;
        let stderr = child.stderr.take().map(spawn_output_reader);

        let (line_tx, line_rx) = mpsc::channel::<String>();
        let stdout_handle = child.stdout.take().map(|pipe| {
            thread::spawn(move || -> io::Result<String> {
                let mut reader = BufReader::new(pipe);
                let mut full = String::new();
                let mut truncated = false;
                loop {
                    let mut line = String::new();
                    let read = reader.read_line(&mut line)?;
                    if read == 0 {
                        break;
                    }
                    append_limited_string(&mut full, &mut truncated, &line);
                    let _ = line_tx.send(line.trim_end_matches(['\n', '\r']).to_string());
                }
                Ok(full)
            })
        });

        let started = Instant::now();
        let (code, timed_out, cancelled) = loop {
            while let Ok(line) = line_rx.try_recv() {
                on_line(&line);
            }
            if let Some(status) = child.try_wait()? {
                break (status.code(), false, false);
            }
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                break (None, false, true);
            }
            if request
                .timeout
                .map(|timeout| started.elapsed() >= timeout)
                .unwrap_or(false)
            {
                let _ = child.kill();
                let _ = child.wait();
                break (None, true, false);
            }
            std::thread::sleep(Duration::from_millis(20));
        };

        let stdout = match stdout_handle {
            Some(handle) => handle
                .join()
                .map_err(|_| io::Error::new(io::ErrorKind::Other, "stdout reader panicked"))??,
            None => String::new(),
        };
        while let Ok(line) = line_rx.try_recv() {
            on_line(&line);
        }

        let stderr = join_output(stderr)?;
        Ok(ProcessResult {
            code,
            stdout,
            stderr: String::from_utf8_lossy(&stderr).to_string(),
            timed_out,
            cancelled,
        })
    }
}

fn write_child_stdin(
    stdin: Option<std::process::ChildStdin>,
    input: Option<&str>,
) -> io::Result<()> {
    let Some(input) = input else {
        return Ok(());
    };
    let Some(mut stdin) = stdin else {
        return Ok(());
    };
    stdin.write_all(input.as_bytes())?;
    stdin.flush()
}

fn append_limited_string(full: &mut String, truncated: &mut bool, chunk: &str) {
    if full.len() < MAX_CAPTURED_OUTPUT_BYTES {
        let remaining = MAX_CAPTURED_OUTPUT_BYTES - full.len();
        if chunk.len() <= remaining {
            full.push_str(chunk);
        } else {
            full.push_str(&chunk[..remaining]);
            if !*truncated {
                full.push_str("\n[clitalk: output truncated]\n");
                *truncated = true;
            }
        }
    } else if !*truncated {
        full.push_str("\n[clitalk: output truncated]\n");
        *truncated = true;
    }
}

fn spawn_output_reader<T>(mut pipe: T) -> thread::JoinHandle<io::Result<Vec<u8>>>
where
    T: Read + Send + 'static,
{
    thread::spawn(move || read_limited_output(&mut pipe))
}

fn join_output(handle: Option<thread::JoinHandle<io::Result<Vec<u8>>>>) -> io::Result<Vec<u8>> {
    match handle {
        Some(handle) => handle
            .join()
            .map_err(|_| io::Error::new(io::ErrorKind::Other, "output reader panicked"))?,
        None => Ok(Vec::new()),
    }
}

fn read_limited_output(pipe: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;

    loop {
        let read = pipe.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        if out.len() < MAX_CAPTURED_OUTPUT_BYTES {
            let remaining = MAX_CAPTURED_OUTPUT_BYTES - out.len();
            out.extend_from_slice(&buffer[..read.min(remaining)]);
            if read > remaining && !truncated {
                out.extend_from_slice(b"\n[clitalk: output truncated]\n");
                truncated = true;
            }
        } else if !truncated {
            out.extend_from_slice(b"\n[clitalk: output truncated]\n");
            truncated = true;
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{ProcessRequest, ProcessRunner};

    #[test]
    fn runs_simple_command() {
        let result = ProcessRunner::run(ProcessRequest {
            program: command_shell(),
            args: command_args("echo clitalk"),
            cwd: None,
            timeout: Some(Duration::from_secs(5)),
            env: Vec::new(),
            stdin: None,
            env_remove: Vec::new(),
            env_clear: false,
        })
        .expect("command should run");
        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert_eq!(result.code, Some(0));
        assert!(result.stdout.to_lowercase().contains("clitalk"));
    }

    #[test]
    fn streams_stdout_lines_while_running() {
        let mut lines = Vec::new();
        let result = ProcessRunner::run_streaming(
            ProcessRequest {
                program: command_shell(),
                args: command_args(if cfg!(windows) {
                    "echo first& echo second"
                } else {
                    "echo first; echo second"
                }),
                cwd: None,
                timeout: Some(Duration::from_secs(5)),
                env: Vec::new(),
                stdin: None,
                env_remove: Vec::new(),
                env_clear: false,
            },
            |line| lines.push(line.to_string()),
        )
        .expect("streaming command should run");

        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert_eq!(result.code, Some(0));
        assert!(lines.iter().any(|line| line.contains("first")));
        assert!(lines.iter().any(|line| line.contains("second")));
        assert!(result.stdout.contains("first"));
        assert!(result.stdout.contains("second"));
    }

    #[test]
    fn cancels_streaming_command() {
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_from_stream = Arc::clone(&cancel);
        let result = ProcessRunner::run_streaming_cancellable(
            ProcessRequest {
                program: python_program(),
                args: vec![
                    String::from("-c"),
                    String::from(
                        "import sys,time; print('ready', flush=True); time.sleep(5); print('late')",
                    ),
                ],
                cwd: None,
                timeout: Some(Duration::from_secs(10)),
                env: Vec::new(),
                stdin: None,
                env_remove: Vec::new(),
                env_clear: false,
            },
            cancel,
            move |line| {
                if line.contains("ready") {
                    cancel_from_stream.store(true, Ordering::Relaxed);
                }
            },
        )
        .expect("streaming command should run");

        assert!(result.cancelled);
        assert!(!result.timed_out);
        assert!(result.stdout.contains("ready"));
    }

    #[test]
    fn drains_large_output_without_blocking_child() {
        let (program, args) = large_output_command();
        let result = ProcessRunner::run(ProcessRequest {
            program,
            args,
            cwd: None,
            timeout: Some(Duration::from_secs(5)),
            env: Vec::new(),
            stdin: None,
            env_remove: Vec::new(),
            env_clear: false,
        })
        .expect("large output command should run");

        assert!(!result.timed_out);
        assert!(!result.cancelled);
        assert_eq!(result.code, Some(0));
        assert!(result.stdout.len() >= 70_000);
    }

    #[test]
    fn writes_stdin_to_child_process() {
        let result = ProcessRunner::run(ProcessRequest {
            program: python_program(),
            args: vec![
                String::from("-c"),
                String::from("import sys; sys.stdout.write(sys.stdin.read())"),
            ],
            cwd: None,
            timeout: Some(Duration::from_secs(5)),
            env: Vec::new(),
            stdin: Some(String::from("from stdin")),
            env_remove: Vec::new(),
            env_clear: false,
        })
        .expect("stdin command should run");

        assert_eq!(result.code, Some(0));
        assert_eq!(result.stdout, "from stdin");
    }

    #[test]
    fn env_clear_isolates_inherited_environment() {
        unsafe {
            std::env::set_var("CLITALK_FAKE_SECRET_ENV_TEST", "super-secret");
        }
        let (program, args) = print_env_command("CLITALK_FAKE_SECRET_ENV_TEST");

        let inherited = ProcessRunner::run(ProcessRequest {
            program: program.clone(),
            args: args.clone(),
            cwd: None,
            timeout: Some(Duration::from_secs(5)),
            env: Vec::new(),
            stdin: None,
            env_remove: Vec::new(),
            env_clear: false,
        })
        .expect("inherited run");
        assert!(
            inherited.stdout.contains("super-secret"),
            "sanity: without env_clear the secret should be inherited, got: {:?}",
            inherited.stdout
        );

        let isolated = ProcessRunner::run(ProcessRequest {
            program,
            args,
            cwd: None,
            timeout: Some(Duration::from_secs(5)),
            env: vec![(String::from("ALLOWED_VAR"), String::from("ok"))],
            stdin: None,
            env_remove: Vec::new(),
            env_clear: true,
        })
        .expect("isolated run");
        assert!(
            !isolated.stdout.contains("super-secret"),
            "env_clear must strip inherited secrets, got: {:?}",
            isolated.stdout
        );

        unsafe {
            std::env::remove_var("CLITALK_FAKE_SECRET_ENV_TEST");
        }
    }

    /// 印出某環境變數值的跨平台指令（不存在時印空）。
    fn print_env_command(var: &str) -> (String, Vec<String>) {
        if cfg!(windows) {
            (
                String::from("cmd"),
                vec![String::from("/C"), format!("echo %{var}%")],
            )
        } else {
            (
                String::from("sh"),
                vec![String::from("-c"), format!("printf '%s' \"${var}\"")],
            )
        }
    }

    fn command_shell() -> String {
        if cfg!(windows) {
            String::from("cmd")
        } else {
            String::from("sh")
        }
    }

    fn command_args(script: &str) -> Vec<String> {
        if cfg!(windows) {
            vec![String::from("/C"), String::from(script)]
        } else {
            vec![String::from("-c"), String::from(script)]
        }
    }

    fn large_output_command() -> (String, Vec<String>) {
        let program = python_program();
        if cfg!(windows) {
            (
                program,
                vec![
                    String::from("-c"),
                    String::from("import sys; sys.stdout.write('x' * 70000)"),
                ],
            )
        } else {
            (
                program,
                vec![
                    String::from("-c"),
                    String::from("print('x' * 70000, end='')"),
                ],
            )
        }
    }

    fn python_program() -> String {
        if cfg!(windows) {
            String::from("python")
        } else {
            String::from("python3")
        }
    }
}

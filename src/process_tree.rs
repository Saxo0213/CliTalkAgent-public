/// 結束 `pid` 與它所有子孫行程（Windows 以 `taskkill /T /F`）。行程已經不在時安靜略過。
#[cfg(windows)]
pub fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status();
}

/// 非 Windows：不做事。
#[cfg(not(windows))]
pub fn kill_tree(_pid: u32) {}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn alive(pid: u32) -> bool {
        let output = Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
            .expect("tasklist");
        String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
    }

    #[test]
    fn kills_the_child_and_its_grandchild() {
        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 60 127.0.0.1 >NUL"])
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn");
        let parent = child.id();
        let deadline = Instant::now() + Duration::from_secs(10);
        let grandchild = loop {
            let output = Command::new("wmic")
                .args([
                    "process",
                    "where",
                    &format!("ParentProcessId={parent}"),
                    "get",
                    "ProcessId",
                ])
                .output()
                .expect("wmic");
            let found = String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| line.trim().parse::<u32>().ok())
                .next();
            if let Some(pid) = found {
                break pid;
            }
            assert!(Instant::now() < deadline, "grandchild never appeared");
            std::thread::sleep(Duration::from_millis(200));
        };

        kill_tree(parent);
        let _ = child.wait();
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(grandchild) {
            assert!(
                Instant::now() < deadline,
                "grandchild {grandchild} survived"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}

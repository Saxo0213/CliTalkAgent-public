use std::io::Write;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::sync::Arc;

use crate::state::AppState;

/// 安裝行程層級 panic hook：每次 panic 在 `<data_dir>/panic.log` 追加時間戳、位置與 backtrace，
/// 並續行原本的預設 hook。
pub fn install_panic_log_hook(data_dir: Option<&Path>) {
    let log_path = data_dir.map(|dir| dir.join("panic.log"));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(path) = log_path.as_deref() {
            append_panic_entry(path, &format_panic_entry(info));
        }
        previous(info);
    }));
}

fn format_panic_entry(info: &std::panic::PanicHookInfo<'_>) -> String {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or(0);
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>").to_string();
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| String::from("<unknown>"));
    let message = panic_payload_message(info.payload());
    let backtrace = std::backtrace::Backtrace::force_capture();
    format!(
        "=== panic @ {now_ms} (epoch ms) ===\nthread: {thread_name}\nlocation: {location}\nmessage: {message}\nbacktrace:\n{backtrace}\n\n"
    )
}

fn append_panic_entry(path: &Path, entry: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(entry.as_bytes());
    }
}

/// 包住背景迴圈一輪迭代的本體：捕捉 panic，印日誌並記一筆系統事件後回傳 `None`；
/// 正常結束回傳 `Some(body 的回傳值)`。
pub fn guard_iteration<F, R>(state: &Arc<AppState>, name: &str, body: F) -> Option<R>
where
    F: FnOnce() -> R,
{
    match std::panic::catch_unwind(AssertUnwindSafe(body)) {
        Ok(value) => Some(value),
        Err(payload) => {
            let detail = panic_payload_message(&payload);
            eprintln!("[panic_guard] background loop '{name}' iteration panicked: {detail}");
            state.record_system_event(format!(
                "⚠️ 背景工作 {name} 發生未預期錯誤已跳過本輪（詳見伺服器日誌）"
            ));
            None
        }
    }
}

/// 從 panic payload 取出可讀訊息（`&str` 或 `String`），其他型別回固定字串。
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        String::from("<non-string panic payload>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn test_state() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        Arc::new(AppState::new(config))
    }

    #[test]
    fn guard_iteration_runs_body_and_returns_value_when_no_panic() {
        let state = test_state();
        let result = guard_iteration(&state, "test_loop", || 42);
        assert_eq!(result, Some(42));
    }

    #[test]
    fn guard_iteration_catches_panic_returns_none_and_records_event() {
        let state = test_state();

        let result = guard_iteration(&state, "test_loop", || -> u32 {
            panic!("boom");
        });

        assert_eq!(result, None);
        assert!(
            state.events_json().contains("背景工作 test_loop"),
            "expected system event to be recorded, got: {}",
            state.events_json()
        );
    }

    #[test]
    fn append_panic_entry_creates_missing_dir_and_appends() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-panic-log-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("panic.log");

        append_panic_entry(&path, "first\n");
        append_panic_entry(&path, "second\n");

        let contents = std::fs::read_to_string(&path).expect("panic log should exist");
        assert_eq!(contents, "first\nsecond\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installed_hook_writes_panic_details_to_the_log_file() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-panic-hook-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|value| value.as_nanos())
                .unwrap_or(0)
        ));

        install_panic_log_hook(Some(&dir));
        let _ = std::panic::catch_unwind(|| panic!("panic-hook-marker"));
        let _ = std::panic::take_hook();

        let contents =
            std::fs::read_to_string(dir.join("panic.log")).expect("panic log should exist");
        assert!(
            contents.contains("panic-hook-marker"),
            "panic message must be logged, got: {contents}"
        );
        assert!(
            contents.contains("panic_guard.rs"),
            "panic location must be logged, got: {contents}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn guard_iteration_after_panic_still_runs_next_call() {
        let state = test_state();
        let ran_second = Arc::new(AtomicBool::new(false));

        let _ = guard_iteration(&state, "test_loop", || {
            panic!("first iteration panics");
        });

        let ran_second_clone = Arc::clone(&ran_second);
        let second = guard_iteration(&state, "test_loop", move || {
            ran_second_clone.store(true, Ordering::SeqCst);
            "ok"
        });

        assert!(
            ran_second.load(Ordering::SeqCst),
            "second iteration must still run"
        );
        assert_eq!(second, Some("ok"));
    }
}

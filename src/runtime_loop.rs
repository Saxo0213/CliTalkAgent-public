use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub struct RuntimeLoop {
    inner: Arc<LoopInner>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Default)]
struct LoopInner {
    running: AtomicBool,
    ticks: AtomicU64,
    last_tick_ms: AtomicU64,
}

#[derive(Clone, Debug)]
pub struct LoopSnapshot {
    pub running: bool,
    pub ticks: u64,
    pub last_tick_ms: u64,
}

impl RuntimeLoop {
    pub fn start<F>(&self, tick: F) -> bool
    where
        F: Fn() + Send + 'static,
    {
        if self.inner.running.swap(true, Ordering::SeqCst) {
            return false;
        }

        let inner = Arc::clone(&self.inner);
        let handle = thread::spawn(move || {
            while inner.running.load(Ordering::SeqCst) {
                tick();
                inner.ticks.fetch_add(1, Ordering::SeqCst);
                inner.last_tick_ms.store(now_ms(), Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1000));
            }
        });
        *self.lock_handle() = Some(handle);
        true
    }

    pub fn stop(&self) -> bool {
        if !self.inner.running.swap(false, Ordering::SeqCst) {
            return false;
        }
        if let Some(handle) = self.lock_handle().take() {
            let _ = handle.join();
        }
        true
    }

    pub fn snapshot(&self) -> LoopSnapshot {
        LoopSnapshot {
            running: self.inner.running.load(Ordering::SeqCst),
            ticks: self.inner.ticks.load(Ordering::SeqCst),
            last_tick_ms: self.inner.last_tick_ms.load(Ordering::SeqCst),
        }
    }

    pub fn snapshot_json(&self) -> String {
        let snapshot = self.snapshot();
        format!(
            "{{\"running\":{},\"ticks\":{},\"lastTickMs\":{}}}",
            snapshot.running, snapshot.ticks, snapshot.last_tick_ms
        )
    }

    fn lock_handle(&self) -> MutexGuard<'_, Option<JoinHandle<()>>> {
        self.handle
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for RuntimeLoop {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::RuntimeLoop;

    #[test]
    fn starts_and_stops_loop() {
        let runtime_loop = RuntimeLoop::default();
        assert!(runtime_loop.start(|| {}));
        assert!(!runtime_loop.start(|| {}));
        std::thread::sleep(Duration::from_millis(30));
        assert!(runtime_loop.snapshot().running);
        assert!(runtime_loop.stop());
        assert!(!runtime_loop.snapshot().running);
    }

    /// tick 以 `panic_guard::guard_iteration` 包住時，tick panic 一次不會讓迴圈停止，後續 tick 持續執行。
    #[test]
    fn tick_panic_does_not_kill_the_loop_when_guarded() {
        use crate::config::RuntimeConfig;
        use crate::panic_guard::guard_iteration;
        use crate::state::AppState;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicU64, Ordering};

        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let runtime_loop = RuntimeLoop::default();
        let call_count = Arc::new(AtomicU64::new(0));
        let guard_state = Arc::clone(&state);
        let counter = Arc::clone(&call_count);

        assert!(runtime_loop.start(move || {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            guard_iteration(&guard_state, "runtime_tick_test", || {
                if n == 0 {
                    panic!("simulated first-tick panic");
                }
            });
        }));

        std::thread::sleep(Duration::from_millis(2500));
        assert!(runtime_loop.stop());

        let ticks = runtime_loop.snapshot().ticks;
        assert!(
            ticks >= 2,
            "loop must keep ticking past the panicking iteration, got ticks={ticks}"
        );
        assert!(
            call_count.load(Ordering::SeqCst) >= 2,
            "tick closure must still be invoked again after a panic"
        );
        assert!(
            state.events_json().contains("背景工作 runtime_tick_test"),
            "panic should be recorded as a system event, got: {}",
            state.events_json()
        );
    }
}

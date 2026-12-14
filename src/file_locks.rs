use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::discord_telemetry::now_ms;

pub const STALE_LOCK_TTL_MS: u128 = 15 * 60 * 1000;

/// 一筆檔案鎖：哪個正規化路徑、被哪個 session 持有、何時上的、人類可讀標籤。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct FileLock {
    pub path: String,
    pub session_id: String,
    #[serde(default)]
    pub label: Option<String>,
    pub acquired_at: u128,
}

/// 上鎖結果：成功（含同 session 刷新）或已被別的 session 持有。
pub enum AcquireOutcome {
    Acquired(FileLock),
    Held(FileLock),
}

/// 正規化路徑當鎖 key：去頭尾空白、反斜線轉斜線。
pub fn normalize_path(path: &str) -> String {
    path.trim().replace('\\', "/")
}

/// 檔案鎖的持久化 store：記憶體 `Vec<FileLock>` ＋ `<data_dir>/file_locks.json`。
pub struct FileLockStore {
    inner: Mutex<Vec<FileLock>>,
    path: Option<PathBuf>,
}

impl FileLockStore {
    pub fn with_data_dir(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|dir| dir.join("file_locks.json"));
        let locks = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|raw| serde_json::from_str::<Vec<FileLock>>(&raw).ok())
            .unwrap_or_default();
        Self {
            inner: Mutex::new(locks),
            path,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<FileLock>> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn persist(&self, locks: &[FileLock]) {
        if let Some(path) = &self.path {
            if let Ok(raw) = serde_json::to_string_pretty(locks) {
                let _ = std::fs::write(path, raw);
            }
        }
    }

    /// 上鎖。原本沒人鎖、或同一 session 已持有（視為刷新）→ `Acquired`；被別人鎖→ `Held`。
    pub fn acquire(
        &self,
        raw_path: &str,
        session_id: &str,
        label: Option<String>,
    ) -> AcquireOutcome {
        let key = normalize_path(raw_path);
        let mut locks = self.lock();
        if let Some(existing) = locks.iter_mut().find(|lock| lock.path == key) {
            if existing.session_id != session_id {
                return AcquireOutcome::Held(existing.clone());
            }
            existing.acquired_at = now_ms();
            existing.label = label.or_else(|| existing.label.clone());
            let refreshed = existing.clone();
            self.persist(&locks);
            return AcquireOutcome::Acquired(refreshed);
        }
        let lock = FileLock {
            path: key,
            session_id: session_id.to_string(),
            label,
            acquired_at: now_ms(),
        };
        locks.push(lock.clone());
        self.persist(&locks);
        AcquireOutcome::Acquired(lock)
    }

    /// 查某檔目前的鎖（None＝沒人鎖）。
    pub fn check(&self, raw_path: &str) -> Option<FileLock> {
        let key = normalize_path(raw_path);
        self.lock().iter().find(|lock| lock.path == key).cloned()
    }

    /// 解鎖：只有持鎖的 session 能解（不能搶解別人的）。回是否真的解了一把。
    pub fn release(&self, raw_path: &str, session_id: &str) -> bool {
        let key = normalize_path(raw_path);
        let mut locks = self.lock();
        let before = locks.len();
        locks.retain(|lock| !(lock.path == key && lock.session_id == session_id));
        let changed = locks.len() != before;
        if changed {
            self.persist(&locks);
        }
        changed
    }

    /// 把 `is_stale(&lock)==true` 的鎖全部放掉，回被回收的鎖清單。
    pub fn reap<F>(&self, is_stale: F) -> Vec<FileLock>
    where
        F: Fn(&FileLock) -> bool,
    {
        let mut locks = self.lock();
        let mut reaped = Vec::new();
        locks.retain(|lock| {
            if is_stale(lock) {
                reaped.push(lock.clone());
                false
            } else {
                true
            }
        });
        if !reaped.is_empty() {
            self.persist(&locks);
        }
        reaped
    }

    pub fn list(&self) -> Vec<FileLock> {
        self.lock().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_then_held_by_other_session() {
        let store = FileLockStore::with_data_dir(None);
        match store.acquire("src/a.rs", "sess_A", Some("A".into())) {
            AcquireOutcome::Acquired(lock) => assert_eq!(lock.session_id, "sess_A"),
            _ => panic!("first acquire should succeed"),
        }
        match store.acquire("src\\a.rs", "sess_B", None) {
            AcquireOutcome::Held(existing) => assert_eq!(existing.session_id, "sess_A"),
            _ => panic!("expected Held by sess_A"),
        }
        assert!(matches!(
            store.acquire("src/a.rs", "sess_A", None),
            AcquireOutcome::Acquired(_)
        ));
    }

    #[test]
    fn normalize_matches_backslash_and_slash() {
        let store = FileLockStore::with_data_dir(None);
        store.acquire("d:\\proj\\x.rs", "s1", None);
        assert!(store.check("d:/proj/x.rs").is_some(), "正反斜線應指同一鎖");
    }

    #[test]
    fn release_only_by_holder() {
        let store = FileLockStore::with_data_dir(None);
        store.acquire("f.rs", "owner", None);
        assert!(!store.release("f.rs", "intruder"), "非持鎖者不能解");
        assert!(store.check("f.rs").is_some());
        assert!(store.release("f.rs", "owner"));
        assert!(store.check("f.rs").is_none());
    }

    #[test]
    fn reap_removes_stale_only() {
        let store = FileLockStore::with_data_dir(None);
        store.acquire("keep.rs", "live", None);
        store.acquire("drop.rs", "dead", None);
        let reaped = store.reap(|lock| lock.session_id == "dead");
        assert_eq!(reaped.len(), 1);
        assert_eq!(reaped[0].path, "drop.rs");
        assert!(store.check("keep.rs").is_some());
        assert!(store.check("drop.rs").is_none());
    }
}

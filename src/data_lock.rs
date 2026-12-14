use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;

use fs2::FileExt;

/// 已取得的資料目錄獨佔鎖。持有此值即持有鎖；drop（含程序結束）時 OS 釋放鎖。
#[derive(Debug)]
pub struct DataDirLock {
    _file: File,
}

/// 對 `data_dir/clitalk.lock` 取 OS 獨佔鎖。
///
/// 成功回傳 [`DataDirLock`]；鎖已被另一隻後端持有時回傳 `Err`，訊息含 data_dir。
pub fn acquire(data_dir: &Path) -> Result<DataDirLock, String> {
    fs::create_dir_all(data_dir).map_err(|err| {
        format!(
            "failed to create data directory {}: {err}",
            data_dir.display()
        )
    })?;
    let lock_path = data_dir.join("clitalk.lock");
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| format!("failed to open lock file {}: {err}", lock_path.display()))?;

    file.try_lock_exclusive().map_err(|_| {
        format!(
            "another CliTalkAgent backend is already running for data directory {} \
             (lock file {} is held). Refusing to start to avoid corrupting shared state.",
            data_dir.display(),
            lock_path.display()
        )
    })?;

    let _ = (|| -> std::io::Result<()> {
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        file.flush()
    })();

    Ok(DataDirLock { _file: file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_acquire_same_dir_is_refused() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-lock-test-{}-{}",
            std::process::id(),
            now_nanos()
        ));
        let _first = acquire(&dir).expect("first acquire should succeed");
        let second = acquire(&dir);
        assert!(
            second.is_err(),
            "second acquire on a locked dir must be refused"
        );
        let msg = second.unwrap_err();
        assert!(
            msg.contains(&dir.display().to_string()),
            "error message must name the data_dir, got: {msg}"
        );
        drop(_first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn releases_on_drop_allowing_reacquire() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-lock-drop-{}-{}",
            std::process::id(),
            now_nanos()
        ));
        {
            let _lock = acquire(&dir).expect("acquire should succeed");
        }
        let again = acquire(&dir);
        assert!(again.is_ok(), "lock should be re-acquirable after drop");
        drop(again);
        let _ = fs::remove_dir_all(&dir);
    }

    fn now_nanos() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }
}

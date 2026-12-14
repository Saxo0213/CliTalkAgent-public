use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 依目標 `path` 產生同目錄、獨一無二的暫存檔路徑（檔名嵌入 pid 與遞增計數）。
pub fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clitalk".to_string());
    let tmp_name = format!(".{file_name}.{pid}.{seq}.tmp");
    match path.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

/// 把 `bytes` 原子且耐當機地寫入 `path`：寫獨一暫存檔、`sync_all` 落盤、再 rename 覆蓋目標。
/// 任何一步失敗都保留目標原檔並清掉暫存檔；僅當 Windows fallback 已移除目標而第二次 rename 失敗時，
/// 暫存檔會保留作為唯一完整副本。
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let tmp = unique_tmp_path(path);
    if let Err(err) = write_tmp_durable(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            if path.exists() && fs::remove_file(path).is_ok() {
                return fs::rename(&tmp, path);
            }
            let _ = fs::remove_file(&tmp);
            Err(rename_err)
        }
    }
}

/// 寫暫存檔並 fsync。
fn write_tmp_durable(tmp: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create(tmp)?;
    file.write_all(bytes)?;
    #[cfg(test)]
    test_fail_point()?;
    file.sync_all()
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_NEXT_TMP_WRITE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn test_fail_point() -> io::Result<()> {
    if FAIL_NEXT_TMP_WRITE.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("simulated tmp write failure"));
    }
    Ok(())
}

/// 掃掉 `path` 所在目錄中屬於該目標檔的孤兒暫存檔（`.{檔名}.{pid}.{seq}.tmp`），回傳刪除數。
/// 須在任何寫者啟動前呼叫。
pub fn cleanup_orphan_tmps(path: &Path) -> usize {
    let Some(file_name) = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return 0;
    };
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let Ok(entries) = fs::read_dir(parent) else {
        return 0;
    };
    let prefix = format!(".{file_name}.");
    let mut removed = 0;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix)
            && name.ends_with(".tmp")
            && fs::remove_file(entry.path()).is_ok()
        {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-atomic-write-{tag}-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn list_tmp_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect()
    }

    #[test]
    fn write_atomic_creates_then_replaces_content() {
        let dir = temp_dir("replace");
        let target = dir.join("registry.json");
        write_atomic(&target, b"{\"v\":1}").expect("first write");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"v\":1}");
        write_atomic(&target, b"{\"v\":2}").expect("overwrite");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"v\":2}");
        assert!(list_tmp_files(&dir).is_empty(), "no tmp residue");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_tmp_write_keeps_original_and_leaves_no_tmp() {
        let dir = temp_dir("fail");
        let target = dir.join("registry.json");
        write_atomic(&target, b"original").expect("seed write");

        FAIL_NEXT_TMP_WRITE.with(|flag| flag.set(true));
        let err = write_atomic(&target, b"replacement").expect_err("injected failure");
        assert!(err.to_string().contains("simulated tmp write failure"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
        assert!(list_tmp_files(&dir).is_empty(), "tmp must be cleaned up");
        write_atomic(&target, b"recovered").expect("write after failure");
        assert_eq!(fs::read_to_string(&target).unwrap(), "recovered");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cleanup_orphan_tmps_removes_only_matching_files() {
        let dir = temp_dir("orphan");
        let target = dir.join("registry.json");
        fs::write(&target, "{}").unwrap();
        fs::write(dir.join(".registry.json.123.0.tmp"), "orphan").unwrap();
        fs::write(dir.join(".registry.json.456.7.tmp"), "orphan").unwrap();
        fs::write(dir.join(".config.json.123.0.tmp"), "other").unwrap();
        fs::write(dir.join("registry.json.bak-manual"), "backup").unwrap();

        let removed = cleanup_orphan_tmps(&target);
        assert_eq!(removed, 2);
        assert!(target.exists());
        assert!(dir.join(".config.json.123.0.tmp").exists());
        assert!(dir.join("registry.json.bak-manual").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tmp_paths_are_unique_per_call() {
        let target = Path::new("/data/registry.json");
        let a = unique_tmp_path(target);
        let b = unique_tmp_path(target);
        assert_ne!(a, b, "consecutive tmp paths must differ");
        assert_eq!(a.parent(), target.parent());
        assert_eq!(b.parent(), target.parent());
    }

    #[test]
    fn tmp_name_embeds_pid() {
        let p = unique_tmp_path(Path::new("/data/config.json"));
        let name = p.file_name().unwrap().to_string_lossy();
        assert!(name.contains(&std::process::id().to_string()));
        assert!(name.ends_with(".tmp"));
    }
}

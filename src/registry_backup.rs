use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const AUTO_BACKUP_PREFIX: &str = "registry.json.bak-auto-";
pub const AUTO_BACKUP_KEEP: usize = 10;
pub const AUTO_BACKUP_INTERVAL_MS: u64 = 6 * 60 * 60 * 1000;

/// 立即備份 registry.json 到同目錄的 `registry.json.bak-auto-<YYYYMMDD-HHMM>`（`tz_offset_min` 為相對 UTC 的分鐘偏移），
/// 並輪替舊份。檔案不存在回 `Ok(None)`；同一分鐘內重複備份會覆蓋同名檔。
pub fn backup_now(registry_path: &Path, tz_offset_min: i32) -> io::Result<Option<PathBuf>> {
    if !registry_path.is_file() {
        return Ok(None);
    }
    let epoch_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default();
    let label = timestamp_label(epoch_secs, tz_offset_min);
    let backup = registry_path.with_file_name(format!("{AUTO_BACKUP_PREFIX}{label}"));
    fs::copy(registry_path, &backup)?;
    let _ = rotate(registry_path);
    Ok(Some(backup))
}

/// 只保留最近 [`AUTO_BACKUP_KEEP`] 份自動備份（僅認自動備份前綴），回傳被刪除的路徑。
pub fn rotate(registry_path: &Path) -> io::Result<Vec<PathBuf>> {
    let Some(dir) = registry_path.parent() else {
        return Ok(Vec::new());
    };
    let mut autos: Vec<PathBuf> = fs::read_dir(dir)?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(AUTO_BACKUP_PREFIX)
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    autos.sort();
    autos.reverse();
    let mut removed = Vec::new();
    for stale in autos.into_iter().skip(AUTO_BACKUP_KEEP) {
        if fs::remove_file(&stale).is_ok() {
            removed.push(stale);
        }
    }
    Ok(removed)
}

/// epoch 秒加時區偏移（分）轉成 `YYYYMMDD-HHMM`。
fn timestamp_label(epoch_secs: i64, tz_offset_min: i32) -> String {
    let local = epoch_secs + i64::from(tz_offset_min) * 60;
    let days = local.div_euclid(86_400);
    let secs_of_day = local.rem_euclid(86_400);
    let (year, month, day) = crate::cron::civil_from_days(days);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-registry-backup-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or_default()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn timestamp_label_uses_local_offset() {
        assert_eq!(timestamp_label(1_704_067_200, 0), "20240101-0000");
        assert_eq!(timestamp_label(1_704_067_200, 480), "20240101-0800");
    }

    #[test]
    fn backup_now_skips_when_registry_missing() {
        let dir = temp_dir("missing");
        let result = backup_now(&dir.join("registry.json"), 480).expect("no-op");
        assert!(result.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn backup_now_copies_registry_content() {
        let dir = temp_dir("copy");
        let registry = dir.join("registry.json");
        fs::write(&registry, "{\"projects\":[]}").unwrap();
        let backup = backup_now(&registry, 480)
            .expect("backup ok")
            .expect("backup created");
        assert!(
            backup
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(AUTO_BACKUP_PREFIX)
        );
        assert_eq!(
            fs::read_to_string(&backup).unwrap(),
            "{\"projects\":[]}",
            "backup must be a byte-for-byte copy"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rotation_keeps_ten_newest_autos_and_spares_manual_backups() {
        let dir = temp_dir("rotate");
        let registry = dir.join("registry.json");
        fs::write(&registry, "{}").unwrap();
        for index in 0..12 {
            fs::write(
                dir.join(format!("{AUTO_BACKUP_PREFIX}20250101-{index:04}")),
                "old",
            )
            .unwrap();
        }
        fs::write(dir.join("registry.json.bak-manual"), "manual").unwrap();
        fs::write(dir.join("registry.json.bak-20260627"), "manual").unwrap();
        fs::write(dir.join("registry.json.bak-before-upgrade"), "manual").unwrap();

        let newest = backup_now(&registry, 480)
            .expect("backup ok")
            .expect("backup created");

        let autos: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(AUTO_BACKUP_PREFIX))
            .collect();
        assert_eq!(autos.len(), AUTO_BACKUP_KEEP, "only 10 autos survive");
        assert!(newest.exists());
        assert!(
            !dir.join(format!("{AUTO_BACKUP_PREFIX}20250101-0000"))
                .exists()
        );
        assert!(
            !dir.join(format!("{AUTO_BACKUP_PREFIX}20250101-0001"))
                .exists()
        );
        assert!(
            !dir.join(format!("{AUTO_BACKUP_PREFIX}20250101-0002"))
                .exists()
        );
        assert!(dir.join("registry.json.bak-manual").exists());
        assert!(dir.join("registry.json.bak-20260627").exists());
        assert!(dir.join("registry.json.bak-before-upgrade").exists());
        assert!(registry.exists());
        let _ = fs::remove_dir_all(dir);
    }
}

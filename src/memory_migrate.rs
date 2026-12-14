use std::path::Path;

use crate::memory_db::{MemoryBackend, MemoryRow, Visibility};
use crate::memory_runtime::MemoryDb;
use crate::memory_store::{LOCAL_PRINCIPAL, MemoryStore};
use crate::model::MemoryEntry;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MigrateReport {
    pub scanned: usize,
    pub inserted: usize,
}

/// 把 `data_dir` 下所有 JSON 記憶冪等搬進 `db`（PG 主庫＋SQLite 鏡像），回傳掃描數與新插入數。
/// 可安全重跑（已存在者跳過）；單列失敗只略過該列，PG 未同步者排進 outbox。
pub fn migrate_json_to_db_once(db: &MemoryDb, data_dir: &Path) -> MigrateReport {
    let json_store = MemoryStore::new(Some(data_dir.to_path_buf()));
    let entries = match json_store.list() {
        Ok(entries) => entries,
        Err(err) => {
            eprintln!("[memory] migrate: failed to read JSON memories: {err}");
            return MigrateReport::default();
        }
    };

    let mut report = MigrateReport {
        scanned: entries.len(),
        inserted: 0,
    };
    for entry in entries {
        let row = entry_to_row(entry);
        let inserted_mirror = match db.sqlite.save_if_absent(&row) {
            Ok(inserted) => inserted,
            Err(err) => {
                eprintln!(
                    "[memory] migrate: mirror insert skipped for {}: {err}",
                    row.id
                );
                false
            }
        };
        let (inserted_pg, pg_synced) = match &db.pg {
            Some(pg) => match pg.save_if_absent(&row) {
                Ok(inserted) => (inserted, true),
                Err(err) => {
                    eprintln!("[memory] migrate: PG insert deferred for {}: {err}", row.id);
                    (false, false)
                }
            },
            None => (false, false),
        };
        if !pg_synced {
            let _ = db.sqlite.enqueue_outbox(&row.id);
        }
        if inserted_pg || (!pg_synced && inserted_mirror) {
            report.inserted += 1;
        }
    }

    if report.inserted > 0 {
        eprintln!(
            "[memory] migrate: imported {}/{} legacy JSON memories into DB",
            report.inserted, report.scanned
        );
    }
    report
}

/// 舊 `MemoryEntry`（JSON）轉 DB `MemoryRow`：保留 id/scope/text/tags/source/created/trust/counts，
/// 擁有者設為本機 principal、visibility 設為 private。
fn entry_to_row(entry: MemoryEntry) -> MemoryRow {
    MemoryRow {
        id: entry.id,
        scope: entry.scope,
        principal_id: Some(LOCAL_PRINCIPAL.to_string()),
        user_key: None,
        visibility: Visibility::Private,
        text: entry.text,
        tags: entry.tags,
        source: entry.source,
        created_ms: entry.created_at.min(i64::MAX as u128) as i64,
        trust_score: entry.trust_score,
        helpful_count: entry.helpful_count as i32,
        retrieval_count: entry.retrieval_count as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_db::SqliteBackend;
    use std::sync::Arc;

    fn sqlite_only(dir: &Path) -> MemoryDb {
        std::fs::create_dir_all(dir).unwrap();
        let mirror_path = dir.join("mirror.sqlite3");
        let sqlite = Arc::new(SqliteBackend::open(&mirror_path).expect("open sqlite"));
        MemoryDb { pg: None, sqlite }
    }

    fn now_ms() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default()
    }

    #[test]
    fn migrates_json_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("clitalk-migrate-{}", now_ms()));
        let json = MemoryStore::new(Some(dir.clone()));
        json.save(crate::memory_store::SaveMemoryInput {
            scope: Some("project:a".to_string()),
            text: "舊記憶 台中花園".to_string(),
            tags: Some(vec!["land".to_string()]),
            source: None,
        })
        .unwrap();
        json.save(crate::memory_store::SaveMemoryInput {
            scope: None,
            text: "legacy english note".to_string(),
            tags: None,
            source: None,
        })
        .unwrap();

        let db = sqlite_only(&dir);

        let r1 = migrate_json_to_db_once(&db, &dir);
        assert_eq!(r1.scanned, 2);
        assert_eq!(r1.inserted, 2);

        let rows = db.sqlite.list(Some(LOCAL_PRINCIPAL), 100).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.visibility == Visibility::Private));
        assert!(
            rows.iter()
                .all(|r| r.principal_id.as_deref() == Some(LOCAL_PRINCIPAL))
        );

        let r2 = migrate_json_to_db_once(&db, &dir);
        assert_eq!(r2.scanned, 2);
        assert_eq!(r2.inserted, 0);
        assert_eq!(db.sqlite.list(Some(LOCAL_PRINCIPAL), 100).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "writes real JSON memories into live PostgreSQL; run with DATABASE_URL set and --ignored"]
    fn migrate_real_data_dir_into_live_pg() {
        let url = match std::env::var("DATABASE_URL") {
            Ok(url) if !url.is_empty() => url,
            _ => return,
        };
        let data_dir = Path::new(".clitalk-rust");
        if !data_dir.join("shared").join("memory.json").exists() {
            return;
        }
        let pg = Arc::new(crate::memory_db::PgBackend::connect(&url).expect("connect"));
        let mirror_path = data_dir.join("memory-mirror.sqlite3");
        let sqlite = Arc::new(crate::memory_db::SqliteBackend::open(&mirror_path).expect("sqlite"));
        let db = MemoryDb {
            pg: Some(pg),
            sqlite,
        };

        let report = migrate_json_to_db_once(&db, data_dir);
        assert!(report.scanned >= 1, "should find legacy entries");

        let rows = db
            .pg
            .as_ref()
            .unwrap()
            .list(Some(LOCAL_PRINCIPAL), 1000)
            .expect("pg list");
        assert!(
            rows.len() >= report.scanned,
            "all legacy entries present in PG"
        );
    }
}

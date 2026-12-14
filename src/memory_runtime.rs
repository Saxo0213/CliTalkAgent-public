use std::path::Path;
use std::sync::Arc;

use crate::memory_db::{DbError, DbResult, MemoryBackend, PgBackend, SqliteBackend};

/// 共用的記憶 DB 句柄：SQLite 鏡像必有，PG 主庫不通或未設定時為 `None`。
#[derive(Clone)]
pub struct MemoryDb {
    pub pg: Option<Arc<PgBackend>>,
    pub sqlite: Arc<SqliteBackend>,
}

impl MemoryDb {
    /// 開啟記憶 DB。SQLite 鏡像必備，沒有 `data_dir` 或開檔失敗回 `Err`；
    /// PG 盡力連，連不上只記一行 log、`pg=None`，不算失敗。
    pub fn open(data_dir: Option<&Path>, database_url: &str) -> DbResult<Self> {
        let Some(data_dir) = data_dir else {
            return Err(DbError::Config(
                "no data_dir; cannot place SQLite mirror".to_string(),
            ));
        };
        std::fs::create_dir_all(data_dir).map_err(|err| DbError::Sqlite(err.to_string()))?;
        let mirror_path = data_dir.join("memory-mirror.sqlite3");
        let sqlite = Arc::new(SqliteBackend::open(&mirror_path)?);

        let pg = match PgBackend::connect(database_url) {
            Ok(backend) => match backend.ping() {
                Ok(()) => {
                    if let Err(err) = backend.ensure_archived_visibility() {
                        eprintln!("[memory] visibility CHECK migration skipped: {err}");
                    }
                    Some(Arc::new(backend))
                }
                Err(err) => {
                    eprintln!("[memory] PostgreSQL ping failed, mirror-only mode: {err}");
                    None
                }
            },
            Err(err) => {
                eprintln!("[memory] PostgreSQL connect error, mirror-only mode: {err}");
                None
            }
        };

        Ok(Self { pg, sqlite })
    }

    /// 健康字串：PG 連得上且 ping 過回 `pg ok`，否則回 `mirror-only`。
    pub fn health(&self) -> &'static str {
        match &self.pg {
            Some(pg) if pg.ping().is_ok() => "pg ok",
            _ => "mirror-only",
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReconcileReport {
    pub attempted: usize,
    pub replayed: usize,
    pub remaining: usize,
}

/// PG 可用時，把 outbox 裡待補的記憶重放進 PG（讀鏡像現值後 idempotent upsert）。
/// 沒有 PG 就回空報告；遇到 PG 寫入失敗即停手，剩下的留待下次。
pub fn reconcile_outbox(db: &MemoryDb) -> ReconcileReport {
    match &db.pg {
        Some(pg) => reconcile_into(&db.sqlite, pg.as_ref()),
        None => ReconcileReport::default(),
    }
}

/// 逐筆把 mirror 的 outbox id 讀回現值、upsert 進 target，成功才清出 outbox；target 失敗即停。
fn reconcile_into(mirror: &SqliteBackend, target: &dyn MemoryBackend) -> ReconcileReport {
    let ids = match mirror.outbox_ids() {
        Ok(ids) => ids,
        Err(err) => {
            eprintln!("[memory] reconcile: read outbox failed: {err}");
            return ReconcileReport::default();
        }
    };
    let mut report = ReconcileReport {
        attempted: ids.len(),
        ..ReconcileReport::default()
    };
    for id in &ids {
        let row = match mirror.get_by_id(id) {
            Ok(Some(row)) => row,
            Ok(None) => {
                let _ = mirror.remove_outbox(id);
                continue;
            }
            Err(err) => {
                eprintln!("[memory] reconcile: read mirror row {id} failed: {err}");
                continue;
            }
        };
        match target.save(&row) {
            Ok(()) => {
                let _ = mirror.remove_outbox(id);
                report.replayed += 1;
            }
            Err(_) => break,
        }
    }
    report.remaining = mirror.outbox_len().unwrap_or(0);
    if report.replayed > 0 {
        eprintln!(
            "[memory] reconcile: replayed {} memories into PG ({} remaining)",
            report.replayed, report.remaining
        );
    }
    report
}

/// 解析（必要時鑄造）一個身分對應的 principal_id。
///
/// `identity_key` 為 `'{platform}:{user_id}'`。PG 可用時以 PG 查／鑄，PG 不通時退鏡像；
/// PG 沒有但鏡像有時，把鏡像值回填 PG。鏡像永遠保持同步。回傳該人的 canonical principal_id。
pub fn resolve_principal(db: &MemoryDb, identity_key: &str) -> String {
    if let Some(existing) = lookup_principal(db, identity_key) {
        let _ = db.sqlite.mint_identity(identity_key, &existing);
        return existing;
    }
    let minted = new_principal_id();
    if let Some(pg) = &db.pg {
        let _ = pg.mint_identity(identity_key, &minted);
    }
    let _ = db.sqlite.mint_identity(identity_key, &minted);
    lookup_principal(db, identity_key).unwrap_or(minted)
}

/// 查既有 principal：以 PG 為準；PG 沒有但鏡像有時回填 PG 並用鏡像值；PG 不通退鏡像。
fn lookup_principal(db: &MemoryDb, identity_key: &str) -> Option<String> {
    let mirror_val = db.sqlite.get_principal(identity_key).ok().flatten();
    if let Some(pg) = &db.pg {
        match pg.get_principal(identity_key) {
            Ok(Some(found)) => return Some(found),
            Ok(None) => {
                if let Some(ref value) = mirror_val {
                    let _ = pg.mint_identity(identity_key, value);
                }
                return mirror_val;
            }
            Err(_) => return mirror_val,
        }
    }
    mirror_val
}

/// 把一個身分強制對應到指定 principal（覆寫既有對應），同時寫 PG（若可）與鏡像。
pub fn alias_identity(db: &MemoryDb, identity_key: &str, principal_id: &str) {
    if let Some(pg) = &db.pg {
        let _ = pg.set_identity(identity_key, principal_id);
    }
    let _ = db.sqlite.set_identity(identity_key, principal_id);
}

const DEFAULT_OPERATOR_IDENTITY: &str = "";

/// 把操作者的平台身分 alias 到 `LOCAL_PRINCIPAL`。
/// 身分來源為 env `CLITALK_OPERATOR_IDENTITY`（格式 `platform:id`，逗號分隔多筆）；idempotent。
pub fn seed_operator_alias(db: &MemoryDb) {
    let raw = crate::runtime_env::var("CLITALK_OPERATOR_IDENTITY")
        .unwrap_or_else(|| DEFAULT_OPERATOR_IDENTITY.to_string());
    for key in raw.split(',').map(str::trim).filter(|key| !key.is_empty()) {
        alias_identity(db, key, crate::memory_store::LOCAL_PRINCIPAL);
        eprintln!(
            "[memory] operator alias: {key} -> {}",
            crate::memory_store::LOCAL_PRINCIPAL
        );
    }
}

/// 從 agent id 推導身分 key：`{platform}_user_<id>` 回 `{platform}:<id>`。
/// 平台段必須是單一 token（不含底線）且 id 非空，其餘回 `None`。
pub fn identity_key_for_agent(agent_id: &str) -> Option<String> {
    let (platform, id) = agent_id.split_once("_user_")?;
    if platform.is_empty() || platform.contains('_') || id.is_empty() {
        return None;
    }
    Some(format!("{platform}:{id}"))
}

/// 讀取某身分目前對應的 principal（唯讀，不鑄造）；找不到回 `None`。
pub fn principal_for_identity(db: &MemoryDb, identity_key: &str) -> Option<String> {
    lookup_principal(db, identity_key)
}

/// 操作者的平台身分 key：env `CLITALK_OPERATOR_IDENTITY` 的第一個；未設則回 `LOCAL_PRINCIPAL`。
pub fn operator_identity() -> String {
    crate::runtime_env::var("CLITALK_OPERATOR_IDENTITY")
        .and_then(|raw| {
            raw.split(',')
                .map(str::trim)
                .find(|key| !key.is_empty())
                .map(str::to_string)
        })
        .unwrap_or_else(|| crate::memory_store::LOCAL_PRINCIPAL.to_string())
}

/// 產生新的 principal_id：`p_<隨機 hex>`。
fn new_principal_id() -> String {
    let mut buf = [0u8; 8];
    let _ = getrandom::getrandom(&mut buf);
    let value = buf.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64);
    format!("p_{value:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_db::{MemoryRow, Visibility};
    use std::path::PathBuf;

    fn tmp_dir(tag: &str) -> PathBuf {
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("clitalk-memrt-{tag}-{ms}"))
    }

    #[test]
    fn open_falls_back_to_mirror_when_pg_unreachable() {
        let dir = tmp_dir("mirror");
        let db = MemoryDb::open(Some(&dir), "").expect("open mirror-only");
        assert!(db.pg.is_none());
        assert_eq!(db.health(), "mirror-only");
        assert!(dir.join("memory-mirror.sqlite3").exists());

        db.sqlite
            .save(&MemoryRow {
                id: "m1".to_string(),
                scope: "global".to_string(),
                principal_id: Some("alice".to_string()),
                user_key: None,
                visibility: Visibility::Private,
                text: "mirror works".to_string(),
                tags: Vec::new(),
                source: None,
                created_ms: 1,
                trust_score: 0.5,
                helpful_count: 0,
                retrieval_count: 0,
            })
            .expect("save to mirror");
        assert_eq!(db.sqlite.list(Some("alice"), 10).expect("list").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_without_data_dir_is_error() {
        assert!(MemoryDb::open(None, "postgres://x").is_err());
    }

    #[test]
    fn reconcile_replays_outbox_into_target_and_clears() {
        use crate::memory_db::{MemoryRow, SqliteBackend, Visibility};
        let mirror = SqliteBackend::open_in_memory().expect("mirror");
        let target = SqliteBackend::open_in_memory().expect("target");

        let row = MemoryRow {
            id: "m1".to_string(),
            scope: "global".to_string(),
            principal_id: Some("local".to_string()),
            user_key: None,
            visibility: Visibility::Private,
            text: "queued while pg down".to_string(),
            tags: Vec::new(),
            source: None,
            created_ms: 1,
            trust_score: 0.5,
            helpful_count: 0,
            retrieval_count: 0,
        };
        mirror.save(&row).expect("mirror save");
        mirror.enqueue_outbox(&row.id).expect("enqueue");
        assert_eq!(mirror.outbox_len().expect("len"), 1);
        assert!(target.get_by_id("m1").expect("t get").is_none());

        let report = reconcile_into(&mirror, &target);
        assert_eq!(report.attempted, 1);
        assert_eq!(report.replayed, 1);
        assert_eq!(report.remaining, 0);
        assert!(target.get_by_id("m1").expect("t get2").is_some());
        assert_eq!(mirror.outbox_len().expect("len2"), 0);

        let again = reconcile_into(&mirror, &target);
        assert_eq!(again.attempted, 0);
        assert_eq!(again.replayed, 0);
    }

    #[test]
    fn resolve_principal_mints_once_and_is_stable() {
        let dir = tmp_dir("resolve-principal");
        let db = MemoryDb::open(Some(&dir), "").expect("mirror-only");

        let p1 = resolve_principal(&db, "discord:123");
        assert!(p1.starts_with("p_"));
        assert_eq!(resolve_principal(&db, "discord:123"), p1);
        let p2 = resolve_principal(&db, "discord:456");
        assert_ne!(p1, p2);
        assert_eq!(
            db.sqlite.get_principal("discord:123").unwrap().as_deref(),
            Some(p1.as_str())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "needs live PostgreSQL; run with DATABASE_URL set and --ignored"]
    fn resolve_principal_against_live_pg() {
        let url = match std::env::var("DATABASE_URL") {
            Ok(url) if !url.is_empty() => url,
            _ => return,
        };
        let dir = tmp_dir("resolve-live");
        std::fs::create_dir_all(&dir).unwrap();
        let pg = std::sync::Arc::new(crate::memory_db::PgBackend::connect(&url).expect("connect"));
        let sqlite = std::sync::Arc::new(
            crate::memory_db::SqliteBackend::open(&dir.join("m.sqlite3")).expect("sqlite"),
        );
        let db = MemoryDb {
            pg: Some(pg),
            sqlite,
        };

        let key = format!("test:{}", new_principal_id());
        let p1 = resolve_principal(&db, &key);
        assert!(p1.starts_with("p_"));
        assert_eq!(resolve_principal(&db, &key), p1);
        assert_eq!(
            db.pg
                .as_ref()
                .unwrap()
                .get_principal(&key)
                .unwrap()
                .as_deref(),
            Some(p1.as_str())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_identity_overrides_and_seed_operator_maps_to_local() {
        use crate::memory_store::LOCAL_PRINCIPAL;
        let dir = tmp_dir("alias");
        let db = MemoryDb::open(Some(&dir), "").expect("mirror-only");

        let p = resolve_principal(&db, "discord:operator");
        assert!(p.starts_with("p_"));
        alias_identity(&db, "discord:operator", LOCAL_PRINCIPAL);
        assert_eq!(resolve_principal(&db, "discord:operator"), LOCAL_PRINCIPAL);

        unsafe {
            std::env::set_var(
                "CLITALK_OPERATOR_IDENTITY",
                "discord:seedtest, web:seedtest",
            );
        }
        seed_operator_alias(&db);
        unsafe {
            std::env::remove_var("CLITALK_OPERATOR_IDENTITY");
        }
        assert_eq!(resolve_principal(&db, "discord:seedtest"), LOCAL_PRINCIPAL);
        assert_eq!(resolve_principal(&db, "web:seedtest"), LOCAL_PRINCIPAL);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn identity_key_for_agent_maps_platform_users() {
        assert_eq!(
            identity_key_for_agent("discord_user_100000000000000001").as_deref(),
            Some("discord:100000000000000001")
        );
        assert_eq!(
            identity_key_for_agent("telegram_user_12345").as_deref(),
            Some("telegram:12345")
        );
        assert_eq!(
            identity_key_for_agent("slack_user_U07ABC").as_deref(),
            Some("slack:U07ABC")
        );
        assert_eq!(
            identity_key_for_agent("web_user_abc").as_deref(),
            Some("web:abc")
        );
        assert_eq!(
            identity_key_for_agent("discord_user_user_5").as_deref(),
            Some("discord:user_5")
        );
    }

    #[test]
    fn identity_key_for_agent_rejects_non_platform_agents() {
        assert_eq!(identity_key_for_agent("butler_default"), None);
        assert_eq!(identity_key_for_agent("project_foo"), None);
        assert_eq!(identity_key_for_agent("discord_user_"), None);
        assert_eq!(identity_key_for_agent("_user_5"), None);
        assert_eq!(identity_key_for_agent("butler_project_user_5"), None);
        assert_eq!(identity_key_for_agent("butler_project_proj1"), None);
    }

    #[test]
    fn reconcile_without_pg_is_noop() {
        let dir = tmp_dir("reconcile-nopg");
        let db = MemoryDb::open(Some(&dir), "").expect("mirror-only");
        assert!(db.pg.is_none());
        let report = reconcile_outbox(&db);
        assert_eq!(report, ReconcileReport::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

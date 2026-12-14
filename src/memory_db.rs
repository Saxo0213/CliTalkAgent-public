use std::collections::HashSet;
use std::sync::Mutex;

use r2d2_postgres::PostgresConnectionManager;
use r2d2_postgres::postgres::{Config as PgConfig, NoTls};
use rusqlite::{Connection, params};

/// 記憶條目的存取政策：`private` 為擁有者專屬，`shared` 為共用，`system` 為系統，
/// `archived` 為軟封存（排除於檢索與 `list_own`，原始列仍可由 `get_by_id` 讀到）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Private,
    Shared,
    System,
    Archived,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Visibility::Private => "private",
            Visibility::Shared => "shared",
            Visibility::System => "system",
            Visibility::Archived => "archived",
        }
    }

    /// 容錯解析：未知值一律回退成 `private`。
    pub fn parse(value: &str) -> Self {
        match value {
            "shared" => Visibility::Shared,
            "system" => Visibility::System,
            "archived" => Visibility::Archived,
            _ => Visibility::Private,
        }
    }
}

/// 一列記憶（與 `memories` 表對齊；兩種後端共用）。
#[derive(Clone, Debug)]
pub struct MemoryRow {
    pub id: String,
    pub scope: String,
    pub principal_id: Option<String>,
    pub user_key: Option<String>,
    pub visibility: Visibility,
    pub text: String,
    pub tags: Vec<String>,
    pub source: Option<String>,
    pub created_ms: i64,
    pub trust_score: f32,
    pub helpful_count: i32,
    pub retrieval_count: i32,
}

/// 檢索排名模式：`Plain` 只比對 `text`（trigram 相似度 > 0.1）；
/// `Semantic` 把 `scope` 與 `tags` 一起納入比對，門檻放寬為 > 0.05。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchMode {
    #[default]
    Plain,
    Semantic,
}

/// 檢索條件：`principal_id` 為目前的人（`None` 只看得到 shared/system）；
/// `query_embedding` 為 `Some` 時走 cosine 語意路徑（僅 SQLite 後端），低於 `min_cosine` 的候選丟棄。
#[derive(Clone, Debug)]
pub struct MemoryQuery {
    pub query: String,
    pub principal_id: Option<String>,
    pub scope: Option<String>,
    pub tags: Vec<String>,
    pub limit: usize,
    pub mode: SearchMode,
    pub query_embedding: Option<Vec<f32>>,
    pub min_cosine: f32,
}

/// 一筆命中：列加權分數。
#[derive(Clone, Debug)]
pub struct MemoryHit {
    pub row: MemoryRow,
    pub score: f32,
}

/// 後端錯誤；訊息以 String 保存，使型別為 `Send + Sync`。
#[derive(Debug)]
pub enum DbError {
    Config(String),
    Pool(String),
    Pg(String),
    Sqlite(String),
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbError::Config(m) => write!(f, "memory-db config error: {m}"),
            DbError::Pool(m) => write!(f, "memory-db pool error: {m}"),
            DbError::Pg(m) => write!(f, "memory-db postgres error: {m}"),
            DbError::Sqlite(m) => write!(f, "memory-db sqlite error: {m}"),
        }
    }
}

impl std::error::Error for DbError {}

impl From<r2d2::Error> for DbError {
    fn from(err: r2d2::Error) -> Self {
        DbError::Pool(err.to_string())
    }
}

impl From<r2d2_postgres::postgres::Error> for DbError {
    fn from(err: r2d2_postgres::postgres::Error) -> Self {
        DbError::Pg(err.to_string())
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(err: rusqlite::Error) -> Self {
        DbError::Sqlite(err.to_string())
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// 回饋對 trust 的調整：有用 +0.05、沒用 -0.10。回傳 (delta, helpful_inc)。
fn feedback_delta(helpful: bool) -> (f64, i32) {
    if helpful { (0.05, 1) } else { (-0.10, 0) }
}

pub trait MemoryBackend: Send + Sync {
    /// 以 id 為鍵寫入或更新一列（idempotent upsert）。
    fn save(&self, row: &MemoryRow) -> DbResult<()>;
    /// 只在該 id 不存在時插入（`ON CONFLICT DO NOTHING`），回傳是否真的插入。
    fn save_if_absent(&self, row: &MemoryRow) -> DbResult<bool>;
    /// 排名檢索：相似度乘 trust 加權，強制 principal 過濾，回傳 top-N。
    fn search(&self, query: &MemoryQuery) -> DbResult<Vec<MemoryHit>>;
    /// 回饋 trust；回傳更新後的列，找不到回 `Ok(None)`。
    fn record_feedback(&self, id: &str, helpful: bool) -> DbResult<Option<MemoryRow>> {
        let (delta, inc) = feedback_delta(helpful);
        self.record_trust_delta(id, delta, inc)
    }
    /// 對 trust_score 加一個 delta（夾在 [0,1]），helpful_count 加 `helpful_inc`、retrieval_count 加 1。
    /// 回傳更新後的列，找不到回 `Ok(None)`。
    fn record_trust_delta(
        &self,
        id: &str,
        delta: f64,
        helpful_inc: i32,
    ) -> DbResult<Option<MemoryRow>>;
    /// 列出（強制 principal 過濾），新到舊。
    fn list(&self, principal_id: Option<&str>, limit: usize) -> DbResult<Vec<MemoryRow>>;
    /// 在同一 principal 與同一 scope 內，找出與 `text` trigram 相似度 ≥ `threshold` 的最相似既有列；
    /// 沒有則回 `None`。principal 精確比對（含兩者皆 NULL），不跨人。
    fn find_near_duplicate(
        &self,
        principal_id: Option<&str>,
        scope: &str,
        text: &str,
        threshold: f32,
    ) -> DbResult<Option<MemoryRow>>;
    /// 健康檢查。
    fn ping(&self) -> DbResult<()>;

    /// 查 `identities`：`identity_key`（`{platform}:{user_id}`）對應的 principal_id，找不到回 `None`。
    fn get_principal(&self, identity_key: &str) -> DbResult<Option<String>>;
    /// 新增一筆身分對應（`ON CONFLICT DO NOTHING`），回傳是否真的插入；已存在時回 `false`。
    fn mint_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<bool>;
    /// 強制把一筆身分對應到指定 principal（`ON CONFLICT DO UPDATE`，覆寫既有）。
    fn set_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<()>;

    /// 列出某 principal 所有私有記憶（不含 shared/system 與 archived），不做 scope 過濾。
    fn list_own(&self, principal_id: &str, limit: usize) -> DbResult<Vec<MemoryRow>>;

    /// 列出所有出現過的 principal_id（去重，NULL 不計）。
    fn list_principals(&self) -> DbResult<Vec<String>>;
}

type PgPool = r2d2::Pool<PostgresConnectionManager<NoTls>>;

const PG_SELECT_COLS: &str = "id, scope, principal_id, user_key, visibility, text, tags, source, \
     created_ms, trust_score, helpful_count, retrieval_count";

pub struct PgBackend {
    pool: PgPool,
}

impl PgBackend {
    /// 從連線字串建連線池（不預先連線、取連線最多等 3 秒）；PG 是否可用由呼叫端另以 `ping()` 判定。
    pub fn connect(database_url: &str) -> DbResult<Self> {
        let config = database_url
            .parse::<PgConfig>()
            .map_err(|err| DbError::Config(err.to_string()))?;
        let manager = PostgresConnectionManager::new(config, NoTls);
        let pool = r2d2::Pool::builder()
            .max_size(8)
            .min_idle(Some(0))
            .connection_timeout(std::time::Duration::from_secs(3))
            .build_unchecked(manager);
        Ok(Self { pool })
    }

    /// 冪等 schema 遷移：把 `memories` 的 visibility CHECK 約束擴充為允許 `'archived'`；可重跑。
    pub fn ensure_archived_visibility(&self) -> DbResult<()> {
        let mut client = self.pool.get()?;
        client.batch_execute(
            "ALTER TABLE memories DROP CONSTRAINT IF EXISTS memories_visibility_chk; \
             ALTER TABLE memories ADD CONSTRAINT memories_visibility_chk \
                 CHECK (visibility IN ('private','shared','system','archived'));",
        )?;
        Ok(())
    }

    fn map_row(row: &r2d2_postgres::postgres::Row) -> MemoryRow {
        let visibility: String = row.get("visibility");
        MemoryRow {
            id: row.get("id"),
            scope: row.get("scope"),
            principal_id: row.get("principal_id"),
            user_key: row.get("user_key"),
            visibility: Visibility::parse(&visibility),
            text: row.get("text"),
            tags: row.get("tags"),
            source: row.get("source"),
            created_ms: row.get("created_ms"),
            trust_score: row.get("trust_score"),
            helpful_count: row.get("helpful_count"),
            retrieval_count: row.get("retrieval_count"),
        }
    }
}

impl MemoryBackend for PgBackend {
    fn save(&self, row: &MemoryRow) -> DbResult<()> {
        let mut client = self.pool.get()?;
        let visibility = row.visibility.as_str();
        client.execute(
            "INSERT INTO memories \
               (id, scope, principal_id, user_key, visibility, text, tags, source, \
                created_ms, trust_score, helpful_count, retrieval_count) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) \
             ON CONFLICT (id) DO UPDATE SET \
               scope=EXCLUDED.scope, principal_id=EXCLUDED.principal_id, \
               user_key=EXCLUDED.user_key, visibility=EXCLUDED.visibility, \
               text=EXCLUDED.text, tags=EXCLUDED.tags, source=EXCLUDED.source, \
               trust_score=EXCLUDED.trust_score, helpful_count=EXCLUDED.helpful_count, \
               retrieval_count=EXCLUDED.retrieval_count, updated_at=now()",
            &[
                &row.id,
                &row.scope,
                &row.principal_id,
                &row.user_key,
                &visibility,
                &row.text,
                &row.tags,
                &row.source,
                &row.created_ms,
                &row.trust_score,
                &row.helpful_count,
                &row.retrieval_count,
            ],
        )?;
        Ok(())
    }

    fn save_if_absent(&self, row: &MemoryRow) -> DbResult<bool> {
        let mut client = self.pool.get()?;
        let visibility = row.visibility.as_str();
        let affected = client.execute(
            "INSERT INTO memories \
               (id, scope, principal_id, user_key, visibility, text, tags, source, \
                created_ms, trust_score, helpful_count, retrieval_count) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) \
             ON CONFLICT (id) DO NOTHING",
            &[
                &row.id,
                &row.scope,
                &row.principal_id,
                &row.user_key,
                &visibility,
                &row.text,
                &row.tags,
                &row.source,
                &row.created_ms,
                &row.trust_score,
                &row.helpful_count,
                &row.retrieval_count,
            ],
        )?;
        Ok(affected > 0)
    }

    fn search(&self, query: &MemoryQuery) -> DbResult<Vec<MemoryHit>> {
        let mut client = self.pool.get()?;
        let scope = query.scope.as_deref();
        let limit = query.limit as i64;
        let (haystack, threshold) = match query.mode {
            SearchMode::Plain => ("text", 0.1_f32),
            SearchMode::Semantic => (
                "(text || ' ' || scope || ' ' || coalesce(array_to_string(tags, ' '), ''))",
                0.05_f32,
            ),
        };
        let sql = format!(
            "SELECT {PG_SELECT_COLS}, \
                    (similarity({haystack}, $1) * (0.5 + trust_score))::real AS score \
               FROM memories \
              WHERE (principal_id = $2 OR visibility IN ('shared','system')) \
                AND visibility <> 'archived' \
                AND ($3::text   IS NULL OR scope = $3) \
                AND ($4::text[]  = '{{}}'  OR tags @> $4) \
                AND ({haystack} ILIKE '%'||$1||'%' OR similarity({haystack}, $1) > {threshold}) \
              ORDER BY score DESC, created_ms DESC \
              LIMIT $5"
        );
        let rows = client.query(
            sql.as_str(),
            &[
                &query.query,
                &query.principal_id,
                &scope,
                &query.tags,
                &limit,
            ],
        )?;
        Ok(rows
            .iter()
            .map(|row| MemoryHit {
                score: row.get("score"),
                row: Self::map_row(row),
            })
            .collect())
    }

    fn record_trust_delta(
        &self,
        id: &str,
        delta: f64,
        helpful_inc: i32,
    ) -> DbResult<Option<MemoryRow>> {
        let mut client = self.pool.get()?;
        let delta = delta as f32;
        let sql = format!(
            "UPDATE memories \
                SET trust_score = LEAST(GREATEST(trust_score + $2, 0.0::real), 1.0::real), \
                    helpful_count = helpful_count + $3, \
                    retrieval_count = retrieval_count + 1, \
                    updated_at = now() \
              WHERE id = $1 \
          RETURNING {PG_SELECT_COLS}"
        );
        let rows = client.query(sql.as_str(), &[&id, &delta, &helpful_inc])?;
        Ok(rows.first().map(Self::map_row))
    }

    fn list(&self, principal_id: Option<&str>, limit: usize) -> DbResult<Vec<MemoryRow>> {
        let mut client = self.pool.get()?;
        let limit = limit as i64;
        let sql = format!(
            "SELECT {PG_SELECT_COLS} FROM memories \
              WHERE (principal_id = $1 OR visibility IN ('shared','system')) \
              ORDER BY created_ms DESC LIMIT $2"
        );
        let rows = client.query(sql.as_str(), &[&principal_id, &limit])?;
        Ok(rows.iter().map(Self::map_row).collect())
    }

    fn find_near_duplicate(
        &self,
        principal_id: Option<&str>,
        scope: &str,
        text: &str,
        threshold: f32,
    ) -> DbResult<Option<MemoryRow>> {
        let mut client = self.pool.get()?;
        let sql = format!(
            "SELECT {PG_SELECT_COLS} FROM memories \
              WHERE principal_id IS NOT DISTINCT FROM $1 \
                AND scope = $2 \
                AND similarity(text, $3) >= $4 \
              ORDER BY similarity(text, $3) DESC \
              LIMIT 1"
        );
        let rows = client.query(sql.as_str(), &[&principal_id, &scope, &text, &threshold])?;
        Ok(rows.first().map(Self::map_row))
    }

    fn ping(&self) -> DbResult<()> {
        let mut client = self.pool.get()?;
        client.execute("SELECT 1", &[])?;
        Ok(())
    }

    fn get_principal(&self, identity_key: &str) -> DbResult<Option<String>> {
        let mut client = self.pool.get()?;
        let rows = client.query(
            "SELECT principal_id FROM identities WHERE identity_key = $1",
            &[&identity_key],
        )?;
        Ok(rows.first().map(|row| row.get("principal_id")))
    }

    fn mint_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<bool> {
        let mut client = self.pool.get()?;
        let affected = client.execute(
            "INSERT INTO identities (identity_key, principal_id) VALUES ($1, $2) \
             ON CONFLICT (identity_key) DO NOTHING",
            &[&identity_key, &principal_id],
        )?;
        Ok(affected > 0)
    }

    fn set_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<()> {
        let mut client = self.pool.get()?;
        client.execute(
            "INSERT INTO identities (identity_key, principal_id) VALUES ($1, $2) \
             ON CONFLICT (identity_key) DO UPDATE SET principal_id = EXCLUDED.principal_id",
            &[&identity_key, &principal_id],
        )?;
        Ok(())
    }

    fn list_own(&self, principal_id: &str, limit: usize) -> DbResult<Vec<MemoryRow>> {
        let mut client = self.pool.get()?;
        let limit = limit as i64;
        let rows = client.query(
            &format!(
                "SELECT {PG_SELECT_COLS} FROM memories \
                  WHERE principal_id = $1 \
                    AND visibility <> 'archived' \
                  ORDER BY created_ms ASC LIMIT $2"
            ),
            &[&principal_id, &limit],
        )?;
        Ok(rows.iter().map(Self::map_row).collect())
    }

    fn list_principals(&self) -> DbResult<Vec<String>> {
        let mut client = self.pool.get()?;
        let rows = client.query(
            "SELECT DISTINCT principal_id FROM memories WHERE principal_id IS NOT NULL",
            &[],
        )?;
        Ok(rows.iter().map(|row| row.get("principal_id")).collect())
    }
}

const SQLITE_SELECT_COLS: &str = "id, scope, principal_id, user_key, visibility, text, tags, \
     source, created_ms, trust_score, helpful_count, retrieval_count";

/// 本地 SQLite 鏡像：檢索在 Rust 端以 trigram Jaccard 計算相似度。
pub struct SqliteBackend {
    conn: Mutex<Connection>,
}

impl SqliteBackend {
    pub fn open(path: &std::path::Path) -> DbResult<Self> {
        let conn = Connection::open(path)?;
        let backend = Self {
            conn: Mutex::new(conn),
        };
        backend.init_schema()?;
        Ok(backend)
    }

    #[cfg(test)]
    pub fn open_in_memory() -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        let backend = Self {
            conn: Mutex::new(conn),
        };
        backend.init_schema()?;
        Ok(backend)
    }

    /// 借用底層 SQLite 連線執行一段封閉操作；鎖中毒時取回內層連線續用。
    #[cfg(test)]
    pub fn with_connection<T>(&self, f: impl FnOnce(&Connection) -> DbResult<T>) -> DbResult<T> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f(&conn)
    }

    fn init_schema(&self) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memories ( \
                 id              TEXT PRIMARY KEY, \
                 scope           TEXT NOT NULL DEFAULT 'global', \
                 principal_id    TEXT, \
                 user_key        TEXT, \
                 visibility      TEXT NOT NULL DEFAULT 'private', \
                 text            TEXT NOT NULL, \
                 tags            TEXT NOT NULL DEFAULT '[]', \
                 source          TEXT, \
                 created_ms      INTEGER NOT NULL, \
                 trust_score     REAL NOT NULL DEFAULT 0.5, \
                 helpful_count   INTEGER NOT NULL DEFAULT 0, \
                 retrieval_count INTEGER NOT NULL DEFAULT 0, \
                 embedding       BLOB \
             ); \
             CREATE INDEX IF NOT EXISTS memories_principal ON memories (principal_id, visibility); \
             CREATE INDEX IF NOT EXISTS memories_scope ON memories (scope); \
             CREATE INDEX IF NOT EXISTS memories_created ON memories (created_ms DESC); \
             CREATE TABLE IF NOT EXISTS sync_outbox ( \
                 memory_id   TEXT PRIMARY KEY, \
                 enqueued_ms INTEGER NOT NULL \
             ); \
             CREATE TABLE IF NOT EXISTS identities ( \
                 identity_key TEXT PRIMARY KEY, \
                 principal_id TEXT NOT NULL, \
                 device_label TEXT, \
                 created_ms   INTEGER NOT NULL \
             ); \
             CREATE INDEX IF NOT EXISTS identities_principal ON identities (principal_id);",
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS memory_diary ( \
                 id           INTEGER PRIMARY KEY AUTOINCREMENT, \
                 scope        TEXT NOT NULL DEFAULT 'global', \
                 principal_id TEXT, \
                 user_key     TEXT, \
                 visibility   TEXT NOT NULL DEFAULT 'private', \
                 period       TEXT NOT NULL DEFAULT 'session', \
                 summary      TEXT NOT NULL, \
                 session_id   TEXT, \
                 created_ms   INTEGER NOT NULL \
             ); \
             CREATE INDEX IF NOT EXISTS diary_principal ON memory_diary (principal_id, visibility); \
             CREATE INDEX IF NOT EXISTS diary_created ON memory_diary (created_ms DESC);",
        )?;
        Self::ensure_memories_embedding_column(&conn)?;
        Ok(())
    }

    /// 冪等補 `memories.embedding` 欄：已存在則不動作，不存在則 ALTER 加上。
    fn ensure_memories_embedding_column(conn: &Connection) -> DbResult<()> {
        let mut stmt = conn.prepare("PRAGMA table_info(memories)")?;
        let has_embedding = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .any(|name| name == "embedding");
        if !has_embedding {
            conn.execute_batch("ALTER TABLE memories ADD COLUMN embedding BLOB;")?;
        }
        Ok(())
    }

    /// 把一筆記憶 id 排進 outbox（已存在則不重複），供之後補寫進 PG。
    pub fn enqueue_outbox(&self, memory_id: &str) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "INSERT INTO sync_outbox (memory_id, enqueued_ms) VALUES (?1, ?2) \
             ON CONFLICT(memory_id) DO NOTHING",
            params![memory_id, now_ms_i64()],
        )?;
        Ok(())
    }

    /// 取出所有待補的記憶 id（入列順序，舊到新）。
    pub fn outbox_ids(&self) -> DbResult<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt =
            conn.prepare("SELECT memory_id FROM sync_outbox ORDER BY enqueued_ms ASC")?;
        let ids = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ids)
    }

    /// 從 outbox 移除一筆。
    pub fn remove_outbox(&self, memory_id: &str) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "DELETE FROM sync_outbox WHERE memory_id = ?1",
            params![memory_id],
        )?;
        Ok(())
    }

    /// 目前 outbox 待補筆數。
    pub fn outbox_len(&self) -> DbResult<usize> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let n: i64 = conn.query_row("SELECT count(*) FROM sync_outbox", [], |row| row.get(0))?;
        Ok(n.max(0) as usize)
    }

    /// 依 id 讀回鏡像中的一列；找不到回 `None`。
    pub fn get_by_id(&self, memory_id: &str) -> DbResult<Option<MemoryRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sql = format!("SELECT {SQLITE_SELECT_COLS} FROM memories WHERE id = ?1");
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params![memory_id])?;
        match rows.next()? {
            Some(row) => Ok(Some(Self::map_row(row)?)),
            None => Ok(None),
        }
    }

    fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MemoryRow> {
        let tags_json: String = row.get("tags")?;
        let visibility: String = row.get("visibility")?;
        Ok(MemoryRow {
            id: row.get("id")?,
            scope: row.get("scope")?,
            principal_id: row.get("principal_id")?,
            user_key: row.get("user_key")?,
            visibility: Visibility::parse(&visibility),
            text: row.get("text")?,
            tags: serde_json::from_str(&tags_json).unwrap_or_default(),
            source: row.get("source")?,
            created_ms: row.get("created_ms")?,
            trust_score: row.get::<_, f64>("trust_score")? as f32,
            helpful_count: row.get("helpful_count")?,
            retrieval_count: row.get("retrieval_count")?,
        })
    }

    /// 映射一列與其 embedding BLOB（NULL 對應 `None`）。
    fn map_row_with_embedding(
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<(MemoryRow, Option<Vec<u8>>)> {
        let base = Self::map_row(row)?;
        let embedding: Option<Vec<u8>> = row.get("embedding")?;
        Ok((base, embedding))
    }

    /// 寫入（覆蓋）某列的 embedding BLOB。
    pub fn set_embedding(&self, id: &str, blob: &[u8]) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "UPDATE memories SET embedding = ?2 WHERE id = ?1",
            params![id, blob],
        )?;
        Ok(())
    }

    /// 取回尚無 embedding 的列（id, text, tags），最多 `limit` 筆，不含已封存列。
    pub fn rows_missing_embedding(
        &self,
        limit: usize,
    ) -> DbResult<Vec<(String, String, Vec<String>)>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn.prepare(
            "SELECT id, text, tags FROM memories \
              WHERE embedding IS NULL AND visibility <> 'archived' \
              ORDER BY created_ms DESC LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![limit as i64], |row| {
                let id: String = row.get(0)?;
                let text: String = row.get(1)?;
                let tags_json: String = row.get(2)?;
                let tags: Vec<String> = serde_json::from_str(&tags_json).unwrap_or_default();
                Ok((id, text, tags))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

impl MemoryBackend for SqliteBackend {
    fn save(&self, row: &MemoryRow) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tags = serde_json::to_string(&row.tags).unwrap_or_else(|_| "[]".to_string());
        conn.execute(
            "INSERT INTO memories \
               (id, scope, principal_id, user_key, visibility, text, tags, source, \
                created_ms, trust_score, helpful_count, retrieval_count) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) \
             ON CONFLICT(id) DO UPDATE SET \
               scope=excluded.scope, principal_id=excluded.principal_id, \
               user_key=excluded.user_key, visibility=excluded.visibility, \
               text=excluded.text, tags=excluded.tags, source=excluded.source, \
               trust_score=excluded.trust_score, helpful_count=excluded.helpful_count, \
               retrieval_count=excluded.retrieval_count",
            params![
                row.id,
                row.scope,
                row.principal_id,
                row.user_key,
                row.visibility.as_str(),
                row.text,
                tags,
                row.source,
                row.created_ms,
                row.trust_score as f64,
                row.helpful_count,
                row.retrieval_count,
            ],
        )?;
        Ok(())
    }

    fn save_if_absent(&self, row: &MemoryRow) -> DbResult<bool> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let tags = serde_json::to_string(&row.tags).unwrap_or_else(|_| "[]".to_string());
        let affected = conn.execute(
            "INSERT INTO memories \
               (id, scope, principal_id, user_key, visibility, text, tags, source, \
                created_ms, trust_score, helpful_count, retrieval_count) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) \
             ON CONFLICT(id) DO NOTHING",
            params![
                row.id,
                row.scope,
                row.principal_id,
                row.user_key,
                row.visibility.as_str(),
                row.text,
                tags,
                row.source,
                row.created_ms,
                row.trust_score as f64,
                row.helpful_count,
                row.retrieval_count,
            ],
        )?;
        Ok(affected > 0)
    }

    fn search(&self, query: &MemoryQuery) -> DbResult<Vec<MemoryHit>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let scope = query.scope.as_deref();
        let sql = format!(
            "SELECT {SQLITE_SELECT_COLS}, embedding FROM memories \
              WHERE (principal_id = ?1 OR visibility IN ('shared','system')) \
                AND visibility <> 'archived' \
                AND (?2 IS NULL OR scope = ?2)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![query.principal_id, scope],
                Self::map_row_with_embedding,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let wanted_tags: Vec<String> = query.tags.iter().map(|t| t.to_lowercase()).collect();
        let mut hits: Vec<MemoryHit> = rows
            .into_iter()
            .filter(|(row, _)| tags_contains_all(&row.tags, &wanted_tags))
            .filter_map(|(row, embedding)| {
                if let Some(qv) = &query.query_embedding {
                    if let Some(rv) = embedding
                        .as_deref()
                        .and_then(crate::memory_embed::blob_to_vec)
                    {
                        let c = crate::memory_embed::cosine(qv, &rv);
                        if c < query.min_cosine {
                            return None;
                        }
                        let score = c * (0.5 + row.trust_score);
                        return Some(MemoryHit { row, score });
                    }
                }
                let haystack = match query.mode {
                    SearchMode::Plain => row.text.clone(),
                    SearchMode::Semantic => {
                        format!("{} {} {}", row.text, row.scope, row.tags.join(" "))
                    }
                };
                let base = relevance(&haystack, &query.query, query.mode);
                if base <= 0.0 {
                    return None;
                }
                let score = base * (0.5 + row.trust_score);
                Some(MemoryHit { row, score })
            })
            .collect();
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.row.created_ms.cmp(&a.row.created_ms))
        });
        hits.truncate(query.limit);
        Ok(hits)
    }

    fn record_trust_delta(
        &self,
        id: &str,
        delta: f64,
        helpful_inc: i32,
    ) -> DbResult<Option<MemoryRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sql = format!(
            "UPDATE memories \
                SET trust_score = MAX(MIN(trust_score + ?2, 1.0), 0.0), \
                    helpful_count = helpful_count + ?3, \
                    retrieval_count = retrieval_count + 1 \
              WHERE id = ?1 \
          RETURNING {SQLITE_SELECT_COLS}"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params![id, delta, helpful_inc])?;
        match rows.next()? {
            Some(row) => Ok(Some(Self::map_row(row)?)),
            None => Ok(None),
        }
    }

    fn list(&self, principal_id: Option<&str>, limit: usize) -> DbResult<Vec<MemoryRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sql = format!(
            "SELECT {SQLITE_SELECT_COLS} FROM memories \
              WHERE (principal_id = ?1 OR visibility IN ('shared','system')) \
              ORDER BY created_ms DESC LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![principal_id, limit as i64], Self::map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn find_near_duplicate(
        &self,
        principal_id: Option<&str>,
        scope: &str,
        text: &str,
        threshold: f32,
    ) -> DbResult<Option<MemoryRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sql = format!(
            "SELECT {SQLITE_SELECT_COLS} FROM memories \
              WHERE principal_id IS ?1 AND scope = ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![principal_id, scope], Self::map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let best = rows
            .into_iter()
            .filter_map(|row| {
                let sim = trigram_similarity(&row.text.to_lowercase(), &text.to_lowercase());
                if sim >= threshold {
                    Some((sim, row))
                } else {
                    None
                }
            })
            .max_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(_, row)| row);
        Ok(best)
    }

    fn ping(&self) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute_batch("SELECT 1")?;
        Ok(())
    }

    fn get_principal(&self, identity_key: &str) -> DbResult<Option<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt =
            conn.prepare("SELECT principal_id FROM identities WHERE identity_key = ?1")?;
        let mut rows = stmt.query(params![identity_key])?;
        match rows.next()? {
            Some(row) => Ok(Some(row.get::<_, String>(0)?)),
            None => Ok(None),
        }
    }

    fn mint_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<bool> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let affected = conn.execute(
            "INSERT INTO identities (identity_key, principal_id, created_ms) VALUES (?1, ?2, ?3) \
             ON CONFLICT(identity_key) DO NOTHING",
            params![identity_key, principal_id, now_ms_i64()],
        )?;
        Ok(affected > 0)
    }

    fn set_identity(&self, identity_key: &str, principal_id: &str) -> DbResult<()> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        conn.execute(
            "INSERT INTO identities (identity_key, principal_id, created_ms) VALUES (?1, ?2, ?3) \
             ON CONFLICT(identity_key) DO UPDATE SET principal_id = excluded.principal_id",
            params![identity_key, principal_id, now_ms_i64()],
        )?;
        Ok(())
    }

    fn list_own(&self, principal_id: &str, limit: usize) -> DbResult<Vec<MemoryRow>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sql = format!(
            "SELECT {SQLITE_SELECT_COLS} FROM memories \
              WHERE principal_id = ?1 \
                AND visibility <> 'archived' \
              ORDER BY created_ms ASC LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![principal_id, limit as i64], Self::map_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    fn list_principals(&self) -> DbResult<Vec<String>> {
        let conn = self
            .conn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut stmt = conn
            .prepare("SELECT DISTINCT principal_id FROM memories WHERE principal_id IS NOT NULL")?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

/// 子字串命中回 1.0，否則回 trigram Jaccard 相似度（低於模式門檻則 0）；Plain 門檻 0.1、Semantic 門檻 0.05。
fn relevance(haystack: &str, query: &str, mode: SearchMode) -> f32 {
    if query.trim().is_empty() {
        return 0.0;
    }
    let haystack_lower = haystack.to_lowercase();
    let query_lower = query.to_lowercase();
    if haystack_lower.contains(&query_lower) {
        return 1.0;
    }
    let threshold = match mode {
        SearchMode::Plain => 0.1,
        SearchMode::Semantic => 0.05,
    };
    let sim = trigram_similarity(&haystack_lower, &query_lower);
    if sim > threshold { sim } else { 0.0 }
}

/// trigram Jaccard 相似度：|A∩B| / |A∪B|，A/B 為各自的字元三連集合；少於 3 字元時整串當單一 token。
pub(crate) fn trigram_similarity(a: &str, b: &str) -> f32 {
    let ta = trigrams(a);
    let tb = trigrams(b);
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let intersection = ta.intersection(&tb).count();
    let union = ta.union(&tb).count();
    if union == 0 {
        0.0
    } else {
        intersection as f32 / union as f32
    }
}

fn trigrams(value: &str) -> HashSet<String> {
    let chars: Vec<char> = value.chars().collect();
    let mut set = HashSet::new();
    if chars.is_empty() {
        return set;
    }
    if chars.len() < 3 {
        set.insert(value.to_string());
        return set;
    }
    for window in chars.windows(3) {
        set.insert(window.iter().collect());
    }
    set
}

/// 現在的 epoch 毫秒（i64）。
fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

/// row 的 tags（小寫化後）是否涵蓋所有 wanted（皆已小寫）；wanted 為空時恆為真。
fn tags_contains_all(tags: &[String], wanted: &[String]) -> bool {
    if wanted.is_empty() {
        return true;
    }
    let have: HashSet<String> = tags.iter().map(|t| t.to_lowercase()).collect();
    wanted.iter().all(|w| have.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, principal: Option<&str>, vis: Visibility, text: &str) -> MemoryRow {
        MemoryRow {
            id: id.to_string(),
            scope: "global".to_string(),
            principal_id: principal.map(str::to_string),
            user_key: principal.map(str::to_string),
            visibility: vis,
            text: text.to_string(),
            tags: Vec::new(),
            source: None,
            created_ms: 1,
            trust_score: 0.5,
            helpful_count: 0,
            retrieval_count: 0,
        }
    }

    #[test]
    fn sqlite_save_and_search_roundtrip_cjk_and_english() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "m1",
            Some("alice"),
            Visibility::Private,
            "台中花園規劃報告",
        ))
        .expect("save cjk");
        db.save(&row(
            "m2",
            Some("alice"),
            Visibility::Private,
            "train schedule alpha",
        ))
        .expect("save en");

        let hits = db
            .search(&MemoryQuery {
                query: "花園".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("search cjk");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.id, "m1");

        let hits = db
            .search(&MemoryQuery {
                query: "train".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("search en");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.id, "m2");
    }

    #[test]
    fn sqlite_enforces_principal_isolation() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "priv_a",
            Some("alice"),
            Visibility::Private,
            "alice secret note",
        ))
        .expect("save alice private");
        db.save(&row(
            "shared1",
            None,
            Visibility::Shared,
            "team shared note",
        ))
        .expect("save shared");

        let bob = db
            .search(&MemoryQuery {
                query: "note".to_string(),
                principal_id: Some("bob".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("bob search");
        assert_eq!(bob.len(), 1);
        assert_eq!(bob[0].row.id, "shared1");

        let alice = db
            .search(&MemoryQuery {
                query: "note".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("alice search");
        assert_eq!(alice.len(), 2);

        assert_eq!(db.list(Some("bob"), 10).expect("bob list").len(), 1);
        assert_eq!(db.list(Some("alice"), 10).expect("alice list").len(), 2);
        assert_eq!(db.list(None, 10).expect("anon list").len(), 1);
    }

    #[test]
    fn sqlite_feedback_adjusts_trust_and_reorders() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "good",
            Some("alice"),
            Visibility::Private,
            "train schedule alpha",
        ))
        .expect("save good");
        db.save(&row(
            "bad",
            Some("alice"),
            Visibility::Private,
            "train schedule beta",
        ))
        .expect("save bad");

        let up = db
            .record_feedback("good", true)
            .expect("fb good")
            .expect("good exists");
        assert!(up.trust_score > 0.5);
        assert_eq!(up.helpful_count, 1);

        let down = db
            .record_feedback("bad", false)
            .expect("fb bad")
            .expect("bad exists");
        assert!(down.trust_score < 0.5);

        assert!(
            db.record_feedback("nope", true)
                .expect("fb missing")
                .is_none()
        );

        let hits = db
            .search(&MemoryQuery {
                query: "train schedule".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].row.id, "good");
        assert_eq!(hits[1].row.id, "bad");
    }

    #[test]
    fn sqlite_feedback_clamps_trust_to_unit_range() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("m", Some("alice"), Visibility::Private, "clamp me"))
            .expect("save");
        for _ in 0..20 {
            db.record_feedback("m", false).expect("fb").expect("exists");
        }
        let r = db.list(Some("alice"), 1).expect("list").pop().expect("row");
        assert!(r.trust_score >= 0.0);
        for _ in 0..50 {
            db.record_feedback("m", true).expect("fb").expect("exists");
        }
        let r = db.list(Some("alice"), 1).expect("list").pop().expect("row");
        assert!(r.trust_score <= 1.0);
    }

    #[test]
    fn sqlite_semantic_mode_widens_recall_via_tags_and_scope() {
        let db = SqliteBackend::open_in_memory().expect("open");
        let mut r = row("m", Some("alice"), Visibility::Private, "alpha beta gamma");
        r.scope = "project:trains".to_string();
        r.tags = vec!["railway".to_string()];
        db.save(&r).expect("save");

        let q = |query: &str, mode: SearchMode| MemoryQuery {
            query: query.to_string(),
            principal_id: Some("alice".to_string()),
            scope: None,
            tags: Vec::new(),
            limit: 10,
            mode,
            query_embedding: None,
            min_cosine: 0.0,
        };

        assert_eq!(
            db.search(&q("railway", SearchMode::Plain))
                .expect("p")
                .len(),
            0
        );
        let sem = db.search(&q("railway", SearchMode::Semantic)).expect("s");
        assert_eq!(sem.len(), 1);
        assert_eq!(sem[0].row.id, "m");

        assert_eq!(
            db.search(&q("alpha", SearchMode::Plain)).expect("p2").len(),
            1
        );
        assert_eq!(
            db.search(&q("alpha", SearchMode::Semantic))
                .expect("s2")
                .len(),
            1
        );
    }

    #[test]
    fn sqlite_outbox_enqueue_list_remove_idempotent() {
        let db = SqliteBackend::open_in_memory().expect("open");
        assert_eq!(db.outbox_len().expect("len"), 0);

        db.enqueue_outbox("a").expect("enq a");
        db.enqueue_outbox("b").expect("enq b");
        db.enqueue_outbox("a").expect("enq a again");
        assert_eq!(db.outbox_len().expect("len"), 2);

        let ids = db.outbox_ids().expect("ids");
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);

        db.remove_outbox("a").expect("rm a");
        assert_eq!(db.outbox_ids().expect("ids2"), vec!["b".to_string()]);
        db.remove_outbox("b").expect("rm b");
        assert_eq!(db.outbox_len().expect("len3"), 0);
    }

    #[test]
    fn sqlite_identity_mint_is_idempotent_and_no_clobber() {
        let db = SqliteBackend::open_in_memory().expect("open");
        assert!(db.get_principal("discord:1").expect("get").is_none());

        assert!(db.mint_identity("discord:1", "p_aaa").expect("mint1"));
        assert_eq!(
            db.get_principal("discord:1").expect("get2").as_deref(),
            Some("p_aaa")
        );
        assert!(!db.mint_identity("discord:1", "p_bbb").expect("mint2"));
        assert_eq!(
            db.get_principal("discord:1").expect("get3").as_deref(),
            Some("p_aaa")
        );
        db.set_identity("discord:1", "local").expect("set");
        assert_eq!(
            db.get_principal("discord:1").expect("get4").as_deref(),
            Some("local")
        );
        db.set_identity("discord:2", "local").expect("set new");
        assert_eq!(
            db.get_principal("discord:2").expect("get5").as_deref(),
            Some("local")
        );
    }

    #[test]
    fn sqlite_get_by_id_reads_current_row() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("g1", Some("alice"), Visibility::Private, "fetch me"))
            .expect("save");
        let got = db.get_by_id("g1").expect("get").expect("exists");
        assert_eq!(got.text, "fetch me");
        assert!(db.get_by_id("nope").expect("get none").is_none());
    }

    #[test]
    fn list_principals_returns_distinct() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("a1", Some("alice"), Visibility::Private, "note 1"))
            .expect("save a1");
        db.save(&row("a2", Some("alice"), Visibility::Private, "note 2"))
            .expect("save a2");
        db.save(&row("b1", Some("bob"), Visibility::Private, "note 3"))
            .expect("save b1");
        db.save(&row("s1", None, Visibility::Shared, "shared note"))
            .expect("save shared");

        let mut ps = db.list_principals().expect("principals");
        ps.sort();
        assert_eq!(ps, vec!["alice".to_string(), "bob".to_string()]);
    }

    #[test]
    fn archived_visibility_excluded_from_search_and_list_own_but_get_by_id_still_returns() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "live",
            Some("alice"),
            Visibility::Private,
            "alpha note",
        ))
        .expect("save live");
        db.save(&row(
            "gone",
            Some("alice"),
            Visibility::Archived,
            "alpha archived",
        ))
        .expect("save archived");

        let hits = db
            .search(&MemoryQuery {
                query: "alpha".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.id, "live");

        let own = db.list_own("alice", 10).expect("list_own");
        assert_eq!(own.len(), 1);
        assert_eq!(own[0].id, "live");

        let got = db.get_by_id("gone").expect("get").expect("exists");
        assert_eq!(got.visibility, Visibility::Archived);
    }

    #[test]
    fn trigram_similarity_basic() {
        assert!((trigram_similarity("hello", "hello") - 1.0).abs() < f32::EPSILON);
        assert!(trigram_similarity("hello world", "hello") > 0.0);
        assert_eq!(trigram_similarity("abc", "xyz"), 0.0);
    }

    #[test]
    #[ignore = "needs live PostgreSQL; run with DATABASE_URL set and --ignored"]
    fn pg_backend_roundtrip() {
        let url = match std::env::var("DATABASE_URL") {
            Ok(url) if !url.is_empty() => url,
            _ => return,
        };
        let db = PgBackend::connect(&url).expect("connect");
        db.ping().expect("ping");

        let principal = format!("test_principal_{}", super_now());
        let id = format!("mem_test_{}", super_now());
        let mut r = row(
            &id,
            Some(&principal),
            Visibility::Private,
            "台中花園規劃 train schedule",
        );
        r.tags = vec!["wombat".to_string()];

        db.save(&r).expect("save");
        let hits = db
            .search(&MemoryQuery {
                query: "花園".to_string(),
                principal_id: Some(principal.clone()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("search");
        assert!(hits.iter().any(|h| h.row.id == id));

        let plain_travel = db
            .search(&MemoryQuery {
                query: "wombat".to_string(),
                principal_id: Some(principal.clone()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("plain travel");
        assert!(!plain_travel.iter().any(|h| h.row.id == id));
        let sem_travel = db
            .search(&MemoryQuery {
                query: "wombat".to_string(),
                principal_id: Some(principal.clone()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Semantic,
                query_embedding: None,
                min_cosine: 0.0,
            })
            .expect("semantic travel");
        assert!(sem_travel.iter().any(|h| h.row.id == id));

        let updated = db.record_feedback(&id, true).expect("fb").expect("exists");
        assert!(updated.trust_score > 0.5);

        let mut client = db.pool.get().expect("conn");
        client
            .execute(
                "DELETE FROM memories WHERE principal_id = $1",
                &[&principal],
            )
            .expect("cleanup");
    }

    fn super_now() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default()
    }

    /// 以 PRAGMA table_info 判斷 memories 是否已有 embedding 欄。
    fn has_embedding_column(db: &SqliteBackend) -> bool {
        db.with_connection(|conn| {
            let mut stmt = conn.prepare("PRAGMA table_info(memories)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(cols.iter().any(|c| c == "embedding"))
        })
        .expect("pragma")
    }

    /// 建一個帶查詢向量的語意查詢。
    fn q_embed(principal: &str, query: &str, embedding: Vec<f32>, min_cosine: f32) -> MemoryQuery {
        MemoryQuery {
            query: query.to_string(),
            principal_id: Some(principal.to_string()),
            scope: None,
            tags: Vec::new(),
            limit: 10,
            mode: SearchMode::Semantic,
            query_embedding: Some(embedding),
            min_cosine,
        }
    }

    #[test]
    fn sqlite_embedding_column_present_on_fresh_and_migrated_mirror() {
        let db = SqliteBackend::open_in_memory().expect("open");
        assert!(
            has_embedding_column(&db),
            "fresh mirror should have embedding"
        );

        db.with_connection(|conn| {
            conn.execute_batch("ALTER TABLE memories DROP COLUMN embedding;")?;
            Ok(())
        })
        .expect("drop column");
        assert!(
            !has_embedding_column(&db),
            "legacy table should lack embedding"
        );

        db.with_connection(|conn| SqliteBackend::ensure_memories_embedding_column(conn))
            .expect("migrate");
        assert!(
            has_embedding_column(&db),
            "migration should re-add embedding"
        );
        db.with_connection(|conn| SqliteBackend::ensure_memories_embedding_column(conn))
            .expect("migrate idempotent");
        assert!(has_embedding_column(&db));
    }

    #[test]
    fn sqlite_set_and_get_embedding_roundtrip() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("m1", Some("alice"), Visibility::Private, "note"))
            .expect("save");
        let v = vec![0.1f32, -0.2, 0.3, 0.4];
        let blob = crate::memory_embed::vec_to_blob(&v);
        db.set_embedding("m1", &blob).expect("set");
        let missing = db.rows_missing_embedding(10).expect("missing");
        assert!(!missing.iter().any(|(id, _, _)| id == "m1"));
        let got: Vec<u8> = db
            .with_connection(|conn| {
                conn.query_row("SELECT embedding FROM memories WHERE id='m1'", [], |r| {
                    r.get::<_, Vec<u8>>(0)
                })
                .map_err(Into::into)
            })
            .expect("read blob");
        assert_eq!(crate::memory_embed::blob_to_vec(&got).unwrap(), v);
    }

    #[test]
    fn sqlite_search_ranks_by_cosine_when_query_embedding_present() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("near", Some("alice"), Visibility::Private, "text a"))
            .expect("save near");
        db.save(&row("far", Some("alice"), Visibility::Private, "text b"))
            .expect("save far");
        db.set_embedding(
            "near",
            &crate::memory_embed::vec_to_blob(&[1.0, 0.1, 0.0, 0.0]),
        )
        .expect("emb near");
        db.set_embedding(
            "far",
            &crate::memory_embed::vec_to_blob(&[0.0, 0.0, 1.0, 0.1]),
        )
        .expect("emb far");
        let hits = db
            .search(&q_embed("alice", "任意查詢", vec![1.0, 0.0, 0.0, 0.0], 0.0))
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].row.id, "near", "cosine 較高者應排前");
    }

    #[test]
    fn sqlite_search_drops_below_min_cosine() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row("ortho", Some("alice"), Visibility::Private, "text"))
            .expect("save");
        db.set_embedding(
            "ortho",
            &crate::memory_embed::vec_to_blob(&[0.0, 1.0, 0.0, 0.0]),
        )
        .expect("emb");
        let hits = db
            .search(&q_embed("alice", "q", vec![1.0, 0.0, 0.0, 0.0], 0.5))
            .expect("search");
        assert!(hits.is_empty(), "cosine 0 < min_cosine 0.5 應被丟棄");
    }

    #[test]
    fn sqlite_search_falls_back_to_trigram_when_query_embedding_none() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "m1",
            Some("alice"),
            Visibility::Private,
            "台中花園規劃報告",
        ))
        .expect("save");
        let hits = db
            .search(&MemoryQuery {
                query: "花園".to_string(),
                principal_id: Some("alice".to_string()),
                scope: None,
                tags: Vec::new(),
                limit: 10,
                mode: SearchMode::Plain,
                query_embedding: None,
                min_cosine: 0.78,
            })
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].row.id, "m1");
    }

    #[test]
    fn sqlite_search_mixed_backfill_rows() {
        let db = SqliteBackend::open_in_memory().expect("open");
        db.save(&row(
            "embedded",
            Some("alice"),
            Visibility::Private,
            "alpha text",
        ))
        .expect("save embedded");
        db.set_embedding(
            "embedded",
            &crate::memory_embed::vec_to_blob(&[1.0, 0.0, 0.0, 0.0]),
        )
        .expect("emb");
        db.save(&row(
            "legacy",
            Some("alice"),
            Visibility::Private,
            "beta query note",
        ))
        .expect("save legacy");

        let hits = db
            .search(&q_embed("alice", "beta", vec![1.0, 0.0, 0.0, 0.0], 0.5))
            .expect("search");
        let ids: Vec<&str> = hits.iter().map(|h| h.row.id.as_str()).collect();
        assert!(ids.contains(&"embedded"), "embedded 應由 cosine 召回");
        assert!(ids.contains(&"legacy"), "legacy 應由 trigram 逐列退回召回");
    }
}

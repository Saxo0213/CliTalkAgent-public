use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::memory_db::{
    DbError, DbResult, MemoryBackend, MemoryHit, MemoryQuery, MemoryRow, SearchMode, Visibility,
};
use crate::memory_runtime::MemoryDb;
use crate::model::MemoryEntry;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveMemoryInput {
    pub scope: Option<String>,
    pub text: String,
    pub tags: Option<Vec<String>>,
    pub source: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SearchMemoryInput {
    pub query: String,
    #[serde(default, deserialize_with = "de_lenient_opt_usize")]
    pub limit: Option<usize>,
    pub scope: Option<String>,
    pub tags: Option<Vec<String>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryFeedbackInput {
    pub id: String,
    #[serde(deserialize_with = "de_lenient_bool")]
    pub helpful: bool,
}

/// 寬鬆數字反序列化：接受 JSON 數字，也接受數字字串（`"5"`）；空字串視為 `None`。
fn de_lenient_opt_usize<'de, D>(deserializer: D) -> Result<Option<usize>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match Option::<serde_json::Value>::deserialize(deserializer)? {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(number)) => number
            .as_u64()
            .map(|value| Some(value as usize))
            .ok_or_else(|| D::Error::custom("limit 必須是非負整數")),
        Some(serde_json::Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            text.parse::<usize>()
                .map(Some)
                .map_err(|_| D::Error::custom(format!("limit 不是有效的數字：{text}")))
        }
        Some(other) => Err(D::Error::custom(format!("limit 型別不支援：{other}"))),
    }
}

/// 寬鬆布林反序列化：接受 JSON 布林、`"true"`/`"false"`/`"yes"`/`"no"`/`"1"`/`"0"` 字串與數字 1/0。
fn de_lenient_bool<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::Bool(value) => Ok(value),
        serde_json::Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Ok(true),
            "false" | "no" | "0" => Ok(false),
            other => Err(D::Error::custom(format!(
                "helpful 不是有效的布林值：{other}"
            ))),
        },
        serde_json::Value::Number(number) => match number.as_i64() {
            Some(1) => Ok(true),
            Some(0) => Ok(false),
            _ => Err(D::Error::custom("helpful 只接受 1 或 0")),
        },
        other => Err(D::Error::custom(format!("helpful 型別不支援：{other}"))),
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySearchHit {
    pub entry: MemoryEntry,
    pub score: usize,
    pub snippet: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct MemoryFile {
    entries: Vec<MemoryEntry>,
}

/// 分層 per-agent 記憶庫：有 DB 句柄時讀寫走 PostgreSQL／SQLite 鏡像，否則走 JSON 檔
/// （`memory.json` 唯讀、`shared/memory.json` 共用層、`agents/<slug(scope)>/memory.json` 各 agent 層）。
pub struct MemoryStore {
    root: Option<PathBuf>,
    db: Option<MemoryDb>,
    owner_principal: String,
    embed_min_cosine: f32,
}

const DEFAULT_EMBED_MIN_COSINE: f32 = 0.78;

pub const LOCAL_PRINCIPAL: &str = "local";

const PRE_PRINCIPAL_VISIBILITY: Visibility = Visibility::Private;

static ID_SEQ: AtomicU64 = AtomicU64::new(0);

const DEDUP_SIMILARITY_THRESHOLD: f32 = 0.9;

impl MemoryStore {
    /// 純 JSON 後備建構（不接 DB）。
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        Self {
            root: data_dir,
            db: None,
            owner_principal: LOCAL_PRINCIPAL.to_string(),
            embed_min_cosine: DEFAULT_EMBED_MIN_COSINE,
        }
    }

    /// 接上記憶 DB 句柄的建構，擁有者預設為 [`LOCAL_PRINCIPAL`]；`db = Some` 時讀寫一律走 DB。
    pub fn with_db(data_dir: Option<PathBuf>, db: Option<MemoryDb>) -> Self {
        Self {
            root: data_dir,
            db,
            owner_principal: LOCAL_PRINCIPAL.to_string(),
            embed_min_cosine: DEFAULT_EMBED_MIN_COSINE,
        }
    }

    /// 綁定特定擁有者 principal 的建構：DB 路徑下寫入歸該人，讀取只看該人加 shared/system；空字串退回本機 principal。
    pub fn with_db_owner(data_dir: Option<PathBuf>, db: Option<MemoryDb>, owner: String) -> Self {
        let owner = if owner.trim().is_empty() {
            LOCAL_PRINCIPAL.to_string()
        } else {
            owner
        };
        Self {
            root: data_dir,
            db,
            owner_principal: owner,
            embed_min_cosine: DEFAULT_EMBED_MIN_COSINE,
        }
    }

    /// 設定語意召回的 cosine 門檻，回傳 self 以便鏈式呼叫。
    pub fn with_embed_min_cosine(mut self, min_cosine: f32) -> Self {
        self.embed_min_cosine = min_cosine;
        self
    }

    /// 寫入一筆記憶並回傳條目；scope 為空時用 `global`。DB 路徑下同 principal 與 scope 內
    /// 若已有 trigram 近重複，直接回傳既有條目而不新增。
    pub fn save(&self, input: SaveMemoryInput) -> io::Result<MemoryEntry> {
        let scope = input
            .scope
            .filter(|scope| !scope.trim().is_empty())
            .unwrap_or_else(|| String::from("global"));
        if let Some(db) = &self.db {
            if let Some(existing) = db_find_near_duplicate(
                db,
                &self.owner_principal,
                &scope,
                &input.text,
                DEDUP_SIMILARITY_THRESHOLD,
            )
            .map_err(to_io)?
            {
                return Ok(row_to_entry(existing));
            }
            let row = MemoryRow {
                id: new_memory_id(),
                scope,
                principal_id: Some(self.owner_principal.clone()),
                user_key: None,
                visibility: PRE_PRINCIPAL_VISIBILITY,
                text: input.text,
                tags: input.tags.unwrap_or_default(),
                source: input.source,
                created_ms: now_ms() as i64,
                trust_score: crate::model::default_trust_score(),
                helpful_count: 0,
                retrieval_count: 0,
            };
            db_write_row(db, &row).map_err(to_io)?;
            return Ok(row_to_entry(row));
        }
        let target = self.write_path_for_scope(&scope);
        let _lock = target
            .as_ref()
            .map(|path| FileLock::acquire(path))
            .transpose()?;
        let mut file = load_file(target.as_ref())?;
        let entry = MemoryEntry {
            id: format!("mem_{:x}_{}", now_ms(), file.entries.len() + 1),
            scope,
            text: input.text,
            tags: input.tags.unwrap_or_default(),
            source: input.source,
            created_at: now_ms(),
            trust_score: crate::model::default_trust_score(),
            helpful_count: 0,
            retrieval_count: 0,
        };
        file.entries.push(entry.clone());
        persist_file(target.as_ref(), &file)?;
        Ok(entry)
    }

    /// 對某條記憶回饋有用或沒用，調整其 trust_score（有用 +0.05、沒用 -0.10，夾在 [0,1]）。
    /// 回傳更新後的條目；找不到或擁有者看不到該列時回 `Ok(None)`。JSON 路徑只改可寫檔，不改唯讀的舊全域檔。
    pub fn record_feedback(&self, input: MemoryFeedbackInput) -> io::Result<Option<MemoryEntry>> {
        if let Some(db) = &self.db {
            let visible = db
                .sqlite
                .get_by_id(&input.id)
                .map_err(to_io)?
                .is_some_and(|row| row_visible_to(&row, &self.owner_principal));
            if !visible {
                return Ok(None);
            }
            let updated = db_record_feedback(db, &input.id, input.helpful).map_err(to_io)?;
            return Ok(updated.map(row_to_entry));
        }
        let Some(root) = self.root.as_ref() else {
            return Ok(None);
        };
        let legacy = root.join("memory.json");
        for path in self.read_paths() {
            if path == legacy || !path.exists() {
                continue;
            }
            let _lock = FileLock::acquire(&path)?;
            let mut file = load_file(Some(&path))?;
            if let Some(entry) = file.entries.iter_mut().find(|entry| entry.id == input.id) {
                apply_feedback(entry, input.helpful);
                let updated = entry.clone();
                persist_file(Some(&path), &file)?;
                return Ok(Some(updated));
            }
        }
        Ok(None)
    }

    /// 對某條記憶加一個小幅 trust delta（夾 [0,1]）。`count_helpful=true` 時 helpful_count +1，
    /// retrieval_count 一律 +1。回傳更新後條目；找不到回 `Ok(None)`。
    pub fn record_trust_delta(
        &self,
        id: &str,
        delta: f64,
        count_helpful: bool,
    ) -> io::Result<Option<MemoryEntry>> {
        let helpful_inc = if count_helpful { 1 } else { 0 };
        if let Some(db) = &self.db {
            let updated = db_record_trust_delta(db, id, delta, helpful_inc).map_err(to_io)?;
            return Ok(updated.map(row_to_entry));
        }
        let Some(root) = self.root.as_ref() else {
            return Ok(None);
        };
        let legacy = root.join("memory.json");
        for path in self.read_paths() {
            if path == legacy || !path.exists() {
                continue;
            }
            let _lock = FileLock::acquire(&path)?;
            let mut file = load_file(Some(&path))?;
            if let Some(entry) = file.entries.iter_mut().find(|entry| entry.id == id) {
                entry.trust_score = (entry.trust_score + delta as f32).clamp(0.0, 1.0);
                if count_helpful {
                    entry.helpful_count = entry.helpful_count.saturating_add(1);
                }
                entry.retrieval_count = entry.retrieval_count.saturating_add(1);
                let updated = entry.clone();
                persist_file(Some(&path), &file)?;
                return Ok(Some(updated));
            }
        }
        Ok(None)
    }

    /// 直接寫回一整列（SQLite 鏡像加 PG），不做 `save` 的近重複預檢。無 DB 時不動作並回 `None`。
    pub fn update_row(&self, row: &MemoryRow) -> io::Result<Option<MemoryRow>> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        db_write_row(db, row).map_err(to_io)?;
        Ok(Some(row.clone()))
    }

    /// 把某列軟封存（visibility 設為 Archived），不硬刪。找不到該 id 或無 DB 時回 `Ok(None)`。
    pub fn archive_by_id(&self, id: &str) -> io::Result<Option<MemoryRow>> {
        let Some(db) = &self.db else {
            return Ok(None);
        };
        db_archive_by_id(db, id).map_err(to_io)
    }

    /// 列出某 principal 自己的私有記憶（不含 shared/system 與 archived），舊到新。
    pub fn list_own(&self, owner: &str, limit: usize) -> io::Result<Vec<MemoryRow>> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        db_list_own(db, owner, limit).map_err(to_io)
    }

    /// 列出所有出現過的 principal_id（去重）；無 DB 時回空。
    pub fn list_principals(&self) -> io::Result<Vec<String>> {
        let Some(db) = &self.db else {
            return Ok(Vec::new());
        };
        db_list_principals(db).map_err(to_io)
    }

    pub fn list(&self) -> io::Result<Vec<MemoryEntry>> {
        if let Some(db) = &self.db {
            let rows = db_list(db, &self.owner_principal, DB_LIST_LIMIT).map_err(to_io)?;
            return Ok(rows.into_iter().map(row_to_entry).collect());
        }
        Ok(self.load_all()?.entries)
    }

    pub fn search(&self, input: SearchMemoryInput) -> io::Result<Vec<MemoryEntry>> {
        Ok(self
            .search_ranked(input)?
            .into_iter()
            .map(|hit| hit.entry)
            .collect())
    }

    pub fn search_ranked(&self, input: SearchMemoryInput) -> io::Result<Vec<MemorySearchHit>> {
        if self.db.is_some() {
            return self.db_search(input, SearchMode::Plain);
        }
        let query = input.query.to_ascii_lowercase();
        let tokens = tokenize(&query);
        self.search_ranked_with(input, &query, &tokens, score_entry)
    }

    pub fn search_semantic_ranked(
        &self,
        input: SearchMemoryInput,
    ) -> io::Result<Vec<MemorySearchHit>> {
        if self.db.is_some() {
            return self.db_search(input, SearchMode::Semantic);
        }
        let query = input.query.to_ascii_lowercase();
        let tokens = semantic_tokens(&query);
        self.search_ranked_with(input, &query, &tokens, score_semantic_entry)
    }

    /// DB 路徑檢索：建查詢、取後端命中，映射成 `MemorySearchHit`（snippet 依 query token 切出）。
    fn db_search(
        &self,
        input: SearchMemoryInput,
        mode: SearchMode,
    ) -> io::Result<Vec<MemorySearchHit>> {
        let db = self.db.as_ref().expect("db_search called without db");
        let scope = input
            .scope
            .map(|scope| scope.to_ascii_lowercase())
            .filter(|scope| !scope.is_empty());
        let tags = input
            .tags
            .unwrap_or_default()
            .into_iter()
            .filter(|tag| !tag.trim().is_empty())
            .collect::<Vec<_>>();
        let query_embedding = if matches!(mode, SearchMode::Semantic) {
            crate::memory_embed::embed_query(&input.query)
        } else {
            None
        };
        let query = MemoryQuery {
            query: input.query.clone(),
            principal_id: Some(self.owner_principal.clone()),
            scope,
            tags,
            limit: input.limit.unwrap_or(20),
            mode,
            query_embedding,
            min_cosine: self.embed_min_cosine,
        };
        let hits = db_search_rows(db, &query).map_err(to_io)?;
        let tokens = tokenize(&input.query.to_ascii_lowercase());
        Ok(hits
            .into_iter()
            .map(|hit| hit_to_search_hit(hit, &tokens))
            .collect())
    }

    fn search_ranked_with(
        &self,
        input: SearchMemoryInput,
        query: &str,
        tokens: &[String],
        scorer: fn(&MemoryEntry, &str, &[String]) -> usize,
    ) -> io::Result<Vec<MemorySearchHit>> {
        let limit = input.limit.unwrap_or(20);
        let scope = input
            .scope
            .map(|scope| scope.to_ascii_lowercase())
            .filter(|scope| !scope.is_empty());
        let tags = input.tags.unwrap_or_default();
        let tag_filters = tags
            .iter()
            .map(|tag| tag.to_ascii_lowercase())
            .filter(|tag| !tag.is_empty())
            .collect::<Vec<_>>();
        let mut hits = self
            .load_all()?
            .entries
            .into_iter()
            .filter(|entry| {
                scope
                    .as_ref()
                    .map(|scope| entry.scope.to_ascii_lowercase() == *scope)
                    .unwrap_or(true)
            })
            .filter(|entry| {
                tag_filters.is_empty()
                    || tag_filters.iter().all(|wanted| {
                        entry
                            .tags
                            .iter()
                            .any(|tag| tag.to_ascii_lowercase() == *wanted)
                    })
            })
            .filter_map(|entry| {
                let base = scorer(&entry, query, tokens);
                if base == 0 {
                    return None;
                }
                let weighted = ((base as f32) * (0.5 + entry.trust_score)).round() as usize;
                Some(MemorySearchHit {
                    snippet: snippet_for(&entry.text, &tokens),
                    entry,
                    score: weighted.max(1),
                })
            })
            .collect::<Vec<_>>();
        hits.sort_by(|left, right| {
            right
                .score
                .cmp(&left.score)
                .then_with(|| right.entry.created_at.cmp(&left.entry.created_at))
        });
        hits.truncate(limit);
        Ok(hits)
    }

    /// 決定某 scope 的寫入目標檔：`global`/`shared`/空為共用層，其餘為該 agent 的檔。
    fn write_path_for_scope(&self, scope: &str) -> Option<PathBuf> {
        let root = self.root.as_ref()?;
        let normalized = scope.trim().to_ascii_lowercase();
        if normalized.is_empty() || normalized == "global" || normalized == "shared" {
            Some(root.join("shared").join("memory.json"))
        } else {
            Some(root.join("agents").join(slug(scope)).join("memory.json"))
        }
    }

    /// 所有要合併讀取的檔：舊全域檔、shared 與每個 agents/* 子資料夾。
    fn read_paths(&self) -> Vec<PathBuf> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut paths = vec![
            root.join("memory.json"),
            root.join("shared").join("memory.json"),
        ];
        if let Ok(entries) = fs::read_dir(root.join("agents")) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    paths.push(entry.path().join("memory.json"));
                }
            }
        }
        paths
    }

    /// 合併所有 read_paths 的條目，依 created_at 由新到舊排序。
    fn load_all(&self) -> io::Result<MemoryFile> {
        let mut entries = Vec::new();
        for path in self.read_paths() {
            entries.extend(load_file(Some(&path))?.entries);
        }
        entries.sort_by(|left, right| right.created_at.cmp(&left.created_at));
        Ok(MemoryFile { entries })
    }
}

/// 把 scope 化為安全的資料夾名（只留英數、底線、連字號，其餘轉底線）。
fn slug(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        String::from("_")
    } else {
        cleaned
    }
}

fn load_file(path: Option<&PathBuf>) -> io::Result<MemoryFile> {
    let Some(path) = path else {
        return Ok(MemoryFile::default());
    };
    if !path.exists() {
        return Ok(MemoryFile::default());
    }
    let raw = fs::read_to_string(path)?;
    serde_json::from_str(&raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn persist_file(path: Option<&PathBuf>, file: &MemoryFile) -> io::Result<()> {
    let Some(path) = path else {
        return Ok(());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = crate::atomic_write::unique_tmp_path(path);
    let raw = serde_json::to_string_pretty(file)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(&tmp, raw)?;
    fs::rename(tmp, path)?;
    Ok(())
}

fn tokenize(query: &str) -> Vec<String> {
    query
        .split(|ch: char| !ch.is_alphanumeric())
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

fn semantic_tokens(query: &str) -> Vec<String> {
    let mut tokens = tokenize(query);
    let originals = tokens.clone();
    for token in originals {
        if token.len() > 4 {
            if let Some((idx, _)) = token.char_indices().next_back() {
                tokens.push(token[..idx].to_string());
            }
        }
        if token.ends_with("ing") && token.len() > 5 {
            tokens.push(token.trim_end_matches("ing").to_string());
        }
        if token.ends_with("ed") && token.len() > 4 {
            tokens.push(token.trim_end_matches("ed").to_string());
        }
        if token.ends_with('s') && token.len() > 3 {
            tokens.push(token.trim_end_matches('s').to_string());
        }
    }
    tokens.sort();
    tokens.dedup();
    tokens
}

fn score_entry(entry: &MemoryEntry, query: &str, tokens: &[String]) -> usize {
    let text = entry.text.to_ascii_lowercase();
    let mut score = 0;
    if !query.is_empty() && text.contains(query) {
        score += 20 + query.len();
    }
    for token in tokens {
        if text.contains(token) {
            score += 8 + token.len();
        }
        for tag in &entry.tags {
            if tag.to_ascii_lowercase().contains(token) {
                score += 12 + token.len();
            }
        }
        if entry.scope.to_ascii_lowercase().contains(token) {
            score += 6 + token.len();
        }
    }
    score
}

fn score_semantic_entry(entry: &MemoryEntry, query: &str, tokens: &[String]) -> usize {
    let mut score = score_entry(entry, query, tokens);
    let haystack =
        format!("{} {} {}", entry.scope, entry.tags.join(" "), entry.text).to_ascii_lowercase();
    let entry_tokens = semantic_tokens(&haystack);
    if tokens.is_empty() || entry_tokens.is_empty() {
        return score;
    }
    let overlap = tokens
        .iter()
        .filter(|token| entry_tokens.iter().any(|entry_token| entry_token == *token))
        .count();
    score += overlap * 10;
    if overlap > 0 {
        let denominator = tokens.len().max(entry_tokens.len()).max(1);
        score += (overlap * 100) / denominator;
    }
    score
}

fn snippet_for(text: &str, tokens: &[String]) -> String {
    let lower = text.to_ascii_lowercase();
    let start = tokens
        .iter()
        .filter_map(|token| lower.find(token))
        .min()
        .unwrap_or(0);
    let start = start.saturating_sub(60);
    let mut snippet = text.chars().skip(start).take(180).collect::<String>();
    if start > 0 {
        snippet.insert_str(0, "...");
    }
    if text.chars().count() > start + snippet.chars().count() {
        snippet.push_str("...");
    }
    snippet
}

/// 套用一次回饋到記憶條目：調整 trust_score（有用 +0.05、沒用 -0.10）並累計計數。
fn apply_feedback(entry: &mut MemoryEntry, helpful: bool) {
    let delta = if helpful { 0.05 } else { -0.10 };
    entry.trust_score = (entry.trust_score + delta).clamp(0.0, 1.0);
    if helpful {
        entry.helpful_count = entry.helpful_count.saturating_add(1);
    }
    entry.retrieval_count = entry.retrieval_count.saturating_add(1);
}

/// 跨 process 的 advisory 檔案鎖：以原子建立 `<target>.lock` 為互斥旗標，drop 時移除。
/// 取不到鎖時自旋等待，超過 STALE_AFTER 視為殘留鎖並強制移除。
struct FileLock {
    path: PathBuf,
}

impl FileLock {
    const STALE_AFTER: Duration = Duration::from_secs(5);
    const SPIN: Duration = Duration::from_millis(20);

    fn acquire(target: &Path) -> io::Result<Self> {
        let path = lock_path_for(target);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let start = Instant::now();
        loop {
            match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(_) => return Ok(FileLock { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    if start.elapsed() > Self::STALE_AFTER {
                        let _ = fs::remove_file(&path);
                    }
                    std::thread::sleep(Self::SPIN);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// 把 `<dir>/memory.json` 對應到 `<dir>/memory.json.lock`。
fn lock_path_for(target: &Path) -> PathBuf {
    let mut name = target
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".lock");
    target.with_file_name(name)
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

const DB_LIST_LIMIT: usize = 100_000;

/// 把後端 `DbError` 轉成 `io::Error`。
fn to_io(err: DbError) -> io::Error {
    io::Error::other(err.to_string())
}

/// 產生記憶 id：`mem_<毫秒>_<序號>_<隨機>`。
fn new_memory_id() -> String {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 4];
    let _ = getrandom::getrandom(&mut buf);
    let rnd = buf.iter().fold(0u32, |acc, &b| (acc << 8) | b as u32);
    format!("mem_{:x}_{:x}_{:x}", now_ms(), seq, rnd)
}

/// 寫一列：先寫 SQLite 鏡像並嘗試嵌入，再試 PG；PG 不通（或不在）就把 id 排進 outbox。
/// 只有鏡像寫入失敗才回 `Err`。
fn db_write_row(db: &MemoryDb, row: &MemoryRow) -> DbResult<()> {
    db.sqlite.save(row)?;
    let passage = if row.tags.is_empty() {
        row.text.clone()
    } else {
        format!("{} {}", row.text, row.tags.join(" "))
    };
    if let Some(v) = crate::memory_embed::embed_passage(&passage) {
        let _ = db
            .sqlite
            .set_embedding(&row.id, &crate::memory_embed::vec_to_blob(&v));
    }
    let pg_ok = match &db.pg {
        Some(pg) => pg.save(row).is_ok(),
        None => false,
    };
    if !pg_ok {
        let _ = db.sqlite.enqueue_outbox(&row.id);
    }
    Ok(())
}

/// 某列對某擁有者 principal 是否可見：`principal_id = 擁有者` 或 visibility 為 shared／system。
fn row_visible_to(row: &MemoryRow, owner: &str) -> bool {
    row.principal_id.as_deref() == Some(owner)
        || matches!(row.visibility, Visibility::Shared | Visibility::System)
}

/// 回饋：先套用到鏡像並回傳更新後列，再試 PG；PG 不通就排 outbox。鏡像找不到該 id 時回 `None`。
fn db_record_feedback(db: &MemoryDb, id: &str, helpful: bool) -> DbResult<Option<MemoryRow>> {
    let updated = db.sqlite.record_feedback(id, helpful)?;
    if updated.is_none() {
        return Ok(None);
    }
    let pg_ok = match &db.pg {
        Some(pg) => pg
            .record_feedback(id, helpful)
            .map(|row| row.is_some())
            .unwrap_or(false),
        None => false,
    };
    if !pg_ok {
        let _ = db.sqlite.enqueue_outbox(id);
    }
    Ok(updated)
}

/// 套用 trust delta：先套用到鏡像並回傳更新後列，再試 PG；PG 不通就排 outbox。鏡像找不到該 id 時回 `None`。
fn db_record_trust_delta(
    db: &MemoryDb,
    id: &str,
    delta: f64,
    helpful_inc: i32,
) -> DbResult<Option<MemoryRow>> {
    let updated = db.sqlite.record_trust_delta(id, delta, helpful_inc)?;
    if updated.is_none() {
        return Ok(None);
    }
    let pg_ok = match &db.pg {
        Some(pg) => pg
            .record_trust_delta(id, delta, helpful_inc)
            .map(|row| row.is_some())
            .unwrap_or(false),
        None => false,
    };
    if !pg_ok {
        let _ = db.sqlite.enqueue_outbox(id);
    }
    Ok(updated)
}

/// 檢索：PG 優先，PG 失敗退鏡像；帶查詢向量時直接走 SQLite（cosine 語意檢索只在鏡像端實作）。
fn db_search_rows(db: &MemoryDb, query: &MemoryQuery) -> DbResult<Vec<MemoryHit>> {
    if query.query_embedding.is_some() {
        return db.sqlite.search(query);
    }
    if let Some(pg) = &db.pg {
        if let Ok(hits) = pg.search(query) {
            return Ok(hits);
        }
    }
    db.sqlite.search(query)
}

/// 找近重複：PG 優先，PG 失敗退鏡像；以擁有者 principal 與 scope 精確比對。
fn db_find_near_duplicate(
    db: &MemoryDb,
    owner: &str,
    scope: &str,
    text: &str,
    threshold: f32,
) -> DbResult<Option<MemoryRow>> {
    let owner = Some(owner);
    if let Some(pg) = &db.pg {
        if let Ok(found) = pg.find_near_duplicate(owner, scope, text, threshold) {
            return Ok(found);
        }
    }
    db.sqlite.find_near_duplicate(owner, scope, text, threshold)
}

/// 列出擁有者可見的列（自己的私有加 shared/system）：PG 優先，失敗退鏡像。
fn db_list(db: &MemoryDb, owner: &str, limit: usize) -> DbResult<Vec<MemoryRow>> {
    let principal = Some(owner);
    if let Some(pg) = &db.pg {
        if let Ok(rows) = pg.list(principal, limit) {
            return Ok(rows);
        }
    }
    db.sqlite.list(principal, limit)
}

/// 列出某 principal 自己的私有記憶（不含 shared/system），舊到新。
fn db_list_own(db: &MemoryDb, owner: &str, limit: usize) -> DbResult<Vec<MemoryRow>> {
    if let Some(pg) = &db.pg {
        if let Ok(rows) = pg.list_own(owner, limit) {
            return Ok(rows);
        }
    }
    db.sqlite.list_own(owner, limit)
}

/// 軟封存一列：從鏡像讀現值，把 visibility 設為 Archived 後寫回；找不到回 `None`，已封存則原樣回傳。
fn db_archive_by_id(db: &MemoryDb, id: &str) -> DbResult<Option<MemoryRow>> {
    let Some(mut row) = db.sqlite.get_by_id(id)? else {
        return Ok(None);
    };
    if row.visibility == Visibility::Archived {
        return Ok(Some(row));
    }
    row.visibility = Visibility::Archived;
    db_write_row(db, &row)?;
    Ok(Some(row))
}

/// 列出所有 principal_id（去重）：PG 優先，失敗退鏡像。
fn db_list_principals(db: &MemoryDb) -> DbResult<Vec<String>> {
    if let Some(pg) = &db.pg {
        if let Ok(ps) = pg.list_principals() {
            return Ok(ps);
        }
    }
    db.sqlite.list_principals()
}

/// 合併一對近重複：trust_score 高者為倖存者（同分取 created_ms 較舊者）；
/// 倖存者累加敗者的 helpful/retrieval 計數、tags 取聯集、trust 取兩者較大值，其餘欄位保留。
/// 回傳 `(合併後的倖存者, 敗者 id)`，寫回與封存由呼叫端負責。
pub fn merge_pair(a: &MemoryRow, b: &MemoryRow) -> (MemoryRow, String) {
    let a_wins = a.trust_score > b.trust_score
        || (a.trust_score == b.trust_score && a.created_ms <= b.created_ms);
    let (winner, loser) = if a_wins { (a, b) } else { (b, a) };

    let mut survivor = winner.clone();
    survivor.helpful_count = survivor.helpful_count.saturating_add(loser.helpful_count);
    survivor.retrieval_count = survivor
        .retrieval_count
        .saturating_add(loser.retrieval_count);
    survivor.trust_score = survivor.trust_score.max(loser.trust_score);
    for tag in &loser.tags {
        if !survivor.tags.iter().any(|t| t == tag) {
            survivor.tags.push(tag.clone());
        }
    }
    (survivor, loser.id.clone())
}

/// 掃描 `principal` 所有私有記憶，依 scope 分組找 trigram 相似度達門檻的近重複對，合併並軟封存敗者。
/// 回傳封存的敗者筆數；讀取失敗回 0。
pub fn prune_duplicate_memories(db: &MemoryDb, principal: &str) -> usize {
    let limit = 10_000;
    let rows = match db_list_own(db, principal, limit) {
        Ok(r) => r,
        Err(_) => return 0,
    };
    use std::collections::HashMap;
    let mut by_scope: HashMap<String, Vec<MemoryRow>> = HashMap::new();
    for row in rows {
        by_scope.entry(row.scope.clone()).or_default().push(row);
    }
    let mut merged = 0usize;
    for (_scope, entries) in by_scope {
        merged += merge_duplicates_in_scope(db, entries, DEDUP_SIMILARITY_THRESHOLD);
    }
    merged
}

/// 在單一 scope 的一組列內兩兩找 trigram 相似度達 `threshold` 的近重複，
/// 以 `merge_pair` 合併、寫回倖存者並軟封存敗者。回傳成功封存的敗者筆數。
pub(crate) fn merge_duplicates_in_scope(
    db: &MemoryDb,
    entries: Vec<MemoryRow>,
    threshold: f32,
) -> usize {
    let mut rows = entries;
    let mut archived = 0usize;
    let mut i = 0;
    while i < rows.len() {
        let mut j = i + 1;
        let mut did_merge = false;
        while j < rows.len() {
            let sim = crate::memory_db::trigram_similarity(
                &rows[i].text.to_ascii_lowercase(),
                &rows[j].text.to_ascii_lowercase(),
            );
            if sim >= threshold {
                let (survivor, loser_id) = merge_pair(&rows[i], &rows[j]);
                if db_write_row(db, &survivor).is_ok() && db_archive_by_id(db, &loser_id).is_ok() {
                    archived += 1;
                }
                rows[i] = survivor;
                rows.remove(j);
                did_merge = true;
            } else {
                j += 1;
            }
        }
        let _ = did_merge;
        i += 1;
    }
    archived
}

/// 後端列轉公開 `MemoryEntry`（不含 principal、user_key、visibility 等內部欄位）。
fn row_to_entry(row: MemoryRow) -> MemoryEntry {
    MemoryEntry {
        id: row.id,
        scope: row.scope,
        text: row.text,
        tags: row.tags,
        source: row.source,
        created_at: row.created_ms.max(0) as u128,
        trust_score: row.trust_score,
        helpful_count: row.helpful_count.max(0) as u32,
        retrieval_count: row.retrieval_count.max(0) as u32,
    }
}

/// 後端命中轉公開 `MemorySearchHit`：分數為 f32 ×1000 取整（至少 1），snippet 依 token 切出。
fn hit_to_search_hit(hit: MemoryHit, tokens: &[String]) -> MemorySearchHit {
    let snippet = snippet_for(&hit.row.text, tokens);
    let score = ((hit.score * 1000.0).round() as i64).max(1) as usize;
    MemorySearchHit {
        entry: row_to_entry(hit.row),
        score,
        snippet,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use super::{MemoryFeedbackInput, MemoryStore, SaveMemoryInput, SearchMemoryInput, now_ms};
    use crate::memory_db::SqliteBackend;
    use crate::memory_runtime::MemoryDb;

    #[test]
    fn search_input_accepts_limit_as_number_or_string() {
        let from_number: SearchMemoryInput =
            serde_json::from_str(r#"{"query":"x","limit":5}"#).expect("number");
        assert_eq!(from_number.limit, Some(5));

        let from_string: SearchMemoryInput =
            serde_json::from_str(r#"{"query":"x","limit":"5"}"#).expect("string");
        assert_eq!(from_string.limit, Some(5));

        let omitted: SearchMemoryInput = serde_json::from_str(r#"{"query":"x"}"#).expect("omitted");
        assert_eq!(omitted.limit, None);

        assert!(
            serde_json::from_str::<SearchMemoryInput>(r#"{"query":"x","limit":"abc"}"#).is_err(),
            "真的不是數字仍要拒絕"
        );
    }

    #[test]
    fn feedback_input_accepts_helpful_as_bool_or_string() {
        let from_bool: MemoryFeedbackInput =
            serde_json::from_str(r#"{"id":"a","helpful":false}"#).expect("bool");
        assert!(!from_bool.helpful);

        let from_string: MemoryFeedbackInput =
            serde_json::from_str(r#"{"id":"a","helpful":"false"}"#).expect("string");
        assert!(!from_string.helpful);

        let truthy: MemoryFeedbackInput =
            serde_json::from_str(r#"{"id":"a","helpful":"true"}"#).expect("truthy string");
        assert!(truthy.helpful);

        assert!(
            serde_json::from_str::<MemoryFeedbackInput>(r#"{"id":"a","helpful":"maybe"}"#).is_err(),
            "無法判定的值仍要拒絕"
        );
    }

    fn sqlite_only_db(dir: &std::path::Path) -> MemoryDb {
        fs::create_dir_all(dir).expect("mkdir");
        let mirror_path = dir.join("mirror.sqlite3");
        let sqlite = Arc::new(SqliteBackend::open(&mirror_path).expect("open sqlite"));
        MemoryDb { pg: None, sqlite }
    }

    #[test]
    fn facade_delegates_to_db_backend_instead_of_json() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-facade-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db));

        let saved = store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:t")),
                text: String::from("db backed memory 台中"),
                tags: Some(vec![String::from("travel")]),
                source: None,
            })
            .expect("save via db");
        assert!(saved.id.starts_with("mem_"));

        let hits = store
            .search_ranked(SearchMemoryInput {
                query: String::from("台中"),
                limit: Some(10),
                scope: None,
                tags: None,
            })
            .expect("search via db");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entry.id, saved.id);
        assert!(hits[0].score >= 1);

        let up = store
            .record_feedback(MemoryFeedbackInput {
                id: saved.id.clone(),
                helpful: true,
            })
            .expect("feedback via db")
            .expect("found");
        assert!(up.trust_score > 0.5);

        let all = store.list().expect("list via db");
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].id, saved.id);

        assert!(!dir.join("shared").join("memory.json").exists());
        assert!(!dir.join("agents").exists());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn facade_dedups_near_duplicate_writes() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-dedup-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db_owner(Some(dir.clone()), Some(db.clone()), "p_x".into());

        let mk = |text: &str| SaveMemoryInput {
            scope: Some(String::from("project:t")),
            text: String::from(text),
            tags: None,
            source: None,
        };

        let first = store.save(mk("使用者偏好繁體中文回覆")).expect("save 1");
        let dup = store.save(mk("使用者偏好繁體中文回覆")).expect("save dup");
        assert_eq!(dup.id, first.id);
        assert_eq!(store.list().expect("list").len(), 1);

        store.save(mk("專案部署在 LAN 內網")).expect("save diff");
        assert_eq!(store.list().expect("list2").len(), 2);

        store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:other")),
                text: String::from("使用者偏好繁體中文回覆"),
                tags: None,
                source: None,
            })
            .expect("save other scope");
        assert_eq!(store.list().expect("list3").len(), 3);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn facade_isolates_owners_via_principal() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-owners-{}", now_ms()));
        let db = sqlite_only_db(&dir);

        let alice =
            MemoryStore::with_db_owner(Some(dir.clone()), Some(db.clone()), "p_alice".into());
        let bob = MemoryStore::with_db_owner(Some(dir.clone()), Some(db.clone()), "p_bob".into());

        let a = alice
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("alice private note"),
                tags: None,
                source: None,
            })
            .expect("alice save");

        assert!(bob.list().expect("bob list").is_empty());
        assert!(
            bob.search_ranked(SearchMemoryInput {
                query: String::from("note"),
                limit: Some(10),
                scope: None,
                tags: None,
            })
            .expect("bob search")
            .is_empty()
        );

        let alice_all = alice.list().expect("alice list");
        assert_eq!(alice_all.len(), 1);
        assert_eq!(alice_all[0].id, a.id);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn facade_dual_write_enqueues_outbox_when_pg_absent() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-outbox-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db.clone()));

        let saved = store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("offline write"),
                tags: None,
                source: None,
            })
            .expect("save");
        assert_eq!(db.sqlite.outbox_len().expect("len"), 1);
        assert_eq!(db.sqlite.outbox_ids().expect("ids"), vec![saved.id.clone()]);
        assert!(db.sqlite.get_by_id(&saved.id).expect("get").is_some());

        store
            .record_feedback(MemoryFeedbackInput {
                id: saved.id.clone(),
                helpful: true,
            })
            .expect("fb")
            .expect("found");
        assert_eq!(db.sqlite.outbox_len().expect("len2"), 1);

        assert!(
            store
                .record_feedback(MemoryFeedbackInput {
                    id: String::from("nope"),
                    helpful: true,
                })
                .expect("fb missing")
                .is_none()
        );
        assert_eq!(db.sqlite.outbox_len().expect("len3"), 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn feedback_adjusts_trust_and_reorders_search() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-trust-{}", now_ms()));
        let store = MemoryStore::new(Some(dir.clone()));
        let good = store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:t")),
                text: String::from("train schedule alpha"),
                tags: None,
                source: None,
            })
            .expect("save good");
        let bad = store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:t")),
                text: String::from("train schedule beta"),
                tags: None,
                source: None,
            })
            .expect("save bad");

        assert!((good.trust_score - 0.5).abs() < f32::EPSILON);

        let updated = store
            .record_feedback(MemoryFeedbackInput {
                id: good.id.clone(),
                helpful: true,
            })
            .expect("feedback good")
            .expect("good found");
        assert!(updated.trust_score > 0.5);
        assert_eq!(updated.helpful_count, 1);

        let downed = store
            .record_feedback(MemoryFeedbackInput {
                id: bad.id.clone(),
                helpful: false,
            })
            .expect("feedback bad")
            .expect("bad found");
        assert!(downed.trust_score < 0.5);

        let hits = store
            .search_ranked(SearchMemoryInput {
                query: String::from("train schedule"),
                limit: Some(10),
                scope: None,
                tags: None,
            })
            .expect("search");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].entry.id, good.id);
        assert_eq!(hits[1].entry.id, bad.id);

        assert!(
            store
                .record_feedback(MemoryFeedbackInput {
                    id: String::from("nope"),
                    helpful: true,
                })
                .expect("feedback missing")
                .is_none()
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn record_trust_delta_small_positive_clamps_and_persists() {
        let dir = std::env::temp_dir().join(format!("clitalk-a1-pos-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db.clone()));
        let saved = store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("auto trust seed"),
                tags: None,
                source: None,
            })
            .expect("save");
        assert_eq!(db.sqlite.outbox_len().expect("len0"), 1);

        let updated = store
            .record_trust_delta(&saved.id, 0.02, false)
            .expect("delta")
            .expect("found");
        assert!((updated.trust_score - 0.52).abs() < 1e-5);
        assert_eq!(updated.helpful_count, 0);
        assert_eq!(updated.retrieval_count, 1);
        assert_eq!(db.sqlite.outbox_len().expect("len1"), 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn record_trust_delta_clamps_to_one() {
        let dir = std::env::temp_dir().join(format!("clitalk-a1-clamp-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db));
        let saved = store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("saturate me"),
                tags: None,
                source: None,
            })
            .expect("save");
        let mut last = saved.trust_score;
        for _ in 0..30 {
            last = store
                .record_trust_delta(&saved.id, 0.02, false)
                .expect("delta")
                .expect("found")
                .trust_score;
        }
        assert!(
            (last - 1.0).abs() < 1e-5,
            "expected saturate at 1.0, got {last}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn record_trust_delta_negative_matches_feedback() {
        let dir = std::env::temp_dir().join(format!("clitalk-a1-neg-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db));
        let a = store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("path a"),
                tags: None,
                source: None,
            })
            .expect("save a");
        let b = store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("path b"),
                tags: None,
                source: None,
            })
            .expect("save b");
        let via_delta = store
            .record_trust_delta(&a.id, -0.10, false)
            .expect("delta")
            .expect("found a");
        let via_feedback = store
            .record_feedback(MemoryFeedbackInput {
                id: b.id.clone(),
                helpful: false,
            })
            .expect("feedback")
            .expect("found b");
        assert!((via_delta.trust_score - via_feedback.trust_score).abs() < 1e-6);
        assert_eq!(via_delta.helpful_count, via_feedback.helpful_count);
        assert_eq!(via_delta.retrieval_count, via_feedback.retrieval_count);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn record_trust_delta_missing_id_returns_none_no_outbox() {
        let dir = std::env::temp_dir().join(format!("clitalk-a1-miss-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db.clone()));
        assert_eq!(db.sqlite.outbox_len().expect("len0"), 0);
        assert!(
            store
                .record_trust_delta("nope", 0.02, false)
                .expect("delta")
                .is_none()
        );
        assert_eq!(db.sqlite.outbox_len().expect("len1"), 0);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saves_and_searches_memory() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-{}", now_ms()));
        let store = MemoryStore::new(Some(dir.clone()));
        store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("remember train schedule"),
                tags: Some(vec![String::from("travel")]),
                source: None,
            })
            .expect("save");

        let results = store
            .search(SearchMemoryInput {
                query: String::from("train"),
                limit: None,
                scope: None,
                tags: None,
            })
            .expect("search");
        assert_eq!(results.len(), 1);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn ranked_search_filters_scope_and_tags() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-ranked-{}", now_ms()));
        let store = MemoryStore::new(Some(dir.clone()));
        store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:a")),
                text: String::from("train schedule from xinzouying"),
                tags: Some(vec![String::from("travel")]),
                source: None,
            })
            .expect("save");
        store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:b")),
                text: String::from("unrelated note"),
                tags: Some(vec![String::from("work")]),
                source: None,
            })
            .expect("save");

        let hits = store
            .search_ranked(SearchMemoryInput {
                query: String::from("train"),
                limit: Some(10),
                scope: Some(String::from("project:a")),
                tags: Some(vec![String::from("travel")]),
            })
            .expect("search");

        assert_eq!(hits.len(), 1);
        assert!(hits[0].score > 0);
        assert!(hits[0].snippet.contains("train"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn semantic_search_matches_related_forms() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-semantic-{}", now_ms()));
        let store = MemoryStore::new(Some(dir.clone()));
        store
            .save(SaveMemoryInput {
                scope: Some(String::from("project:rail")),
                text: String::from("remember generated schedules for railway planning"),
                tags: Some(vec![String::from("transport")]),
                source: None,
            })
            .expect("save");

        let results = store
            .search_semantic_ranked(SearchMemoryInput {
                query: String::from("schedule trains"),
                limit: None,
                scope: None,
                tags: None,
            })
            .expect("search");
        assert_eq!(results.len(), 1);
        assert!(results[0].score > 0);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn routes_scope_into_per_agent_files_and_merges_on_read() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-route-{}", now_ms()));
        let store = MemoryStore::new(Some(dir.clone()));
        store
            .save(SaveMemoryInput {
                scope: Some(String::from("butler_sys")),
                text: String::from("agent scoped note"),
                tags: None,
                source: None,
            })
            .expect("save agent");
        store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("shared default note"),
                tags: None,
                source: None,
            })
            .expect("save shared");

        assert!(
            dir.join("agents")
                .join("butler_sys")
                .join("memory.json")
                .exists()
        );
        assert!(dir.join("shared").join("memory.json").exists());
        assert!(!dir.join("memory.json").exists());

        let all = store.list().expect("list");
        assert_eq!(all.len(), 2);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn reads_legacy_global_file_but_never_writes_it() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-legacy-{}", now_ms()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("memory.json"),
            r#"{"entries":[{"id":"mem_legacy","scope":"global","text":"legacy entry","tags":[],"source":null,"createdAt":1}]}"#,
        )
        .unwrap();
        let before = fs::read_to_string(dir.join("memory.json")).unwrap();

        let store = MemoryStore::new(Some(dir.clone()));
        store
            .save(SaveMemoryInput {
                scope: None,
                text: String::from("new shared entry"),
                tags: None,
                source: None,
            })
            .expect("save");

        let after = fs::read_to_string(dir.join("memory.json")).unwrap();
        assert_eq!(before, after);
        let all = store.list().expect("list");
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|entry| entry.text == "legacy entry"));
        assert!(all.iter().any(|entry| entry.text == "new shared entry"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn db_write_row_writes_embedding_is_noop_without_model() {
        let dir = std::env::temp_dir().join(format!("clitalk-memory-embednoop-{}", now_ms()));
        let db = sqlite_only_db(&dir);
        let sqlite = db.sqlite.clone();
        let store = MemoryStore::with_db(Some(dir.clone()), Some(db));

        let saved = store
            .save(SaveMemoryInput {
                scope: Some(String::from("global")),
                text: String::from("記憶內容 no model"),
                tags: Some(vec![String::from("測試"), String::from("test")]),
                source: None,
            })
            .expect("save should succeed even without embedding model");

        let missing = sqlite.rows_missing_embedding(50).expect("missing");
        assert!(
            missing.iter().any(|(id, _, _)| id == &saved.id),
            "row saved with NULL embedding when model unavailable"
        );

        let _ = fs::remove_dir_all(dir);
    }
}

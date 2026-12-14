use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::model::{CatalogEntry, Job};

pub const JOB_ID_PREFIX: &str = "f2-";

const MAX_TOOL_NAME_LEN: usize = 40;

static JOB_LOCK: Mutex<()> = Mutex::new(());

pub fn root(data_dir: &Path) -> PathBuf {
    data_dir.join("factory")
}

pub fn job_dir(data_dir: &Path, id: &str) -> PathBuf {
    root(data_dir).join("jobs").join(id)
}

pub fn job_file(data_dir: &Path, id: &str) -> PathBuf {
    job_dir(data_dir, id).join("job.json")
}

pub fn job_run_js(data_dir: &Path, id: &str) -> PathBuf {
    job_dir(data_dir, id).join("run.js")
}

pub fn verify_record_path(data_dir: &Path, id: &str) -> PathBuf {
    job_dir(data_dir, id).join("verify-run.json")
}

pub fn verify_dir(data_dir: &Path, id: &str) -> PathBuf {
    job_dir(data_dir, id).join("verify")
}

pub fn job_guidance_dir(data_dir: &Path, id: &str) -> PathBuf {
    job_dir(data_dir, id).join("guidance")
}

pub fn catalog_root(data_dir: &Path) -> PathBuf {
    root(data_dir).join("catalog")
}

pub fn catalog_dir(data_dir: &Path, tool: &str) -> PathBuf {
    catalog_root(data_dir).join(tool)
}

pub fn catalog_run_js(data_dir: &Path, tool: &str) -> PathBuf {
    catalog_dir(data_dir, tool).join("run.js")
}

pub fn catalog_tool_json(data_dir: &Path, tool: &str) -> PathBuf {
    catalog_dir(data_dir, tool).join("tool.json")
}

/// 清洗工具名稱：去空白、轉小寫，只允許 `[a-z0-9_]`、長度 1..=40。
pub fn sanitize_tool_name(raw: &str) -> Option<String> {
    let lowered = raw.trim().to_ascii_lowercase();
    if lowered.is_empty() || lowered.len() > MAX_TOOL_NAME_LEN {
        return None;
    }
    lowered
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        .then_some(lowered)
}

/// 工作 id 是否合法（只收本模組產生的格式：前綴 ＋ `[a-z0-9-]`）。外部傳入的 id 一律先過這關，
/// 才拿來組路徑。
pub fn valid_job_id(id: &str) -> bool {
    id.starts_with(JOB_ID_PREFIX)
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// 產生新的工作 id：`f2-<毫秒>-<序號>`。
pub fn new_job_id(now_ms: i64) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{JOB_ID_PREFIX}{now_ms}-{seq}")
}

/// 現在時間（epoch ms）。
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

fn invalid(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

/// 原子寫入文字檔（會建立上層目錄）。
pub fn write_text(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::atomic_write::write_atomic(path, text.as_bytes())
}

/// 原子寫入 pretty JSON。
pub fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let raw = serde_json::to_string_pretty(value).map_err(invalid)?;
    write_text(path, &raw)
}

/// 寫入工作檔。
pub fn save_job(data_dir: &Path, job: &Job) -> io::Result<()> {
    let _guard = JOB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    write_json(&job_file(data_dir, &job.id), job)
}

/// 讀回工作檔。
pub fn load_job(data_dir: &Path, id: &str) -> io::Result<Job> {
    if !valid_job_id(id) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "工作 id 格式不符"));
    }
    let raw = fs::read_to_string(job_file(data_dir, id))?;
    serde_json::from_str(&raw).map_err(invalid)
}

/// 在鎖內讀出工作、套用 `change`、寫回；`change` 回 `Err` 時不寫入。
pub fn update_job<R>(
    data_dir: &Path,
    id: &str,
    change: impl FnOnce(&mut Job) -> Result<R, String>,
) -> Result<(Job, R), String> {
    let _guard = JOB_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut job = load_job(data_dir, id).map_err(|_| String::from("找不到這個工作"))?;
    let result = change(&mut job)?;
    write_json(&job_file(data_dir, id), &job).map_err(|err| format!("寫入工作檔失敗：{err}"))?;
    Ok((job, result))
}

/// 列出全部新工作（依建立時間由舊到新）。讀不到或格式不符的略過。
pub fn list_jobs(data_dir: &Path) -> Vec<Job> {
    let Ok(entries) = fs::read_dir(root(data_dir).join("jobs")) else {
        return Vec::new();
    };
    let mut jobs: Vec<Job> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            valid_job_id(&name).then(|| load_job(data_dir, &name).ok())?
        })
        .collect();
    jobs.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    jobs
}

/// 讀一支目錄工具的記錄；沒有 `tool.json` → `None`。
pub fn load_catalog_entry(data_dir: &Path, tool: &str) -> Option<CatalogEntry> {
    let name = sanitize_tool_name(tool)?;
    let raw = fs::read_to_string(catalog_tool_json(data_dir, &name)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// 列出全部目錄工具（依名稱排序）。
pub fn list_catalog(data_dir: &Path) -> Vec<CatalogEntry> {
    let Ok(entries) = fs::read_dir(catalog_root(data_dir)) else {
        return Vec::new();
    };
    let mut tools: Vec<CatalogEntry> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            load_catalog_entry(data_dir, &name)
        })
        .collect();
    tools.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    tools
}

/// 目錄底下已被佔用、卻沒有 `tool.json` 的名稱（只有 `run.js`）；新工具避開這些名稱以免覆寫。
pub fn legacy_catalog_names(data_dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(catalog_root(data_dir)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter(|entry| !entry.path().join("tool.json").is_file())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::model::JobStatus;
    use crate::factory::testkit;

    #[test]
    fn job_round_trips_and_update_is_all_or_nothing() {
        let dir = testkit::temp_dir("store-job");
        let id = new_job_id(10);
        assert!(valid_job_id(&id));
        let job = testkit::job_with_card(&id, JobStatus::Planning, "city_weather");
        save_job(&dir, &job).expect("save");
        assert_eq!(load_job(&dir, &id).expect("load"), job);

        let (updated, value) = update_job(&dir, &id, |stored| {
            stored.status = JobStatus::Building;
            Ok(7)
        })
        .expect("update");
        assert_eq!(value, 7);
        assert_eq!(updated.status, JobStatus::Building);
        assert_eq!(
            load_job(&dir, &id).expect("load").status,
            JobStatus::Building
        );

        let err = update_job(&dir, &id, |stored| -> Result<(), String> {
            stored.status = JobStatus::Failed;
            Err(String::from("不改"))
        })
        .expect_err("err");
        assert_eq!(err, "不改");
        assert_eq!(
            load_job(&dir, &id).expect("load").status,
            JobStatus::Building
        );

        assert!(load_job(&dir, "../escape").is_err());
        assert!(load_job(&dir, "0f8c-uuid").is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_jobs_skips_legacy_and_broken_dirs_and_sorts_by_creation() {
        let dir = testkit::temp_dir("store-list");
        let mut late = testkit::job(&new_job_id(20), JobStatus::Aligning);
        late.created_at = 20;
        let mut early = testkit::job(&new_job_id(10), JobStatus::Aligning);
        early.created_at = 10;
        save_job(&dir, &late).expect("save");
        save_job(&dir, &early).expect("save");
        let legacy = root(&dir).join("jobs").join("1b2c3d4e-uuid");
        fs::create_dir_all(&legacy).expect("dir");
        fs::write(legacy.join("config.json"), "{}").expect("write");
        let broken = job_dir(&dir, "f2-99-0");
        fs::create_dir_all(&broken).expect("dir");
        fs::write(broken.join("job.json"), "not json").expect("write");

        let ids: Vec<String> = list_jobs(&dir).into_iter().map(|job| job.id).collect();
        assert_eq!(ids, vec![early.id, late.id]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn catalog_lists_only_entries_with_tool_json_and_reports_legacy_names() {
        let dir = testkit::temp_dir("store-catalog");
        let entry = CatalogEntry {
            tool_name: String::from("city_weather"),
            purpose: String::from("查天氣"),
            keywords: Vec::new(),
            params: testkit::city_spec(),
            limits: Vec::new(),
            endpoints: Vec::new(),
            version: 2,
            author_identity: Some(String::from("butler_a")),
            source_job_id: String::from("f2-1-0"),
            created_at: 5,
            instance_params: testkit::obj(serde_json::json!({"city": "Taichung"})),
            output_example: String::from("晴"),
            privacy: Default::default(),
        };
        write_json(&catalog_tool_json(&dir, "city_weather"), &entry).expect("tool.json");
        write_text(
            &catalog_tool_json(&dir, "old_tool"),
            r#"{"toolName":"old_tool","purpose":"舊工具","version":1,"sourceJobId":"f2-0-0","createdAt":1}"#,
        )
        .expect("legacy tool.json");
        let old = load_catalog_entry(&dir, "old_tool").expect("old tool");
        assert_eq!(old.privacy.level, crate::factory::model::PRIVACY_INCOGNITO);
        assert_eq!(old.privacy, Default::default());
        let _ = fs::remove_dir_all(catalog_dir(&dir, "old_tool"));
        write_text(&catalog_run_js(&dir, "city_weather"), "// run").expect("run.js");
        write_text(&catalog_run_js(&dir, "weather"), "// legacy").expect("legacy");

        assert_eq!(
            load_catalog_entry(&dir, "city_weather"),
            Some(entry.clone())
        );
        assert_eq!(list_catalog(&dir), vec![entry]);
        assert_eq!(legacy_catalog_names(&dir), vec![String::from("weather")]);
        assert!(load_catalog_entry(&dir, "../etc").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}

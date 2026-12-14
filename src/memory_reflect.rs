use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use crate::memory_db::MemoryRow;
use crate::memory_store::LOCAL_PRINCIPAL;
use crate::state::AppState;

/// 一趟反思的統計（乾跑與實跑同形；乾跑時數字為本會執行的動作數）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReflectReport {
    pub merged: usize,
    pub archived: usize,
    pub principals: usize,
}

impl ReflectReport {
    fn is_empty_activity(&self) -> bool {
        self.merged == 0 && self.archived == 0
    }
}

const MS_PER_DAY: i64 = 86_400_000;

/// 執行一趟反思 pass：逐 principal、依 scope 分組，先合併近重複、再軟封存低價值記憶
/// （只軟封存、不硬刪）。`dry_run` 時只回報數字、不改任何資料；有動作的 principal 會記一筆 `reflect:` 系統事件。
pub fn run_reflection_pass(state: &AppState) -> ReflectReport {
    let store = state.memory();
    let mut principals = store.list_principals().unwrap_or_default();
    if !principals.iter().any(|p| p == LOCAL_PRINCIPAL) {
        principals.push(LOCAL_PRINCIPAL.to_string());
    }

    let cfg = &state.config;
    let now = now_ms_i64();
    let mut total = ReflectReport::default();

    for principal in &principals {
        let owner_store = state.memory_for_principal(principal);
        let rows = owner_store.list_own(principal, 100_000).unwrap_or_default();
        if rows.is_empty() {
            continue;
        }
        total.principals += 1;

        use std::collections::HashMap;
        let mut by_scope: HashMap<String, Vec<MemoryRow>> = HashMap::new();
        for row in rows {
            by_scope.entry(row.scope.clone()).or_default().push(row);
        }

        let mut per = ReflectReport::default();
        for (_scope, entries) in by_scope {
            let (survivors, merged, changed) =
                plan_merges(&entries, cfg.reflect_similarity_threshold);
            per.merged += merged.len();
            if !cfg.reflect_dry_run {
                for survivor in &survivors {
                    if changed.contains(&survivor.id) {
                        let _ = owner_store.update_row(survivor);
                    }
                }
                for loser_id in &merged {
                    let _ = owner_store.archive_by_id(loser_id);
                }
            }

            for row in &survivors {
                if should_demote(row, now, cfg) {
                    per.archived += 1;
                    if !cfg.reflect_dry_run {
                        let _ = owner_store.archive_by_id(&row.id);
                    }
                }
            }
        }

        if !per.is_empty_activity() {
            state.record_system_event(format!(
                "reflect: principal={principal} merged={} archived={} dry_run={}",
                per.merged, per.archived, cfg.reflect_dry_run
            ));
        }
        total.merged += per.merged;
        total.archived += per.archived;
    }

    total
}

/// 規劃單一 scope 內的合併：兩兩找 trigram ≥ threshold 的近重複，合併成倖存者。
/// 回傳 `(倖存者列表, 敗者 id 列表, 被合併改動的倖存者 id 集)`；純計算、不寫 DB。
/// 倖存者列表含所有列（合併後倖存者與未參與合併者）。
fn plan_merges(
    entries: &[MemoryRow],
    threshold: f32,
) -> (Vec<MemoryRow>, Vec<String>, HashSet<String>) {
    let mut rows: Vec<MemoryRow> = entries.to_vec();
    let mut losers: Vec<String> = Vec::new();
    let mut changed: HashSet<String> = HashSet::new();
    let mut i = 0;
    while i < rows.len() {
        let mut j = i + 1;
        while j < rows.len() {
            let sim = crate::memory_db::trigram_similarity(
                &rows[i].text.to_ascii_lowercase(),
                &rows[j].text.to_ascii_lowercase(),
            );
            if sim >= threshold {
                let (survivor, loser_id) = crate::memory_store::merge_pair(&rows[i], &rows[j]);
                changed.insert(survivor.id.clone());
                rows[i] = survivor;
                losers.push(loser_id);
                rows.remove(j);
            } else {
                j += 1;
            }
        }
        i += 1;
    }
    (rows, losers, changed)
}

const TASK_BLOB_MAX_CHARS: usize = 350;

/// 是否該把某私有記憶軟封存（四條獨立規則，任一成立即封存）。age = now − created_ms。
///   1. trust < trust_floor 且 age > min_age。
///   2. retrieval_count == 0 且 trust ≤ 0.5 且 age > stale_age。
///   3. source 以 "task:" 開頭且文字超過 350 字元（不論年齡／信任）。
///   4. 整條記憶只是被照抄回來的濃縮 prompt 標題，沒有實質內容（不論年齡／信任）。
fn should_demote(row: &MemoryRow, now_ms: i64, cfg: &crate::config::RuntimeConfig) -> bool {
    let age_ms = now_ms.saturating_sub(row.created_ms);
    let min_age_ms = (cfg.reflect_min_age_days as i64).saturating_mul(MS_PER_DAY);
    let stale_age_ms = (cfg.reflect_stale_age_days as i64).saturating_mul(MS_PER_DAY);

    if row.trust_score < cfg.reflect_trust_floor && age_ms > min_age_ms {
        return true;
    }
    if row.retrieval_count == 0 && row.trust_score <= 0.5 && age_ms > stale_age_ms {
        return true;
    }
    if row
        .source
        .as_deref()
        .is_some_and(|s| s.starts_with("task:"))
        && row.text.chars().count() > TASK_BLOB_MAX_CHARS
    {
        return true;
    }
    if crate::memory_distill::strip_echoed_prompt_label(&row.text).is_none() {
        return true;
    }
    false
}

/// 以 CAS 旗標（`AtomicBool`）搶下後執行 `body`，無論 `body` 是否 panic 都會釋放旗標。
/// 搶不到旗標回傳 `false`（`body` 不執行）；執行完回傳 `true`；panic 會重新丟出交給呼叫端。
fn run_guarded_by_flag<F>(flag: &std::sync::atomic::AtomicBool, body: F) -> bool
where
    F: FnOnce(),
{
    if flag
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return false;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body));
    flag.store(false, Ordering::SeqCst);
    match result {
        Ok(()) => true,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

const STARTUP_GRACE: Duration = Duration::from_secs(300);

/// 啟動反思背景緒：開機緩衝後每輪先執行一趟反思、再睡 interval；各輪以 CAS 旗標避免重疊，
/// 單輪 panic 只跳過該輪並記事件。
pub fn spawn_reflection_worker(state: Arc<AppState>) {
    thread::spawn(move || {
        sleep_in_chunks(STARTUP_GRACE);
        loop {
            crate::panic_guard::guard_iteration(&state, "memory_reflect", || {
                if !state.config.reflect_enabled {
                    return;
                }
                if state.memory_db.is_none() {
                    return;
                }
                run_guarded_by_flag(&state.reflection_running, || {
                    let report = run_reflection_pass(&state);
                    let _ = report;
                });
            });

            let interval_secs = state.config.reflect_interval_hours.max(1) * 3600;
            sleep_in_chunks(Duration::from_secs(interval_secs));
        }
    });
}

/// 把一段睡眠切成 ≤60s 的小塊。
fn sleep_in_chunks(total: Duration) {
    let chunk = Duration::from_secs(60);
    let mut left = total;
    while left > Duration::ZERO {
        let step = left.min(chunk);
        thread::sleep(step);
        left = left.saturating_sub(step);
    }
}

fn now_ms_i64() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::memory_db::{MemoryBackend, MemoryRow, SqliteBackend, Visibility};
    use crate::memory_runtime::MemoryDb;
    use crate::state::AppState;
    use std::path::Path;
    use std::sync::Arc;

    fn now_ms() -> i64 {
        now_ms_i64()
    }

    fn sqlite_only_db(dir: &Path) -> MemoryDb {
        std::fs::create_dir_all(dir).expect("mkdir");
        let mirror_path = dir.join("mirror.sqlite3");
        let sqlite = Arc::new(SqliteBackend::open(&mirror_path).expect("open sqlite"));
        MemoryDb { pg: None, sqlite }
    }

    fn state_with(db: MemoryDb, mutate: impl FnOnce(&mut RuntimeConfig)) -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        mutate(&mut config);
        let state = AppState::new(config);
        let mut state = state;
        state.memory_db = Some(db);
        Arc::new(state)
    }

    fn mk_row(id: &str, principal: &str, text: &str) -> MemoryRow {
        MemoryRow {
            id: id.to_string(),
            scope: "global".to_string(),
            principal_id: Some(principal.to_string()),
            user_key: None,
            visibility: Visibility::Private,
            text: text.to_string(),
            tags: Vec::new(),
            source: None,
            created_ms: now_ms(),
            trust_score: 0.5,
            helpful_count: 0,
            retrieval_count: 0,
        }
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("clitalk-a2-{tag}-{}", now_ms()))
    }

    #[test]
    fn reflect_merges_near_duplicates_keeping_higher_trust() {
        let dir = tmp("merge");
        let db = sqlite_only_db(&dir);
        let mut a = mk_row("a", "local", "使用者偏好繁體中文回覆");
        a.tags = vec!["lang".to_string()];
        let mut b = mk_row("b", "local", "使用者偏好繁體中文回覆");
        b.tags = vec!["pref".to_string()];
        b.helpful_count = 3;
        b.retrieval_count = 5;
        db.sqlite.save(&a).expect("save a");
        db.sqlite.save(&b).expect("save b");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let store = state.memory();
        store
            .record_trust_delta("b", 0.05, true)
            .expect("bump")
            .expect("found");

        let report = run_reflection_pass(&state);
        assert_eq!(report.merged, 1, "should merge one pair");

        let own = db.sqlite.list_own("local", 10).expect("list_own");
        assert_eq!(own.len(), 1);
        let s = &own[0];
        assert_eq!(s.id, "b");
        assert_eq!(s.helpful_count, 4);
        assert_eq!(s.retrieval_count, 6);
        assert!(s.tags.contains(&"pref".to_string()));
        assert!(s.tags.contains(&"lang".to_string()));

        assert!(!own.iter().any(|r| r.id == "a"));
        let gone = db.sqlite.get_by_id("a").expect("get").expect("still there");
        assert_eq!(gone.visibility, Visibility::Archived);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_low_trust_old_row_archived() {
        let dir = tmp("lowtrust");
        let db = sqlite_only_db(&dir);
        let mut r = mk_row("old", "local", "obsolete low value note");
        r.created_ms = now_ms() - 100 * MS_PER_DAY;
        db.sqlite.save(&r).expect("save");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let store = state.memory();
        for _ in 0..3 {
            store
                .record_trust_delta("old", -0.10, false)
                .expect("down")
                .expect("found");
        }
        let cur = db.sqlite.get_by_id("old").expect("get").expect("row");
        assert!(cur.trust_score < 0.3, "trust={}", cur.trust_score);
        assert!(cur.retrieval_count > 0, "branch-1 must ignore retrieval");

        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 1);
        assert!(db.sqlite.list_own("local", 10).expect("own").is_empty());
        assert_eq!(
            db.sqlite
                .get_by_id("old")
                .expect("get")
                .expect("row")
                .visibility,
            Visibility::Archived
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_stale_never_used_archived() {
        let dir = tmp("stale");
        let db = sqlite_only_db(&dir);
        let mut r = mk_row("stale", "local", "never touched note");
        r.created_ms = now_ms() - 95 * MS_PER_DAY;
        r.trust_score = 0.5;
        db.sqlite.save(&r).expect("save");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 1);
        assert!(db.sqlite.list_own("local", 10).expect("own").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_oversized_task_blob_archived_regardless_of_age() {
        let dir = tmp("taskblob");
        let db = sqlite_only_db(&dir);
        let mut r = mk_row("blob", "local", &"污染的全文報告內容".repeat(80));
        r.source = Some("task:tsk_123".to_string());
        r.trust_score = 0.9;
        db.sqlite.save(&r).expect("save");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 1);
        assert!(db.sqlite.list_own("local", 10).expect("own").is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_normal_task_row_kept() {
        let dir = tmp("tasksmall");
        let db = sqlite_only_db(&dir);
        let mut r = mk_row("ok", "local", "完成任務「小事」（chore）：改好了");
        r.source = Some("task:tsk_ok".to_string());
        db.sqlite.save(&r).expect("save");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 0);
        assert_eq!(db.sqlite.list_own("local", 10).expect("own").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_oversized_non_task_row_not_demoted_by_rule3() {
        let dir = tmp("bignontask");
        let db = sqlite_only_db(&dir);
        let mut r = mk_row("distill", "local", &"session 精華很長".repeat(80));
        r.source = Some("session:sess_1".to_string());
        db.sqlite.save(&r).expect("save");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 0, "rule 3 is task-source-scoped only");
        assert_eq!(db.sqlite.list_own("local", 10).expect("own").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_demotes_echoed_prompt_label_rows() {
        let dir = tmp("promptecho");
        let db = sqlite_only_db(&dir);
        for (id, text) in [
            ("echo1", "耐久事實："),
            ("echo2", "耐久事實（每行一條，照範例輸出格式）："),
        ] {
            db.sqlite.save(&mk_row(id, "local", text)).expect("save");
        }
        db.sqlite
            .save(&mk_row("real", "local", "耐久事實：使用者住在台中"))
            .expect("save real");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);

        assert_eq!(report.archived, 2, "只有兩筆純標題該被封存");
        let left = db.sqlite.list_own("local", 10).expect("own");
        assert_eq!(left.len(), 1, "帶真內容的那筆必須留著");
        assert_eq!(left[0].text, "耐久事實：使用者住在台中");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_keeps_recent_or_trusted() {
        let dir = tmp("keep");
        let db = sqlite_only_db(&dir);
        db.sqlite
            .save(&mk_row("young", "local", "fresh note"))
            .expect("save young");
        let mut trusted = mk_row("trusted", "local", "old but valuable");
        trusted.created_ms = now_ms() - 200 * MS_PER_DAY;
        trusted.trust_score = 0.9;
        trusted.retrieval_count = 10;
        db.sqlite.save(&trusted).expect("save trusted");
        let mut mid = mk_row("mid", "local", "old mid value");
        mid.created_ms = now_ms() - 40 * MS_PER_DAY;
        mid.trust_score = 0.4;
        mid.retrieval_count = 2;
        db.sqlite.save(&mid).expect("save mid");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.archived, 0);
        assert_eq!(report.merged, 0);
        assert_eq!(db.sqlite.list_own("local", 10).expect("own").len(), 3);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_without_duplicates_writes_zero_rows() {
        let dir = tmp("nowrite");
        let db = sqlite_only_db(&dir);
        db.sqlite
            .save(&mk_row("n1", "local", "完全不同的第一條記憶"))
            .expect("save n1");
        db.sqlite
            .save(&mk_row("n2", "local", "another unrelated english note"))
            .expect("save n2");
        db.sqlite
            .save(&mk_row("n3", "local", "part trois totalement differente"))
            .expect("save n3");
        assert_eq!(db.sqlite.outbox_len().expect("len0"), 0);

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.merged, 0);
        assert_eq!(report.archived, 0);

        assert_eq!(
            db.sqlite.outbox_len().expect("len1"),
            0,
            "no-merge pass must not rewrite any row"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_isolates_across_principals() {
        let dir = tmp("isolate");
        let db = sqlite_only_db(&dir);
        db.sqlite
            .save(&mk_row("a", "alice", "shared wording exactly same"))
            .expect("save a");
        db.sqlite
            .save(&mk_row("b", "bob", "shared wording exactly same"))
            .expect("save b");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);
        let report = run_reflection_pass(&state);
        assert_eq!(report.merged, 0, "cross-principal must never merge");
        assert_eq!(db.sqlite.list_own("alice", 10).expect("a").len(), 1);
        assert_eq!(db.sqlite.list_own("bob", 10).expect("b").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_dry_run_reports_but_mutates_nothing() {
        let dir = tmp("dryrun");
        let db = sqlite_only_db(&dir);
        db.sqlite
            .save(&mk_row("d1", "local", "使用者偏好繁體中文回覆"))
            .expect("save d1");
        db.sqlite
            .save(&mk_row("d2", "local", "使用者偏好繁體中文回覆"))
            .expect("save d2");
        let mut old = mk_row("old", "local", "totally different obsolete note");
        old.created_ms = now_ms() - 95 * MS_PER_DAY;
        old.trust_score = 0.5;
        db.sqlite.save(&old).expect("save old");

        let state = state_with(db.clone(), |c| c.reflect_dry_run = true);
        let report = run_reflection_pass(&state);
        assert!(report.merged >= 1);
        assert!(report.archived >= 1);
        let own = db.sqlite.list_own("local", 10).expect("own");
        assert_eq!(own.len(), 3);
        for id in ["d1", "d2", "old"] {
            let r = db.sqlite.get_by_id(id).expect("get").expect("exists");
            assert_ne!(r.visibility, Visibility::Archived);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reflect_noop_on_empty_and_single_row() {
        let dir = tmp("noop");
        let db = sqlite_only_db(&dir);
        let state = state_with(db.clone(), |c| c.reflect_dry_run = false);

        let empty = run_reflection_pass(&state);
        assert_eq!(
            empty,
            ReflectReport {
                merged: 0,
                archived: 0,
                principals: 0
            }
        );

        db.sqlite
            .save(&mk_row("solo", "local", "the one and only"))
            .expect("save solo");
        let single = run_reflection_pass(&state);
        assert_eq!(single.merged, 0);
        assert_eq!(single.archived, 0);
        assert_eq!(db.sqlite.list_own("local", 10).expect("own").len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_guarded_by_flag_releases_flag_even_when_body_panics() {
        let flag = std::sync::atomic::AtomicBool::new(false);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_guarded_by_flag(&flag, || panic!("simulated reflection pass panic"));
        }));

        assert!(
            outcome.is_err(),
            "panic must still propagate to the caller (production: panic_guard::guard_iteration)"
        );
        assert!(
            !flag.load(Ordering::SeqCst),
            "reflection_running must be released even after the body panicked, \
             otherwise every future tick is permanently locked out"
        );
    }

    #[test]
    fn run_guarded_by_flag_runs_and_releases_flag_on_success() {
        let flag = std::sync::atomic::AtomicBool::new(false);
        let ran = std::sync::atomic::AtomicBool::new(false);

        let did_run = run_guarded_by_flag(&flag, || {
            ran.store(true, Ordering::SeqCst);
        });

        assert!(did_run);
        assert!(ran.load(Ordering::SeqCst));
        assert!(
            !flag.load(Ordering::SeqCst),
            "flag released after success too"
        );
    }

    #[test]
    fn run_guarded_by_flag_skips_body_when_already_held() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        let ran = std::sync::atomic::AtomicBool::new(false);

        let did_run = run_guarded_by_flag(&flag, || {
            ran.store(true, Ordering::SeqCst);
        });

        assert!(!did_run, "must not run while the flag is already held");
        assert!(!ran.load(Ordering::SeqCst));
        assert!(
            flag.load(Ordering::SeqCst),
            "must not touch a flag it didn't acquire"
        );
    }
}

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::model::ImportedSkill;
use crate::state::AppState;

const MS_PER_DAY: u128 = 86_400_000;

const BACKUP_DIR_NAME: &str = "skill-backups";

/// 一趟生命週期盤點的結果（dry-run 時為「本會做」的決策；apply 時為「實際做了」的動作）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillAuditReport {
    pub stale: Vec<String>,
    pub archived: Vec<String>,
    pub backup_failed: Vec<String>,
}

impl SkillAuditReport {
    pub fn is_empty(&self) -> bool {
        self.stale.is_empty() && self.archived.is_empty() && self.backup_failed.is_empty()
    }
}

/// 跑一趟破壞性階梯：計算候選 → （`apply=true` 時）逐項執行。
/// 天數以參數傳入（`curate_skills` MCP 允許覆寫門檻），事件發送由呼叫端負責。
pub fn run_skill_lifecycle(
    state: &AppState,
    stale_days: u64,
    archive_days: u64,
    apply: bool,
) -> SkillAuditReport {
    let now = now_ms();
    let stale_ms = (stale_days.max(1) as u128).saturating_mul(MS_PER_DAY);
    let archive_ms = (archive_days.max(1) as u128).saturating_mul(MS_PER_DAY);
    let candidates = state
        .registry
        .skill_lifecycle_candidates(now, stale_ms, archive_ms);

    let mut report = SkillAuditReport::default();
    if !apply {
        report.stale = candidates.stale;
        report.archived = candidates.archive;
        return report;
    }

    for name in candidates.stale {
        if state.registry.mark_skill_stale(&name).is_some() {
            report.stale.push(name);
        }
    }
    for name in candidates.archive {
        let Some(skill) = state.registry.find_imported_skill(&name) else {
            continue;
        };
        match backup_skill(state.config.data_dir.as_deref(), &skill, now) {
            Ok(_path) => {
                if state.registry.archive_imported_skill(&name).is_some() {
                    report.archived.push(name);
                }
            }
            Err(err) => {
                state.record_system_event(format!(
                    "🧯 skill 封存已拒絕（備份失敗，永不無備份封存）：{name}——{err}"
                ));
                report.backup_failed.push(name);
            }
        }
    }
    report
}

/// 跑一趟盤點（背景 worker 的入口）：套 config 門檻、依 `skill_audit_auto_apply` 決定
/// dry-run 或實際執行，並依候選名單決定要不要發系統事件（同名單去重）。
pub fn run_skill_audit_pass(state: &AppState) -> SkillAuditReport {
    let cfg = &state.config;
    let report = run_skill_lifecycle(
        state,
        cfg.skill_audit_max_idle_days,
        cfg.skill_audit_archive_after_days,
        cfg.skill_audit_auto_apply,
    );

    let mut last = state
        .skill_audit_last_candidates_hash
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    if report.is_empty() {
        *last = None;
        return report;
    }

    let hash = hash_report(&report);
    if *last == Some(hash) {
        return report;
    }
    *last = Some(hash);
    drop(last);

    let stale_days = cfg.skill_audit_max_idle_days;
    let archive_days = cfg.skill_audit_archive_after_days;
    let stale_names = report.stale.join("、");
    let archive_names = report.archived.join("、");
    let mut parts = Vec::new();
    if cfg.skill_audit_auto_apply {
        if !report.stale.is_empty() {
            parts.push(format!(
                "已標記閒置（Stale，超過 {stale_days} 天未用）：{stale_names}"
            ));
        }
        if !report.archived.is_empty() {
            parts.push(format!(
                "已封存（Archived，Stale 後又 {archive_days} 天未用；完整內容已備份到 {BACKUP_DIR_NAME}/，可用 manage_skill restore 還原）：{archive_names}"
            ));
        }
        if !report.backup_failed.is_empty() {
            parts.push(format!(
                "備份失敗未封存：{}",
                report.backup_failed.join("、")
            ));
        }
        state.record_system_event(format!("🧹 skill 生命週期：{}", parts.join("；")));
    } else {
        if !report.stale.is_empty() {
            parts.push(format!(
                "Stale 候選（超過 {stale_days} 天未用）：{stale_names}"
            ));
        }
        if !report.archived.is_empty() {
            parts.push(format!(
                "封存候選（Stale 後又 {archive_days} 天未用）：{archive_names}"
            ));
        }
        state.record_system_event(format!(
            "🧹 skill 盤點（用量驅動；只碰 agent 建立、未 pinned 的技能）：{}。（自動執行未開啟，僅回報；確要處理可用 curate_skills apply=true）",
            parts.join("；")
        ));
    }

    report
}

/// 把 skill 完整內容備份成 `<data_dir>/skill-backups/<YYYY-MM-DD>-<名稱>.json`。
/// 寫檔後 read-back 驗證可解析才算成功。檔名衝突（同日同名再封存）自動加 `-2`、`-3`…。
pub fn backup_skill(
    data_dir: Option<&Path>,
    skill: &ImportedSkill,
    now_ms: u128,
) -> Result<PathBuf, String> {
    let Some(data_dir) = data_dir else {
        return Err(String::from(
            "no data dir (cannot back up, refusing to archive)",
        ));
    };
    let dir = data_dir.join(BACKUP_DIR_NAME);
    std::fs::create_dir_all(&dir).map_err(|err| format!("create {BACKUP_DIR_NAME}: {err}"))?;
    let (year, month, day) = civil_date_from_ms(now_ms);
    let base = format!(
        "{year:04}-{month:02}-{day:02}-{}",
        sanitize_name(&skill.name)
    );
    let mut path = dir.join(format!("{base}.json"));
    let mut counter = 2;
    while path.exists() {
        path = dir.join(format!("{base}-{counter}.json"));
        counter += 1;
        if counter > 1000 {
            return Err(String::from("too many backups with the same name today"));
        }
    }
    let raw = serde_json::to_string_pretty(skill).map_err(|err| format!("serialize: {err}"))?;
    std::fs::write(&path, &raw).map_err(|err| format!("write backup: {err}"))?;
    let echoed = std::fs::read_to_string(&path).map_err(|err| format!("read-back: {err}"))?;
    serde_json::from_str::<ImportedSkill>(&echoed)
        .map_err(|err| format!("read-back parse: {err}"))?;
    Ok(path)
}

/// 檔名安全化：只留英數 / 底線 / 連字號，其餘換 `_`。
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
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

/// epoch ms → (年, 月, 日)（UTC）。
fn civil_date_from_ms(ms: u128) -> (i64, u32, u32) {
    let days = (ms / MS_PER_DAY) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 報告的去重雜湊：各清單排序後合併雜湊（順序不影響「是否同一批」）。
fn hash_report(report: &SkillAuditReport) -> u64 {
    let mut hasher = DefaultHasher::new();
    for list in [&report.stale, &report.archived, &report.backup_failed] {
        let mut sorted = list.clone();
        sorted.sort();
        sorted.hash(&mut hasher);
    }
    hasher.finish()
}

/// 啟動每日 skill 盤點背景緒：專屬 thread，先睡滿 interval 再跑第一輪。
pub fn spawn_skill_audit_worker(state: Arc<AppState>) {
    thread::spawn(move || {
        loop {
            let interval_secs = state.config.skill_audit_interval_hours.max(1) * 3600;
            sleep_in_chunks(Duration::from_secs(interval_secs));

            crate::panic_guard::guard_iteration(&state, "skill_audit", || {
                if !state.config.skill_audit_enabled {
                    return;
                }
                let _ = run_skill_audit_pass(&state);
            });
        }
    });
}

/// 把一段睡眠切成 ≤60s 的小塊，讓背景緒能及時反應程序關閉。
fn sleep_in_chunks(total: Duration) {
    let chunk = Duration::from_secs(60);
    let mut left = total;
    while left > Duration::ZERO {
        let step = left.min(chunk);
        thread::sleep(step);
        left = left.saturating_sub(step);
    }
}

/// 現在的 epoch 毫秒（u128）。
fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::model::{ImportedSkill, SkillOrigin, SkillState};

    fn now_ms_test() -> u128 {
        now_ms()
    }

    fn make_skill(name: &str, origin: SkillOrigin, last_used: u128) -> ImportedSkill {
        ImportedSkill {
            name: name.to_string(),
            content: String::from("x"),
            created_at: Some(last_used),
            updated_at: Some(last_used),
            last_used_at: Some(last_used),
            created_by: origin,
            ..Default::default()
        }
    }

    fn state_with(mutate: impl FnOnce(&mut RuntimeConfig)) -> AppState {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        mutate(&mut config);
        AppState::new(config)
    }

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("clitalk-skill-audit-{tag}-{nonce}"))
    }

    #[test]
    fn dry_run_reports_stale_candidate_without_touching_it() {
        let state = state_with(|c| {
            c.skill_audit_auto_apply = false;
            c.skill_audit_max_idle_days = 1;
        });
        let old = now_ms_test().saturating_sub(2 * MS_PER_DAY);
        state.registry.replace_imported_skills(vec![make_skill(
            "old-skill",
            SkillOrigin::Agent,
            old,
        )]);

        let report = run_skill_audit_pass(&state);
        assert_eq!(report.stale, vec![String::from("old-skill")]);
        assert!(report.archived.is_empty());

        let events = state.events_json();
        assert!(events.contains("old-skill"), "events: {events}");
        assert!(events.contains("盤點"), "events: {events}");
        assert!(events.contains("自動執行未開啟"), "events: {events}");
        let skill = state
            .registry
            .find_imported_skill("old-skill")
            .expect("skill exists");
        assert_eq!(skill.state, SkillState::Active);
        assert!(skill.enabled);
    }

    #[test]
    fn empty_candidates_emit_no_event() {
        let state = state_with(|c| c.skill_audit_max_idle_days = 45);
        let fresh = now_ms_test();
        state.registry.replace_imported_skills(vec![make_skill(
            "fresh-skill",
            SkillOrigin::Agent,
            fresh,
        )]);

        let report = run_skill_audit_pass(&state);
        assert!(report.is_empty());
        assert_eq!(state.events_json(), "[]");
    }

    #[test]
    fn same_candidate_list_is_deduped_across_cycles() {
        let state = state_with(|c| {
            c.skill_audit_auto_apply = false;
            c.skill_audit_max_idle_days = 1;
        });
        let old = now_ms_test().saturating_sub(2 * MS_PER_DAY);
        state.registry.replace_imported_skills(vec![make_skill(
            "old-skill",
            SkillOrigin::Agent,
            old,
        )]);

        let first = run_skill_audit_pass(&state);
        assert_eq!(first.stale, vec![String::from("old-skill")]);
        let after_first = state.events_json();
        assert!(after_first.contains("old-skill"));

        let second = run_skill_audit_pass(&state);
        assert_eq!(second.stale, vec![String::from("old-skill")]);
        let after_second = state.events_json();
        assert_eq!(
            after_first, after_second,
            "same candidate list must not emit a second event"
        );
    }

    /// 只碰 Agent 出身；Seed / User / pinned 永不入列（即使 auto_apply=true）。
    #[test]
    fn ladder_only_touches_agent_created_unpinned_skills() {
        let state = state_with(|c| {
            c.skill_audit_auto_apply = true;
            c.skill_audit_max_idle_days = 1;
            c.skill_audit_archive_after_days = 1;
        });
        let old = now_ms_test().saturating_sub(10 * MS_PER_DAY);
        let mut pinned = make_skill("agent-pinned", SkillOrigin::Agent, old);
        pinned.pinned = true;
        state.registry.replace_imported_skills(vec![
            make_skill("agent-idle", SkillOrigin::Agent, old),
            make_skill("seed-idle", SkillOrigin::Seed, old),
            make_skill("user-idle", SkillOrigin::User, old),
            pinned,
        ]);

        let report = run_skill_audit_pass(&state);
        assert_eq!(report.stale, vec![String::from("agent-idle")]);
        assert!(report.archived.is_empty());

        let skills = state.registry.list_imported_skills();
        let find = |name: &str| skills.iter().find(|s| s.name == name).unwrap();
        assert_eq!(find("agent-idle").state, SkillState::Stale);
        assert_eq!(find("seed-idle").state, SkillState::Active);
        assert_eq!(find("user-idle").state, SkillState::Active);
        assert_eq!(find("agent-pinned").state, SkillState::Active);
        assert!(find("agent-idle").enabled);
    }

    /// Stale 再逾期 → Archived（enabled=false），且備份檔存在、內容可還原。
    #[test]
    fn archive_writes_backup_file_and_restore_recovers() {
        let dir = temp_data_dir("archive-backup");
        std::fs::create_dir_all(&dir).unwrap();
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.skill_audit_auto_apply = true;
        config.skill_audit_max_idle_days = 1;
        config.skill_audit_archive_after_days = 1;
        let state = AppState::new(config);

        let old = now_ms_test().saturating_sub(10 * MS_PER_DAY);
        let mut skill = make_skill("agent-doomed", SkillOrigin::Agent, old);
        skill.state = SkillState::Stale;
        skill.content = String::from("PRECIOUS BODY");
        state.registry.replace_imported_skills(vec![skill]);

        let report = run_skill_audit_pass(&state);
        assert_eq!(report.archived, vec![String::from("agent-doomed")]);
        assert!(report.backup_failed.is_empty());

        let archived = state
            .registry
            .find_imported_skill("agent-doomed")
            .expect("skill still exists (never deleted)");
        assert_eq!(archived.state, SkillState::Archived);
        assert!(!archived.enabled);

        let backups: Vec<_> = std::fs::read_dir(dir.join(BACKUP_DIR_NAME))
            .expect("backup dir exists")
            .filter_map(Result::ok)
            .collect();
        assert_eq!(backups.len(), 1, "exactly one backup file");
        let raw = std::fs::read_to_string(backups[0].path()).unwrap();
        let restored_copy: ImportedSkill = serde_json::from_str(&raw).expect("backup parses");
        assert_eq!(restored_copy.name, "agent-doomed");
        assert_eq!(restored_copy.content, "PRECIOUS BODY");

        let restored = state
            .registry
            .restore_imported_skill("agent-doomed")
            .expect("restore");
        assert_eq!(restored.state, SkillState::Active);
        assert!(restored.enabled);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 無 data_dir（備份不可能成功）→ 拒絕封存，skill 保持 Stale。
    #[test]
    fn archive_refused_when_backup_impossible() {
        let state = state_with(|c| {
            c.skill_audit_auto_apply = true;
            c.skill_audit_max_idle_days = 1;
            c.skill_audit_archive_after_days = 1;
        });
        let old = now_ms_test().saturating_sub(10 * MS_PER_DAY);
        let mut skill = make_skill("agent-lucky", SkillOrigin::Agent, old);
        skill.state = SkillState::Stale;
        state.registry.replace_imported_skills(vec![skill]);

        let report = run_skill_audit_pass(&state);
        assert!(report.archived.is_empty());
        assert_eq!(report.backup_failed, vec![String::from("agent-lucky")]);
        let skill = state
            .registry
            .find_imported_skill("agent-lucky")
            .expect("skill");
        assert_eq!(
            skill.state,
            SkillState::Stale,
            "not archived without backup"
        );
        assert!(skill.enabled);
    }

    /// 建立 Agent 技能 → 模擬 60 天未用 → dry-run 回報 Stale／Archive 決策 → pinned 後完全豁免。
    #[test]
    fn demo_destruction_ladder_flow() {
        let state = state_with(|c| {
            c.skill_audit_auto_apply = false;
            c.skill_audit_max_idle_days = 30;
            c.skill_audit_archive_after_days = 30;
        });
        state.registry.upsert_imported_skill(
            String::from("demo-agent-skill"),
            String::from("demo"),
            String::from("prompt"),
            String::from("demo body"),
            None,
            SkillOrigin::Agent,
        );
        let sixty_days_ago = now_ms_test().saturating_sub(60 * MS_PER_DAY);
        let mut skill = state
            .registry
            .find_imported_skill("demo-agent-skill")
            .unwrap();
        skill.last_used_at = Some(sixty_days_ago);
        skill.updated_at = Some(sixty_days_ago);
        skill.created_at = Some(sixty_days_ago);
        state.registry.replace_imported_skills(vec![skill]);

        let dry1 = run_skill_audit_pass(&state);
        println!(
            "[demo] dry-run #1 (Active, idle 60d) -> stale={:?} archive={:?}",
            dry1.stale, dry1.archived
        );
        assert_eq!(dry1.stale, vec![String::from("demo-agent-skill")]);

        state.registry.mark_skill_stale("demo-agent-skill");
        let dry2 = run_skill_audit_pass(&state);
        println!(
            "[demo] dry-run #2 (Stale, idle 60d)  -> stale={:?} archive={:?}",
            dry2.stale, dry2.archived
        );
        assert_eq!(dry2.archived, vec![String::from("demo-agent-skill")]);

        state.registry.set_skill_pinned("demo-agent-skill", true);
        let dry3 = run_skill_audit_pass(&state);
        println!(
            "[demo] dry-run #3 (pinned)           -> stale={:?} archive={:?}",
            dry3.stale, dry3.archived
        );
        assert!(dry3.is_empty());
    }

    #[test]
    fn civil_date_from_ms_matches_known_dates() {
        assert_eq!(civil_date_from_ms(1_785_628_800_000), (2026, 8, 2));
        assert_eq!(civil_date_from_ms(0), (1970, 1, 1));
    }
}

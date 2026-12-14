use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::maintenance::MaintenanceReport;
use crate::model::{
    Butler, ButlerKind, ButlerSchedule, CatalogRecord, DeliverTarget, DiscordRoute,
    DiscordRouteKind, DiscordSettings, ImportedMcpServer, ImportedSkill, Provider,
    ScheduleJudgmentMode, ScheduleKind, ScheduleScript, ScheduleStatus, ScriptRuntime, Session,
    SessionKind, SessionStatus, Task, TaskKind, TaskStatus, ToolDef,
};
use crate::system_subsystems;

pub const SYSTEM_BUTLER_ID: &str = "butler_default";
const DD_BUTLER_ID: &str = "butler_dd";
const SYSTEM_BUTLER_NICK: &str = "\u{7cfb}\u{7d71}\u{7ba1}\u{5bb6}";
const DD_BUTLER_NICK: &str = "\u{0044}\u{0069}\u{0073}\u{0063}\u{006f}\u{0072}\u{0064}";
#[cfg(test)]
const MAX_TASK_EVIDENCE: usize = 200;

#[derive(Debug, PartialEq, Eq)]
pub enum RegistryError {
    ButlerNotFound,
    SessionNotFound,
    InvalidCron,
}

impl RegistryError {
    pub fn message(&self) -> &'static str {
        match self {
            Self::ButlerNotFound => "butler not found",
            Self::SessionNotFound => "session not found",
            Self::InvalidCron => {
                "invalid or unsatisfiable cron expression (5 fields: minute hour day month weekday)"
            }
        }
    }
}

pub struct Registry {
    inner: Mutex<RegistryInner>,
    counter: AtomicU64,
    data_path: Option<PathBuf>,
    persist_gen: AtomicU64,
    write_lock: Mutex<u64>,
    last_auto_backup_ms: AtomicU64,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryInner {
    sessions: Vec<Session>,
    #[serde(default)]
    session_predecessors: BTreeMap<String, String>,
    tasks: Vec<Task>,
    butlers: Vec<Butler>,
    #[serde(default)]
    imported_skills: Vec<ImportedSkill>,
    #[serde(default)]
    imported_mcps: Vec<ImportedMcpServer>,
    #[serde(default)]
    tools: Vec<ToolDef>,
    #[serde(default)]
    session_models: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    schedules: Vec<ButlerSchedule>,
    #[serde(default)]
    discord_routes: Vec<DiscordRoute>,
    #[serde(default)]
    discord_settings: DiscordSettings,
    #[serde(default)]
    disabled_builtin_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tool_factory_jobs: Vec<serde_json::Value>,
    #[serde(default)]
    tool_catalog: Vec<CatalogRecord>,
    #[serde(default)]
    llm_sources: Vec<crate::llm_sources::LlmSource>,
    #[serde(default)]
    llm_defaults: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    llm_source_status: std::collections::BTreeMap<String, crate::llm_sources::LlmSourceStatus>,
    #[serde(default)]
    llm_fallback_order: Vec<String>,
    #[serde(default)]
    llm_fallback_overrides: std::collections::BTreeMap<String, bool>,
    /// 種子技能名稱 → 種下或最後一次同步時的內容 hash（[`crate::model::seed_skill_hash`]）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    seed_skill_hashes: BTreeMap<String, String>,
    /// 使用者刪掉的種子技能名稱；種子不再把它們種回來。
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    seed_skill_tombstones: std::collections::BTreeSet<String>,
    /// 使用者刪掉的預設工具 id；種子不再把它們種回來。
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    seed_tool_tombstones: std::collections::BTreeSet<String>,
}

/// 破壞性階梯的唯讀決策結果：本輪各階的候選名稱。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkillLifecycleCandidates {
    pub stale: Vec<String>,
    pub archive: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedSkillRetirement {
    Removed,
    Disabled,
}

/// [`Registry::refresh_seed_skill_content`] 的結果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeedSkillSync {
    /// 紀錄沒被改過，已換成新版內容。
    Updated,
    /// 紀錄的現值與記下的 hash 不符（被改過，或舊資料沒有 hash），保留不動。
    KeptEdited,
}

pub struct CreateSession {
    pub name: String,
    pub provider: Provider,
    pub kind: SessionKind,
    pub cwd: String,
    pub subsystem: Option<String>,
}

pub struct CreateTask {
    pub butler_id: String,
    pub kind: TaskKind,
    pub title: String,
    pub description: String,
    pub session_id: Option<String>,
    pub requested_by: Option<String>,
    pub requester_session_id: Option<String>,
    pub requester_agent_id: Option<String>,
}

pub struct CreateSchedule {
    pub butler_id: String,
    pub title: String,
    pub instruction: String,
    pub interval_seconds: Option<u64>,
    pub cron: Option<String>,
    pub deliver: Option<DeliverTarget>,
}

/// 建立程式型排程的輸入。
pub struct CreateScriptSchedule {
    pub butler_id: String,
    pub title: String,
    pub instruction: String,
    pub interval_seconds: Option<u64>,
    pub cron: Option<String>,
    pub deliver: Option<DeliverTarget>,
    pub timeout_seconds: Option<u64>,
    pub runtime: ScriptRuntime,
}

/// 排程的執行頻率：cron（5 欄、站台設定的當地時間）或每隔幾秒，兩者擇一。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ScheduleTiming {
    Cron(String),
    Interval(u64),
}

/// 一次套用的排程變更；`None` 的欄位維持原樣。
#[derive(Clone, Debug, Default)]
pub struct ScheduleUpdate {
    pub title: Option<String>,
    pub timing: Option<ScheduleTiming>,
    pub timeout_seconds: Option<u64>,
    pub deliver: Option<DeliverTarget>,
    pub status: Option<ScheduleStatus>,
}

/// 新頻率的下一次觸發時間（epoch ms）；cron 無效或無解回 `Err(RegistryError::InvalidCron)`。
pub fn next_run_for_timing(timing: &ScheduleTiming) -> Result<u128, RegistryError> {
    let now = now_ms();
    match timing {
        ScheduleTiming::Cron(expr) => initial_next_run_at(Some(expr), None, now),
        ScheduleTiming::Interval(seconds) => initial_next_run_at(None, Some(*seconds), now),
    }
}

/// Discord 路由的擁有者 agent id：`kind == User` 的路由回 `discord_user_<user_id>`，其他種類回 `None`。
pub fn discord_route_owner_agent_id(route: &DiscordRoute) -> Option<String> {
    if route.kind != DiscordRouteKind::User {
        return None;
    }
    route
        .user_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(discord_user_agent_id)
}

pub struct UpsertDiscordRoute {
    pub channel_id: String,
    pub kind: DiscordRouteKind,
    pub butler_id: Option<String>,
    pub user_id: Option<String>,
    pub channel_name: Option<String>,
}

pub struct UpdateDiscordSettings {
    pub token_set: Option<bool>,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
}

impl Registry {
    pub fn with_data_dir(data_dir: Option<PathBuf>) -> Self {
        let data_path = data_dir.map(|dir| dir.join("registry.json"));
        let mut inner = match data_path.as_ref() {
            Some(path) if path.exists() => Self::load_inner(path).unwrap_or_else(|err| {
                let backup =
                    path.with_file_name(format!("registry.json.corrupt-{}", std::process::id()));
                let _ = fs::copy(path, &backup);
                panic!(
                    "registry.json 存在卻無法解析（{err}）。已將壞檔備份到 {}；\
                     為避免以空白狀態覆寫掉資料（專案/管家/sessions），已中止啟動。\
                     請還原正確的 registry.json（或最近的 registry.json.bak-*）後再啟動。",
                    backup.display()
                );
            }),
            _ => RegistryInner::default(),
        };
        ensure_core_butlers(&mut inner);
        ensure_session_metadata(&mut inner);

        let registry = Self {
            inner: Mutex::new(inner),
            counter: AtomicU64::new(0),
            data_path,
            persist_gen: AtomicU64::new(0),
            write_lock: Mutex::new(0),
            last_auto_backup_ms: AtomicU64::new(now_ms() as u64),
        };
        if let Some(path) = registry.data_path.as_ref().filter(|path| path.exists()) {
            let removed = crate::atomic_write::cleanup_orphan_tmps(path);
            if removed > 0 {
                eprintln!("registry: 清除 {removed} 個上次殘留的孤兒暫存檔");
            }
            match crate::registry_backup::backup_now(path, crate::site_settings::utc_offset_min()) {
                Ok(Some(backup)) => {
                    eprintln!("registry: 開機自動備份 → {}", backup.display());
                }
                Ok(None) => {}
                Err(err) => eprintln!("registry: 開機自動備份失敗（不影響啟動）：{err}"),
            }
        }
        let _ = registry.persist();
        registry
    }

    /// 每隔 `AUTO_BACKUP_INTERVAL_MS` 自動備份一次 registry.json；未到期直接回 `None`，
    /// 成功建立備份時回傳其路徑。
    pub fn auto_backup_tick(&self) -> Option<PathBuf> {
        let path = self.data_path.as_ref()?;
        let now = now_ms() as u64;
        let last = self.last_auto_backup_ms.load(Ordering::SeqCst);
        if now.saturating_sub(last) < crate::registry_backup::AUTO_BACKUP_INTERVAL_MS {
            return None;
        }
        if self
            .last_auto_backup_ms
            .compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return None;
        }
        match crate::registry_backup::backup_now(path, crate::site_settings::utc_offset_min()) {
            Ok(created) => created,
            Err(err) => {
                eprintln!("registry: 自動備份失敗：{err}");
                None
            }
        }
    }

    /// 把上次備份時間歸零，讓下一次 `auto_backup_tick` 立即到期。
    #[cfg(test)]
    pub(crate) fn force_auto_backup_due(&self) {
        self.last_auto_backup_ms.store(0, Ordering::SeqCst);
    }

    fn lock_inner(&self) -> MutexGuard<'_, RegistryInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn create_session(&self, input: CreateSession) -> Session {
        let mut inner = self.lock_inner();
        let cwd = input.cwd;
        let root_agent_id = None;
        let mut session = Session {
            id: self.next_id("sess"),
            name: input.name,
            provider: input.provider,
            source_id: None,
            kind: input.kind,
            root_agent_id,
            parent_session_id: None,
            subsystem: None,
            display_role: None,
            cwd,
            created_at: now_ms(),
            status: SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        system_subsystems::prepare_new_session(&mut session, input.subsystem.as_deref());
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        session
    }

    /// 插入一個帶指定 `root_agent_id` 的 session（`create_session` 一律 `root_agent_id=None`）。
    #[cfg(test)]
    pub(crate) fn insert_session_for_test(
        &self,
        name: &str,
        root_agent_id: Option<&str>,
    ) -> Session {
        let mut inner = self.lock_inner();
        let session = Session {
            id: self.next_id("sess"),
            name: name.to_string(),
            provider: Provider::Claude,
            source_id: None,
            kind: SessionKind::Butler,
            root_agent_id: root_agent_id.map(str::to_string),
            parent_session_id: None,
            subsystem: None,
            display_role: None,
            cwd: String::from("."),
            created_at: now_ms(),
            status: SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        inner.sessions.push(session.clone());
        session
    }

    /// 插入一筆帶指定 provider 與 resume id 的 session。
    #[cfg(test)]
    pub(crate) fn insert_legacy_session_for_test(
        &self,
        provider: Provider,
        provider_session_id: Option<&str>,
    ) -> Session {
        let mut session = self.insert_session_for_test("legacy session", None);
        let mut inner = self.lock_inner();
        let stored = inner
            .sessions
            .iter_mut()
            .find(|candidate| candidate.id == session.id)
            .expect("inserted session");
        stored.provider = provider;
        stored.provider_session_id = provider_session_id.map(str::to_string);
        session = stored.clone();
        session
    }

    pub fn create_task(&self, input: CreateTask) -> Result<Task, RegistryError> {
        let now = now_ms();
        let mut inner = self.lock_inner();

        if !inner
            .butlers
            .iter()
            .any(|butler| butler.id == input.butler_id)
        {
            return Err(RegistryError::ButlerNotFound);
        }
        if let Some(session_id) = &input.session_id {
            if !inner
                .sessions
                .iter()
                .any(|session| session.id == *session_id)
            {
                return Err(RegistryError::SessionNotFound);
            }
        }

        let task = Task {
            id: self.next_id("task"),
            butler_id: input.butler_id,
            kind: input.kind,
            title: input.title,
            description: input.description,
            status: TaskStatus::Pending,
            session_id: input.session_id,
            summary: None,
            requested_by: input.requested_by,
            requester_session_id: input.requester_session_id,
            requester_agent_id: input.requester_agent_id,
            created_at: now,
            updated_at: now,
            completed_at: None,
            archived_at: None,
            schedule_id: None,
            tool_evidence: Vec::new(),
        };
        inner.tasks.push(task.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Ok(task)
    }

    pub fn upsert_butler(&self, input: Butler) -> Butler {
        let mut inner = self.lock_inner();
        if let Some(existing) = inner
            .butlers
            .iter_mut()
            .find(|butler| butler.id == input.id)
        {
            existing.nick = input.nick;
            existing.kind = input.kind;
            existing.provider = input.provider;
            existing.data_dir = input.data_dir;
            existing.persona_path = input.persona_path;
            existing.skills = input.skills;
            existing.mcps = input.mcps;
            existing.use_global_tools = input.use_global_tools;
            existing.builtin_tools = input.builtin_tools;
            let butler = existing.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return butler;
        }
        inner.butlers.push(input.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        input
    }

    pub fn find_session(&self, session_id: &str) -> Option<Session> {
        let inner = self.lock_inner();
        inner
            .sessions
            .iter()
            .find(|session| session.id == session_id)
            .cloned()
    }

    pub fn find_butler(&self, butler_id: &str) -> Option<Butler> {
        let inner = self.lock_inner();
        inner
            .butlers
            .iter()
            .find(|butler| butler.id == butler_id)
            .cloned()
    }

    #[cfg(test)]
    pub fn replace_imported_skills(&self, skills: Vec<ImportedSkill>) {
        let mut inner = self.lock_inner();
        inner.imported_skills = skills;
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
    }

    #[cfg(test)]
    pub fn replace_imported_mcps(&self, mcps: Vec<ImportedMcpServer>) {
        let mut inner = self.lock_inner();
        inner.imported_mcps = mcps;
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
    }

    pub fn set_skill_enabled(&self, name: &str, enabled: bool) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        let skill = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)?;
        if skill.quarantined && enabled {
            return None;
        }
        skill.enabled = enabled;
        let skill = skill.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 內建 clitalk MCP 工具是否啟用（不在停用黑名單裡即啟用）。
    pub fn builtin_tool_enabled(&self, name: &str) -> bool {
        let inner = self.lock_inner();
        !inner
            .disabled_builtin_tools
            .iter()
            .any(|disabled| disabled == name)
    }

    /// 開關內建 clitalk MCP 工具並持久化。
    /// `enabled=false` 把工具名加入停用黑名單；`enabled=true` 從黑名單移除。
    /// `name` 必須是 `list_mcp_tools()` 裡的合法工具名，否則回 `false`（不變更）。
    pub fn set_builtin_tool_enabled(&self, name: &str, enabled: bool) -> bool {
        let is_valid = crate::mcp_bridge::list_mcp_tools()
            .iter()
            .any(|tool| tool.name == name);
        if !is_valid {
            return false;
        }
        let mut inner = self.lock_inner();
        if enabled {
            inner.disabled_builtin_tools.retain(|item| item != name);
        } else if !inner.disabled_builtin_tools.iter().any(|item| item == name) {
            inner.disabled_builtin_tools.push(name.to_string());
        }
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        true
    }

    pub fn set_mcp_enabled(&self, name: &str, enabled: bool) -> Option<ImportedMcpServer> {
        let mut inner = self.lock_inner();
        let mcp = inner
            .imported_mcps
            .iter_mut()
            .find(|mcp| mcp.name == name)?;
        mcp.enabled = enabled;
        let mcp = mcp.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(mcp)
    }

    /// 冪等種入一個種子 skill：已存在同名項目、或使用者刪過（tombstone）一律略過並回 `None`；
    /// 新增則回 `Some(skill)`，出身標 `Seed`，並記下內容 hash。
    pub fn add_imported_skill_if_missing(
        &self,
        name: String,
        description: String,
        kind: String,
        content: String,
    ) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        if inner.imported_skills.iter().any(|skill| skill.name == name)
            || inner.seed_skill_tombstones.contains(&name)
        {
            return None;
        }
        inner.seed_skill_hashes.insert(
            name.clone(),
            crate::model::seed_skill_hash(&kind, &description, &content),
        );
        let now = now_ms();
        let skill = ImportedSkill {
            name,
            description,
            kind,
            content,
            enabled: true,
            quarantined: false,
            quarantine_reason: None,
            source_path: None,
            created_at: Some(now),
            updated_at: Some(now),
            use_count: 0,
            last_used_at: None,
            state: crate::model::SkillState::Active,
            pinned: false,
            created_by: crate::model::SkillOrigin::Seed,
            owner_agent_id: None,
            proposed_shared_at: None,
        };
        inner.imported_skills.push(skill.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 冪等加入一個 imported MCP 伺服器登錄：已存在同名項目一律略過。
    pub fn add_imported_mcp_if_missing(
        &self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> Option<ImportedMcpServer> {
        let mut inner = self.lock_inner();
        if inner.imported_mcps.iter().any(|mcp| mcp.name == name) {
            return None;
        }
        let mcp = ImportedMcpServer {
            name,
            transport: crate::model::McpTransport::Stdio,
            command,
            args,
            env: BTreeMap::new(),
            url: None,
            source_path: None,
            enabled: true,
        };
        inner.imported_mcps.push(mcp.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(mcp)
    }

    /// 取得目前所有 imported skill 紀錄（含未啟用與隔離者）。
    pub fn list_imported_skills(&self) -> Vec<ImportedSkill> {
        let inner = self.lock_inner();
        inner.imported_skills.clone()
    }

    /// 取得目前所有 imported MCP 伺服器紀錄（含停用者）。
    pub fn list_imported_mcps(&self) -> Vec<ImportedMcpServer> {
        let inner = self.lock_inner();
        inner.imported_mcps.clone()
    }

    /// 建立或更新 imported skill。`origin_if_new` 只在新建時生效；
    /// 更新既有 skill 時保留 `created_by` 與用量遙測，並把生命週期狀態拉回 Active。
    pub fn upsert_imported_skill(
        &self,
        name: String,
        description: String,
        kind: String,
        content: String,
        source_path: Option<String>,
        origin_if_new: crate::model::SkillOrigin,
    ) -> ImportedSkill {
        let mut inner = self.lock_inner();
        let now = now_ms();
        if let Some(skill) = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)
        {
            skill.description = description;
            skill.kind = kind;
            skill.content = content;
            if let Some(path) = source_path {
                skill.source_path = Some(path).filter(|p| !p.trim().is_empty());
            }
            skill.enabled = true;
            skill.quarantined = false;
            skill.quarantine_reason = None;
            skill.state = crate::model::SkillState::Active;
            skill.updated_at = Some(now);
            let skill = skill.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return skill;
        }
        let skill = ImportedSkill {
            name,
            description,
            kind,
            content,
            enabled: true,
            quarantined: false,
            quarantine_reason: None,
            source_path: source_path.filter(|p| !p.trim().is_empty()),
            created_at: Some(now),
            updated_at: Some(now),
            use_count: 0,
            last_used_at: None,
            state: crate::model::SkillState::Active,
            pinned: false,
            created_by: origin_if_new,
            owner_agent_id: None,
            proposed_shared_at: None,
        };
        inner.imported_skills.push(skill.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        skill
    }

    /// 個人技能空間的 upsert：只允許寫同名技能不存在、或同名技能的 `owner_agent_id` 相同兩種情形；
    /// 想蓋掉共用技能或別人的個人技能回 `Err`，不變更任何資料。檢查與寫入在同一把鎖內完成。
    /// 出身固定為 `Agent`。
    pub fn upsert_personal_skill(
        &self,
        owner_agent_id: &str,
        name: String,
        description: String,
        kind: String,
        content: String,
    ) -> Result<ImportedSkill, String> {
        let mut inner = self.lock_inner();
        let now = now_ms();
        if let Some(skill) = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)
        {
            if skill.owner_agent_id.as_deref() != Some(owner_agent_id) {
                return Err(format!(
                    "技能「{name}」不屬於你（它是共用技能或其他成員的個人技能），\
                     你只能建立／修改自己的個人技能；請換一個技能名稱。"
                ));
            }
            skill.description = description;
            skill.kind = kind;
            skill.content = content;
            skill.enabled = true;
            skill.quarantined = false;
            skill.quarantine_reason = None;
            skill.state = crate::model::SkillState::Active;
            skill.updated_at = Some(now);
            let skill = skill.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return Ok(skill);
        }
        let skill = ImportedSkill {
            name,
            description,
            kind,
            content,
            enabled: true,
            quarantined: false,
            quarantine_reason: None,
            source_path: None,
            created_at: Some(now),
            updated_at: Some(now),
            use_count: 0,
            last_used_at: None,
            state: crate::model::SkillState::Active,
            pinned: false,
            created_by: crate::model::SkillOrigin::Agent,
            owner_agent_id: Some(owner_agent_id.to_string()),
            proposed_shared_at: None,
        };
        inner.imported_skills.push(skill.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Ok(skill)
    }

    /// 以新版種子內容（含 `kind`）同步一支種子技能。只動種子出身且共用的那筆：
    /// - 現值已等於新版：補記 hash（舊資料沒有 hash 時），回 `None`；
    /// - 現值的 hash 等於記下的 hash（種下後沒被改過）：覆寫並更新 hash，回 `Updated`；
    /// - 其餘（被改過，或舊資料沒有 hash 而內容不同）：不動，回 `KeptEdited`。
    ///
    /// 不存在或非種子出身時回 `None`。
    pub fn refresh_seed_skill_content(
        &self,
        name: &str,
        description: &str,
        kind: &str,
        content: &str,
    ) -> Option<SeedSkillSync> {
        let mut inner = self.lock_inner();
        let index = inner.imported_skills.iter().position(|skill| {
            skill.name == name
                && skill.created_by == crate::model::SkillOrigin::Seed
                && skill.owner_agent_id.is_none()
        })?;
        let new_hash = crate::model::seed_skill_hash(kind, description, content);
        let current = &inner.imported_skills[index];
        let current_hash =
            crate::model::seed_skill_hash(&current.kind, &current.description, &current.content);
        let recorded = inner.seed_skill_hashes.get(name).cloned();
        let outcome = if current_hash == new_hash {
            if recorded.as_deref() == Some(new_hash.as_str()) {
                return None;
            }
            inner.seed_skill_hashes.insert(name.to_string(), new_hash);
            None
        } else if recorded.as_deref() == Some(current_hash.as_str()) {
            let skill = &mut inner.imported_skills[index];
            skill.description = description.to_string();
            skill.kind = kind.to_string();
            skill.content = content.to_string();
            skill.updated_at = Some(now_ms());
            inner.seed_skill_hashes.insert(name.to_string(), new_hash);
            Some(SeedSkillSync::Updated)
        } else {
            return Some(SeedSkillSync::KeptEdited);
        };
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        outcome
    }

    /// 收掉一支已退役的種子技能：只動種子出身且共用的那筆；
    /// 現值的 hash 等於記下的 hash（沒被改過）則整筆移除，其餘（被改過、或舊資料沒有 hash）保留內容並停用。
    /// 回傳做了什麼；不存在、非種子或已經停用時回 `None`。
    pub fn retire_seed_skill(&self, name: &str) -> Option<SeedSkillRetirement> {
        let mut inner = self.lock_inner();
        let index = inner.imported_skills.iter().position(|skill| {
            skill.name == name
                && skill.created_by == crate::model::SkillOrigin::Seed
                && skill.owner_agent_id.is_none()
        })?;
        let recorded = inner.seed_skill_hashes.get(name).cloned();
        let skill = &mut inner.imported_skills[index];
        let untouched = recorded.as_deref()
            == Some(
                crate::model::seed_skill_hash(&skill.kind, &skill.description, &skill.content)
                    .as_str(),
            );
        let outcome = if untouched {
            inner.imported_skills.remove(index);
            inner.seed_skill_hashes.remove(name);
            SeedSkillRetirement::Removed
        } else if skill.enabled {
            skill.enabled = false;
            SeedSkillRetirement::Disabled
        } else {
            return None;
        };
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(outcome)
    }

    /// 移除一個 imported skill（依名稱）；回傳是否真的移除。
    /// 移除的是共用的種子技能時記一筆 tombstone，之後種子不會再把它種回來。
    pub fn remove_imported_skill(&self, name: &str) -> bool {
        let mut inner = self.lock_inner();
        let removed_seed = inner.imported_skills.iter().any(|skill| {
            skill.name == name
                && skill.created_by == crate::model::SkillOrigin::Seed
                && skill.owner_agent_id.is_none()
        });
        let before = inner.imported_skills.len();
        inner.imported_skills.retain(|skill| skill.name != name);
        let removed = inner.imported_skills.len() != before;
        if removed_seed {
            inner.seed_skill_hashes.remove(name);
            inner.seed_skill_tombstones.insert(name.to_string());
        }
        if removed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        removed
    }

    /// 使用者刪掉、不再種回的種子技能名稱。
    #[cfg(test)]
    pub fn seed_skill_tombstones(&self) -> Vec<String> {
        self.lock_inner()
            .seed_skill_tombstones
            .iter()
            .cloned()
            .collect()
    }

    /// 記錄一批 skill 的內容被注入 session：命中的名稱 `use_count += 1`、`last_used_at = now`；
    /// 原本標 `Stale` 者回到 `Active`，`Archived` 不變。回傳實際更新的筆數；有更新才落盤。
    pub fn record_skill_use(&self, names: &[String]) -> usize {
        if names.is_empty() {
            return 0;
        }
        let now = now_ms();
        let mut inner = self.lock_inner();
        let mut touched = 0;
        for skill in inner.imported_skills.iter_mut() {
            if !names.iter().any(|name| name == &skill.name) {
                continue;
            }
            skill.use_count = skill.use_count.saturating_add(1);
            skill.last_used_at = Some(now);
            if skill.state == crate::model::SkillState::Stale {
                skill.state = crate::model::SkillState::Active;
            }
            touched += 1;
        }
        if touched > 0 {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        touched
    }

    /// 取得單一 imported skill 的完整紀錄。
    pub fn find_imported_skill(&self, name: &str) -> Option<ImportedSkill> {
        let inner = self.lock_inner();
        inner
            .imported_skills
            .iter()
            .find(|skill| skill.name == name)
            .cloned()
    }

    /// 設定 skill 的 pinned 旗標（pinned 者豁免生命週期降級）。
    pub fn set_skill_pinned(&self, name: &str, pinned: bool) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        let skill = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)?;
        skill.pinned = pinned;
        let skill = skill.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 把 skill 標為 `Stale`（只改狀態，不改 enabled 與內容）。
    pub fn mark_skill_stale(&self, name: &str) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        let skill = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)?;
        skill.state = crate::model::SkillState::Stale;
        let skill = skill.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 封存 skill：`state=Archived` 且 `enabled=false`（不刪除、可還原）；本方法只做狀態切換，不備份。
    pub fn archive_imported_skill(&self, name: &str) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        let skill = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)?;
        skill.state = crate::model::SkillState::Archived;
        skill.enabled = false;
        let skill = skill.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 還原被封存或被標 Stale 的 skill：`state=Active`；未被隔離者同時 `enabled=true`。
    pub fn restore_imported_skill(&self, name: &str) -> Option<ImportedSkill> {
        let mut inner = self.lock_inner();
        let skill = inner
            .imported_skills
            .iter_mut()
            .find(|skill| skill.name == name)?;
        skill.state = crate::model::SkillState::Active;
        if !skill.quarantined {
            skill.enabled = true;
        }
        let skill = skill.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(skill)
    }

    /// 依用量找出生命週期候選（唯讀，不改任何狀態）。只看 `created_by=Agent` 且未 pinned 的技能；
    /// 閒置時間以 `last_used_at`、`updated_at`、`created_at` 依序取第一個有值者計算：
    /// - `Active` 且閒置 >= `stale_ms` 為 Stale 候選。
    /// - `Stale` 且閒置 >= `stale_ms + archive_ms` 為 Archived 候選。
    pub fn skill_lifecycle_candidates(
        &self,
        now: u128,
        stale_ms: u128,
        archive_ms: u128,
    ) -> SkillLifecycleCandidates {
        let inner = self.lock_inner();
        let mut candidates = SkillLifecycleCandidates::default();
        for skill in inner.imported_skills.iter() {
            if skill.created_by != crate::model::SkillOrigin::Agent || skill.pinned {
                continue;
            }
            let last_touch = skill
                .last_used_at
                .or(skill.updated_at)
                .or(skill.created_at)
                .unwrap_or(0);
            let idle = now.saturating_sub(last_touch);
            match skill.state {
                crate::model::SkillState::Active if idle >= stale_ms => {
                    candidates.stale.push(skill.name.clone());
                }
                crate::model::SkillState::Stale if idle >= stale_ms.saturating_add(archive_ms) => {
                    candidates.archive.push(skill.name.clone());
                }
                _ => {}
            }
        }
        candidates
    }

    pub fn upsert_imported_mcp(
        &self,
        name: String,
        command: String,
        args: Vec<String>,
    ) -> ImportedMcpServer {
        let mut inner = self.lock_inner();
        if let Some(mcp) = inner.imported_mcps.iter_mut().find(|mcp| mcp.name == name) {
            mcp.transport = crate::model::McpTransport::Stdio;
            mcp.command = command;
            mcp.args = args;
            mcp.url = None;
            mcp.enabled = true;
            let mcp = mcp.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return mcp;
        }
        let mcp = ImportedMcpServer {
            name,
            transport: crate::model::McpTransport::Stdio,
            command,
            args,
            env: BTreeMap::new(),
            url: None,
            source_path: None,
            enabled: true,
        };
        inner.imported_mcps.push(mcp.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        mcp
    }

    /// 匯入或更新一個 HTTP 型 MCP（連常駐 streamable-http server，不 spawn 子行程），只需 name 與 url。
    pub fn upsert_imported_http_mcp(&self, name: String, url: String) -> ImportedMcpServer {
        let mut inner = self.lock_inner();
        if let Some(mcp) = inner.imported_mcps.iter_mut().find(|mcp| mcp.name == name) {
            mcp.transport = crate::model::McpTransport::Http;
            mcp.url = Some(url);
            mcp.command = String::new();
            mcp.args = Vec::new();
            mcp.env = BTreeMap::new();
            mcp.enabled = true;
            let mcp = mcp.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return mcp;
        }
        let mcp = ImportedMcpServer {
            name,
            transport: crate::model::McpTransport::Http,
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            url: Some(url),
            source_path: None,
            enabled: true,
        };
        inner.imported_mcps.push(mcp.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        mcp
    }

    pub fn create_schedule(&self, input: CreateSchedule) -> Result<ButlerSchedule, RegistryError> {
        let cron = input.cron.clone().filter(|expr| !expr.trim().is_empty());
        let now = now_ms();
        let next_run_at = initial_next_run_at(cron.as_deref(), input.interval_seconds, now)?;

        let mut inner = self.lock_inner();
        let owner_ok = inner
            .butlers
            .iter()
            .any(|butler| butler.id == input.butler_id)
            || is_platform_user_agent_id(&input.butler_id);
        if !owner_ok {
            return Err(RegistryError::ButlerNotFound);
        }
        let schedule = ButlerSchedule {
            id: self.next_id("sched"),
            butler_id: input.butler_id,
            title: input.title,
            instruction: input.instruction,
            interval_seconds: input.interval_seconds,
            cron,
            status: ScheduleStatus::Active,
            created_at: now,
            last_run_at: None,
            next_run_at: Some(next_run_at),
            archived_at: None,
            judgment_mode: ScheduleJudgmentMode::Off,
            deliver: input.deliver,
            enabled_toolsets: Vec::new(),
            last_delivery_error: None,
            last_delivery_error_at: None,
            kind: ScheduleKind::Butler,
            script: None,
            consecutive_failures: 0,
            last_run_output: None,
            last_run_status: None,
            review_verdict: None,
            review_notes: None,
        };
        inner.schedules.push(schedule.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Ok(schedule)
    }

    /// 建立一個程式型排程（`kind == Script`），owner 驗證與 `create_schedule` 相同。
    /// 一律以 `PendingReview` 狀態建立，審查放行轉 `Active` 後才會被執行；腳本本體不存在這裡。
    pub fn create_script_schedule(
        &self,
        input: CreateScriptSchedule,
    ) -> Result<ButlerSchedule, RegistryError> {
        let cron = input.cron.clone().filter(|expr| !expr.trim().is_empty());
        let now = now_ms();
        let next_run_at = initial_next_run_at(cron.as_deref(), input.interval_seconds, now)?;

        let mut inner = self.lock_inner();
        let owner_ok = inner
            .butlers
            .iter()
            .any(|butler| butler.id == input.butler_id)
            || is_platform_user_agent_id(&input.butler_id);
        if !owner_ok {
            return Err(RegistryError::ButlerNotFound);
        }
        let schedule = ButlerSchedule {
            id: self.next_id("sched"),
            butler_id: input.butler_id,
            title: input.title,
            instruction: input.instruction,
            interval_seconds: input.interval_seconds,
            cron,
            status: ScheduleStatus::PendingReview,
            created_at: now,
            last_run_at: None,
            next_run_at: Some(next_run_at),
            archived_at: None,
            judgment_mode: ScheduleJudgmentMode::Off,
            deliver: input.deliver,
            enabled_toolsets: Vec::new(),
            last_delivery_error: None,
            last_delivery_error_at: None,
            kind: ScheduleKind::Script,
            script: Some(ScheduleScript {
                runtime: input.runtime,
                timeout_seconds: input.timeout_seconds,
            }),
            consecutive_failures: 0,
            last_run_output: None,
            last_run_status: None,
            review_verdict: None,
            review_notes: None,
        };
        inner.schedules.push(schedule.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Ok(schedule)
    }

    /// 記錄一次程式型排程的執行結果並持久化：寫入 `last_run_status` / `last_run_output` /
    /// `last_run_at`，並維護連續失敗計數（成功歸零、失敗遞增）。回傳更新後的排程，找不到回 `None`。
    /// 不推進 `next_run_at`（由 `advance_script_schedule` 負責）。
    pub fn record_script_run_result(
        &self,
        schedule_id: &str,
        status: &str,
        output: Option<String>,
        failed: bool,
    ) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let now = now_ms();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        schedule.last_run_at = Some(now);
        schedule.last_run_status = Some(status.to_string());
        schedule.last_run_output = output;
        if failed {
            schedule.consecutive_failures = schedule.consecutive_failures.saturating_add(1);
        } else {
            schedule.consecutive_failures = 0;
        }
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 把程式型排程的下次觸發時間往後推（cron 優先於 interval，一次性排程歸檔）。
    /// 不建 task、不動 last_run；找不到排程回 `None`。
    pub fn advance_script_schedule(&self, schedule_id: &str) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let now = now_ms();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        apply_next_run(schedule, now);
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 暫停一個程式型排程（設 `Paused`）；回傳更新後的排程，找不到回 `None`。
    pub fn pause_script_schedule(&self, schedule_id: &str) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        schedule.status = ScheduleStatus::Paused;
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 記錄審查裁決並轉換狀態：`approve` 把 `PendingReview` 轉 `Active`，`reject` 轉 `Archived`。
    /// 一律寫入 `review_verdict` / `review_notes` 並持久化；非 `PendingReview` 的排程只更新裁決欄位、不改狀態。
    /// 找不到排程回 `None`。
    pub fn set_script_review(
        &self,
        schedule_id: &str,
        verdict: &str,
        notes: Option<String>,
    ) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let now = now_ms();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        schedule.review_verdict = Some(verdict.to_string());
        schedule.review_notes = notes;
        if schedule.status == ScheduleStatus::PendingReview {
            match verdict {
                "approve" => {
                    schedule.status = ScheduleStatus::Active;
                    schedule.next_run_at = Some(now);
                }
                "reject" => {
                    schedule.status = ScheduleStatus::Archived;
                    schedule.archived_at = Some(now);
                }
                _ => {}
            }
        }
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 列出到期且應執行的程式型排程：`kind == Script`、`status == Active` 且已到期。
    pub fn list_due_script_schedules(&self) -> Vec<ButlerSchedule> {
        let inner = self.lock_inner();
        let now = now_ms();
        inner
            .schedules
            .iter()
            .filter(|schedule| {
                schedule.kind == ScheduleKind::Script
                    && schedule.status == ScheduleStatus::Active
                    && schedule.next_run_at.unwrap_or(schedule.created_at) <= now
            })
            .cloned()
            .collect()
    }

    /// 在目錄裡種一筆記錄：新名稱直接插入；名稱已存在則升版（`version = 舊版 + 1`）並取代，使同名工具只留一筆。
    #[cfg(test)]
    pub fn publish_tool(&self, mut record: CatalogRecord) -> CatalogRecord {
        let mut inner = self.lock_inner();
        if let Some(existing) = inner
            .tool_catalog
            .iter()
            .find(|tool| tool.tool_name == record.tool_name)
        {
            record.version = existing.version.saturating_add(1);
        }
        inner
            .tool_catalog
            .retain(|tool| tool.tool_name != record.tool_name);
        inner.tool_catalog.push(record.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        record
    }

    /// 列出所有目錄工具。
    pub fn list_catalog_tools(&self) -> Vec<CatalogRecord> {
        let inner = self.lock_inner();
        inner.tool_catalog.clone()
    }

    pub fn set_schedule_status(
        &self,
        schedule_id: &str,
        status: ScheduleStatus,
    ) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        schedule.status = status;
        if schedule.status == ScheduleStatus::Archived {
            schedule.archived_at = Some(now_ms());
        }
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 設定或清除（`None`）某排程的投遞目標；找不到排程回 `None`。
    pub fn set_schedule_deliver(
        &self,
        schedule_id: &str,
        deliver: Option<DeliverTarget>,
    ) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        schedule.deliver = deliver;
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 一次套用整組排程變更：
    /// - `timing`：整組取代舊頻率並重算 `next_run_at`。
    /// - `timeout_seconds`：寫進程式型排程的腳本設定。
    /// - `status`：效果同 `set_schedule_status`（封存時記下 `archived_at`）。
    ///
    /// 回 `Ok(None)` 表示找不到排程；頻率無效回 `Err(RegistryError::InvalidCron)`，排程維持原樣。
    pub fn update_schedule(
        &self,
        schedule_id: &str,
        update: ScheduleUpdate,
    ) -> Result<Option<ButlerSchedule>, RegistryError> {
        let next_run_at = match &update.timing {
            Some(timing) => Some(next_run_for_timing(timing)?),
            None => None,
        };
        let mut inner = self.lock_inner();
        let Some(schedule) = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)
        else {
            return Ok(None);
        };
        if let Some(title) = update.title {
            schedule.title = title;
        }
        if let Some(timing) = update.timing {
            match timing {
                ScheduleTiming::Cron(expr) => {
                    schedule.cron = Some(expr);
                    schedule.interval_seconds = None;
                }
                ScheduleTiming::Interval(seconds) => {
                    schedule.cron = None;
                    schedule.interval_seconds = Some(seconds);
                }
            }
            schedule.next_run_at = next_run_at;
        }
        if let Some(timeout) = update.timeout_seconds {
            match schedule.script.as_mut() {
                Some(script) => script.timeout_seconds = Some(timeout),
                None => {
                    schedule.script = Some(ScheduleScript {
                        runtime: ScriptRuntime::default(),
                        timeout_seconds: Some(timeout),
                    });
                }
            }
        }
        if let Some(deliver) = update.deliver {
            schedule.deliver = Some(deliver);
        }
        if let Some(status) = update.status {
            schedule.status = status;
            if schedule.status == ScheduleStatus::Archived {
                schedule.archived_at = Some(now_ms());
            }
        }
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Ok(Some(schedule))
    }

    /// 記錄某排程一次投遞的結果：`Some(err)` 寫入錯誤原文與時間戳，`None` 清空兩欄。
    /// 只更新排程紀錄、不影響 task 狀態；找不到排程回 `None`。
    pub fn set_schedule_delivery_result(
        &self,
        schedule_id: &str,
        error: Option<String>,
    ) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let schedule = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)?;
        match error {
            Some(err) => {
                schedule.last_delivery_error = Some(err);
                schedule.last_delivery_error_at = Some(now_ms() as u64);
            }
            None => {
                schedule.last_delivery_error = None;
                schedule.last_delivery_error_at = None;
            }
        }
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 依 id 取單一排程（不過濾 Archived）。
    pub fn find_schedule(&self, schedule_id: &str) -> Option<ButlerSchedule> {
        let inner = self.lock_inner();
        inner
            .schedules
            .iter()
            .find(|schedule| schedule.id == schedule_id)
            .cloned()
    }

    /// 所有待審（`PendingReview`）的程式型排程。
    pub fn list_pending_review_schedules(&self) -> Vec<ButlerSchedule> {
        let inner = self.lock_inner();
        inner
            .schedules
            .iter()
            .filter(|schedule| schedule.status == ScheduleStatus::PendingReview)
            .cloned()
            .collect()
    }

    pub fn upsert_discord_route(&self, input: UpsertDiscordRoute) -> DiscordRoute {
        let mut inner = self.lock_inner();
        if let Some(route) = inner
            .discord_routes
            .iter_mut()
            .find(|route| route.channel_id == input.channel_id)
        {
            route.kind = input.kind;
            route.butler_id = input.butler_id;
            route.user_id = input.user_id;
            if input.channel_name.is_some() {
                route.channel_name = input.channel_name;
            }
            route.dead_since_ms = None;
            let route = route.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return route;
        }
        let route = DiscordRoute {
            id: self.next_id("ddroute"),
            channel_id: input.channel_id,
            kind: input.kind,
            butler_id: input.butler_id,
            user_id: input.user_id,
            created_at: now_ms(),
            pinned_message_id: None,
            last_seen_ms: None,
            dead_since_ms: None,
            channel_name: input.channel_name,
            intake: false,
        };
        inner.discord_routes.push(route.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        route
    }

    /// 把某頻道的路由標成使用者入口頻道。找不到路由或已標記回 `false`。
    pub fn mark_discord_route_intake(&self, channel_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let Some(route) = inner
            .discord_routes
            .iter_mut()
            .find(|route| route.channel_id == channel_id)
        else {
            return false;
        };
        if route.intake {
            return false;
        }
        route.intake = true;
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        true
    }

    /// 記下這條路由的頻道剛收到入站訊息（更新 `last_seen_ms`），同時清掉 `dead_since_ms`。
    /// 找不到該頻道的路由時回 `false`，不做任何事。
    pub fn touch_discord_route_seen(&self, channel_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let Some(route) = inner
            .discord_routes
            .iter_mut()
            .find(|route| route.channel_id == channel_id)
        else {
            return false;
        };
        route.last_seen_ms = Some(now_ms());
        route.dead_since_ms = None;
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        true
    }

    /// 把某條路由標記為頻道已不存在（只用於永久性錯誤）。冪等：已標記過回 `false`，保留最早的標記時間。
    pub fn mark_discord_route_dead(&self, channel_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let Some(route) = inner
            .discord_routes
            .iter_mut()
            .find(|route| route.channel_id == channel_id)
        else {
            return false;
        };
        if route.dead_since_ms.is_some() {
            return false;
        }
        route.dead_since_ms = Some(now_ms());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        true
    }

    /// 移除某 channel 的 Discord 路由；回傳是否真的移除了一條。
    pub fn remove_discord_route(&self, channel_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let before = inner.discord_routes.len();
        inner
            .discord_routes
            .retain(|route| route.channel_id != channel_id);
        let removed = inner.discord_routes.len() != before;
        if removed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        removed
    }

    pub fn find_discord_route(&self, channel_id: &str) -> Option<DiscordRoute> {
        let inner = self.lock_inner();
        inner
            .discord_routes
            .iter()
            .find(|route| route.channel_id == channel_id)
            .cloned()
    }

    /// 測試用：填一個虛構的伺服器 ID，讓 Discord 管家被建立。
    #[cfg(test)]
    pub fn configure_discord_for_test(&self) {
        self.update_discord_settings(UpdateDiscordSettings {
            token_set: None,
            guild_id: Some(String::from("1500000000000000001")),
            channel_id: None,
        });
    }

    pub fn update_discord_settings(&self, input: UpdateDiscordSettings) -> DiscordSettings {
        let mut inner = self.lock_inner();
        if let Some(token_set) = input.token_set {
            inner.discord_settings.token_set = token_set;
        }
        if input.guild_id.is_some() {
            inner.discord_settings.guild_id = input.guild_id;
        }
        if input.channel_id.is_some() {
            inner.discord_settings.channel_id = input.channel_id;
        }
        ensure_dd_butler(&mut inner);
        let settings = inner.discord_settings.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        settings
    }

    pub fn discord_settings(&self) -> DiscordSettings {
        let inner = self.lock_inner();
        inner.discord_settings.clone()
    }

    pub fn set_task_status(&self, task_id: &str, status: TaskStatus) -> Option<Task> {
        let mut inner = self.lock_inner();
        let task = inner.tasks.iter_mut().find(|task| task.id == task_id)?;
        apply_task_status(task, status);
        let linked_completed_session_id =
            if task.status == TaskStatus::Archived && task.completed_at.is_some() {
                task.session_id.clone()
            } else {
                None
            };
        let task = task.clone();
        if let Some(session_id) = linked_completed_session_id {
            complete_non_butler_session_locked(&mut inner, &session_id);
        }
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(task)
    }

    pub fn mark_task_waiting(&self, task_id: &str) -> Option<Task> {
        self.set_task_status(task_id, TaskStatus::Waiting)
    }

    pub fn mark_task_blocked(&self, task_id: &str) -> Option<Task> {
        self.set_task_status(task_id, TaskStatus::Blocked)
    }

    pub fn mark_task_review(&self, task_id: &str) -> Option<Task> {
        self.set_task_status(task_id, TaskStatus::Review)
    }

    pub fn mark_task_failed(&self, task_id: &str) -> Option<Task> {
        self.set_task_status(task_id, TaskStatus::Failed)
    }

    pub fn mark_task_pending(&self, task_id: &str) -> Option<Task> {
        self.set_task_status(task_id, TaskStatus::Pending)
    }

    /// 把新累積的工具證據 append 進 task 的 `tool_evidence` 並即時寫回 registry；
    /// 超過 `MAX_TASK_EVIDENCE` 時丟棄最舊的。找不到 task 回 `None`；`new_evidence` 為空時不改動、直接回傳現有 task。
    #[cfg(test)]
    pub fn append_task_evidence(&self, task_id: &str, new_evidence: Vec<String>) -> Option<Task> {
        let mut inner = self.lock_inner();
        let task = inner.tasks.iter_mut().find(|task| task.id == task_id)?;
        if new_evidence.is_empty() {
            return Some(task.clone());
        }
        task.tool_evidence.extend(new_evidence);
        let overflow = task.tool_evidence.len().saturating_sub(MAX_TASK_EVIDENCE);
        if overflow > 0 {
            task.tool_evidence.drain(0..overflow);
        }
        task.updated_at = now_ms();
        let task = task.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(task)
    }

    pub fn complete_task(&self, task_id: &str, summary: Option<String>) -> Option<Task> {
        let mut inner = self.lock_inner();
        let task = inner.tasks.iter_mut().find(|task| task.id == task_id)?;
        if let Some(summary) = summary.filter(|value| !value.trim().is_empty()) {
            task.summary = Some(summary);
        }
        if crate::verify_gate::safe_verification_verdict(&task.tool_evidence)
            == crate::verify_gate::VerificationVerdict::EditedUnverified
        {
            let existing = task.summary.clone().unwrap_or_default();
            task.summary = Some(format!(
                "⚠️ 未偵測到驗證動作（有改動但沒有跑測試/建置/讀回檢查）\n{existing}"
            ));
        }
        let archive_linked_session = task.requested_by.as_deref() == Some("backend-restart");
        apply_task_status(task, TaskStatus::Done);
        let linked_session_id = task.session_id.clone();
        let task = task.clone();
        if let Some(session_id) = linked_session_id {
            if archive_linked_session {
                complete_session_by_id_locked(&mut inner, &session_id);
            } else {
                complete_non_butler_session_locked(&mut inner, &session_id);
            }
        }
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(task)
    }

    pub fn archive_session(&self, session_id: &str) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        session.status = SessionStatus::Archived;
        session.archived_at = Some(now_ms());
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    /// Archive one session and create a source-bound sibling without carrying a provider thread id.
    /// The mutation happens under one registry lock.
    pub fn create_failover_sibling_session(
        &self,
        current_session_id: &str,
        provider: Provider,
        source_id: String,
    ) -> Result<Session, String> {
        let mut inner = self.lock_inner();
        validate_session_source(&inner, &provider, &source_id)?;
        let current_index = inner
            .sessions
            .iter()
            .position(|session| session.id == current_session_id)
            .ok_or_else(|| format!("找不到 session：{current_session_id}"))?;
        if inner.sessions[current_index].status == SessionStatus::Archived {
            return Err(String::from("不能從已封存的 session 建立 failover sibling"));
        }
        let now = now_ms();
        let current = {
            let current = &mut inner.sessions[current_index];
            current.status = SessionStatus::Archived;
            current.completed_at = Some(now);
            current.archived_at = Some(now);
            current.clone()
        };
        let sibling =
            failover_sibling_from(current, self.next_id("sess"), provider, source_id, now);
        inner
            .session_predecessors
            .insert(sibling.id.clone(), current_session_id.to_string());
        inner.sessions.push(sibling.clone());
        let snapshot = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        self.write_snapshot(snapshot)
            .map_err(|err| format!("無法儲存 failover session：{err}"))?;
        Ok(sibling)
    }

    /// Bind a pre-source-id session. A row with no provider thread can be updated in place; a row
    /// that could resume an old account conversation is archived and replaced instead.
    pub fn bind_legacy_session_source(
        &self,
        session_id: &str,
        provider: Provider,
        source_id: String,
    ) -> Result<Session, String> {
        let mut inner = self.lock_inner();
        validate_session_source(&inner, &provider, &source_id)?;
        let current_index = inner
            .sessions
            .iter()
            .position(|session| session.id == session_id)
            .ok_or_else(|| format!("找不到 session：{session_id}"))?;
        let existing = inner.sessions[current_index].clone();
        if existing.source_id.is_some() {
            if existing.source_id.as_deref() == Some(source_id.as_str())
                && existing.provider == provider
            {
                return Ok(existing);
            }
            return Err(String::from("session 已綁定其他 CLI 帳號來源"));
        }
        let now = now_ms();
        let result = if existing.provider_session_id.is_none() {
            let session = &mut inner.sessions[current_index];
            session.provider = provider;
            session.source_id = Some(source_id);
            session.clone()
        } else {
            {
                let session = &mut inner.sessions[current_index];
                session.status = SessionStatus::Archived;
                session.completed_at = Some(now);
                session.archived_at = Some(now);
            }
            let sibling =
                failover_sibling_from(existing, self.next_id("sess"), provider, source_id, now);
            inner
                .session_predecessors
                .insert(sibling.id.clone(), session_id.to_string());
            inner.sessions.push(sibling.clone());
            sibling
        };
        let snapshot = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        self.write_snapshot(snapshot)
            .map_err(|err| format!("無法儲存 legacy session 綁定：{err}"))?;
        Ok(result)
    }

    pub fn archive_session_with_title(&self, session_id: &str, title: String) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        let title = title.trim();
        if !title.is_empty() {
            session.name = title.to_string();
        }
        complete_session_record(session);
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn rename_session(&self, session_id: &str, title: String) -> Option<Session> {
        let title = clean_session_alias(&title);
        if title.is_empty() {
            return self.find_session(session_id);
        }
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        session.name = title;
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn auto_alias_session_from_text(&self, session_id: &str, text: &str) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        if session.kind == SessionKind::Butler || !session_name_is_auto(&session.name) {
            return Some(session.clone());
        }
        let alias = clean_session_alias(text);
        if alias.is_empty() {
            return Some(session.clone());
        }
        session.name = alias;
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn complete_session(&self, session_id: &str) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        complete_session_record(session);
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn ensure_active_butler_session(&self) -> Session {
        let mut inner = self.lock_inner();
        let mut changed = ensure_core_butlers(&mut inner) > 0;
        changed |= ensure_active_butler_session_record(&mut inner);
        let session = if let Some(session) = inner
            .sessions
            .iter()
            .find(|session| {
                session.kind == SessionKind::Butler
                    && session.status == SessionStatus::Active
                    && session.subsystem.is_none()
                    && (session.root_agent_id.as_deref() == Some(SYSTEM_BUTLER_ID)
                        || session.root_agent_id.is_none())
            })
            .cloned()
        {
            session
        } else {
            let now = now_ms();
            let root_agent_id = inner
                .butlers
                .first()
                .map(|butler| butler.id.clone())
                .unwrap_or_else(|| String::from("butler_default"));
            let session = Session {
                id: self.next_id("sess"),
                name: String::from("Butler session"),
                provider: Provider::Claude,
                source_id: None,
                kind: SessionKind::Butler,
                root_agent_id: Some(root_agent_id),
                parent_session_id: None,
                subsystem: None,
                display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
                cwd: String::from("."),
                created_at: now,
                status: SessionStatus::Active,
                provider_session_id: None,
                discord_category_id: None,
                completed_at: None,
                archived_at: None,
            };
            inner.sessions.push(session.clone());
            changed = true;
            session
        };
        if changed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        session
    }

    /// Ensure every registered butler has an active session record.
    /// This creates records only; it does not spawn CLI or adapter processes.
    pub fn ensure_butler_sessions(&self) -> usize {
        let mut inner = self.lock_inner();
        let mut changed = ensure_core_butlers(&mut inner) > 0;
        let created = ensure_butler_session_records(&mut inner);
        changed |= ensure_session_metadata(&mut inner);
        let subsystem_created = ensure_system_subsystem_session_records(&mut inner);
        if changed || created > 0 || subsystem_created > 0 {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        created + subsystem_created
    }

    pub fn reset_butler_session(
        &self,
        butler_id: String,
        name: String,
        provider: Provider,
        cwd: String,
    ) -> Session {
        let mut inner = self.lock_inner();
        let now = now_ms();
        for session in inner.sessions.iter_mut().filter(|session| {
            session.status == SessionStatus::Active
                && (session.root_agent_id.as_deref() == Some(butler_id.as_str())
                    || (butler_id == "butler_default"
                        && session.kind == SessionKind::Butler
                        && session.root_agent_id.is_none()))
                && (butler_id != SYSTEM_BUTLER_ID || session.subsystem.is_none())
        }) {
            session.status = SessionStatus::Archived;
            session.completed_at = Some(now);
            session.archived_at = Some(now);
        }
        let mut session = {
            Session {
                id: self.next_id("sess"),
                name,
                provider,
                source_id: None,
                kind: SessionKind::Butler,
                root_agent_id: Some(butler_id),
                parent_session_id: None,
                subsystem: None,
                display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
                cwd,
                created_at: now,
                status: SessionStatus::Active,
                provider_session_id: None,
                discord_category_id: None,
                completed_at: None,
                archived_at: None,
            }
        };
        system_subsystems::apply_metadata(&mut session);
        if session.subsystem.is_some() {
            session.parent_session_id = active_system_session_id(&inner);
        }
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        session
    }

    /// 還原一個被封存的 session：status 設為 Active，清掉 archived_at 與 completed_at。
    /// `provider` 給定則改為該 provider；`clear_resume` 為真則清掉 providerSessionId。回還原後的 session。
    pub fn restore_session(
        &self,
        session_id: &str,
        provider: Option<Provider>,
        clear_resume: bool,
    ) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        session.status = SessionStatus::Active;
        session.archived_at = None;
        session.completed_at = None;
        if let Some(provider) = provider {
            session.provider = provider;
        }
        if clear_resume {
            session.provider_session_id = None;
        }
        let restored = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(restored)
    }

    pub fn ensure_butler_session(&self, butler_id: &str) -> Option<Session> {
        let mut inner = self.lock_inner();
        let butler = inner
            .butlers
            .iter()
            .find(|butler| butler.id == butler_id)
            .cloned()?;
        if system_subsystems::by_internal_butler_id(&butler.id).is_some() {
            ensure_active_butler_session_record(&mut inner);
            ensure_session_metadata(&mut inner);
        }
        if let Some(session) = inner
            .sessions
            .iter()
            .find(|session| {
                session.root_agent_id.as_deref() == Some(butler.id.as_str())
                    && session.status != SessionStatus::Archived
                    && (butler.id != SYSTEM_BUTLER_ID || session.subsystem.is_none())
            })
            .cloned()
        {
            return Some(session);
        }
        if butler.id == "butler_default" {
            if let Some(session) = inner.sessions.iter_mut().find(|session| {
                session.kind == SessionKind::Butler
                    && session.status != SessionStatus::Archived
                    && session.root_agent_id.is_none()
            }) {
                session.root_agent_id = Some(butler.id.clone());
                let session = session.clone();
                let __snap = self.snapshot_locked(&inner).ok().flatten();
                drop(inner);
                let _ = self.write_snapshot(__snap);
                return Some(session);
            }
        }
        let now = now_ms();
        let mut session = match butler.kind {
            ButlerKind::Legacy => return None,
            _ => Session {
                id: self.next_id("sess"),
                name: format!("{} session", butler.nick),
                provider: butler.provider.clone(),
                source_id: None,
                kind: SessionKind::Butler,
                root_agent_id: Some(butler.id.clone()),
                parent_session_id: None,
                subsystem: None,
                display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
                cwd: butler
                    .data_dir
                    .clone()
                    .filter(|value| !value.trim().is_empty())
                    .unwrap_or_else(|| String::from(".")),
                created_at: now,
                status: SessionStatus::Active,
                provider_session_id: None,
                discord_category_id: None,
                completed_at: None,
                archived_at: None,
            },
        };
        system_subsystems::apply_metadata(&mut session);
        if session.subsystem.is_some() {
            session.parent_session_id = active_system_session_id(&inner);
        }
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn ensure_system_subsystem_session(&self, subsystem_id: &str) -> Option<Session> {
        let subsystem = system_subsystems::by_id(subsystem_id)?;
        if subsystem.internal_butler_id.is_some() {
            return self.ensure_butler_session(subsystem.session_root_agent_id);
        }
        let mut inner = self.lock_inner();
        if let Some(session) = inner
            .sessions
            .iter()
            .find(|session| {
                session.subsystem.as_deref() == Some(subsystem.id)
                    && session.status != SessionStatus::Archived
            })
            .cloned()
        {
            return Some(session);
        }
        let mut session = system_subsystems::new_subsystem_session(
            self.next_id("sess"),
            &subsystem,
            Provider::Claude,
            now_ms(),
            String::from("."),
        );
        session.parent_session_id = active_system_session_id(&inner);
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn reset_system_subsystem_session(&self, subsystem_id: &str) -> Option<Session> {
        let subsystem = system_subsystems::by_id(subsystem_id)?;
        if subsystem.internal_butler_id.is_some() {
            return Some(self.reset_butler_session(
                String::from(subsystem.session_root_agent_id),
                format!("{} subsystem session", subsystem.label),
                Provider::Claude,
                String::from("."),
            ));
        }
        let mut inner = self.lock_inner();
        let now = now_ms();
        for session in inner.sessions.iter_mut().filter(|session| {
            session.status == SessionStatus::Active
                && session.subsystem.as_deref() == Some(subsystem.id)
        }) {
            session.status = SessionStatus::Archived;
            session.completed_at = Some(now);
            session.archived_at = Some(now);
        }
        let mut session = system_subsystems::new_subsystem_session(
            self.next_id("sess"),
            &subsystem,
            Provider::Claude,
            now,
            String::from("."),
        );
        session.parent_session_id = active_system_session_id(&inner);
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn update_session_provider_session_id(
        &self,
        session_id: &str,
        provider_session_id: String,
    ) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        session.provider_session_id = Some(provider_session_id);
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    pub fn clear_session_provider_session_id(&self, session_id: &str) -> Option<Session> {
        let mut inner = self.lock_inner();
        let session = inner
            .sessions
            .iter_mut()
            .find(|session| session.id == session_id)?;
        session.provider_session_id = None;
        let session = session.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(session)
    }

    /// 清掉所有 `discord_user_*` session 的 `providerSessionId`，回傳清掉的數量。
    pub fn clear_discord_user_provider_sessions(&self) -> usize {
        let mut inner = self.lock_inner();
        let mut cleared = 0usize;
        for session in inner.sessions.iter_mut() {
            let is_discord_user = session
                .root_agent_id
                .as_deref()
                .map(|id| id.starts_with("discord_user_"))
                .unwrap_or(false);
            if is_discord_user && session.provider_session_id.is_some() {
                session.provider_session_id = None;
                cleared += 1;
            }
        }
        if cleared > 0 {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        cleared
    }

    /// 確保某 Discord 使用者有一個穩定、可重用的專屬 session：
    /// `root_agent_id` 固定為 `discord_user_<id>`，session 名稱用暱稱（空則用 user id），暱稱有變會更新。
    pub fn ensure_user_session(
        &self,
        user_id: &str,
        nickname: &str,
        provider: Provider,
    ) -> Session {
        let root_agent_id = discord_user_agent_id(user_id);
        let nick = nickname.trim();
        let desired_name = if nick.is_empty() {
            format!("Discord 使用者 {user_id}")
        } else {
            nick.to_string()
        };
        let mut inner = self.lock_inner();
        if let Some(idx) = inner.sessions.iter().position(|session| {
            session.root_agent_id.as_deref() == Some(root_agent_id.as_str())
                && session.status != SessionStatus::Archived
        }) {
            if inner.sessions[idx].name != desired_name {
                inner.sessions[idx].name = desired_name.clone();
            }
            let session = inner.sessions[idx].clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return session;
        }
        let session = Session {
            id: self.next_id("sess"),
            name: desired_name,
            provider,
            source_id: None,
            kind: SessionKind::Butler,
            root_agent_id: Some(root_agent_id),
            parent_session_id: None,
            subsystem: None,
            display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
            cwd: String::from("."),
            created_at: now_ms(),
            status: SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        session
    }

    /// 確保某 Telegram 使用者有一個穩定、可重用的 session：`root_agent_id` 為 `telegram_user_<id>`，
    /// 名稱用顯示名，顯示名有變會更新。
    pub fn ensure_telegram_user_session(
        &self,
        user_id: &str,
        nickname: &str,
        provider: Provider,
    ) -> Session {
        let root_agent_id = telegram_user_agent_id(user_id);
        let nick = nickname.trim();
        let desired_name = if nick.is_empty() {
            format!("Telegram 使用者 {user_id}")
        } else {
            nick.to_string()
        };
        let mut inner = self.lock_inner();
        if let Some(idx) = inner.sessions.iter().position(|session| {
            session.root_agent_id.as_deref() == Some(root_agent_id.as_str())
                && session.status != SessionStatus::Archived
        }) {
            if inner.sessions[idx].name != desired_name {
                inner.sessions[idx].name = desired_name.clone();
            }
            let session = inner.sessions[idx].clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return session;
        }
        let session = Session {
            id: self.next_id("sess"),
            name: desired_name,
            provider,
            source_id: None,
            kind: SessionKind::Butler,
            root_agent_id: Some(root_agent_id),
            parent_session_id: None,
            subsystem: None,
            display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
            cwd: String::from("."),
            created_at: now_ms(),
            status: SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        session
    }

    /// 確保某網頁成員有一個穩定、可重用的 session：`root_agent_id` 為 `web_user_<member_id>`，
    /// 名稱用成員暱稱，暱稱有變會更新。
    pub fn ensure_web_user_session(
        &self,
        member_id: &str,
        display_name: &str,
        provider: Provider,
    ) -> Session {
        let root_agent_id = crate::web_pairing::web_user_agent_id(member_id);
        let nick = display_name.trim();
        let desired_name = if nick.is_empty() {
            format!("網頁成員 {member_id}")
        } else {
            nick.to_string()
        };
        let mut inner = self.lock_inner();
        if let Some(idx) = inner.sessions.iter().position(|session| {
            session.root_agent_id.as_deref() == Some(root_agent_id.as_str())
                && session.status != SessionStatus::Archived
        }) {
            if inner.sessions[idx].name != desired_name {
                inner.sessions[idx].name = desired_name.clone();
            }
            let session = inner.sessions[idx].clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return session;
        }
        let session = Session {
            id: self.next_id("sess"),
            name: desired_name,
            provider,
            source_id: None,
            kind: SessionKind::Butler,
            root_agent_id: Some(root_agent_id),
            parent_session_id: None,
            subsystem: None,
            display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
            cwd: String::from("."),
            created_at: now_ms(),
            status: SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        inner.sessions.push(session.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        session
    }

    /// 列出目前到期的 Active 排程（唯讀，不改任何狀態）。
    pub fn list_due_schedules(&self) -> Vec<ButlerSchedule> {
        let inner = self.lock_inner();
        let now = now_ms();
        inner
            .schedules
            .iter()
            .filter(|schedule| {
                schedule.status == ScheduleStatus::Active
                    && schedule.next_run_at.unwrap_or(schedule.created_at) <= now
            })
            .cloned()
            .collect()
    }

    /// 消耗一次點火：不建 task，把 last_run_at 設為 now，並按 interval / cron 重算 next_run_at。
    /// 找不到排程或排程非 Active 時回 `None`。
    pub fn mark_schedule_fired(&self, schedule_id: &str) -> Option<ButlerSchedule> {
        let mut inner = self.lock_inner();
        let now = now_ms();
        let index = inner
            .schedules
            .iter()
            .position(|schedule| schedule.id == schedule_id)?;
        let schedule = inner.schedules.get_mut(index)?;
        if schedule.status != ScheduleStatus::Active {
            return None;
        }
        schedule.last_run_at = Some(now);
        apply_next_run(schedule, now);
        let schedule = schedule.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(schedule)
    }

    /// 把某支排程的 `next_run_at` 壓到過去使其立即到期；回傳是否找到該排程。
    #[cfg(test)]
    pub(crate) fn force_schedule_due(&self, schedule_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let now = now_ms();
        let Some(schedule) = inner
            .schedules
            .iter_mut()
            .find(|schedule| schedule.id == schedule_id)
        else {
            return false;
        };
        schedule.next_run_at = Some(now.saturating_sub(1000));
        true
    }

    pub fn maintenance(&self) -> MaintenanceReport {
        let mut inner = self.lock_inner();
        let mut report = MaintenanceReport::default();

        let core_changed = ensure_core_butlers(&mut inner);
        if core_changed > 0 {
            report.core_butlers_added = core_changed;
            report.repaired_butlers += core_changed;
            report.default_butler_added = true;
            report.mark_changed();
        }

        if ensure_dd_discord_default_route(&mut inner, self.next_id("ddroute")) {
            report.repaired_discord_routes += 1;
            report.mark_changed();
        }

        if ensure_active_butler_session_record(&mut inner) {
            report.active_butler_session_created = true;
            report.mark_changed();
        }

        for task in &mut inner.tasks {
            let before_status = task.status.clone();
            let before_completed_at = task.completed_at;
            let before_archived_at = task.archived_at;
            match task.status {
                TaskStatus::Done => apply_task_status(task, TaskStatus::Done),
                TaskStatus::Archived if task.archived_at.is_none() => {
                    task.archived_at = Some(now_ms());
                    task.updated_at = now_ms();
                }
                _ => {}
            }
            if before_status != task.status
                || before_completed_at != task.completed_at
                || before_archived_at != task.archived_at
            {
                report.repaired_tasks += 1;
                report.mark_changed();
            }
        }

        for session in &mut inner.sessions {
            if session.status == SessionStatus::Archived && session.archived_at.is_none() {
                session.archived_at = Some(now_ms());
                report.repaired_sessions += 1;
                report.mark_changed();
            }
        }

        if report.changed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        report
    }

    pub fn list_sessions_json(&self, include_archived: bool) -> String {
        let inner = self.lock_inner();
        let sessions = inner
            .sessions
            .iter()
            .filter(|session| include_archived || session.status != SessionStatus::Archived)
            .map(|session| {
                let mut value = serde_json::to_value(session).unwrap_or_default();
                if let Some(previous) = failover_predecessor(&inner, session) {
                    value["failoverPredecessorId"] = serde_json::Value::String(previous.id.clone());
                }
                value
            })
            .collect::<Vec<_>>();
        to_json(&sessions)
    }

    pub fn failover_predecessor(&self, session: &Session) -> Option<Session> {
        failover_predecessor(&self.lock_inner(), session).cloned()
    }

    pub fn list_sessions(&self, include_archived: bool) -> Vec<Session> {
        let inner = self.lock_inner();
        inner
            .sessions
            .iter()
            .filter(|session| include_archived || session.status != SessionStatus::Archived)
            .cloned()
            .collect()
    }

    pub fn list_tasks_json(&self, include_archived: bool) -> String {
        let inner = self.lock_inner();
        let tasks = inner
            .tasks
            .iter()
            .filter(|task| include_archived || task.status != TaskStatus::Archived)
            .cloned()
            .collect::<Vec<_>>();
        to_json(&tasks)
    }

    pub fn list_butlers_json(&self) -> String {
        let inner = self.lock_inner();
        to_json(&inner.butlers)
    }

    /// 取得所有任務紀錄（含已封存）。
    pub fn list_tasks(&self) -> Vec<Task> {
        let inner = self.lock_inner();
        inner.tasks.clone()
    }

    pub fn list_butlers(&self) -> Vec<Butler> {
        let inner = self.lock_inner();
        inner.butlers.clone()
    }

    pub fn list_skills_json(&self) -> String {
        let inner = self.lock_inner();
        to_json(&inner.imported_skills)
    }

    pub fn list_mcps_json(&self) -> String {
        let inner = self.lock_inner();
        to_json(&inner.imported_mcps)
    }

    /// 全域啟用技能（不分共用與個人，不套用可見性過濾）。
    #[cfg(test)]
    pub fn enabled_imported_skills(&self) -> Vec<ImportedSkill> {
        let inner = self.lock_inner();
        inner
            .imported_skills
            .iter()
            .filter(|skill| skill.enabled && !skill.quarantined)
            .cloned()
            .collect()
    }

    /// 取得某個 agent 看得到的全域啟用技能：共用技能加上它自己的個人技能。
    /// `viewer_agent_id` 為 `None` 時只取共用技能；別人的個人技能一律排除。
    pub fn enabled_imported_skills_for_agent(
        &self,
        viewer_agent_id: Option<&str>,
    ) -> Vec<ImportedSkill> {
        let inner = self.lock_inner();
        inner
            .imported_skills
            .iter()
            .filter(|skill| {
                skill.enabled && !skill.quarantined && skill_visible_to(skill, viewer_agent_id)
            })
            .cloned()
            .collect()
    }

    /// 取得某個 agent 看得到的所有技能紀錄（含停用與封存，排除隔離）；
    /// 可見性規則同 `enabled_imported_skills_for_agent`。
    pub fn list_imported_skills_for_agent(
        &self,
        viewer_agent_id: Option<&str>,
    ) -> Vec<ImportedSkill> {
        let inner = self.lock_inner();
        inner
            .imported_skills
            .iter()
            .filter(|skill| !skill.quarantined && skill_visible_to(skill, viewer_agent_id))
            .cloned()
            .collect()
    }

    /// 取得某位管家實際生效的 imported skills。
    /// - `use_global_tools == true`：全域啟用技能中的共用技能與該管家自己的個人技能。
    /// - `use_global_tools == false`：從所有未被隔離的技能中，篩出名稱在 `butler.skills` 白名單內
    ///   或屬於該管家自己的個人技能者；未知名稱忽略，可見性優先於白名單。
    pub fn enabled_imported_skills_for_butler(&self, butler: &Butler) -> Vec<ImportedSkill> {
        let me = butler.id.as_str();
        if butler.use_global_tools {
            return self.enabled_imported_skills_for_agent(Some(me));
        }
        let allow: std::collections::HashSet<&str> =
            butler.skills.iter().map(String::as_str).collect();
        let inner = self.lock_inner();
        inner
            .imported_skills
            .iter()
            .filter(|skill| {
                !skill.quarantined
                    && skill_visible_to(skill, Some(me))
                    && (allow.contains(skill.name.as_str())
                        || skill.owner_agent_id.as_deref() == Some(me))
            })
            .cloned()
            .collect()
    }

    /// 取得某位管家實際生效的 imported MCP servers。
    /// - `use_global_tools == true`：回傳 `enabled_imported_mcps()`。
    /// - `use_global_tools == false`：從所有 imported MCP 中篩出名稱在 `butler.mcps` 清單內者；未知名稱忽略。
    pub fn enabled_imported_mcps_for_butler(&self, butler: &Butler) -> Vec<ImportedMcpServer> {
        if butler.use_global_tools {
            return self.enabled_imported_mcps();
        }
        let allow: std::collections::HashSet<&str> =
            butler.mcps.iter().map(String::as_str).collect();
        let inner = self.lock_inner();
        inner
            .imported_mcps
            .iter()
            .filter(|mcp| allow.contains(mcp.name.as_str()))
            .cloned()
            .collect()
    }

    /// 某位管家是否啟用某個內建 clitalk MCP 工具：
    /// `use_global_tools == true` 時看全域 `builtin_tool_enabled(name)`，否則只看 `butler.builtin_tools` 白名單。
    pub fn builtin_tool_enabled_for_butler(&self, butler: &Butler, name: &str) -> bool {
        if butler.use_global_tools {
            return self.builtin_tool_enabled(name);
        }
        butler.builtin_tools.iter().any(|tool| tool == name)
    }

    pub fn enabled_imported_mcps(&self) -> Vec<ImportedMcpServer> {
        let inner = self.lock_inner();
        inner
            .imported_mcps
            .iter()
            .filter(|mcp| mcp.enabled)
            .cloned()
            .collect()
    }

    /// 只取啟用的工具登錄。
    pub fn enabled_tool_defs(&self) -> Vec<ToolDef> {
        self.lock_inner()
            .tools
            .iter()
            .filter(|tool| tool.enabled)
            .cloned()
            .collect()
    }

    /// 把一個 toolset 名稱（支援 "all"/"*" 與遞迴 includes）展開成目前啟用的工具登錄。
    pub fn resolve_toolset(&self, name: &str) -> Vec<ToolDef> {
        let ids = crate::toolsets::resolve_toolset(name);
        if ids.is_empty() {
            return Vec::new();
        }
        let id_set: std::collections::BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        self.lock_inner()
            .tools
            .iter()
            .filter(|tool| tool.enabled && id_set.contains(tool.id.as_str()))
            .cloned()
            .collect()
    }

    /// 冪等種入一筆預設工具：已存在同 id、或使用者刪過（tombstone）一律略過，回傳是否真的新增。
    pub fn add_tool_def_if_missing(&self, tool: ToolDef) -> bool {
        let mut inner = self.lock_inner();
        if inner.tools.iter().any(|existing| existing.id == tool.id)
            || inner.seed_tool_tombstones.contains(&tool.id)
        {
            return false;
        }
        inner.tools.push(tool);
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        true
    }

    /// 新增或更新一筆工具登錄（依 id），回傳寫入後的紀錄。
    pub fn upsert_tool_def(&self, tool: ToolDef) -> ToolDef {
        let mut inner = self.lock_inner();
        if let Some(existing) = inner.tools.iter_mut().find(|item| item.id == tool.id) {
            *existing = tool;
            let saved = existing.clone();
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
            return saved;
        }
        inner.tools.push(tool.clone());
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        tool
    }

    /// 啟用或停用某工具登錄。
    pub fn set_tool_def_enabled(&self, tool_id: &str, enabled: bool) -> Option<ToolDef> {
        let mut inner = self.lock_inner();
        let tool = inner.tools.iter_mut().find(|item| item.id == tool_id)?;
        tool.enabled = enabled;
        let saved = tool.clone();
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
        Some(saved)
    }

    /// 移除某工具登錄；回傳是否真的移除。
    /// 移除的是預設工具時記一筆 tombstone，之後種子不會再把它種回來。
    pub fn remove_tool_def(&self, tool_id: &str) -> bool {
        let mut inner = self.lock_inner();
        let before = inner.tools.len();
        inner.tools.retain(|item| item.id != tool_id);
        let changed = inner.tools.len() != before;
        if changed && crate::tool_defaults::is_default_tool_id(tool_id) {
            inner.seed_tool_tombstones.insert(tool_id.to_string());
        }
        if changed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        changed
    }

    pub fn list_tool_defs_json(&self) -> String {
        to_json(&self.lock_inner().tools)
    }

    /// LLM 來源整份資料（一次鎖內取出）。
    pub fn llm_sources_state(&self) -> crate::llm_sources::LlmSourcesState {
        let inner = self.lock_inner();
        crate::llm_sources::LlmSourcesState {
            sources: inner.llm_sources.clone(),
            defaults: inner.llm_defaults.clone(),
            status: inner.llm_source_status.clone(),
            fallback_order: inner.llm_fallback_order.clone(),
            fallback_overrides: inner.llm_fallback_overrides.clone(),
        }
    }

    /// 在鎖內改 LLM 來源資料並落盤；`mutate` 回傳 `false`＝沒改、不寫檔。
    pub fn update_llm_sources<F>(&self, mutate: F) -> crate::llm_sources::LlmSourcesState
    where
        F: FnOnce(&mut crate::llm_sources::LlmSourcesState) -> bool,
    {
        let mut inner = self.lock_inner();
        let mut state = crate::llm_sources::LlmSourcesState {
            sources: std::mem::take(&mut inner.llm_sources),
            defaults: std::mem::take(&mut inner.llm_defaults),
            status: std::mem::take(&mut inner.llm_source_status),
            fallback_order: std::mem::take(&mut inner.llm_fallback_order),
            fallback_overrides: std::mem::take(&mut inner.llm_fallback_overrides),
        };
        let changed = mutate(&mut state);
        inner.llm_sources = state.sources.clone();
        inner.llm_defaults = state.defaults.clone();
        inner.llm_source_status = state.status.clone();
        inner.llm_fallback_order = state.fallback_order.clone();
        inner.llm_fallback_overrides = state.fallback_overrides.clone();
        if changed {
            let __snap = self.snapshot_locked(&inner).ok().flatten();
            drop(inner);
            let _ = self.write_snapshot(__snap);
        }
        state
    }

    /// 設定或清除某 session 的模型覆寫；`model` 為 `None` 或空字串時清除。
    pub fn set_session_model(&self, session_id: &str, model: Option<&str>) {
        let mut inner = self.lock_inner();
        match model.map(str::trim).filter(|value| !value.is_empty()) {
            Some(value) => {
                inner
                    .session_models
                    .insert(session_id.to_string(), value.to_string());
            }
            None => {
                inner.session_models.remove(session_id);
            }
        }
        let __snap = self.snapshot_locked(&inner).ok().flatten();
        drop(inner);
        let _ = self.write_snapshot(__snap);
    }

    /// 讀某 session 的模型覆寫；無則回 `None`。
    pub fn session_model(&self, session_id: &str) -> Option<String> {
        self.lock_inner().session_models.get(session_id).cloned()
    }

    /// 所有 session 模型覆寫的 JSON。
    pub fn list_session_models_json(&self) -> String {
        to_json(&self.lock_inner().session_models)
    }

    pub fn list_schedules_json(&self, include_archived: bool) -> String {
        self.list_schedules_json_filtered(include_archived, None)
    }

    /// 列出排程 JSON，可選填 `butler_id` 過濾；`butler_id` 為 `None` 時不過濾。
    pub fn list_schedules_json_filtered(
        &self,
        include_archived: bool,
        butler_id: Option<&str>,
    ) -> String {
        let inner = self.lock_inner();
        let schedules = inner
            .schedules
            .iter()
            .filter(|schedule| include_archived || schedule.status != ScheduleStatus::Archived)
            .filter(|schedule| butler_id.is_none_or(|id| schedule.butler_id == id))
            .cloned()
            .collect::<Vec<_>>();
        to_json(&schedules)
    }

    pub fn list_discord_routes_json(&self) -> String {
        let inner = self.lock_inner();
        to_json(&inner.discord_routes)
    }

    /// 取得目前所有 Discord 路由紀錄。
    pub fn list_discord_routes(&self) -> Vec<DiscordRoute> {
        let inner = self.lock_inner();
        inner.discord_routes.clone()
    }

    /// 找出某 Discord 使用者的專屬頻道路由（`kind == User`）；多條路由時依 `pick_live_freshest_route` 挑選。
    pub fn find_user_discord_route(&self, user_id: &str) -> Option<DiscordRoute> {
        let inner = self.lock_inner();
        pick_live_freshest_route(inner.discord_routes.iter().filter(|route| {
            route.kind == DiscordRouteKind::User && route.user_id.as_deref() == Some(user_id)
        }))
    }

    /// 找出某管家的專屬頻道路由（`kind == Butler`）；多條路由時依 `pick_live_freshest_route` 挑選。
    pub fn find_butler_discord_route(&self, butler_id: &str) -> Option<DiscordRoute> {
        let inner = self.lock_inner();
        pick_live_freshest_route(inner.discord_routes.iter().filter(|route| {
            route.kind == DiscordRouteKind::Butler && route.butler_id.as_deref() == Some(butler_id)
        }))
    }

    pub fn discord_settings_json(&self) -> String {
        let inner = self.lock_inner();
        to_json(&inner.discord_settings)
    }

    fn next_id(&self, prefix: &str) -> String {
        let serial = self.counter.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{prefix}_{:x}_{serial}", now_ms())
    }

    fn load_inner(path: &PathBuf) -> io::Result<RegistryInner> {
        let raw = fs::read_to_string(path)?;
        serde_json::from_str(&raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    pub fn persist(&self) -> io::Result<()> {
        let snap = {
            let inner = self.lock_inner();
            self.snapshot_locked(&inner)?
        };
        self.write_snapshot(snap)
    }

    /// 在持有 inner guard 期間呼叫：遞增快照世代並序列化，不碰檔案系統。
    /// 回傳 `(世代, JSON)`；`data_path` 為 `None` 時回 `None`。
    fn snapshot_locked(&self, inner: &RegistryInner) -> io::Result<Option<(u64, String)>> {
        if self.data_path.is_none() {
            return Ok(None);
        }
        let snap_gen = self.persist_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let raw = serde_json::to_string_pretty(inner)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        Ok(Some((snap_gen, raw)))
    }

    /// 在呼叫端已 drop inner guard 之後呼叫：以 `write_lock` 序列化磁碟寫者；
    /// 快照世代不新於已落盤世代時跳過，否則走 `atomic_write::write_atomic` 落盤並更新已落盤世代。
    fn write_snapshot(&self, snap: Option<(u64, String)>) -> io::Result<()> {
        let Some((snap_gen, raw)) = snap else {
            return Ok(());
        };
        let Some(path) = &self.data_path else {
            return Ok(());
        };
        let mut last = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if snap_gen <= *last {
            return Ok(());
        }
        if let Err(err) = crate::atomic_write::write_atomic(path, raw.as_bytes()) {
            eprintln!("registry: snapshot 落盤失敗（世代 {snap_gen}，原檔保持不動）：{err}");
            return Err(err);
        }
        *last = snap_gen;
        Ok(())
    }
}

fn validate_session_source(
    inner: &RegistryInner,
    provider: &Provider,
    source_id: &str,
) -> Result<(), String> {
    if !crate::llm_sources::is_valid_source_id(source_id) {
        return Err(String::from("CLI 帳號來源 id 無效"));
    }
    let expected = match provider {
        Provider::Claude => crate::llm_sources::SYSTEM_CLAUDE_ID,
        Provider::Codex => crate::llm_sources::SYSTEM_CODEX_ID,
    };
    let matches_system = source_id == expected;
    let matches_account = inner
        .llm_sources
        .iter()
        .any(|source| source.id == source_id && source.provider == expected);
    if !matches_system && !matches_account {
        return Err(format!("來源 {source_id} 不屬於 {expected} provider"));
    }
    Ok(())
}

fn failover_predecessor<'a>(inner: &'a RegistryInner, session: &Session) -> Option<&'a Session> {
    let lineage = crate::pending_failover::session_lineage_key(session);
    let valid = |candidate: &&Session| {
        candidate.id != session.id
            && candidate.status == SessionStatus::Archived
            && crate::pending_failover::session_lineage_key(candidate) == lineage
    };
    if let Some(id) = inner.session_predecessors.get(&session.id) {
        return inner
            .sessions
            .iter()
            .filter(valid)
            .find(|candidate| &candidate.id == id);
    }
    let mut candidates = inner.sessions.iter().filter(valid).filter(|candidate| {
        candidate.archived_at == Some(session.created_at)
            && candidate.completed_at == Some(session.created_at)
            && candidate.source_id != session.source_id
    });
    let previous = candidates.next()?;
    candidates.next().is_none().then_some(previous)
}

fn failover_sibling_from(
    current: Session,
    id: String,
    provider: Provider,
    source_id: String,
    created_at: u128,
) -> Session {
    Session {
        id,
        name: current.name,
        provider,
        source_id: Some(source_id),
        kind: current.kind,
        root_agent_id: current.root_agent_id,
        parent_session_id: current.parent_session_id,
        subsystem: current.subsystem,
        display_role: current.display_role,
        cwd: current.cwd,
        created_at,
        status: SessionStatus::Active,
        provider_session_id: None,
        discord_category_id: current.discord_category_id,
        completed_at: None,
        archived_at: None,
    }
}

pub fn session_to_json(session: &Session) -> String {
    to_json(session)
}

pub fn task_to_json(task: &Task) -> String {
    to_json(task)
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| String::from("null"))
}

fn ensure_core_butlers(inner: &mut RegistryInner) -> u64 {
    let mut added = 0;
    if ensure_system_butler(inner) {
        added += 1;
    }
    if ensure_dd_butler(inner) {
        added += 1;
    }
    added
}

fn ensure_system_butler(inner: &mut RegistryInner) -> bool {
    if let Some(butler) = inner
        .butlers
        .iter_mut()
        .find(|butler| butler.id == SYSTEM_BUTLER_ID)
    {
        let mut changed = false;
        if butler.nick != SYSTEM_BUTLER_NICK {
            butler.nick = String::from(SYSTEM_BUTLER_NICK);
            changed = true;
        }
        if butler.kind != ButlerKind::System {
            changed = true;
        }
        butler.kind = ButlerKind::System;
        return changed;
    }
    inner.butlers.push(Butler {
        id: String::from(SYSTEM_BUTLER_ID),
        nick: String::from(SYSTEM_BUTLER_NICK),
        kind: ButlerKind::System,
        provider: Provider::Claude,
        data_dir: None,
        persona_path: None,
        skills: Vec::new(),
        mcps: Vec::new(),
        use_global_tools: true,
        builtin_tools: Vec::new(),
        created_at: now_ms(),
    });
    true
}

/// Discord 是否已設定（token、伺服器或預設頻道任一已設）。
fn discord_configured(settings: &DiscordSettings) -> bool {
    settings.token_set
        || settings
            .guild_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        || settings
            .channel_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
}

/// Discord 管家：已存在就只校正 kind（nick 留給使用者改）；不存在時，Discord 已設定才建立。
fn ensure_dd_butler(inner: &mut RegistryInner) -> bool {
    if let Some(butler) = inner
        .butlers
        .iter_mut()
        .find(|butler| butler.id == DD_BUTLER_ID)
    {
        let changed = butler.kind != ButlerKind::Dd;
        butler.kind = ButlerKind::Dd;
        return changed;
    }
    if !discord_configured(&inner.discord_settings) {
        return false;
    }
    inner.butlers.push(Butler {
        id: String::from(DD_BUTLER_ID),
        nick: String::from(DD_BUTLER_NICK),
        kind: ButlerKind::Dd,
        provider: Provider::Claude,
        data_dir: None,
        persona_path: None,
        skills: Vec::new(),
        mcps: Vec::new(),
        use_global_tools: true,
        builtin_tools: Vec::new(),
        created_at: now_ms(),
    });
    true
}

/// 技能可見性判準：`owner_agent_id` 為 `None` 的共用技能人人可見；
/// `Some(owner)` 的個人技能只有 `viewer_agent_id == owner` 可見。
pub(crate) fn skill_visible_to(skill: &ImportedSkill, viewer_agent_id: Option<&str>) -> bool {
    match skill.owner_agent_id.as_deref() {
        None => true,
        Some(owner) => viewer_agent_id == Some(owner),
    }
}

/// 某 Discord 使用者專屬 session 的固定 `root_agent_id`：`discord_user_<id>`。
fn discord_user_agent_id(user_id: &str) -> String {
    format!("discord_user_{user_id}")
}

/// Telegram 使用者專屬 agent id：`telegram_user_<id>`。
fn telegram_user_agent_id(user_id: &str) -> String {
    format!("telegram_user_{user_id}")
}

/// 是否為平台使用者 agent 身分 id：`discord_user_*` / `telegram_user_*` / `web_user_*`，且前綴後非空。
fn is_platform_user_agent_id(id: &str) -> bool {
    ["discord_user_", "telegram_user_", "web_user_"]
        .iter()
        .any(|prefix| id.strip_prefix(prefix).is_some_and(|rest| !rest.is_empty()))
}

/// 從一組候選 Discord 路由挑出投遞用的一條：排除已標記死亡（`dead_since_ms`）的路由，
/// 其餘取 `last_seen_ms` 最新者；`last_seen_ms` 相同（含皆為 `None`）時取先出現的；候選全為死亡路由時回 `None`。
fn pick_live_freshest_route<'a>(
    candidates: impl Iterator<Item = &'a DiscordRoute>,
) -> Option<DiscordRoute> {
    let mut best: Option<&DiscordRoute> = None;
    for route in candidates {
        if route.dead_since_ms.is_some() {
            continue;
        }
        let better = match best {
            None => true,
            Some(current) => route.last_seen_ms.unwrap_or(0) > current.last_seen_ms.unwrap_or(0),
        };
        if better {
            best = Some(route);
        }
    }
    best.cloned()
}

fn ensure_dd_discord_default_route(inner: &mut RegistryInner, route_id: String) -> bool {
    let Some(channel_id) = inner.discord_settings.channel_id.clone() else {
        return false;
    };
    if channel_id.trim().is_empty() {
        return false;
    }
    if let Some(route) = inner
        .discord_routes
        .iter_mut()
        .find(|route| route.channel_id == channel_id)
    {
        let changed = route.kind != DiscordRouteKind::Butler
            || route.butler_id.as_deref() != Some(DD_BUTLER_ID);
        route.kind = DiscordRouteKind::Butler;
        route.butler_id = Some(String::from(DD_BUTLER_ID));
        return changed;
    }
    inner.discord_routes.push(DiscordRoute {
        id: route_id,
        channel_id,
        kind: DiscordRouteKind::Butler,
        butler_id: Some(String::from(DD_BUTLER_ID)),
        user_id: None,
        created_at: now_ms(),
        pinned_message_id: None,
        last_seen_ms: None,
        dead_since_ms: None,
        channel_name: None,
        intake: false,
    });
    true
}

fn ensure_active_butler_session_record(inner: &mut RegistryInner) -> bool {
    if inner.sessions.iter().any(|session| {
        session.kind == SessionKind::Butler
            && session.status == SessionStatus::Active
            && session.subsystem.is_none()
            && (session.root_agent_id.as_deref() == Some(SYSTEM_BUTLER_ID)
                || session.root_agent_id.is_none())
    }) {
        return false;
    }
    let provider = inner
        .butlers
        .iter()
        .find(|butler| butler.id == SYSTEM_BUTLER_ID)
        .map(|butler| butler.provider.clone())
        .unwrap_or(Provider::Claude);
    inner.sessions.push(Session {
        id: format!("sess_{:x}_butler", now_ms()),
        name: String::from("Butler"),
        provider,
        source_id: None,
        kind: SessionKind::Butler,
        root_agent_id: Some(String::from("butler_default")),
        parent_session_id: None,
        subsystem: None,
        display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
        cwd: String::from("."),
        created_at: now_ms(),
        status: SessionStatus::Active,
        provider_session_id: None,
        discord_category_id: None,
        completed_at: None,
        archived_at: None,
    });
    true
}

/// Ensure active session records for all registered butlers.
fn ensure_butler_session_records(inner: &mut RegistryInner) -> usize {
    let butlers = inner.butlers.clone();
    let mut created = 0;
    for butler in &butlers {
        let has_session = inner.sessions.iter().any(|session| {
            session.root_agent_id.as_deref() == Some(butler.id.as_str())
                && session.status != SessionStatus::Archived
        });
        if has_session {
            continue;
        }
        if butler.id == "butler_default" {
            if let Some(legacy) = inner.sessions.iter_mut().find(|session| {
                session.kind == SessionKind::Butler
                    && session.status != SessionStatus::Archived
                    && session.root_agent_id.is_none()
            }) {
                legacy.root_agent_id = Some(butler.id.clone());
                continue;
            }
        }
        let mut session = match butler.kind {
            ButlerKind::Legacy => continue,
            _ => Session {
                id: format!("sess_{:x}_{}", now_ms(), butler.id),
                name: format!("{} session", butler.nick),
                provider: butler.provider.clone(),
                source_id: None,
                kind: SessionKind::Butler,
                root_agent_id: Some(butler.id.clone()),
                parent_session_id: None,
                subsystem: None,
                display_role: Some(String::from(system_subsystems::DISPLAY_ROLE_SYSTEM)),
                cwd: String::from("."),
                created_at: now_ms(),
                status: SessionStatus::Active,
                provider_session_id: None,
                discord_category_id: None,
                completed_at: None,
                archived_at: None,
            },
        };
        system_subsystems::apply_metadata(&mut session);
        if session.subsystem.is_some() {
            session.parent_session_id = active_system_session_id(inner);
        }
        inner.sessions.push(session);
        created += 1;
    }
    created
}

fn ensure_session_metadata(inner: &mut RegistryInner) -> bool {
    let parent_session_id = active_system_session_id(inner);
    inner.sessions.iter_mut().fold(false, |changed, session| {
        let metadata_changed = system_subsystems::apply_metadata(session);
        let parent_changed = if session.subsystem.is_some()
            && parent_session_id.is_some()
            && session.parent_session_id != parent_session_id
        {
            session.parent_session_id = parent_session_id.clone();
            true
        } else {
            false
        };
        metadata_changed || parent_changed || changed
    })
}

fn active_system_session_id(inner: &RegistryInner) -> Option<String> {
    inner
        .sessions
        .iter()
        .filter(|session| {
            session.kind == SessionKind::Butler
                && session.status == SessionStatus::Active
                && session.subsystem.is_none()
                && session.root_agent_id.as_deref() == Some(SYSTEM_BUTLER_ID)
        })
        .max_by_key(|session| session.created_at)
        .map(|session| session.id.clone())
}

fn ensure_system_subsystem_session_records(inner: &mut RegistryInner) -> usize {
    let mut created = 0;
    for subsystem in system_subsystems::all() {
        let has_active = inner.sessions.iter().any(|session| {
            session.subsystem.as_deref() == Some(subsystem.id)
                && session.status != SessionStatus::Archived
        });
        if has_active {
            continue;
        }
        let cwd = inner
            .butlers
            .iter()
            .find(|butler| subsystem.internal_butler_id == Some(butler.id.as_str()))
            .and_then(|butler| butler.data_dir.clone())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| String::from("."));
        let mut session = system_subsystems::new_subsystem_session(
            format!("sess_{:x}_subsystem_{}", now_ms(), subsystem.id),
            &subsystem,
            Provider::Claude,
            now_ms(),
            cwd,
        );
        session.parent_session_id = active_system_session_id(inner);
        inner.sessions.push(session);
        created += 1;
    }
    created
}

fn apply_task_status(task: &mut Task, status: TaskStatus) {
    let now = now_ms();
    task.updated_at = now;
    match status {
        TaskStatus::Done => {
            task.status = TaskStatus::Archived;
            task.completed_at = Some(now);
            task.archived_at = Some(now);
        }
        TaskStatus::Archived => {
            task.status = TaskStatus::Archived;
            task.archived_at = Some(now);
        }
        other => {
            task.status = other;
            task.archived_at = None;
            if task.status != TaskStatus::Done {
                task.completed_at = None;
            }
        }
    }
}

fn clean_session_alias(text: &str) -> String {
    let mut alias = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['"', '\'', '`'])
        .to_string();
    if alias.len() > 42 {
        alias = alias.chars().take(42).collect::<String>();
    }
    alias
        .trim_matches(['.', '。', ',', '，', ':', '：', ';', '；'])
        .trim()
        .to_string()
}

fn session_name_is_auto(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "session"
        || lower == "untitled"
        || lower.contains("session")
        || lower.contains("未命名")
}

/// 任務完成時封存關聯 session：只封存 Active 的非管家 session，管家 session 不動；回傳是否封存。
fn complete_non_butler_session_locked(inner: &mut RegistryInner, session_id: &str) -> bool {
    let Some(session) = inner.sessions.iter_mut().find(|session| {
        session.id == session_id
            && session.kind != SessionKind::Butler
            && session.status == SessionStatus::Active
    }) else {
        return false;
    };
    complete_session_record(session);
    true
}

fn complete_session_by_id_locked(inner: &mut RegistryInner, session_id: &str) -> bool {
    let Some(session) = inner
        .sessions
        .iter_mut()
        .find(|session| session.id == session_id && session.status == SessionStatus::Active)
    else {
        return false;
    };
    complete_session_record(session);
    true
}

fn complete_session_record(session: &mut Session) {
    let now = now_ms();
    session.status = SessionStatus::Archived;
    session.completed_at = Some(now);
    session.archived_at = Some(now);
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

/// 算出 cron 運算式相對 `now`（epoch ms）的下一個未來觸發時點（epoch ms）；cron 以設定的當地時區解讀。
/// 解析失敗或無解回 `None`。
fn next_cron_run_at(expr_str: &str, now: u128) -> Option<u128> {
    let expr = crate::cron::parse(expr_str)?;
    let now_secs = (now / 1000) as i64;
    let next_secs =
        crate::cron::next_after(&expr, now_secs, crate::site_settings::utc_offset_min())?;
    Some((next_secs as u128) * 1000)
}

/// 排程建立時的首次觸發時間（epoch ms）：
/// - 有 cron：cron 的下一個未來時點；cron 無效或無解回 `Err(RegistryError::InvalidCron)`。
/// - 只有 interval：`now + interval`。
/// - 兩者皆無（一次性）：`now`。
fn initial_next_run_at(
    cron: Option<&str>,
    interval_seconds: Option<u64>,
    now: u128,
) -> Result<u128, RegistryError> {
    if let Some(expr_str) = cron.map(str::trim).filter(|expr| !expr.is_empty()) {
        return next_cron_run_at(expr_str, now).ok_or(RegistryError::InvalidCron);
    }
    if let Some(interval) = interval_seconds.filter(|value| *value > 0) {
        return Ok(now + u128::from(interval) * 1000);
    }
    Ok(now)
}

/// 在排程 fire 或略過一次後，以 `now` 為基準重算 `next_run_at`：
/// cron 優先於 interval，兩者皆無（或 cron 無效／無解）則歸檔。
fn apply_next_run(schedule: &mut ButlerSchedule, now: u128) {
    if let Some(expr_str) = schedule
        .cron
        .as_ref()
        .filter(|expr| !expr.trim().is_empty())
    {
        if let Some(next_ms) = next_cron_run_at(expr_str, now) {
            schedule.next_run_at = Some(next_ms);
            return;
        }
        schedule.status = ScheduleStatus::Archived;
        schedule.archived_at = Some(now);
        schedule.next_run_at = None;
        return;
    }
    if let Some(interval) = schedule.interval_seconds.filter(|value| *value > 0) {
        schedule.next_run_at = Some(now + u128::from(interval) * 1000);
        return;
    }
    schedule.status = ScheduleStatus::Archived;
    schedule.archived_at = Some(now);
    schedule.next_run_at = None;
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use super::{
        CreateSchedule, CreateScriptSchedule, CreateSession, CreateTask, DD_BUTLER_ID, Registry,
        SYSTEM_BUTLER_ID, SYSTEM_BUTLER_NICK, SeedSkillRetirement, SeedSkillSync,
        UpdateDiscordSettings, UpsertDiscordRoute, now_ms,
    };
    use crate::model::{
        ButlerKind, CatalogRecord, DeliverTarget, DiscordRouteKind, ImportedMcpServer,
        ImportedSkill, Provider, ScheduleJudgmentMode, ScheduleKind, ScheduleStatus, ScriptRuntime,
        SessionKind, SessionStatus, TaskKind, TaskStatus,
    };

    #[test]
    fn cron_schedule_recurs_to_future_after_firing() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(super::CreateSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from("每日簡報"),
                instruction: String::from("彙整昨天進度"),
                interval_seconds: None,
                cron: Some(String::from("0 9 * * *")),
                deliver: None,
            })
            .expect("create cron schedule");
        assert_eq!(schedule.cron.as_deref(), Some("0 9 * * *"));

        registry
            .mark_schedule_fired(&schedule.id)
            .expect("fire schedule");

        let all: Vec<crate::model::ButlerSchedule> =
            serde_json::from_str(&registry.list_schedules_json(true)).expect("parse schedules");
        let after = all
            .into_iter()
            .find(|item| item.id == schedule.id)
            .expect("schedule still present");
        assert_eq!(after.status, ScheduleStatus::Active);
        let next = after
            .next_run_at
            .expect("cron schedule keeps a next_run_at");
        assert!(next > now_ms(), "next run should be in the future");
    }

    #[test]
    fn once_schedule_archives_after_firing() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(super::CreateSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from("一次性提醒"),
                instruction: String::from("提醒一次就好"),
                interval_seconds: None,
                cron: None,
                deliver: None,
            })
            .expect("create once schedule");
        registry
            .mark_schedule_fired(&schedule.id)
            .expect("fire once");
        let all: Vec<crate::model::ButlerSchedule> =
            serde_json::from_str(&registry.list_schedules_json(true)).expect("parse schedules");
        let after = all
            .into_iter()
            .find(|item| item.id == schedule.id)
            .expect("present");
        assert_eq!(after.status, ScheduleStatus::Archived);
        assert!(after.next_run_at.is_none());
    }

    #[test]
    fn remove_imported_skill_works_and_is_idempotent() {
        let registry = Registry::with_data_dir(None);
        registry.upsert_imported_skill(
            String::from("temp-skill"),
            String::from("desc"),
            String::from("prompt"),
            String::from("body"),
            None,
            crate::model::SkillOrigin::Agent,
        );
        assert!(registry.remove_imported_skill("temp-skill"));
        assert!(
            registry
                .list_imported_skills()
                .iter()
                .all(|skill| skill.name != "temp-skill")
        );
        assert!(!registry.remove_imported_skill("temp-skill"));
    }

    /// 舊資料的 skill 缺少新欄位時可載入，且預設為 use_count=0、Active、未 pinned、created_by=User。
    #[test]
    fn imported_skill_old_json_defaults_new_telemetry_fields() {
        let raw = r#"{
            "name": "legacy-skill",
            "description": "old data",
            "kind": "prompt",
            "content": "body",
            "enabled": true,
            "quarantined": false,
            "quarantineReason": null,
            "sourcePath": null,
            "createdAt": 1,
            "updatedAt": 2
        }"#;
        let skill: crate::model::ImportedSkill = serde_json::from_str(raw).expect("old json loads");
        assert_eq!(skill.use_count, 0);
        assert_eq!(skill.last_used_at, None);
        assert_eq!(skill.state, crate::model::SkillState::Active);
        assert!(!skill.pinned);
        assert_eq!(skill.created_by, crate::model::SkillOrigin::User);
        assert_eq!(skill.owner_agent_id, None);
        assert_eq!(skill.proposed_shared_at, None);
    }

    /// record_skill_use 對命中名稱 +1、更新 last_used_at，並把 Stale 復活回 Active；未命中者不動。
    #[test]
    fn record_skill_use_increments_and_revives_stale() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![
            crate::model::ImportedSkill {
                name: String::from("used-skill"),
                state: crate::model::SkillState::Stale,
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("idle-skill"),
                ..Default::default()
            },
        ]);

        let touched = registry.record_skill_use(&[String::from("used-skill")]);
        assert_eq!(touched, 1);
        let skills = registry.list_imported_skills();
        let find = |name: &str| skills.iter().find(|skill| skill.name == name).unwrap();
        assert_eq!(find("used-skill").use_count, 1);
        assert!(find("used-skill").last_used_at.is_some());
        assert_eq!(find("used-skill").state, crate::model::SkillState::Active);
        assert_eq!(find("idle-skill").use_count, 0);
        assert!(find("idle-skill").last_used_at.is_none());

        registry.record_skill_use(&[String::from("used-skill")]);
        assert_eq!(
            registry
                .find_imported_skill("used-skill")
                .expect("skill")
                .use_count,
            2
        );
    }

    /// 生命週期候選只含 created_by=Agent 且未 pinned 的技能；Stale 需再閒置滿第二段才進 Archive 候選。
    #[test]
    fn skill_lifecycle_candidates_only_touch_unpinned_agent_skills() {
        let registry = Registry::with_data_dir(None);
        const DAY: u128 = 86_400_000;
        let now = now_ms();
        let old = now.saturating_sub(60 * DAY);
        let make = |name: &str, origin: crate::model::SkillOrigin| crate::model::ImportedSkill {
            name: String::from(name),
            created_at: Some(old),
            updated_at: Some(old),
            last_used_at: Some(old),
            created_by: origin,
            ..Default::default()
        };
        registry.replace_imported_skills(vec![
            make("agent-idle", crate::model::SkillOrigin::Agent),
            make("seed-idle", crate::model::SkillOrigin::Seed),
            make("user-idle", crate::model::SkillOrigin::User),
            crate::model::ImportedSkill {
                pinned: true,
                ..make("agent-pinned", crate::model::SkillOrigin::Agent)
            },
            crate::model::ImportedSkill {
                state: crate::model::SkillState::Stale,
                ..make("agent-stale-old", crate::model::SkillOrigin::Agent)
            },
            crate::model::ImportedSkill {
                last_used_at: Some(now),
                ..make("agent-fresh", crate::model::SkillOrigin::Agent)
            },
        ]);

        let candidates = registry.skill_lifecycle_candidates(now, 30 * DAY, 30 * DAY);
        assert_eq!(candidates.stale, vec![String::from("agent-idle")]);
        assert_eq!(candidates.archive, vec![String::from("agent-stale-old")]);
    }

    /// archive 後狀態為 Archived 且停用；restore 後為 Active 且啟用。
    #[test]
    fn archive_and_restore_skill_round_trip() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![crate::model::ImportedSkill {
            name: String::from("cycle-skill"),
            created_by: crate::model::SkillOrigin::Agent,
            ..Default::default()
        }]);

        let archived = registry
            .archive_imported_skill("cycle-skill")
            .expect("archive");
        assert_eq!(archived.state, crate::model::SkillState::Archived);
        assert!(!archived.enabled);

        let restored = registry
            .restore_imported_skill("cycle-skill")
            .expect("restore");
        assert_eq!(restored.state, crate::model::SkillState::Active);
        assert!(restored.enabled);
    }

    #[test]
    fn seeds_default_butler_with_expected_name() {
        let registry = Registry::with_data_dir(None);
        let json = registry.list_butlers_json();
        assert!(json.contains(SYSTEM_BUTLER_NICK));
        let butlers = registry.list_butlers();
        assert!(
            butlers
                .iter()
                .any(|butler| butler.kind == ButlerKind::System)
        );
        assert!(
            !butlers.iter().any(|butler| butler.kind == ButlerKind::Dd),
            "Discord 未設定時不建 Discord 管家"
        );

        registry.configure_discord_for_test();
        let butlers = registry.list_butlers();
        assert!(butlers.iter().any(|butler| butler.kind == ButlerKind::Dd));
    }

    #[test]
    fn maintenance_repairs_butler_names_and_default_route_to_dd() {
        let registry = Registry::with_data_dir(None);
        registry.update_discord_settings(UpdateDiscordSettings {
            token_set: None,
            guild_id: None,
            channel_id: Some(String::from("dd-channel")),
        });
        registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("dd-channel"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });

        {
            let mut inner = registry.lock_inner();
            inner
                .butlers
                .iter_mut()
                .find(|butler| butler.id == SYSTEM_BUTLER_ID)
                .expect("system butler")
                .nick = String::from("broken");
        }

        let report = registry.maintenance();
        assert!(report.repaired_butlers >= 1);
        assert_eq!(
            registry
                .find_butler(SYSTEM_BUTLER_ID)
                .expect("system butler")
                .nick,
            SYSTEM_BUTLER_NICK
        );
        let route = registry
            .find_discord_route("dd-channel")
            .expect("default route");
        assert_eq!(route.butler_id.as_deref(), Some(DD_BUTLER_ID));
    }

    #[test]
    fn creates_core_records_and_updates_task_status() {
        let registry = Registry::with_data_dir(None);
        let session = registry.create_session(CreateSession {
            name: String::from("butler"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("E:\\LegacyApp"),
            subsystem: None,
        });
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("migrate"),
                description: String::from("move ledger to Rust"),
                session_id: Some(session.id.clone()),
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task should be valid");

        let updated = registry
            .set_task_status(&task.id, TaskStatus::Done)
            .expect("task should exist");
        assert_eq!(updated.status, TaskStatus::Archived);
        assert!(updated.completed_at.is_some());
        assert!(updated.archived_at.is_some());
        assert_eq!(registry.list_tasks_json(false), "[]");
        assert!(registry.list_tasks_json(true).contains("archived"));

        let archived_session = registry
            .archive_session(&session.id)
            .expect("session should exist");
        assert_eq!(
            archived_session.status,
            crate::model::SessionStatus::Archived
        );
        assert!(archived_session.archived_at.is_some());
        assert_eq!(registry.list_sessions_json(false), "[]");

        let next_session = registry.create_session(CreateSession {
            name: String::from("complete me"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        let completed = registry
            .complete_session(&next_session.id)
            .expect("session should complete");
        assert_eq!(completed.status, crate::model::SessionStatus::Archived);
        assert!(completed.completed_at.is_some());
        assert!(completed.archived_at.is_some());
    }

    #[test]
    fn completing_task_stores_summary_and_archives() {
        let registry = Registry::with_data_dir(None);
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("finish"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");

        let completed = registry
            .complete_task(&task.id, Some(String::from("done cleanly")))
            .expect("complete");

        assert_eq!(completed.status, TaskStatus::Archived);
        assert_eq!(completed.summary.as_deref(), Some("done cleanly"));
        assert!(completed.completed_at.is_some());
    }

    #[test]
    fn append_task_evidence_lands_on_task_record() {
        let registry = Registry::with_data_dir(None);
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("evidence"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        assert!(task.tool_evidence.is_empty());

        registry.append_task_evidence(
            &task.id,
            vec![
                String::from("Bash:cargo test"),
                String::from("Edit:src/lib.rs"),
            ],
        );
        let updated = registry
            .list_tasks()
            .into_iter()
            .find(|t| t.id == task.id)
            .expect("task still present");
        assert_eq!(
            updated.tool_evidence,
            vec![
                String::from("Bash:cargo test"),
                String::from("Edit:src/lib.rs")
            ]
        );

        registry.append_task_evidence(&task.id, Vec::new());
        let unchanged = registry
            .list_tasks()
            .into_iter()
            .find(|t| t.id == task.id)
            .expect("task still present");
        assert_eq!(unchanged.tool_evidence.len(), 2);

        assert!(
            registry
                .append_task_evidence("task_missing", vec![String::from("Bash:x")])
                .is_none()
        );
    }

    #[test]
    fn append_task_evidence_caps_and_drops_oldest() {
        let registry = Registry::with_data_dir(None);
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("evidence cap"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");

        for batch_start in (0..250).step_by(10) {
            let batch: Vec<String> = (batch_start..batch_start + 10)
                .map(|i| format!("Bash:step{i}"))
                .collect();
            registry.append_task_evidence(&task.id, batch);
        }
        let updated = registry
            .list_tasks()
            .into_iter()
            .find(|t| t.id == task.id)
            .expect("task still present");
        assert_eq!(updated.tool_evidence.len(), 200);
        assert_eq!(
            updated.tool_evidence.first(),
            Some(&String::from("Bash:step50"))
        );
        assert_eq!(
            updated.tool_evidence.last(),
            Some(&String::from("Bash:step249"))
        );
    }

    #[test]
    fn task_lifecycle_supports_blocked_review_and_failed() {
        let registry = Registry::with_data_dir(None);
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("lifecycle"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");

        let blocked = registry.mark_task_blocked(&task.id).expect("blocked");
        assert_eq!(blocked.status, TaskStatus::Blocked);
        assert_eq!(blocked.status.as_str(), "blocked");

        let review = registry.mark_task_review(&task.id).expect("review");
        assert_eq!(review.status, TaskStatus::Review);
        assert_eq!(review.status.as_str(), "review");

        let failed = registry.mark_task_failed(&task.id).expect("failed");
        assert_eq!(failed.status, TaskStatus::Failed);
        assert_eq!(failed.status.as_str(), "failed");
        assert!(failed.completed_at.is_none());
        assert!(failed.archived_at.is_none());
    }

    #[test]
    fn rejects_tasks_with_unknown_references() {
        let registry = Registry::with_data_dir(None);
        let err = registry
            .create_task(CreateTask {
                butler_id: String::from("missing"),
                kind: TaskKind::Chore,
                title: String::from("bad"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect_err("unknown butler should fail");
        assert_eq!(err, super::RegistryError::ButlerNotFound);

        let err = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("bad"),
                description: String::new(),
                session_id: Some(String::from("sess_missing")),
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect_err("unknown session should fail");
        assert_eq!(err, super::RegistryError::SessionNotFound);
    }

    #[test]
    fn persists_registry_to_disk_and_loads_it_back() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-test-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        registry.create_session(CreateSession {
            name: String::from("Persisted"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });

        let loaded = Registry::with_data_dir(Some(dir.clone()));
        assert!(loaded.list_sessions_json(true).contains("Persisted"));

        let _ = fs::remove_dir_all(dir);
    }

    /// 列出目錄裡的自動備份檔（bak-auto-*），依檔名排序。
    fn auto_backup_paths(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                let mut paths: Vec<_> = entries
                    .flatten()
                    .filter(|entry| {
                        entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(crate::registry_backup::AUTO_BACKUP_PREFIX)
                    })
                    .map(|entry| entry.path())
                    .collect();
                paths.sort();
                paths
            })
            .unwrap_or_default()
    }

    #[test]
    fn snapshot_write_failure_keeps_previous_file_and_leaves_no_tmp() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-atomic-fail-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        registry.create_session(CreateSession {
            name: String::from("SurvivorSession"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        let registry_path = dir.join("registry.json");
        let before = fs::read_to_string(&registry_path).expect("registry on disk");
        assert!(before.contains("SurvivorSession"));

        crate::atomic_write::FAIL_NEXT_TMP_WRITE.with(|flag| flag.set(true));
        registry.create_session(CreateSession {
            name: String::from("DoomedSession"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        let after = fs::read_to_string(&registry_path).expect("original readable");
        assert_eq!(
            after, before,
            "failed write must leave previous file untouched"
        );
        assert!(
            serde_json::from_str::<serde_json::Value>(&after).is_ok(),
            "file on disk must still parse"
        );
        let tmp_residue = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .count();
        assert_eq!(tmp_residue, 0, "no tmp residue after a failed write");

        registry.persist().expect("next persist succeeds");
        let recovered = fs::read_to_string(&registry_path).unwrap();
        assert!(recovered.contains("SurvivorSession"));
        assert!(recovered.contains("DoomedSession"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn boot_backup_created_after_successful_load_but_not_on_fresh_install() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-bootbak-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        registry.create_session(CreateSession {
            name: String::from("BackupMe"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        drop(registry);
        assert!(
            auto_backup_paths(&dir).is_empty(),
            "fresh install must not create a boot backup"
        );

        let before = fs::read_to_string(dir.join("registry.json")).unwrap();
        let _reloaded = Registry::with_data_dir(Some(dir.clone()));
        let autos = auto_backup_paths(&dir);
        assert_eq!(autos.len(), 1, "exactly one boot backup expected");
        assert_eq!(
            fs::read_to_string(&autos[0]).unwrap(),
            before,
            "boot backup must capture the file as loaded (before persist rewrites it)"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_backup_tick_fires_only_when_due() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-bak-tick-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        assert!(registry.auto_backup_tick().is_none());
        registry.force_auto_backup_due();
        let backup = registry
            .auto_backup_tick()
            .expect("backup created when due");
        assert!(backup.exists());
        assert!(
            backup
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(crate::registry_backup::AUTO_BACKUP_PREFIX)
        );
        assert!(registry.auto_backup_tick().is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn boot_cleans_orphan_tmp_files() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-orphan-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        drop(registry);
        fs::write(dir.join(".registry.json.99999.0.tmp"), "half-written").unwrap();
        let _reloaded = Registry::with_data_dir(Some(dir.clone()));
        assert!(
            !dir.join(".registry.json.99999.0.tmp").exists(),
            "boot must sweep orphan tmp files"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn persists_discord_settings_to_disk_and_loads_them_back() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-dd-test-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        let settings = registry.update_discord_settings(UpdateDiscordSettings {
            token_set: Some(true),
            guild_id: Some(String::from("guild_a")),
            channel_id: Some(String::from("channel_a")),
        });
        assert!(settings.token_set);

        let loaded = Registry::with_data_dir(Some(dir.clone()));
        let loaded_settings = loaded.discord_settings();
        assert!(loaded_settings.token_set);
        assert_eq!(loaded_settings.guild_id.as_deref(), Some("guild_a"));
        assert_eq!(loaded_settings.channel_id.as_deref(), Some("channel_a"));

        let updated = loaded.update_discord_settings(UpdateDiscordSettings {
            token_set: Some(false),
            guild_id: None,
            channel_id: None,
        });
        assert!(!updated.token_set);
        assert_eq!(updated.guild_id.as_deref(), Some("guild_a"));
        assert_eq!(updated.channel_id.as_deref(), Some("channel_a"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn builtin_tool_enabled_toggles_and_persists() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-builtin-test-{}", now_ms()));
        let registry = Registry::with_data_dir(Some(dir.clone()));

        let sample = crate::mcp_bridge::list_mcp_tools()[0].name.clone();
        assert!(registry.builtin_tool_enabled(&sample));

        assert!(registry.set_builtin_tool_enabled(&sample, false));
        assert!(!registry.builtin_tool_enabled(&sample));
        assert!(!registry.set_builtin_tool_enabled("not_a_real_builtin_tool", false));

        let loaded = Registry::with_data_dir(Some(dir.clone()));
        assert!(!loaded.builtin_tool_enabled(&sample));

        assert!(loaded.set_builtin_tool_enabled(&sample, true));
        assert!(loaded.builtin_tool_enabled(&sample));
        let reloaded = Registry::with_data_dir(Some(dir.clone()));
        assert!(reloaded.builtin_tool_enabled(&sample));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn maintenance_creates_active_butler_session() {
        let registry = Registry::with_data_dir(None);
        let report = registry.maintenance();
        assert!(report.active_butler_session_created);
        let sessions = registry.list_sessions_json(false);
        assert!(sessions.contains("\"kind\":\"butler\""));
        assert!(!sessions.contains("\"status\":\"archived\""));
    }

    #[test]
    fn butler_session_can_store_provider_resume_id() {
        let registry = Registry::with_data_dir(None);
        let session = registry.ensure_active_butler_session();

        let updated = registry
            .update_session_provider_session_id(&session.id, String::from("claude_session_1"))
            .expect("session should update");

        assert_eq!(
            updated.provider_session_id.as_deref(),
            Some("claude_session_1")
        );
        assert!(
            registry
                .list_sessions_json(false)
                .contains("claude_session_1")
        );
    }

    /// 任務完成時只封存非管家的關聯 session；管家 session 不受影響。
    #[test]
    fn completing_task_archives_linked_non_butler_session_but_never_a_butler_one() {
        let registry = Registry::with_data_dir(None);
        let session = registry.create_session(CreateSession {
            name: String::from("worker"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("."),
            subsystem: None,
        });
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("finish"),
                description: String::new(),
                session_id: Some(session.id.clone()),
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");

        registry.set_task_status(&task.id, TaskStatus::Done);

        assert_eq!(registry.list_sessions_json(false), "[]");
        let archived = registry.list_sessions_json(true);
        assert!(archived.contains(&session.id));
        assert!(archived.contains("\"completedAt\""));

        let butler_session = registry.create_session(CreateSession {
            name: String::from("resident butler"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        let butler_task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("finish too"),
                description: String::new(),
                session_id: Some(butler_session.id.clone()),
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        registry.set_task_status(&butler_task.id, TaskStatus::Done);
        assert_eq!(
            registry
                .find_session(&butler_session.id)
                .expect("butler session")
                .status,
            SessionStatus::Active,
            "butler session must survive a completed task"
        );
    }

    #[test]
    fn ensure_butler_sessions_covers_every_butler() {
        let registry = Registry::with_data_dir(None);

        let created = registry.ensure_butler_sessions();
        assert!(created > 0);

        let sessions_json = registry.list_sessions_json(false);
        let sessions: Vec<crate::model::Session> =
            serde_json::from_str(&sessions_json).expect("sessions json");
        for butler in registry.list_butlers() {
            assert!(
                sessions.iter().any(|session| {
                    session.root_agent_id.as_deref() == Some(butler.id.as_str())
                        && session.status != SessionStatus::Archived
                }),
                "butler {} should have a session",
                butler.id
            );
        }

        let created_again = registry.ensure_butler_sessions();
        assert_eq!(created_again, 0);
    }

    #[test]
    fn ensure_butler_sessions_claims_legacy_unmarked_butler_session() {
        let registry = Registry::with_data_dir(None);
        let legacy = registry.create_session(CreateSession {
            name: String::from("legacy butler"),
            provider: Provider::Claude,
            kind: SessionKind::Butler,
            cwd: String::from("."),
            subsystem: None,
        });
        assert!(legacy.root_agent_id.is_none());

        registry.ensure_butler_sessions();

        let sessions_json = registry.list_sessions_json(false);
        let sessions: Vec<crate::model::Session> =
            serde_json::from_str(&sessions_json).expect("sessions json");

        let claimed = sessions
            .iter()
            .find(|session| session.id == legacy.id)
            .expect("legacy session should still exist");
        assert_eq!(claimed.root_agent_id.as_deref(), Some("butler_default"));

        let butler_default_sessions = sessions
            .iter()
            .filter(|session| {
                session.kind == SessionKind::Butler
                    && session.status != SessionStatus::Archived
                    && session.root_agent_id.as_deref() == Some("butler_default")
                    && session.subsystem.is_none()
            })
            .count();
        assert_eq!(butler_default_sessions, 1);
    }

    #[test]
    fn reset_butler_session_carries_root_agent_id() {
        let registry = Registry::with_data_dir(None);
        let session = registry.reset_butler_session(
            String::from("butler_default"),
            String::from("Butler session"),
            Provider::Claude,
            String::from("."),
        );
        assert_eq!(session.root_agent_id.as_deref(), Some("butler_default"));
    }

    #[test]
    fn reset_butler_session_only_archives_the_target_butler() {
        let registry = Registry::with_data_dir(None);
        registry.configure_discord_for_test();
        registry.ensure_butler_sessions();
        let dd_before = registry
            .ensure_butler_session("butler_dd")
            .expect("dd session");
        let default = registry.reset_butler_session(
            String::from("butler_default"),
            String::from("new default session"),
            Provider::Claude,
            String::from("."),
        );
        assert_eq!(default.root_agent_id.as_deref(), Some("butler_default"));

        let sessions: Vec<crate::model::Session> =
            serde_json::from_str(&registry.list_sessions_json(true)).expect("sessions json");
        let dd_after = sessions
            .iter()
            .find(|session| session.id == dd_before.id)
            .expect("dd session still exists");
        assert_ne!(dd_after.status, SessionStatus::Archived);
    }

    #[test]
    fn ensure_butler_session_creates_missing_target_session() {
        let registry = Registry::with_data_dir(None);
        registry.configure_discord_for_test();
        let session = registry
            .ensure_butler_session("butler_dd")
            .expect("dd session");
        assert_eq!(session.root_agent_id.as_deref(), Some("butler_dd"));
        assert_eq!(session.subsystem.as_deref(), Some("discord"));
        assert_eq!(session.display_role.as_deref(), Some("systemSubsystem"));
        assert!(session.parent_session_id.is_some());
        assert_ne!(session.status, SessionStatus::Archived);
    }

    #[test]
    fn system_subsystem_sessions_have_parent_and_subsystem_metadata() {
        let registry = Registry::with_data_dir(None);
        registry.configure_discord_for_test();
        registry.ensure_butler_sessions();

        for subsystem_id in ["discord", "backend", "provider", "scheduler", "memory"] {
            let session = registry
                .ensure_system_subsystem_session(subsystem_id)
                .expect("subsystem session");
            assert_eq!(session.subsystem.as_deref(), Some(subsystem_id));
            assert_eq!(session.display_role.as_deref(), Some("systemSubsystem"));
            let parent_id = session
                .parent_session_id
                .as_deref()
                .expect("parent session id");
            let parent = registry.find_session(parent_id).expect("parent session");
            assert_eq!(parent.root_agent_id.as_deref(), Some(SYSTEM_BUTLER_ID));
            assert!(parent.subsystem.is_none());
        }
    }

    #[test]
    fn legacy_codex_session_json_still_loads() {
        let raw = r#"{
            "id": "sess_legacy_codex",
            "name": "old codex butler session",
            "provider": "codex",
            "kind": "butler",
            "rootAgentId": "butler_default",
            "cwd": ".",
            "createdAt": 1700000000000,
            "status": "archived",
            "providerSessionId": "019e0000-thread",
            "discordCategoryId": null
        }"#;
        let session: crate::model::Session = serde_json::from_str(raw).expect("codex session");
        assert_eq!(session.provider, Provider::Codex);
        assert_eq!(session.status, SessionStatus::Archived);
        assert!(
            serde_json::to_string(&session)
                .expect("json")
                .contains(r#""provider":"codex""#)
        );
    }

    #[test]
    fn new_butler_sessions_use_the_butler_provider() {
        let registry = Registry::with_data_dir(None);
        registry.configure_discord_for_test();
        let mut butler = registry.find_butler("butler_dd").expect("dd butler");
        butler.provider = Provider::Codex;
        registry.upsert_butler(butler);
        let session = registry
            .ensure_butler_session("butler_dd")
            .expect("dd session");
        assert_eq!(session.provider, Provider::Codex);
        let reset = registry
            .reset_system_subsystem_session("backend")
            .expect("backend session");
        assert_eq!(reset.provider, Provider::Claude);
    }

    #[test]
    fn restore_preserves_a_codex_session_and_resume_by_default() {
        let registry = Registry::with_data_dir(None);
        let session = registry.insert_legacy_session_for_test(Provider::Codex, Some("thread-1"));
        registry.archive_session(&session.id).expect("archived");
        let restored = registry
            .restore_session(&session.id, None, false)
            .expect("restored");
        assert_eq!(restored.provider, Provider::Codex);
        assert_eq!(restored.status, SessionStatus::Active);
        assert_eq!(restored.provider_session_id.as_deref(), Some("thread-1"));

        let claude = registry.insert_legacy_session_for_test(Provider::Claude, Some("claude-1"));
        registry.archive_session(&claude.id).expect("archived");
        let kept = registry
            .restore_session(&claude.id, None, false)
            .expect("restored");
        assert_eq!(kept.provider_session_id.as_deref(), Some("claude-1"));
    }

    #[test]
    fn ensure_active_butler_session_record_carries_root_agent_id() {
        let registry = Registry::with_data_dir(None);
        let session = registry.ensure_active_butler_session();
        assert_eq!(session.root_agent_id.as_deref(), Some("butler_default"));
        let sessions_json = registry.list_sessions_json(false);
        let sessions: Vec<crate::model::Session> =
            serde_json::from_str(&sessions_json).expect("sessions json");
        let butler_sessions = sessions
            .iter()
            .filter(|session| session.kind == SessionKind::Butler)
            .count();
        assert_eq!(butler_sessions, 1);
    }

    #[test]
    fn manages_schedules_and_discord_routes() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("daily check"),
                instruction: String::from("check tasks"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        assert!(registry.list_schedules_json(false).contains("daily check"));

        let archived = registry
            .set_schedule_status(&schedule.id, ScheduleStatus::Archived)
            .expect("archive");
        assert_eq!(archived.status, ScheduleStatus::Archived);
        assert_eq!(registry.list_schedules_json(false), "[]");

        let route = registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("channel_a"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });
        assert_eq!(route.channel_id, "channel_a");
        assert!(registry.list_discord_routes_json().contains("channel_a"));
        assert!(registry.find_discord_route("channel_a").is_some());
    }

    /// 建一條測試用路由（可直接指定 last_seen / dead 標記，不必靠時鐘）。
    fn user_route(
        channel_id: &str,
        last_seen_ms: Option<u128>,
        dead_since_ms: Option<u128>,
    ) -> crate::model::DiscordRoute {
        crate::model::DiscordRoute {
            id: format!("ddroute_{channel_id}"),
            channel_id: String::from(channel_id),
            kind: DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(String::from("100000000000000001")),
            channel_name: None,
            created_at: 0,
            pinned_message_id: None,
            last_seen_ms,
            dead_since_ms,
            intake: false,
        }
    }

    #[test]
    fn multiple_routes_pick_the_most_recently_seen_channel() {
        let routes = vec![
            user_route("1700000000000000002", Some(1_000), None),
            user_route("1700000000000000009", None, None),
            user_route("1700000000000000003", Some(9_000), None),
            user_route("1700000000000000008", Some(5_000), None),
        ];
        let picked = super::pick_live_freshest_route(routes.iter()).expect("有活路由");
        assert_eq!(picked.channel_id, "1700000000000000003");
    }

    #[test]
    fn single_route_behaviour_is_unchanged() {
        let with_seen = vec![user_route("c-only", Some(42), None)];
        assert_eq!(
            super::pick_live_freshest_route(with_seen.iter())
                .expect("有路由")
                .channel_id,
            "c-only"
        );
        let without_seen = vec![user_route("c-only", None, None)];
        assert_eq!(
            super::pick_live_freshest_route(without_seen.iter())
                .expect("有路由")
                .channel_id,
            "c-only"
        );
    }

    #[test]
    fn routes_without_last_seen_fall_back_to_original_order() {
        let routes = vec![
            user_route("c-first", None, None),
            user_route("c-second", None, None),
            user_route("c-third", None, None),
        ];
        assert_eq!(
            super::pick_live_freshest_route(routes.iter())
                .expect("有路由")
                .channel_id,
            "c-first"
        );
    }

    #[test]
    fn dead_routes_are_never_picked_and_all_dead_resolves_to_none() {
        let routes = vec![
            user_route("c-dead-but-fresh", Some(9_999), Some(10_000)),
            user_route("c-live", Some(1), None),
        ];
        assert_eq!(
            super::pick_live_freshest_route(routes.iter())
                .expect("有活路由")
                .channel_id,
            "c-live"
        );

        let all_dead = vec![
            user_route("c-dead-1", Some(1), Some(2)),
            user_route("c-dead-2", Some(3), Some(4)),
        ];
        assert!(super::pick_live_freshest_route(all_dead.iter()).is_none());
    }

    #[test]
    fn inbound_message_updates_last_seen_so_delivery_follows_the_user() {
        let registry = Registry::with_data_dir(None);
        for channel in ["c-old", "c-current"] {
            registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        }
        assert_eq!(
            registry
                .find_user_discord_route("100000000000000001")
                .expect("有路由")
                .channel_id,
            "c-old"
        );

        assert!(registry.touch_discord_route_seen("c-current"));
        let touched = registry.find_discord_route("c-current").expect("有路由");
        assert!(touched.last_seen_ms.is_some(), "入站要寫下 last_seen");
        assert_eq!(
            registry
                .find_user_discord_route("100000000000000001")
                .expect("有路由")
                .channel_id,
            "c-current"
        );

        assert!(!registry.touch_discord_route_seen("c-unknown"));
    }

    #[test]
    fn marking_a_route_dead_excludes_it_and_inbound_revives_it() {
        let registry = Registry::with_data_dir(None);
        for channel in ["c-gone", "c-alive"] {
            registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        }

        assert!(registry.mark_discord_route_dead("c-gone"));
        assert!(!registry.mark_discord_route_dead("c-gone"));
        assert_eq!(
            registry
                .find_user_discord_route("100000000000000001")
                .expect("還有活路由")
                .channel_id,
            "c-alive"
        );

        assert!(registry.mark_discord_route_dead("c-alive"));
        assert!(
            registry
                .find_user_discord_route("100000000000000001")
                .is_none()
        );

        assert!(registry.touch_discord_route_seen("c-gone"));
        let revived = registry.find_discord_route("c-gone").expect("有路由");
        assert!(revived.dead_since_ms.is_none(), "入站要解除死亡標記");
        assert_eq!(
            registry
                .find_user_discord_route("100000000000000001")
                .expect("復活")
                .channel_id,
            "c-gone"
        );
    }

    #[test]
    fn butler_route_lookup_uses_the_same_freshness_rules() {
        let registry = Registry::with_data_dir(None);
        for channel in ["c-butler-old", "c-butler-new"] {
            registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::Butler,
                butler_id: Some(String::from("butler_default")),
                user_id: None,
                channel_name: None,
            });
        }
        assert_eq!(
            registry
                .find_butler_discord_route("butler_default")
                .expect("有路由")
                .channel_id,
            "c-butler-old"
        );
        assert!(registry.touch_discord_route_seen("c-butler-new"));
        assert_eq!(
            registry
                .find_butler_discord_route("butler_default")
                .expect("有路由")
                .channel_id,
            "c-butler-new"
        );
        assert!(registry.mark_discord_route_dead("c-butler-new"));
        assert_eq!(
            registry
                .find_butler_discord_route("butler_default")
                .expect("退回活的那條")
                .channel_id,
            "c-butler-old"
        );
    }

    #[test]
    fn legacy_registry_json_without_the_new_route_fields_still_loads() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-legacy-route-{}", now_ms()));
        fs::create_dir_all(&dir).expect("mkdir");
        let legacy = r#"{
            "sessions": [],
            "tasks": [],
            "butlers": [],
            "discordRoutes": [
                {
                    "id": "ddroute_legacy",
                    "channelId": "1700000000000000002",
                    "kind": "user",
                    "butlerId": null,
                    "userId": "100000000000000001",
                    "createdAt": 1750000000000
                }
            ]
        }"#;
        fs::write(dir.join("registry.json"), legacy).expect("write legacy registry");

        let registry = Registry::with_data_dir(Some(dir.clone()));
        let route = registry
            .find_user_discord_route("100000000000000001")
            .expect("舊路由要讀得出來");
        assert_eq!(route.channel_id, "1700000000000000002");
        assert!(route.last_seen_ms.is_none());
        assert!(route.dead_since_ms.is_none());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn due_schedule_fired_mechanically_creates_no_task_and_advances_next_run() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("daily check"),
                instruction: String::from("check tasks"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");

        assert!(registry.list_due_schedules().is_empty());
        assert!(registry.force_schedule_due(&schedule.id));
        let due = registry.list_due_schedules();
        assert_eq!(due.len(), 1);
        let fired = registry.mark_schedule_fired(&schedule.id).expect("fired");
        assert!(fired.last_run_at.is_some());
        assert!(fired.next_run_at.expect("next run") > now_ms());

        assert!(registry.list_tasks().is_empty());
        assert!(registry.list_due_schedules().is_empty());

        let schedules = registry.list_schedules_json(false);
        assert!(schedules.contains(&schedule.id));
        assert!(schedules.contains("nextRunAt"));
    }

    /// 建立排程時的首次觸發時間：cron 為下一個未來時點，interval 為 now + interval，一次性為立即。
    #[test]
    fn new_schedule_first_run_is_cron_aware_and_never_due_on_creation() {
        let registry = Registry::with_data_dir(None);

        let cron = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from("1730 提醒"),
                instruction: String::from("提醒：1730 到了"),
                interval_seconds: None,
                cron: Some(String::from("30 17 * * *")),
                deliver: None,
            })
            .expect("cron schedule");
        let now = now_ms();
        let cron_next = cron.next_run_at.expect("cron 排程要有 next_run_at");
        assert!(
            cron_next > now,
            "cron 首次觸發要在未來：next={cron_next} now={now}"
        );
        assert_ne!(cron_next, cron.created_at, "不得等於建立當下");
        assert_eq!(
            Some(cron_next),
            super::next_cron_run_at("30 17 * * *", cron.created_at)
        );
        let local_secs =
            (cron_next / 1000) as i64 + i64::from(crate::site_settings::utc_offset_min()) * 60;
        assert_eq!(local_secs % 86_400, 17 * 3600 + 30 * 60, "應對到當地 17:30");

        let interval = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from("每 10 分鐘"),
                instruction: String::from("..."),
                interval_seconds: Some(600),
                cron: None,
                deliver: None,
            })
            .expect("interval schedule");
        let interval_next = interval.next_run_at.expect("interval 排程要有 next_run_at");
        assert_eq!(interval_next, interval.created_at + 600 * 1000);

        let once = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from(SYSTEM_BUTLER_ID),
                title: String::from("馬上做一次"),
                instruction: String::from("..."),
                interval_seconds: None,
                cron: None,
                deliver: None,
            })
            .expect("one-shot schedule");
        assert_eq!(once.next_run_at, Some(once.created_at));

        let due: Vec<String> = registry
            .list_due_schedules()
            .into_iter()
            .map(|schedule| schedule.id)
            .collect();
        assert_eq!(due, vec![once.id.clone()], "只有一次性排程該立刻到期");
    }

    /// cron 無效或無解時建立排程失敗，且不留下任何排程。
    #[test]
    fn create_schedule_rejects_invalid_or_unsatisfiable_cron() {
        let registry = Registry::with_data_dir(None);
        for bad in ["not a cron", "0 9 * *", "0 99 * * *", "0 0 30 2 *"] {
            let err = registry
                .create_schedule(CreateSchedule {
                    butler_id: String::from(SYSTEM_BUTLER_ID),
                    title: String::from("壞運算式"),
                    instruction: String::from("..."),
                    interval_seconds: None,
                    cron: Some(String::from(bad)),
                    deliver: None,
                })
                .expect_err("invalid cron must fail the create");
            assert_eq!(err, super::RegistryError::InvalidCron, "cron={bad}");
        }
        assert!(registry.list_due_schedules().is_empty());
        assert_eq!(
            serde_json::from_str::<Vec<crate::model::ButlerSchedule>>(
                &registry.list_schedules_json(true)
            )
            .expect("parse")
            .len(),
            0
        );
    }

    /// 程式型排程建立時排到 now + interval；放行後立刻可跑第一次。
    #[test]
    fn script_schedule_first_run_is_deferred_but_approval_makes_it_due() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "coin poller");
        assert_eq!(
            schedule.next_run_at,
            Some(schedule.created_at + 3600 * 1000),
            "建立時就該排到 now + interval"
        );
        registry
            .set_script_review(&schedule.id, "approve", None)
            .expect("review applied");
        let due = registry.list_due_script_schedules();
        assert_eq!(due.len(), 1, "放行後立刻可跑第一次（既有語意不變）");
        assert_eq!(due[0].id, schedule.id);
    }

    #[test]
    fn create_schedule_stores_deliver_target() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("with deliver"),
                instruction: String::from("do it"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: Some(DeliverTarget {
                    platform: String::from("discord"),
                    chat_id: String::from("chan_1"),
                }),
            })
            .expect("schedule");
        assert_eq!(
            schedule.deliver,
            Some(DeliverTarget {
                platform: String::from("discord"),
                chat_id: String::from("chan_1"),
            })
        );
    }

    #[test]
    fn create_schedule_allows_platform_user_owner_without_butler_record() {
        let registry = Registry::with_data_dir(None);
        for owner in [
            "discord_user_100000000000000001",
            "telegram_user_12345",
            "web_user_abc",
        ] {
            let schedule = registry
                .create_schedule(CreateSchedule {
                    butler_id: String::from(owner),
                    title: String::from("platform user schedule"),
                    instruction: String::from("do it"),
                    interval_seconds: Some(300),
                    cron: None,
                    deliver: None,
                })
                .unwrap_or_else(|_| panic!("owner {owner} should be accepted"));
            assert_eq!(schedule.butler_id, owner);
        }
    }

    #[test]
    fn create_schedule_rejects_unknown_non_platform_owner() {
        let registry = Registry::with_data_dir(None);
        for bad in ["missing_butler", "discord_user_", "web_user_"] {
            let err = registry
                .create_schedule(CreateSchedule {
                    butler_id: String::from(bad),
                    title: String::from("bad owner"),
                    instruction: String::from("x"),
                    interval_seconds: Some(60),
                    cron: None,
                    deliver: None,
                })
                .expect_err("unknown non-platform owner should be rejected");
            assert_eq!(err, super::RegistryError::ButlerNotFound, "bad={bad}");
        }
    }

    fn make_script_schedule(registry: &Registry, title: &str) -> super::ButlerSchedule {
        registry
            .create_script_schedule(CreateScriptSchedule {
                butler_id: String::from("butler_default"),
                title: String::from(title),
                instruction: String::from("purpose"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
                timeout_seconds: None,
                runtime: ScriptRuntime::Node,
            })
            .expect("script schedule")
    }

    #[test]
    fn create_script_schedule_is_pending_review_and_not_enqueued() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "coin watcher");
        assert_eq!(schedule.kind, ScheduleKind::Script);
        assert_eq!(schedule.status, ScheduleStatus::PendingReview);
        assert!(schedule.script.is_some());

        assert!(registry.list_tasks().is_empty());
        assert!(registry.mark_schedule_fired(&schedule.id).is_none());
        assert!(registry.list_due_script_schedules().is_empty());
    }

    #[test]
    fn set_script_review_approve_activates_and_becomes_due() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "approve me");
        let approved = registry
            .set_script_review(&schedule.id, "approve", Some(String::from("looks safe")))
            .expect("review applied");
        assert_eq!(approved.status, ScheduleStatus::Active);
        assert_eq!(approved.review_verdict.as_deref(), Some("approve"));
        assert_eq!(approved.review_notes.as_deref(), Some("looks safe"));
        let due = registry.list_due_script_schedules();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id, schedule.id);
    }

    #[test]
    fn set_script_review_reject_archives() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "reject me");
        let rejected = registry
            .set_script_review(
                &schedule.id,
                "reject",
                Some(String::from("R4 exfiltration")),
            )
            .expect("review applied");
        assert_eq!(rejected.status, ScheduleStatus::Archived);
        assert_eq!(rejected.review_verdict.as_deref(), Some("reject"));
        assert!(rejected.archived_at.is_some());
        assert!(registry.list_due_script_schedules().is_empty());
    }

    #[test]
    fn record_script_run_result_counts_and_resets_failures() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "flappy");
        for expected in 1..=3u32 {
            let updated = registry
                .record_script_run_result(&schedule.id, "failed", Some(String::from("boom")), true)
                .expect("recorded");
            assert_eq!(updated.consecutive_failures, expected);
            assert_eq!(updated.last_run_status.as_deref(), Some("failed"));
        }
        let ok = registry
            .record_script_run_result(&schedule.id, "changed", Some(String::from("hi")), false)
            .expect("recorded");
        assert_eq!(ok.consecutive_failures, 0);
        assert_eq!(ok.last_run_status.as_deref(), Some("changed"));
        assert_eq!(ok.last_run_output.as_deref(), Some("hi"));
    }

    #[test]
    fn pause_and_advance_script_schedule() {
        let registry = Registry::with_data_dir(None);
        let schedule = make_script_schedule(&registry, "pausable");
        registry.set_script_review(&schedule.id, "approve", None);
        let paused = registry
            .pause_script_schedule(&schedule.id)
            .expect("paused");
        assert_eq!(paused.status, ScheduleStatus::Paused);
        assert!(registry.list_due_script_schedules().is_empty());
        let advanced = registry
            .advance_script_schedule(&schedule.id)
            .expect("advanced");
        assert!(advanced.next_run_at.unwrap() > now_ms());
    }

    #[test]
    fn butler_schedules_unaffected_by_script_kind_skip() {
        let registry = Registry::with_data_dir(None);
        let butler = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("normal butler schedule"),
                instruction: String::from("do it"),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        assert_eq!(butler.kind, ScheduleKind::Butler);
        assert_eq!(butler.status, ScheduleStatus::Active);
        let fired = registry.mark_schedule_fired(&butler.id).expect("fired");
        assert!(fired.title.contains("normal butler schedule"));
        assert!(registry.list_tasks().is_empty());
    }

    #[test]
    fn publish_tool_inserts_v1_then_bumps_and_dedupes() {
        let registry = Registry::with_data_dir(None);
        let rec = CatalogRecord {
            tool_name: String::from("weather"),
            purpose: String::from("查天氣"),
            author_identity: None,
            source_job_id: String::from("job_1"),
            script_ref: String::from("factory/catalog/weather/run.js"),
            version: 1,
            review_status: String::from("approved"),
            created_at: 100,
        };
        let published = registry.publish_tool(rec.clone());
        assert_eq!(published.version, 1);
        assert_eq!(registry.list_catalog_tools().len(), 1);

        let published2 = registry.publish_tool(rec);
        assert_eq!(published2.version, 2);
        let all = registry.list_catalog_tools();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].version, 2);
    }

    #[test]
    fn legacy_factory_data_still_loads_and_survives_resave() {
        let dir = std::env::temp_dir().join(format!("clitalk-factory-legacy-{}", now_ms()));
        {
            let registry = Registry::with_data_dir(Some(dir.clone()));
            registry.publish_tool(CatalogRecord {
                tool_name: String::from("fx_rate"),
                purpose: String::from("匯率"),
                author_identity: Some(String::from("discord_user_9")),
                source_job_id: String::from("job_1"),
                script_ref: String::from("factory/catalog/fx_rate/run.js"),
                version: 1,
                review_status: String::from("approved"),
                created_at: 200,
            });
        }
        let path = dir.join("registry.json");
        let raw = fs::read_to_string(&path).expect("registry.json");
        let mut value: serde_json::Value = serde_json::from_str(&raw).expect("json");
        assert!(
            value.get("toolFactoryJobs").is_none(),
            "沒有舊工作就不寫這欄"
        );
        let legacy_job = serde_json::json!({
            "uuid": "job_legacy",
            "requirement": "舊工作",
            "status": "screening",
            "flagA": true,
            "createdAt": 1,
            "updatedAt": 2,
        });
        value["toolFactoryJobs"] = serde_json::json!([legacy_job.clone()]);
        fs::write(&path, serde_json::to_string(&value).unwrap()).expect("write legacy");

        let reloaded = Registry::with_data_dir(Some(dir.clone()));
        let tools = reloaded.list_catalog_tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "fx_rate");
        reloaded.publish_tool(CatalogRecord {
            tool_name: String::from("other"),
            purpose: String::from("其他"),
            author_identity: None,
            source_job_id: String::from("job_2"),
            script_ref: String::from("factory/catalog/other/run.js"),
            version: 1,
            review_status: String::from("approved"),
            created_at: 300,
        });
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("registry.json")).expect("json");
        assert_eq!(saved["toolFactoryJobs"], serde_json::json!([legacy_job]));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn llm_fallback_configuration_survives_reload() {
        let dir = std::env::temp_dir().join(format!("clitalk-llm-fallback-{}", now_ms()));
        let _ = fs::remove_dir_all(&dir);
        {
            let registry = Registry::with_data_dir(Some(dir.clone()));
            registry.update_llm_sources(|state| {
                state.fallback_order =
                    vec![String::from("acct-claude-a"), String::from("acct-codex-a")];
                state
                    .fallback_overrides
                    .insert(String::from("claude"), false);
                true
            });
        }

        let reloaded = Registry::with_data_dir(Some(dir.clone())).llm_sources_state();

        assert_eq!(
            reloaded.fallback_order,
            vec!["acct-claude-a", "acct-codex-a"]
        );
        assert_eq!(reloaded.fallback_overrides.get("claude"), Some(&false));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn set_schedule_deliver_sets_and_clears() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("deliver toggle"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        assert_eq!(schedule.deliver, None);

        let target = DeliverTarget {
            platform: String::from("telegram"),
            chat_id: String::from("chat_9"),
        };
        let updated = registry
            .set_schedule_deliver(&schedule.id, Some(target.clone()))
            .expect("set deliver");
        assert_eq!(updated.deliver, Some(target));

        let cleared = registry
            .set_schedule_deliver(&schedule.id, None)
            .expect("clear deliver");
        assert_eq!(cleared.deliver, None);

        assert!(
            registry
                .set_schedule_deliver("sched_missing", None)
                .is_none()
        );
    }

    #[test]
    fn set_schedule_delivery_result_records_and_clears_error() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("delivery result"),
                instruction: String::from("..."),
                interval_seconds: Some(3600),
                cron: None,
                deliver: None,
            })
            .expect("schedule");

        let failed = registry
            .set_schedule_delivery_result(&schedule.id, Some(String::from("boom")))
            .expect("record failure");
        assert_eq!(failed.last_delivery_error.as_deref(), Some("boom"));
        assert!(failed.last_delivery_error_at.is_some());

        let cleared = registry
            .set_schedule_delivery_result(&schedule.id, None)
            .expect("clear on success");
        assert_eq!(cleared.last_delivery_error, None);
        assert_eq!(cleared.last_delivery_error_at, None);

        assert!(
            registry
                .set_schedule_delivery_result("sched_missing", None)
                .is_none()
        );
    }

    #[test]
    fn backend_restart_self_check_completion_archives_linked_butler_session() {
        let registry = Registry::with_data_dir(None);
        let session = registry
            .ensure_butler_session("butler_default")
            .expect("system session");
        let task = registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("restart self-check"),
                description: String::from("check after restart"),
                session_id: Some(session.id.clone()),
                requested_by: Some(String::from("backend-restart")),
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("self-check task");

        let completed = registry
            .complete_task(&task.id, Some(String::from("self-check ok")))
            .expect("completed task");

        assert_eq!(completed.status, TaskStatus::Archived);
        let archived = registry.find_session(&session.id).expect("session");
        assert_eq!(archived.status, SessionStatus::Archived);
        assert!(archived.completed_at.is_some());
        assert!(archived.archived_at.is_some());
    }

    #[test]
    fn non_butler_session_alias_is_derived_from_first_user_message() {
        let registry = Registry::with_data_dir(None);
        let session = registry.create_session(CreateSession {
            name: String::from("AliasProject project session"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("."),
            subsystem: None,
        });

        let renamed = registry
            .auto_alias_session_from_text(&session.id, "請幫我整理資料庫狀況並分類")
            .expect("renamed session");

        assert_eq!(renamed.name, "請幫我整理資料庫狀況並分類");
    }

    #[test]
    fn butler_session_alias_is_not_changed_from_user_message() {
        let registry = Registry::with_data_dir(None);
        let session = registry
            .ensure_butler_session("butler_default")
            .expect("butler session");

        let unchanged = registry
            .auto_alias_session_from_text(&session.id, "不要改系統管家名稱")
            .expect("unchanged session");

        assert_eq!(unchanged.name, session.name);
    }

    #[test]
    fn fresh_schedule_defaults_judgment_mode_off() {
        let registry = Registry::with_data_dir(None);
        let schedule = registry
            .create_schedule(CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("daily ping"),
                instruction: String::from("ping"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");
        assert_eq!(schedule.judgment_mode, ScheduleJudgmentMode::Off);
    }

    /// 測試輔助：組一份兩個啟用 skill 的 registry (dispatch-helper / semantic-memory)。
    fn registry_with_two_enabled_skills() -> Registry {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![
            crate::model::ImportedSkill {
                name: String::from("dispatch-helper"),
                description: String::from("dispatch"),
                content: String::from("dispatch content"),
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("semantic-memory"),
                description: String::from("semantic"),
                content: String::from("semantic content"),
                ..Default::default()
            },
        ]);
        registry
    }

    /// 自訂模式（use_global_tools=false）的測試 butler，帶 skills 白名單。
    fn custom_butler_with_skills(skills: Vec<String>) -> crate::model::Butler {
        crate::model::Butler {
            id: String::from("butler_test"),
            nick: String::from("測"),
            kind: ButlerKind::System,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills,
            mcps: Vec::new(),
            use_global_tools: false,
            builtin_tools: Vec::new(),
            created_at: 0,
        }
    }

    /// 吃全域（use_global_tools=true）的測試 butler。
    fn global_butler() -> crate::model::Butler {
        crate::model::Butler {
            id: String::from("butler_global"),
            nick: String::from("測"),
            kind: ButlerKind::System,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills: vec![String::from("dispatch-helper")],
            mcps: vec![String::from("ignored-mcp")],
            use_global_tools: true,
            builtin_tools: vec![String::from("ignored-tool")],
            created_at: 0,
        }
    }

    #[test]
    fn enabled_skills_for_butler_use_global_returns_all_enabled() {
        let registry = registry_with_two_enabled_skills();
        let butler = global_butler();

        let all = registry.enabled_imported_skills();
        let filtered = registry.enabled_imported_skills_for_butler(&butler);

        assert_eq!(filtered.len(), all.len());
        let mut a: Vec<String> = all.iter().map(|s| s.name.clone()).collect();
        let mut b: Vec<String> = filtered.iter().map(|s| s.name.clone()).collect();
        a.sort();
        b.sort();
        assert_eq!(a, b);
    }

    #[test]
    fn enabled_skills_for_butler_custom_filters_by_name() {
        let registry = registry_with_two_enabled_skills();
        let butler = custom_butler_with_skills(vec![String::from("dispatch-helper")]);

        let filtered = registry.enabled_imported_skills_for_butler(&butler);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "dispatch-helper");
    }

    #[test]
    fn enabled_skills_for_butler_custom_silently_ignores_unknown_names() {
        let registry = registry_with_two_enabled_skills();
        let butler = custom_butler_with_skills(vec![
            String::from("dispatch-helper"),
            String::from("nonexistent"),
        ]);

        let filtered = registry.enabled_imported_skills_for_butler(&butler);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "dispatch-helper");
    }

    #[test]
    fn enabled_skills_for_butler_custom_can_select_globally_disabled() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![ImportedSkill {
            name: String::from("globally-off"),
            description: String::from("off"),
            content: String::from("content"),
            enabled: false,
            ..Default::default()
        }]);
        assert!(registry.enabled_imported_skills().is_empty());
        let butler = custom_butler_with_skills(vec![String::from("globally-off")]);
        let filtered = registry.enabled_imported_skills_for_butler(&butler);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "globally-off");
    }

    #[test]
    fn enabled_skills_for_butler_custom_still_excludes_quarantined() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![ImportedSkill {
            name: String::from("danger"),
            description: String::from("d"),
            content: String::from("content"),
            quarantined: true,
            quarantine_reason: Some(String::from("unsafe")),
            ..Default::default()
        }]);
        let butler = custom_butler_with_skills(vec![String::from("danger")]);
        assert!(
            registry
                .enabled_imported_skills_for_butler(&butler)
                .is_empty()
        );
    }

    /// 舊 `registry.json`（技能沒有 `ownerAgentId` 欄位）載入後，所有技能視為共用技能，每個 agent 都拿得到。
    #[test]
    fn legacy_registry_json_skills_stay_shared_for_every_agent() {
        let raw = r#"[
            {"name":"legacy-a","description":"a","kind":"prompt","content":"body a",
             "enabled":true,"quarantined":false,"quarantineReason":null,"sourcePath":null,
             "createdAt":1,"updatedAt":1},
            {"name":"legacy-b","description":"b","kind":"prompt","content":"body b",
             "enabled":true,"quarantined":false,"quarantineReason":null,"sourcePath":null,
             "createdAt":1,"updatedAt":1}
        ]"#;
        let skills: Vec<ImportedSkill> = serde_json::from_str(raw).expect("legacy skills load");
        assert!(skills.iter().all(|skill| skill.owner_agent_id.is_none()));
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(skills);

        for viewer in [None, Some("discord_user_1"), Some("butler_default")] {
            let mut names: Vec<String> = registry
                .enabled_imported_skills_for_agent(viewer)
                .into_iter()
                .map(|skill| skill.name)
                .collect();
            names.sort();
            assert_eq!(names, vec!["legacy-a", "legacy-b"], "viewer={viewer:?}");
        }
        assert_eq!(
            registry.enabled_imported_skills().len(),
            registry.enabled_imported_skills_for_agent(None).len()
        );
    }

    /// A 的個人技能只進 A 的 profile，B 看不到；共用技能兩者都拿得到。
    #[test]
    fn personal_skill_reaches_only_its_owner() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![
            ImportedSkill {
                name: String::from("shared-one"),
                description: String::from("shared"),
                content: String::from("shared body"),
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("a-private"),
                description: String::from("A 的"),
                content: String::from("a body"),
                owner_agent_id: Some(String::from("discord_user_a")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("b-private"),
                description: String::from("B 的"),
                content: String::from("b body"),
                owner_agent_id: Some(String::from("telegram_user_b")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
        ]);

        let names = |viewer: Option<&str>| {
            let mut out: Vec<String> = registry
                .enabled_imported_skills_for_agent(viewer)
                .into_iter()
                .map(|skill| skill.name)
                .collect();
            out.sort();
            out
        };
        assert_eq!(
            names(Some("discord_user_a")),
            vec!["a-private", "shared-one"]
        );
        assert_eq!(
            names(Some("telegram_user_b")),
            vec!["b-private", "shared-one"]
        );
        assert_eq!(names(None), vec!["shared-one"]);
    }

    /// 全域模式與自訂白名單模式都只給共用技能加自己的個人技能。
    #[test]
    fn personal_skill_filter_applies_to_both_butler_branches() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![
            ImportedSkill {
                name: String::from("shared-one"),
                content: String::from("shared body"),
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("mine"),
                content: String::from("mine body"),
                owner_agent_id: Some(String::from("butler_test")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("theirs"),
                content: String::from("theirs body"),
                owner_agent_id: Some(String::from("discord_user_other")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
        ]);

        let mut global = global_butler();
        global.id = String::from("butler_test");
        let mut names: Vec<String> = registry
            .enabled_imported_skills_for_butler(&global)
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["mine", "shared-one"]);

        let custom =
            custom_butler_with_skills(vec![String::from("shared-one"), String::from("theirs")]);
        assert_eq!(custom.id, "butler_test");
        let mut names: Vec<String> = registry
            .enabled_imported_skills_for_butler(&custom)
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        names.sort();
        assert_eq!(names, vec!["mine", "shared-one"]);
    }

    /// 個人技能寫入撞到共用技能或別人的個人技能時回 Err，且不改動任何資料。
    #[test]
    fn upsert_personal_skill_refuses_shared_and_foreign_names() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_skills(vec![
            ImportedSkill {
                name: String::from("shared-one"),
                content: String::from("original shared body"),
                ..Default::default()
            },
            ImportedSkill {
                name: String::from("theirs"),
                content: String::from("original theirs body"),
                owner_agent_id: Some(String::from("discord_user_other")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
        ]);

        let err = registry
            .upsert_personal_skill(
                "discord_user_me",
                String::from("shared-one"),
                String::from("hijack"),
                String::from("prompt"),
                String::from("hijacked body"),
            )
            .expect_err("shared name must be refused");
        assert!(err.contains("不屬於你"), "{err}");
        assert!(
            registry
                .upsert_personal_skill(
                    "discord_user_me",
                    String::from("theirs"),
                    String::from("hijack"),
                    String::from("prompt"),
                    String::from("hijacked body"),
                )
                .is_err()
        );
        assert_eq!(
            registry.find_imported_skill("shared-one").unwrap().content,
            "original shared body"
        );
        assert_eq!(
            registry.find_imported_skill("theirs").unwrap().content,
            "original theirs body"
        );

        let mine = registry
            .upsert_personal_skill(
                "discord_user_me",
                String::from("mine"),
                String::from("我的"),
                String::from("prompt"),
                String::from("mine body"),
            )
            .expect("own skill");
        assert_eq!(mine.owner_agent_id.as_deref(), Some("discord_user_me"));
        assert_eq!(mine.created_by, crate::model::SkillOrigin::Agent);
        let updated = registry
            .upsert_personal_skill(
                "discord_user_me",
                String::from("mine"),
                String::from("我的 v2"),
                String::from("prompt"),
                String::from("mine body v2"),
            )
            .expect("own update");
        assert_eq!(updated.content, "mine body v2");
        assert_eq!(updated.owner_agent_id.as_deref(), Some("discord_user_me"));
    }

    /// 版本化種子只更新自種下後未被人改過的種子技能；使用者改過的不動。
    #[test]
    fn refresh_seed_skill_content_respects_user_edits() {
        let registry = Registry::with_data_dir(None);
        registry.add_imported_skill_if_missing(
            String::from("seeded"),
            String::from("old desc"),
            String::from("prompt"),
            String::from("old body"),
        );
        assert_eq!(
            registry.refresh_seed_skill_content("seeded", "new desc", "agent", "new body"),
            Some(SeedSkillSync::Updated)
        );
        let refreshed = registry.find_imported_skill("seeded").unwrap();
        assert_eq!(refreshed.content, "new body");
        assert_eq!(refreshed.description, "new desc");
        assert_eq!(refreshed.kind, "agent", "kind 也跟著種子同步");
        assert_eq!(
            registry.refresh_seed_skill_content("seeded", "newer desc", "agent", "newer body"),
            Some(SeedSkillSync::Updated)
        );
        assert_eq!(
            registry.refresh_seed_skill_content("seeded", "newer desc", "agent", "newer body"),
            None
        );

        registry.upsert_imported_skill(
            String::from("seeded"),
            String::from("owner desc"),
            String::from("agent"),
            String::from("owner edited body"),
            None,
            crate::model::SkillOrigin::Seed,
        );
        assert_eq!(
            registry.refresh_seed_skill_content("seeded", "seed desc", "agent", "seed body v3"),
            Some(SeedSkillSync::KeptEdited)
        );
        assert_eq!(
            registry.find_imported_skill("seeded").unwrap().content,
            "owner edited body"
        );

        registry.upsert_imported_skill(
            String::from("agent-made"),
            String::from("d"),
            String::from("prompt"),
            String::from("agent body"),
            None,
            crate::model::SkillOrigin::Agent,
        );
        assert_eq!(
            registry.refresh_seed_skill_content("agent-made", "d", "prompt", "seed body"),
            None
        );
    }

    /// 沒有 hash 的舊種子紀錄：內容與新版相同就補記 hash，不同就當成改過、保留不動。
    #[test]
    fn legacy_seed_without_hash_is_kept_unless_identical() {
        let registry = Registry::with_data_dir(None);
        let legacy = |name: &str, content: &str| crate::model::ImportedSkill {
            name: name.to_string(),
            description: String::from("d"),
            content: content.to_string(),
            created_at: Some(1),
            updated_at: Some(1),
            created_by: crate::model::SkillOrigin::Seed,
            ..Default::default()
        };
        registry
            .replace_imported_skills(vec![legacy("same", "body"), legacy("differs", "old body")]);
        assert_eq!(
            registry.refresh_seed_skill_content("same", "d", "prompt", "body"),
            None
        );
        assert_eq!(
            registry.refresh_seed_skill_content("differs", "d", "prompt", "body"),
            Some(SeedSkillSync::KeptEdited)
        );
        assert_eq!(
            registry.retire_seed_skill("same"),
            Some(SeedSkillRetirement::Removed),
            "補記 hash 之後，沒改過的就能照常收掉"
        );
        assert_eq!(
            registry.find_imported_skill("differs").unwrap().content,
            "old body"
        );
        assert_eq!(
            registry.retire_seed_skill("differs"),
            Some(SeedSkillRetirement::Disabled),
            "沒有 hash 的舊紀錄只停用、不刪"
        );
        assert!(registry.find_imported_skill("differs").is_some());
    }

    /// 刪掉的種子技能記 tombstone，不再種回；刪掉非種子技能不記。
    #[test]
    fn removed_seed_skill_leaves_a_tombstone_and_is_not_reseeded() {
        let registry = Registry::with_data_dir(None);
        let seed = || {
            registry.add_imported_skill_if_missing(
                String::from("seeded"),
                String::from("d"),
                String::from("prompt"),
                String::from("body"),
            )
        };
        assert!(seed().is_some());
        assert!(registry.remove_imported_skill("seeded"));
        assert_eq!(
            registry.seed_skill_tombstones(),
            vec![String::from("seeded")]
        );
        assert!(seed().is_none(), "刪過的種子不能長回來");
        assert!(registry.find_imported_skill("seeded").is_none());

        registry.upsert_imported_skill(
            String::from("mine"),
            String::from("d"),
            String::from("prompt"),
            String::from("body"),
            None,
            crate::model::SkillOrigin::User,
        );
        assert!(registry.remove_imported_skill("mine"));
        assert_eq!(
            registry.seed_skill_tombstones(),
            vec![String::from("seeded")]
        );
    }

    #[test]
    fn enabled_mcps_for_butler_global_vs_custom() {
        let registry = Registry::with_data_dir(None);
        registry.replace_imported_mcps(vec![
            ImportedMcpServer {
                name: String::from("on-globally"),
                transport: crate::model::McpTransport::Stdio,
                command: String::from("node"),
                args: Vec::new(),
                env: BTreeMap::new(),
                url: None,
                source_path: None,
                enabled: true,
            },
            ImportedMcpServer {
                name: String::from("off-globally"),
                transport: crate::model::McpTransport::Stdio,
                command: String::from("node"),
                args: Vec::new(),
                env: BTreeMap::new(),
                url: None,
                source_path: None,
                enabled: false,
            },
        ]);

        let global = global_butler();
        let global_view = registry.enabled_imported_mcps_for_butler(&global);
        assert_eq!(global_view.len(), 1);
        assert_eq!(global_view[0].name, "on-globally");

        let mut custom = custom_butler_with_skills(Vec::new());
        custom.mcps = vec![String::from("off-globally")];
        let custom_view = registry.enabled_imported_mcps_for_butler(&custom);
        assert_eq!(custom_view.len(), 1);
        assert_eq!(custom_view[0].name, "off-globally");
    }

    #[test]
    fn builtin_tool_enabled_for_butler_global_vs_custom() {
        let registry = Registry::with_data_dir(None);
        let sample = crate::mcp_bridge::list_mcp_tools()[0].name.clone();

        let global = global_butler();
        assert!(registry.builtin_tool_enabled_for_butler(&global, &sample));
        registry.set_builtin_tool_enabled(&sample, false);
        assert!(!registry.builtin_tool_enabled_for_butler(&global, &sample));

        let mut custom = custom_butler_with_skills(Vec::new());
        custom.builtin_tools = vec![sample.clone()];
        assert!(registry.builtin_tool_enabled_for_butler(&custom, &sample));
        custom.builtin_tools = Vec::new();
        assert!(!registry.builtin_tool_enabled_for_butler(&custom, &sample));
    }

    /// 順序 last-write-wins：N 次順序變更後，用同目錄第二個 Registry 重載，應精確反映最終狀態。
    #[test]
    fn b2_sequential_mutations_last_write_wins_on_reload() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-b2-seq-{}", now_ms()));
        let _ = fs::remove_dir_all(&dir);
        let registry = Registry::with_data_dir(Some(dir.clone()));

        let mut butler = registry
            .find_butler(SYSTEM_BUTLER_ID)
            .expect("system butler");
        for provider in [
            Provider::Codex,
            Provider::Claude,
            Provider::Codex,
            Provider::Claude,
        ] {
            butler.provider = provider;
            registry.upsert_butler(butler.clone());
        }

        let loaded = Registry::with_data_dir(Some(dir.clone()));
        let loaded_butler = loaded.find_butler(SYSTEM_BUTLER_ID).expect("loaded butler");
        assert_eq!(loaded_butler.provider, Provider::Claude);

        let _ = fs::remove_dir_all(dir);
    }

    /// 多執行緒 smoke：8 條執行緒各建一個唯一名稱的 session，join 後從磁碟重載，
    /// 8 個都在且 JSON 可解析；只斷言集合成員，不斷言順序。
    #[test]
    fn b2_threaded_writes_all_persist_and_json_parses() {
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("clitalk-rust-b2-thread-{}", now_ms()));
        let _ = fs::remove_dir_all(&dir);
        let registry = Arc::new(Registry::with_data_dir(Some(dir.clone())));

        let mut handles = Vec::new();
        for i in 0..8 {
            let reg = Arc::clone(&registry);
            handles.push(std::thread::spawn(move || {
                reg.create_session(CreateSession {
                    name: format!("sess-{i}"),
                    provider: Provider::Claude,
                    kind: SessionKind::Butler,
                    cwd: String::from("."),
                    subsystem: None,
                });
            }));
        }
        for h in handles {
            h.join().expect("thread joined");
        }

        let path = dir.join("registry.json");
        let raw = fs::read_to_string(&path).expect("registry.json readable");
        let _: super::RegistryInner = serde_json::from_str(&raw).expect("valid json");

        let loaded = Registry::with_data_dir(Some(dir.clone()));
        let names: std::collections::HashSet<String> = loaded
            .list_sessions(true)
            .into_iter()
            .map(|s| s.name)
            .collect();
        for i in 0..8 {
            assert!(names.contains(&format!("sess-{i}")), "missing sess-{i}");
        }

        let _ = fs::remove_dir_all(dir);
    }

    /// 過期寫入守衛：直接以世代 2、再以世代 1 呼叫 write_snapshot，
    /// 最終檔案內容必須是世代 2（較舊的世代 1 被丟棄，不覆蓋較新內容）。
    #[test]
    fn b2_stale_write_snapshot_is_skipped() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-b2-stale-{}", now_ms()));
        let _ = fs::remove_dir_all(&dir);
        let registry = Registry::with_data_dir(Some(dir.clone()));
        let path = dir.join("registry.json");

        registry
            .write_snapshot(Some((2, String::from("GEN-TWO"))))
            .expect("write gen 2");
        assert_eq!(fs::read_to_string(&path).unwrap(), "GEN-TWO");

        registry
            .write_snapshot(Some((1, String::from("GEN-ONE"))))
            .expect("write gen 1 (skipped)");
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "GEN-TWO",
            "stale gen-1 write must not clobber newer gen-2"
        );

        let _ = fs::remove_dir_all(dir);
    }

    fn add_failover_test_source(registry: &Registry, id: &str, provider: &str) {
        registry.update_llm_sources(|state| {
            state.sources.push(crate::llm_sources::LlmSource {
                id: id.to_string(),
                provider: provider.to_string(),
                kind: String::from(crate::llm_sources::KIND_ACCOUNT),
                label: id.to_string(),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: Default::default(),
                created_at: 1,
                updated_at: 1,
            });
            true
        });
    }

    #[test]
    fn failover_sibling_archives_only_target_and_clears_provider_thread() {
        let registry = Registry::with_data_dir(None);
        add_failover_test_source(&registry, "codex-account-b", "codex");
        let target = registry.create_session(CreateSession {
            name: String::from("target"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("D:/target"),
            subsystem: None,
        });
        registry.update_session_provider_session_id(&target.id, String::from("claude-thread"));
        let other = registry.create_session(CreateSession {
            name: String::from("other"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("D:/other"),
            subsystem: None,
        });

        let sibling = registry
            .create_failover_sibling_session(
                &target.id,
                Provider::Codex,
                String::from("codex-account-b"),
            )
            .expect("sibling");

        assert_ne!(sibling.id, target.id);
        assert_eq!(sibling.provider, Provider::Codex);
        assert_eq!(sibling.source_id.as_deref(), Some("codex-account-b"));
        assert!(sibling.provider_session_id.is_none());
        assert_eq!(sibling.cwd, target.cwd);
        assert_eq!(sibling.kind, target.kind);
        let rows = registry.list_sessions(true);
        assert_eq!(
            rows.iter().find(|row| row.id == target.id).unwrap().status,
            SessionStatus::Archived
        );
        assert_eq!(
            rows.iter().find(|row| row.id == other.id).unwrap().status,
            SessionStatus::Active
        );
    }

    #[test]
    fn failover_history_links_persist_and_reject_different_workspaces() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-history-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let registry = Registry::with_data_dir(Some(dir.clone()));
        let old = registry.create_session(CreateSession {
            name: String::from("same name"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("D:/mine"),
            subsystem: None,
        });
        let other = registry.create_session(CreateSession {
            name: String::from("same name"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("D:/other"),
            subsystem: None,
        });
        registry.archive_session_with_title(&other.id, other.name.clone());
        let new = registry
            .create_failover_sibling_session(&old.id, Provider::Codex, String::from("codex"))
            .unwrap();
        assert_eq!(registry.failover_predecessor(&new).unwrap().id, old.id);
        let rows: serde_json::Value =
            serde_json::from_str(&registry.list_sessions_json(true)).unwrap();
        assert_eq!(
            rows.as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == new.id)
                .unwrap()["failoverPredecessorId"],
            old.id
        );
        drop(registry);
        let registry = Registry::with_data_dir(Some(dir.clone()));
        assert_eq!(registry.failover_predecessor(&new).unwrap().id, old.id);
        registry.lock_inner().session_predecessors.clear();
        assert_eq!(
            registry.failover_predecessor(&new).unwrap().id,
            old.id,
            "old-release timestamp link"
        );
        registry
            .lock_inner()
            .session_predecessors
            .insert(new.id.clone(), other.id);
        assert!(
            registry.failover_predecessor(&new).is_none(),
            "workspace boundary"
        );
        drop(registry);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failover_legacy_binding_is_in_place_without_resume_and_sibling_with_resume() {
        let registry = Registry::with_data_dir(None);
        add_failover_test_source(&registry, "claude-account-a", "claude");
        add_failover_test_source(&registry, "codex-account-a", "codex");
        let clean = registry.create_session(CreateSession {
            name: String::from("clean"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("."),
            subsystem: None,
        });
        let bound = registry
            .bind_legacy_session_source(
                &clean.id,
                Provider::Claude,
                String::from("claude-account-a"),
            )
            .expect("bind in place");
        assert_eq!(bound.id, clean.id);
        assert_eq!(bound.source_id.as_deref(), Some("claude-account-a"));

        let resumed = registry.create_session(CreateSession {
            name: String::from("resumed"),
            provider: Provider::Claude,
            kind: SessionKind::Legacy,
            cwd: String::from("D:/resume"),
            subsystem: None,
        });
        registry.update_session_provider_session_id(&resumed.id, String::from("old-thread"));
        let migrated = registry
            .bind_legacy_session_source(
                &resumed.id,
                Provider::Codex,
                String::from("codex-account-a"),
            )
            .expect("safe sibling migration");
        assert_ne!(migrated.id, resumed.id);
        assert_eq!(migrated.provider, Provider::Codex);
        assert_eq!(migrated.source_id.as_deref(), Some("codex-account-a"));
        assert!(migrated.provider_session_id.is_none());
        assert_eq!(
            registry.find_session(&resumed.id).unwrap().status,
            SessionStatus::Archived
        );
    }
}

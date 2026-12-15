use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{PermissionPolicy, RuntimeConfig};
use crate::discord_telemetry::{DiscordHealth, DiscordTelemetry};
use crate::maintenance::MaintenanceReport;
use crate::registry::Registry;
use crate::runtime_loop::RuntimeLoop;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Event {
    pub id: u64,
    pub kind: String,
    pub text: String,
    pub timestamp_ms: u128,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentEvent {
    pub id: u64,
    pub session_id: String,
    pub agent_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Value>,
    pub timestamp_ms: u128,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UiRequest {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub message: String,
    pub options: Vec<String>,
    pub status: String,
    pub response: Option<String>,
    pub created_at: u128,
    pub resolved_at: Option<u128>,
}

/// 一回合注入的記憶快照（注入當下的身分與記憶 id 清單）。
#[derive(Clone, Debug)]
pub struct PendingInject {
    pub identity: String,
    pub memory_ids: Vec<String>,
}

/// 一條 WS 連線的推播範圍：`God` 收全量事件，`Member` 只收自己 session 的事件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WsPrincipal {
    God,
    Member {
        session_id: String,
        agent_id: String,
    },
}

/// 一則 broadcast 訊息是否屬於某成員的 session。
/// 從訊息 JSON 收集所有 session 參照（`sessionId` / `agentEvent(s).sessionId` / `session.id`）與
/// root agent 參照（`session.rootAgentId`），命中該成員的 session_id 或 agent_id 才可見；
/// 找不到任何參照時不可見。
pub fn event_visible_to_member(
    message: &str,
    member_session_id: &str,
    member_agent_id: &str,
) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(message) else {
        return false;
    };
    let mut matched = false;
    let mut saw_reference = false;
    let mut consider_session = |sid: Option<&str>| {
        if let Some(sid) = sid.filter(|s| !s.is_empty()) {
            saw_reference = true;
            if sid == member_session_id {
                matched = true;
            }
        }
    };
    consider_session(value.get("sessionId").and_then(|v| v.as_str()));
    consider_session(
        value
            .get("agentEvent")
            .and_then(|e| e.get("sessionId"))
            .and_then(|v| v.as_str()),
    );
    if let Some(arr) = value.get("agentEvents").and_then(|v| v.as_array()) {
        for entry in arr {
            consider_session(entry.get("sessionId").and_then(|v| v.as_str()));
        }
    }
    if let Some(session) = value.get("session") {
        consider_session(session.get("id").and_then(|v| v.as_str()));
        if let Some(root) = session.get("rootAgentId").and_then(|v| v.as_str()) {
            saw_reference = true;
            if root == member_agent_id {
                matched = true;
            }
        }
    }
    let _ = saw_reference;
    matched
}

pub struct AppState {
    events: Mutex<Vec<Event>>,
    agent_events: Mutex<Vec<AgentEvent>>,
    ui_requests: Mutex<Vec<UiRequest>>,
    permission_policy: Mutex<PermissionPolicy>,
    events_log_path: Option<PathBuf>,
    agent_events_log_path: Option<PathBuf>,
    pub config: RuntimeConfig,
    /// 執行資料夾：啟動時由 [`crate::runtime_env`] 解析一次，重啟腳本、版本紀錄等都從這裡找。
    pub runtime_root: PathBuf,
    auth_token: String,
    active_turns: Mutex<BTreeMap<String, Arc<AtomicBool>>>,
    turn_status: Mutex<BTreeMap<String, String>>,
    quota_pause: Mutex<Option<crate::provider_guard::QuotaPause>>,
    fresh_spawn_sessions: Mutex<std::collections::HashSet<String>>,
    checkpoint_last_executed: Mutex<std::collections::HashMap<String, u64>>,
    injected_memories: Mutex<BTreeMap<String, PendingInject>>,
    daily_trust_gain: Mutex<BTreeMap<(String, String), f32>>,
    memory_nudge_counters: Mutex<BTreeMap<String, u64>>,
    internal_turn_inflight: Mutex<std::collections::HashSet<String>>,
    internal_turn_attempts: Mutex<std::collections::HashMap<String, u32>>,
    pub provider_failover: crate::provider_failover::ProviderFailoverStore,
    pub pending_failover: crate::pending_failover::PendingFailoverStore,
    pending_turn_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
    pub registry: Registry,
    pub runtime_loop: RuntimeLoop,
    ws_clients: Mutex<Vec<(u64, Sender<String>, WsPrincipal)>>,
    ws_client_seq: Mutex<u64>,
    discord_telemetry: DiscordTelemetry,
    discord_send_hook: Mutex<Option<DiscordSendHook>>,
    discord_create_channel_hook: Mutex<Option<DiscordCreateChannelHook>>,
    discord_rename_channel_hook: Mutex<Option<DiscordRenameChannelHook>>,
    discord_delete_channel_hook: Mutex<Option<DiscordDeleteChannelHook>>,
    pending_channel_deletes: Mutex<std::collections::HashMap<String, PendingChannelDelete>>,
    telegram_send_hook: Mutex<Option<TelegramSendHook>>,
    session_delivery_targets: Mutex<BTreeMap<String, DeliverTarget>>,
    deferred_inbound: Mutex<BTreeMap<String, Vec<String>>>,
    pub stream_json_manager: crate::stream_json_host::StreamJsonManager,
    pub memory_db: Option<crate::memory_runtime::MemoryDb>,
    pub reflection_running: AtomicBool,
    pub skill_audit_last_candidates_hash: Mutex<Option<u64>>,
    pub learn_skill_grants: Mutex<std::collections::HashMap<String, u128>>,
    pub file_locks: crate::file_locks::FileLockStore,
    _data_dir_lock: Option<crate::data_lock::DataDirLock>,
}

/// 等待使用者二度確認的頻道刪除請求。
#[derive(Clone, Debug)]
pub struct PendingChannelDelete {
    pub channel_id: String,
    pub agent_id: Option<String>,
    pub requested_at_ms: u128,
}

const PENDING_DELETE_TTL_MS: u128 = 10 * 60 * 1000;

/// 產生確認碼：16 個十六進位字元。
fn random_hex_token() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::getrandom(&mut bytes).is_err() {
        bytes = (now_ms() as u64).to_le_bytes();
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub type DiscordSendHook =
    Box<dyn Fn(String, String, Vec<String>) -> Result<Option<String>, String> + Send + Sync>;

pub type DiscordCreateChannelHook =
    Box<dyn Fn(String, Option<String>) -> Result<(String, String), String> + Send + Sync>;

pub type DiscordRenameChannelHook =
    Box<dyn Fn(String, String) -> Result<String, String> + Send + Sync>;

pub type DiscordDeleteChannelHook = Box<dyn Fn(String) -> Result<(), String> + Send + Sync>;

pub type TelegramSendHook =
    Box<dyn Fn(String, String) -> Result<Option<String>, String> + Send + Sync>;

/// 自主回合中繼的投遞平台。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliverPlatform {
    Discord,
    Telegram,
}

/// 某 session 的平台入站來源投遞目標。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliverTarget {
    pub platform: DeliverPlatform,
    pub chat_id: String,
}

/// 一則平台入站的角色判定：`Owner` 自己開回合並負責 drain；`Deferred` 折疊進緩衝、不開回合。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InboundTurnRole {
    Owner,
    Deferred,
}

impl DeliverTarget {
    pub fn discord(channel_id: impl Into<String>) -> Self {
        Self {
            platform: DeliverPlatform::Discord,
            chat_id: channel_id.into(),
        }
    }

    pub fn telegram(chat_id: impl Into<String>) -> Self {
        Self {
            platform: DeliverPlatform::Telegram,
            chat_id: chat_id.into(),
        }
    }
}

impl AppState {
    /// 建立 `AppState`（不持資料目錄鎖）。
    pub fn new(config: RuntimeConfig) -> Self {
        Self::new_with_lock(config, None)
    }

    /// 建立 `AppState` 並停放一把已取得的資料目錄獨佔鎖，使其活到程序結束。
    pub fn new_with_lock(
        config: RuntimeConfig,
        data_dir_lock: Option<crate::data_lock::DataDirLock>,
    ) -> Self {
        let events_path = config.data_dir.as_ref().map(|dir| dir.join("events.json"));
        let events_log_path = config.data_dir.as_ref().map(|dir| dir.join("events.jsonl"));
        let agent_events_path = config
            .data_dir
            .as_ref()
            .map(|dir| dir.join("agent-events.json"));
        let agent_events_log_path = config
            .data_dir
            .as_ref()
            .map(|dir| dir.join("agent-events.jsonl"));
        let events = events_path
            .as_ref()
            .and_then(|path| load_events(path, events_log_path.as_ref()).ok())
            .unwrap_or_default();
        let agent_events = agent_events_path
            .as_ref()
            .and_then(|path| load_agent_events(path, agent_events_log_path.as_ref()).ok())
            .unwrap_or_default();
        let events = trim_events(events);
        let agent_events = trim_agent_events(agent_events);
        if let Some(path) = &events_log_path {
            if !path.exists() && !events.is_empty() {
                let _ = write_json_lines(path, &events);
            }
        }
        if let Some(path) = &agent_events_log_path {
            if !path.exists() && !agent_events.is_empty() {
                let _ = write_json_lines(path, &agent_events);
            }
        }
        let auth_token = config
            .auth_token
            .clone()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| load_or_persist_auth_token(config.data_dir.as_ref()));
        let registry = Registry::with_data_dir(config.data_dir.clone());
        migrate_discord_cwd_once(config.data_dir.as_ref(), &registry);
        migrate_butler_tools_once(config.data_dir.as_ref(), &registry);
        migrate_agent_boundaries_once(config.data_dir.as_ref());
        let memory_db = config.database_url.as_deref().and_then(|url| {
            crate::memory_runtime::MemoryDb::open(config.data_dir.as_deref(), url)
                .map_err(|err| eprintln!("[memory] DB init failed, falling back to JSON: {err}"))
                .ok()
        });
        if let (Some(db), Some(dir)) = (memory_db.as_ref(), config.data_dir.as_deref()) {
            crate::memory_migrate::migrate_json_to_db_once(db, dir);
        }
        if let Some(db) = memory_db.as_ref() {
            crate::memory_runtime::reconcile_outbox(db);
            crate::memory_runtime::seed_operator_alias(db);
            let pruned = crate::memory_store::prune_duplicate_memories(
                db,
                crate::memory_store::LOCAL_PRINCIPAL,
            );
            if pruned > 0 {
                eprintln!("[memory] D3-pre: pruned {pruned} near-duplicate entries (trigram≥0.9)");
            }
        }
        let provider_failover =
            crate::provider_failover::ProviderFailoverStore::with_data_dir(config.data_dir.clone());
        let failover_load_error = provider_failover.load_error();
        let state = Self {
            pending_turn_locks: Mutex::new(BTreeMap::new()),
            pending_failover: crate::pending_failover::PendingFailoverStore::with_data_dir(
                config.data_dir.clone(),
            ),
            events: Mutex::new(events),
            agent_events: Mutex::new(agent_events),
            ui_requests: Mutex::new(Vec::new()),
            permission_policy: Mutex::new(config.permission_policy.clone()),
            events_log_path,
            agent_events_log_path,
            runtime_root: crate::runtime_env::get().root().to_path_buf(),
            auth_token,
            active_turns: Mutex::new(BTreeMap::new()),
            turn_status: Mutex::new(BTreeMap::new()),
            quota_pause: Mutex::new(None),
            fresh_spawn_sessions: Mutex::new(std::collections::HashSet::new()),
            checkpoint_last_executed: Mutex::new(std::collections::HashMap::new()),
            injected_memories: Mutex::new(BTreeMap::new()),
            daily_trust_gain: Mutex::new(BTreeMap::new()),
            memory_nudge_counters: Mutex::new(BTreeMap::new()),
            internal_turn_inflight: Mutex::new(std::collections::HashSet::new()),
            internal_turn_attempts: Mutex::new(std::collections::HashMap::new()),
            provider_failover,
            registry,
            runtime_loop: RuntimeLoop::default(),
            ws_clients: Mutex::new(Vec::new()),
            ws_client_seq: Mutex::new(0),
            discord_telemetry: DiscordTelemetry::new(),
            discord_send_hook: Mutex::new(None),
            discord_create_channel_hook: Mutex::new(None),
            discord_rename_channel_hook: Mutex::new(None),
            discord_delete_channel_hook: Mutex::new(None),
            pending_channel_deletes: Mutex::new(std::collections::HashMap::new()),
            telegram_send_hook: Mutex::new(None),
            session_delivery_targets: Mutex::new(BTreeMap::new()),
            deferred_inbound: Mutex::new(BTreeMap::new()),
            stream_json_manager: crate::stream_json_host::StreamJsonManager::default(),
            memory_db: memory_db.clone(),
            reflection_running: AtomicBool::new(false),
            skill_audit_last_candidates_hash: Mutex::new(None),
            learn_skill_grants: Mutex::new(std::collections::HashMap::new()),
            file_locks: crate::file_locks::FileLockStore::with_data_dir(config.data_dir.clone()),
            _data_dir_lock: data_dir_lock,
            config,
        };
        if let Some(error) = failover_load_error {
            state.record_system_event(format!(
                "Provider failover state is damaged; automatic routing disabled: {error}"
            ));
        }
        state
    }

    /// 取得接好共用記憶 DB 句柄的 `MemoryStore`。
    /// `memory_db` 為 `Some` 時讀寫走 PostgreSQL／SQLite 鏡像；為 `None` 時退回 JSON 檔。
    pub fn memory(&self) -> crate::memory_store::MemoryStore {
        crate::memory_store::MemoryStore::with_db(
            self.config.data_dir.clone(),
            self.memory_db.clone(),
        )
        .with_embed_min_cosine(self.config.embed_min_cosine)
    }

    /// 取得綁定指定已認證身分的 `MemoryStore`。`identity_key` 為 `'{platform}:{user_id}'`，
    /// 經 `resolve_principal` 解析成 principal 後綁定：寫入歸該人、讀取只看該人加 shared/system。
    /// 無 DB 時退回 JSON 後備。
    pub fn memory_for_identity(&self, identity_key: &str) -> crate::memory_store::MemoryStore {
        match &self.memory_db {
            Some(db) => {
                let principal = crate::memory_runtime::resolve_principal(db, identity_key);
                crate::memory_store::MemoryStore::with_db_owner(
                    self.config.data_dir.clone(),
                    Some(db.clone()),
                    principal,
                )
                .with_embed_min_cosine(self.config.embed_min_cosine)
            }
            None => crate::memory_store::MemoryStore::new(self.config.data_dir.clone()),
        }
    }

    /// 取得綁定指定 principal 的 `MemoryStore`（principal 已是正規值，不再解析身分）。
    /// 無 DB 時退回 JSON 後備。
    pub fn memory_for_principal(&self, principal: &str) -> crate::memory_store::MemoryStore {
        crate::memory_store::MemoryStore::with_db_owner(
            self.config.data_dir.clone(),
            self.memory_db.clone(),
            principal.to_string(),
        )
        .with_embed_min_cosine(self.config.embed_min_cosine)
    }

    /// 註冊 Discord 發訊鉤子；再次呼叫會覆蓋舊鉤子。
    pub fn set_discord_send_hook(&self, hook: DiscordSendHook) {
        *recover_lock(self.discord_send_hook.lock()) = Some(hook);
    }

    /// 清掉 Discord 發訊鉤子。
    pub fn clear_discord_send_hook(&self) {
        *recover_lock(self.discord_send_hook.lock()) = None;
    }

    /// 用註冊好的鉤子把純文字訊息送到 Discord 頻道。
    /// 沒鉤子時回 `Err("discord runtime not connected")`。
    pub fn send_to_discord_channel(
        &self,
        channel_id: &str,
        content: &str,
    ) -> Result<Option<String>, String> {
        self.send_to_discord_channel_with_attachments(channel_id, content, Vec::new())
    }

    /// 同 `send_to_discord_channel`，但可附帶本機檔案（路徑清單）；attachments 空則為純文字。
    /// 檔案讀取／上傳失敗由鉤子回傳的 `Err` 表達。
    pub fn send_to_discord_channel_with_attachments(
        &self,
        channel_id: &str,
        content: &str,
        attachments: Vec<String>,
    ) -> Result<Option<String>, String> {
        let guard = recover_lock(self.discord_send_hook.lock());
        match guard.as_ref() {
            Some(hook) => hook(channel_id.to_string(), content.to_string(), attachments),
            None => Err(String::from("discord runtime not connected")),
        }
    }

    pub fn set_discord_create_channel_hook(&self, hook: DiscordCreateChannelHook) {
        *recover_lock(self.discord_create_channel_hook.lock()) = Some(hook);
    }

    pub fn clear_discord_create_channel_hook(&self) {
        *recover_lock(self.discord_create_channel_hook.lock()) = None;
    }

    /// 在 Discord 上 find-or-create 一個文字頻道，回 `(channel_id, 實際頻道名)`。
    /// `anchor_channel_id` 為既有頻道時，新頻道建在它的父分類底下。
    /// 沒鉤子時回 `Err("discord runtime not connected")`。
    pub fn create_discord_channel(
        &self,
        name: &str,
        anchor_channel_id: Option<&str>,
    ) -> Result<(String, String), String> {
        let guard = recover_lock(self.discord_create_channel_hook.lock());
        match guard.as_ref() {
            Some(hook) => hook(name.to_string(), anchor_channel_id.map(str::to_string)),
            None => Err(String::from("discord runtime not connected")),
        }
    }

    pub fn set_discord_rename_channel_hook(&self, hook: DiscordRenameChannelHook) {
        *recover_lock(self.discord_rename_channel_hook.lock()) = Some(hook);
    }

    pub fn clear_discord_rename_channel_hook(&self) {
        *recover_lock(self.discord_rename_channel_hook.lock()) = None;
    }

    /// 改一個既有 Discord 頻道的名稱，回 Discord 正規化後的實際名稱。
    pub fn rename_discord_channel(&self, channel_id: &str, name: &str) -> Result<String, String> {
        let guard = recover_lock(self.discord_rename_channel_hook.lock());
        match guard.as_ref() {
            Some(hook) => hook(channel_id.to_string(), name.to_string()),
            None => Err(String::from("discord runtime not connected")),
        }
    }

    pub fn set_discord_delete_channel_hook(&self, hook: DiscordDeleteChannelHook) {
        *recover_lock(self.discord_delete_channel_hook.lock()) = Some(hook);
    }

    pub fn clear_discord_delete_channel_hook(&self) {
        *recover_lock(self.discord_delete_channel_hook.lock()) = None;
    }

    /// 刪除一個 Discord 頻道（連同頻道內的訊息）。
    pub fn delete_discord_channel(&self, channel_id: &str) -> Result<(), String> {
        let guard = recover_lock(self.discord_delete_channel_hook.lock());
        match guard.as_ref() {
            Some(hook) => hook(channel_id.to_string()),
            None => Err(String::from("discord runtime not connected")),
        }
    }

    /// 登記一筆待使用者確認的頻道刪除請求，回傳 confirm token；同一頻道重複請求時舊 token 作廢。
    pub fn stage_discord_channel_delete(
        &self,
        channel_id: &str,
        agent_id: Option<String>,
    ) -> String {
        let token = format!("del_{}", random_hex_token());
        let now = now_ms();
        let mut pending = recover_lock(self.pending_channel_deletes.lock());
        pending.retain(|_, entry| {
            entry.channel_id != channel_id
                && now.saturating_sub(entry.requested_at_ms) <= PENDING_DELETE_TTL_MS
        });
        pending.insert(
            token.clone(),
            PendingChannelDelete {
                channel_id: channel_id.to_string(),
                agent_id,
                requested_at_ms: now,
            },
        );
        token
    }

    /// 查一筆待確認的刪除請求（不消耗）。token 不存在、對不上頻道、或已逾時都回 `Err`。
    pub fn pending_discord_channel_delete(
        &self,
        token: &str,
        channel_id: &str,
    ) -> Result<PendingChannelDelete, String> {
        let pending = recover_lock(self.pending_channel_deletes.lock());
        let Some(entry) = pending.get(token) else {
            return Err(String::from(
                "confirmToken 無效或已經用過了。請重新呼叫一次（不帶 confirmToken）取得新的確認碼，再問使用者一次。",
            ));
        };
        if entry.channel_id != channel_id {
            return Err(String::from(
                "confirmToken 是為另一個頻道發出的，不能用在這個頻道",
            ));
        }
        if now_ms().saturating_sub(entry.requested_at_ms) > PENDING_DELETE_TTL_MS {
            return Err(String::from(
                "確認碼已經過期（超過 10 分鐘）。請重新呼叫一次取得新的確認碼，並再向使用者確認。",
            ));
        }
        Ok(entry.clone())
    }

    /// 消耗一筆待確認的刪除請求，使該 token 只能用一次。
    pub fn consume_discord_channel_delete(&self, token: &str) {
        recover_lock(self.pending_channel_deletes.lock()).remove(token);
    }

    /// 某個 agent 最後一次收到使用者訊息的時間（epoch ms）。
    pub fn last_user_event_ms_for_agent(&self, agent_id: &str) -> Option<u128> {
        let events = recover_lock(self.agent_events.lock());
        events
            .iter()
            .filter(|event| event.agent_id == agent_id && event.kind == "user")
            .map(|event| event.timestamp_ms)
            .max()
    }

    pub fn set_telegram_send_hook(&self, hook: TelegramSendHook) {
        *recover_lock(self.telegram_send_hook.lock()) = Some(hook);
    }

    /// 用註冊好的鉤子把訊息送到 Telegram 聊天（鉤子負責切段與 `[[attach:]]` 附件）。
    /// 沒鉤子時回 `Err("telegram runtime not connected")`。
    pub fn send_to_telegram_chat(
        &self,
        chat_id: &str,
        content: &str,
    ) -> Result<Option<String>, String> {
        let guard = recover_lock(self.telegram_send_hook.lock());
        match guard.as_ref() {
            Some(hook) => hook(chat_id.to_string(), content.to_string()),
            None => Err(String::from("telegram runtime not connected")),
        }
    }

    /// 記下某 session 的平台入站來源投遞目標；同 session 後續入站會覆蓋成最新來源。
    pub fn record_session_delivery_target(&self, session_id: &str, target: DeliverTarget) {
        recover_lock(self.session_delivery_targets.lock()).insert(session_id.to_string(), target);
    }

    /// 讀某 session 的投遞目標；沒有紀錄回 `None`。
    pub fn session_delivery_target(&self, session_id: &str) -> Option<DeliverTarget> {
        recover_lock(self.session_delivery_targets.lock())
            .get(session_id)
            .cloned()
    }

    /// 原子地決定這則平台入站要自己開回合還是折疊進進行中的回合。
    /// - key 不存在：插入空緩衝，回 `InboundTurnRole::Owner`。
    /// - key 已存在：把 `text` push 進緩衝，回 `InboundTurnRole::Deferred`。
    ///
    /// 判定與 push 在同一把鎖內完成。
    pub fn claim_or_defer_inbound(&self, session_id: &str, text: String) -> InboundTurnRole {
        let mut map = recover_lock(self.deferred_inbound.lock());
        match map.get_mut(session_id) {
            Some(buffer) => {
                buffer.push(text);
                InboundTurnRole::Deferred
            }
            None => {
                map.insert(session_id.to_string(), Vec::new());
                InboundTurnRole::Owner
            }
        }
    }

    /// 擁有者回合結束後抽出待處理的折疊訊息。
    /// - 緩衝非空：回 `Some(parts)`，清空但保留 key。
    /// - 緩衝為空：移除 key，回 `None`。
    ///
    /// 與 `claim_or_defer_inbound` 共用同一把鎖。
    pub fn drain_deferred_inbound(&self, session_id: &str) -> Option<Vec<String>> {
        let mut map = recover_lock(self.deferred_inbound.lock());
        match map.get_mut(session_id) {
            Some(buffer) if !buffer.is_empty() => Some(std::mem::take(buffer)),
            Some(_) => {
                map.remove(session_id);
                None
            }
            None => None,
        }
    }

    #[cfg(test)]
    pub fn deferred_inbound_session_count(&self) -> usize {
        recover_lock(self.deferred_inbound.lock()).len()
    }

    /// 取得 Discord 事件遙測（ring buffer + bot 身份）。
    pub fn discord_telemetry(&self) -> &DiscordTelemetry {
        &self.discord_telemetry
    }

    /// Discord runtime 健康快照；runtime 尚未啟動時 `state = "not_initialised"`，其他欄位為 `None`。
    pub fn discord_health(&self) -> DiscordHealth {
        self.discord_telemetry.health()
    }

    pub fn auth_token(&self) -> &str {
        &self.auth_token
    }

    pub fn begin_turn(&self, session_id: &str) -> Arc<AtomicBool> {
        let flag = Arc::new(AtomicBool::new(false));
        recover_lock(self.active_turns.lock()).insert(session_id.to_string(), Arc::clone(&flag));
        flag
    }

    /// 記錄某 agent 進行中回合的「目前步驟」標籤。
    pub fn set_turn_status(&self, agent_id: &str, label: &str) {
        if agent_id.is_empty() {
            return;
        }
        recover_lock(self.turn_status.lock()).insert(agent_id.to_string(), label.to_string());
    }

    /// 讀取某 agent 進行中回合的「目前步驟」標籤；無則 None。
    pub fn turn_status(&self, agent_id: &str) -> Option<String> {
        recover_lock(self.turn_status.lock()).get(agent_id).cloned()
    }

    /// 清掉某 agent 的「目前步驟」標籤。
    pub fn clear_turn_status(&self, agent_id: &str) {
        recover_lock(self.turn_status.lock()).remove(agent_id);
    }

    /// 設定（覆寫）額度上限暫停狀態。
    pub fn set_quota_pause(&self, pause: crate::provider_guard::QuotaPause) {
        *recover_lock(self.quota_pause.lock()) = Some(pause);
    }

    /// 目前的額度暫停快照。
    #[cfg(test)]
    pub fn quota_pause_snapshot(&self) -> Option<crate::provider_guard::QuotaPause> {
        recover_lock(self.quota_pause.lock()).clone()
    }

    /// 若有暫停且 `now_ms` 已到 `resume_at_ms`，取出並清掉後回 `Some`；否則回 `None`。
    pub fn take_due_quota_pause(&self, now_ms: u128) -> Option<crate::provider_guard::QuotaPause> {
        let mut guard = recover_lock(self.quota_pause.lock());
        let due = guard
            .as_ref()
            .is_some_and(|pause| now_ms >= pause.resume_at_ms);
        if due { guard.take() } else { None }
    }

    /// 標記某 session 下次 spawn 開全新對話。
    pub fn mark_fresh_spawn(&self, session_id: &str) {
        recover_lock(self.fresh_spawn_sessions.lock()).insert(session_id.to_string());
    }

    /// 取出並清掉某 session 的 fresh-spawn 標記；回 `true` 表示這次開全新對話。
    pub fn take_fresh_spawn(&self, session_id: &str) -> bool {
        recover_lock(self.fresh_spawn_sessions.lock()).remove(session_id)
    }

    /// 讀某 session 上次執行檢查點翻頁的時間戳（ms）；從沒執行過回 `None`。
    pub fn checkpoint_last_executed_ms(&self, session_id: &str) -> Option<u64> {
        recover_lock(self.checkpoint_last_executed.lock())
            .get(session_id)
            .copied()
    }

    /// 記下某 session 剛執行完一次檢查點翻頁（`at_ms` 為執行時間戳）。
    pub fn record_checkpoint_executed(&self, session_id: &str, at_ms: u64) {
        recover_lock(self.checkpoint_last_executed.lock()).insert(session_id.to_string(), at_ms);
    }

    /// 某 session 累積一個 chat 回合，並回傳本回合是否該附記憶提醒：
    /// `memoryNudgeEnabled` 且累計回合數為 `memoryNudgeEveryTurns` 的倍數時回 `true`。計數只存在記憶體。
    pub fn bump_memory_nudge(&self, session_id: &str) -> bool {
        if !self.config.memory_nudge_enabled {
            return false;
        }
        let every = self.config.memory_nudge_every_turns.max(1);
        let mut map = recover_lock(self.memory_nudge_counters.lock());
        let entry = map.entry(session_id.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry % every == 0
    }

    /// 搶下某 key 的內部回合 in-flight guard；回 `true` 表示搶到（完成後須呼叫 `release_internal_turn`），
    /// `false` 表示已有一趟在進行。
    pub fn claim_internal_turn(&self, key: &str) -> bool {
        recover_lock(self.internal_turn_inflight.lock()).insert(key.to_string())
    }

    /// 釋放某 key 的內部回合 in-flight guard。
    pub fn release_internal_turn(&self, key: &str) {
        recover_lock(self.internal_turn_inflight.lock()).remove(key);
    }

    /// 讀某 key 目前累計的注入嘗試次數（無紀錄為 0）。
    pub fn internal_turn_attempts(&self, key: &str) -> u32 {
        recover_lock(self.internal_turn_attempts.lock())
            .get(key)
            .copied()
            .unwrap_or(0)
    }

    /// 記一次嘗試並回累計後次數（首次為 1）。
    pub fn bump_internal_turn_attempts(&self, key: &str) -> u32 {
        let mut map = recover_lock(self.internal_turn_attempts.lock());
        let entry = map.entry(key.to_string()).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    /// 記下某 session 本回合注入的記憶（覆寫舊值，每 session 只留一筆待結算）。
    pub fn set_pending_inject(&self, session_id: &str, identity: String, memory_ids: Vec<String>) {
        recover_lock(self.injected_memories.lock()).insert(
            session_id.to_string(),
            PendingInject {
                identity,
                memory_ids,
            },
        );
    }

    /// 取出並清掉某 session 待結算的注入快照；無則回 `None`。
    pub fn take_pending_inject(&self, session_id: &str) -> Option<PendingInject> {
        recover_lock(self.injected_memories.lock()).remove(session_id)
    }

    /// 每日加分上限守門：這條記憶今天累計加分加上 `gain` 仍不超過 +0.10 時記帳並回 `true`，
    /// 否則回 `false`。以 UTC 天為單位，只存在記憶體。
    pub fn try_consume_daily_trust_gain(&self, memory_id: &str, gain: f32) -> bool {
        const DAILY_CAP: f32 = 0.10;
        let day = (now_ms() / 86_400_000) as i64;
        let key = (memory_id.to_string(), day.to_string());
        let mut map = recover_lock(self.daily_trust_gain.lock());
        let entry = map.entry(key).or_insert(0.0);
        if *entry + gain > DAILY_CAP + f32::EPSILON {
            return false;
        }
        *entry += gain;
        true
    }

    /// 把外部 MCP server 回報的「目前步驟」路由到指定 agent 並廣播狀態。
    /// 沒帶 `agent_id` 或該 agent 目前沒有進行中的回合（turn_status 無該 key）時忽略。
    /// 回傳實際更新的 agent 數（0 或 1）。
    pub fn apply_tool_progress(&self, step: &str, agent_id: Option<&str>) -> usize {
        let step = step.trim();
        if step.is_empty() {
            return 0;
        }
        let Some(id) = agent_id.map(str::trim).filter(|id| !id.is_empty()) else {
            return 0;
        };
        {
            let mut status = recover_lock(self.turn_status.lock());
            if !status.contains_key(id) {
                return 0;
            }
            status.insert(id.to_string(), step.to_string());
        }
        let session_id = self
            .registry
            .list_sessions(false)
            .into_iter()
            .find(|session| session.root_agent_id.as_deref() == Some(id))
            .map(|session| session.id);
        let status = if let Some(session_id) = session_id {
            self.stream_json_manager.note_turn_activity(&session_id);
            serde_json::json!({
                "type": "status",
                "status": { "sessionId": session_id, "agentId": id, "kind": "tool", "text": step },
            })
        } else {
            serde_json::json!({
                "type": "status",
                "status": { "agentId": id, "kind": "tool", "text": step },
            })
        };
        self.broadcast(&status.to_string());
        1
    }

    pub fn finish_turn(&self, session_id: &str, flag: &Arc<AtomicBool>) {
        let mut turns = recover_lock(self.active_turns.lock());
        if turns
            .get(session_id)
            .map(|current| Arc::ptr_eq(current, flag))
            .unwrap_or(false)
        {
            turns.remove(session_id);
        }
    }

    pub fn cancel_turn(&self, session_id: Option<&str>) -> bool {
        let turns = recover_lock(self.active_turns.lock());
        let mut changed = false;
        match session_id {
            Some(session_id) => {
                if let Some(flag) = turns.get(session_id) {
                    flag.store(true, Ordering::Relaxed);
                    changed = true;
                }
            }
            None => {
                for flag in turns.values() {
                    flag.store(true, Ordering::Relaxed);
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn active_turn_session_ids(&self) -> Vec<String> {
        recover_lock(self.active_turns.lock())
            .keys()
            .cloned()
            .collect()
    }

    /// Serializes foreground turns and background replay across sibling session ids.
    pub fn pending_turn_lock(&self, lineage: &str) -> Arc<Mutex<()>> {
        recover_lock(self.pending_turn_locks.lock())
            .entry(lineage.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    /// 註冊一條 WebSocket 連線的推播 channel，回傳遞增的客戶端 id。
    /// `principal` 決定該連線收得到哪些 broadcast。
    pub fn register_ws_client(&self, tx: Sender<String>, principal: WsPrincipal) -> u64 {
        let mut seq = recover_lock(self.ws_client_seq.lock());
        *seq += 1;
        let id = *seq;
        drop(seq);
        recover_lock(self.ws_clients.lock()).push((id, tx, principal));
        id
    }

    /// 移除指定 id 的 WebSocket 連線。
    pub fn unregister_ws_client(&self, id: u64) {
        recover_lock(self.ws_clients.lock()).retain(|(client_id, _, _)| *client_id != id);
    }

    /// 把一段文字訊息廣播給已連線的 WebSocket 客戶端。God 收全量；Member 只收屬於自己
    /// session 的事件。傳送失敗（接收端已關閉）的客戶端會被清除。
    pub fn broadcast(&self, message: &str) {
        let mut clients = recover_lock(self.ws_clients.lock());
        clients.retain(|(_, tx, principal)| match principal {
            WsPrincipal::God => tx.send(message.to_string()).is_ok(),
            WsPrincipal::Member {
                session_id,
                agent_id,
            } => {
                if event_visible_to_member(message, session_id, agent_id) {
                    tx.send(message.to_string()).is_ok()
                } else {
                    true
                }
            }
        });
    }

    pub fn record_system_event(&self, text: impl Into<String>) -> Event {
        self.record("system", text)
    }

    /// 把過長的 claude 系統提示／子 agent 定義改寫成檔案傳，避免命令列超過上限。
    /// 無 data_dir 時維持行內傳；寫檔失敗只記系統事件並維持行內。
    pub fn spill_long_claude_args(&self, args: &mut [String]) {
        let Some(data_dir) = self.config.data_dir.as_deref() else {
            return;
        };
        if let Err(err) =
            crate::adapters::spill_long_claude_args(args, &data_dir.join("spawn-args"))
        {
            self.record_system_event(format!("claude 長參數寫檔失敗，改行內傳：{err}"));
        }
    }

    /// 任務完成時的驗證閘門收尾：判定為 `EditedUnverified` 時補一筆系統事件，不影響任務狀態。
    pub fn record_verification_gate_event(&self, task: &crate::model::Task) {
        use crate::verify_gate::{VerificationVerdict, safe_verification_verdict};
        if safe_verification_verdict(&task.tool_evidence) == VerificationVerdict::EditedUnverified {
            self.record_system_event(format!(
                "⚠️ 任務「{}」宣稱完成但未偵測到驗證動作",
                task.title
            ));
        }
    }

    pub fn record_user_event(&self, text: impl Into<String>) -> Event {
        self.record("user", text)
    }

    pub fn record_assistant_event(&self, text: impl Into<String>) -> Event {
        self.record("assistant", text)
    }

    pub fn record_error_event(&self, text: impl Into<String>) -> Event {
        self.record("error", text)
    }

    pub fn record_agent_event(
        &self,
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        kind: impl Into<String>,
        text: impl Into<String>,
    ) -> AgentEvent {
        self.record_agent_event_with_attachments(session_id, agent_id, kind, text, Vec::new())
    }

    pub fn record_external_agent_event(
        &self,
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        title: impl Into<String>,
        text: impl Into<String>,
    ) -> AgentEvent {
        self.record_agent_event_full(
            session_id,
            agent_id,
            "external",
            Some(title.into()),
            text.into(),
            Vec::new(),
        )
    }

    pub fn record_agent_event_with_attachments(
        &self,
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        kind: impl Into<String>,
        text: impl Into<String>,
        attachments: Vec<Value>,
    ) -> AgentEvent {
        self.record_agent_event_full(session_id, agent_id, kind, None, text.into(), attachments)
    }

    fn record_agent_event_full(
        &self,
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        kind: impl Into<String>,
        title: Option<String>,
        text: impl Into<String>,
        attachments: Vec<Value>,
    ) -> AgentEvent {
        let mut events = recover_lock(self.agent_events.lock());
        let next_id = events.last().map(|event| event.id + 1).unwrap_or(1);
        let event = AgentEvent {
            id: next_id,
            session_id: session_id.into(),
            agent_id: agent_id.into(),
            kind: kind.into(),
            title,
            text: text.into(),
            attachments,
            timestamp_ms: now_ms(),
        };
        events.push(event.clone());
        let should_compact = events.len() > MAX_AGENT_EVENTS && event.id % 100 == 0;
        trim_agent_events_in_place(&mut events);
        let snapshot = events.clone();
        drop(events);
        let _ = if should_compact {
            self.compact_agent_events(&snapshot)
        } else {
            self.append_agent_event(&event)
        };
        self.mirror_agent_event_to_workspace(&event);
        event
    }

    /// 把單筆 agent 事件附加到該 agent 的活動日誌；無 data_dir 或無 agent_id 時略過。
    fn mirror_agent_event_to_workspace(&self, event: &AgentEvent) {
        let Some(data_dir) = self.config.data_dir.as_ref() else {
            return;
        };
        if event.agent_id.trim().is_empty() {
            return;
        }
        let path = crate::agent_workspace::log_path(data_dir, &event.agent_id);
        let _ = append_json_line(&path, event);
    }

    fn claude_permissions_path(&self) -> Option<std::path::PathBuf> {
        self.config
            .data_dir
            .as_ref()
            .map(|dir| dir.join("claude-permissions.json"))
    }

    /// 讀取 claude 權限白名單（`<data_dir>/claude-permissions.json`）；檔案不存在或壞掉時回預設清單。
    pub fn claude_permission_allow(&self) -> Vec<String> {
        let Some(path) = self.claude_permissions_path() else {
            return crate::agent_workspace::default_permission_allow();
        };
        let parsed = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        match parsed
            .as_ref()
            .and_then(|value| value.get("allow"))
            .and_then(|allow| allow.as_array())
        {
            Some(arr) => arr
                .iter()
                .filter_map(|value| value.as_str().map(String::from))
                .collect(),
            None => crate::agent_workspace::default_permission_allow(),
        }
    }

    /// 寫入 claude 權限白名單；無 data_dir 時略過。
    pub fn set_claude_permission_allow(&self, allow: &[String]) {
        let Some(path) = self.claude_permissions_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let value = json!({ "allow": allow });
        if let Ok(serialized) = serde_json::to_string_pretty(&value) {
            let _ = std::fs::write(&path, serialized);
        }
    }

    pub fn create_ui_request(
        &self,
        kind: impl Into<String>,
        title: impl Into<String>,
        message: impl Into<String>,
        options: Vec<String>,
    ) -> UiRequest {
        let mut requests = recover_lock(self.ui_requests.lock());
        let next = requests.len() + 1;
        let now = now_ms();
        let request = UiRequest {
            id: format!("ui_{now:x}_{next:x}"),
            kind: kind.into(),
            title: title.into(),
            message: message.into(),
            options: if options.is_empty() {
                vec![String::from("approve"), String::from("deny")]
            } else {
                options
            },
            status: String::from("pending"),
            response: None,
            created_at: now,
            resolved_at: None,
        };
        requests.push(request.clone());
        drop(requests);
        self.broadcast(&json!({"kind":"ui.request","request":request}).to_string());
        request
    }

    pub fn resolve_ui_request(&self, id: &str, response: impl Into<String>) -> Option<UiRequest> {
        let mut requests = recover_lock(self.ui_requests.lock());
        let request = requests.iter_mut().find(|request| request.id == id)?;
        request.status = String::from("resolved");
        request.response = Some(response.into());
        request.resolved_at = Some(now_ms());
        let request = request.clone();
        drop(requests);
        self.broadcast(&json!({"kind":"ui.resolve","request":request}).to_string());
        Some(request)
    }

    pub fn ui_request_by_id(&self, id: &str) -> Option<UiRequest> {
        recover_lock(self.ui_requests.lock())
            .iter()
            .find(|request| request.id == id)
            .cloned()
    }

    pub fn ui_requests_json(&self, include_resolved: bool) -> String {
        let requests = recover_lock(self.ui_requests.lock());
        let filtered = requests
            .iter()
            .filter(|request| include_resolved || request.status == "pending")
            .cloned()
            .collect::<Vec<_>>();
        serde_json::to_string(&filtered).unwrap_or_else(|_| String::from("[]"))
    }

    pub fn maintenance_tick(&self) -> MaintenanceReport {
        let report = self.registry.maintenance();
        if report.changed {
            self.record_system_event(format!(
                "maintenance repaired tasks={} sessions={} scheduledTasks={} coreButlersAdded={} defaultButlerAdded={} activeButlerSessionCreated={}",
                report.repaired_tasks,
                report.repaired_sessions,
                report.scheduled_tasks,
                report.core_butlers_added,
                report.default_butler_added,
                report.active_butler_session_created
            ));
        }
        report
    }

    pub fn permission_policy(&self) -> PermissionPolicy {
        recover_lock(self.permission_policy.lock()).clone()
    }

    pub fn set_permission_policy(&self, mut policy: PermissionPolicy) -> PermissionPolicy {
        if policy.source.is_empty() {
            policy.source = String::from("runtime");
        }
        let mut current = recover_lock(self.permission_policy.lock());
        *current = policy.clone();
        policy
    }

    pub fn permission_policy_json(&self) -> String {
        serde_json::to_string(&self.permission_policy()).unwrap_or_else(|_| String::from("null"))
    }

    pub fn events_json(&self) -> String {
        let events = recover_lock(self.events.lock());
        serde_json::to_string(&*events).unwrap_or_else(|_| String::from("[]"))
    }

    pub fn catalog_event_counts(&self) -> (usize, usize) {
        (
            recover_lock(self.events.lock()).len(),
            recover_lock(self.agent_events.lock()).len(),
        )
    }

    /// Catalog pagination reads only the requested slice, never serializes all event bodies.
    pub fn catalog_events_page(
        &self,
        agent: bool,
        offset: usize,
        limit: usize,
        after_id: Option<u64>,
    ) -> (usize, usize, Vec<Value>) {
        if agent {
            let events = recover_lock(self.agent_events.lock());
            let offset = after_id
                .map(|id| events.partition_point(|event| event.id <= id))
                .unwrap_or(offset)
                .min(events.len());
            let rows = events
                .iter()
                .skip(offset)
                .take(limit)
                .map(|event| {
                    json!({
                        "id":event.id,"sessionId":event.session_id,"agentId":event.agent_id,
                        "kind":event.kind,"title":event.title,"timestampMs":event.timestamp_ms,
                        "text":event.text.chars().take(160).collect::<String>(),
                    })
                })
                .collect();
            (events.len(), offset, rows)
        } else {
            let events = recover_lock(self.events.lock());
            let offset = after_id
                .map(|id| events.partition_point(|event| event.id <= id))
                .unwrap_or(offset)
                .min(events.len());
            let rows = events
                .iter()
                .skip(offset)
                .take(limit)
                .map(|event| {
                    json!({
                        "id":event.id,"kind":event.kind,"timestampMs":event.timestamp_ms,
                        "text":event.text.chars().take(160).collect::<String>(),
                    })
                })
                .collect();
            (events.len(), offset, rows)
        }
    }

    pub fn agent_events_json(&self) -> String {
        let events = recover_lock(self.agent_events.lock());
        serde_json::to_string(&*events).unwrap_or_else(|_| String::from("[]"))
    }

    pub fn agent_events_for_session(&self, session_id: &str) -> Vec<AgentEvent> {
        let events = recover_lock(self.agent_events.lock());
        events
            .iter()
            .filter(|event| event.session_id == session_id)
            .cloned()
            .collect()
    }

    fn record(&self, kind: &str, text: impl Into<String>) -> Event {
        let mut events = recover_lock(self.events.lock());
        let next_id = events.last().map(|event| event.id + 1).unwrap_or(1);
        let event = Event {
            id: next_id,
            kind: kind.to_string(),
            text: text.into(),
            timestamp_ms: now_ms(),
        };
        events.push(event.clone());
        let should_compact = events.len() > MAX_EVENTS && event.id % 100 == 0;
        trim_events_in_place(&mut events);
        let snapshot = events.clone();
        drop(events);
        let _ = if should_compact {
            self.compact_events(&snapshot)
        } else {
            self.append_event(&event)
        };
        event
    }

    fn append_event(&self, event: &Event) -> io::Result<()> {
        let Some(path) = &self.events_log_path else {
            return Ok(());
        };
        append_json_line(path, event)
    }

    fn compact_events(&self, events: &[Event]) -> io::Result<()> {
        let Some(path) = &self.events_log_path else {
            return Ok(());
        };
        write_json_lines(path, events)
    }

    fn append_agent_event(&self, event: &AgentEvent) -> io::Result<()> {
        let Some(path) = &self.agent_events_log_path else {
            return Ok(());
        };
        append_json_line(path, event)
    }

    fn compact_agent_events(&self, events: &[AgentEvent]) -> io::Result<()> {
        let Some(path) = &self.agent_events_log_path else {
            return Ok(());
        };
        write_json_lines(path, events)
    }
}

fn recover_lock<T>(lock: std::sync::LockResult<MutexGuard<'_, T>>) -> MutexGuard<'_, T> {
    match lock {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

const MAX_EVENTS: usize = 2000;
const MAX_AGENT_EVENTS: usize = 4000;

fn trim_events(mut events: Vec<Event>) -> Vec<Event> {
    trim_events_in_place(&mut events);
    events
}

fn trim_agent_events(mut events: Vec<AgentEvent>) -> Vec<AgentEvent> {
    trim_agent_events_in_place(&mut events);
    events
}

fn trim_events_in_place(events: &mut Vec<Event>) {
    trim_vec(events, MAX_EVENTS);
}

fn trim_agent_events_in_place(events: &mut Vec<AgentEvent>) {
    trim_vec(events, MAX_AGENT_EVENTS);
}

fn trim_vec<T>(events: &mut Vec<T>, max: usize) {
    if events.len() > max {
        let remove = events.len() - max;
        events.drain(0..remove);
    }
}

pub(crate) fn generate_auth_token() -> String {
    let mut bytes = [0_u8; 32];
    if getrandom::getrandom(&mut bytes).is_ok() {
        return bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    }
    let now = now_ms();
    let pid = std::process::id();
    let addr = format!("{:p}", &now);
    format!("{now:x}{pid:x}{}", escape_json(&addr).replace("\\", ""))
}

/// 一次性遷移（以 marker 檔防重跑）：清掉 discord_user session 的 providerSessionId。
fn migrate_discord_cwd_once(data_dir: Option<&PathBuf>, registry: &Registry) {
    let Some(dir) = data_dir else {
        return;
    };
    let marker = dir.join("migration-discord-cwd-v1.done");
    if marker.exists() {
        return;
    }
    let _ = registry.clear_discord_user_provider_sessions();
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(
        &marker,
        "discord_user providerSessionId cleared for cwd realignment\n",
    );
}

/// 一次性遷移（以 marker 檔防重跑）：替 `<data_dir>/agents/*` 下每個既有 workspace 補上 git 邊界
/// （見 `agent_workspace::ensure_project_boundary`）；不清 provider session id，單一資料夾失敗不中斷。
fn migrate_agent_boundaries_once(data_dir: Option<&PathBuf>) {
    let Some(dir) = data_dir else {
        return;
    };
    let marker = dir.join("migration-agent-boundary-v1.done");
    if marker.exists() {
        return;
    }
    let agents_dir = dir.join("agents");
    if let Ok(entries) = std::fs::read_dir(&agents_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                crate::agent_workspace::ensure_project_boundary(&path);
            }
        }
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(
        &marker,
        "existing agent workspaces got per-agent git boundaries (memory isolation)\n",
    );
}

/// 一次性遷移（以 marker 檔防重跑）：對 `skills` 或 `mcps` 非空的 butler 設 `use_global_tools=false`，其餘不動。
fn migrate_butler_tools_once(data_dir: Option<&PathBuf>, registry: &Registry) {
    let Some(dir) = data_dir else {
        return;
    };
    let marker = dir.join("migration-butler-tools-v1.done");
    if marker.exists() {
        return;
    }
    for mut butler in registry.list_butlers() {
        if (!butler.skills.is_empty() || !butler.mcps.is_empty()) && butler.use_global_tools {
            butler.use_global_tools = false;
            registry.upsert_butler(butler);
        }
    }
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(
        &marker,
        "butlers with skills/mcps whitelists marked as custom (use_global_tools=false)\n",
    );
}

/// 先讀 `data_dir/auth.json` 的 token，沒有或無效就生新的並寫回；`data_dir` 為 `None` 時只生成不寫檔。
fn load_or_persist_auth_token(data_dir: Option<&PathBuf>) -> String {
    if let Some(dir) = data_dir {
        if let Some(existing) = read_persisted_auth_token(dir) {
            return existing;
        }
        let token = generate_auth_token();
        let _ = write_persisted_auth_token(dir, &token);
        return token;
    }
    generate_auth_token()
}

/// 讀 `data_dir/auth.json` 內的 token；檔案不存在、壞掉或 token 空白都回 `None`。
fn read_persisted_auth_token(data_dir: &Path) -> Option<String> {
    let path = data_dir.join("auth.json");
    let raw = fs::read_to_string(&path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let token = value.get("token").and_then(|t| t.as_str())?;
    let trimmed = token.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// 把 token 寫進 `data_dir/auth.json`；任何 IO 失敗都回 `false`。
fn write_persisted_auth_token(data_dir: &Path, token: &str) -> bool {
    if fs::create_dir_all(data_dir).is_err() {
        return false;
    }
    let path = data_dir.join("auth.json");
    let payload = json!({ "token": token });
    fs::write(&path, payload.to_string()).is_ok()
}

impl Event {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| String::from("null"))
    }
}

pub fn escape_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn load_events(legacy_path: &Path, log_path: Option<&PathBuf>) -> io::Result<Vec<Event>> {
    if let Some(path) = log_path.filter(|path| path.exists()) {
        return load_json_lines(path);
    }
    let raw = fs::read_to_string(legacy_path)?;
    serde_json::from_str(&raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn load_agent_events(
    legacy_path: &Path,
    log_path: Option<&PathBuf>,
) -> io::Result<Vec<AgentEvent>> {
    if let Some(path) = log_path.filter(|path| path.exists()) {
        return load_json_lines(path);
    }
    let raw = fs::read_to_string(legacy_path)?;
    serde_json::from_str(&raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn load_json_lines<T: for<'de> Deserialize<'de>>(path: &Path) -> io::Result<Vec<T>> {
    let raw = fs::read_to_string(path)?;
    let mut values = Vec::new();
    for line in raw.lines().map(str::trim).filter(|line| !line.is_empty()) {
        values.push(
            serde_json::from_str(line)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?,
        );
    }
    Ok(values)
}

fn append_json_line<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    serde_json::to_writer(&mut file, value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    use std::io::Write;
    file.write_all(b"\n")?;
    Ok(())
}

fn write_json_lines<T: Serialize>(path: &Path, values: &[T]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = crate::atomic_write::unique_tmp_path(path);
    {
        let mut file = fs::File::create(&tmp)?;
        for value in values {
            serde_json::to_writer(&mut file, value)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
            use std::io::Write;
            file.write_all(b"\n")?;
        }
    }
    fs::rename(tmp, path)?;
    Ok(())
}

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use crate::config::RuntimeConfig;

    use super::{AppState, InboundTurnRole, event_visible_to_member};

    fn test_state() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        Arc::new(AppState::new(config))
    }

    #[test]
    fn r2_single_message_becomes_owner_and_drains_empty_without_followup() {
        let state = test_state();
        assert_eq!(
            state.claim_or_defer_inbound("s1", "[Discord : A] hi".into()),
            InboundTurnRole::Owner
        );
        assert_eq!(state.deferred_inbound_session_count(), 1, "擁有者持有 key");
        assert_eq!(state.drain_deferred_inbound("s1"), None, "無折疊 → 收工");
        assert_eq!(
            state.deferred_inbound_session_count(),
            0,
            "drain 到空即交還 key"
        );
    }

    #[test]
    fn r2_burst_folds_into_single_followup_preserving_order_and_no_drop() {
        let state = test_state();
        assert_eq!(
            state.claim_or_defer_inbound("s1", "owner-msg".into()),
            InboundTurnRole::Owner
        );
        for m in ["m1", "m2", "m3"] {
            assert_eq!(
                state.claim_or_defer_inbound("s1", m.into()),
                InboundTurnRole::Deferred,
                "擁有者在跑 → 折疊"
            );
        }
        let drained = state.drain_deferred_inbound("s1").expect("有折疊");
        assert_eq!(drained, vec!["m1", "m2", "m3"], "保序、三則都在（無漏）");
        assert_eq!(drained.join("\n"), "m1\nm2\nm3");
        assert_eq!(state.drain_deferred_inbound("s1"), None);
        assert_eq!(state.deferred_inbound_session_count(), 0);
    }

    #[test]
    fn r2_messages_spanning_multiple_turns_each_drain_collapses_to_one() {
        let state = test_state();
        assert_eq!(
            state.claim_or_defer_inbound("s1", "owner".into()),
            InboundTurnRole::Owner
        );
        state.claim_or_defer_inbound("s1", "a".into());
        state.claim_or_defer_inbound("s1", "b".into());
        assert_eq!(
            state.drain_deferred_inbound("s1"),
            Some(vec!["a".into(), "b".into()])
        );
        assert_eq!(
            state.claim_or_defer_inbound("s1", "c".into()),
            InboundTurnRole::Deferred
        );
        assert_eq!(state.drain_deferred_inbound("s1"), Some(vec!["c".into()]));
        assert_eq!(state.drain_deferred_inbound("s1"), None);
    }

    #[test]
    fn r2_fresh_owner_after_drain_releases_key() {
        let state = test_state();
        state.claim_or_defer_inbound("s1", "first".into());
        assert_eq!(state.drain_deferred_inbound("s1"), None);
        assert_eq!(
            state.claim_or_defer_inbound("s1", "second".into()),
            InboundTurnRole::Owner,
            "交還後的新訊重新當擁有者"
        );
    }

    #[test]
    fn r2_distinct_sessions_are_independent() {
        let state = test_state();
        assert_eq!(
            state.claim_or_defer_inbound("s1", "x".into()),
            InboundTurnRole::Owner
        );
        assert_eq!(
            state.claim_or_defer_inbound("s2", "y".into()),
            InboundTurnRole::Owner,
            "s2 與 s1 無關 → 自己也是 Owner"
        );
        state.claim_or_defer_inbound("s1", "x2".into());
        assert_eq!(state.drain_deferred_inbound("s2"), None, "s2 沒有折疊");
        assert_eq!(state.drain_deferred_inbound("s1"), Some(vec!["x2".into()]));
    }

    #[test]
    fn ws_member_filter_delivers_own_session_events_only() {
        let own = r#"{"type":"event","agentEvent":{"sessionId":"sess-me","text":"hi"}}"#;
        assert!(event_visible_to_member(own, "sess-me", "web_user_me"));
        let other = r#"{"type":"event","agentEvent":{"sessionId":"sess-you","text":"hi"}}"#;
        assert!(!event_visible_to_member(other, "sess-me", "web_user_me"));
        let turn = r#"{"type":"turn","agentEvents":[{"sessionId":"sess-me"}],"session":{"id":"sess-me","rootAgentId":"web_user_me"}}"#;
        assert!(event_visible_to_member(turn, "sess-me", "web_user_me"));
        let by_agent = r#"{"type":"turn","session":{"id":"sess-x","rootAgentId":"web_user_me"}}"#;
        assert!(event_visible_to_member(by_agent, "sess-me", "web_user_me"));
        let no_ref = r#"{"kind":"ui.request","request":{"id":"r1"}}"#;
        assert!(!event_visible_to_member(no_ref, "sess-me", "web_user_me"));
        assert!(!event_visible_to_member(
            "not json",
            "sess-me",
            "web_user_me"
        ));
    }

    #[test]
    fn migrate_agent_boundaries_inits_git_once_and_marker_prevents_rerun() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-migrate-boundary-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        let ws = dir.join("agents").join("telegram_user_7");
        fs::create_dir_all(&ws).unwrap();
        assert!(!ws.join(".git").exists());

        super::migrate_agent_boundaries_once(Some(&dir));
        assert!(ws.join(".git").exists(), "遷移應替既有 workspace 補上 .git");
        assert!(dir.join("migration-agent-boundary-v1.done").exists());

        fs::remove_dir_all(ws.join(".git")).unwrap();
        super::migrate_agent_boundaries_once(Some(&dir));
        assert!(
            !ws.join(".git").exists(),
            "marker 存在時應完全跳過，不再 git init"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_butler_tools_marks_whitelisted_butlers_as_custom() {
        use crate::model::{Butler, ButlerKind, Provider};
        use crate::registry::Registry;

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-migrate-butler-tools-{unique}"));
        let _ = fs::remove_dir_all(&dir);
        let registry = Registry::with_data_dir(Some(dir.clone()));

        let make = |id: &str, skills: Vec<String>, mcps: Vec<String>| Butler {
            id: String::from(id),
            nick: String::from("測"),
            kind: ButlerKind::System,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills,
            mcps,
            use_global_tools: true,
            builtin_tools: Vec::new(),
            created_at: 0,
        };
        registry.upsert_butler(make("with_skills", vec![String::from("s")], Vec::new()));
        registry.upsert_butler(make("with_mcps", Vec::new(), vec![String::from("m")]));
        registry.upsert_butler(make("empty", Vec::new(), Vec::new()));

        super::migrate_butler_tools_once(Some(&dir), &registry);

        assert!(
            !registry
                .find_butler("with_skills")
                .unwrap()
                .use_global_tools
        );
        assert!(!registry.find_butler("with_mcps").unwrap().use_global_tools);
        assert!(registry.find_butler("empty").unwrap().use_global_tools);
        assert!(dir.join("migration-butler-tools-v1.done").exists());

        let mut b = registry.find_butler("with_skills").unwrap();
        b.use_global_tools = true;
        registry.upsert_butler(b);
        super::migrate_butler_tools_once(Some(&dir), &registry);
        assert!(
            registry
                .find_butler("with_skills")
                .unwrap()
                .use_global_tools
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_progress_requires_agent_id_and_routes_precisely() {
        let state = AppState::new(RuntimeConfig::default());

        state.set_turn_status("discord_user_111", "使用工具…");
        assert_eq!(state.apply_tool_progress("查詢中…", None), 0);
        assert_eq!(state.apply_tool_progress("查詢中…", Some("")), 0);
        assert_eq!(
            state.turn_status("discord_user_111").as_deref(),
            Some("使用工具…"),
            "無 ID 不該動到任何人的進度"
        );

        state.set_turn_status("discord_user_222", "使用工具…");
        assert_eq!(
            state.apply_tool_progress("查詢花圃資料…", Some("discord_user_222")),
            1
        );
        assert_eq!(
            state.turn_status("discord_user_222").as_deref(),
            Some("查詢花圃資料…")
        );
        assert_eq!(
            state.turn_status("discord_user_111").as_deref(),
            Some("使用工具…")
        );

        assert_eq!(
            state.apply_tool_progress("步驟", Some("discord_user_999")),
            0
        );
        assert!(state.turn_status("discord_user_999").is_none());
    }

    #[test]
    fn persists_events_to_disk_and_loads_them_back() {
        let dir = std::env::temp_dir().join(format!("clitalk-rust-events-{}", super::now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config.clone());
        state.record_system_event("persist me");

        let loaded = AppState::new(config);
        assert!(loaded.events_json().contains("persist me"));
        let log = fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(log.lines().all(|line| !line.trim_start().starts_with('[')));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn persists_agent_events_to_disk_and_loads_them_back() {
        let dir = std::env::temp_dir().join(format!("clitalk-agent-events-{}", super::now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config.clone());
        state.record_agent_event("sess_1", "agent_1", "message", "agent output");

        let loaded = AppState::new(config);
        assert!(loaded.agent_events_json().contains("agent output"));
        let log = fs::read_to_string(dir.join("agent-events.jsonl")).unwrap();
        assert!(log.lines().all(|line| !line.trim_start().starts_with('[')));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn agent_events_mirror_into_per_agent_workspace_log() {
        let dir = std::env::temp_dir().join(format!("clitalk-agent-mirror-{}", super::now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        state.record_agent_event("sess_1", "butler_sys", "message", "mirrored output");

        assert!(dir.join("agent-events.jsonl").exists());
        let per_agent = crate::agent_workspace::log_path(&dir, "butler_sys");
        assert!(per_agent.exists());
        let log = fs::read_to_string(&per_agent).unwrap();
        assert!(log.contains("mirrored output"));
        assert!(log.contains("butler_sys"));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn trims_event_history_to_retention_limit() {
        let state = AppState::new(RuntimeConfig::default());
        for index in 0..(super::MAX_EVENTS + 25) {
            state.record_system_event(format!("event {index}"));
        }
        let events: Vec<super::Event> = serde_json::from_str(&state.events_json()).unwrap();
        assert_eq!(events.len(), super::MAX_EVENTS);
        assert!(!events.iter().any(|event| event.text == "event 0"));
    }

    #[test]
    fn recovers_after_event_lock_poisoning() {
        let state = Arc::new(AppState::new(RuntimeConfig::default()));
        let poisoned = Arc::clone(&state);
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.events.lock().unwrap();
            panic!("poison event lock");
        })
        .join();

        state.record_system_event("after poison");
        assert!(state.events_json().contains("after poison"));
    }

    #[test]
    fn auth_token_persists_across_restarts_with_data_dir() {
        let dir = std::env::temp_dir().join(format!("clitalk-auth-persist-{}", super::now_ms()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());

        let first = AppState::new(config.clone());
        let token_first = first.auth_token().to_string();
        assert!(
            !token_first.trim().is_empty(),
            "first-run token should be non-empty"
        );
        let auth_path = dir.join("auth.json");
        assert!(
            auth_path.exists(),
            "auth.json should be written on first run"
        );

        let second = AppState::new(config);
        assert_eq!(
            second.auth_token(),
            token_first,
            "second startup should reuse the persisted token, not generate a new one"
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_auth_token_overrides_persisted_file() {
        let dir = std::env::temp_dir().join(format!("clitalk-auth-override-{}", super::now_ms()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("auth.json"),
            r#"{"token":"persisted-should-be-overridden"}"#,
        )
        .unwrap();

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.auth_token = Some(String::from("from-config-wins"));

        let state = AppState::new(config);
        assert_eq!(state.auth_token(), "from-config-wins");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn auth_token_without_data_dir_generates_per_run() {
        let mut a_config = RuntimeConfig::default();
        a_config.data_dir = None;
        let a = AppState::new(a_config);

        let mut b_config = RuntimeConfig::default();
        b_config.data_dir = None;
        let b = AppState::new(b_config);

        assert!(!a.auth_token().trim().is_empty());
        assert!(!b.auth_token().trim().is_empty());
        assert_ne!(a.auth_token(), b.auth_token());
    }

    #[test]
    fn corrupt_auth_json_falls_back_to_generate_and_overwrite() {
        let dir = std::env::temp_dir().join(format!("clitalk-auth-corrupt-{}", super::now_ms()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("auth.json"), "not json at all").unwrap();

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());

        let state = AppState::new(config);
        let token = state.auth_token().to_string();
        assert!(!token.trim().is_empty(), "should generate fresh token");
        let raw = fs::read_to_string(dir.join("auth.json")).unwrap();
        let value: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            value.get("token").and_then(|t| t.as_str()),
            Some(token.as_str())
        );

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn discord_telemetry_initialises_on_appstate_new() {
        let state = AppState::new(RuntimeConfig::default());
        let telemetry = state.discord_telemetry();
        telemetry.record(crate::discord_telemetry::DiscordEvent::new(
            crate::discord_telemetry::DiscordEventKind::Connected,
            "hello",
        ));
        let recent = telemetry.recent(10, None);
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].summary, "hello");
    }

    #[test]
    fn discord_health_reports_not_initialised_without_runtime() {
        let state = AppState::new(RuntimeConfig::default());
        let health = state.discord_health();
        assert_eq!(health.state, "not_initialised");
        assert!(health.bot_id.is_none());
        assert!(health.bot_username.is_none());
        assert!(health.last_connected_at.is_none());
        assert!(health.last_disconnected_at.is_none());
        assert!(health.last_error.is_none());
        assert!(health.last_error_at.is_none());
    }

    #[test]
    fn discord_health_reports_connected_after_connected_and_outgoing() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind, DiscordIdentity};

        let state = AppState::new(RuntimeConfig::default());
        let telemetry = state.discord_telemetry();
        telemetry.mark_runtime_initialised();
        telemetry.set_identity(DiscordIdentity {
            bot_id: Some(String::from("9999")),
            bot_username: Some(String::from("clitalk-bot")),
        });
        telemetry.record(DiscordEvent::new(DiscordEventKind::Connected, "connected"));
        telemetry
            .record(DiscordEvent::new(DiscordEventKind::OutgoingMessage, "hi").with_channel("c-1"));
        let health = state.discord_health();
        assert_eq!(health.state, "connected");
        assert_eq!(health.bot_id.as_deref(), Some("9999"));
        assert_eq!(health.bot_username.as_deref(), Some("clitalk-bot"));
        assert!(health.last_connected_at.is_some());
        assert!(health.recent_event_count >= 2);
    }

    #[test]
    fn discord_health_reports_disconnected_after_disconnect() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind};

        let state = AppState::new(RuntimeConfig::default());
        let telemetry = state.discord_telemetry();
        telemetry.mark_runtime_initialised();
        let mut connected = DiscordEvent::new(DiscordEventKind::Connected, "c");
        connected.recorded_at = 1_000;
        telemetry.record(connected);
        let mut disconnected = DiscordEvent::new(DiscordEventKind::Disconnected, "d");
        disconnected.recorded_at = 2_000;
        telemetry.record(disconnected);
        let health = state.discord_health();
        assert_eq!(health.state, "disconnected");
        assert_eq!(health.last_disconnected_at, Some(2_000));
        assert_eq!(health.last_connected_at, Some(1_000));
    }

    #[test]
    fn discord_health_records_error_event_fields() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind};

        let state = AppState::new(RuntimeConfig::default());
        let telemetry = state.discord_telemetry();
        telemetry.mark_runtime_initialised();
        let mut err_event =
            DiscordEvent::new(DiscordEventKind::Error, "boom").with_error("boom detail");
        err_event.recorded_at = 5_000;
        telemetry.record(err_event);
        let health = state.discord_health();
        assert_eq!(health.last_error.as_deref(), Some("boom detail"));
        assert_eq!(health.last_error_at, Some(5_000));
    }

    #[test]
    fn demo_nudge_fires_on_turn_10_of_12() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let mut nudged: Vec<u64> = Vec::new();
        for turn in 1..=12u64 {
            let due = state.bump_memory_nudge("sess_demo");
            println!(
                "turn {turn:>2}: nudge={}",
                if due { "YES（附提醒）" } else { "no" }
            );
            if due {
                nudged.push(turn);
            }
        }
        assert_eq!(nudged, vec![10], "12 回合中只有第 10 回合觸發 nudge");
        assert!(!state.bump_memory_nudge("sess_other"));
    }

    #[test]
    fn nudge_respects_config_period_and_disable() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.memory_nudge_every_turns = 3;
        let state = AppState::new(config);
        let fired: Vec<u64> = (1..=12u64)
            .filter(|_| state.bump_memory_nudge("s"))
            .collect();
        assert_eq!(fired.len(), 4);

        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.memory_nudge_enabled = false;
        let state = AppState::new(config);
        assert!((1..=30).all(|_| !state.bump_memory_nudge("s")));

        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.memory_nudge_every_turns = 0;
        let state = AppState::new(config);
        assert!(state.bump_memory_nudge("s"));
    }

    #[test]
    fn internal_turn_guard_claim_release_and_attempts() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        assert!(state.claim_internal_turn("self-review:s1"));
        assert!(!state.claim_internal_turn("self-review:s1"));
        assert!(state.claim_internal_turn("self-review:s2"));
        state.release_internal_turn("self-review:s1");
        assert!(state.claim_internal_turn("self-review:s1"));
        assert_eq!(state.internal_turn_attempts("schedule-review:x"), 0);
        assert_eq!(state.bump_internal_turn_attempts("schedule-review:x"), 1);
        assert_eq!(state.bump_internal_turn_attempts("schedule-review:x"), 2);
        assert_eq!(state.internal_turn_attempts("schedule-review:x"), 2);
    }

    /// set 後只能 take 一次，第二次 take 回 `None`。
    #[test]
    fn pending_inject_set_take_roundtrip() {
        let state = AppState::new(RuntimeConfig::default());
        state.set_pending_inject("sess_x", "local".into(), vec!["m1".into(), "m2".into()]);
        let taken = state.take_pending_inject("sess_x").expect("some");
        assert_eq!(taken.identity, "local");
        assert_eq!(taken.memory_ids, vec!["m1".to_string(), "m2".to_string()]);
        assert!(state.take_pending_inject("sess_x").is_none());
    }

    /// 同一條記憶同一天 5 次 +0.02 累到 0.10，第 6 次被守門擋下。
    #[test]
    fn daily_trust_gain_caps() {
        let state = AppState::new(RuntimeConfig::default());
        for i in 0..5 {
            assert!(
                state.try_consume_daily_trust_gain("mem_cap", 0.02),
                "gain {i} should pass"
            );
        }
        assert!(
            !state.try_consume_daily_trust_gain("mem_cap", 0.02),
            "6th gain should be gated"
        );
        assert!(state.try_consume_daily_trust_gain("mem_other", 0.02));
    }
}

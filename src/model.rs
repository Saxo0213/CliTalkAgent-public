use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    Claude,
    Codex,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
    #[serde(rename = "project")]
    Legacy,
    Butler,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Active,
    Archived,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    #[serde(rename = "project")]
    Legacy,
    Chore,
    Persistent,
}

impl TaskKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Legacy => "project",
            Self::Chore => "chore",
            Self::Persistent => "persistent",
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    InProgress,
    Waiting,
    Blocked,
    Review,
    Failed,
    Done,
    Archived,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ButlerKind {
    System,
    #[serde(rename = "project")]
    Legacy,
    Dd,
    Git,
    Memory,
    Schedule,
    Custom,
}

impl Default for ButlerKind {
    fn default() -> Self {
        Self::Custom
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub name: String,
    pub provider: Provider,
    #[serde(default)]
    pub source_id: Option<String>,
    pub kind: SessionKind,
    pub root_agent_id: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub subsystem: Option<String>,
    #[serde(default)]
    pub display_role: Option<String>,
    pub cwd: String,
    pub created_at: u128,
    pub status: SessionStatus,
    pub provider_session_id: Option<String>,
    pub discord_category_id: Option<String>,
    #[serde(default)]
    pub completed_at: Option<u128>,
    #[serde(default)]
    pub archived_at: Option<u128>,
}

/// 把使用者輸入正規化成合法的 claude 模型別名（haiku／sonnet／opus）；不合法回 `None`。
pub fn normalize_model_alias(input: &str) -> Option<&'static str> {
    match input.trim().to_ascii_lowercase().as_str() {
        "haiku" => Some("haiku"),
        "sonnet" => Some("sonnet"),
        "opus" => Some("opus"),
        _ => None,
    }
}

pub fn normalize_model_for_provider(
    provider: &Provider,
    input: &str,
) -> Result<Option<String>, &'static str> {
    if input.is_empty() {
        return Ok(None);
    }
    let trimmed = input.trim();
    if trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("reset")
        || trimmed == "預設"
    {
        return Ok(None);
    }
    match provider {
        Provider::Claude => normalize_model_alias(trimmed)
            .map(|model| Some(model.to_string()))
            .ok_or("unknown Claude model (use haiku / sonnet / opus / default)"),
        Provider::Codex => {
            if trimmed.is_empty()
                || trimmed.len() > 128
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "haiku" | "sonnet" | "opus"
                )
                || !trimmed.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '/' | '-')
                })
            {
                return Err(
                    "invalid Codex model ID (use letters, numbers, . _ : / -; max 128 characters)",
                );
            }
            Ok(Some(trimmed.to_string()))
        }
    }
}

#[cfg(test)]
mod provider_model_tests {
    use super::{Provider, normalize_model_for_provider};

    #[test]
    fn claude_accepts_only_known_aliases_and_default() {
        assert_eq!(
            normalize_model_for_provider(&Provider::Claude, "default"),
            Ok(None)
        );
        assert_eq!(
            normalize_model_for_provider(&Provider::Claude, " OPUS "),
            Ok(Some(String::from("opus")))
        );
        assert!(normalize_model_for_provider(&Provider::Claude, "gpt-5").is_err());
    }

    #[test]
    fn codex_accepts_safe_raw_model_ids() {
        assert_eq!(
            normalize_model_for_provider(&Provider::Codex, "gpt-5.2-codex"),
            Ok(Some(String::from("gpt-5.2-codex")))
        );
        assert_eq!(
            normalize_model_for_provider(&Provider::Codex, "default"),
            Ok(None)
        );
    }

    #[test]
    fn codex_rejects_blank_control_whitespace_and_overlong_ids() {
        for invalid in ["   ", "gpt 5", "gpt\n5"] {
            assert!(
                normalize_model_for_provider(&Provider::Codex, invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert!(normalize_model_for_provider(&Provider::Codex, &"x".repeat(129)).is_err());
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: String,
    pub butler_id: String,
    pub kind: TaskKind,
    pub title: String,
    pub description: String,
    pub status: TaskStatus,
    pub session_id: Option<String>,
    pub summary: Option<String>,
    pub requested_by: Option<String>,
    #[serde(default)]
    pub requester_session_id: Option<String>,
    #[serde(default)]
    pub requester_agent_id: Option<String>,
    pub created_at: u128,
    pub updated_at: u128,
    #[serde(default)]
    pub completed_at: Option<u128>,
    #[serde(default)]
    pub archived_at: Option<u128>,
    #[serde(default)]
    pub schedule_id: Option<String>,
    #[serde(default)]
    pub tool_evidence: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Butler {
    pub id: String,
    pub nick: String,
    #[serde(default)]
    pub kind: ButlerKind,
    pub provider: Provider,
    pub data_dir: Option<String>,
    pub persona_path: Option<String>,
    pub skills: Vec<String>,
    pub mcps: Vec<String>,
    #[serde(default = "default_use_global_tools")]
    pub use_global_tools: bool,
    #[serde(default)]
    pub builtin_tools: Vec<String>,
    pub created_at: u128,
}

/// `use_global_tools` 的 serde 預設值：`true`。
fn default_use_global_tools() -> bool {
    true
}

/// Skill 生命週期狀態：`Active` 為正常，`Stale` 為長期未用的標記，`Archived` 為封存（停用但不刪除）。預設 `Active`。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SkillState {
    #[default]
    Active,
    Stale,
    Archived,
}

/// Skill 出身標記：`Seed` 為內建種子，`User` 為使用者建立，`Agent` 為 agent 自行沉澱。
/// 預設 `User`：缺欄位的舊紀錄一律當成站台資料，種子同步不會碰。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SkillOrigin {
    Seed,
    #[default]
    User,
    Agent,
}

/// 種子技能的內容 hash（sha256 十六進位），涵蓋 `kind`、`description`、`content`。
/// 種下或同步時記下，之後只有現值的 hash 與記錄相符（沒被改過）才可覆寫或移除。
pub fn seed_skill_hash(kind: &str, description: &str, content: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in [kind, description, content] {
        hasher.update(part.as_bytes());
        hasher.update([0u8]);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedSkill {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub content: String,
    pub enabled: bool,
    pub quarantined: bool,
    pub quarantine_reason: Option<String>,
    pub source_path: Option<String>,
    pub created_at: Option<u128>,
    pub updated_at: Option<u128>,
    #[serde(default)]
    pub use_count: u64,
    #[serde(default)]
    pub last_used_at: Option<u128>,
    #[serde(default)]
    pub state: SkillState,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub created_by: SkillOrigin,
    #[serde(default)]
    pub owner_agent_id: Option<String>,
    #[serde(default)]
    pub proposed_shared_at: Option<u128>,
}

impl Default for ImportedSkill {
    /// 空白 skill：enabled、非隔離、`Active`、`User`。
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            kind: String::from("prompt"),
            content: String::new(),
            enabled: true,
            quarantined: false,
            quarantine_reason: None,
            source_path: None,
            created_at: None,
            updated_at: None,
            use_count: 0,
            last_used_at: None,
            state: SkillState::default(),
            pinned: false,
            created_by: SkillOrigin::default(),
            owner_agent_id: None,
            proposed_shared_at: None,
        }
    }
}

/// 匯入 MCP 的傳輸類型：`Stdio` 為 spawn 子程序，`Http` 為連 streamable-http MCP server。
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum McpTransport {
    #[default]
    Stdio,
    Http,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedMcpServer {
    pub name: String,
    #[serde(default)]
    pub transport: McpTransport,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub source_path: Option<String>,
    pub enabled: bool,
}

/// 主 agent 可直接呼叫的工具目錄項：id、顯示名、對應 MCP 工具、觸發關鍵字、模型、綁定 skill 與行為旗標（direct／general）。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub id: String,
    pub display_zh: String,
    #[serde(default)]
    pub mcp_tool: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default = "default_tool_model")]
    pub model: String,
    #[serde(default)]
    pub skill: String,
    #[serde(default)]
    pub direct: bool,
    #[serde(default)]
    pub general: bool,
    #[serde(default)]
    pub toolsets: Vec<String>,
    #[serde(default = "default_tool_enabled")]
    pub enabled: bool,
}

fn default_tool_model() -> String {
    String::from(crate::site_settings::default_model())
}

fn default_tool_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolKind {
    Skill,
    Mcp,
    Adapter,
    Cx,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolStatus {
    pub name: String,
    pub kind: ToolKind,
    pub enabled: bool,
    pub available: bool,
    pub source: Option<String>,
    pub note: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleStatus {
    Active,
    Paused,
    Archived,
    #[serde(rename = "pending_review")]
    PendingReview,
}

/// 排程種類：`Butler` 為到期建 task 交由 claude 執行（預設），`Script` 為到期直接跑沙箱化 Node 腳本。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleKind {
    Butler,
    Script,
}

impl Default for ScheduleKind {
    fn default() -> Self {
        Self::Butler
    }
}

/// 程式型排程的執行時期（目前只有 Node.js）。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptRuntime {
    Node,
}

impl Default for ScriptRuntime {
    fn default() -> Self {
        Self::Node
    }
}

/// 程式型排程的腳本設定：執行時期與每次執行的逾時秒數（`None` 用全域預設）。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleScript {
    #[serde(default)]
    pub runtime: ScriptRuntime,
    #[serde(default)]
    pub timeout_seconds: Option<u64>,
}

/// 排程是否先走排程管家做點火判斷：`Off`（預設）到期直接 fire，`Always` 每次到期先跑決策回合。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScheduleJudgmentMode {
    Off,
    Always,
}

impl Default for ScheduleJudgmentMode {
    fn default() -> Self {
        Self::Off
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ButlerSchedule {
    pub id: String,
    pub butler_id: String,
    pub title: String,
    pub instruction: String,
    pub interval_seconds: Option<u64>,
    #[serde(default)]
    pub cron: Option<String>,
    pub status: ScheduleStatus,
    pub created_at: u128,
    #[serde(default)]
    pub last_run_at: Option<u128>,
    #[serde(default)]
    pub next_run_at: Option<u128>,
    #[serde(default)]
    pub archived_at: Option<u128>,
    #[serde(default)]
    pub judgment_mode: ScheduleJudgmentMode,
    #[serde(default)]
    pub deliver: Option<DeliverTarget>,
    #[serde(default)]
    pub enabled_toolsets: Vec<String>,
    #[serde(default)]
    pub last_delivery_error: Option<String>,
    #[serde(default)]
    pub last_delivery_error_at: Option<u64>,
    #[serde(default)]
    pub kind: ScheduleKind,
    #[serde(default)]
    pub script: Option<ScheduleScript>,
    #[serde(default)]
    pub consecutive_failures: u32,
    #[serde(default)]
    pub last_run_output: Option<String>,
    #[serde(default)]
    pub last_run_status: Option<String>,
    #[serde(default)]
    pub review_verdict: Option<String>,
    #[serde(default)]
    pub review_notes: Option<String>,
}

/// 排程到期時的投遞目標：平台代號與該平台的 chat/channel id。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DeliverTarget {
    pub platform: String,
    pub chat_id: String,
}

/// 工具目錄記錄，以 `tool_name` 為唯一鍵。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogRecord {
    pub tool_name: String,
    pub purpose: String,
    #[serde(default)]
    pub author_identity: Option<String>,
    pub source_job_id: String,
    pub script_ref: String,
    #[serde(default)]
    pub version: u32,
    pub review_status: String,
    pub created_at: i64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DiscordRouteKind {
    Butler,
    #[serde(rename = "project")]
    Legacy,
    User,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordRoute {
    pub id: String,
    pub channel_id: String,
    pub kind: DiscordRouteKind,
    pub butler_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    pub created_at: u128,
    #[serde(default)]
    pub pinned_message_id: Option<String>,
    #[serde(default)]
    pub last_seen_ms: Option<u128>,
    #[serde(default)]
    pub dead_since_ms: Option<u128>,
    #[serde(default)]
    pub channel_name: Option<String>,
    /// 使用者的入口頻道（系統接住使用者訊息的頻道，不可改名或刪除）。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub intake: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordSettings {
    pub token_set: bool,
    pub guild_id: Option<String>,
    pub channel_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryEntry {
    pub id: String,
    pub scope: String,
    pub text: String,
    pub tags: Vec<String>,
    pub source: Option<String>,
    pub created_at: u128,
    #[serde(default = "default_trust_score")]
    pub trust_score: f32,
    #[serde(default)]
    pub helpful_count: u32,
    #[serde(default)]
    pub retrieval_count: u32,
}

/// `MemoryEntry.trust_score` 的預設值（0.5）。
pub fn default_trust_score() -> f32 {
    0.5
}

impl TaskStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Waiting => "waiting",
            Self::Blocked => "blocked",
            Self::Review => "review",
            Self::Failed => "failed",
            Self::Done => "done",
            Self::Archived => "archived",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_deserializes_legacy_json_without_source_id() {
        let legacy = r#"{
            "id": "sess_legacy",
            "name": "Legacy session",
            "provider": "claude",
            "kind": "butler",
            "rootAgentId": "butler_default",
            "cwd": ".",
            "createdAt": 1,
            "status": "active",
            "providerSessionId": "provider-thread",
            "discordCategoryId": null
        }"#;

        let session: Session = serde_json::from_str(legacy).expect("legacy session must load");

        assert_eq!(session.source_id, None);
        assert_eq!(
            session.provider_session_id.as_deref(),
            Some("provider-thread")
        );
    }

    #[test]
    fn butler_schedule_deserializes_legacy_json_without_new_fields() {
        let legacy = r#"{
            "id": "sched_1",
            "butlerId": "butler_default",
            "title": "t",
            "instruction": "i",
            "intervalSeconds": 3600,
            "status": "active",
            "createdAt": 1
        }"#;
        let s: ButlerSchedule = serde_json::from_str(legacy).expect("legacy schedule must load");
        assert_eq!(s.deliver, None);
        assert!(s.enabled_toolsets.is_empty());
        assert_eq!(s.cron, None);
        assert_eq!(s.next_run_at, None);
        assert_eq!(s.last_delivery_error, None);
        assert_eq!(s.last_delivery_error_at, None);
        assert_eq!(s.kind, ScheduleKind::Butler);
        assert_eq!(s.script, None);
        assert_eq!(s.consecutive_failures, 0);
        assert_eq!(s.last_run_output, None);
        assert_eq!(s.last_run_status, None);
        assert_eq!(s.review_verdict, None);
        assert_eq!(s.review_notes, None);
    }

    #[test]
    fn task_deserializes_legacy_json_without_schedule_id() {
        let legacy = r#"{
            "id": "task_1",
            "butlerId": "butler_default",
            "projectId": null,
            "kind": "chore",
            "title": "t",
            "description": "d",
            "status": "pending",
            "sessionId": null,
            "summary": null,
            "requestedBy": "schedule",
            "createdAt": 1,
            "updatedAt": 1
        }"#;
        let t: Task = serde_json::from_str(legacy).expect("legacy task must load");
        assert_eq!(t.schedule_id, None);
        assert_eq!(t.completed_at, None);
        assert_eq!(t.archived_at, None);
        assert!(t.tool_evidence.is_empty());
    }

    #[test]
    fn deliver_target_roundtrips_camel_case() {
        let dt = DeliverTarget {
            platform: String::from("telegram"),
            chat_id: String::from("12345"),
        };
        let json = serde_json::to_string(&dt).unwrap();
        assert!(json.contains("\"chatId\""), "camelCase: {json}");
        let back: DeliverTarget = serde_json::from_str(&json).unwrap();
        assert_eq!(back, dt);
    }

    #[test]
    fn butler_schedule_delivery_error_fields_roundtrip() {
        let schedule = ButlerSchedule {
            id: String::from("sched_1"),
            butler_id: String::from("butler_default"),
            title: String::from("t"),
            instruction: String::from("i"),
            interval_seconds: Some(3600),
            cron: None,
            status: ScheduleStatus::Active,
            created_at: 1,
            last_run_at: None,
            next_run_at: None,
            archived_at: None,
            judgment_mode: ScheduleJudgmentMode::Off,
            deliver: Some(DeliverTarget {
                platform: String::from("discord"),
                chat_id: String::from("chan_1"),
            }),
            enabled_toolsets: Vec::new(),
            last_delivery_error: Some(String::from("送出失敗：逾時")),
            last_delivery_error_at: Some(1_720_000_000_000),
            kind: ScheduleKind::Butler,
            script: None,
            consecutive_failures: 0,
            last_run_output: None,
            last_run_status: None,
            review_verdict: None,
            review_notes: None,
        };
        let json = serde_json::to_string(&schedule).unwrap();
        assert!(json.contains("\"lastDeliveryError\""), "camelCase: {json}");
        assert!(
            json.contains("\"lastDeliveryErrorAt\""),
            "camelCase: {json}"
        );
        let back: ButlerSchedule = serde_json::from_str(&json).unwrap();
        assert_eq!(back.last_delivery_error, schedule.last_delivery_error);
        assert_eq!(back.last_delivery_error_at, schedule.last_delivery_error_at);
    }
}

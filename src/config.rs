use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// 站台設定（`<data_dir>/config.json`）。檔案裡沒寫的鍵一律取 [`RuntimeConfig::default`]，
/// 預設值只有那一處。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RuntimeConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: Option<PathBuf>,
    pub default_provider: String,
    pub permission_policy: PermissionPolicy,
    pub allow_adapter_execution: bool,
    pub auto_reply_enabled: bool,
    pub auto_start_loop: bool,
    pub allow_integrated_terminal: bool,
    pub provider_turn_timeout_seconds: u64,
    pub provider_turn_stall_seconds: u64,
    pub provider_usage_refresh_seconds: u64,
    pub provider_failover_enabled: bool,
    pub terminal_agents_enabled: bool,
    pub stream_json_enabled: bool,
    pub terminal_idle_timeout_seconds: u64,
    pub discord_coalesce_enabled: bool,
    pub reflect_enabled: bool,
    pub reflect_dry_run: bool,
    pub reflect_interval_hours: u64,
    pub reflect_similarity_threshold: f32,
    pub reflect_trust_floor: f32,
    pub reflect_min_age_days: u64,
    pub reflect_stale_age_days: u64,
    pub embed_enabled: bool,
    pub embed_min_cosine: f32,
    pub embed_model_cache_dir: Option<String>,
    pub embed_model_file: Option<String>,
    pub time_zone: Option<String>,
    pub reply_language: String,
    pub default_model: String,
    pub subagent_model: String,
    pub discord_names: DiscordNames,
    pub auto_slim_enabled: bool,
    pub auto_slim_max_turns: u64,
    pub auto_slim_max_transcript_bytes: u64,
    pub checkpoint_enabled: bool,
    pub checkpoint_min_turns: u64,
    pub checkpoint_cooldown_seconds: u64,
    pub identity_self_edit_enabled: bool,
    pub skill_audit_enabled: bool,
    pub skill_audit_interval_hours: u64,
    pub skill_audit_max_idle_days: u64,
    pub skill_audit_archive_after_days: u64,
    pub skill_audit_auto_apply: bool,
    pub memory_nudge_enabled: bool,
    pub memory_nudge_every_turns: u64,
    pub self_review_enabled: bool,
    pub self_review_every_turns: u64,
    pub schedule_script_timeout_seconds: u64,
    pub schedule_script_output_cap_bytes: usize,
    pub attachment_output_dirs: Vec<PathBuf>,
    #[serde(skip_serializing)]
    pub auth_token: Option<String>,
    #[serde(skip_serializing)]
    pub database_url: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PermissionPolicyMode {
    Auto,
    Manual,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionPolicy {
    pub mode: PermissionPolicyMode,
    pub source: String,
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

impl Default for PermissionPolicy {
    fn default() -> Self {
        Self {
            mode: PermissionPolicyMode::Auto,
            source: String::from("config"),
            allow: Vec::new(),
            deny: Vec::new(),
        }
    }
}

/// Discord 上由系統建立或辨認的分類、頻道與身分組名稱。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DiscordNames {
    pub category: String,
    pub butler_channel: String,
    pub intake_channel: String,
    pub member_role: String,
    pub manage_role: String,
}

impl Default for DiscordNames {
    fn default() -> Self {
        Self {
            category: String::from("CLItalk"),
            butler_channel: String::from("butler"),
            intake_channel: String::from("一般頻道"),
            member_role: String::from("一般成員"),
            manage_role: String::from("管理組"),
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            data_dir: default_data_dir(),
            default_provider: default_provider(),
            permission_policy: PermissionPolicy::default(),
            allow_adapter_execution: true,
            auto_reply_enabled: true,
            auto_start_loop: true,
            allow_integrated_terminal: false,
            provider_turn_timeout_seconds: default_provider_turn_timeout_seconds(),
            provider_turn_stall_seconds: default_provider_turn_stall_seconds(),
            provider_usage_refresh_seconds: default_provider_usage_refresh_seconds(),
            provider_failover_enabled: true,
            terminal_agents_enabled: true,
            stream_json_enabled: true,
            terminal_idle_timeout_seconds: default_terminal_idle_timeout_seconds(),
            discord_coalesce_enabled: true,
            reflect_enabled: true,
            reflect_dry_run: true,
            reflect_interval_hours: default_reflect_interval_hours(),
            reflect_similarity_threshold: default_reflect_similarity_threshold(),
            reflect_trust_floor: default_reflect_trust_floor(),
            reflect_min_age_days: default_reflect_min_age_days(),
            reflect_stale_age_days: default_reflect_stale_age_days(),
            embed_enabled: true,
            embed_min_cosine: default_embed_min_cosine(),
            embed_model_cache_dir: None,
            embed_model_file: None,
            time_zone: None,
            reply_language: default_reply_language(),
            default_model: default_model(),
            subagent_model: default_subagent_model(),
            discord_names: DiscordNames::default(),
            auto_slim_enabled: true,
            auto_slim_max_turns: default_auto_slim_max_turns(),
            auto_slim_max_transcript_bytes: default_auto_slim_max_transcript_bytes(),
            checkpoint_enabled: true,
            checkpoint_min_turns: default_checkpoint_min_turns(),
            checkpoint_cooldown_seconds: default_checkpoint_cooldown_seconds(),
            identity_self_edit_enabled: true,
            skill_audit_enabled: true,
            skill_audit_interval_hours: default_skill_audit_interval_hours(),
            skill_audit_max_idle_days: default_skill_audit_max_idle_days(),
            skill_audit_archive_after_days: default_skill_audit_archive_after_days(),
            skill_audit_auto_apply: false,
            memory_nudge_enabled: true,
            memory_nudge_every_turns: default_memory_nudge_every_turns(),
            self_review_enabled: true,
            self_review_every_turns: default_self_review_every_turns(),
            schedule_script_timeout_seconds: default_schedule_script_timeout_seconds(),
            schedule_script_output_cap_bytes: default_schedule_script_output_cap_bytes(),
            attachment_output_dirs: Vec::new(),
            auth_token: None,
            database_url: None,
        }
    }
}

/// 程式型排程逾時預設值（30 秒）。
fn default_schedule_script_timeout_seconds() -> u64 {
    30
}

/// nudge 週期預設值：每 10 個 chat 回合。
fn default_memory_nudge_every_turns() -> u64 {
    10
}

/// 自省觸發量預設值：累積 5 個完成回合。
fn default_self_review_every_turns() -> u64 {
    5
}

/// 程式型排程輸出上限預設值（64 KiB）。
fn default_schedule_script_output_cap_bytes() -> usize {
    65536
}

impl RuntimeConfig {
    pub fn load_from_data_dir(data_dir: Option<&Path>) -> io::Result<Option<Self>> {
        let Some(data_dir) = data_dir else {
            return Ok(None);
        };
        let path = data_dir.join("config.json");
        if !path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(path)?;
        let raw = raw.trim_start_matches('\u{feff}');
        serde_json::from_str(raw).map(Some).map_err(|err| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid config: {err}"))
        })
    }

    pub fn addr(&self) -> SocketAddr {
        format!("{}:{}", self.host, self.port)
            .parse()
            .unwrap_or_else(|_| SocketAddr::from(([127, 0, 0, 1], self.port)))
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_else(|_| String::from("null"))
    }

    /// 程式型排程逾時（秒），clamp 到 5..=300。
    pub fn script_timeout_seconds(&self) -> u64 {
        self.schedule_script_timeout_seconds.clamp(5, 300)
    }

    /// 程式型排程輸出上限（位元組），clamp 到 1024..=1_048_576。
    pub fn script_output_cap_bytes(&self) -> usize {
        self.schedule_script_output_cap_bytes.clamp(1024, 1_048_576)
    }

    /// 回合停滯偵測門檻。`0` 回 `None`（停用）；非零時下限為 30 秒。
    pub fn turn_stall_duration(&self) -> Option<Duration> {
        match self.provider_turn_stall_seconds {
            0 => None,
            seconds => Some(Duration::from_secs(seconds.max(30))),
        }
    }
}

/// 語意召回 cosine 門檻預設值（0.84）。
fn default_embed_min_cosine() -> f32 {
    0.84
}

/// 提示詞要求的回覆語言預設值。
fn default_reply_language() -> String {
    String::from("繁體中文")
}

/// 主 agent 的 claude 模型別名預設值。
fn default_model() -> String {
    String::from("opus")
}

/// 工具子 agent 的 claude 模型別名預設值。
fn default_subagent_model() -> String {
    String::from("haiku")
}

fn default_terminal_idle_timeout_seconds() -> u64 {
    600
}

fn default_host() -> String {
    String::from("127.0.0.1")
}

fn default_port() -> u16 {
    4318
}

/// 預設 data_dir：一般組建為 `.clitalk-rust`，測試組建為 `None`。
fn default_data_dir() -> Option<PathBuf> {
    if cfg!(test) {
        None
    } else {
        Some(PathBuf::from(".clitalk-rust"))
    }
}

fn default_provider() -> String {
    String::from("claude")
}

fn default_provider_turn_timeout_seconds() -> u64 {
    900
}

/// 停滯門檻預設值（120 秒）。
fn default_provider_turn_stall_seconds() -> u64 {
    120
}

fn default_provider_usage_refresh_seconds() -> u64 {
    300
}

fn default_reflect_interval_hours() -> u64 {
    6
}

fn default_reflect_similarity_threshold() -> f32 {
    0.9
}

fn default_reflect_trust_floor() -> f32 {
    0.3
}

fn default_reflect_min_age_days() -> u64 {
    30
}

fn default_reflect_stale_age_days() -> u64 {
    90
}

fn default_auto_slim_max_turns() -> u64 {
    120
}

fn default_auto_slim_max_transcript_bytes() -> u64 {
    8_000_000
}

fn default_checkpoint_min_turns() -> u64 {
    30
}

fn default_checkpoint_cooldown_seconds() -> u64 {
    3600
}

fn default_skill_audit_interval_hours() -> u64 {
    24
}

fn default_skill_audit_max_idle_days() -> u64 {
    30
}

fn default_skill_audit_archive_after_days() -> u64 {
    30
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use super::RuntimeConfig;

    /// 檔案沒寫的鍵與 `Default` 一致（缺鍵不會把功能關掉）。
    #[test]
    fn missing_keys_take_the_same_values_as_default() {
        let empty: RuntimeConfig = serde_json::from_str("{}").expect("empty config");
        assert_eq!(empty.to_json(), RuntimeConfig::default().to_json());
        assert!(empty.terminal_agents_enabled);
        assert!(empty.stream_json_enabled);
    }

    /// 解析失敗回錯誤，不靜默改用預設值。
    #[test]
    fn broken_config_is_an_error() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-rust-config-broken-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), r#"{"port": "not a number""#).expect("write");
        assert!(RuntimeConfig::load_from_data_dir(Some(&dir)).is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn loads_config_from_data_dir() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"host":"0.0.0.0","port":4999,"dataDir":".x","defaultProvider":"codex"}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert_eq!(config.host, "0.0.0.0");
        assert_eq!(config.port, 4999);
        assert_eq!(config.default_provider, "codex");
        assert_eq!(
            config.permission_policy.mode,
            super::PermissionPolicyMode::Auto
        );
        assert!(config.allow_adapter_execution);
        assert!(config.auto_reply_enabled);
        assert!(config.auto_start_loop);
        assert!(!config.allow_integrated_terminal);
        assert!(
            config.provider_failover_enabled,
            "account-aware failover must default on when the field is absent"
        );
        assert_eq!(config.provider_turn_timeout_seconds, 900);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn loads_config_that_still_carries_retired_provider_switch_keys() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-rust-config-retired-switch-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"port":4318,"sessionQuotaManagementEnabled":false,"providerSwitchThresholdPercent":100,"providerUsageRefreshSeconds":600}"#,
        )
        .expect("write config");
        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert_eq!(config.port, 4318);
        assert_eq!(config.provider_usage_refresh_seconds, 600);
        assert!(config.provider_failover_enabled);
        let json = config.to_json();
        assert!(!json.contains("sessionQuotaManagementEnabled"));
        assert!(!json.contains("providerSwitchThresholdPercent"));
        assert!(json.contains("\"providerFailoverEnabled\":true"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn to_json_omits_auth_token_and_database_url() {
        let mut config = RuntimeConfig::default();
        config.auth_token = Some(String::from("super-secret-god-token"));
        config.database_url = Some(String::from("postgres://secret"));
        let json = config.to_json();
        assert!(!json.contains("authToken"), "authToken must not serialize");
        assert!(
            !json.contains("super-secret-god-token"),
            "god token value must not leak"
        );
        assert!(
            !json.contains("databaseUrl"),
            "databaseUrl must not serialize"
        );
    }

    #[test]
    fn config_persist_roundtrip_survives_auth_token_skip() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-rust-config-redact-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"port":4321,"allowIntegratedTerminal":true}"#,
        )
        .expect("write config");
        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert_eq!(config.port, 4321);
        assert!(config.allow_integrated_terminal);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn loads_provider_timeout_settings() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-timeout-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"providerTurnTimeoutSeconds":1200,"taskRunnerTimeoutSeconds":1500}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert_eq!(config.provider_turn_timeout_seconds, 1200);
        assert_eq!(config.provider_turn_stall_seconds, 120);
        assert_eq!(config.turn_stall_duration(), Some(Duration::from_secs(120)));

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn turn_stall_duration_honours_disable_and_floor() {
        let mut config = RuntimeConfig::default();
        assert_eq!(config.provider_turn_stall_seconds, 120);
        assert_eq!(config.provider_turn_timeout_seconds, 900);
        config.provider_turn_stall_seconds = 0;
        assert_eq!(config.turn_stall_duration(), None);
        config.provider_turn_stall_seconds = 5;
        assert_eq!(config.turn_stall_duration(), Some(Duration::from_secs(30)));
        config.provider_turn_stall_seconds = 300;
        assert_eq!(config.turn_stall_duration(), Some(Duration::from_secs(300)));
    }

    #[test]
    fn auto_slim_defaults_when_absent() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-auto-slim-defaults-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), r#"{"port":5001}"#).expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(config.auto_slim_enabled);
        assert_eq!(config.auto_slim_max_turns, 120);
        assert_eq!(config.auto_slim_max_transcript_bytes, 8_000_000);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn auto_slim_explicit_values_override_defaults() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-auto-slim-override-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"autoSlimEnabled":false,"autoSlimMaxTurns":50,"autoSlimMaxTranscriptBytes":1000}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(!config.auto_slim_enabled);
        assert_eq!(config.auto_slim_max_turns, 50);
        assert_eq!(config.auto_slim_max_transcript_bytes, 1000);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn checkpoint_defaults_when_absent() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-checkpoint-defaults-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), r#"{"port":5002}"#).expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(config.checkpoint_enabled);
        assert_eq!(config.checkpoint_min_turns, 30);
        assert_eq!(config.checkpoint_cooldown_seconds, 3600);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn checkpoint_explicit_values_override_defaults() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-checkpoint-override-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"checkpointEnabled":false,"checkpointMinTurns":5,"checkpointCooldownSeconds":60}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(!config.checkpoint_enabled);
        assert_eq!(config.checkpoint_min_turns, 5);
        assert_eq!(config.checkpoint_cooldown_seconds, 60);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn skill_audit_defaults_when_absent() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-skill-audit-defaults-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), r#"{"port":5003}"#).expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(config.skill_audit_enabled);
        assert_eq!(config.skill_audit_interval_hours, 24);
        assert_eq!(config.skill_audit_max_idle_days, 30);
        assert_eq!(config.skill_audit_archive_after_days, 30);
        assert!(!config.skill_audit_auto_apply);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn script_schedule_config_defaults_and_clamps() {
        let config = RuntimeConfig::default();
        assert_eq!(config.schedule_script_timeout_seconds, 30);
        assert_eq!(config.schedule_script_output_cap_bytes, 65536);
        assert_eq!(config.script_timeout_seconds(), 30);
        assert_eq!(config.script_output_cap_bytes(), 65536);

        let mut low = RuntimeConfig::default();
        low.schedule_script_timeout_seconds = 1;
        low.schedule_script_output_cap_bytes = 10;
        assert_eq!(low.script_timeout_seconds(), 5);
        assert_eq!(low.script_output_cap_bytes(), 1024);

        let mut high = RuntimeConfig::default();
        high.schedule_script_timeout_seconds = 100_000;
        high.schedule_script_output_cap_bytes = 999_999_999;
        assert_eq!(high.script_timeout_seconds(), 300);
        assert_eq!(high.script_output_cap_bytes(), 1_048_576);
    }

    #[test]
    fn memory_nudge_and_self_review_defaults_when_absent() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-nudge-review-defaults-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(dir.join("config.json"), r#"{"port":5004}"#).expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(config.memory_nudge_enabled);
        assert_eq!(config.memory_nudge_every_turns, 10);
        assert!(config.self_review_enabled);
        assert_eq!(config.self_review_every_turns, 5);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn memory_nudge_and_self_review_explicit_values_override_defaults() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-nudge-review-override-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"memoryNudgeEnabled":false,"memoryNudgeEveryTurns":3,"selfReviewEnabled":false,"selfReviewEveryTurns":9}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(!config.memory_nudge_enabled);
        assert_eq!(config.memory_nudge_every_turns, 3);
        assert!(!config.self_review_enabled);
        assert_eq!(config.self_review_every_turns, 9);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn skill_audit_explicit_values_override_defaults() {
        let dir = std::env::temp_dir().join("clitalk-rust-config-skill-audit-override-test");
        let _ = fs::create_dir_all(&dir);
        fs::write(
            dir.join("config.json"),
            r#"{"skillAuditEnabled":false,"skillAuditIntervalHours":6,"skillAuditMaxIdleDays":10,"skillAuditArchiveAfterDays":12,"skillAuditAutoApply":true}"#,
        )
        .expect("write config");

        let config = RuntimeConfig::load_from_data_dir(Some(&dir))
            .expect("load")
            .expect("config exists");
        assert!(!config.skill_audit_enabled);
        assert_eq!(config.skill_audit_interval_hours, 6);
        assert_eq!(config.skill_audit_max_idle_days, 10);
        assert_eq!(config.skill_audit_archive_after_days, 12);
        assert!(config.skill_audit_auto_apply);

        let _ = fs::remove_dir_all(dir);
    }
}

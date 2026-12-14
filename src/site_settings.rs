use std::sync::OnceLock;

use crate::config::{DiscordNames, RuntimeConfig};

/// 跟安裝地點或使用者相關、整個行程共用的設定：時區、回覆語言、預設模型、Discord 名稱。
/// 啟動時由 [`init`] 從 `config.json` 建立一次；沒初始化時（測試、MCP stdio）用預設值。
#[derive(Clone, Debug)]
pub struct SiteSettings {
    pub utc_offset_min: i32,
    pub reply_language: String,
    pub default_model: String,
    pub subagent_model: String,
    pub discord: DiscordNames,
}

static SITE: OnceLock<SiteSettings> = OnceLock::new();

impl SiteSettings {
    /// 由設定檔建立：`timeZone` 未設或格式錯時用系統本地時區；模型別名不合法時退回預設值。
    pub fn from_config(config: &RuntimeConfig) -> Self {
        let defaults = RuntimeConfig::default();
        let utc_offset_min = config
            .time_zone
            .as_deref()
            .and_then(parse_utc_offset)
            .unwrap_or_else(system_utc_offset_min);
        let reply_language = non_empty(&config.reply_language)
            .unwrap_or(defaults.reply_language.as_str())
            .to_string();
        let model = |value: &str, fallback: &str| {
            crate::model::normalize_model_alias(value)
                .unwrap_or(fallback)
                .to_string()
        };
        Self {
            utc_offset_min,
            reply_language,
            default_model: model(&config.default_model, &defaults.default_model),
            subagent_model: model(&config.subagent_model, &defaults.subagent_model),
            discord: discord_names_or_default(&config.discord_names),
        }
    }
}

/// 啟動時呼叫一次；之後再呼叫不會覆寫。
pub fn init(config: &RuntimeConfig) {
    let _ = SITE.set(SiteSettings::from_config(config));
}

/// 目前生效的站台設定。
pub fn get() -> &'static SiteSettings {
    SITE.get_or_init(|| SiteSettings::from_config(&RuntimeConfig::default()))
}

/// 當地時區相對 UTC 的分鐘偏移。
pub fn utc_offset_min() -> i32 {
    get().utc_offset_min
}

/// 提示詞要求的回覆語言（例如「繁體中文」）。
pub fn reply_language() -> &'static str {
    get().reply_language.as_str()
}

/// 主 agent 的 claude 模型別名。
pub fn default_model() -> &'static str {
    get().default_model.as_str()
}

/// 工具子 agent 的 claude 模型別名。
pub fn subagent_model() -> &'static str {
    get().subagent_model.as_str()
}

/// Discord 分類、頻道與身分組名稱。
pub fn discord_names() -> &'static DiscordNames {
    &get().discord
}

/// 提示詞與種子內容裡代表「回覆語言」的記號，送出前由 [`localize`] 換成設定值。
pub const REPLY_LANGUAGE_TOKEN: &str = "〈回覆語言〉";

/// 提示詞與種子內容裡代表「當地時間」的記號，送出前由 [`localize`] 換成 [`local_time_phrase`]。
pub const LOCAL_TIME_TOKEN: &str = "〈當地時間〉";

/// 把文字裡的站台記號換成目前設定值。
pub fn localize(text: &str) -> String {
    let mut out = text.replace(REPLY_LANGUAGE_TOKEN, reply_language());
    if out.contains(LOCAL_TIME_TOKEN) {
        out = out.replace(LOCAL_TIME_TOKEN, &local_time_phrase());
    }
    out
}

/// 提示詞裡描述時間基準的片語，例如「當地時間（UTC+08:00）」。
pub fn local_time_phrase() -> String {
    format!("當地時間（{}）", utc_offset_label(utc_offset_min()))
}

/// 分鐘偏移 → `UTC+08:00`／`UTC-05:30`／`UTC+00:00`。
pub fn utc_offset_label(offset_min: i32) -> String {
    let sign = if offset_min < 0 { '-' } else { '+' };
    let abs = offset_min.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
}

/// 解析時區設定：`+08:00`、`-0530`、`UTC+8`、`GMT-3`、`UTC`、`Z`。不合法回 `None`。
pub fn parse_utc_offset(raw: &str) -> Option<i32> {
    let text = raw.trim();
    let upper = text.to_ascii_uppercase();
    let rest = upper
        .strip_prefix("UTC")
        .or_else(|| upper.strip_prefix("GMT"))
        .unwrap_or(upper.as_str())
        .trim();
    if rest.is_empty() || rest == "Z" {
        return (!text.is_empty()).then_some(0);
    }
    let (sign, digits) = match rest.as_bytes()[0] {
        b'+' => (1, &rest[1..]),
        b'-' => (-1, &rest[1..]),
        _ => return None,
    };
    let (hours, minutes) = match digits.split_once(':') {
        Some((h, m)) => (h, m),
        None if digits.len() > 2 => digits.split_at(digits.len() - 2),
        None => (digits, "0"),
    };
    let hours: i32 = hours.parse().ok()?;
    let minutes: i32 = minutes.parse().ok()?;
    if !(0..=14).contains(&hours) || !(0..60).contains(&minutes) {
        return None;
    }
    Some(sign * (hours * 60 + minutes))
}

fn non_empty(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

/// 空白名稱退回預設名稱（Discord 不接受空白名稱）。
fn discord_names_or_default(names: &DiscordNames) -> DiscordNames {
    let defaults = DiscordNames::default();
    let pick = |value: &str, fallback: &str| non_empty(value).unwrap_or(fallback).to_string();
    DiscordNames {
        category: pick(&names.category, &defaults.category),
        butler_channel: pick(&names.butler_channel, &defaults.butler_channel),
        intake_channel: pick(&names.intake_channel, &defaults.intake_channel),
        member_role: pick(&names.member_role, &defaults.member_role),
        manage_role: pick(&names.manage_role, &defaults.manage_role),
    }
}

/// 系統本地時區的目前偏移（分鐘）；查不到時回 0（UTC）。
#[cfg(windows)]
fn system_utc_offset_min() -> i32 {
    #[repr(C)]
    struct SystemTime {
        fields: [u16; 8],
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
    }
    unsafe extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    const TIME_ZONE_ID_INVALID: u32 = 0xFFFF_FFFF;
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;
    let mut info = TimeZoneInformation {
        bias: 0,
        standard_name: [0; 32],
        standard_date: SystemTime { fields: [0; 8] },
        standard_bias: 0,
        daylight_name: [0; 32],
        daylight_date: SystemTime { fields: [0; 8] },
        daylight_bias: 0,
    };
    // SAFETY: `info` 是對齊、可寫的 TIME_ZONE_INFORMATION 結構，函式只寫入它。
    let id = unsafe { GetTimeZoneInformation(&mut info) };
    if id == TIME_ZONE_ID_INVALID {
        return 0;
    }
    let extra = if id == TIME_ZONE_ID_DAYLIGHT {
        info.daylight_bias
    } else {
        info.standard_bias
    };
    -(info.bias + extra)
}

/// 系統本地時區的目前偏移（分鐘）：讀 `date +%z`；查不到時回 0（UTC）。
#[cfg(not(windows))]
fn system_utc_offset_min() -> i32 {
    std::process::Command::new("date")
        .arg("+%z")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|text| parse_utc_offset(&text))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_common_offset_spellings() {
        assert_eq!(parse_utc_offset("+08:00"), Some(480));
        assert_eq!(parse_utc_offset("UTC+8"), Some(480));
        assert_eq!(parse_utc_offset("gmt-3"), Some(-180));
        assert_eq!(parse_utc_offset("-0530"), Some(-330));
        assert_eq!(parse_utc_offset("+0545"), Some(345));
        assert_eq!(parse_utc_offset("UTC"), Some(0));
        assert_eq!(parse_utc_offset("Z"), Some(0));
        assert_eq!(parse_utc_offset(""), None);
        assert_eq!(parse_utc_offset("Mars/Olympus"), None);
        assert_eq!(parse_utc_offset("+25:00"), None);
    }

    #[test]
    fn labels_offsets_with_sign_and_minutes() {
        assert_eq!(utc_offset_label(480), "UTC+08:00");
        assert_eq!(utc_offset_label(-330), "UTC-05:30");
        assert_eq!(utc_offset_label(0), "UTC+00:00");
    }

    #[test]
    fn from_config_reads_settings_and_falls_back_on_bad_values() {
        let mut config = RuntimeConfig::default();
        config.time_zone = Some(String::from("-03:00"));
        config.reply_language = String::from("English");
        config.default_model = String::from("Sonnet");
        config.subagent_model = String::from("not-a-model");
        config.discord_names.intake_channel = String::from("lobby");
        config.discord_names.member_role = String::from("  ");
        let site = SiteSettings::from_config(&config);
        assert_eq!(site.utc_offset_min, -180);
        assert_eq!(site.reply_language, "English");
        assert_eq!(site.default_model, "sonnet");
        assert_eq!(site.subagent_model, "haiku");
        assert_eq!(site.discord.intake_channel, "lobby");
        assert_eq!(
            site.discord.member_role,
            DiscordNames::default().member_role
        );
    }
}

/// MCP 呼叫者的授權級別。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallerClass {
    Owner,
    PlatformUser { platform: String, id: String },
    Background,
}

/// 對某次工具呼叫的裁決。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(String),
}

/// PlatformUser 對某工具的裁決來源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    ExplicitDeny,
    UnknownDeny,
}

pub const PLATFORM_USER_ALLOW: &[&str] = &[
    "save_memory",
    "search_memory",
    "recall_memory",
    "semantic_memory",
    "rate_memory",
    "locate_term",
    "read_my_identity",
    "update_my_identity",
    "create_schedule",
    "create_script_schedule",
    "list_schedules",
    "cancel_schedule",
    "update_schedule",
    "request_tool",
    "adopt_tool",
    "set_tool_params",
    "search_tools",
    "factory_job_status",
    "answer_tool_questions",
    "system_updates",
    "checkpoint_session",
    "ask_permission",
    "notify_owner",
    "list_toolsets",
    "manage_skill",
    "search_skills",
    "create_discord_channel",
    "watch_discord_channel",
    "unwatch_discord_channel",
    "rename_discord_channel",
    "delete_discord_channel",
    "list_discord_channels",
];

pub const PLATFORM_USER_DENY: &[&str] = &[
    "approve_discord_pairing",
    "revoke_discord_pairing",
    "list_discord_pairings",
    "approve_web_pairing",
    "revoke_web_pairing",
    "list_web_pairings",
    "schedule_backend_rebuild_restart",
    "curate_skills",
    "system_status",
    "discord_health",
    "discord_recent_events",
    "send_discord_message",
    "file_read",
    "file_write",
    "file_tree",
    "archive_session",
    "set_task_status",
    "complete_task",
    "list_sessions",
    "list_tasks",
    "permission_policy",
];

/// 每支硬編橋接工具的身分／目標綁定宣告；只由測試 `every_bridge_tool_declares_its_binding` 核對。
#[cfg(test)]
pub const TOOL_BINDINGS: &[(&str, &str)] = &[
    ("list_sessions", "owner 專用（PlatformUser 拒）"),
    ("archive_session", "owner 專用（PlatformUser 拒）"),
    (
        "checkpoint_session",
        "可信 _caller_session；sessionId 只收 Owner",
    ),
    ("list_tasks", "owner 專用（PlatformUser 拒）"),
    ("set_task_status", "owner 專用（PlatformUser 拒）"),
    ("system_status", "owner 專用（PlatformUser 拒）"),
    ("permission_policy", "owner 專用（PlatformUser 拒）"),
    ("ask_permission", "請求送往擁有者的介面（目標固定）"),
    ("save_memory", "記憶 principal＝可信 identity"),
    ("search_memory", "記憶 principal＝可信 identity"),
    ("recall_memory", "記憶 principal＝可信 identity"),
    ("locate_term", "記憶 principal＝可信 identity"),
    ("semantic_memory", "記憶 principal＝可信 identity"),
    (
        "rate_memory",
        "記憶 principal＝可信 identity；只改該 principal 看得到的列",
    ),
    (
        "manage_skill",
        "技能空間＝personal_skill_scope（identity／_caller_session）",
    ),
    (
        "search_skills",
        "技能空間＝personal_skill_scope（identity／_caller_session）",
    ),
    ("curate_skills", "owner 專用（PlatformUser 拒）"),
    ("file_tree", "owner 專用（PlatformUser 拒）；路徑限 sandbox"),
    ("file_read", "owner 專用（PlatformUser 拒）；路徑限 sandbox"),
    (
        "file_write",
        "owner 專用（PlatformUser 拒）；路徑限 sandbox",
    ),
    ("complete_task", "owner 專用（PlatformUser 拒）"),
    (
        "schedule_backend_rebuild_restart",
        "owner 專用（PlatformUser 拒）",
    ),
    ("discord_health", "owner 專用（PlatformUser 拒）"),
    ("discord_recent_events", "owner 專用（PlatformUser 拒）"),
    ("send_discord_message", "owner 專用（PlatformUser 拒）"),
    ("list_discord_pairings", "owner 專用（PlatformUser 拒）"),
    ("approve_discord_pairing", "owner 專用（PlatformUser 拒）"),
    ("revoke_discord_pairing", "owner 專用（PlatformUser 拒）"),
    (
        "create_discord_channel",
        "使用者＝discord_channel_caller；分類＝其既有路由的分類",
    ),
    (
        "watch_discord_channel",
        "使用者＝discord_channel_caller；平台使用者只認已綁給自己的頻道",
    ),
    (
        "unwatch_discord_channel",
        "使用者＝discord_channel_caller；只動綁給自己的路由",
    ),
    (
        "rename_discord_channel",
        "使用者＝discord_channel_caller；只動綁給自己的路由",
    ),
    (
        "delete_discord_channel",
        "使用者＝discord_channel_caller；只動綁給自己的路由",
    ),
    (
        "list_discord_channels",
        "使用者＝discord_channel_caller；只列綁給自己的路由",
    ),
    ("list_web_pairings", "owner 專用（PlatformUser 拒）"),
    ("approve_web_pairing", "owner 專用（PlatformUser 拒）"),
    ("revoke_web_pairing", "owner 專用（PlatformUser 拒）"),
    ("notify_owner", "通知送往 owner（目標固定）"),
    ("list_toolsets", "唯讀全體共用資料"),
    ("search_tools", "唯讀共享工具目錄"),
    (
        "factory_job_status",
        "需求者＝factory2_callers（可信 identity／_caller_session）",
    ),
    (
        "answer_tool_questions",
        "需求者＝factory2_callers（可信 identity／_caller_session）",
    ),
    (
        "read_my_identity",
        "agent＝可信 _caller_session；sessionId 只收 Owner",
    ),
    (
        "update_my_identity",
        "agent＝可信 _caller_session；sessionId 只收 Owner",
    ),
];

/// 判斷該工具是否為會產生 EFFECT 事件記錄的放行工具；純讀取工具回 false。
pub fn is_effect_tool(tool: &str) -> bool {
    matches!(
        tool,
        "create_schedule"
            | "create_script_schedule"
            | "cancel_schedule"
            | "update_schedule"
            | "request_tool"
            | "adopt_tool"
            | "set_tool_params"
            | "answer_tool_questions"
    )
}

pub const BACKGROUND_ALLOW: &[&str] = &["search_tools", "search_skills", "list_toolsets"];

/// 取得「代為行事」對照表：session id → 該 session 代表的需求者身分（`{platform}:{id}`）。
fn on_behalf_table() -> &'static std::sync::Mutex<std::collections::HashMap<String, String>> {
    static TABLE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, String>>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// 登記一筆「代為行事」，回傳的 guard 在 drop 時清除登記。
#[must_use = "guard 一 drop 登記就清除；要持有到回合結束"]
pub struct OnBehalfGuard {
    session_id: String,
}

impl Drop for OnBehalfGuard {
    fn drop(&mut self) {
        on_behalf_table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.session_id);
    }
}

/// 讓 `session_id` 在 guard 存活期間代表 `identity_key`（`{platform}:{id}`）行事。
/// `identity_key` 不是合法的平台身分時不登記（回 `None`），呼叫端照原本的分級進行。
pub fn act_on_behalf(session_id: &str, identity_key: &str) -> Option<OnBehalfGuard> {
    parse_identity_key(identity_key)?;
    on_behalf_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(session_id.to_string(), identity_key.to_string());
    Some(OnBehalfGuard {
        session_id: session_id.to_string(),
    })
}

/// `session_id` 目前登記代表的需求者身分（`{platform}:{id}`）。
pub fn on_behalf_identity(session_id: &str) -> Option<String> {
    on_behalf_table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session_id)
        .cloned()
}

/// 把可信身分來源分級。順序：唯讀→Background；identity（`{platform}:{id}`）→PlatformUser；
/// 再退而求其次從呼叫者 session 的 root_agent_id 推；皆不中→Owner。
pub fn classify(
    identity: Option<&str>,
    readonly: bool,
    caller_session_root_agent_id: Option<&str>,
) -> CallerClass {
    if readonly {
        return CallerClass::Background;
    }
    if let Some((platform, id)) = identity.and_then(parse_identity_key) {
        return CallerClass::PlatformUser { platform, id };
    }
    if let Some((platform, id)) = caller_session_root_agent_id
        .and_then(crate::memory_runtime::identity_key_for_agent)
        .as_deref()
        .and_then(parse_identity_key)
    {
        return CallerClass::PlatformUser { platform, id };
    }
    CallerClass::Owner
}

/// 解析 `{platform}:{id}` 身分 key；兩段皆須非空、平台段不含分隔符。
fn parse_identity_key(key: &str) -> Option<(String, String)> {
    let (platform, id) = key.split_once(':')?;
    if platform.is_empty() || id.is_empty() {
        return None;
    }
    Some((platform.to_string(), id.to_string()))
}

/// 對某工具＋呼叫者級別下裁決。Owner 全放行；Background 只放行 [`BACKGROUND_ALLOW`]；
/// PlatformUser 走白名單。**未明確放行者一律拒**（含未知工具，fail-closed）。
pub fn decide(tool: &str, class: &CallerClass) -> Decision {
    match class {
        CallerClass::Owner => Decision::Allow,
        CallerClass::Background if BACKGROUND_ALLOW.contains(&tool) => Decision::Allow,
        CallerClass::Background => Decision::Deny(format!(
            "工具「{tool}」不在背景回合的唯讀範圍內；背景回合只產出文字，可用的工具是 {}。",
            BACKGROUND_ALLOW.join("、")
        )),
        CallerClass::PlatformUser { .. } => match platform_user_verdict(tool) {
            Verdict::Allow => Decision::Allow,
            Verdict::ExplicitDeny => Decision::Deny(format!(
                "工具「{tool}」屬於系統管理範圍，你的私人助理無法使用；需要的話請直接請家長／擁有者操作。"
            )),
            Verdict::UnknownDeny => Decision::Deny(format!(
                "工具「{tool}」未在你的授權範圍內；你的私人助理只能使用記憶、排程、對話等個人工具，\
                 系統操作請直接請家長／擁有者處理。"
            )),
        },
    }
}

/// PlatformUser 對某工具的裁決來源（供 decide 與 exhaustiveness guard 共用）。
pub fn platform_user_verdict(tool: &str) -> Verdict {
    if PLATFORM_USER_ALLOW.contains(&tool) {
        Verdict::Allow
    } else if PLATFORM_USER_DENY.contains(&tool) {
        Verdict::ExplicitDeny
    } else {
        Verdict::UnknownDeny
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_readonly_is_background() {
        assert_eq!(
            classify(Some("discord:385"), true, None),
            CallerClass::Background
        );
    }

    #[test]
    fn classify_identity_is_platform_user() {
        assert_eq!(
            classify(Some("discord:100000000000000001"), false, None),
            CallerClass::PlatformUser {
                platform: "discord".into(),
                id: "100000000000000001".into(),
            }
        );
    }

    #[test]
    fn classify_root_agent_id_fallback_is_platform_user() {
        assert_eq!(
            classify(None, false, Some("telegram_user_12345")),
            CallerClass::PlatformUser {
                platform: "telegram".into(),
                id: "12345".into(),
            }
        );
    }

    #[test]
    fn classify_defaults_to_owner() {
        assert_eq!(classify(None, false, None), CallerClass::Owner);
        assert_eq!(
            classify(None, false, Some("butler_default")),
            CallerClass::Owner
        );
    }

    #[test]
    fn owner_allows_everything() {
        for tool in [
            "system_status",
            "approve_discord_pairing",
            "totally_made_up_xyz",
        ] {
            assert_eq!(decide(tool, &CallerClass::Owner), Decision::Allow);
        }
    }

    #[test]
    fn background_allows_only_read_only_allowlist() {
        for tool in BACKGROUND_ALLOW {
            assert_eq!(decide(tool, &CallerClass::Background), Decision::Allow);
        }
        for tool in [
            "create_schedule",
            "cancel_schedule",
            "request_tool",
            "save_memory",
            "search_memory",
            "list_schedules",
            "system_status",
            "approve_discord_pairing",
            "totally_made_up_xyz",
        ] {
            assert!(
                matches!(decide(tool, &CallerClass::Background), Decision::Deny(_)),
                "{tool}"
            );
        }
        assert!(BACKGROUND_ALLOW.iter().all(|tool| !is_effect_tool(tool)));
    }

    #[test]
    fn on_behalf_guard_reclassifies_session_until_dropped() {
        let session = "sess_on_behalf_unit_test";
        assert_eq!(on_behalf_identity(session), None);
        {
            let _guard = act_on_behalf(session, "discord:42").expect("registered");
            assert_eq!(on_behalf_identity(session).as_deref(), Some("discord:42"));
        }
        assert_eq!(on_behalf_identity(session), None);
        assert!(act_on_behalf(session, "butler_default").is_none());
        assert_eq!(on_behalf_identity(session), None);
    }

    #[test]
    fn platform_user_allow_and_deny() {
        let class = CallerClass::PlatformUser {
            platform: "discord".into(),
            id: "385".into(),
        };
        assert_eq!(decide("search_memory", &class), Decision::Allow);
        assert_eq!(decide("create_schedule", &class), Decision::Allow);
        assert_eq!(decide("create_script_schedule", &class), Decision::Allow);
        assert!(is_effect_tool("create_script_schedule"));
        assert_eq!(decide("update_schedule", &class), Decision::Allow);
        assert!(is_effect_tool("update_schedule"));
        for tool in [
            "request_tool",
            "adopt_tool",
            "set_tool_params",
            "answer_tool_questions",
        ] {
            assert_eq!(decide(tool, &class), Decision::Allow, "{tool}");
            assert!(is_effect_tool(tool), "{tool}");
        }
        for tool in ["search_tools", "factory_job_status", "system_updates"] {
            assert_eq!(decide(tool, &class), Decision::Allow, "{tool}");
            assert!(!is_effect_tool(tool), "{tool}");
        }
        assert!(matches!(
            decide("approve_discord_pairing", &class),
            Decision::Deny(_)
        ));
        assert_eq!(
            platform_user_verdict("totally_made_up_xyz"),
            Verdict::UnknownDeny
        );
        assert!(matches!(
            decide("totally_made_up_xyz", &class),
            Decision::Deny(_)
        ));
    }

    /// 每支硬編橋接工具都要在 TOOL_BINDINGS 宣告綁定，且宣告表不含已不存在的工具。
    #[test]
    fn every_bridge_tool_declares_its_binding() {
        let names: Vec<String> = crate::mcp_bridge::list_mcp_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        for name in &names {
            assert!(
                TOOL_BINDINGS.iter().any(|(tool, _)| tool == name),
                "橋接工具「{name}」沒有在 caller_class::TOOL_BINDINGS 宣告身分／目標綁定"
            );
        }
        for (tool, binding) in TOOL_BINDINGS {
            assert!(
                names.iter().any(|name| name == tool),
                "TOOL_BINDINGS 的「{tool}」不是現存的橋接工具"
            );
            assert!(!binding.trim().is_empty(), "「{tool}」的綁定說明是空的");
        }
    }

    /// 所有已註冊工具名（硬編 list_mcp_tools ＋ manifest 預設）都必須被明確分類（Allow 或 ExplicitDeny）。
    #[test]
    fn every_registered_tool_is_explicitly_classified() {
        let mut names: Vec<String> = crate::mcp_bridge::list_mcp_tools()
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        let manifest: serde_json::Value =
            serde_json::from_str(crate::mcp_manifest::DEFAULT_MANIFEST_JSON)
                .expect("default manifest parses");
        if let Some(tools) = manifest.get("tools").and_then(|t| t.as_array()) {
            for tool in tools {
                if let Some(name) = tool.get("name").and_then(|n| n.as_str()) {
                    names.push(name.to_string());
                }
            }
        }

        for name in names {
            assert_ne!(
                platform_user_verdict(&name),
                Verdict::UnknownDeny,
                "已註冊工具「{name}」未被明確分類（既不在 ALLOW 也不在 DENY 名單）"
            );
        }
        assert_eq!(
            platform_user_verdict("fabricated_tool_name_zzz"),
            Verdict::UnknownDeny
        );
    }
}

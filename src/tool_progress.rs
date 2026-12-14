use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

pub const PROGRESS_FENCE_OPEN: &str = "<tool-progress-token>";
pub const PROGRESS_FENCE_CLOSE: &str = "</tool-progress-token>";

fn table() -> &'static Mutex<HashMap<String, String>> {
    static TABLE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 一個回合的進度代碼；drop 時代碼失效。
#[must_use = "代碼在 drop 時失效；要持有到回合結束"]
pub struct ProgressToken {
    token: String,
}

impl ProgressToken {
    pub fn as_str(&self) -> &str {
        &self.token
    }
}

impl Drop for ProgressToken {
    fn drop(&mut self) {
        table()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.token);
    }
}

/// 為 `agent_id` 的這一回合發一組代碼（128 bit 隨機，十六進位）。
pub fn issue(agent_id: &str) -> ProgressToken {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        bytes = nanos.to_le_bytes();
    }
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(token.clone(), agent_id.to_string());
    ProgressToken { token }
}

/// 代碼目前綁定的 agent id；未知或已失效回 `None`。
pub fn resolve(token: &str) -> Option<String> {
    let token = token.trim();
    if token.is_empty() {
        return None;
    }
    table()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(token)
        .cloned()
}

/// 放進回合訊息開頭的代碼區塊。
pub fn fence(token: &ProgressToken) -> String {
    format!(
        "{PROGRESS_FENCE_OPEN}本回合進度代碼：{}（呼叫外部工具時把它原樣填進 user_id 參數）{PROGRESS_FENCE_CLOSE}",
        token.as_str()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_resolves_to_its_agent_until_dropped() {
        let first = issue("discord_user_111");
        let second = issue("discord_user_222");
        assert_ne!(first.as_str(), second.as_str());
        assert_eq!(resolve(first.as_str()).as_deref(), Some("discord_user_111"));
        assert_eq!(
            resolve(second.as_str()).as_deref(),
            Some("discord_user_222")
        );
        let expired = first.as_str().to_string();
        drop(first);
        assert_eq!(resolve(&expired), None);
        assert_eq!(resolve("not-a-token"), None);
        assert_eq!(resolve(""), None);
        assert_eq!(resolve("111"), None);
    }

    #[test]
    fn valid_token_reaches_only_its_own_agent() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = crate::state::AppState::new(config);
        state.set_turn_status("discord_user_111", "");
        state.set_turn_status("discord_user_222", "");
        let token = issue("discord_user_111");

        let agent = resolve(token.as_str()).expect("active token");
        assert_eq!(state.apply_tool_progress("查詢中…", Some(&agent)), 1);
        assert_eq!(
            state.turn_status("discord_user_111").as_deref(),
            Some("查詢中…")
        );
        assert_eq!(state.turn_status("discord_user_222").as_deref(), Some(""));

        let expired = token.as_str().to_string();
        drop(token);
        assert_eq!(resolve(&expired), None);
    }

    #[test]
    fn fence_is_stripped_from_recorded_turns() {
        let token = issue("discord_user_444");
        let message = format!("{}\n使用者原話", fence(&token));
        assert_eq!(
            crate::stream_json_host::strip_injection_fences(&message),
            "使用者原話"
        );
    }

    #[test]
    fn fence_carries_the_token() {
        let token = issue("discord_user_333");
        let text = fence(&token);
        assert!(text.starts_with(PROGRESS_FENCE_OPEN));
        assert!(text.ends_with(PROGRESS_FENCE_CLOSE));
        assert!(text.contains(token.as_str()));
    }
}

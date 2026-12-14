use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::discord_pairing::generate_code;
use crate::state::AppState;

const CODE_TTL_MS: u128 = 5 * 60 * 1000;
const MAX_CODES: usize = 64;

/// 一組綁定碼：碼字串、綁定的 principal、產碼者身分鍵與產生時間。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkCode {
    code: String,
    principal_id: String,
    source_identity: String,
    created_at: u128,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct LinkState {
    #[serde(default)]
    codes: Vec<LinkCode>,
}

/// 綁定碼儲存（JSON 持久化於 `data_dir/link_codes.json`）。
pub struct LinkCodeStore {
    path: Option<PathBuf>,
}

impl LinkCodeStore {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        Self {
            path: data_dir.map(|dir| dir.join("link_codes.json")),
        }
    }

    /// 為某 principal 發一組碼（同一 source 重發會覆蓋舊碼），回傳碼字串。
    pub fn issue(
        &self,
        principal_id: &str,
        source_identity: &str,
        now: u128,
    ) -> io::Result<String> {
        let mut state = self.load();
        prune_expired(&mut state, now);
        state
            .codes
            .retain(|item| item.source_identity != source_identity);
        if state.codes.len() >= MAX_CODES {
            state.codes.remove(0);
        }
        let code = self.unique_code(&state);
        state.codes.push(LinkCode {
            code: code.clone(),
            principal_id: principal_id.to_string(),
            source_identity: source_identity.to_string(),
            created_at: now,
        });
        self.persist(&state)?;
        Ok(code)
    }

    /// 兌換一組碼（不分大小寫、忽略過期碼）。成功回 `(principal_id, source_identity)` 並消耗該碼；無效或過期回 `Ok(None)`。
    pub fn redeem(&self, code: &str, now: u128) -> io::Result<Option<(String, String)>> {
        let wanted = code.trim().to_ascii_uppercase();
        let mut state = self.load();
        prune_expired(&mut state, now);
        let Some(index) = state.codes.iter().position(|item| item.code == wanted) else {
            self.persist(&state)?;
            return Ok(None);
        };
        let found = state.codes.remove(index);
        self.persist(&state)?;
        Ok(Some((found.principal_id, found.source_identity)))
    }

    fn unique_code(&self, state: &LinkState) -> String {
        for _ in 0..8 {
            let code = generate_code();
            if !state.codes.iter().any(|item| item.code == code) {
                return code;
            }
        }
        generate_code()
    }

    fn load(&self) -> LinkState {
        let Some(path) = self.path.as_ref() else {
            return LinkState::default();
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return LinkState::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn persist(&self, state: &LinkState) -> io::Result<()> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = crate::atomic_write::unique_tmp_path(path);
        let raw = serde_json::to_string_pretty(state)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        std::fs::write(&tmp, raw)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }
}

fn prune_expired(state: &mut LinkState, now: u128) {
    state
        .codes
        .retain(|item| now.saturating_sub(item.created_at) < CODE_TTL_MS);
}

/// 一則 `/link` 指令的處理結果，供平台 handler 回覆並視情況加白名單。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkOutcome {
    NoDb,
    Issued { code: String },
    Redeemed { principal_id: String },
    InvalidCode,
    SameIdentity,
}

/// 把訊息文字解析成 link 指令：`Some(None)`＝無碼（發碼）；`Some(Some(code))`＝帶碼；`None`＝不是 link 指令。
/// 接受 `/link`、`%link`、`%/link`、純 `link`（不分大小寫）。
pub fn parse_link_command(text: &str) -> Option<Option<String>> {
    let trimmed = text.trim();
    let mut parts = trimmed.split_whitespace();
    let head = parts.next()?;
    let normalized = head.trim_start_matches('%').trim_start_matches('/');
    if !normalized.eq_ignore_ascii_case("link") {
        return None;
    }
    match parts.next() {
        Some(code) if !code.trim().is_empty() => Some(Some(code.trim().to_string())),
        _ => Some(None),
    }
}

/// 處理一則 `/link` 指令（平台無關）。`identity_key` 為此平台此人的身分鍵，`arg` 為碼（`None` 表示發碼）。
pub fn process_link_command(
    state: &AppState,
    identity_key: &str,
    arg: Option<&str>,
    now: u128,
) -> LinkOutcome {
    let Some(db) = state.memory_db.as_ref() else {
        return LinkOutcome::NoDb;
    };
    let store = LinkCodeStore::new(state.config.data_dir.clone());
    match arg {
        None => {
            let principal = crate::memory_runtime::resolve_principal(db, identity_key);
            match store.issue(&principal, identity_key, now) {
                Ok(code) => LinkOutcome::Issued { code },
                Err(_) => LinkOutcome::NoDb,
            }
        }
        Some(code) => match store.redeem(code, now) {
            Ok(Some((principal_id, source_identity))) => {
                if source_identity == identity_key {
                    return LinkOutcome::SameIdentity;
                }
                crate::memory_runtime::alias_identity(db, identity_key, &principal_id);
                LinkOutcome::Redeemed { principal_id }
            }
            _ => LinkOutcome::InvalidCode,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (LinkCodeStore, PathBuf) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-linkcode-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        (LinkCodeStore::new(Some(dir.clone())), dir)
    }

    #[test]
    fn issue_then_redeem_consumes_and_returns_principal() {
        let (s, dir) = store();
        let code = s.issue("principal-A", "discord:1", 1000).unwrap();
        let got = s.redeem(&code, 2000).unwrap();
        assert_eq!(
            got,
            Some((String::from("principal-A"), String::from("discord:1")))
        );
        assert_eq!(s.redeem(&code, 2000).unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn expired_code_is_rejected() {
        let (s, dir) = store();
        let code = s.issue("p", "discord:1", 0).unwrap();
        assert_eq!(s.redeem(&code, CODE_TTL_MS + 1).unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn parse_link_variants() {
        assert_eq!(parse_link_command("/link"), Some(None));
        assert_eq!(parse_link_command("  /LINK  "), Some(None));
        assert_eq!(
            parse_link_command("/link ABC123"),
            Some(Some(String::from("ABC123")))
        );
        assert_eq!(parse_link_command("%link"), Some(None));
        assert_eq!(
            parse_link_command("%/link XYZ"),
            Some(Some(String::from("XYZ")))
        );
        assert_eq!(
            parse_link_command("link DEF"),
            Some(Some(String::from("DEF")))
        );
        assert_eq!(parse_link_command("hello"), None);
        assert_eq!(parse_link_command("/linkx"), None);
    }
}

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const CODE_TTL_MS: u128 = 3_600_000;
const COALESCE_WINDOW_MS: u128 = 600_000;
const MAX_PENDING: usize = 50;
const MEMBER_ID_LEN: usize = 12;

/// 一筆等待擁有者核可的網頁成員配對請求。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingWebMember {
    pub code: String,
    pub member_id: String,
    pub display_name: String,
    pub token: String,
    pub created_at: u128,
}

/// 一位已核可、可用自己 token 進站的網頁成員。
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedWebMember {
    pub member_id: String,
    pub display_name: String,
    pub token: String,
    pub approved_at: u128,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WebMemberState {
    #[serde(default)]
    pending: Vec<PendingWebMember>,
    #[serde(default)]
    approved: Vec<ApprovedWebMember>,
}

/// `request_code` 的結果：發出（或回既有）一筆 pending，或 pending 已滿。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebRequestOutcome {
    Issued(PendingWebMember),
    QueueFull,
}

/// 網頁成員配對授權儲存（JSON 持久化於 `data_dir/web_members.json`）。
pub struct WebMemberStore {
    path: Option<PathBuf>,
}

impl WebMemberStore {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|dir| dir.join("web_members.json"));
        Self { path }
    }

    /// 新裝置要碼：清過期 pending，同暱稱在合併視窗內回既有 pending，超過上限回 `QueueFull`，否則新鑄 member_id/token/code。
    pub fn request_code(&self, display_name: &str, now: u128) -> io::Result<WebRequestOutcome> {
        let name = display_name.trim();
        let desired = if name.is_empty() {
            String::from("成員")
        } else {
            name.to_string()
        };
        let mut state = self.load();
        prune_expired(&mut state, now);

        if let Some(existing) = state.pending.iter().find(|pending| {
            pending.display_name == desired
                && now.saturating_sub(pending.created_at) < COALESCE_WINDOW_MS
        }) {
            return Ok(WebRequestOutcome::Issued(existing.clone()));
        }

        if state.pending.len() >= MAX_PENDING {
            return Ok(WebRequestOutcome::QueueFull);
        }

        let member_id = self.unique_member_id(&state);
        let pending = PendingWebMember {
            code: self.unique_code(&state),
            member_id,
            display_name: desired,
            token: crate::state::generate_auth_token(),
            created_at: now,
        };
        state.pending.push(pending.clone());
        self.persist(&state)?;
        Ok(WebRequestOutcome::Issued(pending))
    }

    /// 核可一個配對碼（不分大小寫、忽略過期碼）。成功回傳被核可的成員；碼無效或過期回 `Ok(None)`。
    pub fn approve_code(&self, code: &str, now: u128) -> io::Result<Option<ApprovedWebMember>> {
        let wanted = code.trim().to_ascii_uppercase();
        let mut state = self.load();
        prune_expired(&mut state, now);
        let Some(index) = state
            .pending
            .iter()
            .position(|pending| pending.code == wanted)
        else {
            self.persist(&state)?;
            return Ok(None);
        };
        let pending = state.pending.remove(index);
        let member = ApprovedWebMember {
            member_id: pending.member_id,
            display_name: pending.display_name,
            token: pending.token,
            approved_at: now,
        };
        state
            .approved
            .retain(|existing| existing.member_id != member.member_id);
        state.approved.push(member.clone());
        self.persist(&state)?;
        Ok(Some(member))
    }

    /// 撤銷某成員的授權。回傳是否真的移除了一筆。
    pub fn revoke(&self, member_id: &str) -> io::Result<bool> {
        let mut state = self.load();
        let before = state.approved.len();
        state
            .approved
            .retain(|member| member.member_id != member_id);
        let removed = state.approved.len() != before;
        if removed {
            self.persist(&state)?;
        }
        Ok(removed)
    }

    /// 列出未過期的 pending 配對。
    pub fn list_pending(&self, now: u128) -> Vec<PendingWebMember> {
        let mut state = self.load();
        prune_expired(&mut state, now);
        state.pending
    }

    /// 列出已核可的成員。
    pub fn list_approved(&self) -> Vec<ApprovedWebMember> {
        self.load().approved
    }

    /// 以 token 查已核可成員（常數時間比對）。
    pub fn approved_member_by_token(&self, token: &str) -> Option<ApprovedWebMember> {
        if token.trim().is_empty() {
            return None;
        }
        self.load()
            .approved
            .into_iter()
            .find(|member| constant_time_eq(&member.token, token))
    }

    /// 以 token 查尚待核可的 pending 成員。
    pub fn pending_member_by_token(&self, token: &str, now: u128) -> Option<PendingWebMember> {
        if token.trim().is_empty() {
            return None;
        }
        let mut state = self.load();
        prune_expired(&mut state, now);
        state
            .pending
            .into_iter()
            .find(|pending| constant_time_eq(&pending.token, token))
    }

    fn unique_code(&self, state: &WebMemberState) -> String {
        for _ in 0..8 {
            let code = crate::discord_pairing::generate_code();
            if !state.pending.iter().any(|pending| pending.code == code) {
                return code;
            }
        }
        crate::discord_pairing::generate_code()
    }

    fn unique_member_id(&self, state: &WebMemberState) -> String {
        for _ in 0..8 {
            let id = generate_member_id();
            let clash = state.pending.iter().any(|p| p.member_id == id)
                || state.approved.iter().any(|m| m.member_id == id);
            if !clash {
                return id;
            }
        }
        generate_member_id()
    }

    fn load(&self) -> WebMemberState {
        let Some(path) = self.path.as_ref() else {
            return WebMemberState::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return WebMemberState::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn persist(&self, state: &WebMemberState) -> io::Result<()> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = crate::atomic_write::unique_tmp_path(path);
        let raw = serde_json::to_string_pretty(state)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
        fs::write(&tmp, raw)?;
        fs::rename(tmp, path)?;
        Ok(())
    }
}

/// 網頁成員的 agent id：`web_user_<member_id>`。
pub fn web_user_agent_id(member_id: &str) -> String {
    format!("web_user_{member_id}")
}

/// 清掉所有過期的 pending 配對。
fn prune_expired(state: &mut WebMemberState, now: u128) {
    state
        .pending
        .retain(|pending| now.saturating_sub(pending.created_at) < CODE_TTL_MS);
}

/// 新鑄 member_id：隨機 hex 字串（不含底線）。
fn generate_member_id() -> String {
    let mut bytes = [0_u8; MEMBER_ID_LEN / 2];
    if getrandom::getrandom(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((seed >> (index * 8)) as u8) ^ (std::process::id() as u8);
        }
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 常數時間字串比對。
fn constant_time_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (WebMemberStore, PathBuf) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("clitalk-web-pairing-{now}"));
        (WebMemberStore::new(Some(dir.clone())), dir)
    }

    fn issue(store: &WebMemberStore, name: &str, now: u128) -> PendingWebMember {
        match store.request_code(name, now).expect("request") {
            WebRequestOutcome::Issued(pending) => pending,
            other => panic!("expected Issued, got {other:?}"),
        }
    }

    #[test]
    fn issue_then_approve_yields_own_token_and_session_id() {
        let (store, dir) = temp_store();
        let now = 1_000_000_000;
        let pending = issue(&store, "小安", now);
        assert_eq!(pending.code.len(), 8);
        assert!(!pending.token.is_empty());
        assert!(!pending.member_id.contains('_'));
        assert_eq!(
            web_user_agent_id(&pending.member_id),
            format!("web_user_{}", pending.member_id)
        );

        assert_eq!(store.list_pending(now).len(), 1);
        assert!(store.pending_member_by_token(&pending.token, now).is_some());
        assert!(store.approved_member_by_token(&pending.token).is_none());

        let approved = store
            .approve_code(&pending.code, now + 1000)
            .expect("approve")
            .expect("some member");
        assert_eq!(approved.member_id, pending.member_id);
        assert_eq!(approved.token, pending.token);
        assert!(store.list_pending(now + 1000).is_empty());
        let looked = store
            .approved_member_by_token(&pending.token)
            .expect("approved lookup");
        assert_eq!(looked.member_id, pending.member_id);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn coalesces_same_name_within_window() {
        let (store, dir) = temp_store();
        let now = 2_000_000_000;
        let first = issue(&store, "小嵐", now);
        let second = issue(&store, "小嵐", now + 1000);
        assert_eq!(first, second);
        assert_eq!(store.list_pending(now + 1000).len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn expired_codes_are_pruned_and_unapprovable() {
        let (store, dir) = temp_store();
        let now = 3_000_000_000;
        let pending = issue(&store, "小森", now);
        let later = now + CODE_TTL_MS + 1;
        assert!(store.list_pending(later).is_empty());
        assert!(store.approve_code(&pending.code, later).unwrap().is_none());
        assert!(
            store
                .pending_member_by_token(&pending.token, later)
                .is_none()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn revoke_removes_from_whitelist() {
        let (store, dir) = temp_store();
        let now = 4_000_000_000;
        let pending = issue(&store, "小嵐", now);
        let approved = store.approve_code(&pending.code, now).unwrap().unwrap();
        assert!(store.approved_member_by_token(&approved.token).is_some());
        assert!(store.revoke(&approved.member_id).unwrap());
        assert!(store.approved_member_by_token(&approved.token).is_none());
        assert!(!store.revoke(&approved.member_id).unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn approve_is_case_insensitive() {
        let (store, dir) = temp_store();
        let now = 5_000_000_000;
        let pending = issue(&store, "小助", now);
        let lowered = pending.code.to_ascii_lowercase();
        assert!(store.approve_code(&lowered, now).unwrap().is_some());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn tokens_are_distinct_per_member() {
        let (store, dir) = temp_store();
        let now = 6_000_000_000;
        let a = issue(&store, "甲", now);
        let b = issue(&store, "乙", now);
        assert_ne!(a.token, b.token);
        assert_ne!(a.member_id, b.member_id);
        let _ = fs::remove_dir_all(dir);
    }
}

use std::fs;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_LEN: usize = 8;
const CODE_TTL_MS: u128 = 3_600_000;
const RATE_LIMIT_MS: u128 = 600_000;
const MAX_PENDING: usize = 50;

/// 一筆等待擁有者核可的配對請求。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingPairing {
    pub code: String,
    pub user_id: String,
    pub user_name: String,
    pub created_at: u128,
}

/// 一位已核可、可私訊管家的使用者。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovedUser {
    pub user_id: String,
    pub user_name: String,
    pub approved_at: u128,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PairingState {
    #[serde(default)]
    pending: Vec<PendingPairing>,
    #[serde(default)]
    approved: Vec<ApprovedUser>,
}

/// `request_code` 的結果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RequestOutcome {
    AlreadyApproved,
    RateLimited { retry_after_secs: u64 },
    QueueFull,
    Issued { code: String },
}

/// Discord 配對授權儲存（JSON 持久化於 `data_dir/discord_pairing.json`）。
pub struct PairingStore {
    path: Option<PathBuf>,
}

impl PairingStore {
    pub fn new(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|dir| dir.join("discord_pairing.json"));
        Self { path }
    }

    /// 建立 Telegram 專屬配對儲存（邏輯同 Discord，持久化於 `telegram_pairing.json`）。
    pub fn new_telegram(data_dir: Option<PathBuf>) -> Self {
        let path = data_dir.map(|dir| dir.join("telegram_pairing.json"));
        Self { path }
    }

    /// 某使用者是否已核可（可私訊）。
    pub fn is_approved(&self, user_id: &str) -> bool {
        self.load()
            .approved
            .iter()
            .any(|user| user.user_id == user_id)
    }

    /// 未授權者要碼。會先清掉過期 pending、套用 rate limit、產生唯一碼。
    pub fn request_code(
        &self,
        user_id: &str,
        user_name: &str,
        now: u128,
    ) -> io::Result<RequestOutcome> {
        let mut state = self.load();
        if state.approved.iter().any(|user| user.user_id == user_id) {
            return Ok(RequestOutcome::AlreadyApproved);
        }
        prune_expired(&mut state, now);

        if let Some(existing) = state
            .pending
            .iter()
            .find(|pending| pending.user_id == user_id)
        {
            let elapsed = now.saturating_sub(existing.created_at);
            if elapsed < RATE_LIMIT_MS {
                let retry_after_secs = ((RATE_LIMIT_MS - elapsed) / 1000) as u64;
                return Ok(RequestOutcome::RateLimited { retry_after_secs });
            }
        }

        state.pending.retain(|pending| pending.user_id != user_id);

        if state.pending.len() >= MAX_PENDING {
            return Ok(RequestOutcome::QueueFull);
        }

        let code = self.unique_code(&state);
        state.pending.push(PendingPairing {
            code: code.clone(),
            user_id: user_id.to_string(),
            user_name: user_name.to_string(),
            created_at: now,
        });
        self.persist(&state)?;
        Ok(RequestOutcome::Issued { code })
    }

    /// 擁有者核可一個配對碼。比對不分大小寫、忽略過期碼。
    /// 成功回傳被核可的使用者；碼無效 / 過期回 `Ok(None)`。
    pub fn approve_code(&self, code: &str, now: u128) -> io::Result<Option<ApprovedUser>> {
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
        let user = ApprovedUser {
            user_id: pending.user_id,
            user_name: pending.user_name,
            approved_at: now,
        };
        state
            .approved
            .retain(|existing| existing.user_id != user.user_id);
        state.approved.push(user.clone());
        self.persist(&state)?;
        Ok(Some(user))
    }

    /// 撤銷某使用者的授權。回傳是否真的移除了一筆。
    pub fn revoke(&self, user_id: &str) -> io::Result<bool> {
        let mut state = self.load();
        let before = state.approved.len();
        state.approved.retain(|user| user.user_id != user_id);
        let removed = state.approved.len() != before;
        if removed {
            self.persist(&state)?;
        }
        Ok(removed)
    }

    /// 列出目前未過期的 pending 配對（供擁有者查看要核可誰）。
    pub fn list_pending(&self, now: u128) -> Vec<PendingPairing> {
        let mut state = self.load();
        prune_expired(&mut state, now);
        state.pending
    }

    /// 列出已核可的使用者。
    pub fn list_approved(&self) -> Vec<ApprovedUser> {
        self.load().approved
    }

    fn unique_code(&self, state: &PairingState) -> String {
        for _ in 0..8 {
            let code = generate_code();
            if !state.pending.iter().any(|pending| pending.code == code) {
                return code;
            }
        }
        generate_code()
    }

    fn load(&self) -> PairingState {
        let Some(path) = self.path.as_ref() else {
            return PairingState::default();
        };
        let Ok(raw) = fs::read_to_string(path) else {
            return PairingState::default();
        };
        serde_json::from_str(&raw).unwrap_or_default()
    }

    fn persist(&self, state: &PairingState) -> io::Result<()> {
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

/// 清掉所有過期的 pending 配對。
fn prune_expired(state: &mut PairingState, now: u128) {
    state
        .pending
        .retain(|pending| now.saturating_sub(pending.created_at) < CODE_TTL_MS);
}

/// 用密碼學亂數產生一組配對碼；getrandom 失敗時退回時間為種子的偽亂數。
pub(crate) fn generate_code() -> String {
    let mut bytes = [0_u8; CODE_LEN];
    if getrandom::getrandom(&mut bytes).is_err() {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = ((seed >> (index * 8)) as u8) ^ (std::process::id() as u8);
        }
    }
    bytes
        .iter()
        .map(|byte| CODE_ALPHABET[(*byte as usize) % CODE_ALPHABET.len()] as char)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (PairingStore, PathBuf) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("clitalk-pairing-{now}"));
        (PairingStore::new(Some(dir.clone())), dir)
    }

    #[test]
    fn issues_code_then_approves_into_whitelist() {
        let (store, dir) = temp_store();
        let now = 1_000_000_000;

        assert!(!store.is_approved("u1"));
        let outcome = store.request_code("u1", "Alice", now).expect("request");
        let code = match outcome {
            RequestOutcome::Issued { code } => code,
            other => panic!("expected Issued, got {other:?}"),
        };
        assert_eq!(code.len(), CODE_LEN);

        let pending = store.list_pending(now);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].user_id, "u1");

        let approved = store
            .approve_code(&code, now + 1000)
            .expect("approve")
            .expect("some user");
        assert_eq!(approved.user_id, "u1");
        assert!(store.is_approved("u1"));
        assert!(store.list_pending(now + 1000).is_empty());

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn already_approved_short_circuits() {
        let (store, dir) = temp_store();
        let now = 5_000_000_000;
        let code = match store.request_code("u2", "Bob", now).unwrap() {
            RequestOutcome::Issued { code } => code,
            other => panic!("{other:?}"),
        };
        store.approve_code(&code, now).unwrap().unwrap();
        assert_eq!(
            store.request_code("u2", "Bob", now + 1).unwrap(),
            RequestOutcome::AlreadyApproved
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn rate_limits_repeat_requests() {
        let (store, dir) = temp_store();
        let now = 9_000_000_000;
        let _ = store.request_code("u3", "Carol", now).unwrap();
        match store.request_code("u3", "Carol", now + 1000).unwrap() {
            RequestOutcome::RateLimited { retry_after_secs } => {
                assert!(retry_after_secs > 0);
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
        let outcome = store
            .request_code("u3", "Carol", now + RATE_LIMIT_MS + 1)
            .unwrap();
        assert!(matches!(outcome, RequestOutcome::Issued { .. }));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn expired_codes_are_pruned_and_unapprovable() {
        let (store, dir) = temp_store();
        let now = 2_000_000_000;
        let code = match store.request_code("u4", "Dave", now).unwrap() {
            RequestOutcome::Issued { code } => code,
            other => panic!("{other:?}"),
        };
        let later = now + CODE_TTL_MS + 1;
        assert!(store.list_pending(later).is_empty());
        assert!(store.approve_code(&code, later).unwrap().is_none());
        assert!(!store.is_approved("u4"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn revoke_removes_from_whitelist() {
        let (store, dir) = temp_store();
        let now = 3_000_000_000;
        let code = match store.request_code("u5", "Eve", now).unwrap() {
            RequestOutcome::Issued { code } => code,
            other => panic!("{other:?}"),
        };
        store.approve_code(&code, now).unwrap().unwrap();
        assert!(store.is_approved("u5"));
        assert!(store.revoke("u5").unwrap());
        assert!(!store.is_approved("u5"));
        assert!(!store.revoke("u5").unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn approve_is_case_insensitive() {
        let (store, dir) = temp_store();
        let now = 7_000_000_000;
        let code = match store.request_code("u6", "Frank", now).unwrap() {
            RequestOutcome::Issued { code } => code,
            other => panic!("{other:?}"),
        };
        let lowered = code.to_ascii_lowercase();
        assert!(store.approve_code(&lowered, now).unwrap().is_some());
        assert!(store.is_approved("u6"));
        let _ = fs::remove_dir_all(dir);
    }
}

use super::*;

use crate::file_locks::{AcquireOutcome, FileLock, STALE_LOCK_TTL_MS, normalize_path};

/// 判定一把鎖是否陳舊可回收：逾 TTL，或持鎖 session 已封存/完成。
fn is_lock_stale(state: &AppState, lock: &FileLock) -> bool {
    if crate::discord_telemetry::now_ms().saturating_sub(lock.acquired_at) > STALE_LOCK_TTL_MS {
        return true;
    }
    match state.registry.find_session(&lock.session_id) {
        None => false,
        Some(session) => session.archived_at.is_some() || session.completed_at.is_some(),
    }
}

fn required_str(payload: &Value, key: &str) -> Option<String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(|value| clean_text(value.to_string()))
        .filter(|value| !value.is_empty())
}

pub(super) fn file_lock(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Some(path) = required_str(&payload, "path") else {
        return error_response(reference, "path is required");
    };
    let Some(session_id) = required_str(&payload, "sessionId") else {
        return error_response(reference, "sessionId is required");
    };
    let label = required_str(&payload, "label");
    let key = normalize_path(&path);
    state
        .file_locks
        .reap(|lock| lock.path == key && is_lock_stale(state, lock));
    match state.file_locks.acquire(&path, &session_id, label) {
        AcquireOutcome::Acquired(lock) => json!({
            "type": "ack",
            "kind": "file.lock",
            "reference": reference,
            "ok": true,
            "locked": true,
            "lock": lock,
        }),
        AcquireOutcome::Held(existing) => json!({
            "type": "ack",
            "kind": "file.lock",
            "reference": reference,
            "ok": true,
            "locked": false,
            "heldBy": existing,
        }),
    }
}

pub(super) fn file_check(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Some(path) = required_str(&payload, "path") else {
        return error_response(reference, "path is required");
    };
    let key = normalize_path(&path);
    state
        .file_locks
        .reap(|lock| lock.path == key && is_lock_stale(state, lock));
    let holder = state.file_locks.check(&path);
    json!({
        "type": "ack",
        "kind": "file.check",
        "reference": reference,
        "ok": true,
        "locked": holder.is_some(),
        "holder": holder,
    })
}

pub(super) fn file_unlock(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Some(path) = required_str(&payload, "path") else {
        return error_response(reference, "path is required");
    };
    let Some(session_id) = required_str(&payload, "sessionId") else {
        return error_response(reference, "sessionId is required");
    };
    let released = state.file_locks.release(&path, &session_id);
    json!({
        "type": "ack",
        "kind": "file.unlock",
        "reference": reference,
        "ok": true,
        "released": released,
    })
}

pub(super) fn file_locks_list(
    state: &AppState,
    reference: Option<String>,
    _payload: Value,
) -> Value {
    let reaped = state.file_locks.reap(|lock| is_lock_stale(state, lock));
    json!({
        "type": "ack",
        "kind": "file.locks",
        "reference": reference,
        "ok": true,
        "locks": state.file_locks.list(),
        "reaped": reaped.len(),
    })
}

use serde::Serialize;

use crate::adapters::provider_name;
use crate::model::{Provider, Session, SessionStatus};
use crate::state::AppState;

/// 額度上限暫停狀態：撞到「session limit · resets <time>」時記下，到 `resume_at_ms` 由 runtime
/// loop 自動喚醒。
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuotaPause {
    pub resume_at_ms: u128,
    pub reason: String,
    pub sessions: Vec<String>,
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// 解析「You've hit your session limit · resets 9am (Region/City)」這類訊息 → 下一次重置的 UTC ms。
/// 非 session-limit 訊息（不含 "session limit" / "hit your ... limit"）→ `None`，不誤觸。
/// 解析 `resets <H>[:MM][am|pm]`；claude CLI 以本機時區報時，所以時刻用站台當地時區解讀，
/// 訊息標明 UTC 時才當 UTC。
/// 算「從現在起下一個該時刻」的 UTC 時間戳。解析不到時刻 → 退一步用「現在 +1 小時」當保守喚醒點。
pub fn parse_session_limit_reset(detail: &str) -> Option<u128> {
    parse_session_limit_reset_at(detail, now_ms(), crate::site_settings::utc_offset_min())
}

/// [`parse_session_limit_reset`] 的純函式版：指定現在時刻與當地時區偏移（分鐘）。
fn parse_session_limit_reset_at(detail: &str, now: u128, local_offset_min: i32) -> Option<u128> {
    let lower = detail.to_ascii_lowercase();
    if !(lower.contains("session limit") || (lower.contains("hit your") && lower.contains("limit")))
    {
        return None;
    }
    let tz_offset_min: i64 = if lower.contains("(utc)") || lower.contains(" utc") {
        0
    } else {
        i64::from(local_offset_min)
    };
    let reset_hour_min: Option<(u32, u32)> = lower.find("reset").and_then(|idx| {
        let tail = &lower[idx..];
        parse_clock(tail)
    });
    let Some((mut hour, minute)) = reset_hour_min else {
        return Some(now + 60 * 60 * 1000);
    };
    if hour >= 24 {
        hour %= 24;
    }
    let target_utc_min = (hour as i64 * 60 + minute as i64) - tz_offset_min;
    let day_ms: u128 = 24 * 60 * 60 * 1000;
    let day_start = (now / day_ms) * day_ms;
    let mut target = day_start as i128 + (target_utc_min as i128) * 60 * 1000;
    while target <= now as i128 {
        target += day_ms as i128;
    }
    Some(target as u128)
}

/// 從 "resets 9am" / "resets at 09:00" / "resets 9 pm" 抽出 (hour 0-23, minute)。
fn parse_clock(text: &str) -> Option<(u32, u32)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let hour: u32 = text[start..i].parse().ok()?;
            let mut minute = 0u32;
            if i < bytes.len() && bytes[i] == b':' {
                let ms = i + 1;
                let mut me = ms;
                while me < bytes.len() && bytes[me].is_ascii_digit() {
                    me += 1;
                }
                minute = text[ms..me].parse().unwrap_or(0);
                i = me;
            }
            let rest = text[i..].trim_start();
            let pm = rest.starts_with("pm");
            let am = rest.starts_with("am");
            let mut h = hour;
            if pm && h < 12 {
                h += 12;
            }
            if am && h == 12 {
                h = 0;
            }
            if h < 24 && minute < 60 {
                return Some((h, minute));
            }
        } else {
            i += 1;
        }
    }
    None
}

/// 把 epoch ms 格式化成站台當地時刻（`HH:MM`）。
fn local_clock(ms: u128) -> String {
    let total_min = (ms / 60_000) as i64 + i64::from(crate::site_settings::utc_offset_min());
    let hour = (total_min / 60).rem_euclid(24);
    let minute = total_min.rem_euclid(60);
    format!("{hour:02}:{minute:02}")
}

/// 把一則通知送到「這個 session 自己的平台頻道」（該 session 最近一次入站記下的來源頻道）。
fn notify_session_owner(state: &AppState, session_id: &str, text: &str) -> bool {
    let Some(target) = state.session_delivery_target(session_id) else {
        return false;
    };
    let sent = match target.platform {
        crate::state::DeliverPlatform::Discord => {
            state.send_to_discord_channel(&target.chat_id, text)
        }
        crate::state::DeliverPlatform::Telegram => {
            state.send_to_telegram_chat(&target.chat_id, text)
        }
    };
    sent.is_ok()
}

/// Persist a quota block for one concrete CLI source. Recovery prefers fresh usage data; when
/// none can be fetched (expired OAuth token while nothing runs claude), the reset time passing
/// unblocks it — see `provider_failover::apply_reset_time_recovery`.
fn note_source_quota_block(
    state: &AppState,
    failed_provider: &Provider,
    source_id: &str,
    blocked_until_ms: Option<u128>,
    detail: &str,
) {
    crate::provider_usage::record_source_failure(state, failed_provider, source_id, detail);
    let sessions: Vec<String> =
        active_butler_sessions_for_source(state, failed_provider, source_id)
            .into_iter()
            .map(|s| s.id)
            .collect();
    let reason = crate::provider_failover::redact_sensitive_detail(detail);
    if let Err(err) = state.provider_failover.block_source(
        source_id,
        failed_provider.clone(),
        now_ms(),
        blocked_until_ms,
        &reason,
        None,
    ) {
        state.record_system_event(format!(
            "Failed to persist quota block for {source_id}: {err}"
        ));
    }
    let reset_note = blocked_until_ms
        .map(|reset| format!("，預計 {} 後可重新探測", local_clock(reset)))
        .unwrap_or_default();
    let msg =
        format!("🛑 來源 {source_id} 額度上限：{reason}{reset_note}。下一回合將選擇其他可用來源。");
    state.record_system_event(msg.clone());
    let _ = notify_discord_system_channel(state, &msg);
    let user_msg = "⏸️ 目前來源的使用量已滿；系統會在下一回合改用其他可用來源。";
    for session_id in &sessions {
        notify_session_owner(state, session_id, user_msg);
    }
}

/// 帳號已登出：把這個來源的登入狀態記成 `false`，路由（`source_candidates`）不再選它。
///
/// 只在「從可用變成已登出」那一次記事件、發系統頻道通知，之後的失敗不重複發。
/// 重新登入後由 maintenance 的重查（`recheck_logged_out_sources`）自動恢復。
fn note_source_logged_out(
    state: &AppState,
    failed_provider: &Provider,
    source_id: &str,
    detail: &str,
) {
    let source_id = if source_id.trim().is_empty() {
        match failed_provider {
            Provider::Claude => crate::llm_sources::SYSTEM_CLAUDE_ID,
            Provider::Codex => crate::llm_sources::SYSTEM_CODEX_ID,
        }
    } else {
        source_id
    };
    let mut newly_logged_out = false;
    state.registry.update_llm_sources(|sources| {
        let status = sources.status.entry(source_id.to_string()).or_default();
        newly_logged_out = status.logged_in != Some(false);
        status.logged_in = Some(false);
        status.checked_at = Some(crate::llm_sources::now_ms());
        newly_logged_out
    });
    if !newly_logged_out {
        return;
    }
    let reason = compact(
        &crate::provider_failover::redact_sensitive_detail(detail),
        200,
    );
    let login_hint = if source_id == crate::llm_sources::SYSTEM_CLAUDE_ID {
        "請在主機執行 `claude auth login` 重新登入"
    } else {
        "請到「LLM 來源」重新登入這個帳號"
    };
    let msg = format!(
        "🔑 來源 {source_id} 已登出（{reason}）。之後的回合改用其他可用來源；{login_hint}，登入後會自動切回。"
    );
    state.record_system_event(msg.clone());
    let _ = notify_discord_system_channel(state, &msg);
}

/// 已登出的來源重新登入了（maintenance 重查到）：記事件、發系統頻道通知、重開卡在它身上的
/// 待接續訊息。
pub(crate) fn note_source_logged_in(state: &AppState, source_id: &str) {
    if let Err(error) = state.pending_failover.note_source_recovery(source_id) {
        state.record_system_event(format!(
            "Failed to reopen pending source {source_id}: {error}"
        ));
    }
    let msg = format!("✅ 來源 {source_id} 已重新登入；下一回合起可重新選用。");
    state.record_system_event(msg.clone());
    let _ = notify_discord_system_channel(state, &msg);
}

fn note_session_limit_pause(
    state: &AppState,
    failed_provider: &Provider,
    resume_at: u128,
    detail: &str,
) {
    crate::provider_usage::record_provider_failure(state, failed_provider, detail);
    let sessions: Vec<String> = active_butler_sessions_for_provider(state, failed_provider)
        .into_iter()
        .map(|session| session.id)
        .collect();
    let reason = crate::provider_failover::redact_sensitive_detail(detail);
    let mins = (resume_at.saturating_sub(now_ms()) / 60_000) as u64;
    state.record_system_event(format!(
        "🛑 額度上限：{reason}。已暫停，排程於約 {mins} 分鐘後自動喚醒繼續。"
    ));
    state.set_quota_pause(QuotaPause {
        resume_at_ms: resume_at,
        reason,
        sessions,
    });
}

/// runtime loop 每 tick 呼叫：若有暫停且已到重置時間 → 自動喚醒（記事件＋對受影響 session 注入
/// 「繼續」訊息，讓它從中斷處接續）。無暫停或未到時間 → no-op。
pub fn run_quota_wake_check(state: std::sync::Arc<AppState>) {
    let Some(pause) = state.take_due_quota_pause(now_ms()) else {
        return;
    };
    state.record_system_event(format!(
        "✅ 限流/上限應已過，自動喚醒 {} 個 session 繼續。先前原因：{}",
        pause.sessions.len(),
        pause.reason
    ));
    let _ = notify_discord_system_channel(state.as_ref(), "✅ 限流/上限應已過，已自動喚醒繼續。");
    for session_id in &pause.sessions {
        notify_session_owner(
            state.as_ref(),
            session_id,
            "▶️ 額度恢復了，我接著剛剛中斷的地方繼續。",
        );
    }
    for sid in pause.sessions {
        let body = serde_json::json!({
            "kind": "message.send",
            "text": "（系統）先前的限流/上限應已解除，請從剛剛中斷的地方繼續。",
            "payload": { "sessionId": sid, "broadcast": true },
        })
        .to_string();
        let st = std::sync::Arc::clone(&state);
        std::thread::spawn(move || {
            let _ = crate::protocol::execute_protocol_json(st, &body);
        });
    }
}

/// 偵測「暫時性限流」（Anthropic API 過載/限流，**非**使用者用量上限）：
/// 例 `Server is temporarily limiting requests · Rate limited` / overloaded / 429 / 529。
/// 排除真正的 session/usage 上限（那走 [`parse_session_limit_reset`]、等重置時間）。
/// 暫時性限流暫停：排程短時自動重試（約 N 秒），記事件＋設 quota_pause（複用喚醒機制）。
fn note_rate_limit_pause(
    state: &AppState,
    failed_provider: &Provider,
    resume_at: u128,
    detail: &str,
) {
    crate::provider_usage::record_provider_failure(state, failed_provider, detail);
    let sessions: Vec<String> = active_butler_sessions_for_provider(state, failed_provider)
        .into_iter()
        .map(|s| s.id)
        .collect();
    let reason = compact(
        &crate::provider_failover::redact_sensitive_detail(detail),
        200,
    );
    let secs = (resume_at.saturating_sub(now_ms()) / 1000) as u64;
    let msg = format!(
        "⏳ 暫時被限流（非用量上限）：{reason}。已暫停，約 {secs} 秒後自動重試（仍被限就再排程，直到解除）。"
    );
    state.record_system_event(msg.clone());
    let _ = notify_discord_system_channel(state, &msg);
    state.set_quota_pause(QuotaPause {
        resume_at_ms: resume_at,
        reason,
        sessions,
    });
}

/// `-p` 回合失敗後的額度處理（只用 Claude，失敗就在原地等，不換 provider、不動 session）：
/// - 額度上限（「You've hit your session limit · resets <time>」）→ 暫停到重置時間，由 runtime loop
///   自動喚醒（記事件＋通知系統頻道與受影響的本人＋對受影響 session 注入「繼續」）。
/// - 暫時性限流（API 過載，非用量上限）→ 約 3 分鐘後自動重試；仍被限會再失敗→再排 3 分鐘，直到解除。
/// - 其他額度／登入／啟動類失敗 → 記下最近一次失敗（用量卡片會顯示）並寫系統事件。
pub fn handle_provider_failure(state: &AppState, failed_provider: &Provider, detail: &str) {
    if let Some(resume_at) = parse_session_limit_reset(detail) {
        note_session_limit_pause(state, failed_provider, resume_at, detail);
    } else if crate::provider_failover::classify_failure(detail, None)
        == crate::provider_failover::FailureClass::TransientRateLimit
    {
        note_rate_limit_pause(state, failed_provider, now_ms() + 3 * 60 * 1000, detail);
    } else if is_capacity_or_availability_failure(detail) {
        crate::provider_usage::record_provider_failure(state, failed_provider, detail);
    }
}

pub fn handle_source_failure(
    state: &AppState,
    failed_provider: &Provider,
    source_id: &str,
    detail: &str,
    structured: Option<&serde_json::Value>,
) {
    if crate::provider_failover::is_logged_out_failure(detail) {
        note_source_logged_out(state, failed_provider, source_id, detail);
        return;
    }
    if !state.config.provider_failover_enabled
        && crate::provider_failover::classify_failure(detail, structured)
            == crate::provider_failover::FailureClass::QuotaExhausted
    {
        handle_provider_failure(state, failed_provider, detail);
        return;
    }
    match crate::provider_failover::classify_failure(detail, structured) {
        crate::provider_failover::FailureClass::QuotaExhausted => {
            note_source_quota_block(
                state,
                failed_provider,
                source_id,
                parse_session_limit_reset(detail),
                detail,
            );
        }
        crate::provider_failover::FailureClass::TransientRateLimit => {
            let resume_at = now_ms() + 3 * 60 * 1000;
            note_rate_limit_pause(state, failed_provider, resume_at, detail);
        }
        crate::provider_failover::FailureClass::NonQuota => {
            if !is_capacity_or_availability_failure(detail) {
                return;
            }
            crate::provider_usage::record_provider_failure(state, failed_provider, detail);
            state.record_system_event(format!(
                "LLM {} failure recorded: {}",
                provider_name(failed_provider),
                compact(
                    &crate::provider_failover::redact_sensitive_detail(detail),
                    240,
                )
            ));
        }
    }
}

fn active_butler_sessions_for_provider(state: &AppState, provider: &Provider) -> Vec<Session> {
    let butler_ids = state
        .registry
        .list_butlers()
        .into_iter()
        .map(|butler| butler.id)
        .collect::<std::collections::HashSet<_>>();
    state
        .registry
        .list_sessions(false)
        .into_iter()
        .filter(|session| session.status == SessionStatus::Active)
        .filter(|session| session.provider == *provider)
        .filter(|session| {
            session
                .root_agent_id
                .as_ref()
                .map(|agent_id| butler_ids.contains(agent_id))
                .unwrap_or_else(|| session.kind == crate::model::SessionKind::Butler)
        })
        .collect()
}

fn active_butler_sessions_for_source(
    state: &AppState,
    provider: &Provider,
    source_id: &str,
) -> Vec<Session> {
    active_butler_sessions_for_provider(state, provider)
        .into_iter()
        .filter(|session| {
            session.source_id.as_deref() == Some(source_id)
                || (session.source_id.is_none()
                    && matches!(
                        (provider, source_id),
                        (Provider::Claude, crate::llm_sources::SYSTEM_CLAUDE_ID)
                            | (Provider::Codex, crate::llm_sources::SYSTEM_CODEX_ID)
                    ))
        })
        .collect()
}

fn is_capacity_or_availability_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "quota",
        "rate limit",
        "rate_limit",
        "capacity",
        "usage limit",
        "limit exceeded",
        "too many requests",
        "429",
        "insufficient_quota",
        "credit",
        "billing",
        "login",
        "auth",
        "unauthorized",
        "not logged in",
        "failed to start",
        "not found",
        "timed out",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn notify_discord_system_channel(state: &AppState, text: &str) -> bool {
    let settings = state.registry.discord_settings();
    let Some(channel_id) = settings.channel_id.as_deref() else {
        return false;
    };
    state
        .send_to_discord_channel(channel_id, text)
        .map(|_| true)
        .unwrap_or_else(|err| {
            state.record_system_event(format!("DD notify failed for quota notice: {err}"));
            false
        })
}

fn compact(text: &str, max_chars: usize) -> String {
    let cleaned = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.chars().count() <= max_chars {
        return cleaned;
    }
    let mut out = cleaned
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect::<String>();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;

    #[test]
    fn local_clock_matches_the_parser_timezone() {
        let one_am_utc: u128 = 60 * 60 * 1000;
        assert_eq!(local_clock(one_am_utc), "09:00");
        let five_pm_utc: u128 = 17 * 60 * 60 * 1000;
        assert_eq!(local_clock(five_pm_utc), "01:00");
    }

    #[test]
    fn quota_notice_goes_to_the_affected_session_own_channel() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let sent: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&sent);
        state.set_discord_send_hook(Box::new(move |channel_id, content, _attachments| {
            sink.lock().unwrap().push((channel_id, content));
            Ok(Some(String::from("m1")))
        }));
        state.record_session_delivery_target(
            "sess_x",
            crate::state::DeliverTarget {
                platform: crate::state::DeliverPlatform::Discord,
                chat_id: String::from("1700000000000000003"),
            },
        );

        assert!(notify_session_owner(
            &state,
            "sess_x",
            "⏸️ 額度用完，稍後自動恢復"
        ));
        let sent = sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "1700000000000000003", "要送到該 session 的頻道");
        assert!(sent[0].1.contains("額度用完"));
    }

    #[test]
    fn quota_notice_is_skipped_when_the_session_has_no_channel() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        assert!(!notify_session_owner(&state, "sess_unknown", "x"));
    }

    #[test]
    fn parses_session_limit_reset_in_the_local_time_zone() {
        let now = now_ms();
        let r = parse_session_limit_reset_at(
            "You've hit your session limit · resets 9am (Region/City)",
            now,
            8 * 60,
        )
        .expect("should parse a session-limit message");
        assert!(r > now, "resume time must be in the future");
        let day_ms: u128 = 24 * 60 * 60 * 1000;
        assert_eq!(
            (r % day_ms) / (60 * 60 * 1000),
            1,
            "9am at UTC+8 == 01:00 UTC"
        );
        let west = parse_session_limit_reset_at("hit your session limit · resets 9am", now, -300)
            .expect("west");
        assert_eq!((west % day_ms) / (60 * 60 * 1000), 14, "9am at UTC-5");
        let utc = parse_session_limit_reset_at("session limit · resets 9am (UTC)", now, 8 * 60)
            .expect("utc");
        assert_eq!((utc % day_ms) / (60 * 60 * 1000), 9, "explicit UTC");
        assert!(parse_session_limit_reset("You've hit your session limit · resets 9am").is_some());
        let pm = parse_session_limit_reset("hit your usage limit, resets at 11:30pm").unwrap();
        assert!(pm > now_ms());
        assert!(parse_session_limit_reset("connection timed out").is_none());
        assert!(parse_session_limit_reset("429 too many requests").is_none());
    }

    #[test]
    fn detects_quota_and_auth_failures() {
        assert!(is_capacity_or_availability_failure("quota exceeded"));
        assert!(is_capacity_or_availability_failure("429 too many requests"));
        assert!(is_capacity_or_availability_failure("not logged in"));
        assert!(!is_capacity_or_availability_failure(
            "syntax error in generated code"
        ));
    }

    fn butler_state() -> AppState {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        state.registry.ensure_butler_sessions();
        state
    }

    fn session_rows(state: &AppState) -> Vec<(String, SessionStatus, Provider)> {
        state
            .registry
            .list_sessions(true)
            .into_iter()
            .map(|session| (session.id, session.status, session.provider))
            .collect()
    }

    #[test]
    fn capacity_failure_leaves_sessions_and_providers_untouched() {
        let state = butler_state();
        let before = session_rows(&state);
        let butlers_before: Vec<_> = state
            .registry
            .list_butlers()
            .into_iter()
            .map(|butler| (butler.id, butler.provider))
            .collect();

        for detail in [
            "insufficient_quota: billing hard limit reached",
            "not logged in",
            "failed to start: program not found",
        ] {
            handle_provider_failure(&state, &Provider::Claude, detail);
        }

        assert_eq!(session_rows(&state), before, "不可封存或新建任何 session");
        let butlers_after: Vec<_> = state
            .registry
            .list_butlers()
            .into_iter()
            .map(|butler| (butler.id, butler.provider))
            .collect();
        assert_eq!(butlers_after, butlers_before);
        assert!(state.quota_pause_snapshot().is_none());
    }

    #[test]
    fn session_limit_failure_blocks_only_the_default_source_until_fresh_recovery() {
        let state = butler_state();
        let before = session_rows(&state);
        handle_source_failure(
            &state,
            &Provider::Claude,
            crate::llm_sources::SYSTEM_CLAUDE_ID,
            "You've hit your session limit · resets 9am (Region/City)",
            None,
        );
        let failover = state.provider_failover.snapshot();
        let blocked = failover
            .sources
            .get("claude")
            .expect("default source block");
        assert!(blocked.blocked);
        assert!(
            blocked
                .blocked_until_ms
                .is_some_and(|reset| reset > now_ms())
        );
        assert!(state.quota_pause_snapshot().is_none());
        assert_eq!(session_rows(&state), before);
    }

    #[test]
    fn source_notifications_select_only_sessions_bound_to_that_account() {
        let state = butler_state();
        state.registry.update_llm_sources(|sources| {
            sources.sources.push(crate::llm_sources::LlmSource {
                id: String::from("claude-account-a"),
                provider: String::from("claude"),
                kind: String::from(crate::llm_sources::KIND_ACCOUNT),
                label: String::from("Claude A"),
                fallback_enabled: true,
                base_url: String::new(),
                auth_style: String::new(),
                model_map: Default::default(),
                created_at: 1,
                updated_at: 1,
            });
            true
        });
        let session = state.registry.ensure_active_butler_session();
        let bound = state
            .registry
            .bind_legacy_session_source(
                &session.id,
                Provider::Claude,
                String::from("claude-account-a"),
            )
            .expect("bind managed account");

        let account_sessions =
            active_butler_sessions_for_source(&state, &Provider::Claude, "claude-account-a");
        assert_eq!(account_sessions.len(), 1);
        assert_eq!(account_sessions[0].id, bound.id);
        assert!(
            active_butler_sessions_for_source(&state, &Provider::Claude, "claude")
                .iter()
                .all(|candidate| candidate.id != bound.id),
            "a failure on the system account must not notify the managed account session"
        );
    }

    #[test]
    fn transient_rate_limit_still_pauses_briefly() {
        let state = butler_state();
        handle_provider_failure(
            &state,
            &Provider::Claude,
            "API Error: 529 overloaded_error · Server is temporarily limiting requests",
        );
        let pause = state.quota_pause_snapshot().expect("暫時性限流要短暫停");
        let wait = pause.resume_at_ms.saturating_sub(now_ms());
        assert!(wait > 2 * 60 * 1000 && wait <= 3 * 60 * 1000);
    }
}

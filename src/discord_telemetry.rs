use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub const RING_BUFFER_CAPACITY: usize = 200;

/// Discord 事件種類。`Display` 輸出 snake_case 字串，方便 JSON 序列化用統一名字。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordEventKind {
    Connected,
    Disconnected,
    HeartbeatAck,
    IncomingMessage,
    OutgoingMessage,
    ChannelReconciled,
    Error,
}

impl fmt::Display for DiscordEventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            DiscordEventKind::Connected => "connected",
            DiscordEventKind::Disconnected => "disconnected",
            DiscordEventKind::HeartbeatAck => "heartbeat_ack",
            DiscordEventKind::IncomingMessage => "incoming_message",
            DiscordEventKind::OutgoingMessage => "outgoing_message",
            DiscordEventKind::ChannelReconciled => "channel_reconciled",
            DiscordEventKind::Error => "error",
        };
        f.write_str(s)
    }
}

/// 一筆 Discord 事件。所有欄位都是 Option，記錄端依事件種類填寫即可。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordEvent {
    pub kind: DiscordEventKind,
    pub channel_id: Option<String>,
    pub message_id: Option<String>,
    pub summary: String,
    pub error: Option<String>,
    pub recorded_at: u128,
}

impl DiscordEvent {
    /// 給呼叫端的便利建構子：自動填入 `recorded_at = now_ms()`。
    pub fn new(kind: DiscordEventKind, summary: impl Into<String>) -> Self {
        Self {
            kind,
            channel_id: None,
            message_id: None,
            summary: summary.into(),
            error: None,
            recorded_at: now_ms(),
        }
    }

    pub fn with_channel(mut self, channel_id: impl Into<String>) -> Self {
        self.channel_id = Some(channel_id.into());
        self
    }

    pub fn with_message(mut self, message_id: impl Into<String>) -> Self {
        self.message_id = Some(message_id.into());
        self
    }

    pub fn with_error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }
}

/// 連線後 Discord runtime 的 bot 身份資訊；連線斷開或關閉時清空。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscordIdentity {
    pub bot_id: Option<String>,
    pub bot_username: Option<String>,
}

/// Discord runtime 對外的健康快照。`state` 字串只會是以下四種之一：
/// `"connected"`、`"disconnected"`、`"connecting"`、`"not_initialised"`。
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordHealth {
    pub state: String,
    pub bot_id: Option<String>,
    pub bot_username: Option<String>,
    pub last_connected_at: Option<u128>,
    pub last_disconnected_at: Option<u128>,
    pub last_error: Option<String>,
    pub last_error_at: Option<u128>,
    pub recent_event_count: usize,
}

/// Discord telemetry 主結構。內部用 `Arc<Mutex<VecDeque<DiscordEvent>>>`，可在多執行緒共用。
#[derive(Clone)]
pub struct DiscordTelemetry {
    buffer: Arc<Mutex<VecDeque<DiscordEvent>>>,
    runtime: Arc<Mutex<RuntimeStatus>>,
}

#[derive(Clone, Debug, Default)]
struct RuntimeStatus {
    initialised: bool,
    identity: DiscordIdentity,
}

impl Default for DiscordTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordTelemetry {
    pub fn new() -> Self {
        Self {
            buffer: Arc::new(Mutex::new(VecDeque::with_capacity(RING_BUFFER_CAPACITY))),
            runtime: Arc::new(Mutex::new(RuntimeStatus::default())),
        }
    }

    /// 標記 Discord runtime 已被啟動。`start_discord_client` 在 spawn 執行緒之後呼叫一次。
    pub fn mark_runtime_initialised(&self) {
        recover_lock(self.runtime.lock()).initialised = true;
    }

    /// 標記 Discord runtime 已停止（例如 client handle 被 drop）。
    pub fn mark_runtime_stopped(&self) {
        let mut status = recover_lock(self.runtime.lock());
        status.initialised = false;
        status.identity = DiscordIdentity::default();
    }

    /// 設定 bot 身份（在 `Ready` 事件收到後呼叫）。
    pub fn set_identity(&self, identity: DiscordIdentity) {
        recover_lock(self.runtime.lock()).identity = identity;
    }

    /// 清掉目前的 bot 身份（連線斷掉時呼叫）。
    pub fn clear_identity(&self) {
        recover_lock(self.runtime.lock()).identity = DiscordIdentity::default();
    }

    fn runtime_snapshot(&self) -> (bool, DiscordIdentity) {
        let status = recover_lock(self.runtime.lock());
        (status.initialised, status.identity.clone())
    }

    /// 紀錄一筆事件；到頂時 pop 最舊一筆再 push。
    pub fn record(&self, event: DiscordEvent) {
        let mut buf = recover_lock(self.buffer.lock());
        if buf.len() >= RING_BUFFER_CAPACITY {
            buf.pop_front();
        }
        buf.push_back(event);
    }

    /// 拿最近 `limit` 筆事件（newest-first）。`limit` 會被 clamp 到 `RING_BUFFER_CAPACITY`。
    /// `channel_id` 若有給，只回 `channel_id` 相同的事件。
    pub fn recent(&self, limit: usize, channel_id: Option<&str>) -> Vec<DiscordEvent> {
        let buf = recover_lock(self.buffer.lock());
        let cap = limit.min(RING_BUFFER_CAPACITY);
        let mut out = Vec::with_capacity(cap.min(buf.len()));
        for event in buf.iter().rev() {
            if out.len() >= cap {
                break;
            }
            if let Some(filter) = channel_id {
                if event.channel_id.as_deref() != Some(filter) {
                    continue;
                }
            }
            out.push(event.clone());
        }
        out
    }

    /// 拿目前緩衝區內的事件總數（測試與 health 統計用）。
    pub fn len(&self) -> usize {
        recover_lock(self.buffer.lock()).len()
    }

    /// 組出一份 [`DiscordHealth`] 健康快照。
    ///
    /// state 字串的判定規則：
    /// - runtime 沒被 mark_runtime_initialised → `not_initialised`；
    /// - 已 initialised，且最新 connected/disconnected 中 disconnected 比較新 → `disconnected`；
    /// - 已 initialised，且最新 connected 比較新（或 disconnected 從沒發生過）→ `connected`；
    /// - 已 initialised 但兩種事件都沒發生過 → `connecting`（client 還在握手）。
    pub fn health(&self) -> DiscordHealth {
        let (initialised, identity) = self.runtime_snapshot();
        let last_connected = self.latest_of(DiscordEventKind::Connected);
        let last_disconnected = self.latest_of(DiscordEventKind::Disconnected);
        let last_error_event = self.latest_of(DiscordEventKind::Error);
        let recent_event_count = self.len();

        let state = if !initialised {
            String::from("not_initialised")
        } else {
            match (
                last_connected.as_ref().map(|e| e.recorded_at),
                last_disconnected.as_ref().map(|e| e.recorded_at),
            ) {
                (Some(c), Some(d)) if d > c => String::from("disconnected"),
                (Some(_), _) => String::from("connected"),
                (None, Some(_)) => String::from("disconnected"),
                (None, None) => String::from("connecting"),
            }
        };

        let (bot_id, bot_username) = if initialised {
            (identity.bot_id, identity.bot_username)
        } else {
            (None, None)
        };

        DiscordHealth {
            state,
            bot_id,
            bot_username,
            last_connected_at: last_connected.map(|e| e.recorded_at),
            last_disconnected_at: last_disconnected.map(|e| e.recorded_at),
            last_error: last_error_event.as_ref().and_then(|e| e.error.clone()),
            last_error_at: last_error_event.map(|e| e.recorded_at),
            recent_event_count,
        }
    }

    /// 掃描緩衝區、找最近一筆指定種類的事件（newest-first）。
    /// 給 health snapshot 取 `last_connected_at` / `last_error` 之類用的小工具。
    pub fn latest_of(&self, kind: DiscordEventKind) -> Option<DiscordEvent> {
        let buf = recover_lock(self.buffer.lock());
        for event in buf.iter().rev() {
            if event.kind == kind {
                return Some(event.clone());
            }
        }
        None
    }
}

fn recover_lock<T>(lock: std::sync::LockResult<MutexGuard<'_, T>>) -> MutexGuard<'_, T> {
    match lock {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 回傳目前的 epoch milliseconds。
pub fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_event(kind: DiscordEventKind, summary: &str) -> DiscordEvent {
        DiscordEvent::new(kind, summary)
    }

    #[test]
    fn record_caps_buffer_at_capacity() {
        let telemetry = DiscordTelemetry::new();
        for i in 0..250 {
            telemetry.record(make_event(
                DiscordEventKind::IncomingMessage,
                &format!("evt-{i}"),
            ));
        }
        let recent = telemetry.recent(300, None);
        assert_eq!(recent.len(), RING_BUFFER_CAPACITY);
        assert_eq!(recent[0].summary, "evt-249");
        assert_eq!(recent[recent.len() - 1].summary, "evt-50");
    }

    #[test]
    fn recent_is_newest_first_and_non_increasing_timestamps() {
        let telemetry = DiscordTelemetry::new();
        for i in 0..20 {
            let mut event = make_event(DiscordEventKind::OutgoingMessage, &format!("m-{i}"));
            event.recorded_at = 1_000 + i as u128;
            telemetry.record(event);
        }
        let recent = telemetry.recent(20, None);
        assert_eq!(recent.len(), 20);
        for pair in recent.windows(2) {
            assert!(
                pair[0].recorded_at >= pair[1].recorded_at,
                "expected newest-first, got {} then {}",
                pair[0].recorded_at,
                pair[1].recorded_at
            );
        }
        assert_eq!(recent[0].summary, "m-19");
    }

    #[test]
    fn recent_limit_returns_exact_count() {
        let telemetry = DiscordTelemetry::new();
        for i in 0..100 {
            telemetry.record(make_event(
                DiscordEventKind::HeartbeatAck,
                &format!("h-{i}"),
            ));
        }
        let recent = telemetry.recent(50, None);
        assert_eq!(recent.len(), 50);
        assert_eq!(recent[0].summary, "h-99");
        assert_eq!(recent[49].summary, "h-50");
    }

    #[test]
    fn recent_filters_by_channel_id() {
        let telemetry = DiscordTelemetry::new();
        for i in 0..10 {
            let channel = if i % 2 == 0 { "chan-A" } else { "chan-B" };
            let event = make_event(DiscordEventKind::IncomingMessage, &format!("msg-{i}"))
                .with_channel(channel);
            telemetry.record(event);
        }
        let only_a = telemetry.recent(100, Some("chan-A"));
        assert_eq!(only_a.len(), 5);
        for event in &only_a {
            assert_eq!(event.channel_id.as_deref(), Some("chan-A"));
        }
        let only_b = telemetry.recent(100, Some("chan-B"));
        assert_eq!(only_b.len(), 5);
        let none_match = telemetry.recent(100, Some("chan-Z"));
        assert!(none_match.is_empty());
    }

    #[test]
    fn recovers_after_buffer_lock_poisoning() {
        let telemetry = DiscordTelemetry::new();
        telemetry.record(make_event(DiscordEventKind::Connected, "before-poison"));

        let poisoned = telemetry.clone();
        let _ = std::thread::spawn(move || {
            let _guard = poisoned.buffer.lock().unwrap();
            panic!("poison telemetry lock");
        })
        .join();

        telemetry.record(make_event(DiscordEventKind::Connected, "after-poison"));
        let recent = telemetry.recent(10, None);
        assert!(
            recent.iter().any(|e| e.summary == "after-poison"),
            "telemetry should keep working after lock poisoning"
        );
        assert!(recent.iter().any(|e| e.summary == "before-poison"));
    }

    #[test]
    fn latest_of_returns_newest_match() {
        let telemetry = DiscordTelemetry::new();
        telemetry.record(make_event(DiscordEventKind::Connected, "old-connect"));
        telemetry.record(make_event(DiscordEventKind::Disconnected, "disc"));
        telemetry.record(make_event(DiscordEventKind::Connected, "new-connect"));
        let latest = telemetry.latest_of(DiscordEventKind::Connected).unwrap();
        assert_eq!(latest.summary, "new-connect");
        assert!(telemetry.latest_of(DiscordEventKind::Error).is_none());
    }

    #[test]
    fn discord_event_kind_display_uses_snake_case() {
        assert_eq!(DiscordEventKind::Connected.to_string(), "connected");
        assert_eq!(DiscordEventKind::HeartbeatAck.to_string(), "heartbeat_ack");
        assert_eq!(
            DiscordEventKind::IncomingMessage.to_string(),
            "incoming_message"
        );
        assert_eq!(
            DiscordEventKind::ChannelReconciled.to_string(),
            "channel_reconciled"
        );
    }
}

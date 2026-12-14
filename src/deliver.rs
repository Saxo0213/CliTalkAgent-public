use crate::model::DeliverTarget;
use crate::state::AppState;

/// 依平台把投遞內文送出（Discord 走 send hook、Telegram 現場組 adapter）；不認得的 platform 回錯誤。
pub(crate) fn send_deliver(
    state: &AppState,
    deliver: &DeliverTarget,
    body: &str,
) -> Result<(), String> {
    match deliver.platform.as_str() {
        "discord" => send_discord_deliver(state, &deliver.chat_id, body),
        "telegram" => send_telegram_deliver(&deliver.chat_id, body),
        other => Err(format!("不支援的投遞平台：{other}")),
    }
}

/// 送到 Discord 頻道；若錯誤是頻道已不存在，將該路由標記為失效並記錄系統事件，錯誤照原樣回傳。
fn send_discord_deliver(state: &AppState, channel_id: &str, body: &str) -> Result<(), String> {
    match state.send_to_discord_channel_with_attachments(channel_id, body, Vec::new()) {
        Ok(_) => Ok(()),
        Err(err) => {
            if is_channel_gone_error(&err) && state.registry.mark_discord_route_dead(channel_id) {
                state.record_system_event(format!(
                    "🩹 Discord 頻道 {channel_id} 已不存在（{err}），把該路由標記為失效；之後的投遞會改用這個對象仍在使用的頻道。"
                ));
            }
            Err(err)
        }
    }
}

/// 判斷投遞錯誤是否為頻道永久不存在（`Unknown Channel` / code 10003）；限流、連線、權限類錯誤不算。
fn is_channel_gone_error(err: &str) -> bool {
    let lowered = err.to_ascii_lowercase();
    lowered.contains("unknown channel") || lowered.contains("10003")
}

/// 現場組 Telegram adapter 直接送出；未設定 bot token 時回繁中錯誤。
pub(crate) fn send_telegram_deliver(chat_id: &str, text: &str) -> Result<(), String> {
    use crate::platform::PlatformAdapter;
    let Some(token) = crate::telegram_adapter::resolve_telegram_token() else {
        return Err(String::from("Telegram 尚未設定 bot token"));
    };
    let adapter = crate::telegram_adapter::TelegramAdapter::new(Some(token));
    adapter
        .send(chat_id, text, None)
        .map(|_| ())
        .map_err(|err| format!("Telegram 送出失敗：{err}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{is_channel_gone_error, send_deliver};
    use crate::config::RuntimeConfig;
    use crate::model::{DeliverTarget, DiscordRouteKind};
    use crate::registry::UpsertDiscordRoute;
    use crate::state::AppState;

    fn fresh_state() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        Arc::new(AppState::new(config))
    }

    #[test]
    fn only_permanent_channel_gone_errors_are_classified_as_dead() {
        assert!(is_channel_gone_error("Unknown Channel"));
        assert!(is_channel_gone_error(
            "Http(UnsuccessfulRequest(ErrorResponse { .. code: 10003, message: \"Unknown Channel\" }))"
        ));
        assert!(!is_channel_gone_error(
            "429 Too Many Requests: rate limited, retry after 1.5s"
        ));
        assert!(!is_channel_gone_error("discord runtime not connected"));
        assert!(!is_channel_gone_error(
            "Http(UnsuccessfulRequest(.. code: 50001, message: \"Missing Access\" ))"
        ));
        assert!(!is_channel_gone_error("connection reset by peer"));
    }

    #[test]
    fn unknown_channel_delivery_marks_the_route_dead_and_next_lookup_moves_on() {
        let state = fresh_state();
        for channel in ["1700000000000000002", "1700000000000000003"] {
            state.registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        }
        state.set_discord_send_hook(Box::new(|_channel, _content, _attachments| {
            Err(String::from("Unknown Channel"))
        }));

        let deliver = DeliverTarget {
            platform: String::from("discord"),
            chat_id: String::from("1700000000000000002"),
        };
        let err = send_deliver(&state, &deliver, "時間到！1800 了。").expect_err("投遞應失敗");
        assert!(err.contains("Unknown Channel"), "錯誤要照實回傳：{err}");

        let dead = state
            .registry
            .find_discord_route("1700000000000000002")
            .expect("路由還在（只被標記，不自動刪）");
        assert!(dead.dead_since_ms.is_some(), "頻道不存在要標記失效");

        assert_eq!(
            state
                .registry
                .find_user_discord_route("100000000000000001")
                .expect("還有活路由")
                .channel_id,
            "1700000000000000003"
        );
    }

    #[test]
    fn transient_delivery_failures_never_mark_the_route_dead() {
        let state = fresh_state();
        state.registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("c-live"),
            kind: DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(String::from("100000000000000001")),
            channel_name: None,
        });
        state.set_discord_send_hook(Box::new(|_channel, _content, _attachments| {
            Err(String::from("429 Too Many Requests: rate limited"))
        }));

        let deliver = DeliverTarget {
            platform: String::from("discord"),
            chat_id: String::from("c-live"),
        };
        assert!(send_deliver(&state, &deliver, "hi").is_err());
        assert!(
            state
                .registry
                .find_discord_route("c-live")
                .expect("路由還在")
                .dead_since_ms
                .is_none(),
            "限流是暫時性錯誤，不可判死"
        );
    }
}

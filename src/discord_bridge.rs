use serde::{Deserialize, Serialize};

use crate::model::{DiscordRoute, DiscordRouteKind};
use crate::registry::{Registry, UpsertDiscordRoute};

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordRouteInput {
    pub channel_id: String,
    pub kind: DiscordRouteKind,
    pub butler_id: Option<String>,
    pub user_id: Option<String>,
    #[serde(default)]
    pub channel_name: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordInboundRoute {
    pub channel_id: String,
    pub route: Option<DiscordRoute>,
    pub target: String,
}

pub fn format_nickname(nick: &str) -> String {
    let nick = nick.trim().trim_start_matches('[').trim_end_matches(']');
    if nick.is_empty() {
        String::from("[unknown]")
    } else {
        format!("[{nick}]")
    }
}

pub fn upsert_route(registry: &Registry, input: DiscordRouteInput) -> DiscordRoute {
    registry.upsert_discord_route(UpsertDiscordRoute {
        channel_id: input.channel_id,
        kind: input.kind,
        butler_id: input.butler_id,
        user_id: input.user_id,
        channel_name: input.channel_name,
    })
}

/// 入站路由的判定結果：常駐 agent（帶 agent id）、Discord 使用者（帶 user id）或未路由。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundTarget {
    Butler(String),
    User(String),
    Unrouted,
}

/// 依 Discord 頻道 id 查路由表，決定入站訊息的去向：
/// - agent 頻道 → 對應常駐 agent 的 session；
/// - 使用者頻道 → 該使用者的專屬 session；
/// - 查無路由 → `Unrouted`，呼叫端走預設路徑。
pub fn route_inbound_message(registry: &Registry, channel_id: &str) -> InboundTarget {
    match registry.find_discord_route(channel_id) {
        Some(route) => match route.kind {
            DiscordRouteKind::Legacy => InboundTarget::Unrouted,
            DiscordRouteKind::Butler => route
                .butler_id
                .map(InboundTarget::Butler)
                .unwrap_or(InboundTarget::Unrouted),
            DiscordRouteKind::User => route
                .user_id
                .map(InboundTarget::User)
                .unwrap_or(InboundTarget::Unrouted),
        },
        None => InboundTarget::Unrouted,
    }
}

pub fn route_inbound(registry: &Registry, channel_id: &str) -> DiscordInboundRoute {
    let route = registry.find_discord_route(channel_id);
    let target = match route.as_ref().map(|route| &route.kind) {
        Some(DiscordRouteKind::Legacy) => String::from("unrouted"),
        Some(DiscordRouteKind::Butler) => String::from("butler"),
        Some(DiscordRouteKind::User) => String::from("user"),
        None => String::from("butler"),
    };
    DiscordInboundRoute {
        channel_id: channel_id.to_string(),
        route,
        target,
    }
}

#[cfg(test)]
mod tests {
    use crate::model::DiscordRouteKind;
    use crate::registry::Registry;

    use super::{
        DiscordRouteInput, InboundTarget, format_nickname, route_inbound, route_inbound_message,
        upsert_route,
    };

    #[test]
    fn inbound_routes_butler_channel_to_butler() {
        use crate::registry::UpsertDiscordRoute;
        let registry = Registry::with_data_dir(None);
        registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("c-dd"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });

        let target = route_inbound_message(&registry, "c-dd");
        assert_eq!(
            target,
            InboundTarget::Butler(String::from("butler_default"))
        );
    }

    #[test]
    fn inbound_routes_user_channel_to_user() {
        use crate::registry::UpsertDiscordRoute;
        let registry = Registry::with_data_dir(None);
        registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("c-user"),
            kind: DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(String::from("100000000000000001")),
            channel_name: None,
        });

        let target = route_inbound_message(&registry, "c-user");
        assert_eq!(
            target,
            InboundTarget::User(String::from("100000000000000001"))
        );
    }

    #[test]
    fn inbound_unknown_channel_is_unrouted() {
        let registry = Registry::with_data_dir(None);
        let target = route_inbound_message(&registry, "c-nowhere");
        assert_eq!(target, InboundTarget::Unrouted);
    }

    #[test]
    fn formats_nickname_and_routes_channel() {
        assert_eq!(format_nickname("小助"), "[小助]");
        assert_eq!(format_nickname("[小助]"), "[小助]");

        let registry = Registry::with_data_dir(None);
        upsert_route(
            &registry,
            DiscordRouteInput {
                channel_id: String::from("c1"),
                kind: DiscordRouteKind::Butler,
                butler_id: Some(String::from("butler_default")),
                user_id: None,
                channel_name: None,
            },
        );
        let routed = route_inbound(&registry, "c1");
        assert_eq!(routed.target, "butler");

        upsert_route(
            &registry,
            DiscordRouteInput {
                channel_id: String::from("c-legacy"),
                kind: DiscordRouteKind::Legacy,
                butler_id: None,
                user_id: None,
                channel_name: None,
            },
        );
        assert_eq!(route_inbound(&registry, "c-legacy").target, "unrouted");
    }
}

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::discord_telemetry::{DiscordEvent, DiscordEventKind, DiscordIdentity};
use crate::model::{Butler, DiscordRoute, DiscordRouteKind};
use crate::msg_coalesce::CoalescedAttachment;
use crate::protocol::execute_protocol_text;
use crate::registry::{UpdateDiscordSettings, UpsertDiscordRoute};
use crate::state::AppState;
use serde_json::{Value, json};
use serenity::all::{
    Attachment, ChannelId, ChannelType, GatewayIntents, GuildChannel, GuildId, Member, Message,
    MessageId, MessageReference, Ready, UserId,
};
use serenity::async_trait;
use serenity::builder::{CreateChannel, EditChannel};
use serenity::prelude::*;

/// 系統在 Discord 上建立或辨認的分類、頻道與身分組名稱（`config.json` 的 `discordNames`）。
fn names() -> &'static crate::config::DiscordNames {
    crate::site_settings::discord_names()
}

static DISCORD_CLIENT_RUNNING: AtomicBool = AtomicBool::new(false);

const RECONNECT_BASE_DELAY_SECS: u64 = 1;
const RECONNECT_MAX_DELAY_SECS: u64 = 300;
const RECONNECT_STABLE_SECS: u64 = 120;

pub struct DiscordClientHandle {
    _thread: JoinHandle<()>,
    stop: Arc<AtomicBool>,
    state: Arc<AppState>,
}

impl Drop for DiscordClientHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.state.discord_telemetry().mark_runtime_stopped();
    }
}

#[derive(Clone, Debug)]
struct DiscordClientConfig {
    token: String,
    guild_id: String,
    reply_to_discord: bool,
}

pub fn start_discord_client(state: Arc<AppState>) -> Option<DiscordClientHandle> {
    let config = match DiscordClientConfig::load() {
        Some(config) => config,
        None => {
            state.record_system_event(
                "Discord bot skipped: CLITALK_DISCORD_TOKEN / CLITALK_DISCORD_GUILD not configured",
            );
            return None;
        }
    };
    if !try_claim_discord_client() {
        state.record_system_event("Discord bot skipped: client already running");
        return None;
    }
    let thread_state = Arc::clone(&state);
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let handle = match thread::Builder::new()
        .name(String::from("clitalk-discord-client"))
        .spawn(move || {
            run_discord_thread(thread_state, config, thread_stop);
            release_discord_client();
        }) {
        Ok(handle) => handle,
        Err(err) => {
            release_discord_client();
            state.record_error_event(format!("Discord bot thread failed: {err}"));
            return None;
        }
    };
    state.discord_telemetry().mark_runtime_initialised();
    Some(DiscordClientHandle {
        _thread: handle,
        stop,
        state,
    })
}

fn try_claim_discord_client() -> bool {
    DISCORD_CLIENT_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

fn release_discord_client() {
    DISCORD_CLIENT_RUNNING.store(false, Ordering::SeqCst);
}

fn run_discord_thread(state: Arc<AppState>, config: DiscordClientConfig, stop: Arc<AtomicBool>) {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            state.record_error_event(format!("Discord runtime failed: {err}"));
            return;
        }
    };
    runtime.block_on(async move {
        run_discord_reconnect_loop(state, config, stop).await;
    });
}

/// 指數退避：第 `attempt` 次重連等待 `base * 2^attempt` 秒，上限 `RECONNECT_MAX_DELAY_SECS`。
fn reconnect_backoff(attempt: u32) -> Duration {
    let exponent = attempt.min(16);
    let secs = RECONNECT_BASE_DELAY_SECS
        .saturating_mul(1u64 << exponent)
        .min(RECONNECT_MAX_DELAY_SECS);
    Duration::from_secs(secs)
}

/// Discord 連線中斷或失敗後，自動以指數退避重連；連線維持夠久會把退避計數歸零。
async fn run_discord_reconnect_loop(
    state: Arc<AppState>,
    config: DiscordClientConfig,
    stop: Arc<AtomicBool>,
) {
    let mut attempt: u32 = 0;
    while !stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        match run_discord_client(state.clone(), config.clone()).await {
            Ok(()) => {
                state.record_system_event("Discord bot disconnected");
                state.discord_telemetry().record(DiscordEvent::new(
                    DiscordEventKind::Disconnected,
                    "Discord bot disconnected",
                ));
                state.discord_telemetry().clear_identity();
            }
            Err(err) => {
                let summary = format!("Discord bot stopped: {err}");
                state.record_error_event(summary.clone());
                state.discord_telemetry().record(
                    DiscordEvent::new(DiscordEventKind::Error, summary).with_error(err.to_string()),
                );
                state.discord_telemetry().record(DiscordEvent::new(
                    DiscordEventKind::Disconnected,
                    "Discord bot disconnected",
                ));
                state.discord_telemetry().clear_identity();
            }
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if started.elapsed() >= Duration::from_secs(RECONNECT_STABLE_SECS) {
            attempt = 0;
        }
        let delay = reconnect_backoff(attempt);
        state.record_system_event(format!(
            "Discord bot reconnecting in {}s (attempt {})",
            delay.as_secs(),
            attempt.saturating_add(1)
        ));
        let sleep = tokio::time::sleep(delay);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if stop.load(Ordering::SeqCst) {
                        state.record_system_event("Discord bot reconnect loop stopped");
                        return;
                    }
                }
            }
        }
        attempt = attempt.saturating_add(1);
    }
    state.record_system_event("Discord bot reconnect loop stopped");
}

async fn run_discord_client(
    state: Arc<AppState>,
    config: DiscordClientConfig,
) -> serenity::Result<()> {
    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::DIRECT_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_MEMBERS;
    let handler = Handler {
        state: Arc::clone(&state),
        guild_id: config.guild_id.clone(),
        reply_to_discord: config.reply_to_discord,
        bot_id: Arc::new(OnceLock::new()),
        category_id: Arc::new(Mutex::new(None)),
        coalescer: Arc::new(crate::msg_coalesce::MsgCoalescer::default()),
    };
    let mut client = Client::builder(&config.token, intents)
        .event_handler(handler)
        .await?;
    state
        .registry
        .update_discord_settings(UpdateDiscordSettings {
            token_set: Some(true),
            guild_id: Some(config.guild_id.clone()),
            channel_id: None,
        });
    state.record_system_event(format!(
        "Discord bot starting: guild={} replyToDiscord={}",
        config.guild_id, config.reply_to_discord
    ));

    let send_handle =
        install_discord_send_hook(&state, Arc::clone(&client.http), config.guild_id.clone());

    let start_result = client.start().await;

    state.clear_discord_send_hook();
    state.clear_discord_create_channel_hook();
    state.clear_discord_rename_channel_hook();
    state.clear_discord_delete_channel_hook();
    drop(send_handle);

    start_result
}

/// 送進 Discord runtime 的命令（發訊息、建頻道、改名、刪頻道），經同一條 mpsc 交給 dispatcher task。
enum DiscordCommand {
    Send {
        channel_id: String,
        content: String,
        attachments: Vec<String>,
        reply: tokio::sync::oneshot::Sender<Result<Option<String>, String>>,
    },
    CreateChannel {
        name: String,
        anchor_channel_id: Option<String>,
        reply: tokio::sync::oneshot::Sender<Result<(String, String), String>>,
    },
    RenameChannel {
        channel_id: String,
        name: String,
        reply: tokio::sync::oneshot::Sender<Result<String, String>>,
    },
    DeleteChannel {
        channel_id: String,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
}

/// dispatcher task 的 join handle 包裝：drop 時關閉 sender 讓 task 結束。
struct DiscordSendHandle {
    _task: tokio::task::JoinHandle<()>,
}

fn install_discord_send_hook(
    state: &Arc<AppState>,
    http: Arc<serenity::http::Http>,
    guild_id: String,
) -> DiscordSendHandle {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DiscordCommand>();
    let dispatcher_guild_id = guild_id.clone();
    let task = tokio::spawn(async move {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                DiscordCommand::Send {
                    channel_id,
                    content,
                    attachments,
                    reply,
                } => {
                    let result =
                        dispatch_discord_send(&http, &channel_id, &content, &attachments).await;
                    let _ = reply.send(result);
                }
                DiscordCommand::CreateChannel {
                    name,
                    anchor_channel_id,
                    reply,
                } => {
                    let result = dispatch_discord_create_channel(
                        &http,
                        &dispatcher_guild_id,
                        &name,
                        anchor_channel_id.as_deref(),
                    )
                    .await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let _ = reply.send(result);
                }
                DiscordCommand::RenameChannel {
                    channel_id,
                    name,
                    reply,
                } => {
                    let result = dispatch_discord_rename_channel(&http, &channel_id, &name).await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let _ = reply.send(result);
                }
                DiscordCommand::DeleteChannel { channel_id, reply } => {
                    let result = dispatch_discord_delete_channel(&http, &channel_id).await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let _ = reply.send(result);
                }
            }
        }
    });
    let tx = Arc::new(tx);
    let send_tx = Arc::clone(&tx);
    let rename_tx = Arc::clone(&tx);
    let delete_tx = Arc::clone(&tx);
    state.set_discord_send_hook(Box::new(move |channel_id, content, attachments| {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let cmd = DiscordCommand::Send {
            channel_id,
            content,
            attachments,
            reply: rtx,
        };
        if send_tx.send(cmd).is_err() {
            return Err(String::from("discord runtime not connected"));
        }
        match rrx.blocking_recv() {
            Ok(result) => result,
            Err(_) => Err(String::from("discord runtime dropped reply channel")),
        }
    }));
    state.set_discord_create_channel_hook(Box::new(move |name, anchor_channel_id| {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let cmd = DiscordCommand::CreateChannel {
            name,
            anchor_channel_id,
            reply: rtx,
        };
        if tx.send(cmd).is_err() {
            return Err(String::from("discord runtime not connected"));
        }
        match rrx.blocking_recv() {
            Ok(result) => result,
            Err(_) => Err(String::from("discord runtime dropped reply channel")),
        }
    }));
    state.set_discord_rename_channel_hook(Box::new(move |channel_id, name| {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let cmd = DiscordCommand::RenameChannel {
            channel_id,
            name,
            reply: rtx,
        };
        if rename_tx.send(cmd).is_err() {
            return Err(String::from("discord runtime not connected"));
        }
        match rrx.blocking_recv() {
            Ok(result) => result,
            Err(_) => Err(String::from("discord runtime dropped reply channel")),
        }
    }));
    state.set_discord_delete_channel_hook(Box::new(move |channel_id| {
        let (rtx, rrx) = tokio::sync::oneshot::channel();
        let cmd = DiscordCommand::DeleteChannel {
            channel_id,
            reply: rtx,
        };
        if delete_tx.send(cmd).is_err() {
            return Err(String::from("discord runtime not connected"));
        }
        match rrx.blocking_recv() {
            Ok(result) => result,
            Err(_) => Err(String::from("discord runtime dropped reply channel")),
        }
    }));
    DiscordSendHandle { _task: task }
}

/// 改一個既有頻道的名稱，回 Discord 正規化後的實際名稱。
async fn dispatch_discord_rename_channel(
    http: &serenity::http::Http,
    channel_id: &str,
    name: &str,
) -> Result<String, String> {
    let id: u64 = channel_id
        .parse()
        .map_err(|_| String::from("頻道 id 無效，無法改名"))?;
    let sanitized = discord_channel_name(name);
    let channel = ChannelId::new(id)
        .edit(http, EditChannel::new().name(sanitized.as_str()))
        .await
        .map_err(|err| format!("改頻道名稱失敗：{err}"))?;
    Ok(channel.name.clone())
}

/// 刪除一個頻道（連同該頻道的訊息）。呼叫端必須先完成二度確認。
async fn dispatch_discord_delete_channel(
    http: &serenity::http::Http,
    channel_id: &str,
) -> Result<(), String> {
    let id: u64 = channel_id
        .parse()
        .map_err(|_| String::from("頻道 id 無效，無法刪除"))?;
    ChannelId::new(id)
        .delete(http)
        .await
        .map_err(|err| format!("刪除頻道失敗：{err}"))?;
    Ok(())
}

/// 在 guild 裡 find-or-create 一個文字頻道，回 `(channel_id, 實際名稱)`。
/// 分類取 `anchor_channel_id` 所在頻道的父分類；沒有 anchor 時建在 guild 根層。
async fn dispatch_discord_create_channel(
    http: &serenity::http::Http,
    guild_id: &str,
    name: &str,
    anchor_channel_id: Option<&str>,
) -> Result<(String, String), String> {
    let guild_id: u64 = guild_id
        .parse()
        .map_err(|_| String::from("guild id 無效，無法建立頻道"))?;
    let guild = GuildId::new(guild_id);
    let mut channels = guild
        .channels(http)
        .await
        .map_err(|err| format!("讀取伺服器頻道清單失敗：{err}"))?;
    let category_id = anchor_channel_id
        .and_then(|id| id.parse::<u64>().ok())
        .map(ChannelId::new)
        .and_then(|id| channels.get(&id).and_then(|channel| channel.parent_id));
    let sanitized = discord_channel_name(name);
    let channel = match category_id {
        Some(category) => {
            ensure_discord_text_channel(http, guild, &mut channels, category, &sanitized).await
        }
        None => {
            guild
                .create_channel(
                    http,
                    CreateChannel::new(sanitized.as_str()).kind(ChannelType::Text),
                )
                .await
        }
    }
    .map_err(|err| format!("建立頻道失敗：{err}"))?;
    Ok((channel_id_string(channel.id), channel.name.clone()))
}

async fn dispatch_discord_send(
    http: &serenity::http::Http,
    channel_id: &str,
    content: &str,
    attachments: &[String],
) -> Result<Option<String>, String> {
    let id = channel_id
        .parse::<u64>()
        .map_err(|err| format!("invalid channel id {channel_id}: {err}"))?;
    let channel = ChannelId::new(id);

    let mut chunks = split_discord_message(content, 1900);

    if attachments.is_empty() {
        if chunks.is_empty() {
            return Ok(None);
        }
        let mut last_id = None;
        let mut last_err = None;
        for chunk in &chunks {
            match channel.say(http, chunk.as_str()).await {
                Ok(message) => last_id = Some(message.id.get().to_string()),
                Err(err) => {
                    eprintln!("[discord] 分段送出失敗（續送其餘段）：{err}");
                    last_err = Some(err.to_string());
                }
            }
        }
        return match (last_id, last_err) {
            (Some(id), _) => Ok(Some(id)),
            (None, Some(err)) => Err(err),
            (None, None) => Ok(None),
        };
    }

    let last_text = chunks.pop().unwrap_or_default();
    for chunk in &chunks {
        if let Err(err) = channel.say(http, chunk.as_str()).await {
            eprintln!("[discord] 分段送出失敗（續送其餘段與附件）：{err}");
        }
    }

    let mut builder = serenity::builder::CreateMessage::new().content(last_text);
    for path in attachments {
        match serenity::builder::CreateAttachment::path(path).await {
            Ok(file) => builder = builder.add_file(file),
            Err(err) => return Err(format!("讀取附件失敗 {path}: {err}")),
        }
    }
    match channel.send_message(http, builder).await {
        Ok(message) => Ok(Some(message.id.get().to_string())),
        Err(err) => Err(err.to_string()),
    }
}

struct Handler {
    state: Arc<AppState>,
    guild_id: String,
    reply_to_discord: bool,
    bot_id: Arc<OnceLock<UserId>>,
    category_id: Arc<Mutex<Option<ChannelId>>>,
    coalescer: Arc<crate::msg_coalesce::MsgCoalescer>,
}

const DISCORD_INBOUND_ACK_TEXT: &str = "🤔 思考中…";

fn discord_model_command_reply(
    state: &AppState,
    author_id: &str,
    author: &str,
    arg: &str,
) -> String {
    let default_provider = state
        .registry
        .find_butler("butler_dd")
        .map(|butler| butler.provider)
        .or_else(|| crate::adapters::parse_provider(&state.config.default_provider))
        .unwrap_or(crate::model::Provider::Claude);
    let session = state
        .registry
        .ensure_user_session(author_id, author, default_provider);
    let provider_name = crate::adapters::provider_name(&session.provider);
    if arg.is_empty() {
        let current = state
            .registry
            .session_model(&session.id)
            .unwrap_or_else(|| String::from("預設"));
        let choices = match session.provider {
            crate::model::Provider::Claude => "haiku / sonnet / opus",
            crate::model::Provider::Codex => "Codex model ID（例如 gpt-5.2-codex）",
        };
        return format!(
            "🧠 你目前的 {provider_name} 模型：**{current}**\n切換：`/model <{choices}>`；回預設：`/model default`"
        );
    }
    match crate::model::normalize_model_for_provider(&session.provider, arg) {
        Ok(None) => {
            state.registry.set_session_model(&session.id, None);
            format!("🧠 已回到 **{provider_name} 預設模型**。下一則訊息起生效。")
        }
        Ok(Some(model)) => {
            state
                .registry
                .set_session_model(&session.id, Some(model.as_str()));
            format!("🧠 已切換到 **{model}**。下一則訊息起生效。")
        }
        Err(err) => format!("⚠️ {provider_name} 模型無效：{err}"),
    }
}

const DISCORD_PROGRESS_HEARTBEAT_SECS: u64 = 2;

const ELAPSED_NOTE_THRESHOLD_SECS: u64 = 8;

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, ctx: Context, ready: Ready) {
        let bot_tag = ready.user.tag();
        let bot_id = ready.user.id.get().to_string();
        let bot_username = ready.user.name.clone();
        let _ = self.bot_id.set(ready.user.id);
        self.state
            .record_system_event(format!("Discord bot connected: {bot_tag}"));
        self.state
            .discord_telemetry()
            .set_identity(DiscordIdentity {
                bot_id: Some(bot_id),
                bot_username: Some(bot_username),
            });
        self.state.discord_telemetry().record(DiscordEvent::new(
            DiscordEventKind::Connected,
            format!("Discord bot connected: {bot_tag}"),
        ));
        if let Err(err) = self
            .sync_discord_layout(&ctx, LayoutSyncTrigger::Boot)
            .await
        {
            let summary = format!("Discord sync failed: {err}");
            self.state.record_error_event(summary.clone());
            self.state.discord_telemetry().record(
                DiscordEvent::new(DiscordEventKind::Error, summary).with_error(err.to_string()),
            );
        }
        self.spawn_periodic_reconcile(ctx);
    }

    async fn message(&self, ctx: Context, message: Message) {
        if message.author.bot {
            return;
        }
        if message.guild_id.is_none() {
            self.handle_dm(ctx, message).await;
            return;
        }
        if message
            .guild_id
            .map(|guild_id| guild_id.get().to_string())
            .as_deref()
            != Some(self.guild_id.as_str())
        {
            return;
        }
        let text = message.content.trim();
        if text.is_empty() && message.attachments.is_empty() {
            return;
        }
        let author = message
            .member
            .as_ref()
            .and_then(|member| member.nick.clone())
            .or_else(|| message.author.global_name.clone())
            .unwrap_or_else(|| message.author.name.clone());
        let author_id = message.author.id.get().to_string();

        if text == "/model" || text.starts_with("/model ") {
            self.handle_model_command(&ctx, &message, &author, &author_id, text)
                .await;
            return;
        }

        let origin_channel_id = self.routed_channel_id(&ctx, message.channel_id).await;

        let origin_route = self.state.registry.find_discord_route(&origin_channel_id);
        let is_user_channel = origin_route
            .as_ref()
            .map(|route| route.kind == DiscordRouteKind::User)
            .unwrap_or(false);
        let is_authors_own_channel = origin_route
            .as_ref()
            .map(|route| {
                route.kind == DiscordRouteKind::User
                    && route.user_id.as_deref() == Some(author_id.as_str())
            })
            .unwrap_or(false);

        if is_authors_own_channel {
            self.state
                .registry
                .touch_discord_route_seen(&origin_channel_id);
        }

        let mentioned = self
            .bot_id
            .get()
            .map(|bot_id| message.mentions.iter().any(|user| user.id == *bot_id))
            .unwrap_or(false);

        let summary = inbound_summary(&author, text);
        let event = DiscordEvent::new(DiscordEventKind::IncomingMessage, summary)
            .with_channel(origin_channel_id.clone())
            .with_message(message.id.get().to_string());
        self.state.discord_telemetry().record(event);

        if !is_user_channel && !mentioned {
            return;
        }

        if let Some(arg) = crate::link_code::parse_link_command(text) {
            let now = dm_now_ms();
            let identity_key = format!("discord:{author_id}");
            let link_state = std::sync::Arc::clone(&self.state);
            let outcome = tokio::task::spawn_blocking(move || {
                crate::link_code::process_link_command(
                    &link_state,
                    &identity_key,
                    arg.as_deref(),
                    now,
                )
            })
            .await
            .unwrap_or(crate::link_code::LinkOutcome::NoDb);
            let reply = match outcome {
                crate::link_code::LinkOutcome::NoDb => {
                    String::from("⚠️ 目前無法綁定（記憶系統未啟用），請稍後再試。")
                }
                crate::link_code::LinkOutcome::Issued { code } => format!(
                    "🔗 綁定碼：**{code}**\n\n到你想併入這個帳號的**另一個平台**私訊我，輸入：`%link {code}`\n（避開 `/` 斜線命令；5 分鐘內有效。）"
                ),
                crate::link_code::LinkOutcome::Redeemed { .. } => String::from(
                    "✅ 已綁定！這個 Discord 帳號已併入你的跨平台身分，記憶與對話會共用。\n（若還沒有私訊我的權限，仍需擁有者核可才能對我下指令。）",
                ),
                crate::link_code::LinkOutcome::InvalidCode => {
                    String::from("❌ 綁定碼無效或已過期。請在原本平台用 %link 重新產生一組。")
                }
                crate::link_code::LinkOutcome::SameIdentity => String::from(
                    "ℹ️ 這組碼是你在這個平台產生的，請到**另一個平台**輸入它才能合併。",
                ),
            };
            let _ = message.channel_id.say(&ctx.http, reply).await;
            return;
        }

        {
            let store =
                crate::discord_pairing::PairingStore::new(self.state.config.data_dir.clone());
            if !store.is_approved(&author_id) {
                let now = dm_now_ms();
                match store.request_code(&author_id, &author, now) {
                    Ok(crate::discord_pairing::RequestOutcome::Issued { code }) => {
                        let reply = format!(
                            "👋 你目前沒有對我下指令的權限。請把下面這組配對碼交給 CliTalkAgent 擁有者核可：\n\n**{code}**\n\n（1 小時內有效；擁有者核可後你就能直接對我下指令。）"
                        );
                        let _ = message.channel_id.say(&ctx.http, reply).await;
                        self.state.record_error_event(format!(
                            "Discord 頻道配對請求：{author}（{author_id}）配對碼 {code}；用 approve_discord_pairing 核可。"
                        ));
                    }
                    Ok(crate::discord_pairing::RequestOutcome::RateLimited {
                        retry_after_secs,
                    }) => {
                        let mins = retry_after_secs / 60 + 1;
                        let _ = message
                            .channel_id
                            .say(
                                &ctx.http,
                                format!("⏳ 你剛剛已經要過配對碼了，請約 {mins} 分鐘後再試。"),
                            )
                            .await;
                    }
                    Ok(crate::discord_pairing::RequestOutcome::QueueFull) => {
                        let _ = message
                            .channel_id
                            .say(&ctx.http, "目前等待核可的配對請求過多，請稍後再試。")
                            .await;
                    }
                    Ok(crate::discord_pairing::RequestOutcome::AlreadyApproved) => {}
                    Err(err) => {
                        self.state
                            .record_error_event(format!("Discord 頻道配對處理失敗：{err}"));
                    }
                }
                return;
            }
        }

        let mut target_channel_id = origin_channel_id.clone();
        if mentioned && !is_authors_own_channel {
            match self
                .ensure_user_channel(&ctx, &author_id, &message.author.name)
                .await
            {
                Ok(user_channel) => {
                    target_channel_id = user_channel.clone();
                    if user_channel != origin_channel_id {
                        let pointer = format!("已為你開了專屬頻道：<#{user_channel}>");
                        let _ = message.channel_id.say(&ctx.http, pointer).await;
                    }
                }
                Err(err) => {
                    self.state.record_error_event(format!(
                        "建立使用者專屬頻道失敗（user={author_id}）：{err}"
                    ));
                }
            }
        }

        let reply_channel = match target_channel_id.parse::<u64>() {
            Ok(id) => ChannelId::new(id),
            Err(_) => message.channel_id,
        };
        let reply_ref = if reply_channel == message.channel_id {
            Some(message.id)
        } else {
            None
        };

        let (message_attachments, attachment_failure_notes) =
            resolve_discord_attachments(&self.state, &message.attachments).await;
        let reply_context = resolve_reply_context(&ctx, &message).await;
        let target_route = self.state.registry.find_discord_route(&target_channel_id);
        let channel_prefix = channel_context_prefix(target_route.as_ref(), &target_channel_id);
        let mut text_with_notes = format!(
            "{channel_prefix}\n{}",
            prepend_reply_context(reply_context.as_ref(), text)
        );
        for note in &attachment_failure_notes {
            if !text_with_notes.is_empty() {
                text_with_notes.push('\n');
            }
            text_with_notes.push_str(note);
        }

        let (turn_text, turn_attachments): (String, Vec<CoalescedAttachment>) =
            if self.state.config.discord_coalesce_enabled
                && matches!(
                    crate::discord_bridge::route_inbound_message(
                        &self.state.registry,
                        &target_channel_id
                    ),
                    crate::discord_bridge::InboundTarget::User(_)
                )
            {
                let key = format!("{target_channel_id}\u{0}{author_id}");
                if !self.coalescer.submit(
                    key.clone(),
                    text_with_notes.clone(),
                    message_attachments.clone(),
                    std::time::Instant::now(),
                ) {
                    return;
                }
                let merged = loop {
                    match self.coalescer.poll_flush(&key, std::time::Instant::now()) {
                        Ok(merged) => break merged,
                        Err(wait) => tokio::time::sleep(wait).await,
                    }
                };
                (merged.text, merged.attachments)
            } else {
                (text_with_notes, message_attachments)
            };

        let state = Arc::clone(&self.state);
        let channel_id = target_channel_id.clone();
        let attach_roots = attachment_roots(&self.state, &target_channel_id);
        let post_owner = match crate::discord_bridge::route_inbound_message(
            &self.state.registry,
            &target_channel_id,
        ) {
            crate::discord_bridge::InboundTarget::User(user_id) => Some(user_id),
            _ => None,
        };
        let mut ack_message: Option<Message> = None;
        if self.reply_to_discord {
            self.state.discord_telemetry().record(
                DiscordEvent::new(
                    DiscordEventKind::OutgoingMessage,
                    outbound_summary(DISCORD_INBOUND_ACK_TEXT),
                )
                .with_channel(channel_id.clone()),
            );
            match reply_channel.say(&ctx.http, DISCORD_INBOUND_ACK_TEXT).await {
                Ok(ack) => ack_message = Some(ack),
                Err(err) => {
                    let detail = format!("Discord ack send failed: {err}");
                    self.state.discord_telemetry().record(
                        DiscordEvent::new(DiscordEventKind::Error, detail)
                            .with_channel(channel_id.clone())
                            .with_error(err.to_string()),
                    );
                }
            }
        }
        let payload = json!({
            "kind": "discord.inbound",
            "payload": {
                "channelId": channel_id,
                "author": author,
                "userId": author_id,
                "text": turn_text,
                "autoReply": self.reply_to_discord,
                "attachments": discord_attachments_json(&turn_attachments),
            }
        })
        .to_string();
        let status_agent_id: Option<String> =
            match crate::discord_bridge::route_inbound_message(&self.state.registry, &channel_id) {
                crate::discord_bridge::InboundTarget::User(user_id) => {
                    Some(format!("discord_user_{user_id}"))
                }
                crate::discord_bridge::InboundTarget::Butler(butler_id) => Some(butler_id),
                _ => None,
            };
        let worker = tokio::task::spawn_blocking(move || execute_protocol_text(state, &payload));
        let started = std::time::Instant::now();
        let worker_outcome = self
            .drive_progress_heartbeat(
                &ctx,
                reply_channel,
                ack_message.as_ref(),
                status_agent_id,
                worker,
                started,
            )
            .await;
        let result = match worker_outcome {
            Ok(result) => result,
            Err(err) => {
                let detail = format!("CliTalkAgent Discord worker failed: {err}");
                self.state.discord_telemetry().record(
                    DiscordEvent::new(DiscordEventKind::Error, detail.clone())
                        .with_channel(channel_id.clone())
                        .with_error(err.to_string()),
                );
                let _ = reply_channel.say(&ctx.http, detail).await;
                return;
            }
        };
        if !self.reply_to_discord {
            return;
        }
        let reply_texts = tokio::task::spawn_blocking(move || judge_outbound_reply(&result))
            .await
            .unwrap_or_default();

        let output_channel = reply_channel;
        let combined = reply_texts.join("\n");
        if !combined.trim().is_empty() {
            let (main_text, posts) = extract_channel_posts(&combined);
            let mut posted_channels: Vec<(String, ChannelId)> = Vec::new();
            for (channel_name, content) in posts {
                if content.trim().is_empty() {
                    continue;
                }
                let target = self
                    .ensure_skill_channel(
                        &ctx,
                        reply_channel,
                        &channel_name,
                        &author_id,
                        post_owner.as_deref(),
                    )
                    .await
                    .unwrap_or(output_channel);
                self.send_with_attachments(&ctx, target, &content, None, attach_roots.as_deref())
                    .await;
                posted_channels.push((channel_name, target));
            }
            let has_body = !main_text.trim().is_empty();
            if has_body {
                let mut body = main_text;
                for (name, id) in &posted_channels {
                    body = body.replace(&format!("#{name}"), &format!("<#{}>", id.get()));
                }
                let secs = started.elapsed().as_secs();
                let final_text = if secs >= ELAPSED_NOTE_THRESHOLD_SECS {
                    format!("{body}\n\n（耗時 {secs} 秒）")
                } else {
                    body
                };
                let is_task = !posted_channels.is_empty() || final_text.contains("[[attach:");
                let turn_reply_ref = if is_task { reply_ref } else { None };
                self.send_with_attachments(
                    &ctx,
                    output_channel,
                    &final_text,
                    turn_reply_ref,
                    attach_roots.as_deref(),
                )
                .await;
            }
        }
        if let Some(ack) = ack_message.as_ref() {
            let _ = reply_channel.delete_message(&ctx.http, ack.id).await;
        }
    }

    async fn guild_member_addition(&self, ctx: Context, member: Member) {
        if member.guild_id.get().to_string() != self.guild_id {
            return;
        }
        if member.user.bot {
            return;
        }
        let user_id = member.user.id.get().to_string();
        let username = member.user.name.clone();
        self.assign_member_role(&ctx, &member, &names().member_role)
            .await;
        match self.ensure_user_channel(&ctx, &user_id, &username).await {
            Ok(channel_id) => {
                self.state.record_system_event(format!(
                    "Discord 新成員加入：{username}（{user_id}）→ 已建立專屬頻道 {channel_id}"
                ));
                if let Ok(raw) = channel_id.parse::<u64>() {
                    let welcome = format!(
                        "👋 歡迎 <@{user_id}>！這是你的專屬區，有任何需求在這裡直接跟我說就好。"
                    );
                    let _ = ChannelId::new(raw).say(&ctx.http, welcome).await;
                }
            }
            Err(err) => {
                self.state.record_error_event(format!(
                    "Discord 新成員 {username}（{user_id}）建立專屬頻道失敗：{err}"
                ));
            }
        }
    }
}

impl Handler {
    /// `/model` 指令：查看或切換這位使用者主 agent 的模型覆寫，在原頻道回覆。
    async fn handle_model_command(
        &self,
        ctx: &Context,
        message: &Message,
        author: &str,
        author_id: &str,
        text: &str,
    ) {
        let arg = text.strip_prefix("/model").unwrap_or("").trim();
        let reply = discord_model_command_reply(&self.state, author_id, author, arg);
        let _ = message.channel_id.say(&ctx.http, reply).await;
    }

    /// 送一段純文字到頻道；給定 `reply_to` 時做成「引用回覆」（指到使用者那則訊息）。
    async fn say_maybe_reply(
        &self,
        ctx: &Context,
        channel: ChannelId,
        content: String,
        reply_to: Option<MessageId>,
    ) {
        let mut builder = serenity::builder::CreateMessage::new().content(content);
        if let Some(mid) = reply_to {
            builder = builder.reference_message(MessageReference::from((channel, mid)));
        }
        let _ = channel.send_message(&ctx.http, builder).await;
    }

    /// 把一段文字送到某 Discord 頻道；先抽出 `[[attach: 路徑]]` 標記附上本機檔案，再送出。
    /// `reply_to`：非 None 時把訊息做成「引用回覆」。
    ///
    /// `attach_roots`：附件可放行的根目錄（見 [`attachment_roots`]）；`None`＝不限。
    /// 不在根目錄內的附件不上傳，訊息尾端附一行說明。
    async fn send_with_attachments(
        &self,
        ctx: &Context,
        channel: ChannelId,
        text: &str,
        reply_to: Option<MessageId>,
        attach_roots: Option<&[std::path::PathBuf]>,
    ) {
        let (clean_text, requested) = extract_attachments(text);
        let (files, rejected) = filter_attachments(requested, attach_roots);
        let clean_text = if rejected.is_empty() {
            clean_text
        } else {
            eprintln!("[attach] 附件不在放行目錄內，不上傳：{rejected:?}");
            self.state.record_system_event(format!(
                "Discord 附件不在助理工作區或工具輸出目錄內，未上傳：{rejected:?}"
            ));
            format!("{clean_text}\n\n{}", rejected_attachments_note(&rejected))
        };
        self.state.discord_telemetry().record(
            DiscordEvent::new(
                DiscordEventKind::OutgoingMessage,
                outbound_summary(&clean_text),
            )
            .with_channel(channel_id_string(channel)),
        );
        if files.is_empty() {
            let chunks = split_discord_message(&clean_text, 1900);
            eprintln!(
                "[attach] 無 [[attach:]] 標記，純文字送出（{} 字 → {} 段）",
                clean_text.chars().count(),
                chunks.len()
            );
            for (idx, chunk) in chunks.into_iter().enumerate() {
                let reply = if idx == 0 { reply_to } else { None };
                self.say_maybe_reply(ctx, channel, chunk, reply).await;
            }
            return;
        }
        eprintln!("[attach] 偵測到 {} 個附件標記：{files:?}", files.len());
        let mut chunks = split_discord_message(&clean_text, 1900);
        let attach_text = chunks.pop().unwrap_or_default();
        let mut reply_used = false;
        for (idx, chunk) in chunks.into_iter().enumerate() {
            let reply = if idx == 0 { reply_to } else { None };
            if idx == 0 {
                reply_used = true;
            }
            self.say_maybe_reply(ctx, channel, chunk, reply).await;
        }
        let attach_reply = if reply_used { None } else { reply_to };
        let mut builder = serenity::builder::CreateMessage::new().content(attach_text.clone());
        if let Some(mid) = attach_reply {
            builder = builder.reference_message(MessageReference::from((channel, mid)));
        }
        let mut attached = 0usize;
        for path in &files {
            match std::fs::metadata(path) {
                Ok(meta) => eprintln!(
                    "[attach] 路徑存在：{path}（{} bytes ≈ {}MB）",
                    meta.len(),
                    meta.len() / 1_048_576
                ),
                Err(err) => eprintln!("[attach] ⚠️ 路徑讀不到：{path}（{err}）"),
            }
            match serenity::builder::CreateAttachment::path(path).await {
                Ok(file) => {
                    eprintln!("[attach] 讀檔成功，準備上傳：{path}");
                    builder = builder.add_file(file);
                    attached += 1;
                }
                Err(err) => {
                    eprintln!("[attach] ❌ CreateAttachment 失敗：{path}：{err}");
                    self.state
                        .record_error_event(format!("Discord 附件讀取失敗 {path}：{err}"));
                }
            }
        }
        eprintln!(
            "[attach] 實際要上傳 {attached}/{} 個檔，送往頻道 {channel}",
            files.len()
        );
        if attached == 0 {
            let listed = files
                .iter()
                .map(|path| format!("・{path}"))
                .collect::<Vec<_>>()
                .join("\n");
            let warned = format!(
                "{attach_text}\n\n⚠️ 佐證檔沒能附上：CliTalkAgent 讀不到這些路徑（檔案可能在別的機器、\
                 或在 Docker 容器內如 `/app/...`，host 端讀不到）。請改用 host 上的絕對路徑。\n{listed}"
            );
            self.state.record_error_event(format!(
                "Discord 附件全部讀不到（{} 個），改送純文字＋警告：{files:?}",
                files.len()
            ));
            for (idx, chunk) in split_discord_message(&warned, 1900).into_iter().enumerate() {
                let reply = if idx == 0 { attach_reply } else { None };
                self.say_maybe_reply(ctx, channel, chunk, reply).await;
            }
            return;
        }
        if let Err(err) = channel.send_message(&ctx.http, builder).await {
            eprintln!("[attach] ❌ send_message 失敗（附件送不出）：{err}");
            self.state
                .record_error_event(format!("Discord 帶附件送出失敗（可能附件過大）：{err}"));
            let sizes: Vec<String> = files
                .iter()
                .map(|path| {
                    let mb = std::fs::metadata(path)
                        .map(|meta| meta.len() / 1_048_576)
                        .unwrap_or(0);
                    format!("・{path}（約 {mb}MB）")
                })
                .collect();
            let fallback = format!(
                "{attach_text}\n\n⚠️ 佐證檔沒能附上 Discord（最可能是超過上傳上限，免費伺服器約 25MB）。\
                 檔案已存在本機：\n{}",
                sizes.join("\n")
            );
            for (idx, chunk) in split_discord_message(&fallback, 1900)
                .into_iter()
                .enumerate()
            {
                let reply = if idx == 0 { attach_reply } else { None };
                self.say_maybe_reply(ctx, channel, chunk, reply).await;
            }
        } else {
            eprintln!("[attach] ✅ 帶 {attached} 個附件送出成功，頻道 {channel}");
        }
    }
}

/// 把文字裡連續空行收斂成最多一個空行，並 trim 頭尾。
fn collapse_blank_lines(text: &str) -> String {
    let mut lines_out: Vec<&str> = Vec::new();
    let mut prev_blank = false;
    for line in text.lines() {
        let line = line.trim_end();
        let blank = line.trim().is_empty();
        if blank && prev_blank {
            continue;
        }
        lines_out.push(if blank { "" } else { line });
        prev_blank = blank;
    }
    lines_out.join("\n").trim().to_string()
}

/// 從回覆抽出 `[[post: 頻道名]] … [[/post]]` 區塊，回傳 (去掉這些區塊後的主文字, [(頻道名, 內容)…])。
fn extract_channel_posts(text: &str) -> (String, Vec<(String, String)>) {
    const OPEN: &str = "[[post:";
    const CLOSE: &str = "[[/post]]";
    let mut posts = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        let Some(name_end) = after.find("]]") else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let channel_name = after[..name_end].trim().to_string();
        let body_start = &after[name_end + 2..];
        match body_start.find(CLOSE) {
            Some(close) => {
                let content = body_start[..close].trim().to_string();
                if !channel_name.is_empty() {
                    posts.push((channel_name, content));
                }
                rest = &body_start[close + CLOSE.len()..];
            }
            None => {
                let content = body_start.trim().to_string();
                if !channel_name.is_empty() {
                    posts.push((channel_name, content));
                }
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    (collapse_blank_lines(&out), posts)
}

/// 下載並存檔一則訊息附帶的所有入站附件。回傳成功項目（可放進協定 payload）與失敗提示
/// （附加到訊息文字）。下載為阻塞操作，在 `spawn_blocking` 內執行。
async fn resolve_discord_attachments(
    state: &Arc<AppState>,
    attachments: &[Attachment],
) -> (Vec<CoalescedAttachment>, Vec<String>) {
    if attachments.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let state = Arc::clone(state);
    let requests: Vec<crate::protocol::InboundAttachmentRequest> = attachments
        .iter()
        .map(|attachment| crate::protocol::InboundAttachmentRequest {
            filename: attachment.filename.clone(),
            declared_size: Some(attachment.size as u64),
        })
        .collect();
    let urls: Vec<String> = attachments.iter().map(|a| a.url.clone()).collect();
    tokio::task::spawn_blocking(move || {
        let results = crate::protocol::process_inbound_attachments(
            &state,
            "discord",
            &requests,
            |index, _request| {
                let url = urls.get(index).cloned().unwrap_or_default();
                crate::protocol::download_url_bytes(&url)
            },
        );
        let mut ok = Vec::new();
        let mut notes = Vec::new();
        for result in results {
            match result.local_path {
                Some(path) => ok.push(CoalescedAttachment {
                    filename: result.filename,
                    local_path: path.display().to_string(),
                }),
                None => {
                    if let Some(note) = result.failure_note {
                        notes.push(note);
                    }
                }
            }
        }
        (ok, notes)
    })
    .await
    .unwrap_or_default()
}

/// 把已下載附件轉成協定 payload 要帶的 `{filename, localPath}` JSON 陣列。
fn discord_attachments_json(attachments: &[CoalescedAttachment]) -> Value {
    json!(
        attachments
            .iter()
            .map(|attachment| json!({
                "filename": attachment.filename,
                "localPath": attachment.local_path,
            }))
            .collect::<Vec<_>>()
    )
}

/// 某頻道這輪回覆的附件放行根目錄（已 canonicalize）。
/// - 頻道是 Discord 使用者的 User 路由（回覆出自平台使用者的助理）→ 該助理的工作目錄
///   （常駐 claude 的 cwd 與 `agents/<id>`）＋設定的工具輸出目錄
///   [`crate::config::RuntimeConfig::attachment_output_dirs`]。
/// - 其餘（管家路由、未路由，回覆出自擁有者的助理）→ `None`，不限。
fn attachment_roots(state: &AppState, channel_id: &str) -> Option<Vec<std::path::PathBuf>> {
    let user_id = match crate::discord_bridge::route_inbound_message(&state.registry, channel_id) {
        crate::discord_bridge::InboundTarget::User(user_id) => user_id,
        _ => return None,
    };
    let agent_id = format!("discord_user_{user_id}");
    let mut roots = Vec::new();
    if let Ok(dir) = crate::factory::evidence::requester_workspace(state, Some(&agent_id), None) {
        roots.push(dir);
    }
    if let Some(data_dir) = state.config.data_dir.as_deref() {
        roots.push(crate::agent_workspace::workspace_dir(data_dir, &agent_id));
    }
    roots.extend(state.config.attachment_output_dirs.iter().cloned());
    Some(
        roots
            .into_iter()
            .filter_map(|root| std::fs::canonicalize(root).ok())
            .collect(),
    )
}

/// 依放行根目錄過濾附件路徑，回 `(要上傳的 canonical 路徑, 被拒的原路徑)`。
/// `roots = None` → 全部照原路徑放行。有根目錄時，路徑 canonicalize 後（符號連結已展開）
/// 必須是一般檔案、且落在某個根目錄底下；上傳用 canonical 路徑，檢查與讀檔指向同一個檔案。
pub(crate) fn filter_attachments(
    files: Vec<String>,
    roots: Option<&[std::path::PathBuf]>,
) -> (Vec<String>, Vec<String>) {
    let Some(roots) = roots else {
        return (files, Vec::new());
    };
    let mut allowed = Vec::new();
    let mut rejected = Vec::new();
    for path in files {
        match std::fs::canonicalize(&path) {
            Ok(canonical)
                if canonical.is_file() && roots.iter().any(|root| canonical.starts_with(root)) =>
            {
                allowed.push(canonical.display().to_string());
            }
            _ => rejected.push(path),
        }
    }
    (allowed, rejected)
}

/// 被拒附件附在訊息尾端的說明。
pub(crate) fn rejected_attachments_note(rejected: &[String]) -> String {
    let listed = rejected
        .iter()
        .map(|path| format!("・{path}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!("⚠️ 以下檔案沒有附上：附件限你助理工作區或系統工具輸出目錄裡現有的檔案。\n{listed}")
}

/// 從回覆文字抽出 `[[attach: 絕對路徑]]` 標記，回傳 (去掉標記後的文字, 路徑清單)。
pub(crate) fn extract_attachments(text: &str) -> (String, Vec<String>) {
    const OPEN: &str = "[[attach:";
    let mut paths = Vec::new();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(OPEN) {
        out.push_str(&rest[..start]);
        let after = &rest[start + OPEN.len()..];
        match after.find("]]") {
            Some(end) => {
                let path = after[..end]
                    .trim()
                    .trim_matches(|c: char| c == '"' || c == '\'' || c == '`')
                    .trim();
                if !path.is_empty() {
                    paths.push(path.to_string());
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    (collapse_blank_lines(&out), paths)
}

/// 把「這則訊息屬於哪個頻道」標成一行前綴。名稱取自路由紀錄（`DiscordRoute.channel_name`），
/// 沒有名稱時退回顯示頻道 id。
fn channel_context_prefix(route: Option<&DiscordRoute>, channel_id: &str) -> String {
    match route
        .and_then(|route| route.channel_name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        Some(name) => format!("[頻道 #{name}]"),
        None => format!("[頻道 id {channel_id}]"),
    }
}

const REPLY_QUOTE_MAX_CHARS: usize = 300;

/// 把「這則在回覆哪一則」組成一行前綴（引用內容壓成單行並截斷，空訊息以占位文字代替）。
fn format_reply_context(author: &str, from_bot: bool, content: &str, attachments: usize) -> String {
    let body = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut quoted: String = body.chars().take(REPLY_QUOTE_MAX_CHARS).collect();
    if body.chars().count() > REPLY_QUOTE_MAX_CHARS {
        quoted.push('…');
    }
    if quoted.is_empty() {
        quoted = if attachments > 0 {
            format!("（{attachments} 個附件，無文字）")
        } else {
            String::from("（空訊息）")
        };
    }
    if from_bot {
        format!("[使用者回覆你先前的訊息：{quoted}]")
    } else {
        format!("[使用者回覆 {author} 的訊息：{quoted}]")
    }
}

/// 從入站訊息解析出被回覆的那一則：優先用事件內的 `referenced_message`，
/// 沒有時才用 `message_reference` 補一次 HTTP 取回；兩邊都拿不到回 `None`。
async fn resolve_reply_context(ctx: &Context, message: &Message) -> Option<String> {
    if let Some(referenced) = message.referenced_message.as_deref() {
        let author = referenced
            .author
            .global_name
            .clone()
            .unwrap_or_else(|| referenced.author.name.clone());
        return Some(format_reply_context(
            &author,
            referenced.author.bot,
            &referenced.content,
            referenced.attachments.len(),
        ));
    }
    let reference = message.message_reference.as_ref()?;
    let message_id = reference.message_id?;
    let channel_id = reference.channel_id;
    let fetched = ctx.http.get_message(channel_id, message_id).await.ok()?;
    let author = fetched
        .author
        .global_name
        .clone()
        .unwrap_or_else(|| fetched.author.name.clone());
    Some(format_reply_context(
        &author,
        fetched.author.bot,
        &fetched.content,
        fetched.attachments.len(),
    ))
}

/// 把回覆引用前綴接在使用者訊息前面（沒有引用就原樣回傳）。
fn prepend_reply_context(reply_context: Option<&String>, text: &str) -> String {
    match reply_context {
        Some(prefix) if text.is_empty() => prefix.clone(),
        Some(prefix) => format!("{prefix}\n{text}"),
        None => text.to_string(),
    }
}

/// 入站訊息的 summary：作者 + 內容前 80 字。
fn inbound_summary(author: &str, text: &str) -> String {
    let snippet: String = text.chars().take(80).collect();
    format!("{author}: {snippet}")
}

/// 出站訊息的 summary：內容前 80 字。
fn outbound_summary(text: &str) -> String {
    text.chars().take(80).collect()
}

const FENCE_MARK: &str = "```";

/// 判斷某一行是否為 code fence 圍籬行（`trim_start` 後以 ``` 開頭）。
/// 是 → 回 `Some(語言)`（``` 之後的資訊字串，去空白；閉合行通常為空字串）。語言截 32 字避免異常長度。
/// 否 → `None`（一般內容行）。
fn fence_lang(line: &str) -> Option<String> {
    line.trim_start()
        .strip_prefix(FENCE_MARK)
        .map(|rest| rest.trim().chars().take(32).collect::<String>())
}

/// 依「進入圍籬狀態 `open`」與「本行是否為圍籬行 `is_fence`」推出「本行之後的圍籬狀態」。
/// 未在框內遇圍籬行 → 開框（記語言）；已在框內遇圍籬行 → 閉框；非圍籬行 → 維持原狀態。
fn toggle_fence(open: &Option<String>, is_fence: &Option<String>) -> Option<String> {
    match (open, is_fence) {
        (None, Some(lang)) => Some(lang.clone()),
        (Some(_), Some(_)) => None,
        (state, None) => state.clone(),
    }
}

/// 某段「開頭就在圍籬內」時，補回的重開行 `` ```lang\n `` 佔用的字元數（供預留額度用）。
fn reopen_reserve(entered: &Option<String>) -> usize {
    match entered {
        Some(lang) => FENCE_MARK.chars().count() + lang.chars().count() + 1,
        None => 0,
    }
}

const CLOSE_RESERVE: usize = 4;

/// 把一段內容包成「自成合法 code block」：開頭在框內就補回 `` ```lang `` 重開、
/// 結尾在框內就補上 ``` 閉合。`entered`＝進入本段時的圍籬狀態，`exit`＝離開本段時的圍籬狀態。
fn finalize_chunk(chunk: &str, entered: &Option<String>, exit: &Option<String>) -> String {
    let mut out = String::new();
    if let Some(lang) = entered {
        out.push_str(FENCE_MARK);
        out.push_str(lang);
        out.push('\n');
    }
    out.push_str(chunk);
    if exit.is_some() {
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(FENCE_MARK);
    }
    out
}

/// 在固定圍籬狀態下，把一段（通常是「單行過長」）純硬切成每段 ≤ `budget`（字元數）的多塊。
/// 優先在最靠近上限的「空白字元」邊界斷開，找不到才硬切；不丟任何字元（只選斷點）。
fn split_run(text: &str, budget: usize) -> Vec<String> {
    let budget = budget.max(1);
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = Vec::new();
    let mut start = 0;
    while n - start > budget {
        let hard_end = start + budget;
        let mut cut = hard_end;
        let mut i = hard_end;
        while i > start + 1 {
            if chars[i - 1].is_whitespace() {
                cut = i;
                break;
            }
            i -= 1;
        }
        out.push(chars[start..cut].iter().collect());
        start = cut;
    }
    if start < n {
        out.push(chars[start..n].iter().collect());
    }
    out
}

/// 把文字切成「段落單元」串列：連續非空行為一段（code fence 區塊視為一段，其內空行不算界），
/// 每段附帶其後的（框外）空行分隔——讓串接能完整還原原文、不吃字。fence 內的空行不觸發分段。
fn paragraph_units(text: &str) -> Vec<String> {
    let mut units = Vec::new();
    let mut buf = String::new();
    let mut open: Option<String> = None;
    let mut pending_break = false;
    for line in text.split_inclusive('\n') {
        let is_fence = fence_lang(line);
        let in_fence = open.is_some();
        let blank = line.trim().is_empty();
        if !in_fence && blank {
            buf.push_str(line);
            pending_break = true;
            continue;
        }
        if pending_break {
            units.push(std::mem::take(&mut buf));
            pending_break = false;
        }
        buf.push_str(line);
        open = toggle_fence(&open, &is_fence);
    }
    if !buf.is_empty() {
        units.push(buf);
    }
    units
}

/// 把長回覆切成每則 ≤ `limit`（以字元計）的多段。段落優先打包，單一段落超過 `limit` 時
/// 退回「行界 → 空白 → 硬切」（見 [`split_unit_by_lines`]）。code fence 感知：跨切點時於段尾補 ``` 閉合、
/// 下段開頭補回 `` ```lang `` 重開。空字串或純空白回空 `Vec`；內容與換行原樣保留。
fn split_discord_message(text: &str, limit: usize) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let limit = limit.max(1);
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();

    for unit in paragraph_units(text) {
        if cur.chars().count() + unit.chars().count() <= limit {
            cur.push_str(&unit);
            continue;
        }
        if !cur.trim().is_empty() {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.clear();
        }
        if unit.chars().count() <= limit {
            cur.push_str(&unit);
        } else {
            out.extend(split_unit_by_lines(&unit, limit));
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// 段落優先切分的「段內」後備：把單一超過 limit 的段落，依「行界 → 空白 → 硬切」拆成 ≤ limit 的多段。
/// 以字元計數；code fence 感知（跨切點補閉合／重開、記住語言，不產生破框）。純空白段不送。
fn split_unit_by_lines(text: &str, limit: usize) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let limit = limit.max(1);
    let mut out: Vec<String> = Vec::new();

    let mut cur = String::new();
    let mut cur_chars = 0usize;
    let mut open: Option<String> = None;
    let mut chunk_start_open: Option<String> = None;

    macro_rules! flush_cur {
        () => {{
            if !cur.is_empty() {
                let drop_blank =
                    chunk_start_open.is_none() && open.is_none() && cur.trim().is_empty();
                if !drop_blank {
                    out.push(finalize_chunk(&cur, &chunk_start_open, &open));
                }
            }
            cur.clear();
            cur_chars = 0;
            chunk_start_open = open.clone();
        }};
    }

    for line in text.split_inclusive('\n') {
        loop {
            let is_fence = fence_lang(line);
            let line_open_after = toggle_fence(&open, &is_fence);
            let line_chars = line.chars().count();
            let reopen = reopen_reserve(&chunk_start_open);
            let close = if line_open_after.is_some() {
                CLOSE_RESERVE
            } else {
                0
            };
            if reopen + cur_chars + line_chars + close <= limit {
                cur.push_str(line);
                cur_chars += line_chars;
                open = line_open_after;
                break;
            }
            if !cur.is_empty() {
                flush_cur!();
                continue;
            }
            let state = open.clone();
            let reserve = reopen_reserve(&state) + if state.is_some() { CLOSE_RESERVE } else { 0 };
            let budget = limit.saturating_sub(reserve);
            let pieces = split_run(line, budget);
            let last = pieces.len().saturating_sub(1);
            for (idx, piece) in pieces.iter().enumerate() {
                if idx == last {
                    cur = piece.clone();
                    cur_chars = piece.chars().count();
                    chunk_start_open = state.clone();
                    open = line_open_after.clone();
                } else {
                    out.push(finalize_chunk(piece, &state, &state));
                }
            }
            break;
        }
    }
    if !cur.is_empty() {
        let drop_blank = chunk_start_open.is_none() && open.is_none() && cur.trim().is_empty();
        if !drop_blank {
            out.push(finalize_chunk(&cur, &chunk_start_open, &open));
        }
    }
    out
}

/// 對一段入站處理結果做出站處理：機械式轉傳（不經 LLM），回傳要送出的文字段落。
pub(crate) fn judge_outbound_reply(inbound_result: &Value) -> Vec<String> {
    discord_reply_texts(inbound_result)
}

const RECONCILE_INTERVAL_SECS: u64 = 30;
static RECONCILE_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);

/// 這一次版面對帳的觸發來源（開機或週期）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LayoutSyncTrigger {
    Boot,
    Periodic,
}

/// 一次版面對帳實際造成的變更。全 0 ＝ 這次什麼都沒動（冪等空轉）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct LayoutSyncChanges {
    pub category_created: bool,
    pub butler_channel_created: bool,
    pub user_channels_touched: u32,
    pub user_channels_built: u32,
}

impl LayoutSyncChanges {
    /// 這次對帳有沒有真的動到東西。
    pub(crate) fn any(&self) -> bool {
        self.category_created
            || self.butler_channel_created
            || self.user_channels_touched > 0
            || self.user_channels_built > 0
    }
}

/// 版面對帳收工要記的事件摘要；無變更的週期對帳回 `None`（不留痕）。
pub(crate) fn layout_sync_summary(
    changes: LayoutSyncChanges,
    trigger: LayoutSyncTrigger,
    category_id: u64,
    butler_channel_id: u64,
) -> Option<String> {
    if trigger == LayoutSyncTrigger::Periodic && !changes.any() {
        return None;
    }
    Some(format!(
        "Discord sync completed: category={category_id} butlerChannel={butler_channel_id} \
         categoryCreated={} butlerChannelCreated={} userChannelsTouched={} userChannelsBuilt={}",
        changes.category_created,
        changes.butler_channel_created,
        changes.user_channels_touched,
        changes.user_channels_built,
    ))
}

impl Handler {
    /// 頻道與 DM 共用的進度心跳：`worker` 執行期間，每 [`DISCORD_PROGRESS_HEARTBEAT_SECS`] 秒把
    /// `ack_message` 原地編輯成「思考中（已 Xs）」或「工具步驟（已 Xs）」；worker 完成即回傳其結果。
    /// - `status_agent_id`：讀目前工具步驟的 agent；`None` 或讀不到 → 只顯示思考中與秒數。
    /// - edit / telemetry 失敗皆忽略，不影響回合。
    async fn drive_progress_heartbeat(
        &self,
        ctx: &Context,
        reply_channel: ChannelId,
        ack_message: Option<&Message>,
        status_agent_id: Option<String>,
        mut worker: tokio::task::JoinHandle<serde_json::Value>,
        started: std::time::Instant,
    ) -> Result<serde_json::Value, tokio::task::JoinError> {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
            DISCORD_PROGRESS_HEARTBEAT_SECS,
        ));
        ticker.tick().await;
        let mut tick_n: u64 = 0;
        let mut last_step: Option<String> = None;
        loop {
            tokio::select! {
                outcome = &mut worker => break outcome,
                _ = ticker.tick() => {
                    tick_n += 1;
                    let secs = started.elapsed().as_secs();
                    let step = status_agent_id
                        .as_ref()
                        .and_then(|agent_id| self.state.turn_status(agent_id))
                        .filter(|step| !step.trim().is_empty());
                    let line = match step {
                        Some(step) => {
                            if last_step.as_deref() != Some(step.as_str()) {
                                self.state.discord_telemetry().record(
                                    DiscordEvent::new(
                                        DiscordEventKind::OutgoingMessage,
                                        outbound_summary(&step),
                                    )
                                    .with_channel(reply_channel.get().to_string()),
                                );
                                last_step = Some(step.clone());
                            }
                            format!("🔧 {step}（已 {secs}s）")
                        }
                        None => {
                            last_step = None;
                            let dots = ".".repeat((tick_n % 3 + 1) as usize);
                            format!("🤔 思考中{dots}（已 {secs}s）")
                        }
                    };
                    if let Some(ack) = ack_message {
                        let _ = reply_channel
                            .edit_message(
                                &ctx.http,
                                ack.id,
                                serenity::builder::EditMessage::new().content(line),
                            )
                            .await;
                    }
                }
            }
        }
    }

    /// 處理一則私訊（DM）。先過配對授權閘門：
    /// - 未授權者：產生一次性配對碼回給他，並通知擁有者用 `approve_discord_pairing` 核可。
    /// - 已授權者：跑一般 agent 回合，回覆直接送回這個 DM 頻道。
    async fn handle_dm(&self, ctx: Context, message: Message) {
        let text = message.content.trim().to_string();
        if text.is_empty() && message.attachments.is_empty() {
            return;
        }
        let author_id = message.author.id.get().to_string();
        let author_name = message
            .author
            .global_name
            .clone()
            .unwrap_or_else(|| message.author.name.clone());
        let channel = message.channel_id;
        let store = crate::discord_pairing::PairingStore::new(self.state.config.data_dir.clone());

        self.state.discord_telemetry().record(
            DiscordEvent::new(
                DiscordEventKind::IncomingMessage,
                inbound_summary(&format!("DM {author_name}"), &text),
            )
            .with_channel(channel.get().to_string())
            .with_message(message.id.get().to_string()),
        );

        if let Some(arg) = crate::link_code::parse_link_command(&text) {
            let now = dm_now_ms();
            let identity_key = format!("discord:{author_id}");
            let link_state = std::sync::Arc::clone(&self.state);
            let outcome = tokio::task::spawn_blocking(move || {
                crate::link_code::process_link_command(
                    &link_state,
                    &identity_key,
                    arg.as_deref(),
                    now,
                )
            })
            .await
            .unwrap_or(crate::link_code::LinkOutcome::NoDb);
            let reply = match outcome {
                crate::link_code::LinkOutcome::NoDb => {
                    String::from("⚠️ 目前無法綁定（記憶系統未啟用），請稍後再試。")
                }
                crate::link_code::LinkOutcome::Issued { code } => format!(
                    "🔗 綁定碼：**{code}**\n\n到你想併入這個帳號的**另一個平台**私訊我，輸入：`%link {code}`\n（避開 `/` 斜線命令；5 分鐘內有效。）"
                ),
                crate::link_code::LinkOutcome::Redeemed { .. } => String::from(
                    "✅ 已綁定！這個 Discord 帳號已併入你的跨平台身分，記憶與對話會共用。\n（若還沒有私訊我的權限，仍需擁有者核可才能對我下指令。）",
                ),
                crate::link_code::LinkOutcome::InvalidCode => {
                    String::from("❌ 綁定碼無效或已過期。請在原本平台用 /link 重新產生一組。")
                }
                crate::link_code::LinkOutcome::SameIdentity => String::from(
                    "ℹ️ 這組碼是你在這個平台產生的，請到**另一個平台**輸入它才能合併。",
                ),
            };
            let _ = channel.say(&ctx.http, reply).await;
            return;
        }

        if !store.is_approved(&author_id) {
            let now = dm_now_ms();
            match store.request_code(&author_id, &author_name, now) {
                Ok(crate::discord_pairing::RequestOutcome::Issued { code }) => {
                    let reply = format!(
                        "👋 你目前沒有私訊我的權限。請把下面這組配對碼交給 CliTalkAgent 擁有者核可：\n\n**{code}**\n\n（1 小時內有效；擁有者核可後你就能直接私訊我。）"
                    );
                    let _ = channel.say(&ctx.http, reply).await;
                    self.state.record_error_event(format!(
                        "Discord DM 配對請求：{author_name}（{author_id}）配對碼 {code}；用 approve_discord_pairing 核可。"
                    ));
                }
                Ok(crate::discord_pairing::RequestOutcome::RateLimited { retry_after_secs }) => {
                    let mins = retry_after_secs / 60 + 1;
                    let _ = channel
                        .say(
                            &ctx.http,
                            format!("⏳ 你剛剛已經要過配對碼了，請約 {mins} 分鐘後再試。"),
                        )
                        .await;
                }
                Ok(crate::discord_pairing::RequestOutcome::QueueFull) => {
                    let _ = channel
                        .say(&ctx.http, "目前等待核可的配對請求過多，請稍後再試。")
                        .await;
                }
                Ok(crate::discord_pairing::RequestOutcome::AlreadyApproved) => {}
                Err(err) => {
                    self.state
                        .record_error_event(format!("Discord DM 配對處理失敗：{err}"));
                }
            }
            return;
        }

        if !self.reply_to_discord {
            return;
        }
        let (dm_attachments, dm_attachment_notes) =
            resolve_discord_attachments(&self.state, &message.attachments).await;
        let dm_reply_context = resolve_reply_context(&ctx, &message).await;
        let mut dm_text = prepend_reply_context(dm_reply_context.as_ref(), &text);
        for note in &dm_attachment_notes {
            if !dm_text.is_empty() {
                dm_text.push('\n');
            }
            dm_text.push_str(note);
        }
        let ack = channel.say(&ctx.http, DISCORD_INBOUND_ACK_TEXT).await.ok();
        let payload = json!({
            "kind": "discord.inbound",
            "payload": {
                "channelId": channel.get().to_string(),
                "author": author_name,
                "userId": author_id,
                "text": dm_text,
                "autoReply": true,
                "attachments": discord_attachments_json(&dm_attachments),
            }
        })
        .to_string();
        let status_agent_id = Some(format!("discord_user_{author_id}"));
        let state = Arc::clone(&self.state);
        let worker = tokio::task::spawn_blocking(move || execute_protocol_text(state, &payload));
        let started = std::time::Instant::now();
        let result = match self
            .drive_progress_heartbeat(
                &ctx,
                channel,
                ack.as_ref(),
                status_agent_id,
                worker,
                started,
            )
            .await
        {
            Ok(result) => result,
            Err(err) => {
                let _ = channel
                    .say(&ctx.http, format!("處理私訊時發生錯誤：{err}"))
                    .await;
                return;
            }
        };
        if let Some(ack) = ack {
            let _ = channel.delete_message(&ctx.http, ack.id).await;
        }
        for reply in discord_reply_texts(&result) {
            self.state.discord_telemetry().record(
                DiscordEvent::new(DiscordEventKind::OutgoingMessage, outbound_summary(&reply))
                    .with_channel(channel.get().to_string()),
            );
            for chunk in split_discord_message(&reply, 1900) {
                let _ = channel.say(&ctx.http, chunk).await;
            }
        }
    }

    /// 啟動一個背景 tokio 任務，每隔 [`RECONCILE_INTERVAL_SECS`] 秒對帳一次；全域旗標確保只有一個迴圈。
    fn spawn_periodic_reconcile(&self, ctx: Context) {
        if RECONCILE_LOOP_RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let state = Arc::clone(&self.state);
        let guild_id = self.guild_id.clone();
        let bot_id = Arc::clone(&self.bot_id);
        let category_id = Arc::clone(&self.category_id);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(RECONCILE_INTERVAL_SECS)).await;
                let handler = Handler {
                    state: Arc::clone(&state),
                    guild_id: guild_id.clone(),
                    reply_to_discord: false,
                    bot_id: Arc::clone(&bot_id),
                    category_id: Arc::clone(&category_id),
                    coalescer: Arc::new(crate::msg_coalesce::MsgCoalescer::default()),
                };
                if let Err(err) = handler
                    .sync_discord_layout(&ctx, LayoutSyncTrigger::Periodic)
                    .await
                {
                    state.record_error_event(format!("Discord 週期對帳失敗：{err}"));
                }
            }
        });
    }

    async fn sync_discord_layout(
        &self,
        ctx: &Context,
        trigger: LayoutSyncTrigger,
    ) -> serenity::Result<()> {
        let Ok(guild_id) = self.guild_id.parse::<u64>() else {
            self.state
                .record_error_event(format!("Discord guild id is invalid: {}", self.guild_id));
            return Ok(());
        };
        let mut changes = LayoutSyncChanges::default();
        let guild_id = GuildId::new(guild_id);
        let mut channels = guild_id.channels(&ctx.http).await?;
        changes.category_created =
            find_channel(&channels, &names().category, ChannelType::Category, None).is_none();
        let category = ensure_discord_category(&ctx, guild_id, &mut channels).await?;
        self.restrict_category_to_manage_role(&ctx, guild_id, category.id)
            .await;
        if let Ok(mut guard) = self.category_id.lock() {
            *guard = Some(category.id);
        }
        let butler = default_butler(&self.state);
        let butler_channel_name = butler_channel_name(butler.as_ref());
        changes.butler_channel_created = find_channel(
            &channels,
            &butler_channel_name,
            ChannelType::Text,
            Some(category.id),
        )
        .is_none();
        let butler_channel = ensure_discord_text_channel(
            &ctx.http,
            guild_id,
            &mut channels,
            category.id,
            &butler_channel_name,
        )
        .await?;
        self.state
            .registry
            .upsert_discord_route(UpsertDiscordRoute {
                channel_id: channel_id_string(butler_channel.id),
                kind: DiscordRouteKind::Butler,
                butler_id: butler.as_ref().map(|butler| butler.id.clone()),
                user_id: None,
                channel_name: Some(butler_channel_name.clone()),
            });
        self.state
            .registry
            .update_discord_settings(UpdateDiscordSettings {
                token_set: Some(true),
                guild_id: Some(self.guild_id.clone()),
                channel_id: Some(channel_id_string(butler_channel.id)),
            });

        changes.user_channels_touched = self
            .reconcile_user_channels(&ctx, guild_id, &mut channels)
            .await;

        changes.user_channels_built = self.backfill_missing_user_channels(&ctx, guild_id).await;

        if let Some(summary) =
            layout_sync_summary(changes, trigger, category.id.get(), butler_channel.id.get())
        {
            self.state.record_system_event(summary.clone());
            self.state.discord_telemetry().record(DiscordEvent::new(
                DiscordEventKind::ChannelReconciled,
                summary,
            ));
        }
        Ok(())
    }

    /// 把每個 Discord 使用者（kind=User 路由）的頻道歸位到以他命名的分類底下；單筆失敗即跳過。
    /// 回傳實際動到的筆數（搬家數加分類改名數）。
    async fn reconcile_user_channels(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        channels: &mut HashMap<ChannelId, GuildChannel>,
    ) -> u32 {
        let mut moved = 0u32;
        let mut renamed = 0u32;
        for route in self.state.registry.list_discord_routes() {
            if route.kind != DiscordRouteKind::User {
                continue;
            }
            let Some(user_id) = route.user_id.as_deref() else {
                continue;
            };
            let Ok(channel_raw) = route.channel_id.parse::<u64>() else {
                continue;
            };
            let channel = ChannelId::new(channel_raw);
            let Ok((category_id, did_rename)) = self
                .ensure_user_category(ctx, guild_id, channels, user_id)
                .await
            else {
                continue;
            };
            if did_rename {
                renamed += 1;
            }
            let needs_move = channels
                .get(&channel)
                .map(|existing| existing.parent_id != Some(category_id))
                .unwrap_or(false);
            if needs_move
                && channel
                    .edit(
                        &ctx.http,
                        serenity::builder::EditChannel::new().category(Some(category_id)),
                    )
                    .await
                    .is_ok()
            {
                moved += 1;
                if let Some(existing) = channels.get_mut(&channel) {
                    existing.parent_id = Some(category_id);
                }
            }
            self.ensure_user_general_channel(ctx, guild_id, channels, category_id, user_id)
                .await;
            self.restrict_category_to_user(ctx, guild_id, category_id, user_id)
                .await;
        }
        if moved > 0 {
            self.state
                .record_system_event(format!("Discord 使用者頻道歸位到專屬分類：搬了 {moved} 個"));
        }
        moved + renamed
    }

    /// 掃全體 guild 成員，替還沒有 `kind==User` 專屬頻道路由的非 bot 成員補建頻道
    /// （指派身分組、建頻道、歡迎一次）。單一成員失敗只記 error 並繼續。
    /// 回傳實際補建的頻道數。
    async fn backfill_missing_user_channels(&self, ctx: &Context, guild_id: GuildId) -> u32 {
        let have_channel = users_with_channel_routes(&self.state.registry.list_discord_routes());

        const PAGE_SIZE: u64 = 1000;
        const MAX_PAGES: usize = 50;
        let mut after: Option<UserId> = None;
        let mut built = 0u32;
        let mut scanned = 0usize;

        for page in 0..MAX_PAGES {
            let members = match guild_id.members(&ctx.http, Some(PAGE_SIZE), after).await {
                Ok(members) => members,
                Err(err) => {
                    self.state.record_error_event(format!(
                        "Discord 補建對帳抓成員清單失敗（第 {} 頁）：{err}",
                        page + 1
                    ));
                    break;
                }
            };
            if members.is_empty() {
                break;
            }
            let fetched = members.len();
            after = members.last().map(|member| member.user.id);

            for member in members {
                scanned += 1;
                if member.user.bot {
                    continue;
                }
                let user_id = member.user.id.get().to_string();
                if have_channel.contains(&user_id) {
                    continue;
                }
                let username = member.user.name.clone();
                self.assign_member_role(ctx, &member, &names().member_role)
                    .await;
                match self.ensure_user_channel(ctx, &user_id, &username).await {
                    Ok(channel_id) => {
                        built += 1;
                        self.state.record_system_event(format!(
                            "Discord 補建漏接成員專屬頻道：{username}（{user_id}）→ {channel_id}"
                        ));
                        if let Ok(raw) = channel_id.parse::<u64>() {
                            let welcome = format!(
                                "👋 歡迎 <@{user_id}>！這是你的專屬區，有任何需求在這裡直接跟我說就好。"
                            );
                            let _ = ChannelId::new(raw).say(&ctx.http, welcome).await;
                        }
                        tokio::time::sleep(Duration::from_millis(300)).await;
                    }
                    Err(err) => {
                        self.state.record_error_event(format!(
                            "Discord 補建成員 {username}（{user_id}）專屬頻道失敗：{err}"
                        ));
                    }
                }
            }

            if (fetched as u64) < PAGE_SIZE {
                break;
            }
            if page + 1 == MAX_PAGES {
                self.state.record_error_event(format!(
                    "Discord 補建對帳達分頁上限（已掃 {scanned} 位成員）：可能未掃完全體成員，請確認伺服器規模"
                ));
            }
        }

        if built > 0 {
            self.state.record_system_event(format!(
                "Discord 補建對帳完成：掃 {scanned} 位成員、補建 {built} 個漏接專屬頻道"
            ));
        }
        built
    }

    /// 確保使用者專屬分類存在、且以暱稱命名；已有分類但名稱不符時就地改名。
    /// 回傳 `(分類 ChannelId, 這次有沒有真的改名)`。
    async fn ensure_user_category(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        channels: &mut HashMap<ChannelId, GuildChannel>,
        user_id: &str,
    ) -> serenity::Result<(ChannelId, bool)> {
        let display = resolve_user_display_name(ctx, guild_id, user_id).await;
        let category_name = user_category_name(&display, user_id);

        let existing_cat: Option<ChannelId> = self
            .state
            .registry
            .find_user_discord_route(user_id)
            .and_then(|route| route.channel_id.parse::<u64>().ok())
            .map(ChannelId::new)
            .and_then(|chan| channels.get(&chan).and_then(|channel| channel.parent_id));

        if let Some(cat_id) = existing_cat {
            let needs_rename = channels
                .get(&cat_id)
                .map(|channel| channel.name != category_name)
                .unwrap_or(false);
            let mut renamed = false;
            if needs_rename
                && cat_id
                    .edit(
                        &ctx.http,
                        serenity::builder::EditChannel::new().name(&category_name),
                    )
                    .await
                    .is_ok()
            {
                renamed = true;
                if let Some(channel) = channels.get_mut(&cat_id) {
                    channel.name = category_name.clone();
                }
                self.state.record_system_event(format!(
                    "把 Discord 使用者 {user_id} 的專屬分類改名為「{category_name}」（暱稱遷移）"
                ));
            }
            return Ok((cat_id, renamed));
        }

        let created = find_channel(channels, &category_name, ChannelType::Category, None).is_none();
        let category = ensure_named_category(&ctx.http, guild_id, channels, &category_name).await?;
        Ok((category.id, created))
    }

    /// 依名稱找伺服器身分組並指派給該成員（已有就跳過）。找不到身分組或權限不足時記事件並略過。
    async fn assign_member_role(&self, ctx: &Context, member: &Member, role_name: &str) {
        let Ok(guild_raw) = self.guild_id.parse::<u64>() else {
            return;
        };
        let guild_id = GuildId::new(guild_raw);
        let Ok(roles) = guild_id.roles(&ctx.http).await else {
            return;
        };
        let Some(role) = roles.values().find(|role| role.name == role_name) else {
            self.state.record_system_event(format!(
                "找不到「{role_name}」身分組，跳過指派給 {}（{}）",
                member.user.name,
                member.user.id.get()
            ));
            return;
        };
        if member.roles.contains(&role.id) {
            return;
        }
        match member.add_role(&ctx.http, role.id).await {
            Ok(()) => {
                self.state.record_system_event(format!(
                    "已指派「{role_name}」身分組給新成員 {}（{}）",
                    member.user.name,
                    member.user.id.get()
                ));
            }
            Err(err) => {
                self.state.record_error_event(format!(
                    "指派「{role_name}」身分組給 {} 失敗：{err}",
                    member.user.id.get()
                ));
            }
        }
    }

    /// 確保某 Discord 使用者有一個專屬文字頻道，回傳其 channel id；已有 `kind == User` 路由則沿用，
    /// 否則在使用者分類下建立 `dm-<sanitized-username>` 頻道並登記 User 路由。
    async fn ensure_user_channel(
        &self,
        ctx: &Context,
        user_id: &str,
        username: &str,
    ) -> serenity::Result<String> {
        let Ok(guild_raw) = self.guild_id.parse::<u64>() else {
            return Err(serenity::Error::Other("invalid guild id"));
        };
        let guild_id = GuildId::new(guild_raw);
        let mut channels = guild_id.channels(&ctx.http).await?;

        let (category_id, _renamed) = self
            .ensure_user_category(ctx, guild_id, &mut channels, user_id)
            .await?;

        self.ensure_user_general_channel(ctx, guild_id, &mut channels, category_id, user_id)
            .await;
        self.restrict_category_to_user(ctx, guild_id, category_id, user_id)
            .await;

        if let Some(route) = self.state.registry.find_user_discord_route(user_id) {
            if let Ok(existing_raw) = route.channel_id.parse::<u64>() {
                let existing = ChannelId::new(existing_raw);
                let needs_move = channels
                    .get(&existing)
                    .map(|channel| channel.parent_id != Some(category_id))
                    .unwrap_or(false);
                if needs_move {
                    let _ = existing
                        .edit(
                            &ctx.http,
                            serenity::builder::EditChannel::new().category(Some(category_id)),
                        )
                        .await;
                    self.state.record_system_event(format!(
                        "把 Discord 使用者 {user_id} 的頻道搬進其專屬分類"
                    ));
                }
            }
            return Ok(route.channel_id);
        }

        let name = user_channel_name(username, user_id);
        let channel =
            ensure_discord_text_channel(&ctx.http, guild_id, &mut channels, category_id, &name)
                .await?;
        let channel_id = channel_id_string(channel.id);
        self.state
            .registry
            .upsert_discord_route(UpsertDiscordRoute {
                channel_id: channel_id.clone(),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(user_id.to_string()),
                channel_name: Some(name.clone()),
            });
        self.state.record_system_event(format!(
            "為 Discord 使用者 {user_id} 在專屬分類底下建立頻道 {name}"
        ));
        Ok(channel_id)
    }

    /// 確保使用者分類底下有「一般」頻道，並登記它的 User 路由；頻道已存在就沿用。
    async fn ensure_user_general_channel(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        channels: &mut HashMap<ChannelId, GuildChannel>,
        category_id: ChannelId,
        user_id: &str,
    ) {
        let intake_name = &names().intake_channel;
        if let Ok(channel) =
            ensure_discord_text_channel(&ctx.http, guild_id, channels, category_id, intake_name)
                .await
        {
            let channel_id = channel_id_string(channel.id);
            self.state
                .registry
                .upsert_discord_route(UpsertDiscordRoute {
                    channel_id: channel_id.clone(),
                    kind: DiscordRouteKind::User,
                    butler_id: None,
                    user_id: Some(user_id.to_string()),
                    channel_name: Some(intake_name.clone()),
                });
            self.state.registry.mark_discord_route_intake(&channel_id);
        }
    }

    /// 把單一頻道限制成只有管理身分組（`discordNames.manageRole`）與 bot 可檢視/發言：
    /// deny @everyone VIEW、allow 管理身分組 VIEW+SEND、allow bot VIEW+SEND。分類或文字頻道都適用。
    async fn apply_view_restriction(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        channel_id: ChannelId,
        manage_role: serenity::all::RoleId,
    ) {
        let everyone = serenity::all::RoleId::new(guild_id.get());
        let _ = channel_id
            .create_permission(
                &ctx.http,
                serenity::all::PermissionOverwrite {
                    allow: serenity::all::Permissions::empty(),
                    deny: serenity::all::Permissions::VIEW_CHANNEL,
                    kind: serenity::all::PermissionOverwriteType::Role(everyone),
                },
            )
            .await;
        let _ = channel_id
            .create_permission(
                &ctx.http,
                serenity::all::PermissionOverwrite {
                    allow: serenity::all::Permissions::VIEW_CHANNEL
                        | serenity::all::Permissions::SEND_MESSAGES,
                    deny: serenity::all::Permissions::empty(),
                    kind: serenity::all::PermissionOverwriteType::Role(manage_role),
                },
            )
            .await;
        if let Some(bot_id) = self.bot_id.get().copied() {
            let _ = channel_id
                .create_permission(
                    &ctx.http,
                    serenity::all::PermissionOverwrite {
                        allow: serenity::all::Permissions::VIEW_CHANNEL
                            | serenity::all::Permissions::SEND_MESSAGES,
                        deny: serenity::all::Permissions::empty(),
                        kind: serenity::all::PermissionOverwriteType::Member(bot_id),
                    },
                )
                .await;
        }
    }

    /// 把分類與其底下所有頻道限制成只有管理身分組與 bot 可檢視/發言（逐一頻道套用）。
    /// 找不到管理身分組時不套用；任何一步失敗皆略過。
    async fn restrict_category_to_manage_role(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        category_id: ChannelId,
    ) {
        let Ok(roles) = guild_id.roles(&ctx.http).await else {
            return;
        };
        let manage_role = &names().manage_role;
        let Some(role) = roles.values().find(|role| &role.name == manage_role) else {
            self.state.record_system_event(format!(
                "找不到「{manage_role}」身分組，跳過限制專案分類（避免鎖死所有人）"
            ));
            return;
        };
        self.apply_view_restriction(ctx, guild_id, category_id, role.id)
            .await;
        if let Ok(channels) = guild_id.channels(&ctx.http).await {
            for ch in channels.values() {
                if ch.parent_id == Some(category_id) {
                    self.apply_view_restriction(ctx, guild_id, ch.id, role.id)
                        .await;
                }
            }
        }
    }

    /// 把使用者分類設成只有該使用者可檢視：對 @everyone 拒絕 VIEW_CHANNEL、對該使用者允許。
    /// 任何一步失敗皆略過。
    async fn restrict_category_to_user(
        &self,
        ctx: &Context,
        guild_id: GuildId,
        category_id: ChannelId,
        user_id: &str,
    ) {
        let Ok(uid) = user_id.parse::<u64>() else {
            return;
        };
        let everyone = serenity::all::RoleId::new(guild_id.get());
        let _ = category_id
            .create_permission(
                &ctx.http,
                serenity::all::PermissionOverwrite {
                    allow: serenity::all::Permissions::empty(),
                    deny: serenity::all::Permissions::VIEW_CHANNEL,
                    kind: serenity::all::PermissionOverwriteType::Role(everyone),
                },
            )
            .await;
        let _ = category_id
            .create_permission(
                &ctx.http,
                serenity::all::PermissionOverwrite {
                    allow: serenity::all::Permissions::VIEW_CHANNEL,
                    deny: serenity::all::Permissions::empty(),
                    kind: serenity::all::PermissionOverwriteType::Member(
                        serenity::all::UserId::new(uid),
                    ),
                },
            )
            .await;
    }

    /// 確保 `in_channel` 所屬分類底下有以 skill 命名的頻道，回傳其 ChannelId；任何一步失敗回 None。
    ///
    /// `post_owner` 有值時，目標分類必須是該使用者的私人分類（[`is_private_category_of`]），否則回 None。
    async fn ensure_skill_channel(
        &self,
        ctx: &Context,
        in_channel: ChannelId,
        skill: &str,
        user_id: &str,
        post_owner: Option<&str>,
    ) -> Option<ChannelId> {
        let Ok(guild_raw) = self.guild_id.parse::<u64>() else {
            return None;
        };
        let guild_id = GuildId::new(guild_raw);
        let parent = in_channel
            .to_channel(&ctx.http)
            .await
            .ok()?
            .guild()?
            .parent_id?;
        let mut channels = guild_id.channels(&ctx.http).await.ok()?;
        if let Some(owner) = post_owner {
            let parents: Vec<(String, Option<String>)> = channels
                .values()
                .map(|channel| {
                    (
                        channel_id_string(channel.id),
                        channel.parent_id.map(channel_id_string),
                    )
                })
                .collect();
            if !is_private_category_of(&self.state, owner, &channel_id_string(parent), &parents) {
                self.state.record_system_event(format!(
                    "[[post: {skill}]] 的目標分類不是使用者 {owner} 的私人分類，改貼回原頻道"
                ));
                return None;
            }
        }
        let channel =
            ensure_discord_text_channel(&ctx.http, guild_id, &mut channels, parent, skill)
                .await
                .ok()?;
        if skill_channel_is_user_conversation(&self.state, channel.id) {
            return Some(channel.id);
        }
        if let Ok(uid) = user_id.parse::<u64>() {
            let _ = channel
                .id
                .create_permission(
                    &ctx.http,
                    serenity::all::PermissionOverwrite {
                        allow: serenity::all::Permissions::VIEW_CHANNEL,
                        deny: serenity::all::Permissions::SEND_MESSAGES,
                        kind: serenity::all::PermissionOverwriteType::Member(
                            serenity::all::UserId::new(uid),
                        ),
                    },
                )
                .await;
        }
        Some(channel.id)
    }

    async fn routed_channel_id(&self, ctx: &Context, channel_id: ChannelId) -> String {
        let direct = channel_id_string(channel_id);
        if self.state.registry.find_discord_route(&direct).is_some() {
            return direct;
        }
        let Ok(channel) = channel_id.to_channel(&ctx.http).await else {
            return direct;
        };
        let Some(channel) = channel.guild() else {
            return direct;
        };
        if !matches!(
            channel.kind,
            ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
        ) {
            return direct;
        }
        let Some(parent_id) = channel.parent_id.map(channel_id_string) else {
            return direct;
        };
        if self.state.registry.find_discord_route(&parent_id).is_some() {
            parent_id
        } else {
            direct
        }
    }
}

async fn ensure_discord_category(
    ctx: &Context,
    guild_id: GuildId,
    channels: &mut HashMap<ChannelId, GuildChannel>,
) -> serenity::Result<GuildChannel> {
    ensure_named_category(&ctx.http, guild_id, channels, &names().category).await
}

/// 確保某名稱的分類存在（沒有就建）。
async fn ensure_named_category(
    http: &serenity::http::Http,
    guild_id: GuildId,
    channels: &mut HashMap<ChannelId, GuildChannel>,
    name: &str,
) -> serenity::Result<GuildChannel> {
    if let Some(channel) = find_channel(channels, name, ChannelType::Category, None) {
        return Ok(channel);
    }
    let channel = guild_id
        .create_channel(http, CreateChannel::new(name).kind(ChannelType::Category))
        .await?;
    channels.insert(channel.id, channel.clone());
    Ok(channel)
}

/// 使用者專屬分類名：以 Discord 使用者名稱命名；空則退回 `user-<id>`。
fn user_category_name(username: &str, user_id: &str) -> String {
    let name = username.trim();
    if name.is_empty() {
        format!("user-{user_id}")
    } else {
        name.to_string()
    }
}

/// 解析使用者顯示名，優先序：guild 暱稱(nick) → 帳號顯示名(global_name) → 使用者名稱(username) → user_id。
async fn resolve_user_display_name(ctx: &Context, guild_id: GuildId, user_id: &str) -> String {
    let Ok(uid) = user_id.parse::<u64>() else {
        return user_id.to_string();
    };
    let uid = UserId::new(uid);
    if let Ok(member) = guild_id.member(&ctx.http, uid).await {
        if let Some(nick) = member.nick.clone().filter(|n| !n.trim().is_empty()) {
            return nick;
        }
        if let Some(global) = member
            .user
            .global_name
            .clone()
            .filter(|n| !n.trim().is_empty())
        {
            return global;
        }
        if !member.user.name.trim().is_empty() {
            return member.user.name;
        }
    }
    if let Ok(user) = uid.to_user(&ctx.http).await {
        if let Some(global) = user.global_name.clone().filter(|n| !n.trim().is_empty()) {
            return global;
        }
        if !user.name.trim().is_empty() {
            return user.name;
        }
    }
    user_id.to_string()
}

async fn ensure_discord_text_channel(
    http: &serenity::http::Http,
    guild_id: GuildId,
    channels: &mut HashMap<ChannelId, GuildChannel>,
    category_id: ChannelId,
    name: &str,
) -> serenity::Result<GuildChannel> {
    if let Some(channel) = find_channel(channels, name, ChannelType::Text, Some(category_id)) {
        return Ok(channel);
    }
    let channel = guild_id
        .create_channel(
            http,
            CreateChannel::new(name)
                .kind(ChannelType::Text)
                .category(category_id),
        )
        .await?;
    channels.insert(channel.id, channel.clone());
    Ok(channel)
}

/// `category` 是不是 `user_id` 的私人分類：該使用者的對話路由位於此分類，
/// 且分類底下每個有路由的頻道都是該使用者的 User 路由（沒有路由的頻道不影響判斷）。
/// `parents`：伺服器上每個頻道的 `(channel_id, parent_id)`。
fn is_private_category_of(
    state: &AppState,
    user_id: &str,
    category: &str,
    parents: &[(String, Option<String>)],
) -> bool {
    let parent_of = |channel_id: &str| {
        parents
            .iter()
            .find(|(id, _)| id == channel_id)
            .and_then(|(_, parent)| parent.as_deref())
    };
    let Some(anchor) = state.registry.find_user_discord_route(user_id) else {
        return false;
    };
    if parent_of(&anchor.channel_id) != Some(category) {
        return false;
    }
    parents
        .iter()
        .filter(|(_, parent)| parent.as_deref() == Some(category))
        .all(
            |(channel_id, _)| match state.registry.find_discord_route(channel_id) {
                None => true,
                Some(route) => {
                    route.kind == DiscordRouteKind::User
                        && route.user_id.as_deref() == Some(user_id)
                }
            },
        )
}

/// `[[post]]` 的目標頻道是不是使用者對話頻道（登記成 `DiscordRouteKind::User` 路由）。
fn skill_channel_is_user_conversation(state: &AppState, channel_id: ChannelId) -> bool {
    state
        .registry
        .find_discord_route(&channel_id_string(channel_id))
        .is_some_and(|route| route.kind == DiscordRouteKind::User)
}

fn find_channel(
    channels: &HashMap<ChannelId, GuildChannel>,
    name: &str,
    kind: ChannelType,
    parent_id: Option<ChannelId>,
) -> Option<GuildChannel> {
    channels
        .values()
        .find(|channel| {
            channel.kind == kind
                && channel_name_matches(&channel.name, name)
                && parent_id.map_or(true, |parent_id| channel.parent_id == Some(parent_id))
        })
        .cloned()
}

fn channel_name_matches(left: &str, right: &str) -> bool {
    left == right || left.eq_ignore_ascii_case(right)
}

fn default_butler(state: &AppState) -> Option<Butler> {
    state
        .registry
        .list_butlers()
        .into_iter()
        .find(|butler| butler.id == "butler_dd")
        .or_else(|| state.registry.list_butlers().into_iter().next())
}

fn butler_channel_name(butler: Option<&Butler>) -> String {
    butler
        .map(|butler| discord_channel_name(&butler.nick))
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| names().butler_channel.clone())
}

fn discord_channel_name(input: &str) -> String {
    let mut out = String::new();
    let mut previous_dash = false;
    for ch in input.trim().chars() {
        let next = if ch.is_ascii_alphanumeric() {
            Some(ch.to_ascii_lowercase())
        } else if ch.is_alphanumeric() {
            Some(ch)
        } else if ch == '-' || ch == '_' || ch.is_whitespace() {
            Some('-')
        } else {
            Some('-')
        };
        let Some(ch) = next else {
            continue;
        };
        if ch == '-' {
            if previous_dash {
                continue;
            }
            previous_dash = true;
        } else {
            previous_dash = false;
        }
        out.push(ch);
    }
    let trimmed = out.trim_matches('-').chars().take(90).collect::<String>();
    if trimmed.is_empty() {
        String::from("channel")
    } else {
        trimmed
    }
}

fn channel_id_string(channel_id: ChannelId) -> String {
    channel_id.get().to_string()
}

/// 由 Discord 使用者名稱產生其專屬頻道名稱：`dm-<sanitized>`（清洗規則同 [`discord_channel_name`]）；
/// 清洗後為空時改用 user id 末 6 碼。
fn user_channel_name(username: &str, user_id: &str) -> String {
    let sanitized = discord_channel_name(username);
    let base = if sanitized.is_empty() || sanitized == "channel" {
        let suffix: String = user_id.chars().rev().take(6).collect::<String>();
        let suffix: String = suffix.chars().rev().collect();
        format!("u{suffix}")
    } else {
        sanitized
    };
    format!("dm-{base}").chars().take(90).collect()
}

/// 從路由表挑出已有專屬頻道的使用者 id 集合（kind==User 且帶 user_id）。
fn users_with_channel_routes(routes: &[DiscordRoute]) -> std::collections::HashSet<String> {
    routes
        .iter()
        .filter(|route| route.kind == DiscordRouteKind::User)
        .filter_map(|route| route.user_id.clone())
        .collect()
}

/// 當前 Unix 毫秒（給 DM 配對流程用）。
fn dm_now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

fn discord_reply_texts(result: &Value) -> Vec<String> {
    result
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| {
                    message
                        .get("text")
                        .and_then(Value::as_str)
                        .or_else(|| message.as_str())
                        .map(ToOwned::to_owned)
                })
                .filter(|text| !text.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

impl DiscordClientConfig {
    /// 從程序環境變數與執行資料夾 `.env`（[`crate::runtime_env`]）讀 Discord 設定；缺 token 或 guild 回 `None`。
    fn load() -> Option<Self> {
        let token = crate::runtime_env::var("CLITALK_DISCORD_TOKEN")?;
        let guild_id = crate::runtime_env::var("CLITALK_DISCORD_GUILD")?;
        let reply_to_discord = crate::runtime_env::var("CLITALK_DISCORD_BRIDGE_REPLY")
            .map(|value| value != "0" && !value.eq_ignore_ascii_case("false"))
            .unwrap_or(true);
        Some(Self {
            token,
            guild_id,
            reply_to_discord,
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::{
        DISCORD_INBOUND_ACK_TEXT, LayoutSyncChanges, LayoutSyncTrigger, REPLY_QUOTE_MAX_CHARS,
        channel_context_prefix, collapse_blank_lines, discord_channel_name,
        discord_model_command_reply, discord_reply_texts, extract_attachments,
        extract_channel_posts, format_reply_context, layout_sync_summary, prepend_reply_context,
        reconnect_backoff, release_discord_client, skill_channel_is_user_conversation,
        split_discord_message, try_claim_discord_client, user_channel_name,
    };
    use super::{attachment_roots, filter_attachments, is_private_category_of};
    use serde_json::json;

    fn user_route(state: &crate::state::AppState, channel: &str, user: &str) {
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from(user)),
                channel_name: None,
            });
    }

    #[test]
    fn attachments_of_platform_user_replies_stay_inside_workspace_and_output_dirs() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let root = std::env::temp_dir().join(format!("clitalk-f7-attach-{nanos}"));
        let data_dir = root.join("data");
        let outputs = root.join("query_outputs");
        let outside = root.join("secrets");
        for dir in [&data_dir, &outputs, &outside] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let workspace = crate::agent_workspace::workspace_dir(&data_dir, "discord_user_111");
        std::fs::create_dir_all(&workspace).unwrap();
        let in_workspace = workspace.join("report.pdf");
        let in_outputs = outputs.join("land.pdf");
        let secret = outside.join("token.txt");
        for file in [&in_workspace, &in_outputs, &secret] {
            std::fs::write(file, b"x").unwrap();
        }
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        config.attachment_output_dirs = vec![outputs.clone()];
        let state = crate::state::AppState::new(config);
        user_route(&state, "chan_user", "111");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("chan_butler"),
                kind: crate::model::DiscordRouteKind::Butler,
                butler_id: Some(String::from("butler_default")),
                user_id: None,
                channel_name: None,
            });

        let requested = vec![
            in_workspace.display().to_string(),
            in_outputs.display().to_string(),
            secret.display().to_string(),
            workspace
                .join("..")
                .join("..")
                .join("..")
                .join("secrets")
                .join("token.txt")
                .display()
                .to_string(),
        ];
        let roots = attachment_roots(&state, "chan_user").expect("platform user is restricted");
        let (allowed, rejected) = filter_attachments(requested.clone(), Some(&roots));
        assert_eq!(allowed.len(), 2, "{allowed:?}");
        assert_eq!(rejected, requested[2..].to_vec());

        assert!(attachment_roots(&state, "chan_butler").is_none());
        assert!(attachment_roots(&state, "chan_unrouted").is_none());
        let (allowed, rejected) = filter_attachments(requested.clone(), None);
        assert_eq!(allowed, requested);
        assert!(rejected.is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn post_target_category_must_be_the_authors_private_category() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = crate::state::AppState::new(config);
        user_route(&state, "chan_111_main", "111");
        user_route(&state, "chan_222_main", "222");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("chan_butler"),
                kind: crate::model::DiscordRouteKind::Butler,
                butler_id: Some(String::from("butler_default")),
                user_id: None,
                channel_name: None,
            });
        let parents = |entries: &[(&str, &str)]| -> Vec<(String, Option<String>)> {
            entries
                .iter()
                .map(|(channel, parent)| (channel.to_string(), Some(parent.to_string())))
                .collect()
        };
        let private = parents(&[
            ("chan_111_main", "cat_111"),
            ("chan_111_skill", "cat_111"),
            ("chan_222_main", "cat_222"),
            ("chan_butler", "cat_shared"),
        ]);
        assert!(is_private_category_of(&state, "111", "cat_111", &private));
        assert!(!is_private_category_of(&state, "111", "cat_222", &private));
        assert!(!is_private_category_of(
            &state,
            "111",
            "cat_shared",
            &private
        ));
        let shared = parents(&[
            ("chan_111_main", "cat_shared"),
            ("chan_222_main", "cat_shared"),
            ("chan_butler", "cat_shared"),
        ]);
        assert!(!is_private_category_of(
            &state,
            "111",
            "cat_shared",
            &shared
        ));
        assert!(!is_private_category_of(&state, "333", "cat_111", &private));
    }

    #[test]
    fn post_target_stays_writable_only_for_user_conversation_channels() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = crate::state::AppState::new(config);
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000007"),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000002")),
                channel_name: Some(String::from("讀書會")),
            });

        let user_channel = serenity::all::ChannelId::new(1700000000000000007);
        let tool_channel = serenity::all::ChannelId::new(1500000000000000001);
        assert!(skill_channel_is_user_conversation(&state, user_channel));
        assert!(!skill_channel_is_user_conversation(&state, tool_channel));
    }

    #[test]
    fn codex_discord_model_command_rejects_claude_alias() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = crate::state::AppState::new(config);
        state.registry.ensure_user_session(
            "codex-user",
            "Codex user",
            crate::model::Provider::Codex,
        );

        let reply = discord_model_command_reply(&state, "codex-user", "Codex user", "opus");

        assert!(reply.contains("codex"), "{reply}");
        assert!(reply.contains("無效"), "{reply}");
    }

    fn route_named(channel_id: &str, name: Option<&str>) -> crate::model::DiscordRoute {
        crate::model::DiscordRoute {
            id: String::from("ddroute_test"),
            channel_id: channel_id.to_string(),
            kind: crate::model::DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(String::from("100000000000000001")),
            created_at: 0,
            pinned_message_id: None,
            last_seen_ms: None,
            dead_since_ms: None,
            channel_name: name.map(str::to_string),
            intake: false,
        }
    }

    #[test]
    fn channel_prefix_uses_stored_name_and_falls_back_to_id() {
        let route = route_named("1700000000000000001", Some("花園規劃"));
        assert_eq!(
            channel_context_prefix(Some(&route), "1700000000000000001"),
            "[頻道 #花園規劃]"
        );
        let unnamed = route_named("1700000000000000001", None);
        assert_eq!(
            channel_context_prefix(Some(&unnamed), "1700000000000000001"),
            "[頻道 id 1700000000000000001]"
        );
        let blank = route_named("999", Some("   "));
        assert_eq!(channel_context_prefix(Some(&blank), "999"), "[頻道 id 999]");
        assert_eq!(channel_context_prefix(None, "999"), "[頻道 id 999]");
    }

    #[test]
    fn reply_context_names_who_was_replied_to() {
        assert_eq!(
            format_reply_context("GammaUser", false, "這份報告要在週五前給我", 0),
            "[使用者回覆 GammaUser 的訊息：這份報告要在週五前給我]"
        );
        assert_eq!(
            format_reply_context("CliTalkAgent", true, "我已經把後端重啟好了", 0),
            "[使用者回覆你先前的訊息：我已經把後端重啟好了]"
        );
    }

    #[test]
    fn reply_context_flattens_newlines_and_truncates() {
        assert_eq!(
            format_reply_context("BetaUser", false, "第一行\n第二行", 0),
            "[使用者回覆 BetaUser 的訊息：第一行 第二行]"
        );
        let long = "字".repeat(REPLY_QUOTE_MAX_CHARS + 50);
        let out = format_reply_context("BetaUser", false, &long, 0);
        assert!(out.ends_with("…]"), "超長引用要以刪節號收尾: {out}");
        assert!(out.chars().count() < long.chars().count());
    }

    #[test]
    fn reply_context_describes_attachment_only_messages() {
        assert_eq!(
            format_reply_context("GammaUser", false, "  ", 2),
            "[使用者回覆 GammaUser 的訊息：（2 個附件，無文字）]"
        );
        assert_eq!(
            format_reply_context("GammaUser", false, "", 0),
            "[使用者回覆 GammaUser 的訊息：（空訊息）]"
        );
    }

    #[test]
    fn prepend_reply_context_only_when_there_is_a_reply() {
        let prefix = String::from("[使用者回覆 GammaUser 的訊息：舊訊息]");
        assert_eq!(
            prepend_reply_context(Some(&prefix), "這個幫我改一下"),
            "[使用者回覆 GammaUser 的訊息：舊訊息]\n這個幫我改一下"
        );
        assert_eq!(prepend_reply_context(None, "一般訊息"), "一般訊息");
        assert_eq!(prepend_reply_context(Some(&prefix), ""), prefix);
    }

    /// 無變更的週期對帳不留痕。
    #[test]
    fn no_op_periodic_reconcile_records_nothing() {
        assert_eq!(
            layout_sync_summary(
                LayoutSyncChanges::default(),
                LayoutSyncTrigger::Periodic,
                111,
                222
            ),
            None,
            "什麼都沒動的週期對帳不該產生事件"
        );
    }

    #[test]
    fn periodic_reconcile_records_only_when_something_actually_changed() {
        let cases = [
            LayoutSyncChanges {
                category_created: true,
                ..LayoutSyncChanges::default()
            },
            LayoutSyncChanges {
                butler_channel_created: true,
                ..LayoutSyncChanges::default()
            },
            LayoutSyncChanges {
                user_channels_touched: 2,
                ..LayoutSyncChanges::default()
            },
            LayoutSyncChanges {
                user_channels_built: 1,
                ..LayoutSyncChanges::default()
            },
        ];
        for changes in cases {
            assert!(changes.any(), "{changes:?} 應算有變更");
            let summary = layout_sync_summary(changes, LayoutSyncTrigger::Periodic, 111, 222)
                .unwrap_or_else(|| panic!("{changes:?} 應留痕"));
            assert!(summary.contains("category=111"));
            assert!(summary.contains("butlerChannel=222"));
        }
    }

    #[test]
    fn boot_reconcile_always_records_even_with_no_changes() {
        let summary = layout_sync_summary(
            LayoutSyncChanges::default(),
            LayoutSyncTrigger::Boot,
            111,
            222,
        )
        .expect("boot sync should always leave a trace");
        assert!(summary.contains("userChannelsTouched=0"));
        assert!(summary.contains("userChannelsBuilt=0"));
    }

    /// 計某段內含幾條 code fence 圍籬行（`trim_start` 後以 ``` 開頭）。
    fn fence_line_count(chunk: &str) -> usize {
        chunk
            .lines()
            .filter(|line| line.trim_start().starts_with("```"))
            .count()
    }

    #[test]
    fn backfill_route_set_skips_existing_and_flags_missing() {
        use crate::model::{DiscordRoute, DiscordRouteKind};
        let route = |kind, user_id: Option<&str>| DiscordRoute {
            id: "r".into(),
            channel_id: "100".into(),
            kind,
            butler_id: None,
            user_id: user_id.map(String::from),
            created_at: 0,
            pinned_message_id: None,
            last_seen_ms: None,
            dead_since_ms: None,
            channel_name: None,
            intake: false,
        };
        let routes = vec![
            route(DiscordRouteKind::User, Some("111")),
            route(DiscordRouteKind::User, None),
            route(DiscordRouteKind::Butler, Some("222")),
        ];
        let have = super::users_with_channel_routes(&routes);
        assert!(have.contains("111"));
        assert!(!have.contains("222"));
        assert!(!have.contains("333"));
        assert_eq!(have.len(), 1);
    }

    #[test]
    fn split_keeps_short_message_as_single_chunk() {
        assert_eq!(split_discord_message("hello", 2000), vec!["hello"]);
    }

    #[test]
    fn split_exactly_at_limit_stays_one_chunk() {
        let text = "a".repeat(2000);
        let chunks = split_discord_message(&text, 2000);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].chars().count(), 2000);
    }

    #[test]
    fn split_one_over_limit_splits_into_two() {
        let text = "a".repeat(2001);
        let chunks = split_discord_message(&text, 2000);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 2000));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_long_unbroken_line_hard_cuts() {
        let text = "x".repeat(5000);
        let chunks = split_discord_message(&text, 2000);
        assert_eq!(chunks.len(), 3);
        assert!(chunks.iter().all(|c| c.chars().count() <= 2000));
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_counts_chars_not_bytes_for_cjk() {
        let one = "中".repeat(2000);
        assert_eq!(split_discord_message(&one, 2000).len(), 1);

        let over = "中".repeat(2001);
        let chunks = split_discord_message(&over, 2000);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.chars().count() <= 2000));
        assert_eq!(chunks.concat(), over);
    }

    #[test]
    fn split_empty_or_blank_yields_no_message() {
        assert!(split_discord_message("", 2000).is_empty());
        assert!(split_discord_message("   \n\n  \t ", 2000).is_empty());
    }

    #[test]
    fn split_preserves_paragraph_order() {
        let text = "第一段內容在這裡\n\n第二段內容在這裡\n\n第三段內容在這裡";
        let chunks = split_discord_message(&text, 12);
        assert!(chunks.iter().all(|c| c.chars().count() <= 12));
        let joined = chunks.concat();
        let p1 = joined.find("第一段").unwrap();
        let p2 = joined.find("第二段").unwrap();
        let p3 = joined.find("第三段").unwrap();
        assert!(p1 < p2 && p2 < p3);
    }

    #[test]
    fn split_breaks_at_paragraph_boundaries() {
        let (a, b, c) = ("AAAAAAAA", "BBBBBBBB", "CCCCCCCC");
        let text = format!("{a}\n\n{b}\n\n{c}");
        let chunks = split_discord_message(&text, 20);
        assert!(chunks.len() >= 2, "應切成多段：{chunks:?}");
        assert!(chunks.iter().all(|ch| ch.chars().count() <= 20));
        for para in [a, b, c] {
            let hits = chunks.iter().filter(|ch| ch.contains(para)).count();
            assert_eq!(hits, 1, "段落 {para} 未完整落在單一 chunk：{chunks:?}");
        }
    }

    #[test]
    fn split_oversized_paragraph_falls_back_to_line_split() {
        let mut para = String::new();
        for i in 0..50 {
            para.push_str(&format!("line number {i}\n"));
        }
        let chunks = split_discord_message(&para, 40);
        assert!(chunks.len() >= 2, "應切成多段：{chunks:?}");
        assert!(chunks.iter().all(|c| c.chars().count() <= 40));
        assert_eq!(chunks.concat(), para);
    }

    #[test]
    fn split_repairs_code_fence_across_cut() {
        let mut body = String::from("前言說明\n```rust\n");
        for i in 0..20 {
            body.push_str(&format!("let x{i} = {i};\n"));
        }
        body.push_str("```\n結語");
        let chunks = split_discord_message(&body, 60);
        assert!(chunks.len() >= 2, "應被切成多段：{chunks:?}");
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 60, "超限：{chunk:?}");
            assert!(
                fence_line_count(chunk) % 2 == 0,
                "有未閉合的破框：{chunk:?}"
            );
        }
        assert!(
            chunks
                .iter()
                .skip(1)
                .any(|c| c.trim_start().starts_with("```rust")),
            "續段沒補回 ```rust：{chunks:?}"
        );
    }

    #[test]
    fn extracts_discord_reply_texts() {
        let result = json!({"messages":[{"kind":"text","text":"hello"},"legacy"]});
        assert_eq!(discord_reply_texts(&result), vec!["hello", "legacy"]);
    }

    #[test]
    fn inbound_ack_text_is_short_and_clear() {
        assert!(DISCORD_INBOUND_ACK_TEXT.contains("思考中"));
        assert!(DISCORD_INBOUND_ACK_TEXT.chars().count() <= 20);
    }

    #[test]
    fn discord_client_runtime_is_singleton_guarded() {
        release_discord_client();
        assert!(try_claim_discord_client());
        assert!(!try_claim_discord_client());
        release_discord_client();
    }

    #[test]
    fn discord_reconnect_uses_capped_exponential_backoff() {
        assert_eq!(reconnect_backoff(0).as_secs(), 1);
        assert_eq!(reconnect_backoff(1).as_secs(), 2);
        assert_eq!(reconnect_backoff(2).as_secs(), 4);
        assert_eq!(reconnect_backoff(3).as_secs(), 8);
        assert_eq!(reconnect_backoff(4).as_secs(), 16);
        assert_eq!(reconnect_backoff(5).as_secs(), 32);
        assert_eq!(reconnect_backoff(8).as_secs(), 256);
        assert_eq!(reconnect_backoff(9).as_secs(), 300);
        assert_eq!(reconnect_backoff(20).as_secs(), 300);
        assert_eq!(reconnect_backoff(1_000_000).as_secs(), 300);
        for attempt in 0..64 {
            assert!(reconnect_backoff(attempt).as_secs() <= 300);
        }
    }

    #[test]
    fn sanitizes_discord_channel_names() {
        assert_eq!(discord_channel_name("Demo-WebBug"), "demo-webbug");
        assert_eq!(discord_channel_name("  A  B__C  "), "a-b-c");
        assert_eq!(discord_channel_name("小助"), "小助");
        assert_eq!(discord_channel_name("!!!"), "channel");
    }

    #[test]
    fn user_channel_name_prefixes_and_sanitizes() {
        assert_eq!(user_channel_name("AlphaUser", "12345"), "dm-alphauser");
        assert_eq!(user_channel_name("Some User", "12345"), "dm-some-user");
        assert_eq!(user_channel_name("!!!", "100000000000000001"), "dm-u000001");
    }

    #[test]
    fn collapse_blank_lines_squashes_internal_gaps() {
        assert_eq!(collapse_blank_lines("a\n\n\n\n\nb"), "a\n\nb");
        assert_eq!(collapse_blank_lines("\n\n  a\n\n\nb \n\n"), "a\n\nb");
        assert_eq!(collapse_blank_lines("a\n\nb"), "a\n\nb");
    }

    #[test]
    fn extract_attachments_collapses_gap_left_by_marker() {
        let text = "已處理完成 ✅\n\n[[attach: D:\\x\\report.pdf]]\n\n（共 3 項）";
        let (body, paths) = extract_attachments(text);
        assert_eq!(body, "已處理完成 ✅\n\n（共 3 項）");
        assert_eq!(paths, vec!["D:\\x\\report.pdf".to_string()]);
    }

    #[test]
    fn post_block_keeps_its_attachments_for_the_target_channel() {
        let text = "已放到 #讀書會\n[[post: 讀書會]]\n清單\n[[attach: D:/a/01.mp3]]\n[[/post]]\n[[attach: D:/a/here.pdf]]";
        let (main, posts) = extract_channel_posts(text);
        assert_eq!(posts.len(), 1);
        let (_, post_files) = extract_attachments(&posts[0].1);
        assert_eq!(post_files, vec!["D:/a/01.mp3".to_string()]);
        let (_, main_files) = extract_attachments(&main);
        assert_eq!(main_files, vec!["D:/a/here.pdf".to_string()]);
    }

    #[test]
    fn extract_channel_posts_collapses_gap_left_by_block() {
        let text = "前言\n\n[[post: 花園規劃]]\n內容\n[[/post]]\n\n後語";
        let (main, posts) = extract_channel_posts(text);
        assert_eq!(main, "前言\n\n後語");
        assert_eq!(posts, vec![("花園規劃".to_string(), "內容".to_string())]);
    }

    #[test]
    fn rejoined_split_recovers_whole_post_block() {
        let original =
            "已在 #花園規劃 處理完成\n[[post: 花園規劃]]\n連結1\n連結2\n連結3\n連結4\n[[/post]]";
        let chunks = crate::discord::split_message(original, 40);
        assert!(chunks.len() > 1, "測試前提失效：未被切段");
        let combined = chunks.join("\n");
        let (main, posts) = extract_channel_posts(&combined);
        assert_eq!(main, "已在 #花園規劃 處理完成");
        assert_eq!(
            posts,
            vec![(
                "花園規劃".to_string(),
                "連結1\n連結2\n連結3\n連結4".to_string()
            )]
        );
    }
}

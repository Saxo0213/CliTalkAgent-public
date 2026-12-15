use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::discord_pairing::{PairingStore, RequestOutcome};
use crate::platform::PlatformAdapter;
use crate::protocol::execute_protocol_text;
use crate::state::AppState;
use crate::telegram_adapter::{TelegramAdapter, resolve_telegram_token};

static TELEGRAM_CLIENT_RUNNING: AtomicBool = AtomicBool::new(false);

/// Local status only: never exposes credentials or makes a Bot API request.
pub fn settings_status() -> Value {
    json!({
        "configured":resolve_telegram_token().is_some_and(|token| !token.trim().is_empty()),
        "running":TELEGRAM_CLIENT_RUNNING.load(Ordering::SeqCst),
        "mode":"long-poll",
        "credentialSource":"env/.env",
    })
}

#[cfg(test)]
mod settings_tests {
    #[test]
    fn telegram_settings_status_exposes_only_nonsecret_state() {
        let status = super::settings_status();
        assert!(status["configured"].is_boolean());
        assert!(status["running"].is_boolean());
        assert_eq!(status["mode"], "long-poll");
        let keys: Vec<_> = status
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["configured", "credentialSource", "mode", "running"]);
    }
}

const LONG_POLL_TIMEOUT_SECS: u64 = 30;
const RETRY_DELAY_SECS: u64 = 5;

/// 啟動 Telegram 長輪詢緒。無 token 或已有一條在跑時不起緒，僅記系統事件。
pub fn start_telegram_client(state: Arc<AppState>) {
    let token = match resolve_telegram_token() {
        Some(token) if !token.trim().is_empty() => token,
        _ => {
            state.record_system_event(
                "Telegram bot skipped: TELEGRAM_BOT_TOKEN not configured (inert)",
            );
            return;
        }
    };

    if TELEGRAM_CLIENT_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        state.record_system_event("Telegram bot skipped: client already running");
        return;
    }

    let thread_state = Arc::clone(&state);
    match thread::Builder::new()
        .name(String::from("clitalk-telegram-client"))
        .spawn(move || {
            run_telegram_loop(thread_state, token);
            TELEGRAM_CLIENT_RUNNING.store(false, Ordering::SeqCst);
        }) {
        Ok(_handle) => {
            state.record_system_event("Telegram bot started (long-poll)");
        }
        Err(err) => {
            TELEGRAM_CLIENT_RUNNING.store(false, Ordering::SeqCst);
            state.record_error_event(format!("Telegram bot thread failed: {err}"));
        }
    }
}

/// 長輪詢主迴圈：getUpdates → 處理每筆 message → 推進 offset。網路錯誤睡一下重試，緒不死。
fn run_telegram_loop(state: Arc<AppState>, token: String) {
    {
        let hook_token = token.clone();
        // 鉤子存在 AppState 裡：只抓 Weak，避免 AppState 自己持有自己的 Arc。
        let hook_state: Weak<AppState> = Arc::downgrade(&state);
        state.set_telegram_send_hook(Box::new(move |chat_id: String, content: String| {
            let adapter = TelegramAdapter::new(Some(hook_token.clone()));
            match hook_state.upgrade() {
                Some(state) => send_telegram_reply(&state, &adapter, &chat_id, &content, None),
                None => match adapter.send(&chat_id, &content, None) {
                    Ok(result) => Ok(result.message_id),
                    Err(err) => Err(err.to_string()),
                },
            }
        }));
    }

    let agent = ureq::builder()
        .timeout(Duration::from_secs(LONG_POLL_TIMEOUT_SECS + 10))
        .build();
    let mut next_offset: i64 = 0;

    loop {
        let url = format!(
            "https://api.telegram.org/bot{token}/getUpdates?offset={next_offset}&timeout={LONG_POLL_TIMEOUT_SECS}"
        );
        let body = match agent.get(&url).call() {
            Ok(resp) => resp.into_string().unwrap_or_default(),
            Err(ureq::Error::Status(code, _resp)) => {
                state.record_error_event(format!("Telegram getUpdates failed: HTTP {code}"));
                thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));
                continue;
            }
            Err(ureq::Error::Transport(_)) => {
                thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));
                continue;
            }
        };

        let updates = match parse_updates(&body) {
            Some(updates) => updates,
            None => {
                thread::sleep(Duration::from_secs(RETRY_DELAY_SECS));
                continue;
            }
        };

        for update in updates {
            if update.update_id >= next_offset {
                next_offset = update.update_id + 1;
            }
            if let Some(msg) = update.message {
                handle_telegram_message(&state, &token, msg);
            }
        }
    }
}

/// 一筆 getUpdates 回傳的 update（只取需要的欄位）。
struct ParsedUpdate {
    update_id: i64,
    message: Option<TelegramMessage>,
}

/// 一則 Telegram 訊息（私聊文字／照片／文件）的關鍵欄位。
struct TelegramMessage {
    chat_id: String,
    user_id: String,
    author: String,
    text: String,
    is_dm: bool,
    message_id: Option<String>,
    media: Option<TelegramMedia>,
}

/// 一則 Telegram 訊息附帶的媒體（photo 取最大尺寸變體，或 document）：`file_id`、檔名、宣告大小。
struct TelegramMedia {
    file_id: String,
    filename: String,
    declared_size: Option<u64>,
}

/// 純函式：解析 getUpdates 的 JSON 回應成 update 串列。
/// `ok != true` 或結構不對 → 回 None。
fn parse_updates(body: &str) -> Option<Vec<ParsedUpdate>> {
    let value: Value = serde_json::from_str(body).ok()?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let result = value.get("result").and_then(Value::as_array)?;
    let mut updates = Vec::with_capacity(result.len());
    for item in result {
        let Some(update_id) = item.get("update_id").and_then(Value::as_i64) else {
            continue;
        };
        let message = item.get("message").and_then(parse_message);
        updates.push(ParsedUpdate { update_id, message });
    }
    Some(updates)
}

/// 純函式：從 `message` 物件抽出 photo（挑最大尺寸變體）或 document 的媒體資訊。
/// 以 file_size（缺省時用 width*height）挑最大的變體。兩者都沒有 → None。
fn parse_telegram_media(message: &Value) -> Option<TelegramMedia> {
    if let Some(sizes) = message.get("photo").and_then(Value::as_array) {
        let largest = sizes.iter().max_by_key(|size| {
            size.get("file_size")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    let width = size.get("width").and_then(Value::as_i64).unwrap_or(0);
                    let height = size.get("height").and_then(Value::as_i64).unwrap_or(0);
                    width * height
                })
        })?;
        let file_id = largest.get("file_id").and_then(Value::as_str)?.to_string();
        let declared_size = largest
            .get("file_size")
            .and_then(Value::as_i64)
            .map(|n| n as u64);
        return Some(TelegramMedia {
            file_id,
            filename: String::from("photo.jpg"),
            declared_size,
        });
    }
    if let Some(document) = message.get("document") {
        let file_id = document.get("file_id").and_then(Value::as_str)?.to_string();
        let filename = document
            .get("file_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("document")
            .to_string();
        let declared_size = document
            .get("file_size")
            .and_then(Value::as_i64)
            .map(|n| n as u64);
        return Some(TelegramMedia {
            file_id,
            filename,
            declared_size,
        });
    }
    None
}

/// 純函式：從一個 `message` 物件抽出私聊訊息。
/// - 有 `text` → 用 text。
/// - 沒有 `text` 但有 photo／document → 用 `caption`（可為空字串）當文字。
/// - 都沒有 → None。
fn parse_message(message: &Value) -> Option<TelegramMessage> {
    let media = parse_telegram_media(message);
    let plain_text = message
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let text = match (plain_text, &media) {
        (Some(text), _) => text.to_string(),
        (None, Some(_)) => message
            .get("caption")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        (None, None) => return None,
    };
    let chat = message.get("chat")?;
    let chat_id = chat.get("id").and_then(Value::as_i64)?.to_string();
    let is_dm = chat.get("type").and_then(Value::as_str) == Some("private");
    let from = message.get("from")?;
    let user_id = from.get("id").and_then(Value::as_i64)?.to_string();
    let author = from
        .get("first_name")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| from.get("username").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| format!("Telegram {user_id}"));
    let message_id = message
        .get("message_id")
        .and_then(Value::as_i64)
        .map(|id| id.to_string());
    Some(TelegramMessage {
        chat_id,
        user_id,
        author,
        text,
        is_dm,
        message_id,
        media,
    })
}

/// 處理一則入站訊息：過配對閘門 → 已授權才跑回合 → 把回覆送回 Telegram。
fn handle_telegram_message(state: &Arc<AppState>, token: &str, msg: TelegramMessage) {
    if !msg.is_dm {
        return;
    }

    let adapter = TelegramAdapter::new(Some(token.to_string()));
    let store = PairingStore::new_telegram(state.config.data_dir.clone());

    if let Some(arg) = crate::link_code::parse_link_command(&msg.text) {
        let now = now_ms();
        let identity_key = format!("telegram:{}", msg.user_id);
        let outcome =
            crate::link_code::process_link_command(state, &identity_key, arg.as_deref(), now);
        let reply = match outcome {
            crate::link_code::LinkOutcome::NoDb => {
                String::from("⚠️ 目前無法綁定（記憶系統未啟用），請稍後再試。")
            }
            crate::link_code::LinkOutcome::Issued { code } => format!(
                "🔗 綁定碼：{code}\n\n到你想併入這個帳號的另一個平台私訊我，輸入：%link {code}\n（避開 / 斜線命令；5 分鐘內有效。）"
            ),
            crate::link_code::LinkOutcome::Redeemed { .. } => String::from(
                "✅ 已綁定！這個 Telegram 帳號已併入你的跨平台身分，記憶與對話會共用。\n（若還沒有私訊我的權限，仍需擁有者核可才能對我下指令。）",
            ),
            crate::link_code::LinkOutcome::InvalidCode => {
                String::from("❌ 綁定碼無效或已過期。請在原本平台用 /link 重新產生一組。")
            }
            crate::link_code::LinkOutcome::SameIdentity => {
                String::from("ℹ️ 這組碼是你在這個平台產生的，請到另一個平台輸入它才能合併。")
            }
        };
        let _ = adapter.send(&msg.chat_id, &reply, msg.message_id.as_deref());
        return;
    }

    if !store.is_approved(&msg.user_id) {
        let now = now_ms();
        match store.request_code(&msg.user_id, &msg.author, now) {
            Ok(RequestOutcome::Issued { code }) => {
                let reply = format!(
                    "👋 你目前沒有私訊我的權限。請把下面這組配對碼交給 CliTalkAgent 擁有者核可：\n\n{code}\n\n（1 小時內有效；擁有者核可後你就能直接私訊我。）"
                );
                let _ = adapter.send(&msg.chat_id, &reply, msg.message_id.as_deref());
                state.record_error_event(format!(
                    "Telegram DM 配對請求：{}（{}）配對碼 {code}；用 approve_discord_pairing 核可、**platform 帶 \"telegram\"**（Telegram 配對庫與 Discord 分開）。",
                    msg.author, msg.user_id
                ));
            }
            Ok(RequestOutcome::RateLimited { retry_after_secs }) => {
                let mins = retry_after_secs / 60 + 1;
                let _ = adapter.send(
                    &msg.chat_id,
                    &format!("⏳ 你剛剛已經要過配對碼了，請約 {mins} 分鐘後再試。"),
                    msg.message_id.as_deref(),
                );
            }
            Ok(RequestOutcome::QueueFull) => {
                let _ = adapter.send(
                    &msg.chat_id,
                    "目前等待核可的配對請求過多，請稍後再試。",
                    msg.message_id.as_deref(),
                );
            }
            Ok(RequestOutcome::AlreadyApproved) => {}
            Err(err) => {
                state.record_error_event(format!("Telegram DM 配對處理失敗：{err}"));
            }
        }
        return;
    }

    let (attachment, attachment_failure_note) = match &msg.media {
        Some(media) => resolve_telegram_attachment(state, token, media),
        None => (None, None),
    };
    let mut text = msg.text.clone();
    if let Some(note) = &attachment_failure_note {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(note);
    }
    let attachments_json: Vec<Value> = attachment
        .map(|attachment| {
            vec![json!({
                "filename": attachment.filename,
                "localPath": attachment.local_path,
            })]
        })
        .unwrap_or_default();

    let payload = json!({
        "kind": "telegram.inbound",
        "payload": {
            "chatId": msg.chat_id,
            "userId": msg.user_id,
            "author": msg.author,
            "text": text,
            "autoReply": true,
            "attachments": attachments_json,
        }
    })
    .to_string();
    let typing_stop = Arc::new(AtomicBool::new(false));
    let typing_handle = {
        let stop = Arc::clone(&typing_stop);
        let token = token.to_string();
        let chat_id = msg.chat_id.clone();
        let state = Arc::clone(state);
        thread::spawn(move || {
            let adapter = TelegramAdapter::new(Some(token));
            let mut logged_failure = false;
            while !stop.load(Ordering::Relaxed) {
                if let Err(err) = adapter.send_chat_action(&chat_id) {
                    if !logged_failure {
                        logged_failure = true;
                        state.record_error_event(format!("Telegram typing 心跳送出失敗：{err}"));
                    }
                }
                for _ in 0..8 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(500));
                }
            }
        })
    };

    let result = execute_protocol_text(Arc::clone(state), &payload);

    typing_stop.store(true, Ordering::Relaxed);
    drop(typing_handle);

    for reply in telegram_reply_texts(&result) {
        if let Err(err) = send_telegram_reply(
            state,
            &adapter,
            &msg.chat_id,
            &reply,
            msg.message_id.as_deref(),
        ) {
            state.record_error_event(format!("Telegram 送訊失敗：{err}"));
        }
    }
}

/// Telegram 單則文字上限（Bot API：4096 字）。
const TELEGRAM_TEXT_LIMIT: usize = 4096;

/// Telegram 回覆附件可放行的根目錄（已 canonicalize，讀不到的丟掉）。
/// Telegram 回覆一律發到平台使用者的私聊，私聊 chat id ＝ user id，
/// 所以助理是 `telegram_user_<chat_id>`；根目錄＝該助理工作目錄（常駐 claude 的 cwd 與
/// `agents/<id>`）＋設定的工具輸出目錄。永遠不會是「不限」。
fn telegram_attachment_roots(state: &AppState, chat_id: &str) -> Vec<PathBuf> {
    let agent_id = format!("telegram_user_{}", chat_id.trim());
    let mut roots = Vec::new();
    if let Ok(dir) = crate::factory::evidence::requester_workspace(state, Some(&agent_id), None) {
        roots.push(dir);
    }
    if let Some(data_dir) = state.config.data_dir.as_deref() {
        roots.push(crate::agent_workspace::workspace_dir(data_dir, &agent_id));
    }
    roots.extend(state.config.attachment_output_dirs.iter().cloned());
    roots
        .into_iter()
        .filter_map(|root| std::fs::canonicalize(root).ok())
        .collect()
}

/// 一則 Telegram 回覆的送出計畫（純資料）：要送的文字段、要上傳的檔案（canonical 路徑）、被拒的原路徑。
#[derive(Debug, Default)]
struct TelegramReplyPlan {
    chunks: Vec<String>,
    files: Vec<String>,
    rejected: Vec<String>,
}

/// 抽出 `[[attach:]]` 標記 → 依放行根目錄過濾 → 被拒的在文字尾端附說明 → 文字切段（略過空段）。
/// 沒有標記時文字原樣切段。
fn plan_telegram_reply(state: &AppState, chat_id: &str, text: &str) -> TelegramReplyPlan {
    let (clean_text, requested) = crate::discord_client::extract_attachments(text);
    let (text, files, rejected) = if requested.is_empty() {
        (text.to_string(), Vec::new(), Vec::new())
    } else {
        let roots = telegram_attachment_roots(state, chat_id);
        let (files, rejected) =
            crate::discord_client::filter_attachments(requested, Some(roots.as_slice()));
        let text = if rejected.is_empty() {
            clean_text
        } else {
            format!(
                "{clean_text}\n\n{}",
                crate::discord_client::rejected_attachments_note(&rejected)
            )
        };
        (text, files, rejected)
    };
    let chunks = crate::discord::prepare_discord_messages(&text, Some(TELEGRAM_TEXT_LIMIT))
        .into_iter()
        .map(|message| message.text)
        .filter(|chunk| !chunk.trim().is_empty())
        .collect();
    TelegramReplyPlan {
        chunks,
        files,
        rejected,
    }
}

/// 把一段助理回覆送到 Telegram 聊天：文字切段送出，`[[attach: 絕對路徑]]` 標記的檔案以
/// `sendDocument` 附上（限該使用者助理工作區或工具輸出目錄內、單檔 ≤ 50 MB）。
/// - 第一則送出的訊息帶 `reply_to`（沒有文字時由第一個檔案帶）。
/// - 被拒附件：文字尾端附說明、記系統事件。
/// - 檔案上傳失敗：記錯誤事件，再補一則短訊列出沒送出的檔名。
///
/// 回傳：文字段有送失敗 → 第一個錯誤；否則第一則成功訊息的 id。
pub(crate) fn send_telegram_reply(
    state: &AppState,
    adapter: &TelegramAdapter,
    chat_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> Result<Option<String>, String> {
    let plan = plan_telegram_reply(state, chat_id, text);
    if !plan.rejected.is_empty() {
        state.record_system_event(format!(
            "Telegram 附件不在助理工作區或工具輸出目錄內，未上傳：{:?}",
            plan.rejected
        ));
    }

    let mut pending_reply = reply_to;
    let mut first_id: Option<String> = None;
    let mut first_err: Option<String> = None;
    for chunk in &plan.chunks {
        match adapter.send(chat_id, chunk, pending_reply.take()) {
            Ok(result) => {
                if first_id.is_none() {
                    first_id = result.message_id;
                }
            }
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(err.to_string());
                }
            }
        }
    }

    let mut failed: Vec<String> = Vec::new();
    for file in &plan.files {
        let path = Path::new(file);
        match adapter.send_document(chat_id, path, pending_reply.take()) {
            Ok(result) => {
                if first_id.is_none() {
                    first_id = result.message_id;
                }
            }
            Err(err) => {
                state.record_error_event(format!("Telegram 附件上傳失敗 {file}：{err}"));
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.clone());
                failed.push(format!("・{name}（{err}）"));
            }
        }
    }
    if !failed.is_empty() {
        let note = format!("⚠️ 以下檔案沒有傳出去：\n{}", failed.join("\n"));
        match adapter.send(chat_id, &note, pending_reply.take()) {
            Ok(result) => {
                if first_id.is_none() {
                    first_id = result.message_id;
                }
            }
            Err(err) => {
                state.record_error_event(format!("Telegram 附件失敗通知送出失敗：{err}"));
            }
        }
    }

    match first_err {
        Some(err) => Err(err),
        None => Ok(first_id),
    }
}

/// Bot API `getFile`：拿 `file_id` 換 `file_path`，組出下載網址。
/// 回傳的 url 內含 token；錯誤只回簡述字串。
fn resolve_telegram_download_url(token: &str, file_id: &str) -> Result<String, String> {
    let url = format!("https://api.telegram.org/bot{token}/getFile?file_id={file_id}");
    let agent = ureq::builder().timeout(Duration::from_secs(10)).build();
    let body = match agent.get(&url).call() {
        Ok(resp) => resp
            .into_string()
            .map_err(|_| String::from("getFile 回應讀取失敗"))?,
        Err(ureq::Error::Status(code, _resp)) => {
            return Err(format!("getFile 失敗：HTTP {code}"));
        }
        Err(ureq::Error::Transport(_)) => {
            return Err(String::from("getFile 網路連線失敗"));
        }
    };
    let value: Value =
        serde_json::from_str(&body).map_err(|_| String::from("getFile 回應解析失敗"))?;
    if value.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(String::from("getFile 回應非 ok"));
    }
    let file_path = value["result"]["file_path"]
        .as_str()
        .ok_or_else(|| String::from("getFile 回應缺少 file_path"))?;
    Ok(format!(
        "https://api.telegram.org/file/bot{token}/{file_path}"
    ))
}

/// 下載並存檔一則 Telegram 訊息的媒體（photo／document）：先 `getFile` 換下載網址，
/// 再走 `crate::protocol` 的共用附件處理。回傳 `(附件, 失敗提示)`，同步執行。
fn resolve_telegram_attachment(
    state: &Arc<AppState>,
    token: &str,
    media: &TelegramMedia,
) -> (
    Option<crate::msg_coalesce::CoalescedAttachment>,
    Option<String>,
) {
    let request = crate::protocol::InboundAttachmentRequest {
        filename: media.filename.clone(),
        declared_size: media.declared_size,
    };
    let token = token.to_string();
    let file_id = media.file_id.clone();
    let results = crate::protocol::process_inbound_attachments(
        state,
        "telegram",
        std::slice::from_ref(&request),
        move |_index, _request| {
            let download_url = resolve_telegram_download_url(&token, &file_id)?;
            crate::protocol::download_url_bytes(&download_url)
        },
    );
    match results.into_iter().next() {
        Some(result) => match result.local_path {
            Some(path) => (
                Some(crate::msg_coalesce::CoalescedAttachment {
                    filename: result.filename,
                    local_path: path.display().to_string(),
                }),
                None,
            ),
            None => (None, result.failure_note),
        },
        None => (None, None),
    }
}

/// 從 `telegram.inbound` 回應抽出要送出的訊息文字串列。
fn telegram_reply_texts(result: &Value) -> Vec<String> {
    result
        .get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .filter_map(|message| message.get("text").and_then(Value::as_str))
                .map(str::to_string)
                .filter(|text| !text.trim().is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_updates_extracts_private_text_message() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 100,
                    "message": {
                        "message_id": 7,
                        "from": {"id": 12345, "first_name": "Alice", "username": "alice"},
                        "chat": {"id": 999, "type": "private"},
                        "text": "hello"
                    }
                }
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].update_id, 100);
        let msg = updates[0].message.as_ref().expect("message");
        assert_eq!(msg.chat_id, "999");
        assert_eq!(msg.user_id, "12345");
        assert_eq!(msg.author, "Alice");
        assert_eq!(msg.text, "hello");
        assert!(msg.is_dm);
        assert_eq!(msg.message_id.as_deref(), Some("7"));
    }

    #[test]
    fn parse_updates_falls_back_to_username_then_marks_non_private() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 5,
                    "message": {
                        "from": {"id": 42, "username": "bob"},
                        "chat": {"id": -100, "type": "group"},
                        "text": "hi group"
                    }
                }
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        let msg = updates[0].message.as_ref().expect("message");
        assert_eq!(msg.author, "bob");
        assert!(!msg.is_dm);
    }

    #[test]
    fn parse_updates_skips_still_unsupported_kinds_and_rejects_not_ok() {
        let body = r#"{
            "ok": true,
            "result": [
                {"update_id": 1, "message": {"from": {"id": 1}, "chat": {"id": 1, "type": "private"}}}
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        assert_eq!(updates.len(), 1);
        assert!(updates[0].message.is_none());
        assert_eq!(updates[0].update_id, 1);

        let sticker_body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 2,
                    "message": {
                        "from": {"id": 1},
                        "chat": {"id": 1, "type": "private"},
                        "sticker": {"file_id": "sticker123"}
                    }
                }
            ]
        }"#;
        let sticker_updates = parse_updates(sticker_body).expect("ok");
        assert!(sticker_updates[0].message.is_none());

        assert!(parse_updates(r#"{"ok": false, "description": "boom"}"#).is_none());
        assert!(parse_updates("not json").is_none());
    }

    #[test]
    fn photo_message_with_caption_is_parsed_with_caption_text_and_attachment_entry() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 10,
                    "message": {
                        "message_id": 1,
                        "from": {"id": 1, "first_name": "Alice"},
                        "chat": {"id": 1, "type": "private"},
                        "caption": "你看這隻貓",
                        "photo": [
                            {"file_id": "small", "width": 90, "height": 90, "file_size": 900},
                            {"file_id": "large", "width": 800, "height": 800, "file_size": 90000}
                        ]
                    }
                }
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        let msg = updates[0].message.as_ref().expect("photo message parsed");
        assert_eq!(msg.text, "你看這隻貓");
        let media = msg.media.as_ref().expect("attachment entry present");
        assert_eq!(media.file_id, "large", "must pick the largest variant");
        assert_eq!(media.filename, "photo.jpg");
        assert_eq!(media.declared_size, Some(90000));
    }

    #[test]
    fn document_message_without_caption_yields_empty_text_and_attachment_entry() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 11,
                    "message": {
                        "message_id": 2,
                        "from": {"id": 2, "first_name": "Bob"},
                        "chat": {"id": 2, "type": "private"},
                        "document": {
                            "file_id": "doc123",
                            "file_name": "report.pdf",
                            "file_size": 12345
                        }
                    }
                }
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        let msg = updates[0]
            .message
            .as_ref()
            .expect("document message parsed");
        assert_eq!(msg.text, "");
        let media = msg.media.as_ref().expect("attachment entry present");
        assert_eq!(media.file_id, "doc123");
        assert_eq!(media.filename, "report.pdf");
        assert_eq!(media.declared_size, Some(12345));
    }

    #[test]
    fn plain_text_message_is_unchanged_by_media_parsing() {
        let body = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 12,
                    "message": {
                        "message_id": 3,
                        "from": {"id": 3, "first_name": "Cara"},
                        "chat": {"id": 3, "type": "private"},
                        "text": "hello there"
                    }
                }
            ]
        }"#;
        let updates = parse_updates(body).expect("ok");
        let msg = updates[0].message.as_ref().expect("text message parsed");
        assert_eq!(msg.text, "hello there");
        assert!(msg.media.is_none());
    }

    #[test]
    fn telegram_reply_texts_extracts_message_texts() {
        let result = json!({
            "messages": [
                {"text": "first"},
                {"text": "  "},
                {"text": "second"}
            ]
        });
        assert_eq!(telegram_reply_texts(&result), vec!["first", "second"]);
    }

    fn temp_data_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-tg-attach-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn state_with_data_dir(dir: &Path) -> AppState {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = Some(dir.to_path_buf());
        AppState::new(config)
    }

    #[test]
    fn plan_allows_file_in_user_workspace_and_rejects_outside() {
        let dir = temp_data_dir("plan");
        let state = state_with_data_dir(&dir);
        let workspace = crate::agent_workspace::workspace_dir(&dir, "telegram_user_880011");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let inside = workspace.join("fake-report.txt");
        std::fs::write(&inside, b"fake report").expect("write inside");
        let outside_dir = dir.join("elsewhere");
        std::fs::create_dir_all(&outside_dir).expect("outside dir");
        let outside = outside_dir.join("secret-fake.txt");
        std::fs::write(&outside, b"fake secret").expect("write outside");

        let text = format!(
            "報告好了\n[[attach: {}]]\n[[attach: {}]]",
            inside.display(),
            outside.display()
        );
        let plan = plan_telegram_reply(&state, "880011", &text);

        let canonical_inside = std::fs::canonicalize(&inside).expect("canonical inside");
        assert_eq!(plan.files, vec![canonical_inside.display().to_string()]);
        assert_eq!(plan.rejected, vec![outside.display().to_string()]);
        let joined = plan.chunks.join("\n");
        assert!(joined.contains("報告好了"));
        assert!(!joined.contains("[[attach:"), "標記要從文字移除");
        assert!(joined.contains("以下檔案沒有附上"), "被拒附件要附說明");

        let other_user = plan_telegram_reply(&state, "990022", &text);
        assert!(other_user.files.is_empty(), "別人的工作區不放行");
        assert_eq!(other_user.rejected.len(), 2);

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_without_markers_keeps_text_and_never_roots_unrestricted() {
        let dir = temp_data_dir("plain");
        let state = state_with_data_dir(&dir);
        let plan = plan_telegram_reply(&state, "880011", "只是一段回覆");
        assert_eq!(plan.chunks, vec!["只是一段回覆"]);
        assert!(plan.files.is_empty());
        assert!(plan.rejected.is_empty());

        let blank = plan_telegram_reply(&state, "880011", "   ");
        assert!(blank.chunks.is_empty(), "空白段不送");

        let roots = telegram_attachment_roots(&state, "880011");
        assert!(roots.is_empty(), "工作區不存在時沒有任何放行根目錄");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn plan_splits_long_text_into_chunks_within_telegram_limit() {
        let dir = temp_data_dir("long");
        let state = state_with_data_dir(&dir);
        let long = "測試句子。".repeat(2000);
        let plan = plan_telegram_reply(&state, "880011", &long);
        assert!(plan.chunks.len() > 1);
        assert!(
            plan.chunks
                .iter()
                .all(|chunk| chunk.chars().count() <= TELEGRAM_TEXT_LIMIT)
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

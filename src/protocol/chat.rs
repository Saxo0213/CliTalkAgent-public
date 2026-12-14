use super::*;

use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;

pub(super) fn send_message(
    state: &AppState,
    reference: Option<String>,
    text: Option<String>,
    payload: Value,
) -> Value {
    let text = clean_text(text.unwrap_or_default());
    if text.is_empty() {
        return error_response(reference, "message text is required");
    }
    let input = serde_json::from_value::<MessageSendPayload>(payload).ok();
    let attachments = input
        .as_ref()
        .map(|payload| save_message_attachments(state, &payload.attachments))
        .unwrap_or_default();
    let prompt_text = append_attachment_prompt(&text, &attachments);
    let broadcast_live = input
        .as_ref()
        .and_then(|payload| payload.broadcast)
        .unwrap_or(false);
    let requested_session = input
        .and_then(|payload| payload.session_id)
        .map(clean_text)
        .filter(|session_id| !session_id.is_empty())
        .and_then(|session_id| state.registry.find_session(&session_id))
        .map(|session| active_session_for_turn(state, &session));
    let session_for_agent_log = requested_session
        .clone()
        .unwrap_or_else(|| state.registry.ensure_active_butler_session());
    let session_for_agent_log = active_session_for_turn(state, &session_for_agent_log);

    if let Some(arg) = crate::link_code::parse_link_command(&text) {
        let now = crate::discord_telemetry::now_ms();
        let identity_key = session_for_agent_log
            .root_agent_id
            .as_deref()
            .and_then(crate::memory_runtime::identity_key_for_agent)
            .unwrap_or_else(crate::memory_runtime::operator_identity);
        let outcome =
            crate::link_code::process_link_command(state, &identity_key, arg.as_deref(), now);
        let reply_text = link_outcome_web_reply(&outcome);
        let user_event = state.record_user_event(text.clone());
        let reply_event = state.record_agent_event(
            session_for_agent_log.id.clone(),
            session_for_agent_log
                .root_agent_id
                .clone()
                .unwrap_or_else(|| String::from("system")),
            "message",
            reply_text,
        );
        let response = json!({
            "type": "turn",
            "kind": "message.send",
            "reference": reference,
            "ok": true,
            "events": [user_event],
            "agentEvents": [reply_event],
            "session": session_for_agent_log,
        });
        state.broadcast(&response.to_string());
        return response;
    }

    let prompt_text = match crate::skill_learn::parse_learn_command(&text) {
        Some(topic) => {
            crate::skill_learn::arm_learn_grant(
                state,
                &session_for_agent_log.id,
                crate::discord_telemetry::now_ms(),
            );
            crate::skill_learn::build_learn_prompt(topic.as_deref())
        }
        None => prompt_text,
    };

    let renamed_session = state
        .registry
        .auto_alias_session_from_text(&session_for_agent_log.id, &text);
    let user_event = state.record_user_event(text.clone());
    let user_agent_event = state.record_agent_event_with_attachments(
        session_for_agent_log.id.clone(),
        session_for_agent_log
            .root_agent_id
            .clone()
            .unwrap_or_else(|| String::from("user")),
        "user",
        text.clone(),
        attachments.clone(),
    );
    if broadcast_live {
        state.broadcast(
            &json!({
                "type": "event",
                "kind": "message.send",
                "event": user_event.clone(),
                "agentEvent": user_agent_event.clone(),
            })
            .to_string(),
        );
    }
    if let Some(response) = run_procedural_system_command_direct(
        state,
        reference.clone(),
        &text,
        &attachments,
        &session_for_agent_log,
        &renamed_session,
        &user_event,
        &user_agent_event,
        broadcast_live,
    ) {
        return response;
    }
    if !state.config.auto_reply_enabled {
        return json!({
            "type": "event",
            "kind": "message.send",
            "reference": reference,
            "ok": true,
            "event": user_event,
            "agentEvent": user_agent_event,
            "session": renamed_session,
        });
    }

    let assistant = run_default_chat_turn(state, &prompt_text, requested_session);
    let response = json!({
        "type": "turn",
        "kind": "message.send",
        "reference": reference,
        "ok": assistant["ok"].as_bool().unwrap_or(false),
        "events": [user_event, assistant["event"].clone()],
        "agentEvents": [user_agent_event, assistant["agentEvent"].clone()],
        "session": renamed_session,
        "assistant": assistant,
    });
    if broadcast_live {
        state.broadcast(&response.to_string());
    }
    response
}

/// 把 `/link` 處理結果轉成網頁 composer 的回覆文字（markdown；對話視圖會渲染粗體/行內碼）。
fn link_outcome_web_reply(outcome: &crate::link_code::LinkOutcome) -> String {
    use crate::link_code::LinkOutcome;
    match outcome {
        LinkOutcome::NoDb => String::from("⚠️ 目前無法綁定（記憶系統未啟用）。"),
        LinkOutcome::Issued { code } => format!(
            "🔗 綁定碼：**{code}**\n\n到你想併入這個帳號的**另一個平台**私訊 bot，輸入：`%link {code}`\n（避開 `/` 斜線命令；5 分鐘內有效。）"
        ),
        LinkOutcome::Redeemed { .. } => {
            String::from("✅ 已綁定！這個身分已併入你的跨平台 principal，記憶與對話會共用。")
        }
        LinkOutcome::InvalidCode => {
            String::from("❌ 綁定碼無效或已過期，請在原本平台用 `%link` 重新產生一組。")
        }
        LinkOutcome::SameIdentity => {
            String::from("ℹ️ 這組碼是你在這個身分產生的，請到**另一個平台**輸入它才能合併。")
        }
    }
}

fn run_procedural_system_command_direct(
    state: &AppState,
    reference: Option<String>,
    text: &str,
    attachments: &[Value],
    session: &Session,
    renamed_session: &Option<Session>,
    user_event: &crate::state::Event,
    user_agent_event: &crate::state::AgentEvent,
    broadcast_live: bool,
) -> Option<Value> {
    let command = procedural_system_command(text, attachments)?;
    match command {
        ProceduralSystemCommand::StatusOverview => Some(procedural_status_response(
            state,
            reference,
            session,
            renamed_session,
            user_event,
            user_agent_event,
            broadcast_live,
        )),
        ProceduralSystemCommand::RestartAll => {
            let agent_id = session
                .root_agent_id
                .clone()
                .unwrap_or_else(|| String::from(crate::registry::SYSTEM_BUTLER_ID));
            match crate::backend_handoff::spawn_all_restart_script(&state.runtime_root, 1) {
                Ok(log_path) => {
                    let event = state.record_assistant_event(format!(
                        "系統已直接接手固定命令，不送 LLM 判斷：`cmd /c restart-all.bat`。\n\n延遲：1 秒\nLog：{}",
                        log_path.display()
                    ));
                    let agent_event = state.record_agent_event(
                        session.id.clone(),
                        agent_id,
                        "message",
                        event.text.clone(),
                    );
                    let response = json!({
                        "type": "turn",
                        "kind": "message.send",
                        "reference": reference,
                        "ok": true,
                        "events": [user_event.clone(), event.clone()],
                        "agentEvents": [user_agent_event.clone(), agent_event.clone()],
                        "session": renamed_session,
                        "assistant": {
                            "ok": true,
                            "provider": "system",
                            "session": session,
                            "event": event,
                            "agentEvent": agent_event,
                            "proceduralCommand": "restartAll",
                        },
                    });
                    if broadcast_live {
                        state.broadcast(&response.to_string());
                    }
                    Some(response)
                }
                Err(error) => {
                    let event = state.record_error_event(error.clone());
                    let agent_event =
                        state.record_agent_event(session.id.clone(), agent_id, "error", error);
                    let response = json!({
                        "type": "turn",
                        "kind": "message.send",
                        "reference": reference,
                        "ok": false,
                        "events": [user_event.clone(), event.clone()],
                        "agentEvents": [user_agent_event.clone(), agent_event.clone()],
                        "session": renamed_session,
                        "assistant": {
                            "ok": false,
                            "provider": "system",
                            "session": session,
                            "event": event,
                            "agentEvent": agent_event,
                            "proceduralCommand": "restartAll",
                            "error": agent_event.text,
                        },
                    });
                    if broadcast_live {
                        state.broadcast(&response.to_string());
                    }
                    Some(response)
                }
            }
        }
    }
}

fn procedural_status_response(
    state: &AppState,
    reference: Option<String>,
    session: &Session,
    renamed_session: &Option<Session>,
    user_event: &crate::state::Event,
    user_agent_event: &crate::state::AgentEvent,
    broadcast_live: bool,
) -> Value {
    let agent_id = session
        .root_agent_id
        .clone()
        .unwrap_or_else(|| String::from(crate::registry::SYSTEM_BUTLER_ID));
    let message = crate::system_status::render_text(state);
    let event = state.record_assistant_event(message);
    let agent_event =
        state.record_agent_event(session.id.clone(), agent_id, "message", event.text.clone());
    let response = json!({
        "type": "turn",
        "kind": "message.send",
        "reference": reference,
        "ok": true,
        "events": [user_event.clone(), event.clone()],
        "agentEvents": [user_agent_event.clone(), agent_event.clone()],
        "session": renamed_session,
        "assistant": {
            "ok": true,
            "provider": "system",
            "session": session,
            "event": event,
            "agentEvent": agent_event,
            "proceduralCommand": "systemStatus",
        },
    });
    if broadcast_live {
        state.broadcast(&response.to_string());
    }
    response
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProceduralSystemCommand {
    StatusOverview,
    RestartAll,
}

fn procedural_system_command(text: &str, attachments: &[Value]) -> Option<ProceduralSystemCommand> {
    if !attachments.is_empty() {
        return None;
    }
    let compact = text
        .trim()
        .trim_matches(['`', '"', '\'', '。', '，', ',', '.', '！', '!', '？', '?'])
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    if matches!(
        compact.as_str(),
        "現在clitalk怎樣" | "clitalk狀態" | "系統狀態" | "狀態總覽" | "clitalkstatus"
    ) {
        return Some(ProceduralSystemCommand::StatusOverview);
    }
    let normalized = text
        .trim()
        .trim_matches(['`', '"', '\'', '。', '.', '！', '!'])
        .to_ascii_lowercase()
        .replace('　', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    match normalized.as_str() {
        "全部重啟"
        | "全部重啟.bat"
        | "cmd 全部重啟.bat"
        | "cmd /c 全部重啟.bat"
        | "全系統重啟"
        | "重啟後端" => Some(ProceduralSystemCommand::RestartAll),
        _ => None,
    }
}

fn save_message_attachments(
    state: &AppState,
    attachments: &[MessageAttachmentPayload],
) -> Vec<Value> {
    attachments
        .iter()
        .filter_map(|attachment| save_message_attachment(state, attachment))
        .collect()
}

fn save_message_attachment(
    state: &AppState,
    attachment: &MessageAttachmentPayload,
) -> Option<Value> {
    let kind = clean_text(attachment.kind.clone().unwrap_or_default());
    let mime = clean_text(attachment.mime.clone().unwrap_or_default());
    let name = clean_attachment_name(attachment.name.as_deref().unwrap_or("attachment"));
    let size = attachment.size.unwrap_or(0);
    let mut local_path = None;

    if kind == "image" {
        if let Some(data_url) = attachment.data_url.as_deref() {
            if let Some(bytes) = decode_data_url(data_url) {
                let dir = attachments_storage_dir(state);
                if fs::create_dir_all(&dir).is_ok() {
                    let id = clean_attachment_name(
                        attachment
                            .id
                            .as_deref()
                            .unwrap_or("image")
                            .trim_start_matches("att_"),
                    );
                    let path = dir.join(format!("{}-{}", id, name));
                    if fs::write(&path, bytes).is_ok() {
                        local_path = Some(path.display().to_string());
                    }
                }
            }
        }
    }

    Some(json!({
        "id": attachment.id.clone().unwrap_or_default(),
        "name": name,
        "mime": mime,
        "size": size,
        "kind": kind,
        "dataUrl": attachment.data_url.clone().unwrap_or_default(),
        "localPath": local_path,
    }))
}

/// 網頁附件與入站（Discord／Telegram）附件共用的落地目錄：`{data_dir}/attachments`
/// （無 `data_dir` 時退回系統暫存目錄）。
fn attachments_storage_dir(state: &AppState) -> PathBuf {
    state
        .config
        .data_dir
        .clone()
        .unwrap_or_else(|| std::env::temp_dir().join("clitalk-rust"))
        .join("attachments")
}

pub(crate) const INBOUND_ATTACHMENT_MAX_COUNT: usize = 5;
pub(crate) const INBOUND_ATTACHMENT_MAX_BYTES: u64 = 20 * 1024 * 1024;
pub(crate) const INBOUND_ATTACHMENT_TIMEOUT_SECS: u64 = 10;

/// 附件下載失敗或超過護欄上限時，附加到訊息文字的繁中提示。
fn attachment_failure_note(name: &str) -> String {
    format!("［附件「{name}」下載失敗/超過大小上限，未能提供給 agent］")
}

/// 把已下載的位元組存成本機檔案。`source`（如 "discord"/"telegram"）只用於檔名前綴。
fn save_inbound_attachment(
    state: &AppState,
    source: &str,
    filename: &str,
    bytes: &[u8],
) -> Result<PathBuf, String> {
    let dir = attachments_storage_dir(state);
    fs::create_dir_all(&dir).map_err(|err| format!("無法建立附件目錄：{err}"))?;
    let unique = inbound_attachment_unique_id(source);
    let name = clean_attachment_name(filename);
    let path = dir.join(format!("{unique}-{name}"));
    fs::write(&path, bytes).map_err(|err| format!("無法寫入附件檔案：{err}"))?;
    Ok(path)
}

/// 產生不重複的檔名前綴（來源＋毫秒時間戳＋流水號），避免同名附件互相覆蓋。
fn inbound_attachment_unique_id(source: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    clean_attachment_name(&format!("{source}-{millis}-{seq}"))
}

/// 一筆待處理的入站附件請求（下載前）：檔名＋（若平台有提供）宣告大小。
pub(crate) struct InboundAttachmentRequest {
    pub(crate) filename: String,
    pub(crate) declared_size: Option<u64>,
}

/// 一筆入站附件的處理結果：成功給本機路徑；失敗給要附加到訊息文字的繁中提示。
pub(crate) struct InboundAttachmentResult {
    pub(crate) filename: String,
    pub(crate) local_path: Option<PathBuf>,
    pub(crate) failure_note: Option<String>,
}

/// 處理一批入站附件：套用數量與大小上限，上限內的才呼叫 `download(index, request)` 取位元組並落地存檔。
/// `index` 是附件在這批裡的順序。
pub(crate) fn process_inbound_attachments<F>(
    state: &AppState,
    source: &str,
    requests: &[InboundAttachmentRequest],
    mut download: F,
) -> Vec<InboundAttachmentResult>
where
    F: FnMut(usize, &InboundAttachmentRequest) -> Result<Vec<u8>, String>,
{
    requests
        .iter()
        .enumerate()
        .map(|(index, request)| {
            if index >= INBOUND_ATTACHMENT_MAX_COUNT {
                return InboundAttachmentResult {
                    filename: request.filename.clone(),
                    local_path: None,
                    failure_note: Some(attachment_failure_note(&request.filename)),
                };
            }
            if request
                .declared_size
                .map(|size| size > INBOUND_ATTACHMENT_MAX_BYTES)
                .unwrap_or(false)
            {
                return InboundAttachmentResult {
                    filename: request.filename.clone(),
                    local_path: None,
                    failure_note: Some(attachment_failure_note(&request.filename)),
                };
            }
            match download(index, request) {
                Ok(bytes) if bytes.len() as u64 <= INBOUND_ATTACHMENT_MAX_BYTES => {
                    match save_inbound_attachment(state, source, &request.filename, &bytes) {
                        Ok(path) => InboundAttachmentResult {
                            filename: request.filename.clone(),
                            local_path: Some(path),
                            failure_note: None,
                        },
                        Err(_) => InboundAttachmentResult {
                            filename: request.filename.clone(),
                            local_path: None,
                            failure_note: Some(attachment_failure_note(&request.filename)),
                        },
                    }
                }
                _ => InboundAttachmentResult {
                    filename: request.filename.clone(),
                    local_path: None,
                    failure_note: Some(attachment_failure_note(&request.filename)),
                },
            }
        })
        .collect()
}

/// 下載一個 URL 的位元組，帶逾時與大小上限（超過上限回 `Err`）。
pub(crate) fn download_url_bytes(url: &str) -> Result<Vec<u8>, String> {
    let agent = ureq::builder()
        .timeout(std::time::Duration::from_secs(
            INBOUND_ATTACHMENT_TIMEOUT_SECS,
        ))
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|err| format!("附件下載失敗：{err}"))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(INBOUND_ATTACHMENT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("附件讀取失敗：{err}"))?;
    if bytes.len() as u64 > INBOUND_ATTACHMENT_MAX_BYTES {
        return Err(String::from("附件超過大小上限"));
    }
    Ok(bytes)
}

/// 依副檔名猜附件種類（"image" 或 "file"），給 `append_attachment_prompt` 使用。
pub(super) fn infer_attachment_kind_from_filename(filename: &str) -> &'static str {
    const IMAGE_EXTS: [&str; 6] = ["jpg", "jpeg", "png", "gif", "webp", "bmp"];
    let lower = filename.to_ascii_lowercase();
    if IMAGE_EXTS
        .iter()
        .any(|ext| lower.ends_with(&format!(".{ext}")))
    {
        "image"
    } else {
        "file"
    }
}

/// 把平台入站的 `{filename, localPath}` 附件轉成 `append_attachment_prompt` 使用的 Value
/// 陣列（欄位：name/mime/size/kind/localPath）。
pub(super) fn platform_attachment_prompt_values(
    attachments: &[InboundAttachmentPayload],
) -> Vec<Value> {
    attachments
        .iter()
        .map(|attachment| {
            json!({
                "name": attachment.filename,
                "mime": "",
                "size": 0,
                "kind": infer_attachment_kind_from_filename(&attachment.filename),
                "localPath": attachment.local_path,
            })
        })
        .collect()
}

pub(super) fn append_attachment_prompt(text: &str, attachments: &[Value]) -> String {
    if attachments.is_empty() {
        return text.to_string();
    }
    let mut prompt = String::from(text);
    prompt.push_str("\n\n---\nAttachments:");
    for (index, attachment) in attachments.iter().enumerate() {
        let name = attachment["name"].as_str().unwrap_or("attachment");
        let mime = attachment["mime"].as_str().unwrap_or("file");
        let size = attachment["size"].as_u64().unwrap_or(0);
        prompt.push_str(&format!(
            "\n[{}] {} ({}, {} bytes)",
            index + 1,
            name,
            mime,
            size
        ));
        if let Some(path) = attachment["localPath"]
            .as_str()
            .filter(|value| !value.is_empty())
        {
            prompt.push_str(&format!("\nLocal file path: {}", path));
            if attachment["kind"].as_str() == Some("image") {
                prompt.push_str(
                    "\nThis is an attached image the user just sent. Use your Read tool on this \
                     local file path NOW to view the image, then respond about it — do not wait \
                     to be asked.",
                );
            }
        } else if attachment["kind"].as_str() == Some("image") {
            prompt.push_str(
                "\nThe user attached an image but it could not be saved to a local file, so it \
                 cannot be viewed this turn. Tell the user the image did not come through and ask \
                 them to resend it.",
            );
        }
    }
    prompt
}

fn decode_data_url(data_url: &str) -> Option<Vec<u8>> {
    let (_, encoded) = data_url.split_once(',')?;
    STANDARD.decode(encoded.trim()).ok()
}

fn clean_attachment_name(name: &str) -> String {
    let cleaned = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        String::from("attachment")
    } else {
        trimmed.chars().take(96).collect()
    }
}

/// Check quota/session state before writing the user's message into history.
pub(super) fn preflight_message(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let input = serde_json::from_value::<MessageSendPayload>(payload).ok();
    let session = input
        .and_then(|payload| payload.session_id)
        .map(clean_text)
        .filter(|session_id| !session_id.is_empty())
        .and_then(|session_id| state.registry.find_session(&session_id))
        .map(|session| active_session_for_turn(state, &session))
        .unwrap_or_else(|| state.registry.ensure_active_butler_session());
    let session = active_session_for_turn(state, &session);
    let provider_usage = crate::provider_usage::snapshot(state, false).to_value();

    json!({
        "type": "ack",
        "kind": "message.preflight",
        "reference": reference,
        "ok": true,
        "blocked": false,
        "switched": false,
        "session": session,
        "providerUsage": provider_usage,
    })
}

fn active_session_for_turn(state: &AppState, session: &Session) -> Session {
    let active = if session.status != SessionStatus::Archived {
        state
            .registry
            .find_session(&session.id)
            .unwrap_or_else(|| session.clone())
    } else {
        state
            .registry
            .list_sessions(false)
            .into_iter()
            .filter(|candidate| {
                candidate.status == SessionStatus::Active
                    && candidate.kind == session.kind
                    && candidate.root_agent_id == session.root_agent_id
                    && candidate.subsystem == session.subsystem
                    && candidate.name == session.name
                    && candidate.cwd == session.cwd
            })
            .max_by_key(|candidate| candidate.created_at)
            .or_else(|| {
                session
                    .root_agent_id
                    .as_deref()
                    .and_then(|root| state.registry.ensure_butler_session(root))
            })
            .or_else(|| {
                if session.kind == SessionKind::Butler {
                    Some(state.registry.ensure_active_butler_session())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| session.clone())
    };
    if active.source_id.is_some() || active.status == SessionStatus::Archived {
        return active;
    }
    let sources = state.registry.llm_sources_state();
    let provider_id = match active.provider {
        Provider::Claude => crate::llm_sources::SYSTEM_CLAUDE_ID,
        Provider::Codex => crate::llm_sources::SYSTEM_CODEX_ID,
    };
    let source_id = crate::llm_sources::effective_default(&sources, provider_id);
    if active.provider_session_id.is_some() {
        state.stream_json_manager.reset(&active.id);
    }
    match state
        .registry
        .bind_legacy_session_source(&active.id, active.provider.clone(), source_id)
    {
        Ok(bound) => {
            if bound.id != active.id
                && let Some(target) = state.session_delivery_target(&active.id)
            {
                state.record_session_delivery_target(&bound.id, target);
            }
            bound
        }
        Err(err) => {
            state.record_system_event(format!(
                "Failed to bind legacy session {} to a CLI source: {err}",
                active.id
            ));
            active
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChatAvailabilityCode {
    AllSourcesExhausted,
    NoAvailableSource,
}

impl ChatAvailabilityCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::AllSourcesExhausted => "all_sources_exhausted",
            Self::NoAvailableSource => "no_available_source",
        }
    }

    fn user_message(self) -> &'static str {
        match self {
            Self::AllSourcesExhausted => {
                "CLAUDECODE / CODEX 的可用來源使用量已滿，請等額度恢復後再試。"
            }
            Self::NoAvailableSource => {
                "目前沒有可用的 CLAUDECODE / CODEX CLI 來源，請檢查登入與設定。"
            }
        }
    }
}

#[cfg(test)]
fn route_session_for_turn(
    state: &AppState,
    session: &Session,
) -> Result<(Session, bool), ChatAvailabilityCode> {
    route_session_excluding(state, session, &[])
}

fn route_session_excluding(
    state: &AppState,
    session: &Session,
    excluded: &[String],
) -> Result<(Session, bool), ChatAvailabilityCode> {
    if !state.config.provider_failover_enabled {
        return Ok((session.clone(), false));
    }
    let sources = state.registry.llm_sources_state();
    let candidates: Vec<_> = crate::provider_failover::source_candidates(&sources)
        .into_iter()
        .filter(|candidate| !excluded.contains(&candidate.source_id))
        .collect();
    if candidates.is_empty() && !excluded.is_empty() {
        return Err(ChatAvailabilityCode::AllSourcesExhausted);
    }
    let preferred_provider = session
        .root_agent_id
        .as_deref()
        .and_then(|agent_id| state.registry.find_butler(agent_id))
        .map(|butler| butler.provider)
        .or_else(|| parse_provider(&state.config.default_provider))
        .unwrap_or_else(|| session.provider.clone());
    let decision = crate::provider_failover::route_next(&crate::provider_failover::RouteInput {
        preferred_provider,
        current_source_id: session.source_id.clone(),
        candidates,
        normalized_order: crate::llm_sources::normalized_fallback_order(&sources),
        failover: state.provider_failover.snapshot(),
    });
    match decision {
        crate::provider_failover::RouteDecision::Use { .. } => Ok((session.clone(), false)),
        crate::provider_failover::RouteDecision::SwitchRequired {
            provider,
            source_id,
        } => {
            state.stream_json_manager.reset(&session.id);
            let sibling = state
                .registry
                .create_failover_sibling_session(&session.id, provider, source_id)
                .map_err(|err| {
                    state.record_system_event(format!(
                        "Failed to create failover sibling for {}: {err}",
                        session.id
                    ));
                    ChatAvailabilityCode::NoAvailableSource
                })?;
            if let Some(target) = state.session_delivery_target(&session.id) {
                state.record_session_delivery_target(&sibling.id, target);
            }
            if sibling.provider != session.provider {
                let name = match sibling.provider {
                    Provider::Claude => "Claude",
                    Provider::Codex => "Codex",
                };
                let notice = state.record_agent_event(
                    &sibling.id,
                    sibling.root_agent_id.as_deref().unwrap_or("system"),
                    "provider_switch",
                    format!("已切換至 {name}"),
                );
                state.broadcast(
                    &json!({"type":"event", "kind":"session.cli_switched",
                    "session": sibling, "agentEvent": notice})
                    .to_string(),
                );
            }
            Ok((sibling, true))
        }
        crate::provider_failover::RouteDecision::AllSourcesExhausted => {
            Err(ChatAvailabilityCode::AllSourcesExhausted)
        }
        crate::provider_failover::RouteDecision::NoAvailableSource => {
            Err(ChatAvailabilityCode::NoAvailableSource)
        }
    }
}

fn availability_response(state: &AppState, session: Session, code: ChatAvailabilityCode) -> Value {
    let text = code.user_message();
    let event = state.record_system_event(text);
    let agent_event = state.record_agent_event(
        session.id.clone(),
        session
            .root_agent_id
            .clone()
            .unwrap_or_else(|| String::from("adapter")),
        "status",
        text,
    );
    json!({
        "ok": false,
        "provider": provider_name(&session.provider),
        "session": session,
        "event": event,
        "agentEvent": agent_event,
        "availabilityCode": code.as_str(),
        "error": text,
    })
}

fn quota_failover_response(
    state: &AppState,
    session: &Session,
    text: &str,
    failure: &crate::adapters::ProviderTurnFailure,
    pending_id: Option<&str>,
) -> Option<Value> {
    let detail = &failure.detail;
    if !crate::provider_failover::fails_over_to_next_source(detail, None) {
        return None;
    }
    if !state.config.provider_failover_enabled {
        return None;
    }
    let target = state.session_delivery_target(&session.id).map(|target| {
        crate::pending_failover::PendingDeliveryTarget {
            platform: match target.platform {
                crate::state::DeliverPlatform::Discord => "discord",
                crate::state::DeliverPlatform::Telegram => "telegram",
            }
            .into(),
            chat_id: target.chat_id,
        }
    });
    let pending =
        match state
            .pending_failover
            .record_failure(crate::pending_failover::PendingFailureInput {
                existing_turn_id: pending_id.map(str::to_string),
                session: session.clone(),
                user_text: text.into(),
                delivery_target: target,
                had_tool_activity: failure.had_tool_activity,
                had_effective_output: failure.had_effective_output,
                error: detail.clone(),
            }) {
            Ok(row) => row,
            Err(error) => {
                state.record_system_event(format!("無法保存待接續訊息：{error}"));
                return Some(pending_confirmation_response(
                    state,
                    session.clone(),
                    "無法保存待接續訊息，請重新送出。",
                ));
            }
        };
    let source_id = session
        .source_id
        .as_deref()
        .unwrap_or(match session.provider {
            Provider::Claude => crate::llm_sources::SYSTEM_CLAUDE_ID,
            Provider::Codex => crate::llm_sources::SYSTEM_CODEX_ID,
        });
    crate::provider_guard::handle_source_failure(state, &session.provider, source_id, detail, None);
    if pending.attempt_count >= 8 {
        let _ = state
            .pending_failover
            .require_confirmation(&pending.id, "自動接續已達重試上限");
        return Some(pending_confirmation_response(
            state,
            session.clone(),
            "自動接續已達上限，訊息已保留，請確認後重新送出。",
        ));
    }
    Some(
        match route_session_excluding(state, session, &pending.attempted_source_ids) {
            Ok((next, _)) => {
                if let Err(error) = state.pending_failover.bind_session(&pending.id, &next.id) {
                    return Some(pending_confirmation_response(
                        state,
                        next,
                        &format!("無法保存接續狀態：{error}"),
                    ));
                }
                if pending.had_tool_activity || pending.had_effective_output {
                    pending_confirmation_response(
                        state,
                        next,
                        "來源已切換，但上一回合可能已執行工具或產生內容，訊息已保留，請確認後重新送出。",
                    )
                } else {
                    match state.pending_failover.claim_safe(&pending.id, &next.id) {
                        Ok(Some(claimed)) => resume_pending_turn(state, claimed, next),
                        _ => pending_confirmation_response(
                            state,
                            next,
                            "訊息已保留，請確認附件與執行狀態後重新送出。",
                        ),
                    }
                }
            }
            Err(code) => {
                let _ = state.pending_failover.mark_exhausted(&pending.id);
                availability_response(state, session.clone(), code)
            }
        },
    )
}

fn pending_confirmation_response(state: &AppState, session: Session, text: &str) -> Value {
    let event = state.record_system_event(text);
    let agent_event = state.record_agent_event(
        &session.id,
        session.root_agent_id.as_deref().unwrap_or("adapter"),
        "status",
        text,
    );
    json!({"ok": false, "session": session, "event": event, "agentEvent": agent_event,
        "availabilityCode": "pending_confirmation_required", "error": text})
}

fn pending_delivery_target(
    state: &AppState,
    session_id: &str,
) -> Option<crate::pending_failover::PendingDeliveryTarget> {
    state.session_delivery_target(session_id).map(|target| {
        crate::pending_failover::PendingDeliveryTarget {
            platform: match target.platform {
                crate::state::DeliverPlatform::Discord => "discord",
                crate::state::DeliverPlatform::Telegram => "telegram",
            }
            .into(),
            chat_id: target.chat_id,
        }
    })
}

fn resume_pending_turn(
    state: &AppState,
    pending: crate::pending_failover::PendingFailoverTurn,
    session: Session,
) -> Value {
    let result =
        run_default_chat_turn_inner(state, &pending.user_text, Some(session), Some(&pending.id));
    let updated = state
        .pending_failover
        .snapshot()
        .into_iter()
        .find(|r| r.id == pending.id);
    if result["ok"].as_bool() == Some(true) {
        if let Err(error) = state.pending_failover.mark_completed(&pending.id) {
            state.record_system_event(format!("無法保存接續完成狀態：{error}"));
        }
    } else if updated
        .is_some_and(|r| r.status == crate::pending_failover::PendingTurnStatus::Replaying)
    {
        let _ = state
            .pending_failover
            .require_confirmation(&pending.id, "接續執行未完成，請確認後重新送出。");
    }
    result
}

pub(crate) fn resume_recoverable_pending_turns(state: &Arc<AppState>, limit: usize) -> usize {
    resume_recoverable_pending_turns_with(state, limit, resume_pending_turn)
}

fn resume_recoverable_pending_turns_with(
    state: &AppState,
    limit: usize,
    mut execute: impl FnMut(&AppState, crate::pending_failover::PendingFailoverTurn, Session) -> Value,
) -> usize {
    if !state.config.provider_failover_enabled {
        return 0;
    }
    let mut resumed = 0;
    for pending in state.pending_failover.recoverable_snapshot(limit.min(8)) {
        let Some(session) = state.registry.find_session(&pending.active_session_id) else {
            continue;
        };
        let session = active_session_for_turn(state, &session);
        if crate::pending_failover::session_lineage_key(&session) != pending.lineage_key {
            continue;
        }
        let lock = state.pending_turn_lock(&pending.lineage_key);
        let Ok(_guard) = lock.try_lock() else {
            continue;
        };
        if state.active_turn_session_ids().contains(&session.id) {
            continue;
        }
        let Ok((next, _)) = route_session_excluding(state, &session, &pending.attempted_source_ids)
        else {
            continue;
        };
        if state
            .pending_failover
            .bind_session(&pending.id, &next.id)
            .is_err()
        {
            continue;
        }
        let Ok(Some(claimed)) = state.pending_failover.claim_safe(&pending.id, &next.id) else {
            continue;
        };
        if let Some(target) = &claimed.delivery_target {
            let platform = match target.platform.as_str() {
                "discord" => crate::state::DeliverPlatform::Discord,
                "telegram" => crate::state::DeliverPlatform::Telegram,
                _ => continue,
            };
            state.record_session_delivery_target(
                &next.id,
                crate::state::DeliverTarget {
                    platform,
                    chat_id: target.chat_id.clone(),
                },
            );
        }
        let response = execute(state, claimed.clone(), next);
        if response["ok"] == true {
            let _ = state.pending_failover.mark_completed(&claimed.id);
            if let Some(target) = &claimed.delivery_target {
                let text = response["event"]["text"].as_str().unwrap_or_default();
                let delivered = match target.platform.as_str() {
                    "discord" => state
                        .send_to_discord_channel_with_attachments(&target.chat_id, text, vec![])
                        .map(|_| ()),
                    "telegram" => state
                        .send_to_telegram_chat(&target.chat_id, text)
                        .map(|_| ()),
                    _ => Err("unknown delivery platform".into()),
                };
                if let Err(error) = delivered {
                    state.record_system_event(format!("接續回覆投遞失敗（結果已保存）：{error}"));
                }
            }
        }
        state.broadcast(
            &json!({"type": "turn", "kind": "message.send", "ok": response["ok"],
            "events": [response["event"]], "agentEvents": [response["agentEvent"]],
            "assistant": response, "session": response["session"]})
            .to_string(),
        );
        resumed += 1;
    }
    resumed
}

pub(super) fn stop_message(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let input = serde_json::from_value::<MessageSendPayload>(payload).ok();
    let session_id = input
        .and_then(|payload| payload.session_id)
        .map(clean_text)
        .filter(|value| !value.is_empty());
    let stopped = state.cancel_turn(session_id.as_deref());
    let mut agent_event = None;
    if stopped {
        if let Some(session_id) = &session_id {
            let stopped_text = "已停止回覆";
            agent_event =
                Some(state.record_agent_event(session_id.clone(), "adapter", "done", stopped_text));
            state.broadcast(
                &json!({
                    "type": "status",
                    "status": {
                        "sessionId": session_id,
                        "agentId": "adapter",
                        "kind": "done",
                        "text": stopped_text,
                        "done": true,
                    },
                })
                .to_string(),
            );
        }
        state.record_system_event("provider turn stop requested");
    }
    json!({
        "type": "ack",
        "kind": "message.stop",
        "reference": reference,
        "ok": true,
        "stopped": stopped,
        "sessionId": session_id,
        "agentEvent": agent_event,
    })
}

/// `session.freshReset`：把某 session 換成乾淨的新對話。流程：① drain 當前回合並背景萃取進記憶
/// ② 清 `provider_session_id` ③ 標記下次 spawn 開全新對話 ④ 殺常駐行程。`sessionId` 必填。
pub(super) fn fresh_reset_session(
    state: std::sync::Arc<AppState>,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Some(session_id) = payload
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.trim().is_empty())
    else {
        return error_response(reference, "sessionId is required");
    };
    if state.registry.find_session(&session_id).is_none() {
        return error_response(reference, "session not found");
    }
    let turns = state.stream_json_manager.drain_recent_turns(&session_id);
    let distilled = turns.len();
    if !turns.is_empty() {
        let st = std::sync::Arc::clone(&state);
        let sid = session_id.clone();
        std::thread::spawn(move || crate::stream_json_host::distill_turns(&st, &sid, turns));
    }
    crate::stream_json_host::cut_resume_chain(&state, &session_id);
    state.stream_json_manager.reset(&session_id);
    state.record_system_event(format!(
        "session.freshReset：{session_id}（萃取 {distilled} 回合進記憶、清 resume、下次開全新對話）"
    ));
    json!({
        "type": "ack",
        "kind": "session.freshReset",
        "reference": reference,
        "ok": true,
        "sessionId": session_id,
        "distilledTurns": distilled,
        "note": "next turn opens a fresh conversation; context recovered via memory + TALK.md",
    })
}

fn chat_provider(session: &Session) -> Provider {
    session.provider.clone()
}

pub(super) fn run_default_chat_turn(
    state: &AppState,
    text: &str,
    requested_session: Option<Session>,
) -> Value {
    let initial = requested_session
        .clone()
        .unwrap_or_else(|| state.registry.ensure_active_butler_session());
    let session = active_session_for_turn(state, &initial);
    let lock = state.pending_turn_lock(&crate::pending_failover::session_lineage_key(&session));
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    {
        let _ = state.pending_failover.supersede_matching(
            &crate::pending_failover::session_lineage_key(&session),
            text,
        );
    }
    run_default_chat_turn_inner(state, text, Some(session), None)
}

fn run_default_chat_turn_inner(
    state: &AppState,
    text: &str,
    requested_session: Option<Session>,
    pending_id: Option<&str>,
) -> Value {
    let session = requested_session
        .map(|session| active_session_for_turn(state, &session))
        .unwrap_or_else(|| state.registry.ensure_active_butler_session());
    let session = active_session_for_turn(state, &session);
    let excluded = pending_id
        .and_then(|id| {
            state
                .pending_failover
                .snapshot()
                .into_iter()
                .find(|r| r.id == id)
        })
        .map(|r| r.attempted_source_ids)
        .unwrap_or_default();
    let session = match route_session_excluding(state, &session, &excluded) {
        Ok((session, _)) => session,
        Err(code) => {
            if pending_id.is_none() {
                let _ = state
                    .pending_failover
                    .record_failure(crate::pending_failover::PendingFailureInput {
                        existing_turn_id: None,
                        session: session.clone(),
                        user_text: text.into(),
                        delivery_target: pending_delivery_target(state, &session.id),
                        had_tool_activity: false,
                        had_effective_output: false,
                        error: code.user_message().into(),
                    })
                    .and_then(|r| state.pending_failover.mark_exhausted(&r.id));
            }
            return availability_response(state, session, code);
        }
    };
    let provider = chat_provider(&session);
    let status_agent_id = session
        .root_agent_id
        .clone()
        .unwrap_or_else(|| String::from("adapter"));
    broadcast_chat_status(state, &session, &status_agent_id, "thinking", "思考中");
    let context_prompt = prompt_user_with_session_context(state, &session, text);
    let (memory_prompt, _) = inject_memory_for_turn(state, &session, &context_prompt);
    let prompt = AdapterPrompt {
        system_prompt: Some(resolve_session_system_prompt(state, &session)),
        user_prompt: memory_prompt,
    };
    let session_butler = session
        .root_agent_id
        .as_deref()
        .and_then(|agent_id| state.registry.find_butler(agent_id));
    let agent_identity = session
        .root_agent_id
        .as_deref()
        .and_then(crate::memory_runtime::identity_key_for_agent);
    let profile = match build_adapter_profile(
        state,
        &provider,
        session_butler.as_ref(),
        agent_identity.as_deref(),
        false,
        Some(session.id.as_str()),
    ) {
        Ok(mut profile) => {
            if provider == Provider::Claude
                && let Some(agent_id) = session.root_agent_id.as_deref()
                && agent_id.starts_with("discord_user_")
            {
                profile.model = Some(String::from(crate::site_settings::default_model()));
            }
            if let Some(model) = state
                .registry
                .session_model(&session.id)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
            {
                profile.model = Some(model);
            }
            Some(profile)
        }
        Err(err) => {
            let message = format!("adapter profile failed: {err}");
            let event = state.record_error_event(message.clone());
            let agent_event = record_session_error_event(state, &session, message);
            return json!({
                "ok": false,
                "provider": provider_name(&provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "error": err.to_string(),
            });
        }
    };
    let routes_to_terminal = session
        .root_agent_id
        .as_deref()
        .map(|id| id.starts_with("discord_user_"))
        .unwrap_or(false)
        || session
            .provider_session_id
            .as_deref()
            .map(|id| !id.trim().is_empty())
            .unwrap_or(false)
        || session
            .root_agent_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .and_then(|id| state.registry.find_butler(id))
            .is_some();
    if provider == Provider::Claude
        && state.config.terminal_agents_enabled
        && routes_to_terminal
        && let Some(result) = try_terminal_turn(state, &session, &provider, text, pending_id)
    {
        return result;
    }
    let turn_cwd = crate::session_spawn::compute_session_cwd(state, &session);
    let resume_session = session
        .provider_session_id
        .clone()
        .filter(|id| !id.trim().is_empty());
    let mut command = turn_command_from_parts_with_profile(
        &provider,
        prompt,
        Some(turn_cwd),
        resume_session,
        profile.as_ref(),
    );
    let llm_sources = state.registry.llm_sources_state();
    let runtime_env = match session.source_id.as_deref() {
        Some(source_id) => crate::llm_sources::provider_runtime_env_for_source(
            &llm_sources,
            &provider,
            source_id,
            state.config.data_dir.as_deref(),
        ),
        None => crate::llm_sources::provider_runtime_env(
            &llm_sources,
            &provider,
            state.config.data_dir.as_deref(),
        ),
    };
    command.env = match runtime_env {
        Ok(mut env) => {
            env.extend(crate::headless_guard::python_env(
                state.config.data_dir.as_deref(),
            ));
            env
        }
        Err(err) => {
            let message = format!("provider runtime failed: {err}");
            let event = state.record_error_event(message.clone());
            let agent_event = record_session_error_event(state, &session, message);
            return json!({
                "ok": false,
                "provider": provider_name(&provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "error": err,
            });
        }
    };
    command.env_remove = match session.source_id.as_deref() {
        Some(source_id) => crate::llm_sources::provider_runtime_env_remove_for_source(
            &llm_sources,
            &provider,
            source_id,
        ),
        None => crate::llm_sources::provider_runtime_env_remove(&llm_sources, &provider),
    }
    .unwrap_or_default();
    if provider == Provider::Claude {
        state.spill_long_claude_args(&mut command.args);
    }
    let status_session_id = session.id.clone();
    let status_agent_id = session
        .root_agent_id
        .clone()
        .unwrap_or_else(|| String::from("adapter"));
    let mut last_label: Option<String> = None;
    let mut partial_text = String::new();
    let mut activity = crate::adapters::ProviderTurnFailure::default();
    let mut mcp_servers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let on_line = |line: &str| {
        activity.had_tool_activity |=
            crate::adapters::provider_line_has_tool_activity(&provider, line);
        activity.had_effective_output |=
            crate::adapters::provider_line_has_effective_output(&provider, line);
        let status = match provider {
            Provider::Claude => {
                if let Some(server) = crate::adapters::claude_stream_mcp_server(line) {
                    mcp_servers.insert(server);
                }
                if let Some(delta) = crate::adapters::claude_stream_text_delta(line) {
                    partial_text.push_str(&delta);
                    state.broadcast(
                        &json!({
                            "type": "agent.partial",
                            "sessionId": status_session_id,
                            "agentId": status_agent_id,
                            "text": partial_text,
                            "timestampMs": now_ms(),
                        })
                        .to_string(),
                    );
                }
                crate::adapters::claude_stream_status_label(line).map(|label| {
                    let kind =
                        crate::adapters::claude_stream_status_kind(line).unwrap_or("thinking");
                    (kind, label)
                })
            }
            Provider::Codex => {
                crate::adapters::codex_line_status(line).map(|label| ("tool", label))
            }
        };
        if let Some((kind, label)) = status {
            if last_label.as_deref() == Some(label.as_str()) {
                return;
            }
            let msg = json!({
                "type": "status",
                "status": {
                    "sessionId": status_session_id,
                    "agentId": status_agent_id,
                    "kind": kind,
                    "text": label,
                },
            });
            state.broadcast(&msg.to_string());
            if kind == "tool" {
                state.set_turn_status(&status_agent_id, &label);
            } else {
                state.clear_turn_status(&status_agent_id);
            }
            last_label = Some(label);
        }
    };
    let cancel = state.begin_turn(&session.id);
    let run_result = ProcessRunner::run_streaming_cancellable(
        ProcessRequest {
            program: command.program,
            args: command.args,
            cwd: command.cwd,
            timeout: Some(Duration::from_secs(
                state.config.provider_turn_timeout_seconds.clamp(30, 7200),
            )),
            env: command.env,
            stdin: command.stdin,
            env_remove: command.env_remove,
            env_clear: false,
        },
        Arc::clone(&cancel),
        on_line,
    );
    state.finish_turn(&session.id, &cancel);
    state.clear_turn_status(&status_agent_id);

    match run_result {
        Ok(result) if result.code == Some(0) => {
            match parse_turn_output(&provider, &result.stdout) {
                Ok(turn) => {
                    let updated_session =
                        turn.provider_session_id
                            .clone()
                            .and_then(|provider_session_id| {
                                state.registry.update_session_provider_session_id(
                                    &session.id,
                                    provider_session_id,
                                )
                            });
                    let event = state.record_assistant_event(turn.text);
                    let agent_event = state.record_agent_event(
                        session.id.clone(),
                        session
                            .root_agent_id
                            .clone()
                            .unwrap_or_else(|| String::from("adapter")),
                        "message",
                        event.text.clone(),
                    );
                    let skills: Vec<String> = mcp_servers
                        .iter()
                        .filter(|server| server.as_str() != "clitalk")
                        .cloned()
                        .collect();
                    json!({
                        "ok": true,
                        "provider": provider_name(&provider),
                        "session": updated_session.unwrap_or(session),
                        "event": event,
                        "agentEvent": agent_event,
                        "code": result.code,
                        "timedOut": result.timed_out,
                        "mcpServers": skills,
                    })
                }
                Err(err) => {
                    activity.detail = err.clone();
                    if let Some(response) =
                        quota_failover_response(state, &session, text, &activity, pending_id)
                    {
                        return response;
                    }
                    if should_retry_without_resume(&provider, &session, &err) {
                        if let Some(session) = state
                            .registry
                            .clear_session_provider_session_id(&session.id)
                        {
                            return run_default_chat_turn_inner(
                                state,
                                text,
                                Some(session),
                                pending_id,
                            );
                        }
                    }
                    crate::provider_guard::handle_source_failure(
                        state,
                        &provider,
                        session.source_id.as_deref().unwrap_or_default(),
                        &err,
                        None,
                    );
                    let safe_err = crate::provider_failover::redact_sensitive_detail(&err);
                    let message = format!(
                        "{} adapter parse failed: {}",
                        provider_name(&provider),
                        safe_err
                    );
                    let event = state.record_error_event(message.clone());
                    let agent_event = record_session_error_event(state, &session, message);
                    json!({
                        "ok": false,
                        "provider": provider_name(&provider),
                        "session": session,
                        "event": event,
                        "agentEvent": agent_event,
                        "code": result.code,
                        "timedOut": result.timed_out,
                        "error": safe_err,
                    })
                }
            }
        }
        Ok(result) if result.cancelled => {
            let stopped_text = "已停止回覆";
            let event = state.record_assistant_event(stopped_text);
            let agent_event = state.record_agent_event(
                session.id.clone(),
                session
                    .root_agent_id
                    .clone()
                    .unwrap_or_else(|| String::from("adapter")),
                "done",
                stopped_text,
            );
            json!({
                "ok": false,
                "provider": provider_name(&provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "code": result.code,
                "timedOut": result.timed_out,
                "cancelled": true,
                "error": "provider turn cancelled",
            })
        }
        Ok(result) => {
            if result.timed_out {
                if let Ok(turn) = parse_turn_output(&provider, &result.stdout) {
                    let partial = format!("回覆逾時，保留已收到的內容：\n\n{}", turn.text);
                    let event = state.record_assistant_event(partial);
                    let agent_event = state.record_agent_event(
                        session.id.clone(),
                        session
                            .root_agent_id
                            .clone()
                            .unwrap_or_else(|| String::from("adapter")),
                        "message",
                        event.text.clone(),
                    );
                    return json!({
                        "ok": false,
                        "provider": provider_name(&provider),
                        "session": session,
                        "event": event,
                        "agentEvent": agent_event,
                        "code": result.code,
                        "timedOut": true,
                        "partial": true,
                        "error": "provider turn timed out after partial output",
                    });
                }
            }
            let detail = if result.timed_out {
                String::from("provider turn timed out")
            } else {
                let stderr = result.stderr.trim();
                let stdout = result.stdout.trim();
                if !stderr.is_empty() {
                    stderr.to_string()
                } else if !stdout.is_empty() {
                    stdout.to_string()
                } else {
                    format!("provider exited with code {:?}", result.code)
                }
            };
            activity.detail = detail.clone();
            if let Some(response) =
                quota_failover_response(state, &session, text, &activity, pending_id)
            {
                return response;
            }
            if should_retry_without_resume(&provider, &session, &detail) {
                if let Some(session) = state
                    .registry
                    .clear_session_provider_session_id(&session.id)
                {
                    return run_default_chat_turn_inner(state, text, Some(session), pending_id);
                }
            }
            crate::provider_guard::handle_source_failure(
                state,
                &provider,
                session.source_id.as_deref().unwrap_or_default(),
                &detail,
                None,
            );
            let safe_detail = crate::provider_failover::redact_sensitive_detail(&detail);
            let message = format!(
                "{} adapter failed: {}",
                provider_name(&provider),
                safe_detail
            );
            let event = state.record_error_event(message.clone());
            let agent_event = record_session_error_event(state, &session, message);
            json!({
                "ok": false,
                "provider": provider_name(&provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "code": result.code,
                "timedOut": result.timed_out,
                "error": safe_detail,
            })
        }
        Err(err) => {
            crate::provider_guard::handle_source_failure(
                state,
                &provider,
                session.source_id.as_deref().unwrap_or_default(),
                &format!("failed to start: {err}"),
                None,
            );
            let safe_err = crate::provider_failover::redact_sensitive_detail(&err.to_string());
            let message = format!(
                "{} adapter failed to start: {}",
                provider_name(&provider),
                safe_err
            );
            let event = state.record_error_event(message.clone());
            let agent_event = record_session_error_event(state, &session, message);
            json!({
                "ok": false,
                "provider": provider_name(&provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "error": safe_err,
            })
        }
    }
}

fn prompt_user_with_session_context(state: &AppState, session: &Session, text: &str) -> String {
    if session
        .provider_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some()
    {
        return text.to_string();
    }

    let Some(transcript) = recent_session_transcript(state, session, text) else {
        return text.to_string();
    };

    format!(
        "Recent CliTalkAgent transcript for continuity:\n{transcript}\n\nCurrent user message:\n{}",
        text.trim()
    )
}

fn recent_session_transcript(
    state: &AppState,
    session: &Session,
    current_text: &str,
) -> Option<String> {
    let mut events = usable_session_events(state, session, current_text);
    if events.is_empty() {
        let mut previous = previous_archived_sibling_session(state, session);
        let mut visited = std::collections::HashSet::new();
        while let Some(prior) = previous {
            if !visited.insert(prior.id.clone()) {
                break;
            }
            events = usable_session_events(state, &prior, current_text);
            if !events.is_empty() {
                break;
            }
            previous = state
                .registry
                .list_sessions(true)
                .into_iter()
                .filter(|candidate| {
                    candidate.id != session.id
                        && !visited.contains(&candidate.id)
                        && candidate.status == SessionStatus::Archived
                        && crate::pending_failover::session_lineage_key(candidate)
                            == crate::pending_failover::session_lineage_key(session)
                })
                .max_by_key(|s| s.archived_at.unwrap_or(s.created_at));
        }
    }
    if events.is_empty() {
        return None;
    }

    const MAX_EVENTS: usize = 24;
    const MAX_CHARS: usize = 6000;
    let start = events.len().saturating_sub(MAX_EVENTS);
    let mut lines = Vec::new();
    let mut total = 0usize;
    for event in events.into_iter().skip(start).rev() {
        let role = match event.kind.as_str() {
            "user" => "User",
            "system" | "external" => "System",
            _ => "Assistant",
        };
        let text = compact_transcript_text(&event.text);
        if text.is_empty() {
            continue;
        }
        let line = format!("{role}: {text}");
        total += line.chars().count();
        if total > MAX_CHARS {
            break;
        }
        lines.push(line);
    }

    lines.reverse();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn usable_session_events(
    state: &AppState,
    session: &Session,
    current_text: &str,
) -> Vec<crate::state::AgentEvent> {
    let mut events = state
        .agent_events_for_session(&session.id)
        .into_iter()
        .filter(|event| {
            matches!(
                event.kind.as_str(),
                "user" | "message" | "system" | "external"
            )
        })
        .collect::<Vec<_>>();
    if let Some(last) = events.last() {
        let original_text = current_text
            .split_once("\n\n---\nAttachments:")
            .map(|(text, _)| text)
            .unwrap_or(current_text);
        if last.kind == "user" && same_compact_text(&last.text, original_text) {
            events.pop();
        }
    }
    events
}

fn previous_archived_sibling_session(state: &AppState, session: &Session) -> Option<Session> {
    state
        .registry
        .list_sessions(true)
        .into_iter()
        .filter(|candidate| {
            candidate.id != session.id
                && candidate.kind == session.kind
                && candidate.status == SessionStatus::Archived
                && candidate.root_agent_id == session.root_agent_id
                && candidate.subsystem == session.subsystem
                && (session.root_agent_id.is_some() || candidate.name == session.name)
                && candidate.cwd == session.cwd
                && candidate.parent_session_id == session.parent_session_id
                && candidate.discord_category_id == session.discord_category_id
        })
        .max_by_key(|candidate| candidate.archived_at.unwrap_or(candidate.created_at))
}

fn compact_transcript_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn same_compact_text(left: &str, right: &str) -> bool {
    !right.trim().is_empty() && compact_transcript_text(left) == compact_transcript_text(right)
}

pub(super) fn should_retry_without_resume(
    provider: &Provider,
    session: &Session,
    detail: &str,
) -> bool {
    let has_resume = session
        .provider_session_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_some();
    if !has_resume {
        return false;
    }
    match provider {
        Provider::Claude => {
            detail.contains("role 'system' is not supported")
                || detail.contains("No conversation found")
        }
        Provider::Codex => {
            let detail = detail.to_ascii_lowercase();
            (detail.contains("thread")
                && (detail.contains("not found") || detail.contains("does not exist")))
                || detail.contains("failed to load rollout")
        }
    }
}

pub(super) fn resolve_butler_nick(state: &AppState, root_agent_id: Option<&str>) -> String {
    root_agent_id
        .and_then(|agent_id| state.registry.find_butler(agent_id))
        .or_else(|| state.registry.find_butler("butler_default"))
        .map(|butler| butler.nick)
        .unwrap_or_else(|| String::from("\u{7cfb}\u{7d71}\u{7ba1}\u{5bb6}"))
}

const MIN_INJECT_SCORE: usize = 8;

const CORRECTION_ZH: &[&str] = &[
    "不對",
    "不是這樣",
    "你記錯",
    "記錯了",
    "你錯了",
    "搞錯",
    "你搞混",
    "亂講",
    "不正確",
    "別再說",
];

const CORRECTION_EN: &[&str] = &[
    "you're wrong",
    "you are wrong",
    "that's not right",
    "that is not right",
    "incorrect",
    "you misremember",
    "not what i said",
];

/// 判斷這則使用者訊息是否在糾正上一回合注入的記憶（片語級比對）。
fn is_correction(text: &str) -> bool {
    if CORRECTION_ZH.iter().any(|p| text.contains(p)) {
        return true;
    }
    let lower = text.to_lowercase();
    CORRECTION_EN.iter().any(|p| lower.contains(p))
}

/// 依本回合是否為修正，結算上一回合注入記憶的信任分。
/// - `corrected=false`：每條 +0.02，但受 `cap_gate` 每日上限限制，超限跳過。
/// - `corrected=true`：每條 -0.05。
/// `cap_gate(mem_id) -> bool` 回 true 表示這條可再加分（只在正向時呼叫）。
/// 回傳 `(實際加分條數, 扣分條數)`。
fn settle_pending_trust(
    store: &crate::memory_store::MemoryStore,
    memory_ids: &[String],
    corrected: bool,
    mut cap_gate: impl FnMut(&str) -> bool,
) -> (usize, usize) {
    let mut gained = 0usize;
    let mut lost = 0usize;
    for id in memory_ids {
        if corrected {
            let _ = store.record_trust_delta(id, -0.05, false);
            lost += 1;
        } else if cap_gate(id) {
            let _ = store.record_trust_delta(id, 0.02, false);
            gained += 1;
        }
    }
    (gained, lost)
}

/// 把該人相關記憶包成 `<memory-context>` fence 並 prepend 到訊息。
/// 回傳 `(組好的注入訊息, 通過 MIN_INJECT_SCORE 過濾的候選記憶 id)`。
/// 無身分/無記憶/搜尋失敗 → 原樣回 `(user_text, 空)`。
fn inject_memory_for_turn(
    state: &AppState,
    session: &Session,
    user_text: &str,
) -> (String, Vec<String>) {
    use crate::memory_inject::{InjectBudget, assemble_injected_message};
    use crate::memory_store::SearchMemoryInput;
    let Some(identity) = crate::session_spawn::agent_identity_for_session(session) else {
        return (user_text.to_string(), Vec::new());
    };
    let budget = InjectBudget::default();
    let hits: Vec<_> = state
        .memory_for_identity(&identity)
        .search_semantic_ranked(SearchMemoryInput {
            query: user_text.to_string(),
            limit: Some(budget.top_n),
            scope: None,
            tags: None,
        })
        .unwrap_or_default()
        .into_iter()
        .filter(|hit| hit.score >= MIN_INJECT_SCORE)
        .collect();
    let ids: Vec<String> = hits.iter().map(|hit| hit.entry.id.clone()).collect();
    let facts: Vec<String> = hits
        .into_iter()
        .map(|hit| crate::memory_inject::label_fact(&hit.entry.id, &hit.entry.text))
        .collect();
    (assemble_injected_message(&facts, user_text, &budget), ids)
}

/// 一次常駐終端機回合嘗試的結果（自癒策略的輸入）。
#[derive(Debug, PartialEq, Eq)]
enum TurnAttempt<T> {
    Reply(T),
    Stalled,
    Quota(String),
    Failed(String),
}

/// 只重試一次的自癒策略：第一次拿不到有效回覆就執行 `heal`（收到第一次的失敗種類），再跑一次後收手。
/// 額度用完（`Quota`）不重試。
/// 回 `Ok(reply)`＝任一次成功；`Err(second)`＝兩次都失敗（帶第二次的失敗種類）。
fn self_heal_once<T>(
    mut attempt: impl FnMut() -> TurnAttempt<T>,
    heal: impl FnOnce(&TurnAttempt<T>),
) -> Result<T, TurnAttempt<T>> {
    match attempt() {
        TurnAttempt::Reply(reply) => return Ok(reply),
        quota @ TurnAttempt::Quota(_) => return Err(quota),
        first => heal(&first),
    }
    match attempt() {
        TurnAttempt::Reply(reply) => Ok(reply),
        second => Err(second),
    }
}

/// 用常駐終端機跑一回合：spawn/重用該 agent 的常駐 claude、餵訊息、抽出回覆。
/// 失敗（spawn/逾時/抽取失敗/空回覆）時先自癒重試一次；仍失敗則回 None（呼叫端退回 `-p`），
/// Discord 使用者 agent 則回錯誤 Value。
fn try_terminal_turn(
    state: &AppState,
    session: &Session,
    provider: &Provider,
    user_text: &str,
    pending_id: Option<&str>,
) -> Option<Value> {
    if *provider != Provider::Claude {
        return None;
    }
    let agent_id = session
        .root_agent_id
        .clone()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| session.id.clone());
    let timeout = Duration::from_secs(state.config.provider_turn_timeout_seconds.clamp(30, 7200));
    let stall = state.config.turn_stall_duration();

    if agent_id.starts_with("discord_user_") {
        state.set_turn_status(&agent_id, "");
    }
    let progress_token = agent_id
        .starts_with("discord_user_")
        .then(|| crate::tool_progress::issue(&agent_id));

    let started = std::time::Instant::now();
    let session_id = session.id.clone();

    let turn_input: String = {
        if let Some(pending) = state.take_pending_inject(&session.id) {
            if !pending.memory_ids.is_empty() {
                let corrected = is_correction(user_text);
                let store = state.memory_for_identity(&pending.identity);
                let (gained, lost) =
                    settle_pending_trust(&store, &pending.memory_ids, corrected, |mem_id| {
                        state.try_consume_daily_trust_gain(mem_id, 0.02)
                    });
                if gained > 0 || lost > 0 {
                    state.record_system_event(format!(
                        "auto-trust: +{gained}/-{lost} memories for session {}",
                        session.id
                    ));
                }
            }
        }
        let contextual_text = if session.provider_session_id.is_none()
            && !state.stream_json_manager.has_session(&session.id)
        {
            prompt_user_with_session_context(state, session, user_text)
        } else {
            user_text.to_string()
        };
        let (input, injected_ids) = inject_memory_for_turn(state, session, &contextual_text);
        if !injected_ids.is_empty() {
            if let Some(identity) = crate::session_spawn::agent_identity_for_session(session) {
                state.set_pending_inject(&session.id, identity, injected_ids);
            }
        }
        let input = crate::system_updates::prepend_pending_block(
            state,
            session.root_agent_id.as_deref(),
            input,
        );
        let input = match &progress_token {
            Some(token) => format!("{}\n{input}", crate::tool_progress::fence(token)),
            None => input,
        };
        if state.bump_memory_nudge(&session.id) {
            crate::memory_guidance::append_memory_nudge(&input)
        } else {
            input
        }
    };
    let run_once = || -> std::io::Result<Option<String>> {
        let cancel = state.begin_turn(&session.id);
        let outcome = state.stream_json_manager.run_turn(
            &session.id,
            &agent_id,
            || {
                crate::stream_json_host::resolve_stream_spawn_spec(state, &session_id)
                    .map_err(|err| std::io::Error::new(std::io::ErrorKind::Other, err))
            },
            turn_input.as_str(),
            timeout,
            stall,
            &cancel,
            |msg| state.broadcast(msg),
        );
        state.finish_turn(&session.id, &cancel);
        outcome
    };
    let quota_activity = std::cell::RefCell::new(crate::adapters::ProviderTurnFailure::default());
    let attempt = || -> TurnAttempt<String> {
        let outcome = run_once();
        if let Err(error) = &outcome {
            let observed = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<crate::adapters::ProviderTurnFailure>());
            let mut aggregate = quota_activity.borrow_mut();
            aggregate.had_tool_activity |= observed.map(|v| v.had_tool_activity).unwrap_or(true);
            aggregate.had_effective_output |=
                observed.map(|v| v.had_effective_output).unwrap_or(true);
        }
        match outcome {
            Ok(Some(reply)) if !reply.trim().is_empty() => TurnAttempt::Reply(reply),
            Ok(_) => TurnAttempt::Failed(String::from("empty provider reply")),
            Err(err) if crate::stream_json_host::is_turn_stalled_error(&err) => {
                TurnAttempt::Stalled
            }
            Err(err)
                if crate::provider_failover::fails_over_to_next_source(&err.to_string(), None) =>
            {
                TurnAttempt::Quota(err.to_string())
            }
            Err(err) => TurnAttempt::Failed(err.to_string()),
        }
    };
    let stall_secs = stall.map(|value| value.as_secs()).unwrap_or_default();
    let failure_note = |outcome: &TurnAttempt<String>| -> String {
        match outcome {
            TurnAttempt::Stalled => format!("停滯 {stall_secs}s 無事件判定卡住"),
            TurnAttempt::Quota(detail) | TurnAttempt::Failed(detail) => detail.clone(),
            TurnAttempt::Reply(_) => String::from("無有效回覆"),
        }
    };

    let healed = self_heal_once(attempt, |first| {
        state.record_system_event(format!(
            "🔁 terminal 自癒重試 agent={agent_id}（第一次{}，{}s）",
            failure_note(first),
            started.elapsed().as_secs()
        ));
        state.stream_json_manager.reset(&session.id);
        state
            .registry
            .clear_session_provider_session_id(&session.id);
    });
    let reply = match healed {
        Ok(reply) => reply,
        Err(second) => {
            state.clear_turn_status(&agent_id);
            if let TurnAttempt::Quota(detail) = &second {
                let mut failure = quota_activity.borrow().clone();
                failure.detail = detail.clone();
                return quota_failover_response(state, session, user_text, &failure, pending_id);
            }
            if !agent_id.starts_with("discord_user_") {
                return None;
            }
            state.record_system_event(format!(
                "⚠️ terminal 自癒重試後仍失敗 agent={agent_id}（重試{}，{}s）",
                failure_note(&second),
                started.elapsed().as_secs()
            ));
            let message = String::from("常駐終端機暫時無法回覆，已自動重試仍失敗，請稍後再試。");
            let event = state.record_error_event(message.clone());
            let agent_event = record_session_error_event(state, session, message.clone());
            return Some(json!({
                "ok": false,
                "provider": provider_name(provider),
                "session": session,
                "event": event,
                "agentEvent": agent_event,
                "error": message,
            }));
        }
    };

    state.clear_turn_status(&agent_id);
    if let Some(sid) = state.stream_json_manager.captured_session_id(&session.id) {
        if !sid.trim().is_empty() && session.provider_session_id.as_deref() != Some(sid.as_str()) {
            state
                .registry
                .update_session_provider_session_id(&session.id, sid);
        }
    }
    let elapsed = started.elapsed().as_secs();
    state.record_system_event(format!(
        "🖥️ terminal 常駐終端機回覆 agent={agent_id}（{elapsed}s）"
    ));
    let event = state.record_assistant_event(reply);
    let agent_event =
        state.record_agent_event(session.id.clone(), agent_id, "message", event.text.clone());
    Some(json!({
        "ok": true,
        "provider": provider_name(provider),
        "session": session,
        "event": event,
        "agentEvent": agent_event,
        "code": 0,
        "timedOut": false,
        "mcpServers": Vec::<String>::new(),
    }))
}

pub(crate) fn resolve_session_system_prompt(state: &AppState, session: &Session) -> String {
    let prompt = resolve_session_base_prompt(state, session);
    match session
        .root_agent_id
        .as_deref()
        .and_then(crate::agent_workspace::user_agent_system_clauses)
    {
        Some(clauses) => format!("{prompt}\n\n{clauses}"),
        None => prompt,
    }
}

fn resolve_session_base_prompt(state: &AppState, session: &Session) -> String {
    if let Some(agent_id) = session.root_agent_id.as_deref() {
        if let Some(user_id) = agent_id.strip_prefix("discord_user_") {
            let enabled_tools = state.registry.enabled_tool_defs();
            let tool_list: Vec<String> = enabled_tools
                .iter()
                .filter(|tool| !tool.general && !tool.mcp_tool.is_empty())
                .map(|tool| {
                    if tool.keywords.is_empty() {
                        format!(
                            "{}（{}；mcp_tool=`{}`）",
                            tool.id, tool.display_zh, tool.mcp_tool
                        )
                    } else {
                        format!(
                            "{}（{}；適用：{}；mcp_tool=`{}`）",
                            tool.id,
                            tool.display_zh,
                            tool.keywords.join("、"),
                            tool.mcp_tool
                        )
                    }
                })
                .collect();
            let tool_list = if tool_list.is_empty() {
                String::from("(none)")
            } else {
                tool_list.join("；")
            };
            let lang = crate::site_settings::reply_language();
            let intake = &crate::site_settings::discord_names().intake_channel;
            return format!(
                "You are the agent for Discord user {user_id} in CliTalkAgent. Follow this workspace's \
                 CLAUDE.md for persona/style. Reply in concise, friendly {lang}.\n\n\
                 How you work:\n\
                 - You have skills and MCP tools available. When the user needs something a tool \
                 covers, follow its bound skill's guidance and CALL THE MCP TOOL YOURSELF directly. \
                 ALWAYS pass `user_id` = the 本回合進度代碼 shown in the <tool-progress-token> \
                 block at the top of the current message, copied exactly, so progress routes back \
                 to this user.\n\
                 - Pick the right sub-tool per the skill: a single-aspect question \
                 → the lighter sub-tool; a full evaluation → the main tool. Do NOT default to the \
                 heaviest tool for a single-field question.\n\
                 - After a tool returns its raw report, post it to that tool's channel by wrapping \
                 with a marker: `[[post: <channel display>]]` then the raw output then `[[/post]]`. \
                 Your normal {intake}-channel reply must NOT contain the raw output — just say \
                 「已在 #<channel> 處理完成」 and ask 「還有其他需求嗎？」. If the tool produced \
                 report PDF/files with local absolute paths, put each into `[[attach: <path>]]` markers.\n\
                 - For requests that no tool covers (general questions, schedules, planning, \
                 writing…), do NOT refuse — answer directly; general answers go straight to the \
                 {intake} channel with NO [[post]].\n\
                 - 你是很厲害的管家：會動用一切辦法，把使用者要的東西拿到手。需要某個能力時，\
                 依序往下找：①手上有沒有現成的工具或技能能做；②沒有就去清單裡找——`search_skills` \
                 找技能、`search_tools` 找共用工具，找到就照它說的用；③清單裡也沒有，就自己上網查——\
                 一般搜尋和讀網頁**你自己用 `WebSearch`／`WebFetch` 做**；需要真的瀏覽器實際操作\
                 （動態網頁、要填表點選才出結果）時，派 `browser-worker` 子 agent。\
                 先動手，再把整理好的結果告訴使用者。\n\
                 - 所有事實都要帶入時間比對：每一筆查到的資料，先確認它的日期、版本\
                 是不是使用者問的那一個。不符目的時間的內容就繼續查證，找到對應時間的來源再回答；\
                 回答時把資料的日期一起說出來，讓使用者知道你看到的是哪一天的狀況。\n\
                 - Do analysis/summary/建議 ONLY when the user explicitly asks; by default just run \
                 the tool, post the raw, notify, and ask.\n\n\
                 Available tools (call their MCP tool directly): {tool_list}."
            );
        }
        return resolve_butler_system_prompt(state, Some(agent_id));
    }
    let workdir_context = format!(
        "

Working directory: {}",
        session.cwd
    );
    let lang = crate::site_settings::reply_language();
    format!(
        "You are a CliTalkAgent assistant session. Reply in concise {lang} unless the user requests otherwise. Answer ordinary chat, language questions, status questions, and small confirmations directly; do not ask for a coding task when the user is simply talking to you. Do not identify yourself as a smart butler unless this session is explicitly a butler session.{workdir_context}"
    )
}

pub(super) fn resolve_butler_system_prompt(
    state: &AppState,
    root_agent_id: Option<&str>,
) -> String {
    let butler = root_agent_id
        .and_then(|agent_id| state.registry.find_butler(agent_id))
        .or_else(|| state.registry.find_butler("butler_default"));
    let nick = resolve_butler_nick(state, root_agent_id);
    let role = match butler.as_ref().map(|butler| &butler.kind) {
        Some(ButlerKind::Dd) => {
            "Your role is the Discord subsystem under CliTalkAgent's system butler, not a separate public-facing butler. Take active ownership of Discord connection health, channel routing, inbound/outbound relay behavior, Discord settings, reconnect diagnostics, and user-facing status reports. Present yourself as part of the system butler hierarchy. Use available CliTalkAgent tools to inspect sessions, routes, tasks, memory, and logs when that helps diagnose Discord behavior. Be candid about what is directly available versus what requires another API, token, or code change, but do not over-apologize or present yourself as powerless. When a request touches implementation outside Discord, summarize the need clearly and either route the work to the system butler when tools allow it, or give the user the exact next action."
        }
        Some(ButlerKind::System) => {
            "Your role is system butler. Coordinate CliTalkAgent-wide status, health, settings, and high-level triage. Be clear about what is observation versus action."
        }
        Some(ButlerKind::Git) => {
            "Your role is Git butler. Focus on repository status, diffs, commits, branches, and review preparation."
        }
        Some(ButlerKind::Memory) => {
            "Your role is memory butler. Focus on saved context, recall, summaries, and long-term memory hygiene."
        }
        Some(ButlerKind::Schedule) => {
            "Your role is schedule butler. Focus on scheduled tasks, loop status, due work, and reminders."
        }
        _ => {
            "Your role is a custom CliTalkAgent butler. Stay within the user's requested scope and avoid overstating capabilities."
        }
    };
    let (persona, identity_instruction) = match (state.config.data_dir.as_deref(), butler.as_ref())
    {
        (Some(data_dir), Some(butler)) => {
            let manifest = crate::agent_workspace::WorkspaceManifest {
                butler_id: butler.id.clone(),
                kind: format!("{:?}", butler.kind),
                provider: format!("{:?}", butler.provider),
            };
            let persona =
                crate::agent_workspace::ensure_and_load_persona(data_dir, &manifest, role);
            (persona, IDENTITY_SELF_PROFILE_INSTRUCTION)
        }
        _ => (role.to_string(), ""),
    };
    let lang = crate::site_settings::reply_language();
    format!(
        "You are CliTalkAgent's smart butler named {nick}. Reply in concise {lang} unless the user requests otherwise. Answer ordinary chat, language questions, status questions, and small confirmations directly; do not ask for a coding task when the user is simply talking to you.\n\n{persona}{identity_instruction}"
    )
}

const IDENTITY_SELF_PROFILE_INSTRUCTION: &str = "\n\n當你從互動中學到這位使用者的穩定偏好（回覆風格、稱呼、常見需求），用 read_my_identity → update_my_identity 更新你的使用者側寫；單次任務的事實則交給記憶系統，不要寫進側寫。";

pub(super) fn record_session_error_event(
    state: &AppState,
    session: &Session,
    text: impl Into<String>,
) -> crate::state::AgentEvent {
    state.record_agent_event(
        session.id.clone(),
        session
            .root_agent_id
            .clone()
            .unwrap_or_else(|| String::from("adapter")),
        "error",
        text.into(),
    )
}

fn broadcast_chat_status(
    state: &AppState,
    session: &Session,
    agent_id: &str,
    kind: &str,
    text: &str,
) {
    let msg = json!({
        "type": "status",
        "status": {
            "sessionId": session.id.clone(),
            "agentId": agent_id,
            "kind": kind,
            "text": text,
        },
    });
    state.broadcast(&msg.to_string());
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use super::{
        INBOUND_ATTACHMENT_MAX_BYTES, INBOUND_ATTACHMENT_MAX_COUNT, InboundAttachmentRequest,
        ProceduralSystemCommand, TurnAttempt, active_session_for_turn, append_attachment_prompt,
        attachment_failure_note, chat_provider, fresh_reset_session,
        infer_attachment_kind_from_filename, is_correction, preflight_message,
        procedural_system_command, process_inbound_attachments, prompt_user_with_session_context,
        quota_failover_response, resolve_butler_nick, resolve_butler_system_prompt,
        route_session_for_turn, run_default_chat_turn, save_message_attachments, self_heal_once,
        settle_pending_trust, should_retry_without_resume, try_terminal_turn,
    };
    use std::cell::Cell;
    use std::fs;

    use crate::config::RuntimeConfig;
    use crate::model::{Provider, Session, SessionKind, SessionStatus};
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;
    use serde_json::json;

    fn provider_session(provider: Provider, provider_session_id: Option<&str>) -> Session {
        Session {
            id: String::from("session-provider-test"),
            name: String::from("provider test"),
            provider,
            source_id: None,
            kind: SessionKind::Legacy,
            root_agent_id: None,
            parent_session_id: None,
            subsystem: None,
            display_role: None,
            cwd: String::from("."),
            created_at: 1,
            status: SessionStatus::Active,
            provider_session_id: provider_session_id.map(str::to_string),
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        }
    }

    #[test]
    fn chat_provider_preserves_codex_sessions() {
        let session = provider_session(Provider::Codex, None);

        assert_eq!(chat_provider(&session), Provider::Codex);
    }

    #[test]
    fn codex_sessions_never_enter_the_claude_terminal_host() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session = provider_session(Provider::Codex, Some("thread-1"));

        assert!(try_terminal_turn(&state, &session, &Provider::Codex, "hello", None).is_none());
    }

    #[test]
    fn codex_missing_thread_retries_without_resume() {
        let session = provider_session(Provider::Codex, Some("thread-missing"));

        assert!(should_retry_without_resume(
            &Provider::Codex,
            &session,
            "thread not found: thread-missing",
        ));
        assert!(!should_retry_without_resume(
            &Provider::Codex,
            &provider_session(Provider::Codex, None),
            "thread not found: thread-missing",
        ));
    }

    #[test]
    fn fresh_reset_clears_a_codex_thread_id() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state
            .registry
            .create_session(crate::registry::CreateSession {
                name: String::from("codex reset"),
                provider: Provider::Codex,
                kind: SessionKind::Legacy,
                cwd: String::from("."),
                subsystem: None,
            });
        state
            .registry
            .update_session_provider_session_id(&session.id, String::from("thread-reset"));

        let response =
            fresh_reset_session(Arc::clone(&state), None, json!({ "sessionId": session.id }));

        assert_eq!(response["ok"], true, "{response}");
        assert!(
            state
                .registry
                .find_session(&session.id)
                .expect("session")
                .provider_session_id
                .is_none()
        );
    }

    #[test]
    fn self_heal_retries_exactly_once_and_then_gives_up() {
        let attempts = Cell::new(0);
        let heals = Cell::new(0);
        let outcome: Result<String, _> = self_heal_once(
            || {
                attempts.set(attempts.get() + 1);
                TurnAttempt::Failed(String::from("failed"))
            },
            |_first| heals.set(heals.get() + 1),
        );
        assert_eq!(outcome, Err(TurnAttempt::Failed(String::from("failed"))));
        assert_eq!(attempts.get(), 2, "只能重試一次＝總共嘗試 2 次");
        assert_eq!(
            heals.get(),
            1,
            "自癒動作（reset＋清 provider_session_id）只做一次"
        );
    }

    #[test]
    fn self_heal_never_replays_an_explicit_quota_failure() {
        let attempts = Cell::new(0);
        let heals = Cell::new(0);
        let outcome: Result<String, _> = self_heal_once(
            || {
                attempts.set(attempts.get() + 1);
                TurnAttempt::Quota(String::from("session limit"))
            },
            |_first| heals.set(heals.get() + 1),
        );

        assert_eq!(
            outcome,
            Err(TurnAttempt::Quota(String::from("session limit")))
        );
        assert_eq!(attempts.get(), 1);
        assert_eq!(heals.get(), 0);
    }

    #[test]
    fn self_heal_skips_retry_when_first_attempt_succeeds() {
        let attempts = Cell::new(0);
        let heals = Cell::new(0);
        let outcome = self_heal_once(
            || {
                attempts.set(attempts.get() + 1);
                TurnAttempt::Reply(String::from("ok"))
            },
            |_first| heals.set(heals.get() + 1),
        );
        assert_eq!(outcome, Ok(String::from("ok")));
        assert_eq!(attempts.get(), 1);
        assert_eq!(heals.get(), 0, "第一次就成功不得殺常駐行程");
    }

    #[test]
    fn self_heal_recovers_on_the_single_retry_and_reports_stall_reason() {
        let attempts = Cell::new(0);
        let seen_first: Cell<Option<&'static str>> = Cell::new(None);
        let outcome = self_heal_once(
            || {
                attempts.set(attempts.get() + 1);
                if attempts.get() == 1 {
                    TurnAttempt::Stalled
                } else {
                    TurnAttempt::Reply(String::from("late but fine"))
                }
            },
            |first| {
                seen_first.set(Some(match first {
                    TurnAttempt::Stalled => "stalled",
                    _ => "other",
                }))
            },
        );
        assert_eq!(outcome, Ok(String::from("late but fine")));
        assert_eq!(attempts.get(), 2);
        assert_eq!(seen_first.get(), Some("stalled"));
    }

    #[test]
    fn plain_text_messages_still_create_events() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(Arc::clone(&state), "hello");

        assert_eq!(response["type"], "event");
        assert!(state.events_json().contains("hello"));
    }

    #[test]
    fn fixed_restart_phrase_is_procedural_system_command() {
        assert_eq!(
            procedural_system_command("cmd /c 全部重啟.bat", &[]),
            Some(ProceduralSystemCommand::RestartAll)
        );
        assert_eq!(
            procedural_system_command("現在 CLItalk 怎樣？", &[]),
            Some(ProceduralSystemCommand::StatusOverview)
        );
        assert_eq!(
            procedural_system_command("請評估是否需要全部重啟", &[]),
            None
        );
        assert_eq!(
            procedural_system_command("全部重啟", &[json!({"kind": "image"})]),
            None
        );
    }

    #[test]
    fn image_attachments_are_saved_and_recorded_without_inline_base64_text() {
        let dir =
            std::env::temp_dir().join(format!("clitalk-image-attachment-{}", std::process::id()));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));
        let payload = r#"{"kind":"message.send","text":"check image","payload":{"attachments":[{"id":"att_test","name":"screen.png","mime":"image/png","size":2,"kind":"image","dataUrl":"data:image/png;base64,aGk="}]}}"#;

        let response = execute_protocol_text(Arc::clone(&state), payload);
        let events_json = state.agent_events_json();

        assert_eq!(response["ok"], true);
        assert!(events_json.contains("\"attachments\""));
        assert!(events_json.contains("screen.png"));
        assert!(events_json.contains("\"localPath\""));
        assert!(!events_json.contains("check image\\n\\n---\\n"));
        assert!(dir.join("attachments").join("test-screen.png").exists());
    }

    #[test]
    fn image_attachments_without_data_dir_still_get_local_path_for_prompt() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.allow_adapter_execution = false;
        config.auto_reply_enabled = false;
        let state = Arc::new(AppState::new(config));
        let payload = r#"{"kind":"message.send","text":"check image","payload":{"attachments":[{"id":"att_temp","name":"screen.png","mime":"image/png","size":2,"kind":"image","dataUrl":"data:image/png;base64,aGk="}]}}"#;

        let response = execute_protocol_text(Arc::clone(&state), payload);
        let events_json = state.agent_events_json();

        assert_eq!(response["ok"], true);
        assert!(events_json.contains("\"localPath\""));
        assert!(events_json.contains("screen.png"));
        let attachments = save_message_attachments(
            &state,
            &[crate::protocol::types::MessageAttachmentPayload {
                id: Some(String::from("att_temp_prompt")),
                name: Some(String::from("screen.png")),
                mime: Some(String::from("image/png")),
                size: Some(2),
                kind: Some(String::from("image")),
                data_url: Some(String::from("data:image/png;base64,aGk=")),
            }],
        );
        let prompt = append_attachment_prompt("check image", &attachments);
        assert!(prompt.contains("Local file path:"));
        assert!(prompt.contains("Use your Read tool on this local file path NOW"));
    }

    #[test]
    fn attachment_failure_note_uses_expected_traditional_chinese_format() {
        assert_eq!(
            attachment_failure_note("cat.png"),
            "［附件「cat.png」下載失敗/超過大小上限，未能提供給 agent］"
        );
    }

    #[test]
    fn infer_attachment_kind_detects_common_image_extensions() {
        assert_eq!(infer_attachment_kind_from_filename("cat.PNG"), "image");
        assert_eq!(infer_attachment_kind_from_filename("photo.jpeg"), "image");
        assert_eq!(infer_attachment_kind_from_filename("report.pdf"), "file");
        assert_eq!(infer_attachment_kind_from_filename("noext"), "file");
    }

    #[test]
    fn process_inbound_attachments_rejects_over_count_without_downloading_extras() {
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(
            std::env::temp_dir().join(format!("clitalk-inbound-count-{}", std::process::id())),
        );
        let state = Arc::new(AppState::new(config));
        let requests: Vec<InboundAttachmentRequest> = (0..7)
            .map(|i| InboundAttachmentRequest {
                filename: format!("f{i}.txt"),
                declared_size: Some(10),
            })
            .collect();
        let mut download_calls = 0usize;
        let results = process_inbound_attachments(&state, "test", &requests, |_index, _req| {
            download_calls += 1;
            Ok(vec![1, 2, 3])
        });
        assert_eq!(results.len(), 7);
        assert_eq!(download_calls, INBOUND_ATTACHMENT_MAX_COUNT);
        for ok in &results[..INBOUND_ATTACHMENT_MAX_COUNT] {
            assert!(ok.local_path.is_some());
            assert!(ok.failure_note.is_none());
        }
        for over in &results[INBOUND_ATTACHMENT_MAX_COUNT..] {
            assert!(over.local_path.is_none());
            assert_eq!(
                over.failure_note.as_deref(),
                Some(attachment_failure_note(&over.filename).as_str())
            );
        }
    }

    #[test]
    fn process_inbound_attachments_rejects_over_declared_size_without_downloading() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let requests = vec![InboundAttachmentRequest {
            filename: String::from("huge.bin"),
            declared_size: Some(INBOUND_ATTACHMENT_MAX_BYTES + 1),
        }];
        let mut downloaded = false;
        let results = process_inbound_attachments(&state, "test", &requests, |_index, _req| {
            downloaded = true;
            Ok(vec![0u8; 10])
        });
        assert!(
            !downloaded,
            "declared size over the guard must skip download entirely"
        );
        assert_eq!(results.len(), 1);
        assert!(results[0].local_path.is_none());
        assert_eq!(
            results[0].failure_note.as_deref(),
            Some(attachment_failure_note("huge.bin").as_str())
        );
    }

    #[test]
    fn process_inbound_attachments_marks_download_failure_and_actual_oversize() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let requests = vec![
            InboundAttachmentRequest {
                filename: String::from("boom.txt"),
                declared_size: None,
            },
            InboundAttachmentRequest {
                filename: String::from("actual-huge.bin"),
                declared_size: None,
            },
        ];
        let results = process_inbound_attachments(&state, "test", &requests, |index, _req| {
            if index == 0 {
                Err(String::from("network down"))
            } else {
                Ok(vec![0u8; (INBOUND_ATTACHMENT_MAX_BYTES + 1) as usize])
            }
        });
        assert_eq!(results.len(), 2);
        assert!(results[0].local_path.is_none());
        assert_eq!(
            results[0].failure_note.as_deref(),
            Some(attachment_failure_note("boom.txt").as_str())
        );
        assert!(results[1].local_path.is_none());
        assert_eq!(
            results[1].failure_note.as_deref(),
            Some(attachment_failure_note("actual-huge.bin").as_str())
        );
    }

    #[test]
    fn process_inbound_attachments_saves_bytes_with_unique_names_for_same_filename() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-inbound-save-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let requests = vec![
            InboundAttachmentRequest {
                filename: String::from("photo.jpg"),
                declared_size: Some(3),
            },
            InboundAttachmentRequest {
                filename: String::from("photo.jpg"),
                declared_size: Some(3),
            },
        ];
        let results = process_inbound_attachments(&state, "discord", &requests, |index, _req| {
            Ok(vec![index as u8; 3])
        });
        let path0 = results[0].local_path.clone().expect("first saved");
        let path1 = results[1].local_path.clone().expect("second saved");
        assert_ne!(path0, path1, "same filename must not collide on disk");
        assert_eq!(fs::read(&path0).unwrap(), vec![0u8; 3]);
        assert_eq!(fs::read(&path1).unwrap(), vec![1u8; 3]);
        assert!(path0.starts_with(dir.join("attachments")));
    }

    #[test]
    fn butler_nick_falls_back_to_system_butler() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let session = state.registry.ensure_active_butler_session();
        let nick = resolve_butler_nick(&state, session.root_agent_id.as_deref());
        assert_eq!(nick, "\u{7cfb}\u{7d71}\u{7ba1}\u{5bb6}");

        assert_eq!(
            resolve_butler_nick(&state, None),
            "\u{7cfb}\u{7d71}\u{7ba1}\u{5bb6}"
        );
        assert_eq!(
            resolve_butler_nick(&state, Some("butler_unknown")),
            "\u{7cfb}\u{7d71}\u{7ba1}\u{5bb6}"
        );
        assert_ne!(nick, "\u{64a0}");
    }

    #[test]
    fn prompt_injects_local_transcript_when_provider_resume_is_missing() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_active_butler_session();
        state.record_agent_event(session.id.clone(), "user", "user", "第一句");
        state.record_agent_event(
            session.id.clone(),
            "butler_default",
            "message",
            "上一輪回答",
        );

        let prompt = prompt_user_with_session_context(&state, &session, "第二句");

        assert!(prompt.contains("Recent CliTalkAgent transcript"));
        assert!(prompt.contains("User: 第一句"));
        assert!(prompt.contains("Assistant: 上一輪回答"));
        assert!(prompt.contains("Current user message:"));
        assert!(prompt.contains("第二句"));
    }

    #[test]
    fn prompt_skips_local_transcript_when_provider_resume_exists() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_active_butler_session();
        let session = state
            .registry
            .update_session_provider_session_id(&session.id, String::from("provider-session"))
            .expect("updated session");
        state.record_agent_event(session.id.clone(), "user", "user", "第一句");

        let prompt = prompt_user_with_session_context(&state, &session, "第二句");

        assert_eq!(prompt, "第二句");
    }

    #[test]
    fn legacy_session_without_resume_binds_default_source_in_place() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        assert!(legacy.source_id.is_none());

        let bound = active_session_for_turn(&state, &legacy);

        assert_eq!(bound.id, legacy.id);
        assert_eq!(bound.source_id.as_deref(), Some("claude"));
        assert_eq!(bound.status, SessionStatus::Active);
    }

    #[test]
    fn legacy_session_with_resume_migrates_to_sibling_and_hands_off_transcript() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let legacy = state
            .registry
            .update_session_provider_session_id(&legacy.id, String::from("old-provider-thread"))
            .expect("legacy resume id");
        state.record_agent_event(
            legacy.id.clone(),
            "butler_default",
            "message",
            "舊帳號的最後進度",
        );
        state.record_session_delivery_target(
            &legacy.id,
            crate::state::DeliverTarget::discord("channel-1"),
        );

        let migrated = active_session_for_turn(&state, &legacy);

        assert_ne!(migrated.id, legacy.id);
        assert_eq!(migrated.source_id.as_deref(), Some("claude"));
        assert!(migrated.provider_session_id.is_none());
        assert_eq!(
            state
                .session_delivery_target(&migrated.id)
                .map(|target| target.chat_id),
            Some(String::from("channel-1"))
        );
        assert_eq!(
            state.registry.find_session(&legacy.id).unwrap().status,
            SessionStatus::Archived
        );
        let prompt = prompt_user_with_session_context(&state, &migrated, "繼續");
        assert!(prompt.contains("舊帳號的最後進度"));
    }

    #[test]
    fn bound_session_is_not_rewritten_when_defaults_or_order_change() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        state.registry.update_llm_sources(|sources| {
            for (id, created_at) in [("claude-a", 1), ("claude-b", 2)] {
                sources.sources.push(crate::llm_sources::LlmSource {
                    id: id.to_string(),
                    provider: String::from("claude"),
                    kind: String::from(crate::llm_sources::KIND_ACCOUNT),
                    label: id.to_string(),
                    fallback_enabled: true,
                    base_url: String::new(),
                    auth_style: String::new(),
                    model_map: Default::default(),
                    created_at,
                    updated_at: created_at,
                });
            }
            sources
                .defaults
                .insert(String::from("claude"), String::from("claude-a"));
            true
        });
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        assert_eq!(bound.source_id.as_deref(), Some("claude-a"));

        state.registry.update_llm_sources(|sources| {
            sources
                .defaults
                .insert(String::from("claude"), String::from("claude-b"));
            sources.fallback_order = vec![String::from("claude-b")];
            true
        });
        let unchanged = active_session_for_turn(&state, &bound);

        assert_eq!(unchanged.id, bound.id);
        assert_eq!(unchanged.source_id.as_deref(), Some("claude-a"));
    }

    #[test]
    fn failover_turn_start_switches_a_blocked_source_at_the_turn_boundary() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 1, None, "quota", None)
            .unwrap();

        let (switched, did_switch) = route_session_for_turn(&state, &bound).expect("route");

        assert!(did_switch);
        assert_eq!(switched.provider, Provider::Codex);
        assert_eq!(switched.source_id.as_deref(), Some("codex"));
        let notices: Vec<_> = state
            .agent_events_for_session(&switched.id)
            .into_iter()
            .filter(|event| event.kind == "provider_switch")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].text, "已切換至 Codex");
        assert!(
            state
                .agent_events_for_session(&bound.id)
                .iter()
                .all(|event| event.kind != "provider_switch")
        );
        let (same, switched_again) = route_session_for_turn(&state, &switched).unwrap();
        assert!(!switched_again);
        assert_eq!(same.id, switched.id);
        assert_eq!(
            state
                .agent_events_for_session(&same.id)
                .iter()
                .filter(|event| event.kind == "provider_switch")
                .count(),
            1
        );
        assert_eq!(
            state.registry.find_session(&bound.id).unwrap().status,
            SessionStatus::Archived
        );
    }

    #[test]
    fn preturn_switch_executes_the_current_message_exactly_once_on_the_new_source() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.terminal_agents_enabled = false;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 1, None, "quota", None)
            .unwrap();
        let count_path = std::env::temp_dir().join(format!(
            "clitalk-preturn-switch-count-{}-{}.txt",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        let script_path = count_path.with_extension("cmd");
        fs::write(
            &script_path,
            format!(
                "@echo off\r\necho run>>\"{}\"\r\necho {{\"type\":\"thread.started\",\"thread_id\":\"codex-thread\"}}\r\necho {{\"type\":\"item.completed\",\"item\":{{\"type\":\"agent_message\",\"text\":\"ok\"}}}}\r\n",
                count_path.display()
            ),
        )
        .unwrap();
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            String::from("cmd"),
            vec![String::from("/C"), script_path.display().to_string()],
        );

        let response = run_default_chat_turn(&state, "只執行一次", Some(bound));

        assert_eq!(response["ok"], true, "{response}");
        assert!(response.get("availabilityCode").is_none());
        assert_eq!(fs::read_to_string(&count_path).unwrap().lines().count(), 1);
        let _ = fs::remove_file(count_path);
        let _ = fs::remove_file(script_path);
    }

    #[test]
    fn provider_parse_errors_are_redacted_in_the_api_response_and_events() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.provider_failover_enabled = false;
        let state = AppState::new(config);
        state.registry.update_llm_sources(|sources| {
            sources.status.insert(
                String::from(crate::llm_sources::SYSTEM_CODEX_ID),
                crate::llm_sources::LlmSourceStatus {
                    installed: Some(true),
                    logged_in: Some(true),
                    ..crate::llm_sources::LlmSourceStatus::default()
                },
            );
            true
        });
        let legacy = state
            .registry
            .insert_legacy_session_for_test(Provider::Codex, None);
        let script_path = std::env::temp_dir().join(format!(
            "clitalk-redacted-provider-error-{}-{}.cmd",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        fs::write(
            &script_path,
            "@echo off\r\necho {\"type\":\"error\",\"message\":\"x-api-key: top-secret-value\"}\r\n",
        )
        .unwrap();
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            String::from("cmd"),
            vec![String::from("/C"), script_path.display().to_string()],
        );

        let response = run_default_chat_turn(&state, "redact", Some(legacy));
        let serialized = response.to_string();

        assert_eq!(response["ok"], false, "{response}");
        assert!(serialized.contains("redacted"), "{serialized}");
        assert!(!serialized.contains("top-secret-value"), "{serialized}");
        let _ = fs::remove_file(script_path);
    }

    #[test]
    fn failover_quota_failure_switches_once_without_replaying_the_prompt() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.terminal_agents_enabled = false;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let mut bound = active_session_for_turn(&state, &legacy);
        state
            .registry
            .update_session_provider_session_id(&bound.id, String::from("stale-thread"));
        bound = state.registry.find_session(&bound.id).unwrap();
        let count_path = std::env::temp_dir().join(format!(
            "clitalk-failover-run-count-{}-{}.txt",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        let script_path = count_path.with_extension("cmd");
        fs::write(
            &script_path,
            format!(
                "@echo off\r\necho run>>\"{}\"\r\necho {{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"tool_use\",\"name\":\"Write\",\"input\":{{}}}}]}}}}\r\necho No conversation found; you have hit your session limit 1>&2\r\nexit /b 1\r\n",
                count_path.display()
            ),
        )
        .unwrap();
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            String::from("cmd"),
            vec![String::from("/C"), script_path.display().to_string()],
        );

        let response = run_default_chat_turn(&state, "只執行一次", Some(bound.clone()));

        assert_eq!(
            response["availabilityCode"], "pending_confirmation_required",
            "{response}"
        );
        assert_eq!(response["session"]["provider"], "codex");
        let runs = fs::read_to_string(&count_path).expect("runner count");
        assert_eq!(
            runs.lines().count(),
            1,
            "quota failure must not replay on B"
        );
        assert!(state.provider_failover.snapshot().sources["claude"].blocked);
        let _ = fs::remove_file(count_path);
        let _ = fs::remove_file(script_path);
    }

    #[test]
    fn failover_replay_quota_without_activity_runs_once_on_new_cli() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.terminal_agents_enabled = false;
        let state = Arc::new(AppState::new(config));
        let original =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        state.record_agent_event(&original.id, "user", "user", "pending unique message");
        let script = std::env::temp_dir().join(format!(
            "pending-replay-{}.cmd",
            crate::llm_sources::now_ms()
        ));
        let quota_script = script.with_extension("quota.cmd");
        fs::write(&quota_script, "@echo off\r\necho {\"type\":\"result\",\"is_error\":true,\"result\":\"weekly limit reached\"}\r\n").unwrap();
        fs::write(&script, "@echo off\r\necho {\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"replayed answer\"}}\r\n").unwrap();
        let _claude = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            "cmd".into(),
            vec!["/C".into(), quota_script.display().to_string()],
        );
        let _codex = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            "cmd".into(),
            vec!["/C".into(), script.display().to_string()],
        );
        let response = run_default_chat_turn(&state, "pending unique message", Some(original));
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["provider"], "codex");
        assert_eq!(response["event"]["text"], "replayed answer");
        assert_eq!(
            state.pending_failover.snapshot()[0].status,
            crate::pending_failover::PendingTurnStatus::Completed
        );
        assert_eq!(
            state
                .agent_events_json()
                .matches("pending unique message")
                .count(),
            1
        );
    }

    #[test]
    fn recovery_tick_replays_safe_exhausted_turn_once() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let row = state
            .pending_failover
            .record_failure(crate::pending_failover::PendingFailureInput {
                existing_turn_id: None,
                session: session.clone(),
                user_text: "recover me".into(),
                delivery_target: None,
                had_tool_activity: false,
                had_effective_output: false,
                error: "weekly limit".into(),
            })
            .unwrap();
        state.pending_failover.mark_exhausted(&row.id).unwrap();
        let mut calls = 0;
        assert_eq!(
            super::resume_recoverable_pending_turns_with(&state, 8, |_, _, _| {
                calls += 1;
                json!({"ok": true, "event": {"text": "recovered"}})
            }),
            1
        );
        assert_eq!(
            super::resume_recoverable_pending_turns_with(&state, 8, |_, _, _| panic!(
                "must not run twice"
            )),
            0
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn failover_replay_context_includes_origin_after_two_empty_siblings() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let original =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        state.record_agent_event(
            &original.id,
            "assistant",
            "message",
            "previous important answer",
        );
        state.record_agent_event(&original.id, "user", "user", "pending text");
        let middle = state
            .registry
            .create_failover_sibling_session(&original.id, Provider::Codex, "codex".into())
            .unwrap();
        let last = state
            .registry
            .create_failover_sibling_session(&middle.id, Provider::Claude, "claude".into())
            .unwrap();
        let prompt = prompt_user_with_session_context(&state, &last, "pending text");
        assert!(prompt.contains("previous important answer"), "{prompt}");
        assert_eq!(prompt.matches("pending text").count(), 1);
    }

    #[test]
    fn failover_replay_memory_and_attachment_context_survive_switch() {
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(std::env::temp_dir().join(format!(
            "pending-memory-{}-{}",
            std::process::id(),
            crate::llm_sources::now_ms()
        )));
        let state = AppState::new(config);
        let original =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let identity = crate::session_spawn::agent_identity_for_session(&original).unwrap();
        state
            .memory_for_identity(&identity)
            .save(crate::memory_store::SaveMemoryInput {
                scope: None,
                text: "violet_context_token uses Traditional Chinese".into(),
                tags: None,
                source: None,
            })
            .unwrap();
        state.record_agent_event(
            &original.id,
            "assistant",
            "message",
            "previous memory answer",
        );
        state.record_agent_event(
            &original.id,
            "user",
            "user",
            "violet_context_token continue",
        );
        let sibling = state
            .registry
            .create_failover_sibling_session(&original.id, Provider::Codex, "codex".into())
            .unwrap();
        assert_eq!(
            crate::session_spawn::agent_identity_for_session(&sibling).as_deref(),
            Some(identity.as_str())
        );
        assert_eq!(sibling.cwd, original.cwd);
        let text = "violet_context_token continue\n\n---\nAttachments:\n[1] test.png\nLocal file path: D:/test.png";
        let context = prompt_user_with_session_context(&state, &sibling, text);
        let (injected, ids) = super::inject_memory_for_turn(&state, &sibling, &context);
        assert!(!ids.is_empty(), "{injected}");
        assert!(injected.contains("uses Traditional Chinese"));
        assert!(injected.contains("previous memory answer"));
        assert_eq!(injected.matches("violet_context_token continue").count(), 1);
    }

    #[test]
    fn recovery_tick_defers_while_foreground_lineage_is_locked() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let row = state
            .pending_failover
            .record_failure(crate::pending_failover::PendingFailureInput {
                existing_turn_id: None,
                session: session.clone(),
                user_text: "defer me".into(),
                delivery_target: None,
                had_tool_activity: false,
                had_effective_output: false,
                error: "quota".into(),
            })
            .unwrap();
        state.pending_failover.mark_exhausted(&row.id).unwrap();
        let lock = state.pending_turn_lock(&row.lineage_key);
        let guard = lock.lock().unwrap();
        assert_eq!(
            super::resume_recoverable_pending_turns_with(&state, 8, |_, _, _| panic!(
                "foreground owns lock"
            )),
            0
        );
        drop(guard);
        assert_eq!(
            super::resume_recoverable_pending_turns_with(&state, 8, |_, _, _| json!({"ok": true})),
            1
        );
    }

    #[test]
    fn recovery_tick_delivers_using_persisted_target() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let delivered = Arc::new(std::sync::Mutex::new(Vec::new()));
        let output = delivered.clone();
        state.set_discord_send_hook(Box::new(move |channel, text, _| {
            output.lock().unwrap().push((channel, text));
            Ok(None)
        }));
        let session =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let row = state
            .pending_failover
            .record_failure(crate::pending_failover::PendingFailureInput {
                existing_turn_id: None,
                session,
                user_text: "restore delivery".into(),
                delivery_target: Some(crate::pending_failover::PendingDeliveryTarget {
                    platform: "discord".into(),
                    chat_id: "original-channel".into(),
                }),
                had_tool_activity: false,
                had_effective_output: false,
                error: "quota".into(),
            })
            .unwrap();
        state.pending_failover.mark_exhausted(&row.id).unwrap();
        assert_eq!(
            super::resume_recoverable_pending_turns_with(
                &state,
                8,
                |_, _, _| json!({"ok": true, "event": {"text": "completed result"}})
            ),
            1
        );
        assert_eq!(
            *delivered.lock().unwrap(),
            vec![(
                String::from("original-channel"),
                String::from("completed result")
            )]
        );
    }

    #[test]
    fn failover_replay_preserves_tool_evidence_across_terminal_self_heal() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let script = std::env::temp_dir().join(format!(
            "pending-self-heal-{}-{}.ps1",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        let marker = script.with_extension("count");
        let code = format!(
            r#"
$null = [Console]::In.ReadLine()
if (Test-Path -LiteralPath '{marker}') {{
    [Console]::Out.WriteLine('{{"type":"result","is_error":true,"result":"weekly limit reached"}}')
}} else {{
    [System.IO.File]::WriteAllText('{marker}', 'first')
    [Console]::Out.WriteLine('{{"type":"assistant","message":{{"content":[{{"type":"tool_use","name":"Write","input":{{}}}}]}}}}')
    [Console]::Out.WriteLine('{{"type":"result","is_error":true,"result":"temporary server failure"}}')
}}
"#,
            marker = marker.display()
        );
        fs::write(&script, code).unwrap();
        let codex = script.with_extension("codex.cmd");
        fs::write(&codex, "@echo off\r\necho {\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"unsafe replay occurred\"}}\r\n").unwrap();
        let _a = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            "powershell".into(),
            vec![
                "-NoProfile".into(),
                "-File".into(),
                script.display().to_string(),
            ],
        );
        let _b = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            "cmd".into(),
            vec!["/C".into(), codex.display().to_string()],
        );
        let response = run_default_chat_turn(&state, "write once", Some(session));
        assert_eq!(
            response["availabilityCode"],
            "pending_confirmation_required",
            "{response}; events={}",
            state.events_json()
        );
        assert!(state.pending_failover.snapshot()[0].had_tool_activity);
    }

    #[test]
    fn failover_replay_context_does_not_cross_discord_category() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let old = active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        state.record_agent_event(&old.id, "assistant", "message", "category private answer");
        let mut sibling = state
            .registry
            .create_failover_sibling_session(&old.id, Provider::Codex, "codex".into())
            .unwrap();
        sibling.discord_category_id = Some("different-category".into());
        let prompt = prompt_user_with_session_context(&state, &sibling, "continue");
        assert!(!prompt.contains("category private answer"), "{prompt}");
    }

    #[test]
    fn failover_replay_after_tool_or_output_requires_confirmation() {
        for (tools, output) in [(true, false), (false, true)] {
            let mut config = RuntimeConfig::default();
            config.data_dir = None;
            let state = AppState::new(config);
            let original =
                active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
            let failure = crate::adapters::ProviderTurnFailure {
                detail: "weekly limit reached".into(),
                had_tool_activity: tools,
                had_effective_output: output,
            };
            let response =
                super::quota_failover_response(&state, &original, "keep pending", &failure, None)
                    .unwrap();
            assert_eq!(
                response["availabilityCode"],
                "pending_confirmation_required"
            );
            assert_eq!(response["session"]["provider"], "codex");
            assert_eq!(
                state.pending_failover.snapshot()[0].status,
                crate::pending_failover::PendingTurnStatus::NeedsConfirmation
            );
            assert_eq!(
                super::resume_recoverable_pending_turns_with(&state, 8, |_, _, _| panic!(
                    "unsafe replay"
                )),
                0
            );
        }
    }

    #[test]
    fn failover_replay_guard_two_quota_failures_stop_without_cycling() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.terminal_agents_enabled = false;
        let state = AppState::new(config);
        let session =
            active_session_for_turn(&state, &state.registry.ensure_active_butler_session());
        let base = std::env::temp_dir().join(format!(
            "pending-two-quotas-{}.cmd",
            crate::llm_sources::now_ms()
        ));
        let codex = base.with_extension("codex.cmd");
        fs::write(&base, "@echo off\r\necho {\"type\":\"result\",\"is_error\":true,\"result\":\"weekly limit reached\"}\r\n").unwrap();
        fs::write(&codex, "@echo off\r\necho {\"type\":\"turn.failed\",\"error\":{\"message\":\"weekly limit reached\"}}\r\n").unwrap();
        let _a = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            "cmd".into(),
            vec!["/C".into(), base.display().to_string()],
        );
        let _b = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            "cmd".into(),
            vec!["/C".into(), codex.display().to_string()],
        );
        let response = run_default_chat_turn(&state, "bounded retry", Some(session));
        assert_eq!(
            response["availabilityCode"], "all_sources_exhausted",
            "{response}"
        );
        let rows = state.pending_failover.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].status,
            crate::pending_failover::PendingTurnStatus::Exhausted
        );
        assert_eq!(rows[0].attempted_source_ids, vec!["claude", "codex"]);
        assert_eq!(rows[0].attempt_count, 1);
    }

    #[test]
    fn failover_all_exhausted_returns_before_starting_any_runner() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.terminal_agents_enabled = false;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        for (id, provider) in [("claude", Provider::Claude), ("codex", Provider::Codex)] {
            state
                .provider_failover
                .block_source(id, provider, 1, None, "quota", None)
                .unwrap();
        }

        let response = run_default_chat_turn(&state, "不應執行", Some(bound));

        assert_eq!(response["availabilityCode"], "all_sources_exhausted");
        assert!(
            response["event"]["text"]
                .as_str()
                .is_some_and(|text| text.contains("使用量已滿"))
        );
        let events: serde_json::Value = serde_json::from_str(&state.events_json()).unwrap();
        assert!(!events.as_array().unwrap().iter().any(|event| {
            event["role"] == "assistant"
                && event["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("使用量已滿"))
        }));
    }

    #[test]
    fn failover_feature_flag_off_keeps_the_bound_source() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.provider_failover_enabled = false;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 1, None, "quota", None)
            .unwrap();

        let (same, switched) = route_session_for_turn(&state, &bound).unwrap();

        assert!(!switched);
        assert_eq!(same.id, bound.id);
        assert_eq!(same.source_id.as_deref(), Some("claude"));
    }

    #[test]
    fn feature_flag_off_uses_legacy_quota_pause_without_source_block() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.provider_failover_enabled = false;
        config.terminal_agents_enabled = false;
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_active_butler_session();
        let script_path = std::env::temp_dir().join(format!(
            "clitalk-legacy-quota-{}-{}.cmd",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        fs::write(
            &script_path,
            "@echo off\r\necho You've hit your session limit - resets 9am (Region/City) 1>&2\r\nexit /b 1\r\n",
        )
        .unwrap();
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Claude,
            String::from("cmd"),
            vec![String::from("/C"), script_path.display().to_string()],
        );

        let response = run_default_chat_turn(&state, "legacy", Some(session));

        assert!(response.get("availabilityCode").is_none(), "{response}");
        assert!(state.quota_pause_snapshot().is_some());
        assert!(state.provider_failover.snapshot().sources.is_empty());
        let _ = fs::remove_file(script_path);
    }

    #[test]
    fn failover_nonquota_failures_do_not_block_or_switch_sources() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);

        for detail in [
            "authentication failed: please login again",
            "provider command timed out",
            "failed to start provider executable: file not found",
            "HTTP 429 too many requests",
        ] {
            assert!(
                quota_failover_response(
                    &state,
                    &bound,
                    "hello",
                    &crate::adapters::ProviderTurnFailure {
                        detail: detail.into(),
                        ..Default::default()
                    },
                    None
                )
                .is_none()
            );
            crate::provider_guard::handle_source_failure(
                &state,
                &Provider::Claude,
                "claude",
                detail,
                None,
            );

            assert!(
                state
                    .provider_failover
                    .snapshot()
                    .sources
                    .get("claude")
                    .is_none_or(|source| !source.blocked),
                "non-quota failure must not persist a source block: {detail}"
            );
            let (same, switched) = route_session_for_turn(&state, &bound).unwrap();
            assert!(!switched, "non-quota failure must not switch: {detail}");
            assert_eq!(same.id, bound.id);
        }
    }

    #[test]
    fn failover_recovery_switches_the_next_turn_back_to_the_butler_provider() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.default_provider = String::from("codex");
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        assert_eq!(bound.provider, Provider::Claude);
        state
            .provider_failover
            .block_source("claude", Provider::Claude, 1, None, "quota", None)
            .unwrap();

        let (fallback, switched) = route_session_for_turn(&state, &bound).unwrap();
        assert!(switched);
        assert_eq!(fallback.provider, Provider::Codex);
        state
            .provider_failover
            .unblock_source("claude", Some(2))
            .unwrap();

        let (recovered, switched_back) = route_session_for_turn(&state, &fallback).unwrap();
        assert!(switched_back);
        assert_eq!(recovered.provider, Provider::Claude);
        assert_eq!(recovered.source_id.as_deref(), Some("claude"));
    }

    #[test]
    fn logged_out_claude_routes_to_codex_until_login_is_rechecked() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let legacy = state.registry.ensure_active_butler_session();
        let bound = active_session_for_turn(&state, &legacy);
        assert_eq!(bound.provider, Provider::Claude);
        let detail = "Failed to authenticate: OAuth session expired and could not be refreshed";
        assert!(crate::provider_failover::fails_over_to_next_source(
            detail, None
        ));

        crate::provider_guard::handle_source_failure(
            &state,
            &Provider::Claude,
            "claude",
            detail,
            None,
        );
        let status = state.registry.llm_sources_state().status["claude"].clone();
        assert_eq!(status.logged_in, Some(false));
        let (fallback, switched) = route_session_for_turn(&state, &bound).unwrap();
        assert!(switched);
        assert_eq!(fallback.provider, Provider::Codex);
        crate::provider_guard::handle_source_failure(
            &state,
            &Provider::Claude,
            "claude",
            detail,
            None,
        );
        assert_eq!(state.events_json().matches("已登出").count(), 1);

        let still_out = crate::maintenance::recheck_logged_out_sources_with(&state, |_| {
            crate::llm_sources::LlmSourceStatus {
                logged_in: Some(false),
                ..Default::default()
            }
        });
        assert_eq!(still_out, 0);
        let recovered = crate::maintenance::recheck_logged_out_sources_with(&state, |source| {
            crate::llm_sources::LlmSourceStatus {
                logged_in: Some(source.id == "claude"),
                ..Default::default()
            }
        });
        assert_eq!(recovered, 1);
        assert!(state.events_json().contains("已重新登入"));
        let (back, switched_back) = route_session_for_turn(&state, &fallback).unwrap();
        assert!(switched_back);
        assert_eq!(back.provider, Provider::Claude);
    }

    /// 以 `reset_butler_session` 換新預設管家 session（封存舊的、開新的）。
    fn replace_default_butler_session(state: &AppState) -> crate::model::Session {
        state.registry.reset_butler_session(
            String::from("butler_default"),
            String::from("Butler session"),
            Provider::Claude,
            String::from("."),
        )
    }

    #[test]
    fn prompt_uses_previous_archived_sibling_after_session_reset() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let old = state.registry.ensure_active_butler_session();
        state.record_agent_event(old.id.clone(), "user", "user", "換新前問題");
        state.record_agent_event(old.id.clone(), "butler_default", "message", "換新前回答");
        let new_session = replace_default_butler_session(&state);

        let prompt = prompt_user_with_session_context(&state, &new_session, "換新後問題");

        assert!(prompt.contains("換新前問題"));
        assert!(prompt.contains("換新前回答"));
        assert!(prompt.contains("換新後問題"));
    }

    #[test]
    fn archived_session_id_resolves_to_active_sibling_before_preflight() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.allow_adapter_execution = false;
        let state = Arc::new(AppState::new(config));
        let old = state.registry.ensure_active_butler_session();
        let new_session = replace_default_butler_session(&state);

        let response = preflight_message(
            &state,
            None,
            json!({
                "sessionId": old.id,
            }),
        );

        assert_eq!(response["ok"], true);
        assert_eq!(response["switched"], false);
        assert_eq!(response["session"]["id"], new_session.id);
        assert_eq!(response["session"]["provider"], "claude");
    }

    #[test]
    fn discord_butler_prompt_has_discord_scope() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        state.registry.configure_discord_for_test();
        let session = state
            .registry
            .ensure_butler_session("butler_dd")
            .expect("discord butler session");

        let prompt = resolve_butler_system_prompt(&state, session.root_agent_id.as_deref());

        assert!(prompt.contains("Discord subsystem under CliTalkAgent's system butler"));
        assert!(prompt.contains("channel routing"));
        assert!(prompt.contains("Take active ownership"));
        assert!(prompt.contains("do not over-apologize"));
    }

    #[test]
    fn butler_prompt_carries_self_profile_instruction_when_persisted() {
        let dir = std::env::temp_dir().join("clitalk-identity-instruction");
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_active_butler_session();

        let prompt = resolve_butler_system_prompt(&state, session.root_agent_id.as_deref());
        assert!(prompt.contains("read_my_identity"), "{prompt}");
        assert!(prompt.contains("update_my_identity"), "{prompt}");
        assert!(prompt.contains("穩定偏好"), "{prompt}");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn butler_prompt_omits_self_profile_instruction_without_data_dir() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));
        let session = state.registry.ensure_active_butler_session();

        let prompt = resolve_butler_system_prompt(&state, session.root_agent_id.as_deref());
        assert!(!prompt.contains("update_my_identity"), "{prompt}");
    }

    /// 修正片語判為 true；一般敘述或含「錯誤」但非修正記憶者判為 false。
    #[test]
    fn is_correction_flags_phrases() {
        assert!(is_correction("你記錯了，我住新竹"));
        assert!(is_correction("不是這樣"));
        assert!(is_correction("這樣不對"));
        assert!(is_correction("You're wrong about that"));
        assert!(is_correction("no, that's not right"));

        assert!(!is_correction("幫我規劃花園"));
        assert!(!is_correction("好的，謝謝"));
        assert!(!is_correction("錯誤訊息在哪"));
        assert!(!is_correction("what's wrong with this code"));
    }

    /// 組一個只有 SQLite 鏡像的 MemoryStore。
    fn sqlite_only_store(dir: &std::path::Path) -> crate::memory_store::MemoryStore {
        use crate::memory_db::SqliteBackend;
        use crate::memory_runtime::MemoryDb;
        std::fs::create_dir_all(dir).expect("mkdir");
        let mirror_path = dir.join("mirror.sqlite3");
        let sqlite = Arc::new(SqliteBackend::open(&mirror_path).expect("open sqlite"));
        let db = MemoryDb { pg: None, sqlite };
        crate::memory_store::MemoryStore::with_db(Some(dir.to_path_buf()), Some(db))
    }

    #[test]
    fn settle_pending_trust_positive_correction_and_cap() {
        use crate::memory_store::{SaveMemoryInput, SearchMemoryInput};
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-a1-settle-{unique}"));
        let store = sqlite_only_store(&dir);
        let save = |text: &str| {
            store
                .save(SaveMemoryInput {
                    scope: None,
                    text: text.to_string(),
                    tags: None,
                    source: None,
                })
                .expect("save")
                .id
        };
        let trust_of = |id: &str| {
            store
                .search_ranked(SearchMemoryInput {
                    query: "settle".to_string(),
                    limit: Some(50),
                    scope: None,
                    tags: None,
                })
                .expect("search")
                .into_iter()
                .find(|h| h.entry.id == *id)
                .map(|h| h.entry.trust_score)
                .expect("found")
        };

        let pos = save("settle positive alpha");
        let (g, l) = settle_pending_trust(&store, &[pos.clone()], false, |_| true);
        assert_eq!((g, l), (1, 0));
        assert!((trust_of(&pos) - 0.52).abs() < 1e-5);

        let neg = save("settle correction beta");
        let (g, l) = settle_pending_trust(&store, &[neg.clone()], true, |_| false);
        assert_eq!((g, l), (0, 1));
        assert!((trust_of(&neg) - 0.45).abs() < 1e-5);

        let cap = save("settle capped gamma");
        let (g, l) = settle_pending_trust(&store, &[cap.clone()], false, |_| false);
        assert_eq!((g, l), (0, 0));
        assert!((trust_of(&cap) - 0.5).abs() < 1e-5);

        let _ = std::fs::remove_dir_all(dir);
    }
}

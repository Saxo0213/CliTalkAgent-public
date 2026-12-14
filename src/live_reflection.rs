use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::memory_inject::{MEMORY_FENCE_CLOSE, MEMORY_FENCE_OPEN};
use crate::memory_store::LOCAL_PRINCIPAL;
use crate::model::Session;
use crate::state::{AgentEvent, AppState};

const TRANSCRIPT_MAX_TURNS: usize = 150;

const JSONL_TAIL_READ_BYTES: u64 = 8 * 1024 * 1024;

const TRANSCRIPT_TRUNCATED_MARKER: &str = "（僅顯示最近對話；較早歷史已省略）";

/// 從 session 的 `root_agent_id` 推導平台標籤（telegram / discord / butler / legacy / web）。
fn platform_of(session: &Session) -> &'static str {
    let agent = session.root_agent_id.as_deref().unwrap_or("");
    if agent.starts_with("telegram_user_") {
        "telegram"
    } else if agent.starts_with("discord_user_") {
        "discord"
    } else if agent.starts_with("butler_") {
        "butler"
    } else if matches!(session.kind, crate::model::SessionKind::Legacy) {
        "legacy"
    } else {
        "web"
    }
}

/// 判定 session 是否為操作者本人可看全文（owner-viewable）。
/// 無 root agent 或推不出平台身分 key → true；推得出則解析 principal，僅解析為 `LOCAL_PRINCIPAL` 時為 true；
/// 沒有 memory_db 無法解析時視為別人（false）。
pub fn is_owner_viewable(state: &AppState, session: &Session) -> bool {
    let Some(agent_id) = session.root_agent_id.as_deref() else {
        return true;
    };
    let Some(identity_key) = crate::memory_runtime::identity_key_for_agent(agent_id) else {
        return true;
    };
    match &state.memory_db {
        Some(db) => crate::memory_runtime::resolve_principal(db, &identity_key) == LOCAL_PRINCIPAL,
        None => false,
    }
}

/// 由 live 狀態推 session 目前狀態，推不出時退回最後事件種類。回 `"idle"` / `"thinking"` / `"running-tool"`。
fn derive_status(state: &AppState, session: &Session, events: &[AgentEvent]) -> &'static str {
    let active = state
        .active_turn_session_ids()
        .iter()
        .any(|id| id == &session.id);
    if active {
        let agent_id = session.root_agent_id.as_deref().unwrap_or("");
        if !agent_id.is_empty() && state.turn_status(agent_id).is_some() {
            return "running-tool";
        }
        return "thinking";
    }
    match events.last().map(|event| event.kind.as_str()) {
        Some("user") => "thinking",
        _ => "idle",
    }
}

/// 回傳一個 session 的純 metadata（不含訊息內容）。
fn session_metadata(state: &AppState, session: &Session, events: &[AgentEvent]) -> Value {
    let last_activity = events.last().map(|event| event.timestamp_ms);
    json!({
        "id": session.id,
        "name": session.name,
        "platform": platform_of(session),
        "status": derive_status(state, session, events),
        "lastActivityMs": last_activity,
        "turnCount": turn_count(events),
    })
}

/// 以 user 事件數計算回合數。
fn turn_count(events: &[AgentEvent]) -> usize {
    events.iter().filter(|event| event.kind == "user").count()
}

/// `GET /api/activity` 的 body：對每個 session 回純 metadata。
pub fn activity_snapshot(state: &AppState, include_archived: bool) -> Value {
    let sessions = state.registry.list_sessions(include_archived);
    let items: Vec<Value> = sessions
        .iter()
        .map(|session| {
            let events = state.agent_events_for_session(&session.id);
            session_metadata(state, session, &events)
        })
        .collect();
    json!({ "sessions": items })
}

/// 去掉文字中的 memory fence 區塊（`<memory-context>…</memory-context>` 與其後換行），有開無閉則保留原樣。
pub fn strip_memory_fence(text: &str) -> String {
    let mut remaining = text.to_string();
    loop {
        let Some(open) = remaining.find(MEMORY_FENCE_OPEN) else {
            break;
        };
        let after_open = open + MEMORY_FENCE_OPEN.len();
        let Some(rel_close) = remaining[after_open..].find(MEMORY_FENCE_CLOSE) else {
            break;
        };
        let close_end = after_open + rel_close + MEMORY_FENCE_CLOSE.len();
        let mut tail_start = close_end;
        let bytes = remaining.as_bytes();
        while tail_start < bytes.len() && (bytes[tail_start] == b'\n' || bytes[tail_start] == b'\r')
        {
            tail_start += 1;
        }
        remaining = format!("{}{}", &remaining[..open], &remaining[tail_start..]);
    }
    remaining.trim().to_string()
}

const INJECTED_USER_TAGS: &[&str] = &[
    "system-reminder",
    "command-message",
    "command-name",
    "command-args",
    "task-notification",
    "task-id",
    "output-file",
    "tool-use-id",
    "ide_opened_file",
    "ide_closed_file",
    "ide_diagnostics",
    "ide_selection",
    "local-command-stdout",
    "local-command-stderr",
    "system-updates",
    "tool-progress-token",
];

/// 從 `text` 剝掉所有 `<tag>…</tag>` 區塊（連同其後換行）；有開無閉則不動。
fn strip_tagged_block(text: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut remaining = text.to_string();
    loop {
        let Some(start) = remaining.find(&open) else {
            break;
        };
        let after = start + open.len();
        let Some(rel) = remaining[after..].find(&close) else {
            break;
        };
        let end = after + rel + close.len();
        let mut tail = end;
        let bytes = remaining.as_bytes();
        while tail < bytes.len() && (bytes[tail] == b'\n' || bytes[tail] == b'\r') {
            tail += 1;
        }
        remaining = format!("{}{}", &remaining[..start], &remaining[tail..]);
    }
    remaining
}

/// 剝除 user 文字中所有注入的機器區塊（見 INJECTED_USER_TAGS）。
pub fn strip_injected_user_text(text: &str) -> String {
    let mut out = text.to_string();
    for tag in INJECTED_USER_TAGS {
        out = strip_tagged_block(&out, tag);
    }
    out.trim().to_string()
}

/// 把 agent_event 對應成 transcript 角色；非對話類事件回 None。
fn role_of(event: &AgentEvent) -> Option<&'static str> {
    match event.kind.as_str() {
        "user" => Some("user"),
        "message" | "external" => Some("assistant"),
        _ => None,
    }
}

/// 找出某段 claude 對話（`provider_session_id`）的 `.jsonl` transcript 檔。
/// 在 `~/.claude/projects` 各子目錄下找 `<id>.jsonl`；多份命中時由 [`pick_claude_transcript`] 挑選。
/// `cwd` 為該 session 實際的工作目錄，可為 None。
pub(crate) fn claude_transcript_path(
    provider_session_id: &str,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    let projects = PathBuf::from(home).join(".claude").join("projects");
    pick_claude_transcript(&projects, provider_session_id, cwd)
}

/// 在 `projects` 底下挑出 `<id>.jsonl`。0 份回 None、1 份直接回傳；
/// 多份時依序：資料夾名對得上 `cwd` 者、mtime 最新者、路徑字典序最大者。
fn pick_claude_transcript(
    projects: &Path,
    provider_session_id: &str,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let file_name = format!("{provider_session_id}.jsonl");
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(projects).ok()?.flatten() {
        let candidate = entry.path().join(&file_name);
        if candidate.is_file() {
            candidates.push(candidate);
        }
    }
    if candidates.len() <= 1 {
        return candidates.pop();
    }

    if let Some(slug) = cwd.map(claude_project_slug) {
        if let Some(hit) = candidates.iter().find(|path| {
            path.parent()
                .and_then(Path::file_name)
                .is_some_and(|name| same_project_dir(&name.to_string_lossy(), &slug))
        }) {
            return Some(hit.clone());
        }
    }

    candidates.into_iter().max_by_key(|path| {
        let mtime = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok();
        (mtime, path.clone())
    })
}

/// 把工作目錄路徑轉成 Claude Code 的 project 資料夾名：非英數字元一律換成 `-`。
fn claude_project_slug(cwd: &Path) -> String {
    cwd.to_string_lossy()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect()
}

/// 資料夾名是否對應同一個 cwd；忽略大小寫與結尾的 `-`。
fn same_project_dir(dir_name: &str, slug: &str) -> bool {
    dir_name
        .trim_end_matches('-')
        .eq_ignore_ascii_case(slug.trim_end_matches('-'))
}

/// 讀 `.jsonl` 的檔尾段（最多 `JSONL_TAIL_READ_BYTES`），回 `(內容, 是否截斷)`。
fn read_jsonl_tail(path: &Path) -> std::io::Result<(String, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(JSONL_TAIL_READ_BYTES);
    let truncated = start > 0;
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((len - start) as usize);
    file.read_to_end(&mut buf)?;
    Ok((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

/// 從 content（字串或 block 陣列）抽出對話文字與 tool_use 清單 `{name, detail}`；`tool_result` 不計入文字。
fn extract_text_and_tools(content: Option<&Value>) -> (String, Vec<Value>) {
    match content {
        Some(Value::String(text)) => (text.clone(), Vec::new()),
        Some(Value::Array(blocks)) => {
            let mut text = String::new();
            let mut tools = Vec::new();
            for block in blocks {
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(piece) = block.get("text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(piece);
                        }
                    }
                    Some("tool_use") => {
                        let name = block.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let detail = summarize_tool_input(block.get("input"));
                        tools.push(json!({ "name": name, "detail": detail }));
                    }
                    _ => {}
                }
            }
            (text, tools)
        }
        _ => (String::new(), Vec::new()),
    }
}

/// 把 tool_use 的 input 物件壓成一行摘要：取前 3 個欄位 `key: value`，值過長截斷；非物件回空字串。
fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(Value::Object(map)) = input else {
        return String::new();
    };
    let mut parts: Vec<String> = Vec::new();
    for (key, value) in map.iter().take(3) {
        let rendered = match value {
            Value::String(s) => s.clone(),
            Value::Null => continue,
            other => other.to_string(),
        };
        let rendered = rendered.replace(['\n', '\r'], " ");
        let rendered = if rendered.chars().count() > 80 {
            let mut s: String = rendered.chars().take(79).collect();
            s.push('…');
            s
        } else {
            rendered
        };
        parts.push(format!("{key}: {rendered}"));
    }
    parts.join(" · ")
}

/// 從 user 文字的「Local file path: <path>」行解析圖片附件，
/// 回 `[{name,kind:"image",url:"/api/attachment/<file>"}]`；只收 attachments 目錄下、圖片副檔名的檔。
fn image_attachments_from_text(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("Local file path:") else {
            continue;
        };
        let path = rest.trim();
        if !path.contains("attachments") {
            continue;
        }
        let file = path.rsplit(['/', '\\']).next().unwrap_or(path).trim();
        let lower = file.to_ascii_lowercase();
        let is_image = [".png", ".jpg", ".jpeg", ".gif", ".webp"]
            .iter()
            .any(|ext| lower.ends_with(ext));
        if file.is_empty() || !is_image {
            continue;
        }
        out.push(json!({
            "name": file,
            "kind": "image",
            "url": format!("/api/attachment/{file}"),
        }));
    }
    out
}

/// 解析 JSONL transcript 為回合 `[{role,text,tools?,ts}]`。
/// 只取 user / assistant 對話（user 去 memory fence 與注入區塊），略過 meta、側鏈、通知與純 tool_result 行，
/// 只保留最後 `TRANSCRIPT_MAX_TURNS` 回合。`tail_truncated` 為真或回合數超限時，最前面補一則 `system` marker。
fn turns_from_claude_jsonl(content: &str, tail_truncated: bool) -> Vec<Value> {
    let mut turns: Vec<Value> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let origin_kind = entry
            .get("origin")
            .and_then(|origin| origin.get("kind"))
            .and_then(Value::as_str);
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
            || matches!(origin_kind, Some("task-notification"))
        {
            continue;
        }
        let role = match entry.get("type").and_then(Value::as_str) {
            Some("user") => "user",
            Some("assistant") => "assistant",
            _ => continue,
        };
        let content = entry
            .get("message")
            .and_then(|message| message.get("content"));
        let (text, tools) = extract_text_and_tools(content);
        let text = if role == "user" {
            strip_injected_user_text(&strip_memory_fence(&text))
        } else {
            text
        };
        if text.trim().is_empty() && tools.is_empty() {
            continue;
        }
        let mut turn = json!({ "role": role, "text": text, "ts": 0 });
        if !tools.is_empty() {
            if let Value::Object(map) = &mut turn {
                map.insert("tools".into(), Value::Array(tools));
            }
        }
        if role == "user" {
            let imgs = image_attachments_from_text(&text);
            if !imgs.is_empty() {
                if let Value::Object(map) = &mut turn {
                    map.insert("attachments".into(), Value::Array(imgs));
                }
            }
        }
        turns.push(turn);
    }
    let capped = turns.len() > TRANSCRIPT_MAX_TURNS;
    if capped {
        turns = turns.split_off(turns.len() - TRANSCRIPT_MAX_TURNS);
    }
    if (tail_truncated || capped) && !turns.is_empty() {
        let mut marked =
            vec![json!({ "role": "system", "text": TRANSCRIPT_TRUNCATED_MARKER, "ts": 0 })];
        marked.append(&mut turns);
        turns = marked;
    }
    turns
}

/// `GET /api/session/<id>/transcript` 的 body。
/// 找不到 session → `{ownerViewable:false, error}`；別人的 session（非 God）→ `{ownerViewable:false, ...metadata}`，無內容；
/// 本人或 God → `{ownerViewable:true, ...metadata, turns}`，並接上 failover 前代 session 的回合至上限。
pub fn transcript(state: &AppState, session_id: &str, requester_is_god: bool) -> Value {
    let mut body = session_transcript(state, session_id, requester_is_god);
    if body["ownerViewable"] != true {
        return body;
    }
    let Some(mut session) = state.registry.find_session(session_id) else {
        return body;
    };
    let mut turns = body["turns"].as_array().cloned().unwrap_or_default();
    let mut visited = std::collections::HashSet::from([session.id.clone()]);
    while turns.len() < TRANSCRIPT_MAX_TURNS {
        let Some(previous) = state.registry.failover_predecessor(&session) else {
            break;
        };
        if !visited.insert(previous.id.clone()) {
            break;
        }
        let prior = session_transcript(state, &previous.id, requester_is_god);
        if prior["ownerViewable"] != true {
            break;
        }
        let mut history = prior["turns"].as_array().cloned().unwrap_or_default();
        history.append(&mut turns);
        turns = history;
        session = previous;
    }
    if turns.len() > TRANSCRIPT_MAX_TURNS {
        turns = turns.split_off(turns.len() - TRANSCRIPT_MAX_TURNS);
    }
    body["turns"] = Value::Array(turns);
    body
}

fn session_transcript(state: &AppState, session_id: &str, requester_is_god: bool) -> Value {
    let mut body = session_transcript_body(state, session_id, requester_is_god);
    if body["ownerViewable"] != true {
        return body;
    }
    let mut notices: Vec<Value> = state
        .agent_events_for_session(session_id)
        .into_iter()
        .filter(|event| event.kind == "provider_switch")
        .map(|event| json!({"role":"system", "text":event.text, "ts":event.timestamp_ms}))
        .collect();
    if !notices.is_empty() {
        notices.extend(body["turns"].as_array().cloned().unwrap_or_default());
        body["turns"] = Value::Array(notices);
    }
    body
}

fn session_transcript_body(state: &AppState, session_id: &str, requester_is_god: bool) -> Value {
    let Some(session) = state.registry.find_session(session_id) else {
        return json!({ "ownerViewable": false, "error": "session not found" });
    };
    let events = state.agent_events_for_session(session_id);

    if !requester_is_god && !is_owner_viewable(state, &session) {
        let mut meta = session_metadata(state, &session, &events);
        if let Value::Object(map) = &mut meta {
            map.insert("ownerViewable".into(), Value::Bool(false));
        }
        return meta;
    }

    if let Some(provider_id) = session
        .provider_session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter(|_| session.provider == crate::model::Provider::Claude)
    {
        let session_cwd = crate::session_spawn::resolve_session_cwd(state, &session);
        if let Some(path) = claude_transcript_path(provider_id, Some(&session_cwd)) {
            if let Ok((content, tail_truncated)) = read_jsonl_tail(&path) {
                let mut turns = turns_from_claude_jsonl(&content, tail_truncated);
                for turn in &mut turns {
                    turn["provider"] = json!(session.provider);
                }
                if !turns.is_empty() {
                    let mut meta = session_metadata(state, &session, &events);
                    if let Value::Object(map) = &mut meta {
                        map.insert("ownerViewable".into(), Value::Bool(true));
                        map.insert("resumeLinked".into(), Value::Bool(true));
                        map.insert("turns".into(), Value::Array(turns));
                    }
                    return meta;
                }
            }
        }
    }

    let mut turns: Vec<Value> = Vec::new();
    for event in events.iter().rev() {
        let Some(role) = role_of(event) else {
            continue;
        };
        let text = if role == "user" {
            strip_injected_user_text(&strip_memory_fence(&event.text))
        } else {
            event.text.clone()
        };
        if role == "user" && text.trim().is_empty() {
            continue;
        }
        let mut turn = json!({ "role": role, "text": text, "ts": event.timestamp_ms, "provider": session.provider });
        if !event.attachments.is_empty() {
            if let Value::Object(map) = &mut turn {
                map.insert("tools".into(), Value::from(event.attachments.len()));
            }
        }
        turns.push(turn);
        if turns.len() >= TRANSCRIPT_MAX_TURNS {
            break;
        }
    }
    turns.reverse();

    let mut meta = session_metadata(state, &session, &events);
    if let Value::Object(map) = &mut meta {
        map.insert("ownerViewable".into(), Value::Bool(true));
        map.insert("turns".into(), Value::Array(turns));
    }
    meta
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_inject::build_memory_context;

    #[test]
    fn provider_switch_notice_is_a_system_turn_not_an_assistant_reply() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session = state.registry.insert_session_for_test("mine", None);
        state.record_agent_event(&session.id, "system", "provider_switch", "已切換至 Claude");
        state.record_agent_event(&session.id, "assistant", "message", "answer");
        for _ in 0..2 {
            let body = transcript(&state, &session.id, true);
            let turns = body["turns"].as_array().unwrap();
            assert_eq!(turns.len(), 2);
            assert_eq!(turns[0]["role"], "system");
            assert_eq!(turns[0]["text"], "已切換至 Claude");
            assert_eq!(turns[1]["text"], "answer");
        }
    }

    #[test]
    fn failover_transcript_keeps_old_and_new_messages_without_other_users() {
        let mut config = crate::config::RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let old = state
            .registry
            .insert_session_for_test("mine", Some("discord_user_1"));
        let other = state
            .registry
            .insert_session_for_test("other", Some("discord_user_2"));
        state.record_agent_event(old.id.clone(), "discord_user_1", "user", "old question");
        state.record_agent_event(old.id.clone(), "discord_user_1", "message", "old answer");
        state.record_agent_event(
            other.id.clone(),
            "discord_user_2",
            "message",
            "private other answer",
        );
        let switched = state
            .registry
            .create_failover_sibling_session(
                &old.id,
                crate::model::Provider::Codex,
                String::from("codex"),
            )
            .unwrap();
        state.record_agent_event(
            switched.id.clone(),
            "discord_user_1",
            "user",
            "new question",
        );
        state.record_agent_event(
            switched.id.clone(),
            "discord_user_1",
            "message",
            "new answer",
        );
        let body = transcript(&state, &switched.id, true);
        let texts: Vec<_> = body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            texts,
            ["old question", "old answer", "new question", "new answer"]
        );
        let providers: Vec<_> = body["turns"]
            .as_array()
            .unwrap()
            .iter()
            .map(|turn| turn["provider"].as_str().unwrap_or("missing"))
            .collect();
        assert_eq!(providers, ["claude", "claude", "codex", "codex"]);
        assert!(
            transcript(&state, &switched.id, false)
                .get("turns")
                .is_none()
        );
    }

    #[test]
    fn strip_memory_fence_removes_injected_block() {
        let fenced = build_memory_context(&[String::from("使用者偏好繁體中文")]);
        assert!(fenced.contains(MEMORY_FENCE_OPEN));
        let injected = format!("{fenced}\n\n真正的使用者問題");
        let stripped = strip_memory_fence(&injected);
        assert_eq!(stripped, "真正的使用者問題");
        assert!(!stripped.contains(MEMORY_FENCE_OPEN));
        assert!(!stripped.contains(MEMORY_FENCE_CLOSE));
    }

    #[test]
    fn strip_memory_fence_passthrough_when_no_fence() {
        assert_eq!(strip_memory_fence("一般使用者輸入"), "一般使用者輸入");
    }

    #[test]
    fn strip_injected_user_text_removes_harness_blocks() {
        let raw = "<command-message>loop</command-message>\n<command-name>/loop</command-name>\n<command-args></command-args>\n真正的問題在這";
        assert_eq!(strip_injected_user_text(raw), "真正的問題在這");
        let sr = "<system-reminder>\nbig english reminder\n</system-reminder>\n我打的字";
        assert_eq!(strip_injected_user_text(sr), "我打的字");
        let ide = "<ide_opened_file>The user opened a file</ide_opened_file>\n問題";
        assert_eq!(strip_injected_user_text(ide), "問題");
        assert!(strip_injected_user_text("<tool-use-id>abc</tool-use-id>").is_empty());
        assert_eq!(strip_injected_user_text("乾淨的中文輸入"), "乾淨的中文輸入");
    }

    #[test]
    fn claude_jsonl_skips_ismeta_and_sidechain_entries() {
        let lines = [
            r##"{"type":"user","isMeta":true,"message":{"role":"user","content":"# /loop\n\nhuge english skill body"}}"##,
            r#"{"type":"user","isSidechain":true,"message":{"role":"user","content":"subagent chatter"}}"#,
            r#"{"type":"user","message":{"role":"user","content":"我真正的訊息"}}"#,
        ]
        .join("\n");
        let turns = turns_from_claude_jsonl(&lines, false);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].get("text").and_then(Value::as_str),
            Some("我真正的訊息")
        );
    }

    #[test]
    fn claude_jsonl_strips_command_meta_from_user_turn() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"<command-name>/loop</command-name>"},{"type":"text","text":"請繼續推進"}]}}"#;
        let turns = turns_from_claude_jsonl(line, false);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].get("text").and_then(Value::as_str),
            Some("請繼續推進")
        );
    }

    /// 建一個帶 mirror-only 記憶 DB 的 AppState。
    fn state_with_mirror_db(tag: &str) -> (AppState, std::path::PathBuf) {
        use crate::config::RuntimeConfig;
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-livref-{tag}-{ms}"));
        std::fs::create_dir_all(&dir).unwrap();
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            database_url: Some(String::new()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        assert!(state.memory_db.is_some(), "mirror DB should be present");
        (state, dir)
    }

    #[test]
    fn other_principal_session_is_metadata_only_no_content() {
        let (state, dir) = state_with_mirror_db("other");
        let session = state
            .registry
            .insert_session_for_test("別人的 TG 對話", Some("telegram_user_99"));
        state.record_agent_event(session.id.clone(), "telegram_user_99", "user", "祕密問題");
        state.record_agent_event(
            session.id.clone(),
            "telegram_user_99",
            "message",
            "祕密回答",
        );

        assert!(!is_owner_viewable(&state, &session));

        let body = transcript(&state, &session.id, false);
        assert_eq!(body.get("ownerViewable"), Some(&Value::Bool(false)));
        assert!(body.get("turns").is_none(), "other 不可有 turns");
        let serialized = body.to_string();
        assert!(!serialized.contains("祕密問題"), "user 內容外洩");
        assert!(!serialized.contains("祕密回答"), "assistant 內容外洩");
        assert!(body.get("platform").is_some());
        assert_eq!(
            body.get("platform").and_then(Value::as_str),
            Some("telegram")
        );
        assert!(body.get("status").is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn god_requester_sees_full_turns_of_member_session() {
        let (state, dir) = state_with_mirror_db("god-member");
        let session = state
            .registry
            .insert_session_for_test("成員的 TG 對話", Some("telegram_user_99"));
        state.record_agent_event(session.id.clone(), "telegram_user_99", "user", "成員問題");
        state.record_agent_event(
            session.id.clone(),
            "telegram_user_99",
            "message",
            "成員回答",
        );

        assert!(!is_owner_viewable(&state, &session));

        let body = transcript(&state, &session.id, true);
        assert_eq!(body.get("ownerViewable"), Some(&Value::Bool(true)));
        let turns = body
            .get("turns")
            .and_then(Value::as_array)
            .expect("God 應看到 turns");
        assert_eq!(turns.len(), 2);

        let body_non_god = transcript(&state, &session.id, false);
        assert_eq!(body_non_god.get("ownerViewable"), Some(&Value::Bool(false)));
        assert!(body_non_god.get("turns").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_via_alias_session_returns_fence_stripped_content() {
        let (state, dir) = state_with_mirror_db("owner-alias");
        let db = state.memory_db.as_ref().unwrap();
        crate::memory_runtime::alias_identity(db, "telegram:7", LOCAL_PRINCIPAL);

        let session = state
            .registry
            .insert_session_for_test("操作者自己的 TG", Some("telegram_user_7"));
        let fenced = build_memory_context(&[String::from("使用者偏好繁體中文")]);
        let injected = format!("{fenced}\n\n真正的問題");
        state.record_agent_event(session.id.clone(), "telegram_user_7", "user", injected);
        state.record_agent_event(session.id.clone(), "telegram_user_7", "message", "助理回答");

        assert!(is_owner_viewable(&state, &session));
        let body = transcript(&state, &session.id, false);
        assert_eq!(body.get("ownerViewable"), Some(&Value::Bool(true)));
        let turns = body.get("turns").and_then(Value::as_array).expect("turns");
        assert_eq!(turns.len(), 2);
        let user_turn = &turns[0];
        assert_eq!(user_turn.get("role").and_then(Value::as_str), Some("user"));
        let user_text = user_turn.get("text").and_then(Value::as_str).unwrap();
        assert_eq!(user_text, "真正的問題");
        assert!(!user_text.contains(MEMORY_FENCE_OPEN), "fence 未去除");
        assert!(!user_text.contains(MEMORY_FENCE_CLOSE), "fence 未去除");
        assert_eq!(
            turns[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            turns[1].get("text").and_then(Value::as_str),
            Some("助理回答")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn butler_session_without_platform_identity_is_owner_viewable() {
        let (state, dir) = state_with_mirror_db("butler");
        let session = state
            .registry
            .insert_session_for_test("系統管家", Some("butler_default"));
        state.record_agent_event(session.id.clone(), "butler_default", "user", "操作者問題");
        state.record_agent_event(session.id.clone(), "butler_default", "message", "管家回答");

        assert!(is_owner_viewable(&state, &session));
        let body = transcript(&state, &session.id, false);
        assert_eq!(body.get("ownerViewable"), Some(&Value::Bool(true)));
        assert!(body.get("turns").and_then(Value::as_array).is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn activity_snapshot_never_includes_message_content() {
        let (state, dir) = state_with_mirror_db("activity");
        let session = state
            .registry
            .insert_session_for_test("別人的 TG", Some("telegram_user_55"));
        state.record_agent_event(
            session.id.clone(),
            "telegram_user_55",
            "user",
            "極機密內容字串",
        );
        state.record_agent_event(
            session.id.clone(),
            "telegram_user_55",
            "message",
            "另一段機密",
        );

        let snap = activity_snapshot(&state, false).to_string();
        assert!(!snap.contains("極機密內容字串"));
        assert!(!snap.contains("另一段機密"));
        assert!(snap.contains("telegram"));
        assert!(snap.contains("turnCount"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn platform_derivation() {
        let make = |agent: &str, kind: crate::model::SessionKind| Session {
            id: "s".into(),
            name: "n".into(),
            provider: crate::model::Provider::Claude,
            source_id: None,
            kind,
            root_agent_id: Some(agent.into()),
            parent_session_id: None,
            subsystem: None,
            display_role: None,
            cwd: ".".into(),
            created_at: 0,
            status: crate::model::SessionStatus::Active,
            provider_session_id: None,
            discord_category_id: None,
            completed_at: None,
            archived_at: None,
        };
        use crate::model::SessionKind;
        assert_eq!(
            platform_of(&make("telegram_user_42", SessionKind::Butler)),
            "telegram"
        );
        assert_eq!(
            platform_of(&make("discord_user_42", SessionKind::Butler)),
            "discord"
        );
        assert_eq!(
            platform_of(&make("butler_default", SessionKind::Butler)),
            "butler"
        );
        assert_eq!(
            platform_of(&make("project_foo", SessionKind::Legacy)),
            "legacy"
        );
        assert_eq!(
            platform_of(&make("project_foo", SessionKind::Butler)),
            "web"
        );
    }

    #[test]
    fn claude_jsonl_parses_user_assistant_skips_tool_noise() {
        let jsonl = r#"{"type":"summary","summary":"略"}
{"type":"user","message":{"role":"user","content":"幫我看一下"}}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"好的，我查查"},{"type":"tool_use","name":"Read","input":{}}]}}
{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"檔案內容"}]}}
{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"查到了"}]}}"#;
        let turns = turns_from_claude_jsonl(jsonl, false);
        assert_eq!(turns.len(), 3);
        assert_eq!(turns[0].get("role").and_then(Value::as_str), Some("user"));
        assert_eq!(
            turns[0].get("text").and_then(Value::as_str),
            Some("幫我看一下")
        );
        assert_eq!(
            turns[1].get("role").and_then(Value::as_str),
            Some("assistant")
        );
        assert_eq!(
            turns[1].get("text").and_then(Value::as_str),
            Some("好的，我查查")
        );
        assert_eq!(
            turns[1]
                .get("tools")
                .and_then(Value::as_array)
                .map(|a| a.len()),
            Some(1)
        );
        assert_eq!(turns[2].get("text").and_then(Value::as_str), Some("查到了"));
    }

    #[test]
    fn claude_jsonl_strips_memory_fence_on_user() {
        let fenced = build_memory_context(&[String::from("使用者偏好繁體中文")]);
        let line = json!({
            "type": "user",
            "message": { "role": "user", "content": format!("{fenced}\n\n真正的問題") }
        })
        .to_string();
        let turns = turns_from_claude_jsonl(&line, false);
        assert_eq!(turns.len(), 1);
        let text = turns[0].get("text").and_then(Value::as_str).unwrap();
        assert_eq!(text, "真正的問題");
        assert!(!text.contains(MEMORY_FENCE_OPEN));
    }

    #[test]
    fn claude_jsonl_tail_truncated_prepends_marker() {
        let line = r#"{"type":"user","message":{"role":"user","content":"最近一句"}}"#;
        let turns = turns_from_claude_jsonl(line, true);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].get("role").and_then(Value::as_str), Some("system"));
        assert_eq!(
            turns[0].get("text").and_then(Value::as_str),
            Some(TRANSCRIPT_TRUNCATED_MARKER)
        );
        assert_eq!(
            turns[1].get("text").and_then(Value::as_str),
            Some("最近一句")
        );
    }

    #[test]
    fn claude_jsonl_cap_truncates_and_marks() {
        let mut jsonl = String::new();
        let total = TRANSCRIPT_MAX_TURNS + 5;
        for i in 0..total {
            jsonl.push_str(&format!(
                "{{\"type\":\"user\",\"message\":{{\"role\":\"user\",\"content\":\"m{i}\"}}}}\n"
            ));
        }
        let turns = turns_from_claude_jsonl(&jsonl, false);
        assert_eq!(turns.len(), TRANSCRIPT_MAX_TURNS + 1);
        assert_eq!(turns[0].get("role").and_then(Value::as_str), Some("system"));
        assert_eq!(
            turns.last().unwrap().get("text").and_then(Value::as_str),
            Some(format!("m{}", total - 1).as_str())
        );
        assert_eq!(turns[1].get("text").and_then(Value::as_str), Some("m5"));
    }

    #[test]
    fn claude_jsonl_no_truncation_no_marker() {
        let line = r#"{"type":"user","message":{"role":"user","content":"唯一一句"}}"#;
        let turns = turns_from_claude_jsonl(line, false);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].get("role").and_then(Value::as_str), Some("user"));
    }

    /// 造一個假的 projects 根目錄。
    fn fake_projects_root(tag: &str) -> PathBuf {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-projects-{tag}-{ns}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 在 `projects/<dir_name>/` 放一份 `<id>.jsonl`，並把 mtime 設成 UNIX_EPOCH + `age_secs`。
    fn put_transcript(projects: &Path, dir_name: &str, id: &str, age_secs: u64) -> PathBuf {
        let dir = projects.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{id}.jsonl"));
        std::fs::write(&path, format!("{{\"dir\":\"{dir_name}\"}}\n")).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(age_secs))
            .unwrap();
        path
    }

    #[test]
    fn transcript_path_picks_newest_when_id_exists_in_several_project_dirs() {
        let projects = fake_projects_root("dup");
        let id = "conv-abc";
        let old = put_transcript(&projects, "E--AgentLegacy--agents-nova", id, 1_000);
        let new = put_transcript(&projects, "E--AgentRuntime--agents-nova", id, 2_000);
        assert!(old < new, "測試前提：read_dir 的字典序讓舊的排前面");

        assert_eq!(pick_claude_transcript(&projects, id, None), Some(new));
        std::fs::remove_dir_all(&projects).ok();
    }

    #[test]
    fn transcript_path_prefers_dir_matching_session_cwd() {
        let projects = fake_projects_root("cwd");
        let id = "conv-cwd";
        let live = put_transcript(
            &projects,
            "E--AgentRuntime--clitalk-rust-agents-nova",
            id,
            1_000,
        );
        let _stale = put_transcript(
            &projects,
            "E--LegacyApp--clitalk-rust-agents-nova",
            id,
            9_999,
        );
        let cwd = PathBuf::from("E:\\AgentRuntime\\.clitalk-rust\\agents\\nova");
        assert_eq!(
            pick_claude_transcript(&projects, id, Some(&cwd)),
            Some(live)
        );
        std::fs::remove_dir_all(&projects).ok();
    }

    #[test]
    fn transcript_path_single_hit_is_unchanged() {
        let projects = fake_projects_root("single");
        let id = "conv-single";
        let only = put_transcript(&projects, "E--Somewhere-Else", id, 1_000);
        assert_eq!(
            pick_claude_transcript(&projects, id, None),
            Some(only.clone())
        );
        let cwd = PathBuf::from("E:\\AgentRuntime");
        assert_eq!(
            pick_claude_transcript(&projects, id, Some(&cwd)),
            Some(only)
        );
        std::fs::remove_dir_all(&projects).ok();
    }

    #[test]
    fn transcript_path_none_when_no_hit() {
        let projects = fake_projects_root("none");
        put_transcript(&projects, "E--AgentRuntime", "another-conv", 1_000);
        assert_eq!(
            pick_claude_transcript(&projects, "conv-missing", None),
            None
        );
        assert_eq!(
            pick_claude_transcript(&projects.join("nope"), "conv-missing", None),
            None
        );
        std::fs::remove_dir_all(&projects).ok();
    }

    #[test]
    fn claude_project_slug_matches_observed_layout() {
        let slug = claude_project_slug(Path::new(
            "E:\\AgentRuntime\\.clitalk-rust\\agents\\butler\\default",
        ));
        assert_eq!(slug, "E--AgentRuntime--clitalk-rust-agents-butler-default");
        assert!(same_project_dir(
            "e--agentruntime--clitalk-rust-agents-butler-default",
            &slug
        ));
        assert!(same_project_dir(
            "E--AgentRuntime--clitalk-rust-agents-butler-default-",
            &slug
        ));
        assert!(!same_project_dir("E--LegacyApp-system-butler", &slug));
    }
}

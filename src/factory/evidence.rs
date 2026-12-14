use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use super::model::{
    ConversationMessage, Evidence, EvidenceFile, EvidenceMiss, Origin, RejectedFile, Speaker,
};
use crate::state::{AgentEvent, AppState};

pub const CONVERSATION_MAX_MESSAGES: usize = 10;
pub const CONVERSATION_MESSAGE_MAX_CHARS: usize = 800;
pub const EVIDENCE_QUOTE_MAX_MATCHES: usize = 5;
pub const EVIDENCE_RANGE_MAX_MESSAGES: usize = 40;
pub const EVIDENCE_MAX_MESSAGES: usize = 80;
pub const EVIDENCE_MAX_POINTERS: usize = 20;
const EVIDENCE_QUOTE_RECORD_MAX_CHARS: usize = 300;
pub const EVIDENCE_FILES_MAX: usize = 5;
pub const EVIDENCE_FILE_MAX_BYTES: usize = 20 * 1024;
const EVIDENCE_FILE_PATHS_MAX: usize = 20;
const EVIDENCE_PATH_RECORD_MAX_CHARS: usize = 260;

/// 助理在 `evidence` 裡給的一個指標。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pointer {
    Quote(String),
    Range { from: String, to: String },
}

/// 截到 `max` 字元，超過加「…」。
pub fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let head: String = text.chars().take(max).collect();
        format!("{head}…")
    } else {
        text.to_string()
    }
}

/// 解析 `evidence`：元素是 `{"quote"}`、`{"from","to"}` 或字串（當引用）。其餘記成查無原文。
pub fn parse_pointers(value: Option<&Value>) -> (Vec<Pointer>, Vec<EvidenceMiss>) {
    let items: Vec<&Value> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    };
    let mut pointers = Vec::new();
    let mut misses = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        let pointer = match item {
            Value::String(quote) => Some(Pointer::Quote(quote.clone())),
            Value::Object(map) => {
                let field = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
                match (field("quote"), field("from"), field("to")) {
                    (Some(quote), _, _) => Some(Pointer::Quote(quote)),
                    (None, Some(from), Some(to)) => Some(Pointer::Range { from, to }),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(pointer) = pointer else {
            misses.push(EvidenceMiss {
                reason: format!(
                    "第 {} 個佐證格式不符（只接受 {{\"quote\"}} 或 {{\"from\",\"to\"}}），系統沒有採用",
                    index + 1
                ),
                ..EvidenceMiss::default()
            });
            continue;
        };
        if pointers.len() >= EVIDENCE_MAX_POINTERS {
            let mut miss = miss_for(&pointer);
            miss.reason = format!("超過佐證指標上限 {EVIDENCE_MAX_POINTERS} 個，系統沒有查");
            misses.push(miss);
            continue;
        }
        pointers.push(pointer);
    }
    (pointers, misses)
}

fn miss_for(pointer: &Pointer) -> EvidenceMiss {
    match pointer {
        Pointer::Quote(quote) => EvidenceMiss {
            quote: Some(clip_chars(quote.trim(), EVIDENCE_QUOTE_RECORD_MAX_CHARS)),
            ..EvidenceMiss::default()
        },
        Pointer::Range { from, to } => EvidenceMiss {
            from: Some(clip_chars(from.trim(), 40)),
            to: Some(clip_chars(to.trim(), 40)),
            ..EvidenceMiss::default()
        },
    }
}

/// 去掉空白後在 `text` 找 `needle`（已去空白），回原文的字元位置。
fn locate_ignoring_whitespace(text: &str, needle: &str) -> Option<usize> {
    let mut squashed = String::new();
    let mut origin = Vec::new();
    for (index, ch) in text.chars().enumerate() {
        if !ch.is_whitespace() {
            squashed.push(ch);
            origin.push(index);
        }
    }
    let byte = squashed.find(needle)?;
    let nth = squashed[..byte].chars().count();
    origin.get(nth).copied()
}

/// 民用日期 → 自 1970-01-01 起的天數。
/// 站台當地時區相對 UTC 的秒數。
fn local_offset_secs() -> i64 {
    i64::from(crate::site_settings::utc_offset_min()) * 60
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = i64::from(month);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// 站台當地時間 `YYYY-MM-DD HH:MM`（或只有日期）→ epoch ms。
pub fn parse_local_minute(raw: &str, end_of_day: bool) -> Option<i64> {
    let raw = raw.trim();
    let (date, time) = match raw.split_once([' ', 'T']) {
        Some((date, time)) => (date.trim(), Some(time.trim())),
        None => (raw, None),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if crate::cron::civil_from_days(days) != (year, month, day) {
        return None;
    }
    let (hour, minute) = match time {
        Some(time) => {
            let (h, m) = time.split_once(':')?;
            let hour: i64 = h.parse().ok()?;
            let minute: i64 = m.parse().ok()?;
            if !(0..24).contains(&hour) || !(0..60).contains(&minute) {
                return None;
            }
            (hour, minute)
        }
        None if end_of_day => (23, 59),
        None => (0, 0),
    };
    let local_secs = days * 86_400 + hour * 3600 + minute * 60;
    Some((local_secs - local_offset_secs()) * 1000)
}

/// epoch ms → 站台當地時間 `YYYY-MM-DD HH:MM`。
pub fn format_local_ms(ms: i64) -> String {
    let local_secs = ms.div_euclid(1000) + local_offset_secs();
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400);
    let (year, month, day) = crate::cron::civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60
    )
}

/// 單則訊息裁成擷取內容：一律是原文的連續片段。有引用位置時取含引用位置的那一段。
fn clip_message(text: &str, cited_at: Option<usize>) -> String {
    let total = text.chars().count();
    let max = CONVERSATION_MESSAGE_MAX_CHARS;
    if total <= max {
        return text.to_string();
    }
    let lead = max / 4;
    match cited_at {
        Some(at) if at + lead >= max => {
            let start = at.saturating_sub(lead).min(total - max);
            let window: String = text.chars().skip(start).take(max).collect();
            let tail = if start + max < total { "…" } else { "" };
            format!("…{window}{tail}")
        }
        _ => clip_chars(text, max),
    }
}

fn to_message(event: &AgentEvent, cited_at: Option<usize>, origin: Origin) -> ConversationMessage {
    ConversationMessage {
        timestamp_ms: i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX),
        speaker: if event.kind == "user" {
            Speaker::User
        } else {
            Speaker::Assistant
        },
        text: clip_message(event.text.trim(), cited_at),
        origin,
    }
}

/// 依指標從需求者 agent 的完整事件紀錄擷取對話，另附最近幾則當基本脈絡。
/// 回 `(對話, 查無原文, 備註)`。
pub fn select_messages(
    events: &[AgentEvent],
    agent_id: &str,
    pointers: &[Pointer],
) -> (Vec<ConversationMessage>, Vec<EvidenceMiss>, Vec<String>) {
    let mut pool: Vec<&AgentEvent> = events
        .iter()
        .filter(|event| event.agent_id == agent_id)
        .filter(|event| event.kind == "user" || event.kind == "message")
        .filter(|event| !event.text.trim().is_empty())
        .collect();
    pool.sort_by_key(|event| (event.timestamp_ms, event.id));

    let mut misses = Vec::new();
    let mut notes = Vec::new();
    let mut cited: Vec<(&AgentEvent, Option<usize>)> = Vec::new();
    let mut seen_ids: HashSet<u64> = HashSet::new();
    let mut seen_text: HashSet<(u128, &str)> = HashSet::new();

    for pointer in pointers {
        let mut hits: Vec<(&AgentEvent, Option<usize>)> = Vec::new();
        match pointer {
            Pointer::Quote(quote) => {
                let needle: String = quote.chars().filter(|c| !c.is_whitespace()).collect();
                if needle.is_empty() {
                    let mut miss = miss_for(pointer);
                    miss.reason = String::from("引用是空的");
                    misses.push(miss);
                    continue;
                }
                let matched: Vec<(&AgentEvent, usize)> = pool
                    .iter()
                    .rev()
                    .filter_map(|event| {
                        locate_ignoring_whitespace(event.text.trim(), &needle)
                            .map(|at| (*event, at))
                    })
                    .collect();
                if matched.is_empty() {
                    let mut miss = miss_for(pointer);
                    miss.reason = String::from("在需求者的完整對話紀錄裡找不到這段原文");
                    misses.push(miss);
                    continue;
                }
                if matched.len() > EVIDENCE_QUOTE_MAX_MATCHES {
                    notes.push(format!(
                        "引用「{}」符合 {} 則，附上最近 {EVIDENCE_QUOTE_MAX_MATCHES} 則",
                        clip_chars(quote.trim(), 60),
                        matched.len()
                    ));
                }
                hits.extend(
                    matched
                        .into_iter()
                        .take(EVIDENCE_QUOTE_MAX_MATCHES)
                        .map(|(event, at)| (event, Some(at))),
                );
            }
            Pointer::Range { from, to } => {
                let (Some(from_ms), Some(to_ms)) = (
                    parse_local_minute(from, false),
                    parse_local_minute(to, true),
                ) else {
                    let mut miss = miss_for(pointer);
                    miss.reason = format!(
                        "時間格式要用{} YYYY-MM-DD HH:MM",
                        crate::site_settings::local_time_phrase()
                    );
                    misses.push(miss);
                    continue;
                };
                if from_ms > to_ms {
                    let mut miss = miss_for(pointer);
                    miss.reason = String::from("起點晚於終點");
                    misses.push(miss);
                    continue;
                }
                let end_ms = to_ms + 59_999;
                let in_range: Vec<&AgentEvent> = pool
                    .iter()
                    .copied()
                    .filter(|event| {
                        let ts = i64::try_from(event.timestamp_ms).unwrap_or(i64::MAX);
                        ts >= from_ms && ts <= end_ms
                    })
                    .collect();
                if in_range.is_empty() {
                    let mut miss = miss_for(pointer);
                    miss.reason = String::from("這段時間內沒有對話紀錄");
                    misses.push(miss);
                    continue;
                }
                if in_range.len() > EVIDENCE_RANGE_MAX_MESSAGES {
                    notes.push(format!(
                        "時間範圍 {} ~ {} 內有 {} 則，附上最前面 {EVIDENCE_RANGE_MAX_MESSAGES} 則；\
                         後段要另外引用",
                        from.trim(),
                        to.trim(),
                        in_range.len()
                    ));
                }
                hits.extend(
                    in_range
                        .into_iter()
                        .take(EVIDENCE_RANGE_MAX_MESSAGES)
                        .map(|event| (event, None)),
                );
            }
        }
        for (event, at) in hits {
            if seen_ids.insert(event.id)
                && seen_text.insert((event.timestamp_ms, event.text.trim()))
            {
                cited.push((event, at));
            }
        }
    }

    if cited.len() > EVIDENCE_MAX_MESSAGES {
        notes.push(format!(
            "助理引用的對話共 {} 則，附上前 {EVIDENCE_MAX_MESSAGES} 則",
            cited.len()
        ));
        cited.truncate(EVIDENCE_MAX_MESSAGES);
    }

    let room = EVIDENCE_MAX_MESSAGES - cited.len();
    let recent_start = pool.len().saturating_sub(CONVERSATION_MAX_MESSAGES);
    let baseline: Vec<&AgentEvent> = pool[recent_start..]
        .iter()
        .copied()
        .filter(|event| {
            !seen_ids.contains(&event.id)
                && !seen_text.contains(&(event.timestamp_ms, event.text.trim()))
        })
        .collect();
    let skip = baseline.len().saturating_sub(room);

    let mut merged: Vec<(&AgentEvent, ConversationMessage)> = cited
        .into_iter()
        .map(|(event, at)| (event, to_message(event, at, Origin::Cited)))
        .chain(
            baseline
                .into_iter()
                .skip(skip)
                .map(|event| (event, to_message(event, None, Origin::Baseline))),
        )
        .collect();
    merged.sort_by_key(|(event, _)| (event.timestamp_ms, event.id));
    (
        merged.into_iter().map(|(_, message)| message).collect(),
        misses,
        notes,
    )
}

/// 解析 `evidenceFiles`：字串陣列（單一字串也收）。
pub fn parse_file_paths(value: Option<&Value>) -> (Vec<String>, Vec<RejectedFile>) {
    let items: Vec<&Value> = match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(other) => vec![other],
    };
    let mut paths = Vec::new();
    let mut rejected = Vec::new();
    let total = items.len();
    for (index, item) in items.into_iter().enumerate() {
        if index >= EVIDENCE_FILE_PATHS_MAX {
            rejected.push(RejectedFile {
                path: format!("（另外 {} 個路徑）", total - EVIDENCE_FILE_PATHS_MAX),
                reason: format!("一次處理前 {EVIDENCE_FILE_PATHS_MAX} 個路徑"),
            });
            break;
        }
        match item.as_str() {
            Some(path) => paths.push(path.to_string()),
            None => rejected.push(RejectedFile {
                path: format!("第 {} 個", index + 1),
                reason: String::from("不是路徑字串"),
            }),
        }
    }
    (paths, rejected)
}

/// 需求者 agent 的工作目錄（＝它常駐 claude 的 cwd），只由可信的 agent id 與 session 推得。
pub fn requester_workspace(
    state: &AppState,
    requester_agent_id: Option<&str>,
    requester_session_id: Option<&str>,
) -> Result<PathBuf, String> {
    let agent_id = requester_agent_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| String::from("沒有需求者 agent，無法定位工作目錄"))?;
    let data_dir = state
        .config
        .data_dir
        .clone()
        .ok_or_else(|| String::from("系統未設定 data_dir，無法定位工作目錄"))?;
    let bound =
        |session: &crate::model::Session| session.root_agent_id.as_deref() == Some(agent_id);
    let session = requester_session_id
        .and_then(|id| state.registry.find_session(id))
        .filter(|session| bound(session))
        .or_else(|| {
            state
                .registry
                .list_sessions(true)
                .into_iter()
                .find(|session| bound(session))
        });
    Ok(match session {
        Some(session) => crate::session_spawn::resolve_session_cwd(state, &session),
        None => crate::agent_workspace::workspace_dir(&data_dir, agent_id),
    })
}

/// 讀一個佐證檔案：相對路徑、不含 `..`、canonicalize 後仍在工作目錄內；只收 UTF-8 文字檔。
fn read_one_file(canonical_workspace: &Path, raw: &str) -> Result<(PathBuf, EvidenceFile), String> {
    use std::io::Read;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(String::from("路徑是空的"));
    }
    let relative = Path::new(trimmed);
    if relative.is_absolute()
        || relative.has_root()
        || relative
            .components()
            .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err(String::from("要用相對於你工作目錄的路徑"));
    }
    if relative
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(String::from("路徑要留在工作目錄內（不含 ..）"));
    }
    let canonical = fs::canonicalize(canonical_workspace.join(relative))
        .map_err(|_| String::from("工作目錄裡找不到這個檔案"))?;
    if !canonical.starts_with(canonical_workspace) {
        return Err(String::from(
            "實際位置落在工作目錄外（例如符號連結），系統不讀",
        ));
    }
    let metadata = fs::metadata(&canonical).map_err(|err| format!("讀不到檔案資訊：{err}"))?;
    if !metadata.is_file() {
        return Err(String::from("不是一般檔案"));
    }
    let mut buf = Vec::new();
    fs::File::open(&canonical)
        .and_then(|file| {
            file.take(EVIDENCE_FILE_MAX_BYTES as u64 + 1)
                .read_to_end(&mut buf)
        })
        .map_err(|err| format!("讀取失敗：{err}"))?;
    let truncated = buf.len() > EVIDENCE_FILE_MAX_BYTES || metadata.len() > buf.len() as u64;
    buf.truncate(EVIDENCE_FILE_MAX_BYTES);
    let body = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&buf);
    let text = match std::str::from_utf8(body) {
        Ok(text) => text,
        Err(err) if truncated && err.error_len().is_none() => {
            std::str::from_utf8(&body[..err.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return Err(String::from("不是 UTF-8 文字檔")),
    };
    if text.contains('\0') {
        return Err(String::from("含 NUL 位元組，是二進位檔"));
    }
    Ok((
        canonical,
        EvidenceFile {
            path: clip_chars(trimmed, EVIDENCE_PATH_RECORD_MAX_CHARS).replace('\\', "/"),
            content: text.to_string(),
            bytes: metadata.len(),
            truncated,
        },
    ))
}

/// 依序讀助理指定的檔案（最多 [`EVIDENCE_FILES_MAX`] 個，重複的記成拒絕）。
pub fn read_files(
    workspace: Result<PathBuf, String>,
    paths: &[String],
) -> (Vec<EvidenceFile>, Vec<RejectedFile>) {
    let mut files = Vec::new();
    let mut rejected = Vec::new();
    let record_path = |raw: &str| clip_chars(raw.trim(), EVIDENCE_PATH_RECORD_MAX_CHARS);
    let canonical_workspace = workspace
        .and_then(|dir| fs::canonicalize(&dir).map_err(|_| String::from("需求者的工作目錄不存在")));
    let canonical_workspace = match canonical_workspace {
        Ok(dir) => dir,
        Err(reason) => {
            for raw in paths {
                rejected.push(RejectedFile {
                    path: record_path(raw),
                    reason: reason.clone(),
                });
            }
            return (files, rejected);
        }
    };
    let mut seen: Vec<PathBuf> = Vec::new();
    for raw in paths {
        if files.len() >= EVIDENCE_FILES_MAX {
            rejected.push(RejectedFile {
                path: record_path(raw),
                reason: format!("一次讀前 {EVIDENCE_FILES_MAX} 個檔案"),
            });
            continue;
        }
        match read_one_file(&canonical_workspace, raw) {
            Ok((canonical, _)) if seen.contains(&canonical) => rejected.push(RejectedFile {
                path: record_path(raw),
                reason: String::from("重複的檔案"),
            }),
            Ok((canonical, file)) => {
                seen.push(canonical);
                files.push(file);
            }
            Err(reason) => rejected.push(RejectedFile {
                path: record_path(raw),
                reason,
            }),
        }
    }
    (files, rejected)
}

/// 建立工作時擷取的對話與佐證。
pub struct Captured {
    pub conversation: Option<Vec<ConversationMessage>>,
    pub evidence: Evidence,
}

/// 依可信的需求者 agent（與 session）擷取對話與佐證。沒有需求者 agent → 無原話、引用全記查無原文、
/// 檔案全部拒絕。
pub fn capture(
    state: &AppState,
    requester_agent_id: Option<&str>,
    requester_session_id: Option<&str>,
    evidence: Option<&Value>,
    evidence_files: Option<&Value>,
) -> Captured {
    let agent_id = requester_agent_id
        .map(str::trim)
        .filter(|id| !id.is_empty());
    let (pointers, mut misses) = parse_pointers(evidence);
    let mut notes = Vec::new();
    let conversation = match agent_id {
        Some(agent_id) => {
            let events: Vec<AgentEvent> =
                serde_json::from_str(&state.agent_events_json()).unwrap_or_default();
            let (messages, more_misses, more_notes) = select_messages(&events, agent_id, &pointers);
            misses.extend(more_misses);
            notes.extend(more_notes);
            Some(messages)
        }
        None => {
            for pointer in &pointers {
                let mut miss = miss_for(pointer);
                miss.reason = String::from("沒有需求者 agent，無法查原文");
                misses.push(miss);
            }
            None
        }
    };
    let (paths, mut rejected_files) = parse_file_paths(evidence_files);
    let mut files = Vec::new();
    if !paths.is_empty() {
        let workspace = requester_workspace(state, agent_id, requester_session_id);
        let (read, rejected) = read_files(workspace, &paths);
        files = read;
        rejected_files.extend(rejected);
    }
    Captured {
        conversation,
        evidence: Evidence {
            misses,
            notes,
            files,
            rejected_files,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(id: u64, agent: &str, kind: &str, ts_ms: u128, text: &str) -> AgentEvent {
        AgentEvent {
            id,
            session_id: String::from("s"),
            agent_id: agent.to_string(),
            kind: kind.to_string(),
            title: None,
            text: text.to_string(),
            attachments: Vec::new(),
            timestamp_ms: ts_ms,
        }
    }

    #[test]
    fn pointers_parse_quotes_ranges_and_record_bad_items() {
        let value = serde_json::json!([
            "原句",
            {"quote": "另一句"},
            {"from": "2030-01-03 10:00", "to": "2030-01-03 11:00"},
            {"text": "模型自己塞的內容"},
            42
        ]);
        let (pointers, misses) = parse_pointers(Some(&value));
        assert_eq!(pointers.len(), 3);
        assert_eq!(misses.len(), 2);
    }

    #[test]
    fn select_messages_cites_old_quote_and_keeps_baseline() {
        let mut events = vec![ev(
            1,
            "a",
            "user",
            1_000,
            "很久以前：去度假地的機票含稅 1234",
        )];
        for n in 0..15u64 {
            events.push(ev(
                10 + n,
                "a",
                "message",
                10_000 + u128::from(n),
                &format!("近期 {n}"),
            ));
        }
        events.push(ev(99, "b", "user", 50_000, "別人的話"));
        let pointers = vec![
            Pointer::Quote(String::from("含稅 1234")),
            Pointer::Quote(String::from("不存在的句子")),
        ];
        let (messages, misses, _notes) = select_messages(&events, "a", &pointers);
        assert_eq!(misses.len(), 1);
        assert_eq!(messages.first().map(|m| m.origin), Some(Origin::Cited));
        assert_eq!(messages.len(), 1 + CONVERSATION_MAX_MESSAGES);
        assert!(messages.iter().all(|m| !m.text.contains("別人的話")));
    }

    #[test]
    fn local_time_round_trip() {
        let ms = parse_local_minute("2030-01-03 10:00", false).expect("ms");
        assert_eq!(format_local_ms(ms), "2030-01-03 10:00");
        assert!(parse_local_minute("2030-02-30 10:00", false).is_none());
        assert!(parse_local_minute("bad", false).is_none());
    }

    #[test]
    fn files_stay_inside_workspace() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let dir = std::env::temp_dir().join(format!("clitalk-factory2-evfiles-{nonce}"));
        fs::create_dir_all(dir.join("notes")).expect("dir");
        fs::write(dir.join("notes/result.txt"), "上次查到 1234").expect("file");
        let paths = vec![
            String::from("notes/result.txt"),
            String::from("../escape.txt"),
            String::from("missing.txt"),
            String::from("notes/result.txt"),
        ];
        let (files, rejected) = read_files(Ok(dir.clone()), &paths);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].content, "上次查到 1234");
        assert_eq!(rejected.len(), 3);
        let (none, all_rejected) = read_files(Err(String::from("沒有 agent")), &paths);
        assert!(none.is_empty());
        assert_eq!(all_rejected.len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }
}

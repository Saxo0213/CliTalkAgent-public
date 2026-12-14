use serde::{Deserialize, Serialize};

/// 一次工具呼叫：工具名稱與關鍵參數（`raw_command`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolUse {
    pub name: String,
    #[serde(default)]
    pub raw_command: Option<String>,
}

impl ToolUse {
    /// 轉成 compact 證據字串：`"{name}:{raw_command 截 120 字元}"`；沒有 `raw_command` 就只回名稱。
    pub fn compact_evidence(&self) -> String {
        match self
            .raw_command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(command) => {
                let truncated: String = command.chars().take(120).collect();
                format!("{}:{truncated}", self.name)
            }
            None => self.name.clone(),
        }
    }
}

/// 一個回合的結構化紀錄：使用者輸入、助理回覆與工具呼叫。
#[derive(Clone, Debug)]
pub struct TurnRecord {
    pub user_text: String,
    pub assistant_text: String,
    pub tool_uses: Vec<ToolUse>,
}

const MAX_DISTILL_TURNS: usize = 40;
const MAX_DISTILL_CHARS: usize = 8000;
const MAX_DISTILL_FACTS: usize = 12;

/// 組濃縮用的 LLM prompt：請 agent 從最近 `MAX_DISTILL_TURNS` 回合抽出耐久事實，
/// 每行一條、尾端附雙語 `#tag`，沒有則回「(none)」；逐字稿超過 `MAX_DISTILL_CHARS` 時從最舊端截掉。
pub fn build_distill_prompt(turns: &[TurnRecord]) -> String {
    let start = turns.len().saturating_sub(MAX_DISTILL_TURNS);
    let recent = &turns[start..];
    let mut transcript = String::new();
    for turn in recent {
        let user = turn.user_text.trim();
        let assistant = turn.assistant_text.trim();
        if !user.is_empty() {
            transcript.push_str("USER: ");
            transcript.push_str(user);
            transcript.push('\n');
        }
        if !assistant.is_empty() {
            transcript.push_str("ASSISTANT: ");
            transcript.push_str(assistant);
            transcript.push('\n');
        }
    }
    let char_count = transcript.chars().count();
    if char_count > MAX_DISTILL_CHARS {
        let skip = char_count - MAX_DISTILL_CHARS;
        transcript = transcript.chars().skip(skip).collect();
    }
    format!(
        "你是記憶濃縮器。讀下面這段最近的對話，抽出**少數幾條值得長期記住的耐久事實**——\
         使用者的偏好、做過的決定、承諾、穩定的專案狀態或設定。\n\
         記憶書寫守則（Phase 4-2，每條事實都要通過）：\n{guidance}\n\
         格式規則：\n\
         - 只記「跨對話仍成立」的事實；忽略一次性的閒聊、過程細節、已完成的瑣事。\n\
         - 每行**一條**、精簡、可獨立理解（不要代名詞如「它/這個」指涉對話）。\n\
         - 不要編號、不要前綴符號、不要解釋、不要開場白或結語。\n\
         - 每條事實**尾端**附 2-4 個雙語關鍵字標籤（{lang}＋English），格式為 `#標籤`，\
           讓記憶跨語言可召回。例：`… #偏好 #preference`。\n\
         - 沒有任何值得長期記住的就只回一行：(none)\n\n\
         範例輸入：\n\
         USER: 我之後都用繁體中文，然後我們專案叫 NIMBUS\n\
         ASSISTANT: 好的，已記下。\n\
         範例輸出：\n\
         使用者偏好繁體中文回覆 #偏好 #preference #繁體中文\n\
         專案代號為 NIMBUS #專案 #project #NIMBUS\n\n\
         === 最近對話 ===\n{transcript}=== 結束 ===\n\n耐久事實（每行一條，照範例輸出格式）：",
        guidance = crate::memory_guidance::MEMORY_GUIDANCE,
        lang = crate::site_settings::reply_language(),
    )
}

/// 解析 LLM 回的記憶 delta 為事實字串清單：容許 bullet、編號與純行，去前綴與空白，
/// 過濾空行、`(none)` 類空回應與無實質內容的行，同內容去重（保序）。
#[cfg(test)]
pub fn parse_memory_delta(output: &str) -> Vec<String> {
    parse_memory_delta_tagged(output)
        .into_iter()
        .map(|(fact, _tags)| fact)
        .collect()
}

/// 同 `parse_memory_delta`，但同時回傳每條事實尾端的 `#tag` 標籤。
/// 事實字串已剝除尾端標籤；去重以剝除標籤後的事實為鍵。
pub fn parse_memory_delta_tagged(output: &str) -> Vec<(String, Vec<String>)> {
    let mut seen = std::collections::HashSet::new();
    let mut facts = Vec::new();
    for raw in output.lines() {
        let line = strip_list_prefix(raw.trim());
        if line.is_empty() {
            continue;
        }
        let (fact, tags) = split_trailing_tags(&line);
        if fact.is_empty() {
            continue;
        }
        let Some(fact) = strip_echoed_prompt_label(&fact) else {
            continue;
        };
        let lower = fact.to_lowercase();
        if matches!(
            lower.as_str(),
            "(none)" | "none" | "n/a" | "無" | "沒有" | "（無）" | "无"
        ) {
            continue;
        }
        if !fact.chars().any(|c| c.is_alphanumeric()) {
            continue;
        }
        if seen.insert(fact.clone()) {
            facts.push((fact, tags));
            if facts.len() >= MAX_DISTILL_FACTS {
                break;
            }
        }
    }
    facts
}

const DISTILL_LABEL: &str = "耐久事實";

/// 剝掉行首被照抄回來的 prompt 標題（「耐久事實…：」）。
/// 回傳 `None` ＝整行只是標題、丟棄；`Some(fact)` ＝要保留的內容（標題後接著事實時只留事實）。
/// 不是標題開頭、或標題後沒有冒號時原樣保留。
pub(crate) fn strip_echoed_prompt_label(fact: &str) -> Option<String> {
    let Some(rest) = fact.strip_prefix(DISTILL_LABEL) else {
        return Some(fact.to_string());
    };
    let rest = rest.trim_start();
    let rest = if let Some(after) = rest.strip_prefix('（') {
        after
            .split_once('）')
            .map(|(_, tail)| tail)
            .unwrap_or(after)
    } else if let Some(after) = rest.strip_prefix('(') {
        after.split_once(')').map(|(_, tail)| tail).unwrap_or(after)
    } else {
        rest
    };
    let rest = rest.trim_start();
    let Some(after_colon) = rest.strip_prefix('：').or_else(|| rest.strip_prefix(':')) else {
        return Some(fact.to_string());
    };
    let content = after_colon.trim();
    if content.is_empty() {
        None
    } else {
        Some(content.to_string())
    }
}

/// 把一行尾端的 `#tag` 標籤切出來：從行尾往前吃以 # 開頭的空白分隔 token（保序），
/// 遇到第一個非標籤 token 就停。回傳（剝除標籤後的事實, 去掉開頭 # 的標籤清單）。
fn split_trailing_tags(line: &str) -> (String, Vec<String>) {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let mut tag_start = tokens.len();
    for (i, tok) in tokens.iter().enumerate().rev() {
        if tok.starts_with('#') && tok.chars().count() > 1 {
            tag_start = i;
        } else {
            break;
        }
    }
    let tags: Vec<String> = tokens[tag_start..]
        .iter()
        .map(|t| t.trim_start_matches('#').to_string())
        .filter(|t| !t.is_empty())
        .collect();
    let fact = tokens[..tag_start].join(" ").trim().to_string();
    (fact, tags)
}

/// 去掉一行開頭的清單前綴：`- ` / `* ` / `• ` / `1. ` / `1) ` / `・` 等。
fn strip_list_prefix(line: &str) -> String {
    let trimmed = line.trim_start();
    for bullet in ["- ", "* ", "• ", "・", "‧ ", "– ", "— "] {
        if let Some(rest) = trimmed.strip_prefix(bullet) {
            return rest.trim().to_string();
        }
    }
    let mut chars = trimmed.char_indices();
    let mut digit_end = 0;
    for (idx, ch) in chars.by_ref() {
        if ch.is_ascii_digit() {
            digit_end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if digit_end > 0 {
        let rest = &trimmed[digit_end..];
        if let Some(after) = rest.strip_prefix('.').or_else(|| rest.strip_prefix(')')) {
            return after.trim().to_string();
        }
    }
    trimmed.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_use_legacy_json_without_raw_command_parses() {
        let legacy = r#"{"name":"Grep"}"#;
        let parsed: ToolUse = serde_json::from_str(legacy).expect("legacy ToolUse should parse");
        assert_eq!(parsed.name, "Grep");
        assert_eq!(parsed.raw_command, None);
        assert_eq!(parsed.compact_evidence(), "Grep");
    }

    #[test]
    fn tool_use_compact_evidence_truncates_at_120_chars() {
        let long_command = "x".repeat(200);
        let tool_use = ToolUse {
            name: String::from("Bash"),
            raw_command: Some(long_command.clone()),
        };
        let evidence = tool_use.compact_evidence();
        assert_eq!(evidence, format!("Bash:{}", &long_command[..120]));
        assert_eq!(evidence.len(), "Bash:".len() + 120);
    }

    fn turn(user: &str, assistant: &str) -> TurnRecord {
        TurnRecord {
            user_text: user.to_string(),
            assistant_text: assistant.to_string(),
            tool_uses: Vec::new(),
        }
    }

    #[test]
    fn distill_prompt_includes_transcript_and_instructions() {
        let turns = vec![turn("我偏好繁體中文", "好的，我會用繁體中文")];
        let prompt = build_distill_prompt(&turns);
        assert!(prompt.contains("USER: 我偏好繁體中文"));
        assert!(prompt.contains("ASSISTANT: 好的"));
        assert!(prompt.contains("(none)"));
        assert!(prompt.contains("耐久事實"));
    }

    #[test]
    fn distill_prompt_quotes_memory_guidance_verbatim() {
        let prompt = build_distill_prompt(&[turn("hi", "hello")]);
        assert!(prompt.contains(crate::memory_guidance::MEMORY_GUIDANCE));
        assert!(prompt.contains("7 天"));
        assert!(prompt.contains("祈使句"));
    }

    #[test]
    fn parse_memory_delta_handles_bullets_numbers_and_noise() {
        let out = "- 使用者偏好繁體中文回覆\n\
                   * 專案部署在 LAN 內網\n\
                   1. 後端用 PostgreSQL 18\n\
                   \n\
                   .\n\
                   使用者偏好繁體中文回覆\n";
        let facts = parse_memory_delta(out);
        assert_eq!(
            facts,
            vec![
                String::from("使用者偏好繁體中文回覆"),
                String::from("專案部署在 LAN 內網"),
                String::from("後端用 PostgreSQL 18"),
            ]
        );
    }

    #[test]
    fn parse_memory_delta_empty_for_none_responses() {
        assert!(parse_memory_delta("(none)").is_empty());
        assert!(parse_memory_delta("none\n無\n沒有").is_empty());
        assert!(parse_memory_delta("").is_empty());
    }

    #[test]
    fn parse_memory_delta_caps_runaway_output() {
        let out = (0..100)
            .map(|i| format!("- 事實編號{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(parse_memory_delta(&out).len(), super::MAX_DISTILL_FACTS);
    }

    #[test]
    fn parse_memory_delta_drops_echoed_prompt_label() {
        let out = "耐久事實：\n\
                   耐久事實（每行一條）：\n\
                   耐久事實（每行一條，照範例輸出格式）：\n\
                   耐久事實:\n\
                   - 使用者偏好繁體中文回覆\n\
                   耐久事實：使用者喜歡在陽台種香草";
        assert_eq!(
            parse_memory_delta(out),
            vec!["使用者偏好繁體中文回覆", "使用者喜歡在陽台種香草"]
        );
    }

    #[test]
    fn parse_memory_delta_keeps_label_word_when_not_a_header() {
        assert_eq!(
            parse_memory_delta("耐久事實很重要，使用者要求每次都要記"),
            vec!["耐久事實很重要，使用者要求每次都要記"]
        );
    }

    #[test]
    fn distill_prompt_trailing_label_is_rejected_by_parser() {
        let prompt = build_distill_prompt(&[turn("hi", "hello")]);
        let last_line = prompt.lines().last().expect("prompt 非空");
        assert!(
            parse_memory_delta(last_line).is_empty(),
            "prompt 結尾標題必須被解析器擋掉，實際卻收下了: {last_line}"
        );
    }

    #[test]
    fn parse_memory_delta_splits_trailing_bilingual_tags() {
        let out = "使用者偏好繁體中文回覆 #偏好 #preference #繁體中文\n\
                   - 專案代號為 NIMBUS #專案 #project\n\
                   後端用 PostgreSQL 18\n";
        let tagged = parse_memory_delta_tagged(out);
        assert_eq!(tagged.len(), 3);
        assert_eq!(tagged[0].0, "使用者偏好繁體中文回覆");
        assert_eq!(tagged[0].1, vec!["偏好", "preference", "繁體中文"]);
        assert_eq!(tagged[1].0, "專案代號為 NIMBUS");
        assert_eq!(tagged[1].1, vec!["專案", "project"]);
        assert_eq!(tagged[2].0, "後端用 PostgreSQL 18");
        assert!(tagged[2].1.is_empty());
        assert_eq!(
            parse_memory_delta(out),
            vec![
                "使用者偏好繁體中文回覆".to_string(),
                "專案代號為 NIMBUS".to_string(),
                "後端用 PostgreSQL 18".to_string(),
            ]
        );
    }

    #[test]
    fn build_distill_prompt_bounds_long_session() {
        let turns: Vec<TurnRecord> = (0..500)
            .map(|i| {
                turn(
                    &format!("u{i} {}", "x".repeat(50)),
                    &format!("a{i} {}", "y".repeat(50)),
                )
            })
            .collect();
        let prompt = build_distill_prompt(&turns);
        assert!(prompt.contains("u499"));
        assert!(!prompt.contains("u0 "));
        assert!(prompt.chars().count() < 9000);
    }
}

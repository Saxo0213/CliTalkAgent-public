use crate::state::AppState;

pub const LEARN_GRANT_TTL_MS: u128 = 15 * 60 * 1000;

/// 解析 `/learn` 指令（亦接受 `%learn` 與平台入站的 `[…] ` 前綴）。
/// 回 `None`＝不是 /learn；`Some(None)`＝無主題；`Some(Some(topic))`＝帶主題。
pub fn parse_learn_command(text: &str) -> Option<Option<String>> {
    let mut trimmed = text.trim();
    if trimmed.starts_with('[') {
        if let Some(end) = trimmed.find("] ") {
            trimmed = trimmed[end + 2..].trim_start();
        }
    }
    let rest = trimmed
        .strip_prefix("/learn")
        .or_else(|| trimmed.strip_prefix("%learn"))?;
    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let topic = rest.trim();
    if topic.is_empty() {
        Some(None)
    } else {
        Some(Some(topic.to_string()))
    }
}

/// 組出餵給常駐 claude 的標準化「固化技能」指令。
pub fn build_learn_prompt(topic: Option<&str>) -> String {
    let topic_line = match topic {
        Some(topic) => format!("主題提示：{topic}"),
        None => String::from("主題提示：（未指定——請自行判斷「剛剛完成的那件事」是什麼）"),
    };
    format!(
        "【/learn 固化技能】使用者要求把剛才的工作沉澱成一個可重用的技能。這是本回合的唯一任務。

{topic_line}

請照以下步驟執行：
1. 回顧本對話「剛才實際發生的工作流程」：目標是什麼、實際怎麼一步步做成的、哪裡卡過關、使用者糾正過什麼。
2. 產出一個結構化技能，內容必須包含：
   - 名稱（name）：小寫英數加連字號（例：deploy-check-flow）。
   - 描述（description）：一句話說明「什麼情境該用這個技能」（檢索時看這句）。
   - 步驟：按順序、可照做的操作步驟。
   - 注意事項：陷阱、判準、踩過的坑與使用者糾正。
3. 呼叫 mcp__clitalk__manage_skill 儲存：action 用 \"create\"（若同名技能已存在則用 \"update\"），
   帶 name、description、content（步驟＋注意事項的完整正文，markdown）。
4. 只回報 manage_skill 實際回傳的結果；失敗就如實說明錯誤，不要宣稱已儲存。

紀律：
- 只沉澱「剛才真的做過、將來會再用」的程序性知識；不要編造沒發生過的步驟。
- 一次只建立一個技能；純事實記錄請走記憶系統，不要塞進技能。
- 此技能由使用者主動要求建立，系統會自動把它標記為使用者技能（受完全保護）；
  你不需要、也無法自行設定保護標記。"
    )
}

/// 替該 session 掛 /learn 授權（TTL 內其 manage_skill create/update 標 `created_by=User`），並清掉過期授權；重複呼叫只刷新到期時間。
pub fn arm_learn_grant(state: &AppState, session_id: &str, now_ms: u128) {
    let mut grants = state
        .learn_skill_grants
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    grants.retain(|_, expires| *expires > now_ms);
    grants.insert(session_id.to_string(), now_ms + LEARN_GRANT_TTL_MS);
}

/// 消耗某 session 的 /learn 授權：存在且未過期則移除並回 `true`，否則回 `false`；`session_id` 為 `None` 一律 `false`。
pub fn consume_learn_grant(state: &AppState, session_id: Option<&str>, now_ms: u128) -> bool {
    let Some(session_id) = session_id else {
        return false;
    };
    let mut grants = state
        .learn_skill_grants
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match grants.remove(session_id) {
        Some(expires) if expires > now_ms => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;

    fn state() -> AppState {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        AppState::new(config)
    }

    #[test]
    fn parse_learn_variants() {
        assert_eq!(parse_learn_command("/learn"), Some(None));
        assert_eq!(parse_learn_command("  /learn  "), Some(None));
        assert_eq!(
            parse_learn_command("/learn 部署流程"),
            Some(Some(String::from("部署流程")))
        );
        assert_eq!(
            parse_learn_command("%learn deploy flow"),
            Some(Some(String::from("deploy flow")))
        );
        assert_eq!(
            parse_learn_command("[Discord : BetaUser] /learn 花園規劃"),
            Some(Some(String::from("花園規劃")))
        );
        assert_eq!(parse_learn_command("/learning rust"), None);
        assert_eq!(parse_learn_command("please /learn this"), None);
        assert_eq!(parse_learn_command("哈囉"), None);
    }

    #[test]
    fn learn_prompt_contains_contract_points() {
        let prompt = build_learn_prompt(Some("排程建立"));
        for needle in [
            "固化技能",
            "主題提示：排程建立",
            "回顧",
            "名稱（name）",
            "描述（description）",
            "步驟",
            "注意事項",
            "manage_skill",
            "實際回傳",
            "使用者技能",
        ] {
            assert!(prompt.contains(needle), "learn prompt 缺『{needle}』");
        }
        let no_topic = build_learn_prompt(None);
        assert!(no_topic.contains("自行判斷"));
    }

    #[test]
    fn grant_arm_consume_and_expiry() {
        let state = state();
        let now = 1_000_000u128;
        arm_learn_grant(&state, "sess_1", now);

        assert!(!consume_learn_grant(&state, None, now));
        assert!(!consume_learn_grant(&state, Some("sess_2"), now));
        assert!(consume_learn_grant(&state, Some("sess_1"), now + 1));
        assert!(!consume_learn_grant(&state, Some("sess_1"), now + 2));

        arm_learn_grant(&state, "sess_3", now);
        assert!(!consume_learn_grant(
            &state,
            Some("sess_3"),
            now + LEARN_GRANT_TTL_MS + 1
        ));
    }
}

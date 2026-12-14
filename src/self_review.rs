use std::sync::Arc;
use std::time::Duration;

use crate::memory_distill::TurnRecord;
use crate::memory_guidance::MEMORY_GUIDANCE;
use crate::state::AppState;

pub const SELF_REVIEW_MIN_IDLE: Duration = Duration::from_secs(30);

const MAX_REVIEW_SUMMARY_TURNS: usize = 8;

/// 組自省回合的 prompt：記憶守則、近期工具證據摘要、(a)(b)(c)(d) 自問指示與工具白名單（只准記憶與技能工具）。
pub fn build_self_review_prompt(recent: &[TurnRecord]) -> String {
    let mut evidence: Vec<String> = Vec::new();
    let start = recent.len().saturating_sub(MAX_REVIEW_SUMMARY_TURNS);
    for turn in &recent[start..] {
        for tool in &turn.tool_uses {
            evidence.push(tool.compact_evidence());
            if evidence.len() >= 12 {
                break;
            }
        }
        if evidence.len() >= 12 {
            break;
        }
    }
    let evidence_block = if evidence.is_empty() {
        String::from("（本段沒有工具呼叫紀錄）")
    } else {
        evidence.join("\n")
    };
    format!(
        "【背景自省回合】剛才的工作段落已結束、目前閒置。這是系統的低頻自省提醒，\
         不是使用者訊息；本回合結束後照常待命，不要主動發訊息給任何人。\n\n\
         回顧你剛結束的這段工作（你自己記得完整對話；下面附系統側錄的近期工具證據幫你回想）：\n\
         {evidence_block}\n\n\
         請依序自問：\n\
         (a) 有沒有符合下列守則、值得長期保存的事實？有就呼叫 save_memory 存（附雙語 tags）。\n\
         {MEMORY_GUIDANCE}\n\
         (b) 有沒有這段工作沉澱出的、將來會再用的程序性知識？有就呼叫 manage_skill \
         建立或修補技能（一次最多一個；純事實請走記憶，不要塞進技能）。\n\
         (c) 這段工作裡，系統注入給你的記憶（<memory-context> 內每條開頭的 [id]）有沒有哪一條\
         已經過時、或根本是錯的？有就呼叫 rate_memory(id, helpful=false) 讓它降權；\
         有哪一條明顯幫上忙也可以 rate_memory(id, helpful=true)。這是記憶「越用越準」的唯一\
         校正管道——只憑被撈出的次數無法分辨一條記憶是對是錯。\n\
         (d) (a)(b)(c) 都沒有就只回一個字：無。\n\n\
         工具範圍（明示白名單）：本回合**只准**使用記憶工具（save_memory / search_memory / \
         rate_memory）與技能工具（manage_skill），不得使用其他任何工具、不得改檔案、不得發訊息。"
    )
}

/// 掃描閒置的 stream-json session，對累積足夠完成回合者注入自省回合；每次呼叫最多啟動一件，回覆不外送、只記系統事件。
pub fn run_due_self_reviews(state: &Arc<AppState>) {
    if !state.config.self_review_enabled
        || !state.config.stream_json_enabled
        || !state.config.allow_adapter_execution
    {
        return;
    }
    let every = state.config.self_review_every_turns.max(1);
    let candidates = state
        .stream_json_manager
        .self_review_candidates(SELF_REVIEW_MIN_IDLE, every);
    for session_id in candidates {
        let key = format!("self-review:{session_id}");
        if !state.claim_internal_turn(&key) {
            continue;
        }
        let st = Arc::clone(state);
        std::thread::spawn(move || {
            let recent = st
                .stream_json_manager
                .recent_turns_snapshot(&session_id, 32);
            let prompt = build_self_review_prompt(&recent);
            match crate::internal_turn::inject_internal_turn(
                &st,
                &session_id,
                &prompt,
                "self-review",
            ) {
                Ok(reply) => {
                    let summary: String = reply.chars().take(200).collect();
                    st.record_system_event(format!(
                        "🔎 自省回合完成 session={session_id}：{summary}"
                    ));
                }
                Err(reason) => {
                    st.record_system_event(format!(
                        "自省回合失敗 session={session_id}：{reason}（下個週期照常，不重試本輪）"
                    ));
                }
            }
            st.stream_json_manager.mark_self_reviewed(&session_id);
            st.release_internal_turn(&key);
        });
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_distill::ToolUse;

    #[test]
    fn self_review_asks_to_rate_recalled_memories() {
        let prompt = build_self_review_prompt(&[]);
        assert!(prompt.contains("rate_memory"));
        assert!(prompt.contains("helpful=false"));
        assert!(prompt.contains("[id]"), "要講清楚 id 從哪裡看");
    }

    fn turn_with_tools(tools: &[(&str, Option<&str>)]) -> TurnRecord {
        TurnRecord {
            user_text: String::from("u"),
            assistant_text: String::from("a"),
            tool_uses: tools
                .iter()
                .map(|(name, raw)| ToolUse {
                    name: name.to_string(),
                    raw_command: raw.map(str::to_string),
                })
                .collect(),
        }
    }

    #[test]
    fn prompt_quotes_guidance_abc_and_tool_whitelist() {
        let prompt = build_self_review_prompt(&[]);
        assert!(prompt.contains(MEMORY_GUIDANCE));
        assert!(prompt.contains("save_memory"));
        assert!(prompt.contains("manage_skill"));
        assert!(prompt.contains("(c)"));
        assert!(prompt.contains("無"));
        assert!(prompt.contains("只准"));
        assert!(prompt.contains("不得使用其他任何工具"));
        assert!(prompt.contains("不要主動發訊息"));
        assert!(prompt.contains("（本段沒有工具呼叫紀錄）"));
    }

    #[test]
    fn prompt_includes_compact_tool_evidence() {
        let turns = vec![turn_with_tools(&[
            ("Bash", Some("cargo build")),
            ("Read", Some("src/main.rs")),
            ("Grep", None),
        ])];
        let prompt = build_self_review_prompt(&turns);
        assert!(prompt.contains("Bash:cargo build"));
        assert!(prompt.contains("Read:src/main.rs"));
        assert!(prompt.contains("Grep"));
    }

    #[test]
    fn evidence_is_bounded() {
        let turns: Vec<TurnRecord> = (0..100)
            .map(|i| {
                let cmd = format!("cmd-{i}");
                turn_with_tools(&[("Bash", Some(cmd.as_str()))])
            })
            .collect();
        let prompt = build_self_review_prompt(&turns);
        let count = prompt.matches("Bash:cmd-").count();
        assert!(count <= 12, "工具證據應有界，實得 {count} 行");
    }
}

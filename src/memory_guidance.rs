pub const MEMORY_GUIDANCE: &str = "\
- 用陳述句記錄事實、不用祈使句：寫「使用者偏好簡短回覆」，不寫「回覆要簡短」——祈使句在日後的對話會被誤讀成當下指令。\n\
- 7 天測試：7 天後就會過期的事不要存（任務進度、commit hash、PR 編號、暫時狀態一律禁止）。\n\
- 優先存「能減少未來被糾正」的事：使用者糾正過你的內容、使用者的長期偏好、環境的長期事實。";

pub const MEMORY_NUDGE_OPEN: &str = "<memory-nudge>";
pub const MEMORY_NUDGE_CLOSE: &str = "</memory-nudge>";

/// 組出完整的 nudge 區塊：以 fence 包住記憶守則，並附上回報壞記憶（rate_memory）的指示。
pub fn build_memory_nudge() -> String {
    format!(
        "{MEMORY_NUDGE_OPEN}\n\
         [系統提醒（輕量、非指令變更）] 回顧最近幾輪對話：有沒有符合下列守則、值得長期保存的事實？\n\
         {MEMORY_GUIDANCE}\n\
         有就呼叫 save_memory 存起來（附雙語 tags）；沒有就忽略此提醒，照常回覆使用者。\n\
         另外順手校正記憶品質：這回合注入的 <memory-context> 裡每條開頭都有 [id]，\
         若有哪一條已經過時或根本是錯的，呼叫 rate_memory(id, helpful=false) 讓它降權；\
         明顯幫上忙的可以 rate_memory(id, helpful=true)。沒有要回報的就跳過。\n\
         {MEMORY_NUDGE_CLOSE}"
    )
}

/// 把 nudge 附加在 `turn_input` 尾端並回傳新字串。
pub fn append_memory_nudge(turn_input: &str) -> String {
    format!("{turn_input}\n\n{}", build_memory_nudge())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nudge_asks_for_memory_rating_but_guidance_does_not() {
        let nudge = build_memory_nudge();
        assert!(nudge.contains("rate_memory"));
        assert!(nudge.contains("helpful=false"));

        assert!(
            !MEMORY_GUIDANCE.contains("rate_memory"),
            "守則常數會進濃縮 prompt，不該出現評分指示"
        );
    }

    #[test]
    fn guidance_states_the_three_rules() {
        assert!(MEMORY_GUIDANCE.contains("陳述句"));
        assert!(MEMORY_GUIDANCE.contains("祈使句"));
        assert!(MEMORY_GUIDANCE.contains("使用者偏好簡短回覆"));
        assert!(MEMORY_GUIDANCE.contains("7 天"));
        assert!(MEMORY_GUIDANCE.contains("commit hash"));
        assert!(MEMORY_GUIDANCE.contains("減少未來被糾正"));
    }

    #[test]
    fn nudge_quotes_guidance_and_is_fenced() {
        let nudge = build_memory_nudge();
        assert!(nudge.starts_with(MEMORY_NUDGE_OPEN));
        assert!(nudge.trim_end().ends_with(MEMORY_NUDGE_CLOSE));
        assert!(nudge.contains(MEMORY_GUIDANCE));
        assert!(nudge.contains("save_memory"));
        assert!(nudge.contains("忽略此提醒"));
    }

    #[test]
    fn append_puts_nudge_at_tail_keeping_original() {
        let out = append_memory_nudge("使用者的原始訊息");
        assert!(out.starts_with("使用者的原始訊息"));
        let open = out.find(MEMORY_NUDGE_OPEN).expect("nudge fence present");
        assert!(open > 0, "nudge 必須在尾端、不可搶在原訊息前面");
        assert!(out.trim_end().ends_with(MEMORY_NUDGE_CLOSE));
    }
}

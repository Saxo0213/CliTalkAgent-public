use crate::platform::{PlatformAdapter, SendResult};

/// 從環境解析 Telegram bot token：程序環境變數 `TELEGRAM_BOT_TOKEN` 優先，其次執行資料夾 `.env`。
pub fn resolve_telegram_token() -> Option<String> {
    crate::runtime_env::var("TELEGRAM_BOT_TOKEN")
}

/// 建 Bot API `sendMessage` 請求（純函式、不發網路）：回 `(url, json_body)`。
/// text 以純文字送出；`reply_to` 可解析為數字時帶 `reply_parameters`。
pub fn build_send_message_request(
    token: &str,
    chat_id: &str,
    text: &str,
    reply_to: Option<&str>,
) -> (String, String) {
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let mut body = serde_json::json!({ "chat_id": chat_id, "text": text });
    if let Some(rid) = reply_to.and_then(|r| r.parse::<i64>().ok()) {
        body["reply_parameters"] = serde_json::json!({ "message_id": rid });
    }
    (url, body.to_string())
}

/// 建 Bot API `sendChatAction` 請求（純函式、不發網路）：回 `(url, json_body)`。
/// action 固定為 `"typing"`。
pub fn build_send_chat_action_request(token: &str, chat_id: &str) -> (String, String) {
    let url = format!("https://api.telegram.org/bot{token}/sendChatAction");
    let body = serde_json::json!({ "chat_id": chat_id, "action": "typing" }).to_string();
    (url, body)
}

/// Telegram 平台接入（Bot API）。無 token 時不連線，送訊回 Err。
pub struct TelegramAdapter {
    token: Option<String>,
}

impl TelegramAdapter {
    pub fn new(token: Option<String>) -> Self {
        Self { token }
    }

    /// 送一次「輸入中…」狀態（Bot API `sendChatAction` action=typing）。
    /// 失敗只回 `Err`（僅含狀態碼或簡述，不含 url）；無 token 時回 `Err` 且不連線。
    pub fn send_chat_action(&self, chat_id: &str) -> std::io::Result<()> {
        let Some(token) = self
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "telegram not configured (no bot token)",
            ));
        };
        let (url, body) = build_send_chat_action_request(token, chat_id);
        let agent = ureq::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build();
        match agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body)
        {
            Ok(_) => Ok(()),
            Err(ureq::Error::Status(code, _resp)) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("telegram sendChatAction failed: HTTP {code}"),
            )),
            Err(ureq::Error::Transport(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "telegram sendChatAction transport error",
            )),
        }
    }
}

impl PlatformAdapter for TelegramAdapter {
    fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
    ) -> std::io::Result<SendResult> {
        let Some(token) = self
            .token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "telegram not configured (no bot token)",
            ));
        };
        let (url, body) = build_send_message_request(token, chat_id, content, reply_to);
        let agent = ureq::builder()
            .timeout(std::time::Duration::from_secs(15))
            .build();
        match agent
            .post(&url)
            .set("Content-Type", "application/json")
            .send_string(&body)
        {
            Ok(resp) => {
                let message_id = resp
                    .into_string()
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| v["result"]["message_id"].as_i64())
                    .map(|id| id.to_string());
                Ok(SendResult { message_id })
            }
            Err(ureq::Error::Status(code, _resp)) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("telegram sendMessage failed: HTTP {code}"),
            )),
            Err(ureq::Error::Transport(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "telegram sendMessage transport error",
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inert_without_token() {
        let a = TelegramAdapter::new(None);
        assert!(a.send("c1", "hi", None).is_err());

        let blank = TelegramAdapter::new(Some(String::from("  ")));
        assert!(blank.send("c1", "hi", None).is_err());
    }

    #[test]
    fn build_send_message_request_shape() {
        let (url, body) = build_send_message_request("T0K", "chat9", "hi there", None);
        assert_eq!(url, "https://api.telegram.org/botT0K/sendMessage");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["chat_id"], "chat9");
        assert_eq!(v["text"], "hi there");
        assert!(v.get("reply_parameters").is_none());

        let (_u, body2) = build_send_message_request("T0K", "c", "x", Some("42"));
        let v2: serde_json::Value = serde_json::from_str(&body2).unwrap();
        assert_eq!(v2["reply_parameters"]["message_id"], 42);
    }

    #[test]
    fn build_send_chat_action_request_shape() {
        let (url, body) = build_send_chat_action_request("T0K", "chat9");
        assert_eq!(url, "https://api.telegram.org/botT0K/sendChatAction");
        let v: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["chat_id"], "chat9");
        assert_eq!(v["action"], "typing");
    }

    #[test]
    fn send_chat_action_inert_without_token() {
        let a = TelegramAdapter::new(None);
        assert!(a.send_chat_action("c1").is_err());
    }
}

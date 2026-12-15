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

/// Telegram bot 上傳檔案上限（Bot API：50 MB）。
pub const TELEGRAM_UPLOAD_LIMIT_BYTES: u64 = 50 * 1024 * 1024;

/// `sendDocument` 請求內容（純資料，不發網路）。
#[derive(Clone, Debug)]
pub struct SendDocumentRequest {
    pub url: String,
    /// `multipart/form-data; boundary=...`
    pub content_type: String,
    pub body: Vec<u8>,
}

/// 產生一個實務上不會出現在檔案內容的 multipart boundary（固定前綴＋時間）。
pub fn multipart_boundary() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("----CliTalkAgentFormBoundary{nanos:x}")
}

/// 建 Bot API `sendDocument` multipart/form-data 請求（純函式、不發網路）。
/// 欄位：`chat_id`、`reply_to` 可解析為數字時帶 `reply_parameters`（JSON）、`document` 檔案。
/// `boundary` 由呼叫端給（測試可固定）；檔名中的引號與換行會換成 `_`。
pub fn build_send_document_request(
    token: &str,
    chat_id: &str,
    file_name: &str,
    file_bytes: &[u8],
    reply_to: Option<&str>,
    boundary: &str,
) -> SendDocumentRequest {
    let url = format!("https://api.telegram.org/bot{token}/sendDocument");
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let safe_name: String = file_name
        .chars()
        .map(|c| match c {
            '"' | '\r' | '\n' | '\\' => '_',
            other => other,
        })
        .collect();
    let mut body: Vec<u8> = Vec::with_capacity(file_bytes.len() + 512);
    let text_field = |body: &mut Vec<u8>, name: &str, value: &str| {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    };
    text_field(&mut body, "chat_id", chat_id);
    if let Some(rid) = reply_to.and_then(|r| r.parse::<i64>().ok()) {
        let reply = serde_json::json!({ "message_id": rid }).to_string();
        text_field(&mut body, "reply_parameters", &reply);
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{safe_name}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(file_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    SendDocumentRequest {
        url,
        content_type,
        body,
    }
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

    /// 上傳一個本機檔案到 `chat_id`（Bot API `sendDocument`）。
    /// 無 token 時回 `Err` 且不連線；檔案超過 50 MB（Telegram bot 上傳上限）直接回 `Err`。
    /// 錯誤訊息只含狀態碼或簡述，不含 url／token。
    pub fn send_document(
        &self,
        chat_id: &str,
        path: &std::path::Path,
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
        let size = std::fs::metadata(path)?.len();
        if size > TELEGRAM_UPLOAD_LIMIT_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("file is {size} bytes, over the 50 MB Telegram bot upload limit"),
            ));
        }
        let bytes = std::fs::read(path)?;
        let file_name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| String::from("file"));
        let request = build_send_document_request(
            token,
            chat_id,
            &file_name,
            &bytes,
            reply_to,
            &multipart_boundary(),
        );
        let agent = ureq::builder()
            .timeout(std::time::Duration::from_secs(120))
            .build();
        match agent
            .post(&request.url)
            .set("Content-Type", &request.content_type)
            .send_bytes(&request.body)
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
                format!("telegram sendDocument failed: HTTP {code}"),
            )),
            Err(ureq::Error::Transport(_)) => Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                "telegram sendDocument transport error",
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

    #[test]
    fn build_send_document_request_shape() {
        let boundary = "----TestBoundary123";
        let file = b"\x00\x01fake-report-bytes\xff";
        let req =
            build_send_document_request("T0K", "chat9", "report.pdf", file, Some("42"), boundary);
        assert_eq!(req.url, "https://api.telegram.org/botT0K/sendDocument");
        assert_eq!(
            req.content_type,
            "multipart/form-data; boundary=----TestBoundary123"
        );
        let text = String::from_utf8_lossy(&req.body);
        assert!(text.starts_with("------TestBoundary123\r\n"));
        assert!(text.contains("name=\"chat_id\"\r\n\r\nchat9\r\n"));
        assert!(text.contains("name=\"reply_parameters\"\r\n\r\n{\"message_id\":42}\r\n"));
        assert!(text.contains("name=\"document\"; filename=\"report.pdf\""));
        assert!(text.contains("Content-Type: application/octet-stream"));
        assert!(text.ends_with("\r\n------TestBoundary123--\r\n"));
        assert!(
            req.body.windows(file.len()).any(|w| w == file),
            "檔案原始位元組要完整出現在 body"
        );

        let no_reply = build_send_document_request(
            "T0K",
            "chat9",
            "a\"b.txt",
            b"x",
            Some("not-a-number"),
            boundary,
        );
        let text = String::from_utf8_lossy(&no_reply.body);
        assert!(!text.contains("reply_parameters"), "非數字 reply id 不帶");
        assert!(text.contains("filename=\"a_b.txt\""), "檔名引號要換掉");

        let none = build_send_document_request("T0K", "chat9", "x.txt", b"x", None, boundary);
        assert!(!String::from_utf8_lossy(&none.body).contains("reply_parameters"));
    }

    #[test]
    fn multipart_boundary_has_fixed_prefix() {
        assert!(multipart_boundary().starts_with("----CliTalkAgentFormBoundary"));
    }

    #[test]
    fn send_document_inert_without_token() {
        let a = TelegramAdapter::new(None);
        let missing = std::env::temp_dir().join("clitalk-tg-doc-missing-fake.bin");
        let err = a
            .send_document("c1", &missing, None)
            .expect_err("無 token 要回 Err");
        assert!(err.to_string().contains("no bot token"));
    }
}

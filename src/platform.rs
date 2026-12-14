/// 送出結果。
#[derive(Clone, Debug, Default)]
pub struct SendResult {
    pub message_id: Option<String>,
}

pub trait PlatformAdapter: Send + Sync {
    /// 同步送一則訊息到 `chat_id`，可選擇回覆某訊息；失敗回傳 `io::Error`。
    fn send(
        &self,
        chat_id: &str,
        content: &str,
        reply_to: Option<&str>,
    ) -> std::io::Result<SendResult>;
}

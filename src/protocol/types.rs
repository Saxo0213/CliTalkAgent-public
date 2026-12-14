use super::*;

#[derive(Deserialize)]
pub(super) struct ProtocolMessage {
    pub(super) kind: String,
    #[serde(default)]
    pub(super) reference: Option<String>,
    #[serde(default)]
    pub(super) resource: Option<String>,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) id: Option<String>,
    #[serde(default)]
    pub(super) payload: Value,
    #[serde(default)]
    pub(super) confirm: bool,
}

#[derive(Deserialize)]
pub(super) struct SessionPayload {
    pub(super) name: Option<String>,
    pub(super) provider: Option<Provider>,
    pub(super) kind: Option<SessionKind>,
    pub(super) cwd: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TaskPayload {
    pub(super) title: Option<String>,
    pub(super) description: Option<String>,
    pub(super) butler_id: Option<String>,
    pub(super) session_id: Option<String>,
    pub(super) requested_by: Option<String>,
    pub(super) requester_session_id: Option<String>,
    pub(super) requester_agent_id: Option<String>,
    pub(super) kind: Option<TaskKind>,
}

#[derive(Deserialize)]
pub(super) struct TaskStatusPayload {
    pub(super) status: TaskStatus,
}

#[derive(Deserialize)]
pub(super) struct TaskCompletePayload {
    pub(super) summary: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AdapterPreviewPayload {
    pub(super) provider: String,
    pub(super) prompt: String,
    pub(super) system_prompt: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) timeout_seconds: Option<u64>,
}

#[derive(Deserialize)]
pub(super) struct PermissionPayload {
    pub(super) mode: PermissionPolicyMode,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct MessageSendPayload {
    pub(super) session_id: Option<String>,
    pub(super) broadcast: Option<bool>,
    #[serde(default)]
    pub(super) attachments: Vec<MessageAttachmentPayload>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct MessageAttachmentPayload {
    pub(super) id: Option<String>,
    pub(super) name: Option<String>,
    pub(super) mime: Option<String>,
    pub(super) size: Option<u64>,
    pub(super) kind: Option<String>,
    pub(super) data_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct UiRequestPayload {
    pub(super) kind: Option<String>,
    pub(super) title: Option<String>,
    pub(super) message: Option<String>,
    pub(super) options: Option<Vec<String>>,
}

#[derive(Deserialize)]
pub(super) struct UiResolvePayload {
    pub(super) response: String,
}

#[derive(Deserialize)]
pub(super) struct ProviderLoginPayload {
    pub(super) provider: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiscordSavePayload {
    pub(super) token_set: Option<bool>,
    pub(super) guild_id: Option<String>,
    pub(super) channel_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct DiscordPreviewPayload {
    pub(super) text: String,
    pub(super) limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiscordInboundPayload {
    pub(super) channel_id: String,
    pub(super) author: Option<String>,
    pub(super) text: String,
    pub(super) auto_reply: Option<bool>,
    #[serde(default)]
    pub(super) attachments: Vec<InboundAttachmentPayload>,
}

/// Telegram 入站訊息。`chat_id` 為來源 chat（回覆目標）；`user_id` 為 Telegram 使用者 id。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct TelegramInboundPayload {
    pub(super) chat_id: String,
    pub(super) author: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) text: String,
    pub(super) auto_reply: Option<bool>,
    #[serde(default)]
    pub(super) attachments: Vec<InboundAttachmentPayload>,
}

/// Discord／Telegram 入站的已下載附件，只帶檔名與本機路徑。
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(super) struct InboundAttachmentPayload {
    pub(super) filename: String,
    pub(super) local_path: String,
}

#[derive(Deserialize)]
pub(super) struct ToolPayload {
    pub(super) kind: ToolKind,
    pub(super) name: String,
    pub(super) enabled: bool,
}

#[derive(Deserialize)]
pub(super) struct SkillUpsertPayload {
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) content: Option<String>,
    #[serde(rename = "sourcePath")]
    pub(super) source_path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct McpUpsertPayload {
    pub(super) name: String,
    pub(super) transport: Option<String>,
    #[serde(default)]
    pub(super) command: String,
    pub(super) args: Option<Vec<String>>,
    pub(super) url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct SchedulePayload {
    pub(super) butler_id: Option<String>,
    pub(super) title: String,
    pub(super) instruction: String,
    pub(super) interval_seconds: Option<u64>,
    #[serde(default)]
    pub(super) cron: Option<String>,
    #[serde(default)]
    pub(super) deliver: Option<DeliverTargetPayload>,
}

/// `schedule.createScript` 的 payload（程式型排程）；`scriptBody` 由 handler 寫入 `<data_dir>/schedules/scripts/<id>/run.js`。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ScriptSchedulePayload {
    pub(super) butler_id: Option<String>,
    pub(super) title: String,
    #[serde(default)]
    pub(super) instruction: Option<String>,
    pub(super) script_body: String,
    pub(super) interval_seconds: Option<u64>,
    #[serde(default)]
    pub(super) cron: Option<String>,
    #[serde(default)]
    pub(super) deliver: Option<DeliverTargetPayload>,
    #[serde(default)]
    pub(super) timeout_seconds: Option<u64>,
    #[serde(default)]
    pub(super) runtime: Option<String>,
}

/// 排程投遞目標（platform 與 chat_id）；`platform` 由呼叫端驗證。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DeliverTargetPayload {
    pub(super) platform: String,
    pub(super) chat_id: String,
}

/// `schedule.deliver` 命令的 payload：`deliver: null`／省略＝清除既有投遞目標。
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ScheduleDeliverPayload {
    #[serde(default)]
    pub(super) deliver: Option<DeliverTargetPayload>,
}

#[derive(Deserialize)]
pub(super) struct ScheduleStatusPayload {
    pub(super) status: ScheduleStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct DiscordResolvePayload {
    pub(super) channel_id: String,
}

#[derive(Deserialize)]
pub(super) struct DiscordNicknamePayload {
    pub(super) nick: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileTreePayload {
    pub(super) root: Option<String>,
    pub(super) path: Option<String>,
    pub(super) limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileListPayload {
    pub(super) root: Option<String>,
    pub(super) limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileSearchPayload {
    pub(super) root: Option<String>,
    pub(super) query: String,
    pub(super) limit: Option<usize>,
    pub(super) case_sensitive: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct FileReadPayload {
    pub(super) path: String,
}

#[derive(Deserialize)]
pub(super) struct FileWritePayload {
    pub(super) path: String,
    pub(super) content: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileCreatePayload {
    pub(super) path: String,
    pub(super) content: Option<String>,
    pub(super) directory: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct FileDeletePayload {
    pub(super) path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FileRenamePayload {
    pub(super) path: String,
    pub(super) new_path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct FolderPickPayload {
    pub(super) initial_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct AgentEventPayload {
    pub(super) session_id: String,
    pub(super) agent_id: Option<String>,
    pub(super) kind: String,
    pub(super) text: Option<String>,
}

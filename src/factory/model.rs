use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::model::DeliverTarget;

pub type Params = Map<String, Value>;

/// 工作狀態。
///
/// `Aligning → Planning → Building → Reviewing → Verifying → Published`；
/// `AwaitingInfo` 是補件暫停；`Reused`（沿用既有工具）、`Published` 是成功終態；
/// `Rejected`、`Failed` 是失敗終態。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JobStatus {
    Aligning,
    Planning,
    Building,
    Reviewing,
    Verifying,
    AwaitingInfo,
    Published,
    Reused,
    Rejected,
    Failed,
}

impl JobStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            JobStatus::Published | JobStatus::Reused | JobStatus::Rejected | JobStatus::Failed
        )
    }

    pub fn phase(self) -> &'static str {
        match self {
            JobStatus::Published | JobStatus::Reused => "成功",
            JobStatus::Rejected | JobStatus::Failed => "失敗",
            _ => "執行",
        }
    }
}

/// 工廠的關卡。每個非終態、非補件中的狀態對應一個關卡。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Align,
    Plan,
    Build,
    Review,
    Verify,
}

impl Gate {
    pub fn label(self) -> &'static str {
        match self {
            Gate::Align => "align",
            Gate::Plan => "plan",
            Gate::Build => "build",
            Gate::Review => "review",
            Gate::Verify => "verify",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Gate::Align => "目標審查",
            Gate::Plan => "任務審查",
            Gate::Build => "建置",
            Gate::Review => "安全審查",
            Gate::Verify => "試跑驗收",
        }
    }
}

/// 由狀態推出它現在所在的關卡；終態與補件中回 `None`。
pub fn gate_for_status(status: JobStatus) -> Option<Gate> {
    match status {
        JobStatus::Aligning => Some(Gate::Align),
        JobStatus::Planning => Some(Gate::Plan),
        JobStatus::Building => Some(Gate::Build),
        JobStatus::Reviewing => Some(Gate::Review),
        JobStatus::Verifying => Some(Gate::Verify),
        _ => None,
    }
}

/// 對話中的說話者。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Speaker {
    User,
    Assistant,
}

/// 這則訊息怎麼進來的：系統附的最近對話（基本脈絡），或助理指定引用的原文。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Origin {
    #[default]
    Baseline,
    Cited,
}

/// 系統從事件紀錄逐字擷取的一則訊息。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    pub timestamp_ms: i64,
    pub speaker: Speaker,
    pub text: String,
    #[serde(default)]
    pub origin: Origin,
}

/// 助理指定、系統查無原文的佐證。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceMiss {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub reason: String,
}

/// 系統從需求者工作目錄讀出的佐證檔案。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EvidenceFile {
    pub path: String,
    pub content: String,
    pub bytes: u64,
    pub truncated: bool,
}

/// 系統拒絕讀取的佐證檔案。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RejectedFile {
    pub path: String,
    pub reason: String,
}

/// 建立工作時擷取的佐證（對話以外的部分）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Evidence {
    #[serde(default)]
    pub misses: Vec<EvidenceMiss>,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub files: Vec<EvidenceFile>,
    #[serde(default)]
    pub rejected_files: Vec<RejectedFile>,
}

/// 參數型別。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ParamType {
    String,
    Number,
    Integer,
    Boolean,
    Array,
    Object,
}

impl ParamType {
    pub fn as_str(self) -> &'static str {
        match self {
            ParamType::String => "string",
            ParamType::Number => "number",
            ParamType::Integer => "integer",
            ParamType::Boolean => "boolean",
            ParamType::Array => "array",
            ParamType::Object => "object",
        }
    }

    pub fn accepts(self, value: &Value) -> bool {
        match self {
            ParamType::String => value.is_string(),
            ParamType::Number => value.is_number(),
            ParamType::Integer => {
                value.is_i64()
                    || value.is_u64()
                    || value
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && n.fract() == 0.0)
            }
            ParamType::Boolean => value.is_boolean(),
            ParamType::Array => value.is_array(),
            ParamType::Object => value.is_object(),
        }
    }
}

/// 一個參數的規格。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParamSpec {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: ParamType,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
}

/// 工具規格（任務卡的 `program`）：寫進目錄。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolSpec {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub params: Vec<ParamSpec>,
    #[serde(default)]
    pub limits: Vec<String>,
    #[serde(default)]
    pub endpoints: Vec<String>,
}

/// 目標項目的來源。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlignSource {
    User,
    Assistant,
    Missing,
    Conflict,
}

/// 目標審查的逐項對照。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlignItem {
    pub item: String,
    pub source: AlignSource,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub decision: String,
}

/// 沿用判斷。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "UPPERCASE")]
pub enum Decision {
    Reuse {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(default)]
        params: Params,
    },
    Extend {
        #[serde(rename = "toolName")]
        tool_name: String,
        #[serde(default, rename = "addParams")]
        add_params: Vec<ParamSpec>,
        #[serde(default)]
        reason: String,
    },
    New {
        #[serde(default)]
        reason: String,
    },
}

impl Decision {
    pub fn label(&self) -> &'static str {
        match self {
            Decision::Reuse { .. } => "REUSE",
            Decision::Extend { .. } => "EXTEND",
            Decision::New { .. } => "NEW",
        }
    }
}

/// 目標審查的結果。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Alignment {
    pub goal: String,
    pub items: Vec<AlignItem>,
    #[serde(default)]
    pub assumptions: Vec<String>,
    pub decision: Decision,
}

/// 本次任務的參數值。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Instance {
    #[serde(default)]
    pub params: Params,
}

/// 可行性判斷的一項。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Feasibility {
    pub item: String,
    pub feasible: bool,
    #[serde(default)]
    pub reason: String,
}

/// 驗收目標的一條。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Acceptance {
    pub target: String,
    pub check: String,
    pub pass: String,
}

pub const PRIVACY_INCOGNITO: u32 = 0;
pub const PRIVACY_ROTATING: u32 = 1;
pub const PRIVACY_MAX_AGE_DAYS: u32 = 30;

/// 對外隱私設定（任務卡的 `privacy`）。缺欄位＝等級 0（無痕）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Privacy {
    #[serde(default)]
    pub level: u32,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_age_days: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_identifiers: Vec<String>,
}

/// 任務卡（schema 由 Rust 固定，內容是每件工作自己的資料）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCard {
    pub goal: String,
    pub program: ToolSpec,
    #[serde(default)]
    pub instance: Instance,
    #[serde(default)]
    pub example_params: Params,
    #[serde(default)]
    pub sources: Vec<Value>,
    #[serde(default)]
    pub feasibility: Vec<Feasibility>,
    #[serde(default)]
    pub output_example: String,
    #[serde(default)]
    pub acceptance: Vec<Acceptance>,
    #[serde(default)]
    pub privacy: Privacy,
    #[serde(default)]
    pub guidance_used: Vec<String>,
}

/// 追加方法條目：registry 裡名稱以 `factory-guidance-` 開頭的共用技能記錄，在任務審查時落成的快照。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GuidanceEntry {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub path: String,
}

/// 一輪補件問答。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InfoRound {
    pub asked_by: JobStatus,
    pub questions: Vec<String>,
    pub answers: Vec<String>,
    pub answered_at: i64,
}

/// 沿用結果（REUSE）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReuseResult {
    pub tool_name: String,
    pub version: u32,
    pub params: Params,
}

/// 發布結果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishedRef {
    pub tool_name: String,
    pub version: u32,
}

/// 一件工具工廠工作（`<data_dir>/factory/jobs/<id>/job.json`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Job {
    pub id: String,
    pub requirement: String,
    #[serde(default)]
    pub prior_work: Option<String>,
    #[serde(default)]
    pub requester_identity: Option<String>,
    #[serde(default)]
    pub requester_session_id: Option<String>,
    #[serde(default)]
    pub requester_agent_id: Option<String>,
    #[serde(default)]
    pub deliver: Option<DeliverTarget>,
    #[serde(default)]
    pub conversation: Option<Vec<ConversationMessage>>,
    #[serde(default)]
    pub evidence: Evidence,
    pub status: JobStatus,
    #[serde(default)]
    pub alignment: Option<Alignment>,
    #[serde(default)]
    pub task_card: Option<TaskCard>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub guidance_snapshot: Vec<GuidanceEntry>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub base_version: Option<u32>,
    #[serde(default)]
    pub repair_round: u32,
    #[serde(default)]
    pub last_findings: Option<String>,
    #[serde(default)]
    pub pending_questions: Vec<String>,
    #[serde(default)]
    pub info_resume_status: Option<JobStatus>,
    #[serde(default)]
    pub info_round_count: u32,
    #[serde(default)]
    pub info_rounds: Vec<InfoRound>,
    #[serde(default)]
    pub reuse: Option<ReuseResult>,
    #[serde(default)]
    pub published: Option<PublishedRef>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// 目錄記錄（`<data_dir>/factory/catalog/<tool>/tool.json`）。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogEntry {
    pub tool_name: String,
    pub purpose: String,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub params: Vec<ParamSpec>,
    #[serde(default)]
    pub limits: Vec<String>,
    #[serde(default)]
    pub endpoints: Vec<String>,
    pub version: u32,
    #[serde(default)]
    pub author_identity: Option<String>,
    pub source_job_id: String,
    pub created_at: i64,
    #[serde(default)]
    pub instance_params: Params,
    #[serde(default)]
    pub output_example: String,
    #[serde(default)]
    pub privacy: Privacy,
}

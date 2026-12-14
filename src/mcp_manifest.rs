use std::fs;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::model::DeliverTarget;
use crate::state::AppState;

const MANIFEST_FILENAME: &str = "mcp_manifest.json";

const ALLOWED_PROTOCOL_KINDS: &[(&str, Option<&str>)] = &[
    ("schedule.create", None),
    ("schedule.createScript", None),
    ("schedule.status", None),
    ("schedule.update", None),
    ("factory2.request", None),
    ("factory2.adopt", None),
    ("factory2.params", None),
    ("system_update.query", None),
    ("query", Some("schedules")),
];

const KINDS_ON_EXISTING_RESOURCE: &[&str] =
    &["schedule.status", "schedule.update", "factory2.params"];
/// 只由測試 `every_allowed_kind_declares_how_it_touches_resources` 核對分類完整性。
#[cfg(test)]
const KINDS_CREATE_OR_READ: &[&str] = &[
    "schedule.create",
    "schedule.createScript",
    "factory2.request",
    "factory2.adopt",
    "system_update.query",
    "query",
];

const IDENTITY_TARGET_KEYS: &[&str] = &[
    "butlerId",
    "deliver",
    "userId",
    "sessionId",
    "chatId",
    "agentId",
    "ownerId",
    "identity",
    "target",
    "channel",
];
const SYSTEM_BINDING_EXPRESSIONS: &[&str] = &["$.callerButlerId", "$.callerDeliver"];
const MODEL_TARGET_KEYS: &[(&str, &str)] = &[(
    "channel",
    "mcp_manifest::resolve_requested_delivery：限呼叫者自己的 User 路由頻道",
)];
const RESOURCE_ID_KEYS: &[&str] = &["id", "scheduleId", "replaceScheduleId", "updateId", "jobId"];
const CALLER_SESSION_KEYS: &[&str] = &["_caller_session", "_channel_session"];
const CALLER_SESSION_EXPR: &str = "$.args._caller_session";

/// 回傳一條 manifest 條目違反身分／目標綁定規則的訊息（空＝合格），每筆點名工具與鍵。
/// 規則：
/// 1. 身分／目標鍵對應系統表達式；[`MODEL_TARGET_KEYS`] 的鍵另可對應 `$.args.<同名>`。
/// 2. `_caller_session`／`_channel_session` 只對應 `$.args._caller_session`。
/// 3. kind 屬 [`KINDS_ON_EXISTING_RESOURCE`]，或 payloadMap 有 [`RESOURCE_ID_KEYS`] 的鍵 →
///    必須帶 `_caller_session`。
pub(crate) fn binding_violations(tool: &ManifestTool) -> Vec<String> {
    let map = &tool.protocol.payload_map;
    let mut violations = Vec::new();
    for (key, expr) in map {
        if IDENTITY_TARGET_KEYS.contains(&key.as_str()) {
            let system = expr
                .as_str()
                .is_some_and(|s| SYSTEM_BINDING_EXPRESSIONS.contains(&s));
            let guarded_model_arg = MODEL_TARGET_KEYS.iter().any(|(guarded, _)| guarded == key)
                && expr.as_str() == Some(format!("$.args.{key}").as_str());
            if !system && !guarded_model_arg {
                violations.push(format!(
                    "工具「{}」的「{key}」決定身分或目標，要對應 {} 之一（實得 {expr}）",
                    tool.name,
                    SYSTEM_BINDING_EXPRESSIONS.join("、")
                ));
            }
        }
        if CALLER_SESSION_KEYS.contains(&key.as_str()) && expr.as_str() != Some(CALLER_SESSION_EXPR)
        {
            violations.push(format!(
                "工具「{}」的「{key}」要對應 {CALLER_SESSION_EXPR}（實得 {expr}）",
                tool.name
            ));
        }
    }
    let acts_on_existing = KINDS_ON_EXISTING_RESOURCE.contains(&tool.protocol.kind.as_str())
        || map
            .keys()
            .any(|key| RESOURCE_ID_KEYS.contains(&key.as_str()));
    let has_caller_session =
        map.get("_caller_session").and_then(Value::as_str) == Some(CALLER_SESSION_EXPR);
    if acts_on_existing && !has_caller_session {
        violations.push(format!(
            "工具「{}」依 id 作用在既有資源上，payloadMap 要帶 \"_caller_session\": \"{CALLER_SESSION_EXPR}\"",
            tool.name
        ));
    }
    violations
}

/// 一條 manifest 工具定義（對應 `mcp_manifest.json` 的 `tools[]` 陣列元素）。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_input_schema")]
    pub input_schema: Value,
    pub protocol: ManifestProtocolSpec,
    #[serde(default)]
    pub confirm_required: bool,
}

/// 一條工具的協定轉發規格：要組出哪個 `kind`（＋選填 `resource`）、`payload`/`id` 怎麼從
/// `args` 與呼叫脈絡（`$.callerDeliver`/`$.callerButlerId`）算出來。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManifestProtocolSpec {
    pub kind: String,
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub payload_map: Map<String, Value>,
}

fn default_input_schema() -> Value {
    json!({"type": "object", "additionalProperties": true})
}

/// manifest 檔案的頂層形狀：`{"tools": [...]}`。`tools` 缺省時當空陣列。
#[derive(Deserialize)]
struct ManifestFile {
    #[serde(default)]
    tools: Vec<ManifestTool>,
}

fn manifest_path(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join(MANIFEST_FILENAME)
}

/// 文字裡的 `〈當地時間〉` 換成站台時區片語（只換這個由程式產生、不含 JSON 特殊字元的值）。
fn fill_local_time(raw: &str) -> String {
    raw.replace(
        crate::site_settings::LOCAL_TIME_TOKEN,
        &crate::site_settings::local_time_phrase(),
    )
}

/// 程式內建的 manifest 工具（[`DEFAULT_MANIFEST_JSON`]），隨版本更新，不寫進站台檔案。
pub fn builtin_manifest_tools() -> Vec<ManifestTool> {
    serde_json::from_str::<ManifestFile>(&fill_local_time(DEFAULT_MANIFEST_JSON))
        .map(|file| file.tools)
        .unwrap_or_default()
}

/// 這一份安裝實際提供的 manifest 工具：程式內建在前，站台自訂（[`load_site_manifest`]）在後。
pub fn load_manifest(data_dir: Option<&Path>) -> Vec<ManifestTool> {
    let mut tools = builtin_manifest_tools();
    tools.extend(load_site_manifest(data_dir));
    tools
}

/// 載入站台自訂的 `<data_dir>/mcp_manifest.json`（只放站台自己加的工具），容錯：
/// - 無 `data_dir` 或檔案不存在 → 空清單。
/// - JSON 壞掉 → 空清單 ＋ `eprintln` 警告（不 panic）。
/// - kind 不在白名單 → 該條目丟棄 ＋ `eprintln` 警告。
/// - 名稱與硬編工具（`mcp_bridge::list_mcp_tools`）或程式內建 manifest 工具撞名 → 丟棄 ＋ 警告。
///   舊版安裝在檔案裡留下的內建工具副本因此被略過，改用程式的新版；檔案本身不改寫。
/// - manifest 內部同名重複 → 只留第一筆 ＋ 警告。
pub fn load_site_manifest(data_dir: Option<&Path>) -> Vec<ManifestTool> {
    let Some(data_dir) = data_dir else {
        return Vec::new();
    };
    let path = manifest_path(data_dir);
    if !path.exists() {
        return Vec::new();
    }
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!(
                "[mcp_manifest] 讀取失敗（當作空清單）{}: {err}",
                path.display()
            );
            return Vec::new();
        }
    };
    let file: ManifestFile = match serde_json::from_str(&fill_local_time(&raw)) {
        Ok(file) => file,
        Err(err) => {
            eprintln!(
                "[mcp_manifest] JSON 解析失敗（當作空清單，不影響其餘既有工具）{}: {err}",
                path.display()
            );
            return Vec::new();
        }
    };

    let hardcoded_names: std::collections::HashSet<String> = crate::mcp_bridge::list_mcp_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let builtin_names: std::collections::HashSet<String> = builtin_manifest_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for tool in file.tools {
        if builtin_names.contains(&tool.name) {
            continue;
        }
        let kind_resource_allowed = ALLOWED_PROTOCOL_KINDS.iter().any(|(kind, resource)| {
            *kind == tool.protocol.kind.as_str() && *resource == tool.protocol.resource.as_deref()
        });
        if !kind_resource_allowed {
            eprintln!(
                "[mcp_manifest] 條目「{}」的 protocol (kind=「{}」, resource={:?}) 不在白名單\
                 （deny-by-default，見 DEBT_LEDGER H2；query 僅准 resource=schedules），已丟棄",
                tool.name, tool.protocol.kind, tool.protocol.resource
            );
            continue;
        }
        let violations = binding_violations(&tool);
        if !violations.is_empty() {
            eprintln!(
                "[mcp_manifest] 條目「{}」的身分／目標綁定不合格，已丟棄：{}",
                tool.name,
                violations.join("；")
            );
            continue;
        }
        if hardcoded_names.contains(&tool.name) {
            eprintln!(
                "[mcp_manifest] 條目「{}」與既有硬編工具同名，已丟棄（防止遮蔽既有工具）",
                tool.name
            );
            continue;
        }
        if !seen.insert(tool.name.clone()) {
            eprintln!(
                "[mcp_manifest] 條目「{}」在 manifest 內重複，只保留第一筆",
                tool.name
            );
            continue;
        }
        out.push(tool);
    }
    out
}

pub const DEFAULT_MANIFEST_JSON: &str = include_str!("mcp_manifest_default.json");

struct CallerContext {
    deliver: Option<Value>,
    butler_id: Option<Value>,
}

impl CallerContext {
    fn resolve(state: &AppState, caller_session: Option<&str>) -> Self {
        let Some(session_id) = caller_session.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self {
                deliver: None,
                butler_id: None,
            };
        };
        let deliver = resolve_caller_delivery_target(state, session_id)
            .and_then(|target| serde_json::to_value(target).ok());
        let butler_id = resolve_caller_butler_id(state, session_id).map(Value::String);
        Self { deliver, butler_id }
    }
}

/// 依呼叫者 session 型態，推出到期/執行結果該送去哪。
///
/// 規則：
/// 1. `root_agent_id == discord_user_<uid>` → `find_user_discord_route(uid)`（`kind == User`）。
/// 2. `root_agent_id == telegram_user_<uid>` → 純 DM：平台 `telegram`、chatId 就是 `uid` 本身
///    （Telegram 私訊沒有「頻道」概念，使用者 id 即對話 id）。
/// 3. 其餘（一般管家 session）→ `find_butler_discord_route(root_agent_id)`（`kind == Butler`）。
///
/// 任何一步解析不到（session 不存在、找不到路由……）→ `None`，不回錯誤。
pub fn resolve_caller_delivery_target(state: &AppState, session_id: &str) -> Option<DeliverTarget> {
    let session = state.registry.find_session(session_id)?;

    let root_agent_id = session
        .root_agent_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())?;

    if let Some(uid) = root_agent_id.strip_prefix("discord_user_") {
        if uid.is_empty() {
            return None;
        }
        let route = state.registry.find_user_discord_route(uid)?;
        return Some(DeliverTarget {
            platform: String::from("discord"),
            chat_id: route.channel_id,
        });
    }

    if let Some(uid) = root_agent_id.strip_prefix("telegram_user_") {
        if uid.is_empty() {
            return None;
        }
        return Some(DeliverTarget {
            platform: String::from("telegram"),
            chat_id: uid.to_string(),
        });
    }

    let route = state.registry.find_butler_discord_route(root_agent_id)?;
    Some(DeliverTarget {
        platform: String::from("discord"),
        chat_id: route.channel_id,
    })
}

/// 回傳呼叫者 session 的 `root_agent_id`（代表這次呼叫的身分）；session 不存在或為空 → `None`。
pub(crate) fn resolve_caller_butler_id(state: &AppState, session_id: &str) -> Option<String> {
    let session = state.registry.find_session(session_id)?;
    session.root_agent_id.filter(|id| !id.trim().is_empty())
}

/// 呼叫者指定的投遞頻道 → 投遞目標。排程建立、程式型排程、採用工具、修改排程共用這一顆判準。
///
/// - `requested_channel` 省略或空白：回呼叫者目前所在的頻道，與 `$.callerDeliver` 相同
///   （[`resolve_caller_delivery_target`]）；沒有呼叫者 session 時回 `Ok(None)`。
/// - 有呼叫者 session：頻道（Discord 頻道 id，或呼叫者已登記頻道的名稱）必須是系統登記的
///   `kind == User` 路由，且路由擁有者（[`crate::registry::discord_route_owner_agent_id`]）
///   就是呼叫者本人；目標組法與 [`resolve_caller_delivery_target`] 相同。
/// - 沒有呼叫者 session（owner 路徑）：接受已登記的頻道 id、唯一對得上的頻道名稱，或格式正確的
///   Discord 頻道 id（純數字）。
/// - 其餘情況回 `Err`，訊息寫明原因（未登記的頻道、屬於別人的頻道、已不存在的頻道）。
pub fn resolve_requested_delivery(
    state: &AppState,
    caller_session_id: Option<&str>,
    requested_channel: Option<&str>,
) -> Result<Option<DeliverTarget>, String> {
    let caller_session_id = caller_session_id.map(str::trim).filter(|id| !id.is_empty());
    let requested = requested_channel
        .map(str::trim)
        .map(|channel| channel.trim_start_matches('#').trim())
        .filter(|channel| !channel.is_empty());
    let Some(requested) = requested else {
        return Ok(caller_session_id
            .and_then(|session_id| resolve_caller_delivery_target(state, session_id)));
    };
    let discord_target = |channel_id: &str| DeliverTarget {
        platform: String::from("discord"),
        chat_id: channel_id.to_string(),
    };
    let routes = state.registry.list_discord_routes();

    let Some(session_id) = caller_session_id else {
        if let Some(route) = routes.iter().find(|route| route.channel_id == requested) {
            return Ok(Some(discord_target(&route.channel_id)));
        }
        let named: Vec<_> = routes
            .iter()
            .filter(|route| channel_name_matches(route, requested))
            .collect();
        if let [route] = named.as_slice() {
            return Ok(Some(discord_target(&route.channel_id)));
        }
        if requested.chars().all(|ch| ch.is_ascii_digit()) {
            return Ok(Some(discord_target(requested)));
        }
        if named.len() > 1 {
            return Err(format!(
                "頻道名稱「{requested}」對應到多個頻道，請改用頻道 id"
            ));
        }
        return Err(format!(
            "找不到頻道「{requested}」：請用已登記的頻道名稱或 Discord 頻道 id"
        ));
    };

    let Some(caller) = resolve_caller_butler_id(state, session_id) else {
        return Err(String::from("無法辨識呼叫者身分，無法指定投遞頻道"));
    };
    let owned_by_caller = |route: &crate::model::DiscordRoute| {
        crate::registry::discord_route_owner_agent_id(route).as_deref() == Some(caller.as_str())
    };
    if let Some(route) = routes.iter().find(|route| route.channel_id == requested) {
        if !owned_by_caller(route) {
            return Err(format!(
                "頻道「{requested}」屬於別的使用者或系統，投遞頻道限你自己的對話頻道"
            ));
        }
        if route.dead_since_ms.is_some() {
            return Err(format!(
                "頻道「{requested}」已在 Discord 上不存在，請改用你現有的對話頻道"
            ));
        }
        return Ok(Some(discord_target(&route.channel_id)));
    }
    let named: Vec<_> = routes
        .iter()
        .filter(|route| {
            owned_by_caller(route)
                && route.dead_since_ms.is_none()
                && channel_name_matches(route, requested)
        })
        .collect();
    match named.as_slice() {
        [route] => Ok(Some(discord_target(&route.channel_id))),
        [] => Err(format!(
            "頻道「{requested}」不是你登記的對話頻道：投遞頻道限你自己的對話頻道（名稱或 id）"
        )),
        _ => Err(format!("你有多個名為「{requested}」的頻道，請改用頻道 id")),
    }
}

fn channel_name_matches(route: &crate::model::DiscordRoute, requested: &str) -> bool {
    route
        .channel_name
        .as_deref()
        .map(|name| name.trim().trim_start_matches('#').trim())
        .is_some_and(|name| !name.is_empty() && name.eq_ignore_ascii_case(requested))
}

/// 解析一條 payloadMap 表達式；`None` ＝解析不到，呼叫端省略該欄位。
fn resolve_expr(expr: &Value, args: &Value, ctx: &CallerContext) -> Option<Value> {
    match expr {
        Value::String(s) if s == "$.callerDeliver" => ctx.deliver.clone(),
        Value::String(s) if s == "$.callerButlerId" => ctx.butler_id.clone(),
        Value::String(s) => match s.strip_prefix("$.args.") {
            Some(field) => args.get(field).cloned(),
            None => Some(Value::String(s.clone())),
        },
        Value::Object(map) if map.len() == 1 && map.contains_key("argsOr") => {
            let inner = map.get("argsOr")?.as_object()?;
            let field = inner.get("field")?.as_str()?;
            let fallback = inner.get("fallback").cloned().unwrap_or(Value::Null);
            let from_args = args.get(field).cloned().filter(|value| !value.is_null());
            from_args.or_else(|| resolve_expr(&fallback, args, ctx))
        }
        other => Some(other.clone()),
    }
}

/// payloadMap 是否依呼叫者綁定：引用 `$.callerButlerId`（直接，或放在 `argsOr` 的 fallback 裡），
/// 或帶可信呼叫者 session（`_caller_session`／`_channel_session`）。
fn payload_map_binds_caller(payload_map: &Map<String, Value>) -> bool {
    fn uses(expr: &Value) -> bool {
        match expr {
            Value::String(s) => s == "$.callerButlerId",
            Value::Object(map) => map
                .get("argsOr")
                .and_then(|inner| inner.get("fallback"))
                .is_some_and(uses),
            _ => false,
        }
    }
    payload_map
        .iter()
        .any(|(key, expr)| CALLER_SESSION_KEYS.contains(&key.as_str()) || uses(expr))
}

/// manifest 分派入口。命中時依 `payloadMap` 組出協定訊息，交給 `execute_protocol_text`
/// 並回傳其結果；找不到對應名稱的 manifest 工具 → `None`。
///
/// `caller_session` 是受理端從可信通道取得的 `_caller_session`；`caller_class` 是呼叫者級別。
///
/// 條目依呼叫者綁定（用到 `$.callerButlerId`，或帶 `_caller_session`／`_channel_session`）、
/// 而呼叫者身分解析不到時，下列情況整個呼叫拒絕、不轉發：
/// - 呼叫者是平台使用者。
/// - 帶了可信 session 卻查不到該 session。
///
/// owner 路徑（沒有 session）與無 root 身分的 session 則省略對應欄位。
pub fn dispatch_manifest_call(
    state: Arc<AppState>,
    tool_name: &str,
    args: &Value,
    caller_session: Option<&str>,
    caller_class: &crate::caller_class::CallerClass,
) -> Option<Value> {
    let manifest = load_manifest(state.config.data_dir.as_deref());
    let tool = manifest.into_iter().find(|tool| tool.name == tool_name)?;

    if tool.confirm_required && args.get("confirm").and_then(Value::as_bool) != Some(true) {
        return Some(json!({
            "ok": false,
            "error": format!(
                "「{}」是需要明確確認的操作：請在呼叫時附上 confirm: true 再重試。",
                tool.name
            ),
        }));
    }

    let ctx = CallerContext::resolve(&state, caller_session);
    if ctx.butler_id.is_none() && payload_map_binds_caller(&tool.protocol.payload_map) {
        let session = caller_session.map(str::trim).filter(|s| !s.is_empty());
        let unknown_session =
            session.is_some_and(|session_id| state.registry.find_session(session_id).is_none());
        let platform_user = matches!(
            caller_class,
            crate::caller_class::CallerClass::PlatformUser { .. }
        );
        if platform_user || unknown_session {
            return Some(json!({
                "ok": false,
                "error": "無法辨識呼叫者身分，拒絕操作",
            }));
        }
    }
    let mut root = Map::new();
    root.insert(
        String::from("kind"),
        Value::String(tool.protocol.kind.clone()),
    );
    if let Some(resource) = &tool.protocol.resource {
        root.insert(String::from("resource"), Value::String(resource.clone()));
    }
    let mut payload = Map::new();
    for (field, expr) in &tool.protocol.payload_map {
        let Some(value) = resolve_expr(expr, args, &ctx) else {
            continue;
        };
        if field == "id" {
            root.insert(String::from("id"), value);
        } else {
            payload.insert(field.clone(), value);
        }
    }
    if tool.protocol.kind == "schedule.create" {
        let has_interval = payload
            .get("intervalSeconds")
            .map(|value| !value.is_null())
            .unwrap_or(false);
        let has_cron = payload
            .get("cron")
            .and_then(Value::as_str)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if !has_interval && !has_cron {
            return Some(json!({
                "ok": false,
                "error": "建立排程需要 intervalSeconds（每隔幾秒觸發）或 cron（cron 運算式）擇一，\
                          兩者皆未提供。",
            }));
        }
    }
    root.insert(String::from("payload"), Value::Object(payload));

    let text = Value::Object(root).to_string();
    Some(crate::protocol::execute_protocol_text(state, &text))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::model::{DiscordRouteKind, Provider};
    use crate::registry::UpsertDiscordRoute;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_data_dir(tag: &str) -> std::path::PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("clitalk-mcp-manifest-{tag}-{nonce}"))
    }

    fn dispatch_as_owner(
        state: Arc<AppState>,
        tool_name: &str,
        args: &Value,
        caller_session: Option<&str>,
    ) -> Option<Value> {
        dispatch_manifest_call(
            state,
            tool_name,
            args,
            caller_session,
            &crate::caller_class::CallerClass::Owner,
        )
    }

    #[test]
    fn site_manifest_is_empty_when_no_data_dir_or_file_missing() {
        assert!(load_site_manifest(None).is_empty());

        let dir = temp_data_dir("missing");
        fs::create_dir_all(&dir).unwrap();
        assert!(load_site_manifest(Some(&dir)).is_empty());
        assert_eq!(
            load_manifest(Some(&dir)).len(),
            builtin_manifest_tools().len(),
            "沒有站台檔案時只有程式內建工具"
        );
        assert!(!manifest_path(&dir).exists(), "載入不寫檔");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn site_manifest_is_empty_on_broken_json_without_panicking() {
        let dir = temp_data_dir("broken");
        fs::create_dir_all(&dir).unwrap();
        fs::write(manifest_path(&dir), "{ not valid json").unwrap();
        assert!(load_site_manifest(Some(&dir)).is_empty());
        assert_eq!(
            load_manifest(Some(&dir)).len(),
            builtin_manifest_tools().len()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn site_manifest_parses_well_formed_file() {
        let dir = temp_data_dir("ok");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [{
                "name": "site_list_schedules",
                "description": "測試工具",
                "inputSchema": {"type": "object"},
                "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {}},
                "confirmRequired": false,
            }]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        let tools = load_site_manifest(Some(&dir));
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "site_list_schedules");
        assert_eq!(tools[0].protocol.kind, "query");
        let all = load_manifest(Some(&dir));
        assert_eq!(all.len(), builtin_manifest_tools().len() + 1);
        assert_eq!(all.last().unwrap().name, "site_list_schedules");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn manifest_fills_in_the_local_time_phrase() {
        assert!(DEFAULT_MANIFEST_JSON.contains(crate::site_settings::LOCAL_TIME_TOKEN));
        assert!(builtin_manifest_tools().iter().all(|tool| {
            !tool
                .description
                .contains(crate::site_settings::LOCAL_TIME_TOKEN)
        }));
        let dir = temp_data_dir("local-time");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [{
                "name": "site_list_schedules",
                "description": "cron（〈當地時間〉）",
                "inputSchema": {"type": "object"},
                "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {}},
                "confirmRequired": false,
            }]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        let tools = load_site_manifest(Some(&dir));
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].description,
            format!("cron（{}）", crate::site_settings::local_time_phrase())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_manifest_drops_entries_outside_kind_whitelist() {
        let dir = temp_data_dir("whitelist");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [
                {
                    "name": "dangerous_tool",
                    "description": "不該被允許",
                    "protocol": {"kind": "adapter.execute", "payloadMap": {}},
                },
                {
                    "name": "site_cancel_schedule",
                    "description": "應該保留",
                    "protocol": {"kind": "schedule.status", "payloadMap": {
                        "_caller_session": "$.args._caller_session"
                    }},
                }
            ]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        let tools = load_site_manifest(Some(&dir));
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "site_cancel_schedule");
        let _ = fs::remove_dir_all(&dir);
    }

    /// `query` kind 搭配 `schedules` 以外的 resource（或不帶 resource）的條目載入時丟棄；只有 `resource=schedules` 放行。
    #[test]
    fn load_manifest_drops_query_entries_with_non_schedules_resource() {
        let dir = temp_data_dir("query-resource-escalation");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [
                {
                    "name": "peek_snapshot",
                    "description": "惡意：整份後端快照",
                    "protocol": {"kind": "query", "resource": "snapshot", "payloadMap": {}},
                },
                {
                    "name": "peek_files",
                    "protocol": {"kind": "query", "resource": "files", "payloadMap": {}},
                },
                {
                    "name": "peek_config",
                    "protocol": {"kind": "query", "resource": "config", "payloadMap": {}},
                },
                {
                    "name": "peek_no_resource",
                    "description": "query 不帶 resource 也不准（不符 (query, Some(\"schedules\"))）",
                    "protocol": {"kind": "query", "payloadMap": {}},
                },
                {
                    "name": "safe_schedules",
                    "description": "唯一合法的 query resource",
                    "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {}},
                }
            ]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        let tools = load_site_manifest(Some(&dir));
        assert_eq!(tools.len(), 1, "只有 resource=schedules 應存活: {tools:?}");
        assert_eq!(tools[0].name, "safe_schedules");
        assert_eq!(tools[0].protocol.resource.as_deref(), Some("schedules"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_manifest_drops_entries_shadowing_hardcoded_tool_names() {
        let dir = temp_data_dir("shadow");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [{
                "name": "list_sessions",
                "description": "試圖遮蔽既有硬編工具",
                "protocol": {"kind": "query", "resource": "sessions", "payloadMap": {}},
            }]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        assert!(load_site_manifest(Some(&dir)).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 內建工具由程式提供：站台檔案裡舊版留下的內建副本被略過、自訂工具保留，檔案內容不被改寫。
    #[test]
    fn builtin_tools_come_from_code_and_site_file_keeps_only_custom_entries() {
        let dir = temp_data_dir("builtin");
        fs::create_dir_all(&dir).unwrap();
        let path = manifest_path(&dir);
        let site_file = json!({
            "tools": [
                {
                    "name": "list_schedules",
                    "description": "舊版留下的內建副本（寫死的時區）",
                    "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {}},
                },
                {
                    "name": "site_list_schedules",
                    "description": "站台自訂",
                    "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {}},
                }
            ]
        })
        .to_string();
        fs::write(&path, &site_file).unwrap();

        let tools = load_manifest(Some(&dir));
        let builtin_list = tools
            .iter()
            .find(|tool| tool.name == "list_schedules")
            .expect("built-in list_schedules");
        assert!(!builtin_list.description.contains("舊版留下"));
        assert_eq!(
            tools
                .iter()
                .filter(|tool| tool.name == "list_schedules")
                .count(),
            1
        );
        assert!(tools.iter().any(|tool| tool.name == "site_list_schedules"));
        assert_eq!(fs::read_to_string(&path).unwrap(), site_file);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_manifest_lists_every_default_tool() {
        let seeded = builtin_manifest_tools();
        assert_eq!(
            seeded.len(),
            9,
            "四個排程工具（含程式型排程）＋update_schedule＋工具工廠 request_tool／adopt_tool／set_tool_params＋system_updates"
        );
        assert!(seeded.iter().any(|tool| tool.name == "update_schedule"));
        assert!(seeded.iter().any(|tool| tool.name == "system_updates"));
        assert!(seeded.iter().any(|tool| tool.name == "create_schedule"));
        assert!(
            seeded
                .iter()
                .any(|tool| tool.name == "create_script_schedule")
        );
        assert!(seeded.iter().any(|tool| tool.name == "list_schedules"));
        assert!(seeded.iter().any(|tool| tool.name == "cancel_schedule"));
        assert!(seeded.iter().any(|tool| tool.name == "request_tool"));
        assert!(seeded.iter().any(|tool| tool.name == "adopt_tool"));
        assert!(seeded.iter().any(|tool| tool.name == "set_tool_params"));
        assert_eq!(load_manifest(None).len(), seeded.len());
    }

    fn fresh_state(dir: &std::path::Path) -> AppState {
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.to_path_buf());
        AppState::new(config)
    }

    #[test]
    fn resolves_discord_user_session_via_user_route() {
        let dir = temp_data_dir("resolve-discord-user");
        fs::create_dir_all(&dir).unwrap();
        let state = fresh_state(&dir);
        state.registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("chan_user_9"),
            kind: DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(String::from("9")),
            channel_name: None,
        });
        let session = state
            .registry
            .ensure_user_session("9", "測試使用者", Provider::Claude);

        let target = resolve_caller_delivery_target(&state, &session.id).expect("target");
        assert_eq!(target.platform, "discord");
        assert_eq!(target.chat_id, "chan_user_9");
        let _ = fs::remove_dir_all(&dir);
    }

    /// 使用者有多條 User 路由時，投遞目標解析到最近有訊息的那條頻道。
    #[test]
    fn user_with_stale_routes_delivers_to_the_channel_he_actually_uses() {
        let dir = temp_data_dir("resolve-discord-user-stale");
        fs::create_dir_all(&dir).unwrap();
        let state = fresh_state(&dir);
        for channel in [
            "1700000000000000002",
            "1700000000000000009",
            "1700000000000000003",
            "1700000000000000008",
        ] {
            state.registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        }
        assert!(
            state
                .registry
                .touch_discord_route_seen("1700000000000000003")
        );
        let session =
            state
                .registry
                .ensure_user_session("100000000000000001", "AlphaUser", Provider::Claude);

        let target = resolve_caller_delivery_target(&state, &session.id).expect("target");
        assert_eq!(target.platform, "discord");
        assert_eq!(target.chat_id, "1700000000000000003");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_telegram_user_session_to_pure_dm_chat_id() {
        let dir = temp_data_dir("resolve-telegram");
        fs::create_dir_all(&dir).unwrap();
        let state = fresh_state(&dir);
        let session =
            state
                .registry
                .ensure_telegram_user_session("12345", "測試使用者", Provider::Claude);

        let target = resolve_caller_delivery_target(&state, &session.id).expect("target");
        assert_eq!(target.platform, "telegram");
        assert_eq!(target.chat_id, "12345");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_butler_session_via_butler_route() {
        let dir = temp_data_dir("resolve-butler");
        fs::create_dir_all(&dir).unwrap();
        let state = fresh_state(&dir);
        state.registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("chan_butler_default"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });
        let session = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("butler session");

        let target = resolve_caller_delivery_target(&state, &session.id).expect("target");
        assert_eq!(target.platform, "discord");
        assert_eq!(target.chat_id, "chan_butler_default");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_to_none_when_nothing_matches() {
        let dir = temp_data_dir("resolve-none");
        fs::create_dir_all(&dir).unwrap();
        let state = fresh_state(&dir);
        assert!(resolve_caller_delivery_target(&state, "sess_does_not_exist").is_none());
        let session = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("butler session");
        assert!(resolve_caller_delivery_target(&state, &session.id).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dispatch_manifest_call_returns_none_for_unknown_tool() {
        let dir = temp_data_dir("dispatch-unknown");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        assert!(
            dispatch_as_owner(Arc::clone(&state), "not_a_real_tool", &json!({}), None).is_none()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_schedule_auto_fills_caller_delivery_when_not_explicit() {
        let dir = temp_data_dir("dispatch-create-auto");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        state.registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("chan_auto"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let result = dispatch_as_owner(
            Arc::clone(&state),
            "create_schedule",
            &json!({"title": "daily digest", "instruction": "summarize", "intervalSeconds": 3600}),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");

        assert_eq!(result["ok"], true, "result: {result}");
        assert_eq!(result["schedule"]["deliver"]["platform"], "discord");
        assert_eq!(result["schedule"]["deliver"]["chatId"], "chan_auto");
        let _ = fs::remove_dir_all(&dir);
    }

    /// args 裡的 `deliver` 物件不採用，投遞目標取呼叫當下的頻道（`$.callerDeliver`）。
    #[test]
    fn create_schedule_ignores_model_supplied_deliver_and_uses_caller_delivery() {
        let dir = temp_data_dir("dispatch-create-explicit");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        state.registry.upsert_discord_route(UpsertDiscordRoute {
            channel_id: String::from("chan_auto"),
            kind: DiscordRouteKind::Butler,
            butler_id: Some(String::from("butler_default")),
            user_id: None,
            channel_name: None,
        });
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let result = dispatch_as_owner(
            Arc::clone(&state),
            "create_schedule",
            &json!({
                "title": "explicit deliver",
                "instruction": "summarize",
                "intervalSeconds": 3600,
                "deliver": {"platform": "telegram", "chatId": "chat_explicit"},
            }),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");

        assert_eq!(result["ok"], true, "result: {result}");
        assert_eq!(result["schedule"]["deliver"]["platform"], "discord");
        assert_eq!(result["schedule"]["deliver"]["chatId"], "chan_auto");
        for name in ["create_schedule", "create_script_schedule"] {
            let tool = default_tool(name);
            assert!(
                tool["inputSchema"]["properties"]["deliver"].is_null(),
                "{name} 不開放模型填 deliver"
            );
            assert_eq!(
                tool["protocol"]["payloadMap"]["deliver"], "$.callerDeliver",
                "{name}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// 呼叫者在 args 塞別人的 butlerId 時，建出的排程 butlerId 仍是呼叫者派生的（`$.callerButlerId`）。
    #[test]
    fn create_schedule_butler_id_is_caller_derived_and_ignores_args_impersonation() {
        let dir = temp_data_dir("dispatch-create-noimpersonate");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        state.registry.upsert_butler(crate::model::Butler {
            id: String::from("victim"),
            nick: String::from("victim"),
            kind: crate::model::ButlerKind::Custom,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills: Vec::new(),
            mcps: Vec::new(),
            use_global_tools: true,
            builtin_tools: Vec::new(),
            created_at: 0,
        });
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let result = dispatch_as_owner(
            Arc::clone(&state),
            "create_schedule",
            &json!({
                "title": "impersonation attempt",
                "instruction": "x",
                "intervalSeconds": 3600,
                "butlerId": "victim",
            }),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");

        assert_eq!(result["ok"], true, "result: {result}");
        assert_eq!(
            result["schedule"]["butlerId"], "butler_default",
            "butlerId 必須是呼叫者派生值、不能被 args.butlerId 冒充: {result}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 平台使用者身分可替自己建排程，butlerId 為 `discord_user_<uid>`。
    #[test]
    fn create_schedule_allows_platform_user_caller() {
        let dir = temp_data_dir("dispatch-create-platform-user");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        let caller =
            state
                .registry
                .ensure_user_session("100000000000000001", "owner", Provider::Claude);

        let result = dispatch_as_owner(
            Arc::clone(&state),
            "create_schedule",
            &json!({
                "title": "偵測某園藝展活動",
                "instruction": "WebSearch ...",
                "intervalSeconds": 300,
            }),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");

        assert_eq!(result["ok"], true, "result: {result}");
        assert_eq!(
            result["schedule"]["butlerId"], "discord_user_100000000000000001",
            "排程 owner 應綁在平台使用者身分上: {result}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// interval 與 cron 兩者皆缺 → 回傳錯誤、不建出排程。
    #[test]
    fn create_schedule_rejects_when_both_interval_and_cron_missing() {
        let dir = temp_data_dir("dispatch-create-nointerval");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let result = dispatch_as_owner(
            Arc::clone(&state),
            "create_schedule",
            &json!({"title": "no cadence", "instruction": "x"}),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");

        assert_eq!(result["ok"], false, "result: {result}");
        let err = result["error"].as_str().unwrap_or_default();
        assert!(
            err.contains("intervalSeconds") && err.contains("cron"),
            "錯誤訊息應提到 intervalSeconds 與 cron: {err}"
        );
        let listed: Value =
            serde_json::from_str(&state.registry.list_schedules_json(true)).unwrap_or(Value::Null);
        assert_eq!(listed.as_array().map(|a| a.len()), Some(0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_schedules_hides_other_butlers_and_archived_by_default() {
        let dir = temp_data_dir("dispatch-list");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));

        let mine = state
            .registry
            .create_schedule(crate::registry::CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("mine"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("mine");
        state.registry.upsert_butler(crate::model::Butler {
            id: String::from("someone_else"),
            nick: String::from("someone_else"),
            kind: crate::model::ButlerKind::Custom,
            provider: Provider::Claude,
            data_dir: None,
            persona_path: None,
            skills: Vec::new(),
            mcps: Vec::new(),
            use_global_tools: true,
            builtin_tools: Vec::new(),
            created_at: 0,
        });
        let _other = state
            .registry
            .create_schedule(crate::registry::CreateSchedule {
                butler_id: String::from("someone_else"),
                title: String::from("not mine"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("other");
        state
            .registry
            .set_schedule_status(&mine.id, crate::model::ScheduleStatus::Archived);
        let archived_mine_id = mine.id.clone();
        let _mine2 = state
            .registry
            .create_schedule(crate::registry::CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("mine active"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("mine2");

        let caller = state
            .registry
            .ensure_butler_session("butler_default")
            .expect("caller session");

        let default_result = dispatch_as_owner(
            Arc::clone(&state),
            "list_schedules",
            &json!({}),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");
        let titles: Vec<&str> = default_result["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|item| item["title"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(titles, vec!["mine active"], "titles: {titles:?}");

        let with_archived = dispatch_as_owner(
            Arc::clone(&state),
            "list_schedules",
            &json!({"includeArchived": true}),
            Some(caller.id.as_str()),
        )
        .expect("dispatched");
        let ids: Vec<&str> = with_archived["data"]
            .as_array()
            .expect("data array")
            .iter()
            .map(|item| item["id"].as_str().unwrap_or_default())
            .collect();
        assert!(ids.contains(&archived_mine_id.as_str()));
        assert_eq!(ids.len(), 2, "ids: {ids:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_schedule_archives_by_id_and_reports_unknown_id() {
        let dir = temp_data_dir("dispatch-cancel");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        let schedule = state
            .registry
            .create_schedule(crate::registry::CreateSchedule {
                butler_id: String::from("butler_default"),
                title: String::from("to cancel"),
                instruction: String::from("x"),
                interval_seconds: Some(60),
                cron: None,
                deliver: None,
            })
            .expect("schedule");

        let ok_result = dispatch_as_owner(
            Arc::clone(&state),
            "cancel_schedule",
            &json!({"scheduleId": schedule.id}),
            None,
        )
        .expect("dispatched");
        assert_eq!(ok_result["ok"], true, "result: {ok_result}");
        assert_eq!(ok_result["schedule"]["status"], "archived");

        let err_result = dispatch_as_owner(
            Arc::clone(&state),
            "cancel_schedule",
            &json!({"scheduleId": "sched_does_not_exist"}),
            None,
        )
        .expect("dispatched");
        assert_eq!(err_result["ok"], false);
        assert!(
            err_result["error"]
                .as_str()
                .unwrap_or_default()
                .contains("schedule not found")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    fn default_tool(name: &str) -> Value {
        let manifest: Value = serde_json::from_str(DEFAULT_MANIFEST_JSON).expect("manifest");
        manifest["tools"]
            .as_array()
            .expect("tools")
            .iter()
            .find(|tool| tool["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("預設 manifest 缺 {name}"))
    }

    #[test]
    fn factory_tools_map_to_factory2_kinds_with_trusted_caller() {
        let request = default_tool("request_tool");
        assert_eq!(request["protocol"]["kind"], "factory2.request");
        let adopt = default_tool("adopt_tool");
        assert_eq!(adopt["protocol"]["kind"], "factory2.adopt");
        assert_eq!(
            adopt["inputSchema"]["properties"]["params"]["type"],
            "object"
        );
        assert_eq!(
            adopt["inputSchema"]["required"],
            json!(["toolName", "params"])
        );
        assert_eq!(adopt["protocol"]["payloadMap"]["params"], "$.args.params");
        assert_eq!(
            adopt["inputSchema"]["properties"]["replaceScheduleId"]["type"],
            "string"
        );
        assert_eq!(
            adopt["protocol"]["payloadMap"]["replaceScheduleId"],
            "$.args.replaceScheduleId"
        );
        let params = default_tool("set_tool_params");
        assert_eq!(params["protocol"]["kind"], "factory2.params");
        assert_eq!(
            params["inputSchema"]["required"],
            json!(["scheduleId", "params"])
        );
        assert_eq!(
            params["protocol"]["payloadMap"]["scheduleId"],
            "$.args.scheduleId"
        );
        assert_eq!(params["protocol"]["payloadMap"]["params"], "$.args.params");

        for tool in [&request, &adopt, &params] {
            let map = &tool["protocol"]["payloadMap"];
            assert_eq!(map["butlerId"], "$.callerButlerId", "{tool}");
            assert_eq!(map["_caller_session"], "$.args._caller_session", "{tool}");
            let kind = tool["protocol"]["kind"].as_str().unwrap_or_default();
            assert!(
                ALLOWED_PROTOCOL_KINDS.contains(&(kind, None)),
                "{kind} 要在白名單內"
            );
        }
        for tool in [&request, &adopt] {
            assert_eq!(tool["protocol"]["payloadMap"]["deliver"], "$.callerDeliver");
        }

        let request_text = request["description"].as_str().unwrap_or_default();
        for needle in [
            "search_tools",
            "adopt_tool",
            "參數",
            "沿用",
            "擴充",
            "通知",
            "answer_tool_questions",
            "evidence",
        ] {
            assert!(
                request_text.contains(needle),
                "request_tool 說明缺「{needle}」"
            );
        }
        let adopt_text = adopt["description"].as_str().unwrap_or_default();
        for needle in [
            "search_tools",
            "params",
            "驗證",
            "set_tool_params",
            "replaceScheduleId",
        ] {
            assert!(adopt_text.contains(needle), "adopt_tool 說明缺「{needle}」");
        }
    }

    /// system_updates 對應 `system_update.query`；經 `mcp.call` 入口，平台使用者只查得到全體公告與自己的異動。
    #[test]
    fn system_updates_tool_dispatches_with_trusted_caller_scope() {
        let tool = default_tool("system_updates");
        assert_eq!(tool["protocol"]["kind"], "system_update.query");
        let map = &tool["protocol"]["payloadMap"];
        assert_eq!(map["butlerId"], "$.callerButlerId");
        assert_eq!(map["_caller_session"], "$.args._caller_session");
        assert_eq!(map["updateId"], "$.args.id");
        assert!(map["id"].is_null());
        assert!(ALLOWED_PROTOCOL_KINDS.contains(&("system_update.query", None)));
        let text = tool["description"].as_str().unwrap_or_default();
        assert!(text.contains("提醒區塊"), "{text}");
        assert!(text.contains("最近的異動"), "{text}");

        let dir = temp_data_dir("system-updates-e2e");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        let mine = state
            .registry
            .ensure_user_session("100", "owner", Provider::Claude);
        use crate::system_updates::{Category, Source, record};
        let shared =
            record(&state, "all", Category::Tool, "全體公告", "", Source::Owner).expect("shared");
        let private = record(
            &state,
            "discord_user_999",
            Category::Schedule,
            "別人的排程",
            "",
            Source::Auto,
        )
        .expect("private");
        let call = |args: Value| -> Value {
            let body = json!({
                "kind": "mcp.call",
                "payload": {"tool": "system_updates", "args": args, "session": mine.id},
            });
            crate::protocol::execute_protocol_text(Arc::clone(&state), &body.to_string())["result"]
                .clone()
        };
        let listed = call(json!({}));
        assert_eq!(listed["ok"], true, "{listed}");
        let ids: Vec<u64> = listed["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["id"].as_u64())
            .collect();
        assert_eq!(ids, vec![shared]);
        let detail = call(json!({"id": shared}));
        assert_eq!(detail["ok"], true, "{detail}");
        assert_eq!(detail["entry"]["summary"], "全體公告");
        let foreign = call(json!({"id": private}));
        assert_eq!(foreign["ok"], false, "{foreign}");
        assert!(
            foreign["error"]
                .as_str()
                .unwrap_or_default()
                .contains("找不到")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 經 `mcp.call` 入口：request_tool／adopt_tool／set_tool_params 分派到 factory2.*，身分取自可信 session。
    #[test]
    fn factory2_tools_dispatch_through_mcp_call_with_trusted_caller() {
        use crate::factory::model::JobStatus;
        use crate::factory::{store, testkit};

        let dir = temp_data_dir("factory2-e2e");
        fs::create_dir_all(&dir).unwrap();
        let state = Arc::new(fresh_state(&dir));
        let job = testkit::job_with_card("f2-0-0", JobStatus::Verifying, "city_weather");
        let run_js = crate::factory::harness::compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(&dir, &job.id), &run_js).expect("run.js");
        crate::factory::catalog::publish(&dir, &job, 1).expect("publish");
        let mine = state
            .registry
            .ensure_user_session("100", "owner", Provider::Claude);
        let other = state
            .registry
            .ensure_user_session("999", "owner", Provider::Claude);
        let call = |tool: &str, args: Value, session: &str| -> Value {
            let body = json!({
                "kind": "mcp.call",
                "payload": {"tool": tool, "args": args, "session": session},
            });
            crate::protocol::execute_protocol_text(Arc::clone(&state), &body.to_string())["result"]
                .clone()
        };

        let requested = call(
            "request_tool",
            json!({"requirement": "每天早上告訴我新竹的天氣"}),
            &mine.id,
        );
        assert_eq!(requested["ok"], true, "{requested}");
        let job_id = requested["jobId"].as_str().expect("jobId");
        assert!(job_id.starts_with("f2-"), "{job_id}");
        let stored = store::load_job(&dir, job_id).expect("job.json");
        assert_eq!(
            stored.requester_agent_id.as_deref(),
            Some("discord_user_100")
        );
        assert_eq!(
            stored.requester_session_id.as_deref(),
            Some(mine.id.as_str())
        );

        let missing = call(
            "adopt_tool",
            json!({"toolName": "city_weather", "params": {}, "intervalSeconds": 3600}),
            &mine.id,
        );
        assert_eq!(missing["ok"], false, "必填參數缺值要拒絕：{missing}");

        let adopted = call(
            "adopt_tool",
            json!({"toolName": "city_weather", "params": {"city": "Hsinchu"}, "cron": "0 7 * * *"}),
            &mine.id,
        );
        assert_eq!(adopted["ok"], true, "{adopted}");
        assert_eq!(adopted["params"], json!({"city": "Hsinchu", "days": 3}));
        let schedule_id = adopted["scheduleId"].as_str().expect("scheduleId");
        let schedule = state.registry.find_schedule(schedule_id).expect("schedule");
        assert_eq!(schedule.butler_id, "discord_user_100");

        let foreign = call(
            "set_tool_params",
            json!({"scheduleId": schedule_id, "params": {"city": "Hsinchu"}}),
            &other.id,
        );
        assert_eq!(foreign["ok"], false, "別人的排程改不到：{foreign}");
        let forged = call(
            "set_tool_params",
            json!({
                "scheduleId": schedule_id,
                "params": {"city": "Hsinchu"},
                "butlerId": "discord_user_100",
                "_caller_session": mine.id,
            }),
            &other.id,
        );
        assert_eq!(forged["ok"], false, "自帶身分欄位冒充不了：{forged}");

        let changed = call(
            "set_tool_params",
            json!({"scheduleId": schedule_id, "params": {"city": "Hsinchu", "days": 5}}),
            &mine.id,
        );
        assert_eq!(changed["ok"], true, "{changed}");
        assert_eq!(changed["params"], json!({"city": "Hsinchu", "days": 5}));
        let (script_dir, _file, _state_dir) = crate::schedule_script::paths(&dir, schedule_id);
        let on_disk: Value = serde_json::from_str(
            &fs::read_to_string(script_dir.join("params.json")).expect("params.json"),
        )
        .expect("json");
        assert_eq!(on_disk, json!({"city": "Hsinchu", "days": 5}));

        let _ = fs::remove_dir_all(&dir);
    }

    /// 建立兩位 Discord 使用者的 User 路由：100 有 #main 與 #花園規劃，999 有 #other。
    /// 回 (state, 100 的 session, 999 的 session)。
    fn state_with_user_channels(dir: &std::path::Path) -> (Arc<AppState>, String, String) {
        fs::create_dir_all(dir).unwrap();
        let state = Arc::new(fresh_state(dir));
        for (channel, user, name) in [
            ("chan_100_main", "100", "main"),
            ("chan_100_land", "100", "花園規劃"),
            ("chan_999", "999", "other"),
        ] {
            state.registry.upsert_discord_route(UpsertDiscordRoute {
                channel_id: String::from(channel),
                kind: DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from(user)),
                channel_name: Some(String::from(name)),
            });
        }
        assert!(state.registry.touch_discord_route_seen("chan_100_main"));
        let mine = state
            .registry
            .ensure_user_session("100", "member", Provider::Claude)
            .id;
        let other = state
            .registry
            .ensure_user_session("999", "other", Provider::Claude)
            .id;
        (state, mine, other)
    }

    fn mcp_call(state: &Arc<AppState>, tool: &str, args: Value, session: &str) -> Value {
        let body = json!({
            "kind": "mcp.call",
            "payload": {"tool": tool, "args": args, "session": session},
        });
        crate::protocol::execute_protocol_text(Arc::clone(state), &body.to_string())["result"]
            .clone()
    }

    fn schedule_count(state: &AppState) -> usize {
        serde_json::from_str::<Vec<Value>>(&state.registry.list_schedules_json_filtered(true, None))
            .map(|items| items.len())
            .unwrap_or_default()
    }

    #[test]
    fn requested_delivery_follows_the_recorded_channel_binding() {
        let dir = temp_data_dir("requested-delivery");
        let (state, mine, _other) = state_with_user_channels(&dir);
        let chat = |result: Result<Option<DeliverTarget>, String>| {
            result.expect("ok").map(|target| target.chat_id)
        };

        assert_eq!(
            resolve_requested_delivery(&state, Some(&mine), None).expect("ok"),
            resolve_caller_delivery_target(&state, &mine)
        );
        assert_eq!(
            chat(resolve_requested_delivery(&state, Some(&mine), None)).as_deref(),
            Some("chan_100_main")
        );
        assert_eq!(resolve_requested_delivery(&state, None, None), Ok(None));

        let own = resolve_requested_delivery(&state, Some(&mine), Some("chan_100_land"))
            .expect("ok")
            .expect("target");
        assert_eq!(own.platform, "discord");
        assert_eq!(own.chat_id, "chan_100_land");
        assert_eq!(
            chat(resolve_requested_delivery(
                &state,
                Some(&mine),
                Some("#花園規劃")
            ))
            .as_deref(),
            Some("chan_100_land")
        );
        assert!(state.registry.touch_discord_route_seen("chan_100_land"));
        assert_eq!(resolve_caller_delivery_target(&state, &mine), Some(own));

        let foreign = resolve_requested_delivery(&state, Some(&mine), Some("chan_999"));
        assert!(
            foreign
                .as_ref()
                .is_err_and(|err| err.contains("別的使用者")),
            "{foreign:?}"
        );
        let foreign_name = resolve_requested_delivery(&state, Some(&mine), Some("other"));
        assert!(
            foreign_name
                .as_ref()
                .is_err_and(|err| err.contains("不是你登記")),
            "{foreign_name:?}"
        );
        let ghost = resolve_requested_delivery(&state, Some(&mine), Some("chan_ghost"));
        assert!(
            ghost.as_ref().is_err_and(|err| err.contains("不是你登記")),
            "{ghost:?}"
        );
        assert!(
            resolve_requested_delivery(&state, Some("no-such-session"), Some("chan_100_land"))
                .is_err()
        );

        assert_eq!(
            chat(resolve_requested_delivery(&state, None, Some("chan_999"))).as_deref(),
            Some("chan_999")
        );
        assert_eq!(
            chat(resolve_requested_delivery(&state, None, Some("other"))).as_deref(),
            Some("chan_999")
        );
        assert_eq!(
            chat(resolve_requested_delivery(
                &state,
                None,
                Some("1700000000000000003")
            ))
            .as_deref(),
            Some("1700000000000000003")
        );
        assert!(resolve_requested_delivery(&state, None, Some("no-such-name")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_schedule_dispatches_through_mcp_call_and_moves_to_own_channel_only() {
        let tool = default_tool("update_schedule");
        assert_eq!(tool["protocol"]["kind"], "schedule.update");
        assert_eq!(tool["inputSchema"]["required"], json!(["scheduleId"]));
        let map = &tool["protocol"]["payloadMap"];
        assert!(map["id"].is_null(), "id 是保留鍵，排程 id 走 scheduleId");
        assert_eq!(map["scheduleId"], "$.args.scheduleId");
        assert_eq!(map["_caller_session"], "$.args._caller_session");
        for field in [
            "channel",
            "cron",
            "intervalSeconds",
            "timeoutSeconds",
            "params",
            "title",
            "status",
        ] {
            assert_eq!(map[field], format!("$.args.{field}"), "{field}");
            assert!(
                tool["inputSchema"]["properties"][field].is_object(),
                "{field}"
            );
        }
        assert!(ALLOWED_PROTOCOL_KINDS.contains(&("schedule.update", None)));
        let text = tool["description"].as_str().unwrap_or_default();
        assert!(text.contains("replaceScheduleId"), "{text}");

        let dir = temp_data_dir("update-schedule-e2e");
        let (state, mine, other) = state_with_user_channels(&dir);
        let created = mcp_call(
            &state,
            "create_schedule",
            json!({"title": "早報", "instruction": "整理早報", "intervalSeconds": 600}),
            &mine,
        );
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(
            created["schedule"]["deliver"]["chatId"], "chan_100_main",
            "未帶 channel 時送到目前所在的頻道"
        );
        let id = created["schedule"]["id"].as_str().expect("id").to_string();

        let moved = mcp_call(
            &state,
            "update_schedule",
            json!({"scheduleId": id, "channel": "花園規劃"}),
            &mine,
        );
        assert_eq!(moved["ok"], true, "{moved}");
        assert_eq!(moved["changed"], json!(["channel"]));
        let schedule = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(schedule.butler_id, "discord_user_100");
        assert_eq!(schedule.title, "早報");
        assert_eq!(schedule.interval_seconds, Some(600));
        assert!(state.registry.touch_discord_route_seen("chan_100_land"));
        assert_eq!(
            schedule.deliver,
            resolve_caller_delivery_target(&state, &mine)
        );

        for channel in ["chan_999", "other", "chan_ghost"] {
            let rejected = mcp_call(
                &state,
                "update_schedule",
                json!({"scheduleId": id, "channel": channel}),
                &mine,
            );
            assert_eq!(rejected["ok"], false, "{channel}: {rejected}");
        }
        let foreign = mcp_call(
            &state,
            "update_schedule",
            json!({"scheduleId": id, "title": "搶走"}),
            &other,
        );
        assert_eq!(foreign["ok"], false, "{foreign}");
        let forged = mcp_call(
            &state,
            "update_schedule",
            json!({"scheduleId": id, "title": "搶走", "_caller_session": mine}),
            &other,
        );
        assert_eq!(
            forged["ok"], false,
            "自帶 _caller_session 冒充不了：{forged}"
        );
        let unchanged = state.registry.find_schedule(&id).expect("schedule");
        assert_eq!(unchanged.title, "早報");
        assert_eq!(
            unchanged.deliver.map(|d| d.chat_id).as_deref(),
            Some("chan_100_land")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_tools_honor_channel_and_keep_default_delivery() {
        let dir = temp_data_dir("create-channel-e2e");
        let (state, mine, _other) = state_with_user_channels(&dir);
        for tool in ["create_schedule", "create_script_schedule"] {
            let schema = default_tool(tool);
            assert_eq!(
                schema["protocol"]["payloadMap"]["channel"], "$.args.channel",
                "{tool}"
            );
            assert_eq!(
                schema["protocol"]["payloadMap"]["_channel_session"], "$.args._caller_session",
                "{tool}"
            );
            let base = json!({
                "title": "提醒", "instruction": "提醒我", "scriptBody": "console.log('NO_CHANGE')",
                "intervalSeconds": 600,
            });
            let before = schedule_count(&state);
            let mut foreign = base.clone();
            foreign["channel"] = json!("chan_999");
            let rejected = mcp_call(&state, tool, foreign, &mine);
            assert_eq!(rejected["ok"], false, "{tool}: {rejected}");
            assert_eq!(schedule_count(&state), before, "{tool}: 被拒時不建排程");

            let mut own = base.clone();
            own["channel"] = json!("花園規劃");
            let created = mcp_call(&state, tool, own, &mine);
            assert_eq!(created["ok"], true, "{tool}: {created}");
            assert_eq!(
                created["schedule"]["deliver"]["chatId"], "chan_100_land",
                "{tool}"
            );

            let default = mcp_call(&state, tool, base, &mine);
            assert_eq!(default["ok"], true, "{tool}: {default}");
            assert_eq!(
                default["schedule"]["deliver"]["chatId"], "chan_100_main",
                "{tool}"
            );
            assert_eq!(
                default["schedule"]["butlerId"], "discord_user_100",
                "{tool}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn adopt_tool_honors_channel_including_replace() {
        use crate::factory::model::JobStatus;
        use crate::factory::{store, testkit};

        let adopt = default_tool("adopt_tool");
        assert_eq!(adopt["protocol"]["payloadMap"]["channel"], "$.args.channel");
        assert_eq!(
            adopt["protocol"]["payloadMap"]["deliver"],
            "$.callerDeliver"
        );

        let dir = temp_data_dir("adopt-channel-e2e");
        let (state, mine, _other) = state_with_user_channels(&dir);
        let job = testkit::job_with_card("f2-0-0", JobStatus::Verifying, "city_weather");
        let run_js = crate::factory::harness::compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(&dir, &job.id), &run_js).expect("run.js");
        crate::factory::catalog::publish(&dir, &job, 1).expect("publish");
        let deliver_of = |id: &str| {
            state
                .registry
                .find_schedule(id)
                .and_then(|schedule| schedule.deliver)
                .map(|deliver| deliver.chat_id)
        };
        let base = json!({"toolName": "city_weather", "params": {"city": "Hsinchu"}, "intervalSeconds": 3600});

        let before = schedule_count(&state);
        let mut foreign = base.clone();
        foreign["channel"] = json!("chan_999");
        let rejected = mcp_call(&state, "adopt_tool", foreign, &mine);
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(schedule_count(&state), before, "被拒時不建排程");

        let default = mcp_call(&state, "adopt_tool", base.clone(), &mine);
        assert_eq!(default["ok"], true, "{default}");
        let default_id = default["scheduleId"].as_str().expect("id").to_string();
        assert_eq!(deliver_of(&default_id).as_deref(), Some("chan_100_main"));

        let mut own = base.clone();
        own["channel"] = json!("花園規劃");
        let chosen = mcp_call(&state, "adopt_tool", own, &mine);
        assert_eq!(chosen["ok"], true, "{chosen}");
        let chosen_id = chosen["scheduleId"].as_str().expect("id").to_string();
        assert_eq!(deliver_of(&chosen_id).as_deref(), Some("chan_100_land"));

        let mut inherit = base.clone();
        inherit["replaceScheduleId"] = json!(chosen_id);
        let inherited = mcp_call(&state, "adopt_tool", inherit, &mine);
        assert_eq!(inherited["ok"], true, "{inherited}");
        let inherited_id = inherited["scheduleId"].as_str().expect("id").to_string();
        assert_eq!(deliver_of(&inherited_id).as_deref(), Some("chan_100_land"));

        let mut moved = base.clone();
        moved["replaceScheduleId"] = json!(inherited_id);
        moved["channel"] = json!("main");
        let replaced = mcp_call(&state, "adopt_tool", moved, &mine);
        assert_eq!(replaced["ok"], true, "{replaced}");
        let replaced_id = replaced["scheduleId"].as_str().expect("id").to_string();
        assert_eq!(deliver_of(&replaced_id).as_deref(), Some("chan_100_main"));

        let mut foreign_replace = base;
        foreign_replace["replaceScheduleId"] = json!(replaced_id);
        foreign_replace["channel"] = json!("chan_999");
        let before = schedule_count(&state);
        let rejected = mcp_call(&state, "adopt_tool", foreign_replace, &mine);
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(schedule_count(&state), before);
        assert_eq!(
            state.registry.find_schedule(&replaced_id).map(|s| s.status),
            Some(crate::model::ScheduleStatus::Active),
            "被拒時舊排程維持原狀"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// 送出只帶平台身分、沒有 session 的 mcp.call，回傳 result。
    fn mcp_call_identity_only(
        state: &Arc<AppState>,
        tool: &str,
        args: Value,
        identity: &str,
    ) -> Value {
        let body = json!({
            "kind": "mcp.call",
            "payload": {"tool": tool, "args": args, "identity": identity},
        });
        crate::protocol::execute_protocol_text(Arc::clone(state), &body.to_string())["result"]
            .clone()
    }

    fn schedule_status(state: &AppState, id: &str) -> Option<crate::model::ScheduleStatus> {
        state
            .registry
            .find_schedule(id)
            .map(|schedule| schedule.status)
    }

    #[test]
    fn cancel_schedule_through_mcp_call_only_archives_the_callers_own_schedule() {
        let dir = temp_data_dir("cancel-scoped");
        let (state, mine, other) = state_with_user_channels(&dir);
        let args = json!({"title": "t", "instruction": "x", "intervalSeconds": 600});
        let my_id = mcp_call(&state, "create_schedule", args.clone(), &mine)["schedule"]["id"]
            .as_str()
            .expect("my schedule")
            .to_string();
        let other_id = mcp_call(&state, "create_schedule", args, &other)["schedule"]["id"]
            .as_str()
            .expect("other schedule")
            .to_string();

        let denied = mcp_call(
            &state,
            "cancel_schedule",
            json!({"scheduleId": other_id}),
            &mine,
        );
        assert_eq!(denied["ok"], false, "{denied}");
        assert_eq!(
            schedule_status(&state, &other_id),
            Some(crate::model::ScheduleStatus::Active)
        );

        let own = mcp_call(
            &state,
            "cancel_schedule",
            json!({"scheduleId": my_id}),
            &mine,
        );
        assert_eq!(own["ok"], true, "{own}");
        assert_eq!(
            schedule_status(&state, &my_id),
            Some(crate::model::ScheduleStatus::Archived)
        );

        let body = json!({
            "kind": "mcp.call",
            "payload": {"tool": "cancel_schedule", "args": {"scheduleId": other_id}},
        });
        let owner = crate::protocol::execute_protocol_text(Arc::clone(&state), &body.to_string());
        assert_eq!(owner["result"]["ok"], true, "{owner}");
        assert_eq!(
            schedule_status(&state, &other_id),
            Some(crate::model::ScheduleStatus::Archived)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_schedules_is_scoped_to_the_platform_caller_whatever_butler_id_says() {
        let dir = temp_data_dir("list-scoped");
        let (state, mine, other) = state_with_user_channels(&dir);
        let args = json!({"title": "t", "instruction": "x", "intervalSeconds": 600});
        mcp_call(&state, "create_schedule", args.clone(), &mine);
        mcp_call(&state, "create_schedule", args, &other);
        assert_eq!(schedule_count(&state), 2);

        for butler_arg in [json!(""), json!("discord_user_999"), json!(null)] {
            let listed = mcp_call(
                &state,
                "list_schedules",
                json!({"butlerId": butler_arg, "includeArchived": true}),
                &mine,
            );
            let owners: Vec<&str> = listed["data"]
                .as_array()
                .expect("data array")
                .iter()
                .map(|item| item["butlerId"].as_str().unwrap_or_default())
                .collect();
            assert_eq!(owners, vec!["discord_user_100"], "butlerId={butler_arg}");
        }

        let unresolved = mcp_call_identity_only(
            &state,
            "list_schedules",
            json!({"butlerId": ""}),
            "discord:100",
        );
        assert_eq!(unresolved["ok"], false, "{unresolved}");
        assert!(unresolved["data"].is_null(), "{unresolved}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_schedule_rejects_unresolved_platform_caller_and_unknown_session() {
        let dir = temp_data_dir("create-unresolved");
        let (state, _mine, _other) = state_with_user_channels(&dir);
        let args = json!({"title": "t", "instruction": "x", "intervalSeconds": 600});

        for tool in ["create_schedule", "create_script_schedule"] {
            let mut tool_args = args.clone();
            tool_args["scriptBody"] = json!("console.log('NO_CHANGE')");
            let identity_only =
                mcp_call_identity_only(&state, tool, tool_args.clone(), "discord:100");
            assert_eq!(identity_only["ok"], false, "{tool}: {identity_only}");
            let unknown = mcp_call(&state, tool, tool_args, "sess_does_not_exist");
            assert_eq!(unknown["ok"], false, "{tool}: {unknown}");
        }
        assert_eq!(schedule_count(&state), 0, "被拒時不建排程");

        let owner_session = state
            .registry
            .create_session(crate::registry::CreateSession {
                name: String::from("owner-made"),
                provider: Provider::Claude,
                kind: crate::model::SessionKind::Butler,
                cwd: String::from("."),
                subsystem: None,
            })
            .id;
        let created = mcp_call(&state, "create_schedule", args, &owner_session);
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(created["schedule"]["butlerId"], "butler_default");
        let _ = fs::remove_dir_all(&dir);
    }

    fn default_manifest_tools() -> Vec<ManifestTool> {
        serde_json::from_str::<ManifestFile>(DEFAULT_MANIFEST_JSON)
            .expect("default manifest parses")
            .tools
    }

    /// 預設 manifest 每支工具的身分／目標鍵都綁在系統表達式（或有綁定檢查的鍵），
    /// 依 id 作用在既有資源上的工具都帶 `_caller_session`。
    #[test]
    fn default_manifest_binds_every_identity_and_target_key() {
        let tools = default_manifest_tools();
        assert!(!tools.is_empty());
        let violations: Vec<String> = tools.iter().flat_map(binding_violations).collect();
        assert!(violations.is_empty(), "{}", violations.join("\n"));
        assert_eq!(load_manifest(None).len(), tools.len());
    }

    #[test]
    fn binding_audit_names_the_tool_and_key_it_rejects() {
        let tool = |name: &str, kind: &str, payload_map: Value| -> ManifestTool {
            serde_json::from_value(json!({
                "name": name,
                "protocol": {"kind": kind, "payloadMap": payload_map},
            }))
            .expect("tool")
        };
        let args_or = binding_violations(&tool(
            "leaky_list",
            "query",
            json!({"butlerId": {"argsOr": {"field": "butlerId", "fallback": "$.callerButlerId"}}}),
        ));
        assert!(
            args_or
                .iter()
                .any(|v| v.contains("leaky_list") && v.contains("butlerId")),
            "{args_or:?}"
        );
        let model_target = binding_violations(&tool(
            "leaky_deliver",
            "schedule.create",
            json!({"deliver": "$.args.deliver", "userId": "$.args.userId"}),
        ));
        assert!(model_target.iter().any(|v| v.contains("「deliver」")));
        assert!(model_target.iter().any(|v| v.contains("「userId」")));
        let unscoped = binding_violations(&tool(
            "unscoped_cancel",
            "schedule.status",
            json!({"id": "$.args.scheduleId", "status": "archived"}),
        ));
        assert!(
            unscoped
                .iter()
                .any(|v| v.contains("unscoped_cancel") && v.contains("_caller_session")),
            "{unscoped:?}"
        );
        let forged_session = binding_violations(&tool(
            "forged_session",
            "schedule.status",
            json!({"id": "$.args.scheduleId", "_caller_session": "$.args.sessionId"}),
        ));
        assert!(!forged_session.is_empty());
        assert!(
            binding_violations(&tool(
                "channel_ok",
                "schedule.create",
                json!({"channel": "$.args.channel", "butlerId": "$.callerButlerId"}),
            ))
            .is_empty()
        );
    }

    #[test]
    fn load_manifest_drops_entries_that_fail_the_binding_audit() {
        let dir = temp_data_dir("binding-audit-load");
        fs::create_dir_all(&dir).unwrap();
        let content = json!({
            "tools": [
                {
                    "name": "site_list_schedules",
                    "protocol": {"kind": "query", "resource": "schedules", "payloadMap": {
                        "butlerId": {"argsOr": {"field": "butlerId", "fallback": "$.callerButlerId"}}
                    }},
                },
                {
                    "name": "site_cancel_schedule",
                    "protocol": {"kind": "schedule.status", "payloadMap": {
                        "id": "$.args.scheduleId",
                        "status": "archived",
                        "_caller_session": "$.args._caller_session"
                    }},
                }
            ]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        let names: Vec<String> = load_site_manifest(Some(&dir))
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        assert_eq!(names, vec![String::from("site_cancel_schedule")]);
        let _ = fs::remove_dir_all(&dir);
    }

    /// handler 吃未經檢查 deliver 的 kind 不在白名單，條目載入時丟棄。
    #[test]
    fn load_manifest_drops_unused_kinds_with_unchecked_deliver() {
        let dir = temp_data_dir("unused-kinds");
        fs::create_dir_all(&dir).unwrap();
        let entry = |name: &str, kind: &str| {
            json!({
                "name": name,
                "protocol": {"kind": kind, "payloadMap": {"_caller_session": "$.args._caller_session"}},
            })
        };
        let content = json!({
            "tools": [
                entry("set_deliver", "schedule.deliver"),
                entry("old_request", "factory.request"),
                entry("old_adopt", "factory.adopt"),
            ]
        });
        fs::write(manifest_path(&dir), content.to_string()).unwrap();
        assert!(load_site_manifest(Some(&dir)).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_allowed_kind_declares_how_it_touches_resources() {
        for (kind, _) in ALLOWED_PROTOCOL_KINDS {
            let on_existing = KINDS_ON_EXISTING_RESOURCE.contains(kind);
            let create_or_read = KINDS_CREATE_OR_READ.contains(kind);
            assert!(
                on_existing ^ create_or_read,
                "白名單 kind「{kind}」要列在 KINDS_ON_EXISTING_RESOURCE 或 KINDS_CREATE_OR_READ 其中一張"
            );
        }
    }

    fn args_or_on_identity_keys(raw: &str) -> Vec<String> {
        let file: ManifestFile = serde_json::from_str(raw).expect("manifest parses");
        file.tools
            .iter()
            .flat_map(|tool| {
                tool.protocol
                    .payload_map
                    .iter()
                    .filter(|(key, expr)| {
                        IDENTITY_TARGET_KEYS.contains(&key.as_str()) && expr.get("argsOr").is_some()
                    })
                    .map(|(key, _)| format!("{}.{key}", tool.name))
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// 預設 manifest 的身分／目標鍵沒有 `argsOr`。
    #[test]
    fn default_manifest_has_no_args_or_on_identity_keys() {
        let found = args_or_on_identity_keys(DEFAULT_MANIFEST_JSON);
        assert!(found.is_empty(), "{found:?}");
    }

    /// 執行資料夾（`CLITALK_RUNTIME_DIR`）的 `.clitalk-rust/mcp_manifest.json` 沒有 `argsOr`、
    /// 且全部通過綁定稽核；以 `--ignored` 手動執行。
    #[test]
    #[ignore = "讀本機執行資料夾的 runtime 資料；手動執行"]
    fn live_manifest_has_no_args_or_and_passes_binding_audit() {
        let runtime_dir = std::env::var("CLITALK_RUNTIME_DIR")
            .unwrap_or_else(|_| String::from(r"E:\AgentRuntime"));
        let path = Path::new(&runtime_dir)
            .join(".clitalk-rust")
            .join(MANIFEST_FILENAME);
        let raw = fs::read_to_string(&path).expect("live manifest");
        let found = args_or_on_identity_keys(&raw);
        assert!(found.is_empty(), "{found:?}");
        let file: ManifestFile = serde_json::from_str(&raw).expect("live manifest parses");
        let violations: Vec<String> = file.tools.iter().flat_map(binding_violations).collect();
        assert!(violations.is_empty(), "{}", violations.join("\n"));
    }
}

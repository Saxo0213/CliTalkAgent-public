use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::memory_store::{MemoryFeedbackInput, SaveMemoryInput, SearchMemoryInput};
use crate::state::AppState;

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpCall {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    pub description: String,
}

/// 硬編工具對外宣告的 `inputSchema`：只替「有非字串參數」的工具回傳真 schema，其餘回寬鬆物件殼。
pub fn input_schema_for(tool: &str) -> Value {
    fn object(required: &[&str], properties: Value) -> Value {
        json!({
            "type": "object",
            "additionalProperties": true,
            "required": required,
            "properties": properties,
        })
    }
    fn limit(max: u32) -> Value {
        json!({"type": "integer", "minimum": 1, "maximum": max})
    }
    match tool {
        "search_memory" | "semantic_memory" | "recall_memory" => object(
            &["query"],
            json!({
                "query": {"type": "string", "description": "要查的關鍵詞或語意描述"},
                "limit": limit(50),
                "scope": {"type": "string"},
                "tags": {"type": "array", "items": {"type": "string"}},
            }),
        ),
        "rate_memory" => object(
            &["id", "helpful"],
            json!({
                "id": {
                    "type": "string",
                    "description": "記憶條目 id（search_memory／semantic_memory 回傳的 entry.id）",
                },
                "helpful": {
                    "type": "boolean",
                    "description": "true＝這條記憶有用（升信任）；false＝沒用或錯誤（降信任）",
                },
            }),
        ),
        "locate_term" => object(
            &["term"],
            json!({
                "term": {"type": "string"},
                "context": {"type": "string"},
                "limit": limit(50),
            }),
        ),
        "search_skills" => object(
            &["query"],
            json!({"query": {"type": "string"}, "limit": limit(50)}),
        ),
        "curate_skills" => object(
            &[],
            json!({"maxIdleDays": {"type": "integer", "minimum": 1}}),
        ),
        "create_discord_channel" => object(
            &["name"],
            json!({"name": {"type": "string", "description": "新頻道的名稱，例如「登山社」"}}),
        ),
        "watch_discord_channel" => object(
            &["channelId"],
            json!({
                "channelId": {"type": "string", "description": "Discord 頻道 id（純數字字串）"},
                "name": {"type": "string", "description": "頻道顯示名稱，用於入站訊息的頻道標記"},
            }),
        ),
        "unwatch_discord_channel" => object(
            &["channelId"],
            json!({"channelId": {"type": "string", "description": "要停止監控的 Discord 頻道 id"}}),
        ),
        "rename_discord_channel" => object(
            &["channelId", "name"],
            json!({
                "channelId": {"type": "string", "description": "要改名的 Discord 頻道 id"},
                "name": {"type": "string", "description": "新的頻道名稱，例如「露營計畫」"},
            }),
        ),
        "delete_discord_channel" => object(
            &["channelId"],
            json!({
                "channelId": {"type": "string", "description": "要刪除的 Discord 頻道 id"},
                "confirmToken": {
                    "type": "string",
                    "description": "第一次呼叫會回傳 confirmToken；向使用者確認過、他回覆同意之後，帶著它再呼叫一次才會真的刪除",
                },
            }),
        ),
        "discord_recent_events" => object(&[], json!({"limit": limit(200)})),
        "ask_permission" => object(
            &[],
            json!({"timeoutSeconds": {"type": "integer", "minimum": 1}}),
        ),
        _ => json!({"type": "object", "additionalProperties": true, "properties": {}}),
    }
}

pub fn list_mcp_tools() -> Vec<McpTool> {
    vec![
        McpTool {
            name: String::from("list_sessions"),
            description: String::from("List CliTalkAgent sessions"),
        },
        McpTool {
            name: String::from("archive_session"),
            description: String::from(
                "Archive a CliTalkAgent session by sessionId. Returns the archived session.",
            ),
        },
        McpTool {
            name: String::from("checkpoint_session"),
            description: String::from(
                "宣告你目前這個任務段落已經完成、沒有待續事項。系統**不會立刻**重置對話——只會掛上旗標，\
                 在你下次閒置時（既有的 idle reaper 判斷）才真正翻頁：把這段對話精華蒸餾進記憶、\
                 切斷 resume 鏈，下次發話時以乾淨狀態接續（脈絡靠記憶注入救回）。\
                 這是主動版的 Auto-Slim：省下段落之間不必要的脈絡疊加，而不是等到肥了才被動瘦身。\
                 系統會自動帶入你自己這個常駐 session。Args：`sessionId`（選填，只供 owner 指定 session）。\
                 若因為 session 太年輕（回合數不足）或冷卻中而被拒絕，回應會清楚說明是哪一個護欄擋下、\
                 為什麼，你可以據此判斷該不該晚點再試。",
            ),
        },
        McpTool {
            name: String::from("list_tasks"),
            description: String::from("List CliTalkAgent tasks"),
        },
        McpTool {
            name: String::from("set_task_status"),
            description: String::from(
                "Set a CliTalkAgent task lifecycle status: pending, waiting, blocked, review, failed, done, or archived.",
            ),
        },
        McpTool {
            name: String::from("system_status"),
            description: String::from(
                "Read a system-generated CliTalkAgent status overview without asking an LLM.",
            ),
        },
        McpTool {
            name: String::from("permission_policy"),
            description: String::from("Read current permission policy"),
        },
        McpTool {
            name: String::from("ask_permission"),
            description: String::from(
                "Return a structured permission request for UI/manual handling",
            ),
        },
        McpTool {
            name: String::from("save_memory"),
            description: format!(
                "Save a durable CliTalkAgent memory entry. In the `tags` param, attach 2-4 short \
                 bilingual keyword tags (the user's language + English, e.g. [\"看牙醫\",\"dentist\",\"預約\"]) \
                 so the memory is recallable across languages.\n存入前逐條檢查記憶書寫守則：\n{}",
                crate::memory_guidance::MEMORY_GUIDANCE
            ),
        },
        McpTool {
            name: String::from("search_memory"),
            description: String::from("Search durable CliTalkAgent memory entries"),
        },
        McpTool {
            name: String::from("recall_memory"),
            description: String::from(
                "Legacy-compatible semantic recall for durable CliTalkAgent memory entries",
            ),
        },
        McpTool {
            name: String::from("locate_term"),
            description: String::from(
                "Legacy-compatible concept locator backed by semantic memory search",
            ),
        },
        McpTool {
            name: String::from("semantic_memory"),
            description: String::from(
                "Search durable CliTalkAgent memory entries with semantic ranking",
            ),
        },
        McpTool {
            name: String::from("rate_memory"),
            description: String::from(
                "Give feedback on a memory entry by id (helpful=true raises trust, false lowers it) so good memories rank higher and bad ones sink",
            ),
        },
        McpTool {
            name: String::from("manage_skill"),
            description: String::from(
                "Create/update/remove/list/pin/unpin/archive/restore procedural skills so the agent can learn and improve over time. Args: `action`, `name`, optional `description`, `content`, `kind`. pin exempts a skill from auto-curation and blocks remove/archive until unpinned; archive disables it reversibly (full content backed up to skill-backups/ first); restore brings it back. Capture non-obvious tricks and user corrections as skills. Scope is decided by the backend from your session, never by you: a family member's assistant writes into its OWN personal skill space (only that agent loads it); the owner writes household-wide shared skills. You can only touch what you own.",
            ),
        },
        McpTool {
            name: String::from("search_skills"),
            description: String::from(
                "Search existing skills BEFORE building a procedure from scratch — someone may already have written it down. Args: `query` (required), optional `limit` (default 5, max 20). Returns name / description / a matching snippet for shared household skills plus your own personal ones; other agents' personal skills are never returned. Read-only, no LLM cost.",
            ),
        },
        McpTool {
            name: String::from("curate_skills"),
            description: String::from(
                "Curator (usage-driven lifecycle ladder): report skills long unused — Active→Stale (mark only), Stale→Archived (backup first, reversible; never deletes). Only touches agent-created, unpinned skills; seed/user skills are never auto-touched. Args: optional `maxIdleDays` (stale threshold, default from config), `apply` (default false = dry run).",
            ),
        },
        McpTool {
            name: String::from("file_tree"),
            description: String::from("List files in a local directory"),
        },
        McpTool {
            name: String::from("file_read"),
            description: String::from("Read a local text file"),
        },
        McpTool {
            name: String::from("file_write"),
            description: String::from("Write a local text file"),
        },
        McpTool {
            name: String::from("complete_task"),
            description: String::from(
                "Complete and archive a CliTalkAgent task with an optional summary",
            ),
        },
        McpTool {
            name: String::from("schedule_backend_rebuild_restart"),
            description: String::from(
                "Schedule a CliTalkAgent backend restart handoff: notify butlers, wait for active sessions, write the restart marker, then run the versioned restart script. This restarts the LATEST ALREADY-BUILT binary and does NOT compile — build first (cargo build, or a rebuild script) to pick up source changes. Optional delaySeconds/graceSeconds/reason.",
            ),
        },
        McpTool {
            name: String::from("discord_health"),
            description: String::from(
                "Snapshot of Discord gateway state: connection, bot identity, recent error, recent event count.",
            ),
        },
        McpTool {
            name: String::from("discord_recent_events"),
            description: String::from(
                "Tail of recent Discord events (default limit 50, max 200); optional channelId filter.",
            ),
        },
        McpTool {
            name: String::from("send_discord_message"),
            description: String::from(
                "Post a message to a specific Discord channel. Requires `channelId` (the target channel's Discord id) and non-empty `content` (<=2000 chars). Optional `attachments`: an array of local file paths to upload alongside the message (images/files). Never broadcasts — one call, one channel.",
            ),
        },
        McpTool {
            name: String::from("list_discord_pairings"),
            description: String::from(
                "List Discord and Telegram DM pairing requests pending owner approval, plus already-approved DM users. Optional `platform`: \"discord\" or \"telegram\" to list only that platform (default: both). Every pending/approved entry has a `platform` field (\"discord\" | \"telegram\") — pass that exact value as `platform` to approve_discord_pairing / revoke_discord_pairing.",
            ),
        },
        McpTool {
            name: String::from("approve_discord_pairing"),
            description: String::from(
                "Approve a Discord/Telegram DM pairing code (8 chars) so that user may DM the butler privately. Requires `code`. Optional `platform`: \"discord\" (default) or \"telegram\" — MUST match the platform the code was issued on (codes live in separate stores).",
            ),
        },
        McpTool {
            name: String::from("revoke_discord_pairing"),
            description: String::from(
                "Revoke a user's DM access. Requires `userId`. Optional `platform`: \"discord\" (default) or \"telegram\".",
            ),
        },
        McpTool {
            name: String::from("create_discord_channel"),
            description: String::from(
                "在使用者的專屬分類底下開一個新的 Discord 頻道，並**直接納入監控**（開完就能用，不必再另外呼叫 watch）。\
                 需要 `name`（頻道名稱，例如「登山社」「花園規劃」）。\
                 用途是把不同主題分到不同頻道，讓每個頻道有自己的討論串；名稱會依 Discord 規則正規化。\
                 同名頻道已存在時不會重複建立，會直接沿用既有那個。\
                 平台使用者只能開在自己的分類底下——參數指定別人一律被系統覆寫。",
            ),
        },
        McpTool {
            name: String::from("watch_discord_channel"),
            description: String::from(
                "開始監控一個 Discord 頻道：之後該頻道的訊息會進到你這裡（否則系統會直接忽略，因為沒有路由）。\
                 需要 `channelId`（使用者可在 Discord 對頻道按右鍵複製 ID）。建議一併給 `name`（頻道顯示名稱），\
                 之後每則入站訊息會標上它，你才分得出訊息來自哪個頻道。\
                 平台使用者只能把頻道綁到自己身上，參數塞別人的 id 會被系統覆寫；\
                 尚未登記的頻道由 owner 綁定，使用者要新頻道時用 create_discord_channel 開在自己的分類裡。\
                 注意：納入監控後，系統會在 30 秒內把該頻道移進這位使用者的專屬分類、並限制只有他看得到——\
                 所以這只適用於「使用者專屬頻道」，不要用在多人共用的頻道上。",
            ),
        },
        McpTool {
            name: String::from("unwatch_discord_channel"),
            description: String::from(
                "停止監控一個 Discord 頻道：需要 `channelId`。只移除路由，**絕不刪除頻道本身**，\
                 訊息紀錄也都留著；之後那個頻道的訊息不再進到你這裡。\
                 平台使用者只能移除綁在自己身上的路由，碰不到管家或別人的路由。",
            ),
        },
        McpTool {
            name: String::from("rename_discord_channel"),
            description: String::from(
                "改一個被監控頻道的名稱：需要 `channelId` 和新的 `name`。\
                 名稱會依 Discord 規則正規化（空白轉成 `-`、轉小寫），系統會同步更新路由上的顯示名稱。\
                 使用者說「把這個頻道改叫 XXX」就用它。平台使用者只能改綁在自己身上的頻道。\
                 使用者的入口頻道（系統接住使用者訊息的頻道）維持原名。",
            ),
        },
        McpTool {
            name: String::from("delete_discord_channel"),
            description: String::from(
                "刪除一個被監控的頻道（連同頻道裡的訊息一起消失，無法復原），需要 `channelId`。\
                 **一定要兩次呼叫**：第一次不帶 `confirmToken`，系統回一組 confirmToken；\
                 你要在對話中把頻道名稱複述給使用者、問他確定要刪嗎，等他回覆同意之後，\
                 再帶著同一組 `confirmToken` 呼叫第二次才會真的刪除。\
                 系統會檢查「使用者在你取得 confirmToken 之後確實有回話」，所以請先問再刪。\
                 只是不想再收到該頻道訊息的話，用 `unwatch_discord_channel`，頻道和訊息都會留著。\
                 平台使用者只能刪綁在自己身上的頻道；使用者的入口頻道是訊息入口，刪不得。",
            ),
        },
        McpTool {
            name: String::from("list_discord_channels"),
            description: String::from(
                "列出目前被監控的 Discord 頻道（頻道 id、名稱、綁給誰、最後一次收到訊息的時間）。\
                 使用者問「你在監控哪些頻道」、或需要頻道 id 才能取消監控時用這個。\
                 平台使用者只看得到綁在自己身上的頻道。",
            ),
        },
        McpTool {
            name: String::from("list_web_pairings"),
            description: String::from(
                "List web (family-member) device pairing requests pending owner approval, plus already-approved members. Pending entries show the 8-char code and display name.",
            ),
        },
        McpTool {
            name: String::from("approve_web_pairing"),
            description: String::from(
                "Approve a web device pairing code (8 chars) so that family member gets their own token, session and principal-scoped memory. Requires `code`.",
            ),
        },
        McpTool {
            name: String::from("revoke_web_pairing"),
            description: String::from(
                "Revoke a web member's access. Requires `memberId` (the id from list_web_pairings).",
            ),
        },
        McpTool {
            name: String::from("notify_owner"),
            description: String::from(
                "Send a short notification straight to the owner's Telegram DM (e.g. autonomous progress/attention pings). Requires `content` (<=4096 chars). Target chat is the locally-configured owner (env CLITALK_OWNER_TELEGRAM_CHAT); no arbitrary recipient. Inert (returns ok:false) if owner chat or bot token isn't configured.",
            ),
        },
        McpTool {
            name: String::from("list_toolsets"),
            description: String::from(
                "List named tool groups (toolsets) and the currently-enabled tools each resolves to. Supports recursive includes and the 'all'/'*' alias.",
            ),
        },
        McpTool {
            name: String::from("search_tools"),
            description: String::from(
                "搜尋工具工廠的共享目錄，找出可用 adopt_tool 採用的通用工具。使用者有定時查詢、\
                 變化才通知這類需求時，先用這個查：有同類工具就帶入這次的參數直接採用。\
                 選填 `query`：以空白分詞，每個詞都要出現在工具名稱、用途、關鍵字或參數說明裡（不分大小寫）；\
                 用一個描述需求類別的詞查（例如「機票」），比用網站或品牌名更容易命中；\
                 不帶則列全部。回 `[{toolName, purpose, keywords, params, limits, version}]`，依建立時間由新到舊：\
                 params 是參數規格（name、type、required、default、description、example），\
                 adopt_tool 的 params 照它填；limits 是已知限制。唯讀。",
            ),
        },
        McpTool {
            name: String::from("factory_job_status"),
            description: String::from(
                "查一件工具工廠工作的進度。必填 `jobId`（request_tool 回傳的工作 id）。\
                 回 `{jobId, status（細部）, phase（執行／成功／失敗）, terminal, decision（REUSE／EXTEND／NEW）, \
                 toolName, requirement, repairRound, lastFindings, pendingQuestions（等補件時的問題）, \
                 reuse（沿用的工具與參數值）, published（發布的工具與版本）, updatedAt}`。\
                 完成結果也會以系統通知送給你。唯讀；平台使用者只看得到自己請求的工作\
                 （其他工作回「找不到這個工作或不屬於你」）。",
            ),
        },
        McpTool {
            name: String::from("answer_tool_questions"),
            description: String::from(
                "回答工具工廠的補件問題。系統通知你某件工作（request_tool 建的）需要補資訊、已暫停時用這個。\
                 必填 `jobId`（通知裡的工作 id）與 `answers`（字串陣列，依題號順序；也接受單一字串）。\
                 工作正在等補件時接受答案；答案附進工作記錄，工作回到發問的那一關繼續。\
                 平台使用者只能回答自己請求的工作（其他工作回「找不到這個工作或不屬於你」）。",
            ),
        },
        McpTool {
            name: String::from("read_my_identity"),
            description: String::from(
                "讀取你目前整份 persona.md 內容（owner 交代的人格 ＋ 你自己過去寫的使用者側寫）。\
                 在呼叫 update_my_identity 前先呼叫這個，確保你是『整段取代』而不是憑印象覆蓋掉\
                 之前寫過的內容。系統會自動辨識你是哪個 agent（不必自報 session id）。\
                 Args: sessionId（選填，只供 owner 指定 session）。",
            ),
        },
        McpTool {
            name: String::from("update_my_identity"),
            description: String::from(
                "記錄你對這位使用者的長期側寫——偏好、慣用語、互動風格、常見需求。\
                 寫事實與偏好，不寫單次任務細節（那是記憶系統的事）。每次呼叫是『整區取代』，\
                 先用 read_my_identity 讀現況、確認要保留什麼，再把完整的新側寫傳進來。\
                 內容只會取代你自己維護的區塊，不會動到 owner 手寫的人格設定。\
                 系統會自動辨識你是哪個 agent（不必自報 session id）。\
                 Args: profile（完整取代後的側寫文字，上限 4000 字）、\
                 sessionId（選填，只供 owner 指定 session）。",
            ),
        },
    ]
}

pub fn handle_mcp_call(state: &AppState, call: McpCall) -> Value {
    handle_mcp_call_with_identity(state, call, None, false)
}

/// 同 [`handle_mcp_call`]，但帶上已認證身分與是否唯讀 context。
/// `identity = Some('{platform}:{user_id}')` → 記憶工具綁該人的 principal；`None` → 操作者（`local`）。
/// `readonly = true` → 記憶寫入工具（save_memory / rate_memory）被擋下、回 skipped；讀取仍放行。
/// 身分與 readonly 由 MCP 受理端從轉發請求取得，非模型提供。
pub fn handle_mcp_call_with_identity(
    state: &AppState,
    call: McpCall,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if readonly && matches!(call.tool.as_str(), "save_memory" | "rate_memory") {
        return json!({
            "ok": true,
            "skipped": true,
            "reason": "read-only context: background turns do not write memory",
        });
    }
    if call.tool != "ask_permission" {
        if let Some(result) = mcp_call_via_server(&call.tool, &call.args) {
            return result;
        }
        if std::env::var("CLITALK_API_URL").is_ok() {
            for _ in 0..4 {
                std::thread::sleep(std::time::Duration::from_millis(250));
                if let Some(result) = mcp_call_via_server(&call.tool, &call.args) {
                    return result;
                }
            }
            return json!({
                "ok": false,
                "error": format!(
                    "MCP 工具 '{}' 無法連上 CliTalkAgent 後端（正在重啟或短暫不可達）；請稍後重試。\
                     此工具需在後端的 live 狀態上執行，代理端不會用空狀態代跑以免回出誤導結果。",
                    call.tool
                ),
            });
        }
    }
    let call_identity = identity;
    match call.tool.as_str() {
        "list_sessions" => json!({
            "ok": true,
            "sessions": serde_json::from_str::<Value>(&state.registry.list_sessions_json(true)).unwrap_or(Value::Null),
        }),
        "archive_session" => {
            let Some(session_id) = call
                .args
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return json!({"ok": false, "error": "sessionId is required"});
            };
            match state.registry.archive_session(session_id) {
                Some(session) => json!({"ok": true, "session": session}),
                None => json!({"ok": false, "error": "session not found"}),
            }
        }
        "checkpoint_session" => mcp_checkpoint_session(state, &call.args, identity, readonly),
        "list_tasks" => json!({
            "ok": true,
            "tasks": serde_json::from_str::<Value>(&state.registry.list_tasks_json(true)).unwrap_or(Value::Null),
        }),
        "set_task_status" => handle_set_task_status(state, &call.args),
        "system_status" => json!({
            "ok": true,
            "status": crate::system_status::snapshot(state),
            "text": crate::system_status::render_text(state),
        }),
        "permission_policy" => json!({
            "ok": true,
            "permission": state.permission_policy(),
        }),
        "ask_permission" => {
            if let Some(response) = ask_permission_via_server(&call.args) {
                return response;
            }
            let title = call
                .args
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Permission request");
            let message = call
                .args
                .get("message")
                .or_else(|| call.args.get("reason"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| call.args.to_string());
            let options = call
                .args
                .get("options")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_else(|| vec![String::from("approve"), String::from("deny")]);
            let request = state.create_ui_request("permission", title, message, options);
            wait_permission_response(state, &request.id, call.args.get("timeoutSeconds"))
        }
        "save_memory" => match serde_json::from_value::<SaveMemoryInput>(call.args) {
            Ok(input) => match memory_store_for(state, call_identity.as_deref()).save(input) {
                Ok(memory) => json!({"ok": true, "memory": memory}),
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            },
            Err(err) => json!({"ok": false, "error": format!("invalid save_memory args: {err}")}),
        },
        "search_memory" => match serde_json::from_value::<SearchMemoryInput>(call.args) {
            Ok(input) => match memory_store_for(state, call_identity.as_deref()).search(input) {
                Ok(memories) => json!({"ok": true, "memories": memories}),
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            },
            Err(err) => json!({"ok": false, "error": format!("invalid search_memory args: {err}")}),
        },
        "recall_memory" => handle_recall_memory(state, call_identity.as_deref(), call.args),
        "locate_term" => handle_locate_term(state, call_identity, &call.args),
        "semantic_memory" => match serde_json::from_value::<SearchMemoryInput>(call.args) {
            Ok(input) => {
                match memory_store_for(state, call_identity.as_deref())
                    .search_semantic_ranked(input)
                {
                    Ok(hits) => json!({"ok": true, "hits": hits}),
                    Err(err) => json!({"ok": false, "error": err.to_string()}),
                }
            }
            Err(err) => {
                json!({"ok": false, "error": format!("invalid semantic_memory args: {err}")})
            }
        },
        "rate_memory" => match serde_json::from_value::<MemoryFeedbackInput>(call.args) {
            Ok(input) => {
                match memory_store_for(state, call_identity.as_deref()).record_feedback(input) {
                    Ok(Some(entry)) => json!({"ok": true, "entry": entry}),
                    Ok(None) => json!({"ok": false, "error": "memory entry not found"}),
                    Err(err) => json!({"ok": false, "error": err.to_string()}),
                }
            }
            Err(err) => json!({"ok": false, "error": format!("invalid rate_memory args: {err}")}),
        },
        "manage_skill" => handle_manage_skill(state, &call.args, identity, readonly),
        "search_skills" => handle_search_skills(state, &call.args, identity, readonly),
        "curate_skills" => handle_curate_skills(state, &call.args),
        "file_tree" => {
            let path = call.args.get("path").and_then(Value::as_str).unwrap_or(".");
            let root = match mcp_existing_path(state, &PathBuf::from(path)) {
                Ok(path) => path,
                Err(err) => return json!({"ok": false, "error": err}),
            };
            match mcp_list_directory(root) {
                Ok(entries) => json!({"ok": true, "entries": entries}),
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            }
        }
        "file_read" => {
            let Some(path) = call.args.get("path").and_then(Value::as_str) else {
                return json!({"ok": false, "error": "path is required"});
            };
            let path = match mcp_existing_path(state, &PathBuf::from(path)) {
                Ok(value) => value,
                Err(err) => return json!({"ok": false, "error": err}),
            };
            match fs::read_to_string(&path) {
                Ok(content) => {
                    json!({"ok": true, "path": path.display().to_string(), "content": content})
                }
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            }
        }
        "file_write" => {
            let Some(path) = call.args.get("path").and_then(Value::as_str) else {
                return json!({"ok": false, "error": "path is required"});
            };
            let Some(content) = call.args.get("content").and_then(Value::as_str) else {
                return json!({"ok": false, "error": "content is required"});
            };
            let path = match mcp_writable_path(state, &PathBuf::from(path)) {
                Ok(value) => value,
                Err(err) => return json!({"ok": false, "error": err}),
            };
            if let Some(parent) = path.parent() {
                if let Err(err) = fs::create_dir_all(parent) {
                    return json!({"ok": false, "error": err.to_string()});
                }
            }
            match fs::write(&path, content) {
                Ok(_) => json!({"ok": true, "path": path.display().to_string()}),
                Err(err) => json!({"ok": false, "error": err.to_string()}),
            }
        }
        "complete_task" => {
            let Some(task_id) = call.args.get("taskId").and_then(Value::as_str) else {
                return json!({"ok": false, "error": "taskId is required"});
            };
            let summary = call
                .args
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_string);
            match state.registry.complete_task(task_id, summary) {
                Some(task) => {
                    state.record_verification_gate_event(&task);
                    crate::task_memory::record_task_completion_memory(state, &task);
                    json!({"ok": true, "task": task})
                }
                None => json!({"ok": false, "error": "task not found"}),
            }
        }
        "schedule_backend_rebuild_restart" => {
            handle_schedule_backend_rebuild_restart(state, &call.args)
        }
        "discord_health" => handle_discord_health(state, &call.args),
        "discord_recent_events" => handle_discord_recent_events(state, &call.args),
        "send_discord_message" => handle_send_discord_message(state, &call.args),
        "list_toolsets" => {
            let groups: Vec<Value> = crate::toolsets::list_toolsets()
                .into_iter()
                .map(|(name, description)| {
                    let tools: Vec<Value> = state
                        .registry
                        .resolve_toolset(name)
                        .into_iter()
                        .map(|tool| json!({"id": tool.id, "displayZh": tool.display_zh}))
                        .collect();
                    json!({"name": name, "description": description, "tools": tools})
                })
                .collect();
            json!({"ok": true, "toolsets": groups})
        }
        "create_discord_channel" => {
            handle_create_discord_channel(state, &call.args, identity, readonly)
        }
        "watch_discord_channel" => {
            handle_watch_discord_channel(state, &call.args, identity, readonly)
        }
        "unwatch_discord_channel" => {
            handle_unwatch_discord_channel(state, &call.args, identity, readonly)
        }
        "rename_discord_channel" => {
            handle_rename_discord_channel(state, &call.args, identity, readonly)
        }
        "delete_discord_channel" => {
            handle_delete_discord_channel(state, &call.args, identity, readonly)
        }
        "list_discord_channels" => {
            handle_list_discord_channels(state, &call.args, identity, readonly)
        }
        "list_discord_pairings" => handle_list_discord_pairings(state, &call.args),
        "approve_discord_pairing" => handle_approve_discord_pairing(state, &call.args),
        "revoke_discord_pairing" => handle_revoke_discord_pairing(state, &call.args),
        "list_web_pairings" => handle_list_web_pairings(state),
        "approve_web_pairing" => handle_approve_web_pairing(state, &call.args),
        "revoke_web_pairing" => handle_revoke_web_pairing(state, &call.args),
        "notify_owner" => handle_notify_owner(&call.args),
        "read_my_identity" => handle_read_my_identity(state, &call.args, identity, readonly),
        "update_my_identity" => handle_update_my_identity(state, &call.args, identity, readonly),
        "search_tools" => mcp_search_tools(state, &call.args),
        "factory_job_status" => mcp_factory_job_status(state, &call.args, call_identity, readonly),
        "answer_tool_questions" => {
            mcp_answer_tool_questions(state, &call.args, call_identity, readonly)
        }
        other => json!({
            "ok": false,
            "error": format!("unknown mcp tool: {other}"),
        }),
    }
}

/// 目前 wall-clock 毫秒數，供 checkpoint 的請求/冷卻時間戳用。
fn checkpoint_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `checkpoint_session`：agent 自我宣告任務段落結束，掛旗標讓下次閒置回收時翻頁。
/// 呼叫者 session 解析見 [`self_session_id`]。
fn mcp_checkpoint_session(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    let session_id = self_session_id(args, identity, readonly).map(str::to_string);
    let Some(session_id) = session_id else {
        return json!({
            "ok": false,
            "error": "checkpoint_session 護欄【找不到呼叫者 session】：沒有可信的呼叫者 session \
                （_caller_session）。請在 CliTalkAgent 常駐 stream-json session 內呼叫，系統會自動帶入你自己的 \
                session；sessionId 參數只供 owner 指定 session 時使用。",
        });
    };

    if !state.config.checkpoint_enabled {
        return json!({
            "ok": false,
            "error": "checkpoint_session 護欄【功能已關閉】：系統目前關閉了 checkpoint 功能\
                （checkpointEnabled=false），無法宣告段落檢查點。",
        });
    }

    if state.registry.find_session(&session_id).is_none() {
        return json!({
            "ok": false,
            "error": format!(
                "checkpoint_session 護欄【session 不存在】：找不到 session={session_id}。"
            ),
        });
    }

    if !state.stream_json_manager.has_session(&session_id) {
        return json!({
            "ok": false,
            "error": format!(
                "checkpoint_session 護欄【session 未活著】：session={session_id} 目前沒有活著的\
                 常駐 stream-json agent（可能尚未啟動、走的是一次性回合、或剛好已被閒置回收），\
                 無法掛上檢查點旗標。"
            ),
        });
    }

    let turns = state
        .stream_json_manager
        .turns_completed(&session_id)
        .unwrap_or(0);
    if turns < state.config.checkpoint_min_turns {
        return json!({
            "ok": false,
            "error": format!(
                "checkpoint_session 護欄【回合數不足】：本 session 目前只累積 {turns} 回合，\
                 未達門檻 checkpointMinTurns={}（太早翻頁的成本——蒸餾＋重新累積記憶注入——\
                 划不來省下的那點脈絡疊加）。",
                state.config.checkpoint_min_turns
            ),
        });
    }

    let now = checkpoint_now_ms();
    if let Some(last_executed) = state.checkpoint_last_executed_ms(&session_id) {
        let elapsed_secs = now.saturating_sub(last_executed) / 1000;
        if elapsed_secs < state.config.checkpoint_cooldown_seconds {
            let remaining = state.config.checkpoint_cooldown_seconds - elapsed_secs;
            return json!({
                "ok": false,
                "error": format!(
                    "checkpoint_session 護欄【冷卻中】：距離上次翻頁只過了 {elapsed_secs} 秒，\
                     未滿 checkpointCooldownSeconds={}；還要等約 {remaining} 秒才能再次宣告。",
                    state.config.checkpoint_cooldown_seconds
                ),
            });
        }
    }

    if !state.stream_json_manager.arm_checkpoint(&session_id, now) {
        return json!({
            "ok": false,
            "error": format!(
                "checkpoint_session 護欄【entry 消失】：session={session_id} 在確認存活之後、\
                 掛旗標之前被回收，請重試。"
            ),
        });
    }
    state.record_system_event(format!(
        "📖 段落檢查點：agent 宣告任務段落完成，將於下次閒置時翻頁重置（session={session_id}）"
    ));
    json!({
        "ok": true,
        "sessionId": session_id,
        "message": "已收到：任務段落結束旗標已掛上。系統不會立刻重置——會在你下次閒置時（既有的\
            idle reaper）才真正翻頁：這段對話精華蒸餾進記憶、切斷 resume 鏈，下次發話以乾淨狀態接續。\
            若在翻頁前又有新訊息進來，對話仍會繼續、旗標保留到真正進入閒置為止。",
    })
}

/// 「作用在呼叫者自己身上」的工具（checkpoint_session、read_my_identity、update_my_identity）
/// 用哪個 session：
/// - 有可信的 `_caller_session` → 用它，`sessionId` 參數不採用。
/// - 沒有可信 session、且呼叫者是 Owner → 採用 `sessionId` 參數。
/// - 其餘 → `None`。
fn self_session_id<'a>(args: &'a Value, identity: Option<&str>, readonly: bool) -> Option<&'a str> {
    let arg = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if let Some(trusted) = arg("_caller_session") {
        return Some(trusted);
    }
    match crate::caller_class::classify(identity, readonly, None) {
        crate::caller_class::CallerClass::Owner => arg("sessionId"),
        crate::caller_class::CallerClass::PlatformUser { .. }
        | crate::caller_class::CallerClass::Background => None,
    }
}

/// 解析「這次呼叫代表哪個 agent」（該 session 的 `root_agent_id`）。session 依 [`self_session_id`]
/// 決定。沒有可用的 session、找不到 session、或該 session 沒有 `root_agent_id`，都回傳結構化錯誤 `Value`。
fn resolve_identity_agent_id(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Result<String, Value> {
    let Some(session_id) = self_session_id(args, identity, readonly) else {
        return Err(json!({
            "ok": false,
            "error": "無法辨識呼叫者 session：信任通道未帶 _caller_session（需在 CliTalkAgent 常駐 \
                      session 內執行）。sessionId 參數只供 owner 指定 session 時使用。",
        }));
    };
    let Some(session) = state.registry.find_session(session_id) else {
        return Err(json!({"ok": false, "error": "session not found"}));
    };
    session
        .root_agent_id
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            json!({
                "ok": false,
                "error": "this session has no agent identity (rootAgentId) to attach a profile to",
            })
        })
}

/// `read_my_identity(sessionId?)`：回傳目前整份 persona.md 內容（owner 區＋agent 側寫區）。
/// 呼叫者 session 解析見 [`self_session_id`]。
fn handle_read_my_identity(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    let agent_id = match resolve_identity_agent_id(state, args, identity, readonly) {
        Ok(id) => id,
        Err(err) => return err,
    };
    let Some(data_dir) = state.config.data_dir.as_deref() else {
        return json!({
            "ok": true,
            "agentId": agent_id,
            "persona": "",
            "note": "no data_dir configured (no-persist mode); nothing to read",
        });
    };
    let persona = fs::read_to_string(crate::agent_workspace::persona_path(data_dir, &agent_id))
        .unwrap_or_default();
    json!({"ok": true, "agentId": agent_id, "persona": persona})
}

/// `update_my_identity(profile, sessionId?)`：整段取代 persona.md 的 AGENT-PROFILE 區塊
/// （owner 手寫區不受影響）。寫入成功會記一筆系統事件。呼叫者 session 解析見 [`self_session_id`]。
fn handle_update_my_identity(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if !state.config.identity_self_edit_enabled {
        return json!({
            "ok": false,
            "error": "agent 自我側寫功能目前已停用（identity_self_edit_enabled=false）。",
        });
    }
    let agent_id = match resolve_identity_agent_id(state, args, identity, readonly) {
        Ok(id) => id,
        Err(err) => return err,
    };
    let Some(profile) = args.get("profile").and_then(Value::as_str) else {
        return json!({"ok": false, "error": "profile is required"});
    };
    let Some(data_dir) = state.config.data_dir.as_deref() else {
        return json!({
            "ok": false,
            "error": "no data_dir configured, cannot persist identity",
        });
    };
    let workspace = crate::agent_workspace::workspace_dir(data_dir, &agent_id);
    if let Err(err) = crate::agent_workspace::write_agent_profile_block(&workspace, profile) {
        return json!({"ok": false, "error": err});
    }
    let event = state.record_system_event(format!("🪪 agent 更新了自己的使用者側寫（{agent_id}）"));
    json!({"ok": true, "agentId": agent_id, "event": event})
}

/// 工具工廠的資料目錄；未設定 data_dir 時回錯誤 `Value`。
fn factory2_data_dir(state: &AppState) -> Result<std::path::PathBuf, Value> {
    state
        .config
        .data_dir
        .clone()
        .ok_or_else(|| json!({"ok": false, "error": "系統未設定 data_dir，工具工廠無法運作"}))
}

/// `search_tools(query?)`：唯讀列出工具工廠共享目錄裡可用 `adopt_tool` 採用的工具，
/// 回 `[{toolName, purpose, keywords, params, limits, version}]`。帶 `query` 則交給
/// [`crate::factory::search`]。依 `createdAt` 由新到舊排序，同時間再以名稱排序。只回目錄的公開欄位。
fn mcp_search_tools(state: &AppState, args: &Value) -> Value {
    let dir = match factory2_data_dir(state) {
        Ok(dir) => dir,
        Err(error) => return error,
    };
    let query = args.get("query").and_then(Value::as_str);
    let mut entries = crate::factory::search(&dir, query);
    entries.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.tool_name.cmp(&b.tool_name))
    });
    let tools: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            json!({
                "toolName": entry.tool_name,
                "purpose": entry.purpose,
                "keywords": entry.keywords,
                "params": entry.params,
                "limits": entry.limits,
                "version": entry.version,
            })
        })
        .collect();
    json!({"ok": true, "tools": tools})
}

const FACTORY_JOB_NOT_FOUND: &str = "找不到這個工作或不屬於你";

/// 工具工廠工作的呼叫者。
/// `None`＝Owner／Background，看得到任何工作；`Some(候選)`＝平台使用者，只認自己請求的工作。
/// 候選包含 `identity`（`{platform}:{id}`）與其對應的 agent id（`discord_user_<id>`）兩種寫法；
/// `identity` 缺席時改由 `_caller_session` 查 session 的 `root_agent_id`。
fn factory2_callers(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Option<[String; 2]> {
    let caller_root_agent_id = args
        .get("_caller_session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|session_id| crate::mcp_manifest::resolve_caller_butler_id(state, session_id));
    match crate::caller_class::classify(identity, readonly, caller_root_agent_id.as_deref()) {
        crate::caller_class::CallerClass::PlatformUser { platform, id } => {
            Some([format!("{platform}_user_{id}"), format!("{platform}:{id}")])
        }
        crate::caller_class::CallerClass::Owner | crate::caller_class::CallerClass::Background => {
            None
        }
    }
}

/// 依 [`factory2_callers`] 讀一件工作，可見性交給新工廠的 [`crate::factory::status`]
/// （需求者本人才看得到）。回工作與通過檢查的那個呼叫者寫法（Owner 為 `None`）。
fn factory2_job_for_caller(
    dir: &std::path::Path,
    job_id: &str,
    callers: Option<&[String; 2]>,
) -> Option<(crate::factory::model::Job, Option<String>)> {
    match callers {
        None => crate::factory::status(dir, job_id, None)
            .ok()
            .map(|job| (job, None)),
        Some(candidates) => candidates.iter().find_map(|caller| {
            crate::factory::status(dir, job_id, Some(caller))
                .ok()
                .map(|job| (job, Some(caller.clone())))
        }),
    }
}

fn required_job_id(args: &Value) -> Result<&str, Value> {
    args.get("jobId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| json!({"ok": false, "error": "jobId is required"}))
}

/// `factory_job_status(jobId)`：唯讀查一件工具工廠工作（`f2-` 開頭）的進度。回
/// `{jobId, status, phase, terminal, decision?, toolName?, requirement,
/// repairRound, lastFindings?, pendingQuestions, reuse?, published?, updatedAt}`。
/// 平台使用者只看得到自己請求的工作；別人的（或不存在的）一律回 [`FACTORY_JOB_NOT_FOUND`]。
/// Owner／背景 context 可查任何工作。
fn mcp_factory_job_status(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    let job_id = match required_job_id(args) {
        Ok(job_id) => job_id,
        Err(error) => return error,
    };
    let dir = match factory2_data_dir(state) {
        Ok(dir) => dir,
        Err(error) => return error,
    };
    let callers = factory2_callers(state, args, identity, readonly);
    let Some((job, _caller)) = factory2_job_for_caller(&dir, job_id, callers.as_ref()) else {
        return json!({"ok": false, "error": FACTORY_JOB_NOT_FOUND});
    };
    json!({
        "ok": true,
        "jobId": job.id,
        "status": job.status,
        "phase": job.status.phase(),
        "terminal": job.status.is_terminal(),
        "decision": job.alignment.as_ref().map(|a| a.decision.label()),
        "toolName": job.tool_name,
        "requirement": job.requirement,
        "repairRound": job.repair_round,
        "lastFindings": job.last_findings,
        "pendingQuestions": job.pending_questions,
        "reuse": job.reuse,
        "published": job.published,
        "updatedAt": job.updated_at,
    })
}

/// `answer_tool_questions(jobId, answers)`：回答工具工廠的補件問題。
/// - 唯讀背景回合不可回答（這是寫入）。
/// - 可見性同 [`mcp_factory_job_status`]：別人的（或不存在的）工作一律回 [`FACTORY_JOB_NOT_FOUND`]；
///   通過檢查後交給 [`crate::factory::answer`]。
/// - 只有等補件中的工作才接受；答案附進工作記錄，工作回到發問的那一關繼續。
/// - `answers` 接受字串陣列或單一字串。
fn mcp_answer_tool_questions(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if readonly {
        return json!({"ok": false, "error": "唯讀回合不能回答補件問題"});
    }
    let job_id = match required_job_id(args) {
        Ok(job_id) => job_id,
        Err(error) => return error,
    };
    let answers: Vec<String> = match args.get("answers") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            })
            .collect(),
        Some(Value::String(text)) => vec![text.clone()],
        _ => Vec::new(),
    };
    if answers.iter().all(|answer| answer.trim().is_empty()) {
        return json!({"ok": false, "error": "answers is required（依題號順序的答案陣列）"});
    }
    let dir = match factory2_data_dir(state) {
        Ok(dir) => dir,
        Err(error) => return error,
    };
    let callers = factory2_callers(state, args, identity, readonly);
    let Some((job, caller)) = factory2_job_for_caller(&dir, job_id, callers.as_ref()) else {
        return json!({"ok": false, "error": FACTORY_JOB_NOT_FOUND});
    };
    match crate::factory::answer(state, &dir, &job.id, answers, caller.as_deref()) {
        Ok(saved) => json!({
            "ok": true,
            "jobId": saved.id,
            "status": saved.status,
            "phase": saved.status.phase(),
        }),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

/// 依已認證身分取對應的 `MemoryStore`。`None`/空 → 操作者（`state.memory()`）。
fn memory_store_for(state: &AppState, identity: Option<&str>) -> crate::memory_store::MemoryStore {
    match identity.map(str::trim).filter(|key| !key.is_empty()) {
        Some(key) => state.memory_for_identity(key),
        None => state.memory(),
    }
}

/// `recall_memory`：以 `SearchMemoryInput` 搜尋身分所屬的記憶庫。
fn handle_recall_memory(state: &AppState, identity: Option<&str>, args: Value) -> Value {
    match serde_json::from_value::<SearchMemoryInput>(args) {
        Ok(input) => match memory_store_for(state, identity).search_semantic_ranked(input) {
            Ok(hits) => {
                let memories = hits.iter().map(|hit| hit.entry.clone()).collect::<Vec<_>>();
                json!({"ok": true, "hits": hits, "memories": memories})
            }
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        },
        Err(err) => json!({"ok": false, "error": format!("invalid recall_memory args: {err}")}),
    }
}

/// 記憶來源與 `recall_memory` 相同：綁這次呼叫的已認證身分（[`memory_store_for`]）。
fn handle_locate_term(state: &AppState, identity: Option<&str>, args: &Value) -> Value {
    let Some(term) = args
        .get("term")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "term is required"});
    };
    let context = args
        .get("context")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.clamp(1, 50) as usize)
        .or(Some(10));
    let query = context
        .map(|context| format!("{term} {context}"))
        .unwrap_or_else(|| term.to_string());
    let input = SearchMemoryInput {
        query,
        limit,
        scope: None,
        tags: None,
    };
    match memory_store_for(state, identity).search_semantic_ranked(input) {
        Ok(hits) => json!({"ok": true, "term": term, "context": context, "hits": hits}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

fn handle_set_task_status(state: &AppState, args: &Value) -> Value {
    let Some(task_id) = args
        .get("taskId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "taskId is required"});
    };
    let Some(status) = args
        .get("status")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "status is required"});
    };
    let updated = match status {
        "pending" => state.registry.mark_task_pending(task_id),
        "waiting" => state.registry.mark_task_waiting(task_id),
        "blocked" => state.registry.mark_task_blocked(task_id),
        "review" => state.registry.mark_task_review(task_id),
        "failed" => state.registry.mark_task_failed(task_id),
        "done" => {
            let summary = args
                .get("summary")
                .and_then(Value::as_str)
                .map(str::to_string);
            state.registry.complete_task(task_id, summary)
        }
        "archived" => state
            .registry
            .set_task_status(task_id, crate::model::TaskStatus::Archived),
        other => {
            return json!({
                "ok": false,
                "error": format!("unsupported task status: {other}"),
            });
        }
    };
    match updated {
        Some(task) => {
            if task.status == crate::model::TaskStatus::Archived && task.summary.is_some() {
                crate::task_memory::record_task_completion_memory(state, &task);
            }
            json!({"ok": true, "task": task})
        }
        None => json!({"ok": false, "error": "task not found"}),
    }
}

/// 透過 live server 排程後端重建並重啟；stdio-only context 則直接啟動全部重啟腳本。
fn handle_schedule_backend_rebuild_restart(state: &AppState, args: &Value) -> Value {
    let request = crate::backend_handoff::parse_restart_request(args);
    if let Some(result) = protocol_call_via_server("backend.rebuildRestart", args.clone()) {
        return result;
    }
    schedule_backend_rebuild_restart_local(state, request.delay_seconds)
}

fn schedule_backend_rebuild_restart_local(state: &AppState, delay_seconds: u64) -> Value {
    match crate::backend_handoff::spawn_all_restart_script(&state.runtime_root, delay_seconds) {
        Ok(log_path) => json!({
            "ok": true,
            "message": "CliTalkAgent all-restart started",
            "delaySeconds": delay_seconds,
            "logPath": log_path.display().to_string(),
        }),
        Err(err) => json!({"ok": false, "error": err}),
    }
}

fn handle_discord_health(state: &AppState, args: &Value) -> Value {
    if let Some(result) = mcp_call_via_server("discord_health", args) {
        return result;
    }
    let health = state.discord_health();
    json!({"ok": true, "health": health})
}

/// 回「這次呼叫被鎖在哪個 agent 的個人技能空間」：
/// - `None` ＝ owner／系統／背景 session → 共用技能空間。
/// - `Some(agent_id)` ＝平台使用者 → 只能碰 `owner_agent_id == agent_id` 的個人技能，不能寫共用技能。
///
/// 不讀 `args` 內的 `ownerAgentId`／`owner` 欄位；身分只取自 `identity` 與可信的 `_caller_session`，
/// 交給 `caller_class::classify` 後反推成 agent id（`{platform}_user_{id}`）。
fn personal_skill_scope(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Option<String> {
    let caller_root_agent_id = args
        .get("_caller_session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|session_id| crate::mcp_manifest::resolve_caller_butler_id(state, session_id));
    match crate::caller_class::classify(identity, readonly, caller_root_agent_id.as_deref()) {
        crate::caller_class::CallerClass::PlatformUser { platform, id } => {
            Some(format!("{platform}_user_{id}"))
        }
        crate::caller_class::CallerClass::Owner | crate::caller_class::CallerClass::Background => {
            None
        }
    }
}

/// 技能自我管理：create / update / remove / list / pin / unpin / archive / restore。
///
/// create 預設 `created_by=Agent`；若可信的 `_caller_session` 持有 `/learn` 授權則標 `created_by=User`（授權一次性）。
///
/// `personal_skill_scope` 回 `Some(me)` 時：create/update 一律寫成 `owner_agent_id = me` 的個人技能
/// （走 `Registry::upsert_personal_skill`，拒絕撞名的共用／他人技能）；
/// remove/pin/unpin/archive/restore 只對自己的個人技能生效；list 只列共用 ＋ 自己的。
fn handle_manage_skill(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    let scope = personal_skill_scope(state, args, identity, readonly);
    handle_manage_skill_scoped(state, args, scope.as_deref())
}

/// [`handle_manage_skill`] 的本體，scope 已解析完成。
fn handle_manage_skill_scoped(state: &AppState, args: &Value, scope: Option<&str>) -> Value {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let is_protected_seed = |name: &str| {
        crate::skill_defaults::default_skill_names()
            .iter()
            .any(|protected| protected == name)
    };
    let not_yours = || {
        json!({
            "ok": false,
            "error": "找不到這個技能，或它不屬於你（共用技能與其他成員的個人技能只有擁有者能動）。",
        })
    };
    let owns = |name: &str| match scope {
        None => true,
        Some(me) => {
            state
                .registry
                .find_imported_skill(name)
                .and_then(|skill| skill.owner_agent_id)
                .as_deref()
                == Some(me)
        }
    };
    match action {
        "list" => {
            let skills = match scope {
                None => state.registry.list_imported_skills(),
                Some(me) => state.registry.list_imported_skills_for_agent(Some(me)),
            };
            json!({"ok": true, "skills": skills})
        }
        "create" | "update" => {
            let Some(name) = name else {
                return json!({"ok": false, "error": "missing required field: name"});
            };
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let Some(content) = content else {
                return json!({"ok": false, "error": "missing required field: content"});
            };
            let description = args
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("prompt")
                .to_string();
            let caller_session = args
                .get("_caller_session")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(me) = scope {
                return match state.registry.upsert_personal_skill(
                    me,
                    name.to_string(),
                    description,
                    kind,
                    content.to_string(),
                ) {
                    Ok(skill) => {
                        state.record_system_event(format!(
                            "personal skill {action}: {} (owner {me})",
                            skill.name
                        ));
                        json!({"ok": true, "skill": skill, "scope": "personal"})
                    }
                    Err(error) => json!({"ok": false, "error": error}),
                };
            }
            let origin =
                if crate::skill_learn::consume_learn_grant(state, caller_session, pairing_now_ms())
                {
                    crate::model::SkillOrigin::User
                } else {
                    crate::model::SkillOrigin::Agent
                };
            let skill = state.registry.upsert_imported_skill(
                name.to_string(),
                description,
                kind,
                content.to_string(),
                None,
                origin,
            );
            state.record_system_event(format!("skill {action}: {}", skill.name));
            json!({"ok": true, "skill": skill, "scope": "shared"})
        }
        "remove" => {
            let Some(name) = name else {
                return json!({"ok": false, "error": "missing required field: name"});
            };
            if !owns(name) {
                return not_yours();
            }
            if is_protected_seed(name) {
                return json!({"ok": false, "error": format!("'{name}' is a protected built-in skill; update it instead of removing")});
            }
            if state
                .registry
                .find_imported_skill(name)
                .is_some_and(|skill| skill.pinned)
            {
                return json!({"ok": false, "error": format!("'{name}' is pinned; unpin it first if you really want to remove")});
            }
            if state.registry.remove_imported_skill(name) {
                state.record_system_event(format!("skill removed: {name}"));
                json!({"ok": true, "removed": name})
            } else {
                json!({"ok": false, "error": "skill not found"})
            }
        }
        "pin" | "unpin" => {
            let Some(name) = name else {
                return json!({"ok": false, "error": "missing required field: name"});
            };
            if !owns(name) {
                return not_yours();
            }
            let pinned = action == "pin";
            match state.registry.set_skill_pinned(name, pinned) {
                Some(skill) => {
                    state.record_system_event(format!("skill {action}: {name}"));
                    json!({"ok": true, "skill": skill})
                }
                None => json!({"ok": false, "error": "skill not found"}),
            }
        }
        "archive" => {
            let Some(name) = name else {
                return json!({"ok": false, "error": "missing required field: name"});
            };
            if !owns(name) {
                return not_yours();
            }
            if is_protected_seed(name) {
                return json!({"ok": false, "error": format!("'{name}' is a protected built-in skill and cannot be archived")});
            }
            let Some(skill) = state.registry.find_imported_skill(name) else {
                return json!({"ok": false, "error": "skill not found"});
            };
            if skill.pinned {
                return json!({"ok": false, "error": format!("'{name}' is pinned; unpin it first if you really want to archive")});
            }
            let backup = crate::skill_audit::backup_skill(
                state.config.data_dir.as_deref(),
                &skill,
                pairing_now_ms(),
            );
            match backup {
                Ok(path) => match state.registry.archive_imported_skill(name) {
                    Some(skill) => {
                        state.record_system_event(format!("skill archived: {name}"));
                        json!({"ok": true, "skill": skill, "backupPath": path.display().to_string()})
                    }
                    None => json!({"ok": false, "error": "skill not found"}),
                },
                Err(err) => json!({
                    "ok": false,
                    "error": format!("archive refused (backup failed, never archive without backup): {err}"),
                }),
            }
        }
        "restore" => {
            let Some(name) = name else {
                return json!({"ok": false, "error": "missing required field: name"});
            };
            if !owns(name) {
                return not_yours();
            }
            match state.registry.restore_imported_skill(name) {
                Some(skill) => {
                    state.record_system_event(format!("skill restored: {name}"));
                    json!({"ok": true, "skill": skill})
                }
                None => json!({"ok": false, "error": "skill not found"}),
            }
        }
        other => {
            json!({"ok": false, "error": format!("unknown action '{other}' (expected create|update|remove|list|pin|unpin|archive|restore)")})
        }
    }
}

/// `search_skills(query, limit?)`：搜尋技能庫。
///
/// 可見範圍為共用技能加呼叫者自己的個人技能；封存與隔離的技能不列入。
/// 相關度計算見 [`skill_relevance`]，不呼叫 LLM。
fn handle_search_skills(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    let Some(query) = args
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "query is required"});
    };
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 20) as usize;
    let viewer = personal_skill_scope(state, args, identity, readonly);
    let mut hits: Vec<(f32, Value)> = state
        .registry
        .list_imported_skills_for_agent(viewer.as_deref())
        .into_iter()
        .filter(|skill| skill.state != crate::model::SkillState::Archived)
        .filter_map(|skill| {
            let score = skill_relevance(&skill, query);
            if score <= 0.0 {
                return None;
            }
            let personal = skill.owner_agent_id.is_some();
            Some((
                score,
                json!({
                    "name": skill.name,
                    "description": skill.description,
                    "snippet": skill_snippet(&skill.content, query),
                    "personal": personal,
                    "enabled": skill.enabled,
                }),
            ))
        })
        .collect();
    hits.sort_by(|a, b| {
        b.0.partial_cmp(&a.0)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.1["name"].as_str().cmp(&b.1["name"].as_str()))
    });
    hits.truncate(limit);
    let skills: Vec<Value> = hits.into_iter().map(|(_, value)| value).collect();
    json!({"ok": true, "query": query, "count": skills.len(), "skills": skills})
}

/// 單一技能對查詢的相關度（0.0 ＝不相關）：名稱、描述以子字串命中或 trigram 相似度計分，正文只做子字串命中。
fn skill_relevance(skill: &crate::model::ImportedSkill, query: &str) -> f32 {
    let query_lower = query.to_lowercase();
    let field = |text: &str, weight: f32| -> f32 {
        let lower = text.to_lowercase();
        if lower.contains(&query_lower) {
            return weight;
        }
        let sim = crate::memory_db::trigram_similarity(&lower, &query_lower);
        if sim > 0.1 { sim * weight } else { 0.0 }
    };
    let content_hit = if skill.content.to_lowercase().contains(&query_lower) {
        0.7
    } else {
        0.0
    };
    field(&skill.name, 1.0)
        .max(field(&skill.description, 0.9))
        .max(content_hit)
}

/// 取正文片段：命中處前後各留一點脈絡；沒命中就取開頭。以字元（非位元組）切割。
fn skill_snippet(content: &str, query: &str) -> String {
    const WINDOW: usize = 160;
    let chars: Vec<char> = content.chars().collect();
    let lower: Vec<char> = content.to_lowercase().chars().collect();
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    let hit = if needle.is_empty() || needle.len() > lower.len() {
        None
    } else {
        (0..=lower.len() - needle.len()).find(|&i| lower[i..i + needle.len()] == needle[..])
    };
    let start = hit.map(|i| i.saturating_sub(40)).unwrap_or(0);
    let end = (start + WINDOW).min(chars.len());
    let mut snippet = String::new();
    if start > 0 {
        snippet.push('…');
    }
    snippet.extend(chars[start..end].iter());
    if end < chars.len() {
        snippet.push('…');
    }
    snippet.replace('\n', " ")
}

/// Curator：回報／執行 Active→Stale→Archived 生命週期。
/// 只碰 agent 建立、未 pinned 的技能；Seed／User 出身不自動動；封存前備份、不刪除。
fn handle_curate_skills(state: &AppState, args: &Value) -> Value {
    let stale_days = args
        .get("maxIdleDays")
        .and_then(Value::as_u64)
        .unwrap_or(state.config.skill_audit_max_idle_days)
        .max(1);
    let archive_days = state.config.skill_audit_archive_after_days.max(1);
    let apply = args.get("apply").and_then(Value::as_bool).unwrap_or(false);
    let report = crate::skill_audit::run_skill_lifecycle(state, stale_days, archive_days, apply);
    if apply && !report.is_empty() {
        state.record_system_event(format!(
            "curator: {} marked stale, {} archived (backed up), {} backup-failed (kept)",
            report.stale.len(),
            report.archived.len(),
            report.backup_failed.len()
        ));
    }
    json!({
        "ok": true,
        "applied": apply,
        "staleAfterDays": stale_days,
        "archiveAfterDays": archive_days,
        "staleCandidates": report.stale,
        "archiveCandidates": report.archived,
        "backupFailed": report.backup_failed,
    })
}

/// 頻道監控工具的呼叫者限縮結果。
enum ChannelCaller {
    DiscordUser(String),
    Unrestricted,
    Foreign(String),
}

/// 依 `personal_skill_scope` 從可信通道推出呼叫者，不採信 args 內的值。
fn discord_channel_caller(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> ChannelCaller {
    match personal_skill_scope(state, args, identity, readonly) {
        None => ChannelCaller::Unrestricted,
        Some(agent_id) => match agent_id.strip_prefix("discord_user_") {
            Some(user_id) => ChannelCaller::DiscordUser(user_id.to_string()),
            None => ChannelCaller::Foreign(agent_id),
        },
    }
}

/// 開一個新 Discord 頻道並登記路由納入監控（建頻道 → 登記路由，一次完成）。
fn handle_create_discord_channel(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("create_discord_channel", args) {
        return result;
    }
    let Some(name) = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "name is required"});
    };

    let user_id = match discord_channel_caller(state, args, identity, readonly) {
        ChannelCaller::DiscordUser(user_id) => user_id,
        ChannelCaller::Foreign(agent_id) => {
            return json!({
                "ok": false,
                "error": format!("Discord 頻道管理只適用於 Discord 使用者（呼叫者是 {agent_id}）")
            });
        }
        ChannelCaller::Unrestricted => {
            let Some(user_id) = args
                .get("userId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return json!({
                    "ok": false,
                    "error": "以 owner 身分呼叫時要指定 userId（要開在哪位 Discord 使用者的分類底下）"
                });
            };
            user_id.to_string()
        }
    };

    let anchor = state.registry.find_user_discord_route(&user_id);
    let Some(anchor) = anchor else {
        return json!({
            "ok": false,
            "error": "這位使用者還沒有專屬分類，請他先在 Discord 對助理講一句話（系統會自動建立），再來開新頻道"
        });
    };

    let (channel_id, actual_name) =
        match state.create_discord_channel(name, Some(&anchor.channel_id)) {
            Ok(created) => created,
            Err(err) => return json!({"ok": false, "error": err}),
        };

    let route = state
        .registry
        .upsert_discord_route(crate::registry::UpsertDiscordRoute {
            channel_id: channel_id.clone(),
            kind: crate::model::DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(user_id.clone()),
            channel_name: Some(actual_name.clone()),
        });
    state.record_system_event(format!(
        "為 Discord 使用者 {user_id} 建立頻道 {actual_name}（{channel_id}）並納入監控"
    ));
    json!({
        "ok": true,
        "channelId": channel_id,
        "name": actual_name,
        "watched": true,
        "route": route,
    })
}

/// 監控一個既有 Discord 頻道：登記路由，之後該頻道的訊息才會被送進 agent。
fn handle_watch_discord_channel(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("watch_discord_channel", args) {
        return result;
    }
    let Some(channel_id) = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "channelId is required"});
    };
    if !channel_id.chars().all(|c| c.is_ascii_digit()) {
        return json!({
            "ok": false,
            "error": format!("channelId 必須是純數字的 Discord 頻道 id，收到的是「{channel_id}」")
        });
    }
    let channel_name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);

    let existing = state.registry.find_discord_route(channel_id);
    let user_id = match discord_channel_caller(state, args, identity, readonly) {
        ChannelCaller::DiscordUser(user_id) => {
            if existing.is_none() {
                return json!({
                    "ok": false,
                    "error": "這個頻道還沒有登記。尚未登記的頻道由 owner 綁定：請使用者聯絡 owner \
                              把頻道綁給他；或改用 create_discord_channel 在使用者自己的分類裡開新頻道，\
                              新頻道會直接納入監控。"
                });
            }
            user_id
        }
        ChannelCaller::Foreign(agent_id) => {
            return json!({
                "ok": false,
                "error": format!("Discord 頻道監控只適用於 Discord 使用者（呼叫者是 {agent_id}）")
            });
        }
        ChannelCaller::Unrestricted => {
            let Some(user_id) = args
                .get("userId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return json!({
                    "ok": false,
                    "error": "以 owner 身分呼叫時要指定 userId（要把這個頻道綁給哪位 Discord 使用者）"
                });
            };
            user_id.to_string()
        }
    };

    if let Some(route) = existing.as_ref() {
        if route.user_id.as_deref() != Some(user_id.as_str()) {
            return json!({
                "ok": false,
                "error": "這個頻道已經綁給別的對象了，請先由該對象或 owner 取消監控"
            });
        }
    }
    let route = state
        .registry
        .upsert_discord_route(crate::registry::UpsertDiscordRoute {
            channel_id: channel_id.to_string(),
            kind: crate::model::DiscordRouteKind::User,
            butler_id: None,
            user_id: Some(user_id.clone()),
            channel_name: channel_name.clone(),
        });
    state.record_system_event(format!(
        "開始監控 Discord 頻道 {channel_id}（{}）→ 使用者 {user_id}",
        channel_name.as_deref().unwrap_or("未提供名稱")
    ));
    json!({
        "ok": true,
        "alreadyWatched": existing.is_some(),
        "route": route,
        "note": "系統會在 30 秒內把這個頻道移進該使用者的專屬分類並限制檢視權限"
    })
}

/// 停止監控：只移除路由，不刪頻道。
fn handle_unwatch_discord_channel(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("unwatch_discord_channel", args) {
        return result;
    }
    let Some(channel_id) = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "channelId is required"});
    };
    let Some(route) = state.registry.find_discord_route(channel_id) else {
        return json!({"ok": false, "error": "這個頻道本來就沒有被監控"});
    };
    match discord_channel_caller(state, args, identity, readonly) {
        ChannelCaller::DiscordUser(user_id) => {
            if route.kind != crate::model::DiscordRouteKind::User
                || route.user_id.as_deref() != Some(user_id.as_str())
            {
                return json!({
                    "ok": false,
                    "error": "這個頻道不是綁在你身上的，只有它的擁有者或 owner 能取消監控"
                });
            }
        }
        ChannelCaller::Foreign(agent_id) => {
            return json!({
                "ok": false,
                "error": format!("Discord 頻道監控只適用於 Discord 使用者（呼叫者是 {agent_id}）")
            });
        }
        ChannelCaller::Unrestricted => {}
    }
    let removed = state.registry.remove_discord_route(channel_id);
    state.record_system_event(format!(
        "停止監控 Discord 頻道 {channel_id}（頻道本身保留）"
    ));
    json!({
        "ok": removed,
        "channelId": channel_id,
        "channelDeleted": false,
        "note": "只解除了訊息路由；Discord 上的頻道與歷史訊息都還在"
    })
}

/// 頻道改名／刪除的共同授權：平台使用者只能動綁在自己身上的 User 路由，
/// 其他平台的 agent 一律擋下，owner／背景回合不限縮。通過回 `Ok(())`，否則回要直接回傳的錯誤。
fn authorize_discord_channel_change(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
    route: &crate::model::DiscordRoute,
    action: &str,
) -> Result<(), Value> {
    match discord_channel_caller(state, args, identity, readonly) {
        ChannelCaller::DiscordUser(user_id) => {
            if route.kind != crate::model::DiscordRouteKind::User
                || route.user_id.as_deref() != Some(user_id.as_str())
            {
                return Err(json!({
                    "ok": false,
                    "error": format!("這個頻道不是綁在你身上的，只有它的擁有者或 owner 能{action}")
                }));
            }
            Ok(())
        }
        ChannelCaller::Foreign(agent_id) => Err(json!({
            "ok": false,
            "error": format!("Discord 頻道管理只適用於 Discord 使用者（呼叫者是 {agent_id}）")
        })),
        ChannelCaller::Unrestricted => Ok(()),
    }
}

/// 這條路由是否為使用者的入口頻道：看路由的 `intake` 旗標；
/// 還沒標旗標的舊路由，退回比對設定的入口頻道名稱。
fn is_discord_intake_route(route: &crate::model::DiscordRoute) -> bool {
    route.intake
        || (route.kind == crate::model::DiscordRouteKind::User
            && route.channel_name.as_deref()
                == Some(
                    crate::site_settings::discord_names()
                        .intake_channel
                        .as_str(),
                ))
}

/// 入口頻道顯示用的名稱：路由上記的頻道名，沒有就用設定的入口頻道名稱。
fn intake_display_name(route: &crate::model::DiscordRoute) -> &str {
    route.channel_name.as_deref().unwrap_or(
        crate::site_settings::discord_names()
            .intake_channel
            .as_str(),
    )
}

/// 改一個被監控頻道的名稱，並同步更新路由上的顯示名稱。
fn handle_rename_discord_channel(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("rename_discord_channel", args) {
        return result;
    }
    let Some(channel_id) = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "channelId is required"});
    };
    let Some(name) = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "name is required"});
    };
    let Some(route) = state.registry.find_discord_route(channel_id) else {
        return json!({
            "ok": false,
            "error": "這個頻道不在監控清單裡。先用 watch_discord_channel 納入，再來改名"
        });
    };
    if let Err(denied) =
        authorize_discord_channel_change(state, args, identity, readonly, &route, "改名")
    {
        return denied;
    }
    if is_discord_intake_route(&route) {
        return json!({
            "ok": false,
            "error": format!(
                "「{}」是系統接住使用者訊息的入口，改名後系統會再開一個同名頻道，所以它維持原名。其他主題頻道都可以改。",
                intake_display_name(&route)
            )
        });
    }

    match state.rename_discord_channel(channel_id, name) {
        Ok(actual_name) => {
            let updated =
                state
                    .registry
                    .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                        channel_id: channel_id.to_string(),
                        kind: route.kind.clone(),
                        butler_id: route.butler_id.clone(),
                        user_id: route.user_id.clone(),
                        channel_name: Some(actual_name.clone()),
                    });
            let previous = route.channel_name.clone().unwrap_or_default();
            state.record_system_event(format!(
                "Discord 頻道改名：{previous} → {actual_name}（{channel_id}）"
            ));
            json!({
                "ok": true,
                "channelId": channel_id,
                "name": actual_name,
                "previousName": previous,
                "route": updated,
            })
        }
        Err(err) => json!({"ok": false, "error": err}),
    }
}

/// 刪除一個被監控頻道。走兩段式：第一次回 confirmToken，使用者在對話中回覆同意後，
/// 帶同一組 token 的第二次呼叫才真的刪；第二次呼叫要求該 agent 在 token 發出後又收到過使用者訊息。
fn handle_delete_discord_channel(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("delete_discord_channel", args) {
        return result;
    }
    let Some(channel_id) = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "channelId is required"});
    };
    let Some(route) = state.registry.find_discord_route(channel_id) else {
        return json!({
            "ok": false,
            "error": "這個頻道不在監控清單裡；系統只刪自己管理的頻道"
        });
    };
    if let Err(denied) =
        authorize_discord_channel_change(state, args, identity, readonly, &route, "刪除")
    {
        return denied;
    }
    if is_discord_intake_route(&route) {
        return json!({
            "ok": false,
            "error": format!(
                "「{}」是使用者跟你說話的入口，刪掉就聯絡不到你了，所以保留。其他主題頻道可以刪。",
                intake_display_name(&route)
            )
        });
    }
    let channel_name = route
        .channel_name
        .clone()
        .unwrap_or_else(|| channel_id.to_string());
    let caller_agent = personal_skill_scope(state, args, identity, readonly);

    let token = args
        .get("confirmToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(token) = token else {
        let issued = state.stage_discord_channel_delete(channel_id, caller_agent.clone());
        return json!({
            "ok": true,
            "needsConfirm": true,
            "confirmToken": issued,
            "channelId": channel_id,
            "name": channel_name,
            "message": format!(
                "刪除 #{channel_name} 會連同頻道裡的所有訊息一起消失，而且救不回來。\
                 請在對話中把頻道名稱複述給使用者、問他確定要刪嗎；他回覆同意之後，\
                 帶著這組 confirmToken 再呼叫一次才會真的刪除（10 分鐘內有效）。"
            ),
        });
    };

    let pending = match state.pending_discord_channel_delete(token, channel_id) {
        Ok(pending) => pending,
        Err(err) => return json!({"ok": false, "error": err}),
    };
    if let Some(agent_id) = pending.agent_id.as_deref() {
        let confirmed_in_chat = state
            .last_user_event_ms_for_agent(agent_id)
            .map(|ts| ts > pending.requested_at_ms)
            .unwrap_or(false);
        if !confirmed_in_chat {
            return json!({
                "ok": false,
                "needsConfirm": true,
                "confirmToken": token,
                "channelId": channel_id,
                "name": channel_name,
                "error": format!(
                    "還沒看到使用者的回覆。請先在對話中問他「確定要刪除 #{channel_name} 嗎？\
                     裡面的訊息會一起消失」，等他回覆同意，再帶同一組 confirmToken 呼叫一次。"
                ),
            });
        }
    }

    match state.delete_discord_channel(channel_id) {
        Ok(()) => {
            state.consume_discord_channel_delete(token);
            let unrouted = state.registry.remove_discord_route(channel_id);
            state.record_system_event(format!(
                "Discord 頻道刪除（使用者二度確認）：{channel_name}（{channel_id}）"
            ));
            json!({
                "ok": true,
                "deleted": true,
                "channelId": channel_id,
                "name": channel_name,
                "routeRemoved": unrouted,
            })
        }
        Err(err) => json!({"ok": false, "error": err}),
    }
}

/// 列出目前被監控的頻道。平台使用者只看得到綁在自己身上的。
fn handle_list_discord_channels(
    state: &AppState,
    args: &Value,
    identity: Option<&str>,
    readonly: bool,
) -> Value {
    if let Some(result) = mcp_call_via_server("list_discord_channels", args) {
        return result;
    }
    let routes = state.registry.list_discord_routes();
    let (routes, scope) = match discord_channel_caller(state, args, identity, readonly) {
        ChannelCaller::DiscordUser(user_id) => (
            routes
                .into_iter()
                .filter(|route| route.user_id.as_deref() == Some(user_id.as_str()))
                .collect::<Vec<_>>(),
            format!("discord_user_{user_id}"),
        ),
        ChannelCaller::Foreign(agent_id) => {
            return json!({
                "ok": false,
                "error": format!("Discord 頻道監控只適用於 Discord 使用者（呼叫者是 {agent_id}）")
            });
        }
        ChannelCaller::Unrestricted => (routes, String::from("all")),
    };
    json!({"ok": true, "scope": scope, "count": routes.len(), "channels": routes})
}

/// 列出 DM 配對請求與已核可名單。未給 `platform` → Discord 與 Telegram 兩庫都列；
/// 給了就只列該平台（同 `pairing_store_for` 的選庫規則）。每筆都帶 `platform` 欄位，
/// 核可／撤銷時要原樣傳回。
fn handle_list_discord_pairings(state: &AppState, args: &Value) -> Value {
    let now = pairing_now_ms();
    let requested = args
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let platforms: Vec<&str> = match requested {
        Some(value) if value.eq_ignore_ascii_case("telegram") => vec!["telegram"],
        Some(_) => vec!["discord"],
        None => vec!["discord", "telegram"],
    };
    let mut pending = Vec::new();
    let mut approved = Vec::new();
    for platform in platforms {
        let store = pairing_store_for(state, &json!({"platform": platform}));
        pending.extend(tag_pairing_platform(store.list_pending(now), platform));
        approved.extend(tag_pairing_platform(store.list_approved(), platform));
    }
    json!({
        "ok": true,
        "pending": pending,
        "approved": approved,
    })
}

/// 把配對紀錄轉成 JSON 並加上 `platform` 欄位。
fn tag_pairing_platform<T: serde::Serialize>(items: Vec<T>, platform: &str) -> Vec<Value> {
    items
        .into_iter()
        .filter_map(|item| serde_json::to_value(item).ok())
        .map(|mut value| {
            if let Some(object) = value.as_object_mut() {
                object.insert(String::from("platform"), json!(platform));
            }
            value
        })
        .collect()
}

/// 依 `platform` 參數選配對庫：`"telegram"` → telegram_pairing.json，其餘（預設 discord）→ discord_pairing.json。
fn pairing_store_for(state: &AppState, args: &Value) -> crate::discord_pairing::PairingStore {
    let platform = args
        .get("platform")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("discord");
    if platform.eq_ignore_ascii_case("telegram") {
        crate::discord_pairing::PairingStore::new_telegram(state.config.data_dir.clone())
    } else {
        crate::discord_pairing::PairingStore::new(state.config.data_dir.clone())
    }
}

/// 核可一個 DM 配對碼，讓該使用者可私訊管家。`platform`（可選，預設 discord）決定對哪個配對庫。
fn handle_approve_discord_pairing(state: &AppState, args: &Value) -> Value {
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(code) = code else {
        return json!({"ok": false, "error": "missing required field: code"});
    };
    let store = pairing_store_for(state, args);
    match store.approve_code(code, pairing_now_ms()) {
        Ok(Some(user)) => json!({"ok": true, "approved": user}),
        Ok(None) => json!({"ok": false, "error": "invalid or expired pairing code"}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

/// 撤銷某使用者的 DM 授權。`platform`（可選，預設 discord）決定對哪個配對庫。
fn handle_revoke_discord_pairing(state: &AppState, args: &Value) -> Value {
    let user_id = args
        .get("userId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(user_id) = user_id else {
        return json!({"ok": false, "error": "missing required field: userId"});
    };
    let store = pairing_store_for(state, args);
    match store.revoke(user_id) {
        Ok(true) => json!({"ok": true, "revoked": user_id}),
        Ok(false) => json!({"ok": false, "error": "user was not in the approved list"}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

/// 列出待核可的網頁成員配對請求 + 已核可的成員（不外洩 token，只給暱稱/id/碼）。
fn handle_list_web_pairings(state: &AppState) -> Value {
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    let now = pairing_now_ms();
    let pending: Vec<Value> = store
        .list_pending(now)
        .into_iter()
        .map(|p| json!({"code": p.code, "memberId": p.member_id, "displayName": p.display_name}))
        .collect();
    let approved: Vec<Value> = store
        .list_approved()
        .into_iter()
        .map(|m| json!({"memberId": m.member_id, "displayName": m.display_name}))
        .collect();
    json!({"ok": true, "pending": pending, "approved": approved})
}

/// 核可一個網頁成員配對碼：pending→approved，順手備妥其 session 並鑄出 principal
/// （touch `web:<member_id>` 記憶一次），讓該成員一進站就對到自己的隔離記憶。
fn handle_approve_web_pairing(state: &AppState, args: &Value) -> Value {
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(code) = code else {
        return json!({"ok": false, "error": "missing required field: code"});
    };
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    match store.approve_code(code, pairing_now_ms()) {
        Ok(Some(member)) => {
            state.registry.ensure_web_user_session(
                &member.member_id,
                &member.display_name,
                crate::model::Provider::Claude,
            );
            if let Some(key) = crate::memory_runtime::identity_key_for_agent(
                &crate::web_pairing::web_user_agent_id(&member.member_id),
            ) {
                let _ = state.memory_for_identity(&key);
            }
            json!({"ok": true, "approved": {"memberId": member.member_id, "displayName": member.display_name}})
        }
        Ok(None) => json!({"ok": false, "error": "invalid or expired pairing code"}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

/// 撤銷某網頁成員的授權（其 token 立即失效；session 保留以存脈絡，僅擋新請求）。
fn handle_revoke_web_pairing(state: &AppState, args: &Value) -> Value {
    let member_id = args
        .get("memberId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(member_id) = member_id else {
        return json!({"ok": false, "error": "missing required field: memberId"});
    };
    let store = crate::web_pairing::WebMemberStore::new(state.config.data_dir.clone());
    match store.revoke(member_id) {
        Ok(true) => json!({"ok": true, "revoked": member_id}),
        Ok(false) => json!({"ok": false, "error": "member was not in the approved list"}),
        Err(err) => json!({"ok": false, "error": err.to_string()}),
    }
}

/// 發一則通知到擁有者的 Telegram DM。target chat 由 env `CLITALK_OWNER_TELEGRAM_CHAT` 設定、
/// token 走 .env `TELEGRAM_BOT_TOKEN`。未設定 chat 或 token → `{ok:false}`。錯誤訊息不含 token/url。
fn handle_notify_owner(args: &Value) -> Value {
    use crate::platform::PlatformAdapter;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(content) = content else {
        return json!({"ok": false, "error": "missing required field: content"});
    };
    let Some(chat) = crate::runtime_env::var("CLITALK_OWNER_TELEGRAM_CHAT") else {
        return json!({"ok": false, "error": "owner telegram not configured (set CLITALK_OWNER_TELEGRAM_CHAT)"});
    };
    let Some(token) = crate::telegram_adapter::resolve_telegram_token() else {
        return json!({"ok": false, "error": "telegram bot token not configured"});
    };
    let adapter = crate::telegram_adapter::TelegramAdapter::new(Some(token));
    match adapter.send(&chat, content, None) {
        Ok(result) => json!({"ok": true, "messageId": result.message_id}),
        Err(err) => json!({"ok": false, "error": format!("telegram send failed: {err}")}),
    }
}

fn pairing_now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default()
}

/// `discord_recent_events` MCP 工具。
/// 預設 limit=50、最大 200；可選的 `channelId` 過濾器。
fn handle_discord_recent_events(state: &AppState, args: &Value) -> Value {
    if let Some(result) = mcp_call_via_server("discord_recent_events", args) {
        return result;
    }
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map(|value| value.min(200) as usize)
        .unwrap_or(50);
    let channel_id = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let events = state.discord_telemetry().recent(limit, channel_id);
    json!({"ok": true, "events": events})
}

const DISCORD_MESSAGE_MAX_CHARS: usize = 2000;

/// `send_discord_message` MCP 工具。
///
/// 嚴格驗證：
/// - `channelId` 必填
/// - `content` 不可空白、不可 >2000 字
/// - Discord runtime 必須已連線（有註冊 send hook）
/// 任一不過 → `{ok:false, error}`；成功 → `{ok:true, messageId?}`，
/// 並同時記一筆 `OutgoingMessage` 事件進 telemetry。
fn handle_send_discord_message(state: &AppState, args: &Value) -> Value {
    if let Some(result) = mcp_call_via_server("send_discord_message", args) {
        return result;
    }
    let Some(channel_id) = args
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return json!({"ok": false, "error": "channelId is required"});
    };
    let Some(content) = args.get("content").and_then(Value::as_str) else {
        return json!({"ok": false, "error": "content is empty"});
    };
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return json!({"ok": false, "error": "content is empty"});
    }
    if trimmed.chars().count() > DISCORD_MESSAGE_MAX_CHARS {
        return json!({"ok": false, "error": "content exceeds 2000 characters"});
    }
    let attachments: Vec<String> = args
        .get("attachments")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|value| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let attachment_count = attachments.len();
    match state.send_to_discord_channel_with_attachments(channel_id, trimmed, attachments) {
        Ok(message_id) => {
            let summary: String = if attachment_count > 0 {
                format!(
                    "{} [+{attachment_count} 附件]",
                    trimmed.chars().take(80).collect::<String>()
                )
            } else {
                trimmed.chars().take(80).collect()
            };
            let mut event = crate::discord_telemetry::DiscordEvent::new(
                crate::discord_telemetry::DiscordEventKind::OutgoingMessage,
                summary,
            )
            .with_channel(channel_id.to_string());
            if let Some(id) = message_id.clone() {
                event = event.with_message(id);
            }
            state.discord_telemetry().record(event);
            match message_id {
                Some(id) => json!({"ok": true, "messageId": id}),
                None => json!({"ok": true}),
            }
        }
        Err(err) => json!({"ok": false, "error": err}),
    }
}

fn wait_permission_response(
    state: &AppState,
    request_id: &str,
    timeout_value: Option<&Value>,
) -> Value {
    let timeout_secs = timeout_value
        .and_then(Value::as_u64)
        .unwrap_or(300)
        .clamp(1, 1800);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(timeout_secs) {
        if let Some(request) = state.ui_request_by_id(request_id) {
            if request.status == "resolved" {
                let response = request.response.clone().unwrap_or_default();
                let approved = matches!(
                    response.to_ascii_lowercase().as_str(),
                    "approve" | "allow" | "yes" | "ok" | "允許" | "同意"
                );
                return json!({
                    "ok": approved,
                    "request": request,
                    "response": response,
                    "approved": approved,
                    "denied": !approved,
                });
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    json!({
        "ok": false,
        "error": "permission request timed out",
        "requestId": request_id,
    })
}

fn ask_permission_via_server(args: &Value) -> Option<Value> {
    let api_url = std::env::var("CLITALK_API_URL").ok()?;
    let token = std::env::var("CLITALK_AUTH_TOKEN").ok().unwrap_or_default();
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("Permission request");
    let message = args
        .get("message")
        .or_else(|| args.get("reason"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| args.to_string());
    let options = args
        .get("options")
        .cloned()
        .unwrap_or_else(|| json!(["approve", "deny"]));
    let created = http_command(
        &api_url,
        &token,
        &json!({
            "kind": "ui.request",
            "payload": {
                "kind": "permission",
                "title": title,
                "message": message,
                "options": options,
            }
        }),
    )
    .ok()?;
    let request_id = created["request"]["id"].as_str()?.to_string();
    let timeout_secs = args
        .get("timeoutSeconds")
        .and_then(Value::as_u64)
        .unwrap_or(300)
        .clamp(1, 1800);
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(timeout_secs) {
        let queried = http_command(
            &api_url,
            &token,
            &json!({"kind":"query","resource":"uiRequests"}),
        )
        .ok()?;
        let found = queried["data"].as_array().and_then(|items| {
            items
                .iter()
                .find(|item| item["id"].as_str() == Some(request_id.as_str()))
        });
        if let Some(request) = found.filter(|request| request["status"] == "resolved") {
            let response = request["response"].as_str().unwrap_or_default().to_string();
            let approved = matches!(
                response.to_ascii_lowercase().as_str(),
                "approve" | "allow" | "yes" | "ok" | "允許" | "同意"
            );
            return Some(json!({
                "ok": approved,
                "request": request,
                "response": response,
                "approved": approved,
                "denied": !approved,
            }));
        }
        thread::sleep(Duration::from_millis(250));
    }
    Some(json!({
        "ok": false,
        "error": "permission request timed out",
        "requestId": request_id,
    }))
}

fn protocol_call_via_server(kind: &str, payload: Value) -> Option<Value> {
    protocol_call_via_server_with_timeout(kind, payload, Duration::from_secs(10))
}

fn protocol_call_via_server_with_timeout(
    kind: &str,
    payload: Value,
    read_timeout: Duration,
) -> Option<Value> {
    let api_url = std::env::var("CLITALK_API_URL").ok()?;
    let token = std::env::var("CLITALK_AUTH_TOKEN").ok().unwrap_or_default();
    http_command_with_timeout(
        &api_url,
        &token,
        &json!({
            "kind": kind,
            "payload": payload,
            "confirm": true,
        }),
        read_timeout,
    )
    .ok()
}

fn mcp_call_via_server(tool: &str, args: &Value) -> Option<Value> {
    let mut payload = json!({
        "tool": tool,
        "args": args.clone(),
    });
    if let Ok(identity) = std::env::var("CLITALK_MCP_IDENTITY") {
        let identity = identity.trim();
        if !identity.is_empty() {
            payload["identity"] = json!(identity);
        }
    }
    if let Ok(session) = std::env::var("CLITALK_MCP_SESSION") {
        let session = session.trim();
        if !session.is_empty() {
            payload["session"] = json!(session);
        }
    }
    if std::env::var("CLITALK_MCP_READONLY").is_ok_and(|v| v.trim() == "1") {
        payload["readonly"] = json!(true);
    }
    let response =
        protocol_call_via_server_with_timeout("mcp.call", payload, Duration::from_secs(1200))?;
    Some(
        response
            .get("result")
            .cloned()
            .unwrap_or_else(|| response.clone()),
    )
}

fn http_command(api_url: &str, token: &str, body: &Value) -> std::io::Result<Value> {
    http_command_with_timeout(api_url, token, body, Duration::from_secs(10))
}

fn http_command_with_timeout(
    api_url: &str,
    token: &str,
    body: &Value,
    read_timeout: Duration,
) -> std::io::Result<Value> {
    let (host, port) = parse_local_http_url(api_url)?;
    let payload = body.to_string();
    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_read_timeout(Some(read_timeout))?;
    stream.write_all(
        format!(
            "POST /api/command HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nx-clitalk-token: {}\r\nConnection: close\r\n\r\n{}",
            payload.as_bytes().len(),
            token,
            payload
        )
        .as_bytes(),
    )?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw)?;
    let Some((head, body)) = raw.split_once("\r\n\r\n") else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid HTTP response",
        ));
    };
    let is_200 = head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200");
    let status_line = head.lines().next().unwrap_or("HTTP error");
    classify_http_response(is_200, status_line, body)
}

/// 把 HTTP 回應分類成「協定回應」或「傳輸失敗」（純函式）。
///
/// - 200：body 必須是合法 JSON，否則回 `Err`。
/// - 非 200 但 body 是帶布林 `ok` 欄位的 JSON 物件＝協定信封，回 `Ok`（400／403 一視同仁）。
/// - 其餘非 200（5xx、body 無法解析、或非協定信封）回 `Err`（傳輸失敗）。
fn classify_http_response(is_200: bool, status_line: &str, body: &str) -> std::io::Result<Value> {
    let parsed = serde_json::from_str::<Value>(body);
    if is_200 {
        return parsed.map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err));
    }
    if let Ok(value) = &parsed {
        if value.get("ok").and_then(Value::as_bool).is_some() {
            return Ok(parsed.expect("just matched Ok"));
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        status_line.to_string(),
    ))
}

fn parse_local_http_url(url: &str) -> std::io::Result<(String, u16)> {
    let without_scheme = url.strip_prefix("http://").ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "only http:// URLs are supported",
        )
    })?;
    let host_port = without_scheme.split('/').next().unwrap_or(without_scheme);
    let Some((host, port)) = host_port.rsplit_once(':') else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "URL must include a port",
        ));
    };
    let port = port.parse::<u16>().map_err(|err| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid port: {err}"),
        )
    })?;
    Ok((host.to_string(), port))
}

/// MCP 檔案工具的沙箱根：`<data_dir>/agents`（agent 自己的 workspace 樹）；沒有 data_dir 時為 `None`。
fn mcp_sandbox_root(state: &AppState) -> Option<PathBuf> {
    let data_dir = state.config.data_dir.as_ref()?;
    let agents = data_dir.join("agents");
    let _ = fs::create_dir_all(&agents);
    agents.canonicalize().ok()
}

fn mcp_in_sandbox(state: &AppState, candidate: &std::path::Path) -> bool {
    mcp_sandbox_root(state)
        .map(|root| path_contains(&root, candidate))
        .unwrap_or(false)
}

fn mcp_existing_path(state: &AppState, path: &PathBuf) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err(String::from("file path is required"));
    }
    if !path.is_absolute() {
        return Err(String::from("file path must be absolute"));
    }
    let candidate = path
        .canonicalize()
        .map_err(|_| String::from("file path not found"))?;
    if mcp_in_sandbox(state, &candidate) {
        Ok(candidate)
    } else {
        Err(String::from(
            "file access denied: path is outside the agent workspace",
        ))
    }
}

fn mcp_writable_path(state: &AppState, path: &PathBuf) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() {
        return Err(String::from("file path is required"));
    }
    if !path.is_absolute() {
        return Err(String::from("file path must be absolute"));
    }
    if path.exists() {
        return mcp_existing_path(state, path);
    }
    let ancestor =
        first_existing_ancestor(path).ok_or_else(|| String::from("file parent path not found"))?;
    let canonical_ancestor = ancestor
        .canonicalize()
        .map_err(|_| String::from("file parent path not found"))?;
    let rest = path
        .strip_prefix(ancestor)
        .map_err(|_| String::from("file path is not writable"))?;
    let candidate = lexical_normalize(canonical_ancestor.join(rest));
    if mcp_in_sandbox(state, &candidate) {
        Ok(candidate)
    } else {
        Err(String::from(
            "file access denied: path is outside the agent workspace",
        ))
    }
}

fn first_existing_ancestor(path: &PathBuf) -> Option<&std::path::Path> {
    let mut current = path.parent();
    while let Some(candidate) = current {
        if candidate.exists() {
            return Some(candidate);
        }
        current = candidate.parent();
    }
    None
}

fn path_contains(root: &std::path::Path, candidate: &std::path::Path) -> bool {
    let root = path_key(root);
    let candidate = path_key(candidate);
    candidate == root || candidate.starts_with(&format!("{root}\\"))
}

fn path_key(path: &std::path::Path) -> String {
    path.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_ascii_lowercase()
}

fn lexical_normalize(path: PathBuf) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn mcp_list_directory(path: PathBuf) -> std::io::Result<Vec<Value>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(path)?.take(500) {
        let entry = entry?;
        let metadata = entry.metadata()?;
        entries.push(json!({
            "name": entry.file_name().to_string_lossy(),
            "path": entry.path().display().to_string(),
            "kind": if metadata.is_dir() { "directory" } else { "file" },
            "size": if metadata.is_file() { metadata.len() } else { 0 },
        }));
    }
    entries.sort_by(|left, right| {
        left["kind"]
            .as_str()
            .unwrap_or_default()
            .cmp(right["kind"].as_str().unwrap_or_default())
            .then_with(|| {
                left["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .cmp(
                        &right["name"]
                            .as_str()
                            .unwrap_or_default()
                            .to_ascii_lowercase(),
                    )
            })
    });
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    #[test]
    fn typed_tools_declare_their_argument_types() {
        let rate = super::input_schema_for("rate_memory");
        assert_eq!(rate["properties"]["helpful"]["type"], "boolean");
        assert_eq!(rate["properties"]["id"]["type"], "string");
        assert_eq!(rate["required"], json!(["id", "helpful"]));

        for tool in ["search_memory", "semantic_memory", "recall_memory"] {
            let schema = super::input_schema_for(tool);
            assert_eq!(
                schema["properties"]["limit"]["type"], "integer",
                "{tool} 的 limit 必須宣告成整數"
            );
            assert_eq!(schema["required"], json!(["query"]), "{tool} 必填 query");
        }

        let fallback = super::input_schema_for("list_sessions");
        assert_eq!(fallback["additionalProperties"], json!(true));
        assert_eq!(fallback["properties"], json!({}));
    }

    use crate::config::RuntimeConfig;
    use crate::memory_store::MemoryStore;
    use crate::model::TaskKind;
    use crate::registry::CreateTask;
    use crate::state::AppState;

    use serde_json::Value;

    use super::{
        FACTORY_JOB_NOT_FOUND, McpCall, classify_http_response, handle_mcp_call,
        handle_mcp_call_with_identity, list_mcp_tools,
    };

    #[test]
    fn classify_200_ok_envelope_passes_through() {
        let out =
            classify_http_response(true, "HTTP/1.1 200 OK", r#"{"ok":true,"result":{"x":1}}"#)
                .expect("200 應視為成功");
        assert_eq!(out["ok"], true);
        assert_eq!(out["result"]["x"], 1);
    }

    #[test]
    fn classify_400_business_error_envelope_passes_through_not_transport_failure() {
        let body = r#"{"ok":false,"result":{"ok":false,"error":"護欄【回合數不足】"}}"#;
        let out = classify_http_response(false, "HTTP/1.1 400 Bad Request", body)
            .expect("帶協定信封的 400 應被當成有效回應");
        assert_eq!(out["ok"], false);
        assert_eq!(out["result"]["error"], "護欄【回合數不足】");
    }

    #[test]
    fn classify_403_json_envelope_passes_through() {
        let out = classify_http_response(false, "HTTP/1.1 403 Forbidden", r#"{"ok":false}"#)
            .expect("帶信封的 403 應上傳 body");
        assert_eq!(out["ok"], false);
    }

    #[test]
    fn classify_non200_non_envelope_json_is_transport_failure() {
        let err = classify_http_response(false, "HTTP/1.1 400 Bad Request", r#"{"foo":"bar"}"#)
            .expect_err("沒有 ok 欄位不算協定信封");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn classify_5xx_plaintext_is_transport_failure() {
        let err = classify_http_response(false, "HTTP/1.1 502 Bad Gateway", "upstream down")
            .expect_err("5xx 純文字應為傳輸失敗");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn classify_200_garbage_body_is_data_error() {
        let err = classify_http_response(true, "HTTP/1.1 200 OK", "not json at all")
            .expect_err("200 亂碼 body 應為資料錯誤");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn approve_pairing_routes_to_the_platform_store_b34_blocker() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-pair-b34-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let tg = crate::discord_pairing::PairingStore::new_telegram(Some(dir.clone()));
        let code = match tg
            .request_code("tg_user_1", "AlphaUser", now_ms)
            .expect("request")
        {
            crate::discord_pairing::RequestOutcome::Issued { code } => code,
            other => panic!("expected Issued, got {other:?}"),
        };
        assert!(!tg.is_approved("tg_user_1"));

        let wrong = super::handle_approve_discord_pairing(&state, &json!({"code": code}));
        assert_eq!(wrong["ok"], false, "discord 庫不該有 telegram 的碼");
        assert!(!tg.is_approved("tg_user_1"));

        let ok = super::handle_approve_discord_pairing(
            &state,
            &json!({"code": code, "platform": "telegram"}),
        );
        assert_eq!(ok["ok"], true, "platform=telegram 應核可成功");
        assert!(
            crate::discord_pairing::PairingStore::new_telegram(Some(dir.clone()))
                .is_approved("tg_user_1"),
            "被核可者必須能進來"
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn list_pairings_covers_both_platforms_and_tags_each_entry() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-pair-list-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        let now_ms = super::pairing_now_ms();
        let tg = crate::discord_pairing::PairingStore::new_telegram(Some(dir.clone()));
        tg.request_code("tg_fake_501", "BetaUser", now_ms)
            .expect("telegram request");
        let dc = crate::discord_pairing::PairingStore::new(Some(dir.clone()));
        dc.request_code("dc_fake_902", "GammaUser", now_ms)
            .expect("discord request");

        let all = super::handle_list_discord_pairings(&state, &json!({}));
        assert_eq!(all["ok"], true);
        let pending = all["pending"].as_array().expect("pending array");
        assert_eq!(pending.len(), 2, "預設應列出兩個平台");
        let tg_entry = pending
            .iter()
            .find(|entry| entry["userId"] == "tg_fake_501")
            .expect("telegram 請求要出現在預設清單");
        assert_eq!(tg_entry["platform"], "telegram");
        let dc_entry = pending
            .iter()
            .find(|entry| entry["userId"] == "dc_fake_902")
            .expect("discord 請求要出現在預設清單");
        assert_eq!(dc_entry["platform"], "discord");
        assert!(
            all["approved"]
                .as_array()
                .expect("approved array")
                .is_empty()
        );

        let only_tg = super::handle_list_discord_pairings(&state, &json!({"platform": "telegram"}));
        assert_eq!(only_tg["ok"], true);
        let pending = only_tg["pending"].as_array().expect("pending array");
        assert_eq!(pending.len(), 1, "platform=telegram 只回 Telegram");
        assert!(pending.iter().all(|entry| entry["platform"] == "telegram"));
        assert_eq!(pending[0]["userId"], "tg_fake_501");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn approve_web_pairing_creates_session_and_mints_principal() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-web-pair-mcp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.database_url = Some(String::new());
        let state = AppState::new(config);

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let store = crate::web_pairing::WebMemberStore::new(Some(dir.clone()));
        let pending = match store.request_code("小安", now_ms).expect("request") {
            crate::web_pairing::WebRequestOutcome::Issued(p) => p,
            other => panic!("expected Issued, got {other:?}"),
        };

        let wrong = super::handle_approve_web_pairing(&state, &json!({"code": "ZZZZZZZZ"}));
        assert_eq!(wrong["ok"], false);

        let ok = super::handle_approve_web_pairing(&state, &json!({"code": pending.code}));
        assert_eq!(ok["ok"], true, "approve should succeed: {ok}");
        assert_eq!(ok["approved"]["memberId"], pending.member_id);

        let agent_id = crate::web_pairing::web_user_agent_id(&pending.member_id);
        let has_session = state
            .registry
            .list_sessions(false)
            .into_iter()
            .any(|s| s.root_agent_id.as_deref() == Some(agent_id.as_str()));
        assert!(has_session, "web member session must exist after approve");

        if let Some(db) = state.memory_db.as_ref() {
            let key = crate::memory_runtime::identity_key_for_agent(&agent_id).unwrap();
            assert!(
                crate::memory_runtime::principal_for_identity(db, &key).is_some(),
                "principal for web:<id> must be minted"
            );
        }

        let revoked =
            super::handle_revoke_web_pairing(&state, &json!({"memberId": pending.member_id}));
        assert_eq!(revoked["ok"], true);
        assert!(store.approved_member_by_token(&pending.token).is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn mcp_complete_task_route_prefixes_summary_and_records_gate_event_when_edited_unverified() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("改東西但沒驗證"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        state
            .registry
            .append_task_evidence(&task.id, vec![String::from("Edit:src/lib.rs")]);

        let result = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("complete_task"),
                args: json!({"taskId": task.id, "summary": "改好了"}),
            },
        );

        assert_eq!(result["ok"], true);
        let summary = result["task"]["summary"].as_str().expect("summary string");
        assert!(
            summary.starts_with("⚠️ 未偵測到驗證動作（有改動但沒有跑測試/建置/讀回檢查）\n"),
            "summary should be prefixed with the warning marker, got: {summary}"
        );
        assert!(
            summary.contains("改好了"),
            "original summary preserved after the prefix"
        );

        let events = state.events_json();
        assert!(
            events.contains("⚠️ 任務「改東西但沒驗證」宣稱完成但未偵測到驗證動作"),
            "a system event must be recorded for the MCP complete_task route: {events}"
        );
    }

    #[test]
    fn mcp_complete_task_route_leaves_summary_untouched_when_verified() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("改東西且有驗證"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");
        state.registry.append_task_evidence(
            &task.id,
            vec![
                String::from("Edit:src/lib.rs"),
                String::from("Bash:cargo test"),
            ],
        );

        let result = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("complete_task"),
                args: json!({"taskId": task.id, "summary": "改好了，測試也過了"}),
            },
        );

        assert_eq!(result["ok"], true);
        assert_eq!(
            result["task"]["summary"].as_str(),
            Some("改好了，測試也過了"),
            "verified completion must not get the warning prefix"
        );
        assert!(
            !state.events_json().contains("宣稱完成但未偵測到驗證動作"),
            "no gate event should fire when verified"
        );
    }

    #[test]
    fn handles_core_mcp_calls() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "list_tasks")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "set_task_status")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "system_status")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "archive_session")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "schedule_backend_rebuild_restart")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "search_memory")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "recall_memory")
        );
        assert!(
            list_mcp_tools()
                .iter()
                .any(|tool| tool.name == "locate_term")
        );

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("permission_policy"),
                args: json!({}),
            },
        );
        assert_eq!(response["ok"], true);
    }

    #[test]
    fn readonly_context_skips_memory_writes_but_allows_reads() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-mcp-readonly-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        let blocked = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("save_memory"),
                args: json!({"text": "should not persist"}),
            },
            None,
            true,
        );
        assert_eq!(blocked["ok"], true);
        assert_eq!(blocked["skipped"], true);

        let blocked_rate = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("rate_memory"),
                args: json!({"id": "x", "helpful": true}),
            },
            None,
            true,
        );
        assert_eq!(blocked_rate["skipped"], true);

        let saved = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("save_memory"),
                args: json!({"text": "persist me"}),
            },
            None,
            false,
        );
        assert_eq!(saved["ok"], true);
        assert!(saved.get("skipped").is_none());

        let read = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("search_memory"),
                args: json!({"query": "persist"}),
            },
            None,
            true,
        );
        assert_eq!(read["ok"], true);
        assert!(read.get("skipped").is_none());

        let _ = std::fs::remove_dir_all(dir);
    }

    /// manage_skill create 預設 Agent；帶可信 _caller_session 且該 session 有 /learn 授權 → User，
    /// 授權一次性（下一次 create 回歸 Agent）。
    #[test]
    fn manage_skill_create_origin_agent_by_default_and_user_with_learn_grant() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let created = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({"action": "create", "name": "auto-skill", "content": "body"}),
            },
        );
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(created["skill"]["createdBy"], "agent");

        crate::skill_learn::arm_learn_grant(&state, "sess_learn", super::pairing_now_ms());
        let learned = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({
                    "action": "create",
                    "name": "learned-skill",
                    "content": "body",
                    "_caller_session": "sess_learn",
                }),
            },
        );
        assert_eq!(learned["ok"], true, "{learned}");
        assert_eq!(learned["skill"]["createdBy"], "user");

        let after = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({
                    "action": "create",
                    "name": "second-skill",
                    "content": "body",
                    "_caller_session": "sess_learn",
                }),
            },
        );
        assert_eq!(after["skill"]["createdBy"], "agent");

        crate::skill_learn::arm_learn_grant(&state, "sess_other", super::pairing_now_ms());
        let forged = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({
                    "action": "create",
                    "name": "forged-skill",
                    "content": "body",
                    "_caller_session": "sess_unrelated",
                }),
            },
        );
        assert_eq!(forged["skill"]["createdBy"], "agent");
    }

    /// 測試輔助：以某個平台使用者身分呼叫工具。
    fn as_platform_user(
        state: &AppState,
        identity: &str,
        tool: &str,
        args: serde_json::Value,
    ) -> serde_json::Value {
        handle_mcp_call_with_identity(
            state,
            McpCall {
                tool: String::from(tool),
                args,
            },
            Some(identity),
            false,
        )
    }

    /// 平台使用者在 args 裡自帶 `ownerAgentId` 指向別人 → 技能仍落在自己的個人空間，且造不出共用技能。
    #[test]
    fn platform_user_manage_skill_is_forced_into_own_personal_space() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let created = as_platform_user(
            &state,
            "discord:100",
            "manage_skill",
            json!({
                "action": "create",
                "name": "pdf-export",
                "description": "HTML→PDF 的訣竅",
                "content": "用 headless chrome 印 PDF",
                "ownerAgentId": "discord_user_999",
                "owner_agent_id": null,
                "shared": true,
            }),
        );
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(created["scope"], "personal");
        assert_eq!(created["skill"]["ownerAgentId"], "discord_user_100");
        assert_eq!(created["skill"]["createdBy"], "agent");

        assert!(
            state
                .registry
                .enabled_imported_skills_for_agent(None)
                .is_empty()
        );
        assert!(
            state
                .registry
                .enabled_imported_skills_for_agent(Some("discord_user_999"))
                .is_empty()
        );
        let mine = state
            .registry
            .enabled_imported_skills_for_agent(Some("discord_user_100"));
        assert_eq!(mine.len(), 1);
        assert_eq!(mine[0].name, "pdf-export");
    }

    /// 平台使用者碰共用技能／別人的個人技能 → 一律拒絕，且 `list` 只看得到共用 ＋ 自己的。
    #[test]
    fn platform_user_cannot_touch_shared_or_foreign_skills() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let shared = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({"action": "create", "name": "house-rules", "content": "全家共用"}),
            },
        );
        assert_eq!(shared["ok"], true, "{shared}");
        let theirs = as_platform_user(
            &state,
            "discord:200",
            "manage_skill",
            json!({"action": "create", "name": "their-notes", "content": "別人的筆記"}),
        );
        assert_eq!(theirs["ok"], true, "{theirs}");
        assert_eq!(
            as_platform_user(
                &state,
                "discord:100",
                "manage_skill",
                json!({"action": "create", "name": "my-notes", "content": "我的筆記"}),
            )["ok"],
            true
        );

        for name in ["house-rules", "their-notes"] {
            let denied = as_platform_user(
                &state,
                "discord:100",
                "manage_skill",
                json!({"action": "update", "name": name, "content": "被竄改"}),
            );
            assert_eq!(denied["ok"], false, "{name}: {denied}");
            assert!(
                denied["error"].as_str().unwrap_or("").contains("不屬於你"),
                "{name}: {denied}"
            );
            assert_ne!(
                state.registry.find_imported_skill(name).unwrap().content,
                "被竄改"
            );
        }

        for action in ["remove", "pin", "archive", "restore"] {
            let denied = as_platform_user(
                &state,
                "discord:100",
                "manage_skill",
                json!({"action": action, "name": "their-notes"}),
            );
            assert_eq!(denied["ok"], false, "{action}: {denied}");
            assert!(
                denied["error"].as_str().unwrap_or("").contains("不屬於你"),
                "{action}: {denied}"
            );
        }
        assert!(state.registry.find_imported_skill("their-notes").is_some());

        let listed = as_platform_user(
            &state,
            "discord:100",
            "manage_skill",
            json!({"action": "list"}),
        );
        let mut names: Vec<String> = listed["skills"]
            .as_array()
            .expect("skills array")
            .iter()
            .map(|skill| skill["name"].as_str().unwrap_or_default().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["house-rules", "my-notes"]);
    }

    /// owner（無平台身分）呼叫 manage_skill → 建立共用技能，每個 agent 都拿得到。
    #[test]
    fn owner_manage_skill_still_creates_shared_skill() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let created = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("manage_skill"),
                args: json!({"action": "create", "name": "shared-skill", "content": "body"}),
            },
        );
        assert_eq!(created["ok"], true, "{created}");
        assert_eq!(created["scope"], "shared");
        assert!(created["skill"]["ownerAgentId"].is_null(), "{created}");
        for viewer in [None, Some("discord_user_100"), Some("butler_default")] {
            let names: Vec<String> = state
                .registry
                .enabled_imported_skills_for_agent(viewer)
                .into_iter()
                .map(|skill| skill.name)
                .collect();
            assert_eq!(names, vec!["shared-skill"], "viewer={viewer:?}");
        }
    }

    /// `search_skills`：找得到共用技能與自己的個人技能，找不到別人的個人技能。
    #[test]
    fn search_skills_returns_shared_and_own_never_foreign() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        state.registry.replace_imported_skills(vec![
            crate::model::ImportedSkill {
                name: String::from("document-output"),
                description: String::from("把 HTML 轉成 PDF 交付"),
                content: String::from("步驟：用 headless chrome 印出 PDF，交付前先開來看"),
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("my-pdf-notes"),
                description: String::from("我自己的 PDF 筆記"),
                content: String::from("字型要先裝好，不然中文會變豆腐"),
                owner_agent_id: Some(String::from("discord_user_100")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
            crate::model::ImportedSkill {
                name: String::from("their-pdf-notes"),
                description: String::from("別人的 PDF 筆記"),
                content: String::from("別人的私房 PDF 訣竅"),
                owner_agent_id: Some(String::from("discord_user_200")),
                created_by: crate::model::SkillOrigin::Agent,
                ..Default::default()
            },
        ]);

        let found = as_platform_user(
            &state,
            "discord:100",
            "search_skills",
            json!({"query": "PDF"}),
        );
        assert_eq!(found["ok"], true, "{found}");
        let names: Vec<String> = found["skills"]
            .as_array()
            .expect("skills array")
            .iter()
            .map(|skill| skill["name"].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(names.contains(&String::from("document-output")), "{found}");
        assert!(names.contains(&String::from("my-pdf-notes")), "{found}");
        assert!(
            !names.contains(&String::from("their-pdf-notes")),
            "別人的個人技能不得出現在搜尋結果: {found}"
        );
        let hit = found["skills"]
            .as_array()
            .unwrap()
            .iter()
            .find(|skill| skill["name"] == "document-output")
            .expect("shared hit");
        assert!(
            hit["snippet"].as_str().unwrap_or_default().contains("PDF"),
            "{hit}"
        );
        assert_eq!(hit["personal"], false);

        let by_content = as_platform_user(
            &state,
            "discord:100",
            "search_skills",
            json!({"query": "豆腐"}),
        );
        let names: Vec<String> = by_content["skills"]
            .as_array()
            .expect("skills array")
            .iter()
            .map(|skill| skill["name"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(names, vec!["my-pdf-notes"], "{by_content}");

        let probe = as_platform_user(
            &state,
            "discord:100",
            "search_skills",
            json!({"query": "their-pdf-notes"}),
        );
        assert!(
            probe["skills"]
                .as_array()
                .expect("skills array")
                .iter()
                .all(|skill| skill["name"] != "their-pdf-notes"),
            "{probe}"
        );

        let owner_view = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("search_skills"),
                args: json!({"query": "PDF"}),
            },
        );
        let names: Vec<String> = owner_view["skills"]
            .as_array()
            .expect("skills array")
            .iter()
            .map(|skill| skill["name"].as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(names, vec!["document-output"], "{owner_view}");

        let missing = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("search_skills"),
                args: json!({}),
            },
        );
        assert_eq!(missing["ok"], false, "{missing}");
    }

    /// 政策邊界：平台使用者可用 manage_skill／search_skills，但 curate_skills 仍拒。
    #[test]
    fn skill_tools_platform_user_policy() {
        let names: Vec<String> = list_mcp_tools().into_iter().map(|t| t.name).collect();
        assert!(names.iter().any(|name| name == "search_skills"));
        let class = crate::caller_class::CallerClass::PlatformUser {
            platform: "discord".into(),
            id: "100".into(),
        };
        assert_eq!(
            crate::caller_class::decide("manage_skill", &class),
            crate::caller_class::Decision::Allow
        );
        assert_eq!(
            crate::caller_class::decide("search_skills", &class),
            crate::caller_class::Decision::Allow
        );
        assert!(matches!(
            crate::caller_class::decide("curate_skills", &class),
            crate::caller_class::Decision::Deny(_)
        ));
    }

    /// manage_skill 的 pin / archive / restore：pinned 擋 archive、archive 產生備份檔且可 restore、種子技能不可 archive。
    #[test]
    fn manage_skill_pin_archive_restore_flow() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-mcp-skill-archive-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        let call = |args: serde_json::Value| {
            handle_mcp_call(
                &state,
                McpCall {
                    tool: String::from("manage_skill"),
                    args,
                },
            )
        };

        let created = call(json!({"action": "create", "name": "flow-skill", "content": "KEEP ME"}));
        assert_eq!(created["ok"], true, "{created}");

        let pinned = call(json!({"action": "pin", "name": "flow-skill"}));
        assert_eq!(pinned["skill"]["pinned"], true);
        let refused = call(json!({"action": "archive", "name": "flow-skill"}));
        assert_eq!(refused["ok"], false);
        assert!(
            refused["error"].as_str().unwrap_or("").contains("pinned"),
            "{refused}"
        );

        let unpinned = call(json!({"action": "unpin", "name": "flow-skill"}));
        assert_eq!(unpinned["skill"]["pinned"], false);
        let archived = call(json!({"action": "archive", "name": "flow-skill"}));
        assert_eq!(archived["ok"], true, "{archived}");
        assert_eq!(archived["skill"]["state"], "archived");
        assert_eq!(archived["skill"]["enabled"], false);
        let backup_path = std::path::PathBuf::from(
            archived["backupPath"]
                .as_str()
                .expect("backup path present"),
        );
        assert!(backup_path.exists(), "backup file must exist");
        let backup_raw = std::fs::read_to_string(&backup_path).unwrap();
        assert!(backup_raw.contains("KEEP ME"));

        let restored = call(json!({"action": "restore", "name": "flow-skill"}));
        assert_eq!(restored["ok"], true, "{restored}");
        assert_eq!(restored["skill"]["state"], "active");
        assert_eq!(restored["skill"]["enabled"], true);

        crate::skill_defaults::seed_default_skills(&state.registry);
        let seed_name = crate::skill_defaults::default_skill_names()
            .first()
            .cloned()
            .expect("seed");
        let seed_refused = call(json!({"action": "archive", "name": seed_name}));
        assert_eq!(seed_refused["ok"], false, "{seed_refused}");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// manage_skill remove：pinned 的非種子技能不可刪，unpin 後才能刪。
    #[test]
    fn manage_skill_remove_refuses_pinned_skill_until_unpinned() {
        let state = AppState::new(RuntimeConfig::default());
        let call = |args: serde_json::Value| {
            handle_mcp_call(
                &state,
                McpCall {
                    tool: String::from("manage_skill"),
                    args,
                },
            )
        };

        let created = call(json!({
            "action": "create",
            "name": "tea-brewing",
            "content": "STEEP 3 MIN"
        }));
        assert_eq!(created["ok"], true, "{created}");
        let pinned = call(json!({"action": "pin", "name": "tea-brewing"}));
        assert_eq!(pinned["skill"]["pinned"], true, "{pinned}");

        let refused = call(json!({"action": "remove", "name": "tea-brewing"}));
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(
            refused["error"].as_str().unwrap_or("").contains("pinned"),
            "{refused}"
        );

        let unpinned = call(json!({"action": "unpin", "name": "tea-brewing"}));
        assert_eq!(unpinned["skill"]["pinned"], false, "{unpinned}");
        let removed = call(json!({"action": "remove", "name": "tea-brewing"}));
        assert_eq!(removed["ok"], true, "{removed}");
    }

    #[test]
    fn task_lifecycle_mcp_updates_status_and_records_completion_memory() {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-mcp-task-lifecycle-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let task = state
            .registry
            .create_task(CreateTask {
                butler_id: String::from("butler_default"),
                kind: TaskKind::Chore,
                title: String::from("MCP lifecycle"),
                description: String::new(),
                session_id: None,
                requested_by: None,
                requester_session_id: None,
                requester_agent_id: None,
            })
            .expect("task");

        let blocked = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("set_task_status"),
                args: json!({"taskId": task.id, "status": "blocked"}),
            },
        );
        assert_eq!(blocked["ok"], true);
        assert_eq!(blocked["task"]["status"], "blocked");

        let done = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("set_task_status"),
                args: json!({
                    "taskId": task.id,
                    "status": "done",
                    "summary": "finished through MCP",
                }),
            },
        );
        assert_eq!(done["ok"], true);
        assert_eq!(done["task"]["status"], "archived");
        let entries = MemoryStore::new(Some(dir.clone())).list().expect("memory");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].source.as_deref(),
            Some(format!("task:{}", task.id).as_str())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn system_status_mcp_returns_programmatic_overview() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("system_status"),
                args: json!({}),
            },
        );

        assert_eq!(response["ok"], true);
        assert_eq!(response["status"]["ok"], true);
        assert!(
            response["text"]
                .as_str()
                .unwrap()
                .contains("CliTalkAgent 狀態總覽")
        );
    }

    #[test]
    fn archive_session_mcp_call_archives_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session = state.registry.ensure_active_butler_session();

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("archive_session"),
                args: json!({"sessionId": session.id}),
            },
        );

        assert_eq!(response["ok"], true);
        assert_eq!(response["session"]["status"], "archived");
        assert!(response["session"]["archivedAt"].as_u64().is_some());

        let active_sessions: serde_json::Value =
            serde_json::from_str(&state.registry.list_sessions_json(false)).expect("sessions json");
        assert!(active_sessions.as_array().unwrap().is_empty());
    }

    fn make_checkpoint_test_session(state: &AppState) -> String {
        use crate::model::{Provider, SessionKind};
        use crate::registry::CreateSession;
        state
            .registry
            .create_session(CreateSession {
                name: String::from("checkpoint-test"),
                provider: Provider::Claude,
                kind: SessionKind::Butler,
                cwd: String::from("."),
                subsystem: None,
            })
            .id
    }

    #[test]
    fn checkpoint_session_rejects_when_disabled() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_enabled = false;
        let state = AppState::new(config);
        let session_id = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            100,
            std::time::Duration::from_secs(0),
            None,
        );

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"].as_str().unwrap().contains("功能已關閉"),
            "應點名功能關閉護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_rejects_missing_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": "does-not-exist"}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("session 不存在"),
            "應點名 session 不存在護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_rejects_no_caller_and_no_session_id() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("找不到呼叫者 session"),
            "應點名找不到呼叫者 session 護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_rejects_when_not_live() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session_id = make_checkpoint_test_session(&state);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("session 未活著"),
            "應點名 session 未活著護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_rejects_below_min_turns() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_min_turns = 30;
        let state = AppState::new(config);
        let session_id = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            5,
            std::time::Duration::from_secs(0),
            None,
        );

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"].as_str().unwrap().contains("回合數不足"),
            "應點名回合數不足護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_rejects_during_cooldown() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_min_turns = 1;
        config.checkpoint_cooldown_seconds = 3600;
        let state = AppState::new(config);
        let session_id = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            50,
            std::time::Duration::from_secs(0),
            None,
        );
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        state.record_checkpoint_executed(&session_id, now);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"].as_str().unwrap().contains("冷卻中"),
            "應點名冷卻中護欄，實得：{}",
            response["error"]
        );
    }

    #[test]
    fn checkpoint_session_success_arms_flag_and_records_event() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_min_turns = 1;
        let state = AppState::new(config);
        let session_id = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &session_id,
            50,
            std::time::Duration::from_secs(0),
            None,
        );

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session_id}),
            },
        );
        assert_eq!(response["ok"], true, "回應：{response}");
        assert_eq!(response["sessionId"], session_id);

        assert!(
            state
                .stream_json_manager
                .checkpoint_requested_for_test(&session_id)
                .is_some(),
            "成功後應在活著的 entry 上掛上 checkpoint_requested"
        );

        let events = state.events_json();
        assert!(
            events.contains("📖 段落檢查點：agent 宣告任務段落完成，將於下次閒置時翻頁重置"),
            "應記錄段落檢查點事件，實得：{events}"
        );
    }

    #[test]
    fn checkpoint_session_uses_trusted_caller_session_over_explicit_arg() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_min_turns = 1;
        let state = AppState::new(config);
        let real_session = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &real_session,
            50,
            std::time::Duration::from_secs(0),
            None,
        );

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({
                    "_caller_session": real_session,
                    "sessionId": "some-other-session-the-model-made-up",
                }),
            },
        );
        assert_eq!(response["ok"], true, "回應：{response}");
        assert_eq!(response["sessionId"], real_session);
    }

    #[test]
    fn update_my_identity_writes_only_the_block_and_event_is_recorded() {
        let dir = std::env::temp_dir().join("clitalk-update-identity");
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let session = state.registry.ensure_active_butler_session();
        let agent_id = session.root_agent_id.clone().expect("root agent id");

        let workspace = crate::agent_workspace::workspace_dir(&dir, &agent_id);
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(
            workspace.join("persona.md"),
            "（owner 自由編輯區）\n你要用正式的語氣。",
        )
        .unwrap();

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({
                    "sessionId": session.id,
                    "profile": "使用者喜歡在陽台種香草。",
                }),
            },
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["agentId"], agent_id);
        let event_text = response["event"]["text"].as_str().expect("event text");
        assert!(event_text.contains("🪪"));
        assert!(event_text.contains(&agent_id));

        let persona_file = crate::agent_workspace::persona_path(&dir, &agent_id);
        let text = std::fs::read_to_string(&persona_file).unwrap();
        assert!(text.contains("你要用正式的語氣。"));
        assert!(text.contains("使用者喜歡在陽台種香草。"));

        let read = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("read_my_identity"),
                args: json!({"sessionId": session.id}),
            },
        );
        assert_eq!(read["ok"], true);
        let persona = read["persona"].as_str().expect("persona");
        assert!(persona.contains("你要用正式的語氣。"));
        assert!(persona.contains("使用者喜歡在陽台種香草。"));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_my_identity_rejected_when_disabled_flag_is_off() {
        let dir = std::env::temp_dir().join("clitalk-identity-disabled");
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        config.identity_self_edit_enabled = false;
        let state = AppState::new(config);
        let session = state.registry.ensure_active_butler_session();

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({"sessionId": session.id, "profile": "不該寫進去的內容"}),
            },
        );
        assert_eq!(response["ok"], false);
        let error = response["error"].as_str().expect("error message");
        assert!(
            error.contains("停用"),
            "應為繁中『已停用』錯誤訊息：{error}"
        );

        let agent_id = session.root_agent_id.expect("root agent id");
        let persona_file = crate::agent_workspace::persona_path(&dir, &agent_id);
        assert!(!persona_file.exists());

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn update_my_identity_requires_some_caller_session() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({"profile": "x"}),
            },
        );
        assert_eq!(response["ok"], false);
        let error = response["error"].as_str().unwrap();
        assert!(error.contains("_caller_session"), "{error}");
        assert!(error.contains("sessionId"), "{error}");
    }

    #[test]
    fn identity_tools_resolve_caller_from_trusted_caller_session() {
        let dir = std::env::temp_dir().join("clitalk-identity-trusted-caller");
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let session = state.registry.ensure_active_butler_session();
        let agent_id = session.root_agent_id.clone().expect("root agent id");

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({
                    "_caller_session": session.id,
                    "profile": "由信任通道辨識呼叫者寫入的側寫。",
                }),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["agentId"], agent_id);

        let persona_file = crate::agent_workspace::persona_path(&dir, &agent_id);
        let text = std::fs::read_to_string(&persona_file).unwrap();
        assert!(text.contains("由信任通道辨識呼叫者寫入的側寫。"));

        let read = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("read_my_identity"),
                args: json!({"_caller_session": session.id}),
            },
        );
        assert_eq!(read["ok"], true);
        assert_eq!(read["agentId"], agent_id);
        assert!(
            read["persona"]
                .as_str()
                .unwrap()
                .contains("由信任通道辨識呼叫者寫入的側寫。")
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 兩位 Discord 使用者各自的 session（data_dir 落地，persona 讀寫用）。
    fn two_user_state(tag: &str) -> (AppState, std::path::PathBuf, String, String) {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);
        let a = state
            .registry
            .ensure_user_session("111", "A", crate::model::Provider::Claude)
            .id;
        let b = state
            .registry
            .ensure_user_session("222", "B", crate::model::Provider::Claude)
            .id;
        (state, dir, a, b)
    }

    fn persona_of(dir: &std::path::Path, agent_id: &str) -> String {
        std::fs::read_to_string(crate::agent_workspace::persona_path(dir, agent_id))
            .unwrap_or_default()
    }

    #[test]
    fn identity_tools_ignore_session_id_from_platform_users() {
        let (state, dir, a, b) = two_user_state("f1-identity");
        let write = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({"_caller_session": a, "sessionId": b, "profile": "A 寫的側寫"}),
            },
            Some("discord:111"),
            false,
        );
        assert_eq!(write["ok"], true, "{write}");
        assert_eq!(write["agentId"], "discord_user_111");
        assert!(persona_of(&dir, "discord_user_111").contains("A 寫的側寫"));
        assert!(!persona_of(&dir, "discord_user_222").contains("A 寫的側寫"));

        let read = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("read_my_identity"),
                args: json!({"_caller_session": a, "sessionId": b}),
            },
            Some("discord:111"),
            false,
        );
        assert_eq!(read["agentId"], "discord_user_111", "{read}");

        for tool in ["read_my_identity", "update_my_identity"] {
            let denied = handle_mcp_call_with_identity(
                &state,
                McpCall {
                    tool: String::from(tool),
                    args: json!({"sessionId": b, "profile": "冒充"}),
                },
                Some("discord:111"),
                false,
            );
            assert_eq!(denied["ok"], false, "{tool}: {denied}");
        }
        assert!(!persona_of(&dir, "discord_user_222").contains("冒充"));

        let owner = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("update_my_identity"),
                args: json!({"sessionId": b, "profile": "owner 替 B 寫的側寫"}),
            },
        );
        assert_eq!(owner["ok"], true, "{owner}");
        assert_eq!(owner["agentId"], "discord_user_222");
        assert!(persona_of(&dir, "discord_user_222").contains("owner 替 B 寫的側寫"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn checkpoint_session_ignores_session_id_from_platform_users() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.checkpoint_min_turns = 1;
        let state = AppState::new(config);
        let session = make_checkpoint_test_session(&state);
        crate::stream_json_host::insert_fake_stream_entry(
            &state.stream_json_manager,
            &session,
            50,
            std::time::Duration::from_secs(0),
            None,
        );
        let denied = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session}),
            },
            Some("discord:111"),
            false,
        );
        assert_eq!(denied["ok"], false, "{denied}");
        assert!(
            denied["error"]
                .as_str()
                .unwrap()
                .contains("找不到呼叫者 session"),
            "{denied}"
        );
        let owner = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("checkpoint_session"),
                args: json!({"sessionId": session}),
            },
        );
        assert_eq!(owner["ok"], true, "{owner}");
    }

    /// 帶 mirror-only 記憶 DB 的 state（principal 隔離只在 DB 路徑生效）。
    fn memory_db_state(tag: &str) -> (AppState, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let config = RuntimeConfig {
            data_dir: Some(dir.clone()),
            database_url: Some(String::new()),
            ..RuntimeConfig::default()
        };
        let state = AppState::new(config);
        assert!(state.memory_db.is_some(), "mirror DB should be present");
        (state, dir)
    }

    fn save_owner_memory(state: &AppState, text: &str) -> String {
        let saved = handle_mcp_call(
            state,
            McpCall {
                tool: String::from("save_memory"),
                args: json!({"text": text}),
            },
        );
        assert_eq!(saved["ok"], true, "{saved}");
        saved["memory"]["id"].as_str().expect("id").to_string()
    }

    #[test]
    fn locate_term_reads_only_the_callers_memories() {
        let (state, dir) = memory_db_state("f5-locate");
        let id = save_owner_memory(&state, "獨角獸計畫的預算是三百萬");
        let locate = |identity: Option<&str>| {
            handle_mcp_call_with_identity(
                &state,
                McpCall {
                    tool: String::from("locate_term"),
                    args: json!({"term": "獨角獸計畫"}),
                },
                identity,
                false,
            )
        };
        let owner = locate(None);
        assert_eq!(owner["ok"], true, "{owner}");
        assert!(
            owner["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hit| hit["entry"]["id"] == id.as_str()),
            "{owner}"
        );
        let member = locate(Some("discord:111"));
        assert_eq!(member["ok"], true, "{member}");
        assert!(
            !member["hits"]
                .as_array()
                .unwrap()
                .iter()
                .any(|hit| hit["entry"]["id"] == id.as_str()),
            "{member}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rate_memory_only_touches_rows_visible_to_the_caller() {
        let (state, dir) = memory_db_state("f6-rate");
        let id = save_owner_memory(&state, "owner 的私人記憶");
        let db = state.memory_db.as_ref().unwrap();
        let before = db.sqlite.get_by_id(&id).unwrap().unwrap().trust_score;

        let denied = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("rate_memory"),
                args: json!({"id": id, "helpful": false}),
            },
            Some("discord:111"),
            false,
        );
        assert_eq!(denied["ok"], false, "{denied}");
        assert!(denied["entry"].is_null(), "{denied}");
        assert_eq!(
            db.sqlite.get_by_id(&id).unwrap().unwrap().trust_score,
            before
        );

        let own = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("rate_memory"),
                args: json!({"id": id, "helpful": false}),
            },
        );
        assert_eq!(own["ok"], true, "{own}");
        assert!(db.sqlite.get_by_id(&id).unwrap().unwrap().trust_score < before);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn handles_memory_and_file_mcp_calls() {
        let dir = std::env::temp_dir().join("clitalk-mcp-tools");
        let _ = std::fs::remove_dir_all(&dir);
        let workspace = dir.join("agents").join("agent_test");
        std::fs::create_dir_all(&workspace).expect("agent workspace");
        let file = workspace.join("mcp.txt");

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let state = AppState::new(config);

        let saved = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("save_memory"),
                args: json!({"text":"mcp memory","tags":["mcp"]}),
            },
        );
        assert_eq!(saved["ok"], true);

        let found = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("search_memory"),
                args: json!({"query":"memory"}),
            },
        );
        assert_eq!(found["memories"].as_array().unwrap().len(), 1);

        let recalled = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("recall_memory"),
                args: json!({"query":"memory"}),
            },
        );
        assert_eq!(recalled["ok"], true);
        assert_eq!(recalled["hits"].as_array().unwrap().len(), 1);

        let located = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("locate_term"),
                args: json!({"term":"memory","context":"mcp"}),
            },
        );
        assert_eq!(located["ok"], true);
        assert_eq!(located["hits"].as_array().unwrap().len(), 1);

        let written = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("file_write"),
                args: json!({"path":file.display().to_string(),"content":"hello"}),
            },
        );
        assert_eq!(written["ok"], true);

        let read = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("file_read"),
                args: json!({"path":file.display().to_string()}),
            },
        );
        assert_eq!(read["content"], "hello");

        let _ = std::fs::remove_dir_all(dir);
    }

    /// MCP 檔案工具的沙箱測試（根＝`<data_dir>/agents`）：
    /// workspace 內可讀可寫、workspace 外讀寫一律拒絕；沒有 data_dir 時沒有沙箱根。
    #[test]
    fn file_mcp_calls_reject_paths_outside_the_agent_workspace() {
        let data_dir = std::env::temp_dir().join("clitalk-mcp-allowed");
        let outside = std::env::temp_dir().join("clitalk-mcp-outside.txt");
        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_file(&outside);
        let workspace = data_dir.join("agents").join("agent_test");
        std::fs::create_dir_all(&workspace).expect("agent workspace");
        std::fs::write(&outside, "secret").expect("outside");

        let mut config = RuntimeConfig::default();
        config.data_dir = Some(data_dir.clone());
        let state = AppState::new(config);

        let denied = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("file_read"),
                args: json!({"path": outside.display().to_string()}),
            },
        );
        assert_eq!(denied["ok"], false);
        assert!(
            denied["error"]
                .as_str()
                .unwrap_or_default()
                .contains("outside the agent workspace"),
            "error={:?}",
            denied["error"]
        );

        let denied_write = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("file_write"),
                args: json!({"path": outside.display().to_string(), "content": "pwned"}),
            },
        );
        assert_eq!(denied_write["ok"], false);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "secret");

        let write = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("file_write"),
                args: json!({"path": workspace.join("note.txt").display().to_string(), "content": "ok"}),
            },
        );
        assert_eq!(write["ok"], true);
        assert_eq!(
            std::fs::read_to_string(workspace.join("note.txt")).unwrap(),
            "ok"
        );

        let bare = fresh_state_no_data();
        let no_root = handle_mcp_call(
            &bare,
            McpCall {
                tool: String::from("file_read"),
                args: json!({"path": outside.display().to_string()}),
            },
        );
        assert_eq!(no_root["ok"], false);

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_file(&outside);
    }

    /// 建一個「Discord 平台使用者」的 session，模擬使用者在自己頻道講話時的呼叫者身分。
    fn discord_user_state(user_id: &str) -> (AppState, String) {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let session = state.registry.ensure_user_session(
            user_id,
            "AlphaUser",
            crate::model::Provider::Claude,
        );
        (state, session.id)
    }

    /// 假的建頻道鉤子：記下 (name, anchor_channel_id)，回一個固定的新頻道 id。
    /// 不碰真的 Discord API，但走的是與正式路徑完全相同的 `state.create_discord_channel`。
    fn install_fake_create_channel_hook(
        state: &AppState,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, Option<String>)>>> {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&calls);
        state.set_discord_create_channel_hook(Box::new(move |name, anchor| {
            sink.lock().unwrap().push((name.clone(), anchor));
            Ok((String::from("1600000000000000001"), name))
        }));
        calls
    }

    #[test]
    fn create_channel_uses_the_callers_own_category_and_auto_watches() {
        let (state, session_id) = discord_user_state("100000000000000001");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000003"),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: Some(String::from("一般頻道")),
            });
        let calls = install_fake_create_channel_hook(&state);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("create_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "name": "登山社",
                    "userId": "999999999999999999",
                }),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["watched"], true, "開完要直接納入監控");

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "登山社");
        assert_eq!(calls[0].1.as_deref(), Some("1700000000000000003"));

        let route = state
            .registry
            .find_discord_route("1600000000000000001")
            .expect("new channel is watched");
        assert_eq!(route.user_id.as_deref(), Some("100000000000000001"));
        assert_eq!(route.channel_name.as_deref(), Some("登山社"));
    }

    #[test]
    fn create_channel_refuses_when_user_has_no_category_yet() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let _calls = install_fake_create_channel_hook(&state);
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("create_discord_channel"),
                args: json!({"_caller_session": session_id, "name": "登山社"}),
            },
        );
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            response["error"].as_str().unwrap().contains("專屬分類"),
            "{response}"
        );
    }

    #[test]
    fn create_channel_reports_when_discord_runtime_is_down() {
        let (state, session_id) = discord_user_state("100000000000000001");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000003"),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("create_discord_channel"),
                args: json!({"_caller_session": session_id, "name": "登山社"}),
            },
        );
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            response["error"]
                .as_str()
                .unwrap()
                .contains("discord runtime not connected"),
            "{response}"
        );
    }

    #[test]
    fn watch_channel_rejects_unregistered_channel_for_platform_user() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1700000000000000001",
                    "name": "測試用的頻道",
                    "userId": "999999999999999999",
                }),
            },
        );
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            response["error"].as_str().unwrap().contains("owner"),
            "{response}"
        );
        assert!(
            state
                .registry
                .find_discord_route("1700000000000000001")
                .is_none(),
            "未登記的頻道維持未登記"
        );
    }

    #[test]
    fn watch_channel_rewatch_of_own_channel_binds_to_the_caller_ignoring_model_supplied_user() {
        let (state, session_id) = discord_user_state("100000000000000001");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000001"),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("100000000000000001")),
                channel_name: None,
            });
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1700000000000000001",
                    "name": "測試用的頻道",
                    "userId": "999999999999999999",
                }),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["alreadyWatched"], true, "{response}");
        let route = state
            .registry
            .find_discord_route("1700000000000000001")
            .expect("route registered");
        assert_eq!(route.user_id.as_deref(), Some("100000000000000001"));
        assert_eq!(route.channel_name.as_deref(), Some("測試用的頻道"));
    }

    #[test]
    fn watch_channel_owner_binds_unregistered_channel_to_named_user() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({"channelId": "1700000000000000001", "userId": "100000000000000001"}),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        let route = state
            .registry
            .find_discord_route("1700000000000000001")
            .expect("route registered");
        assert_eq!(route.user_id.as_deref(), Some("100000000000000001"));
    }

    #[test]
    fn watch_channel_rejects_non_numeric_id() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({"_caller_session": session_id, "channelId": "測試用的頻道"}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"].as_str().unwrap().contains("純數字"),
            "{response}"
        );
    }

    #[test]
    fn watch_channel_cannot_steal_a_channel_bound_to_someone_else() {
        let (state, session_id) = discord_user_state("100000000000000001");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000004"),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from("1700000000000000006")),
                channel_name: Some(String::from("GammaUser 的頻道")),
            });
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({"_caller_session": session_id, "channelId": "1700000000000000004"}),
            },
        );
        assert_eq!(response["ok"], false, "{response}");
        let route = state
            .registry
            .find_discord_route("1700000000000000004")
            .expect("route untouched");
        assert_eq!(route.user_id.as_deref(), Some("1700000000000000006"));
    }

    /// 假的改名／刪除鉤子：記下呼叫、不碰真的 Discord API。
    fn install_fake_channel_admin_hooks(
        state: &AppState,
    ) -> (
        std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>>,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let renames = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let deletes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rename_sink = std::sync::Arc::clone(&renames);
        state.set_discord_rename_channel_hook(Box::new(move |channel_id, name| {
            rename_sink.lock().unwrap().push((channel_id, name.clone()));
            Ok(name)
        }));
        let delete_sink = std::sync::Arc::clone(&deletes);
        state.set_discord_delete_channel_hook(Box::new(move |channel_id| {
            delete_sink.lock().unwrap().push(channel_id);
            Ok(())
        }));
        (renames, deletes)
    }

    /// 幫測試用的使用者登記一個自己的主題頻道路由。
    fn own_topic_route(state: &AppState, user_id: &str, channel_id: &str, name: &str) {
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from(channel_id),
                kind: crate::model::DiscordRouteKind::User,
                butler_id: None,
                user_id: Some(String::from(user_id)),
                channel_name: Some(String::from(name)),
            });
    }

    #[test]
    fn rename_channel_updates_discord_and_the_route_name() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let caller = state
            .registry
            .find_session(&session_id)
            .and_then(|session| session.root_agent_id)
            .expect("root agent");
        let user_id = caller
            .strip_prefix("discord_user_")
            .expect("discord user")
            .to_string();
        own_topic_route(&state, &user_id, "1600000000000000002", "登山社");
        let (renames, _) = install_fake_channel_admin_hooks(&state);

        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("rename_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1600000000000000002",
                    "name": "露營計畫",
                }),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["name"], "露營計畫");
        assert_eq!(response["previousName"], "登山社");
        assert_eq!(renames.lock().unwrap().len(), 1);
        let route = state
            .registry
            .find_discord_route("1600000000000000002")
            .expect("route");
        assert_eq!(route.channel_name.as_deref(), Some("露營計畫"));
    }

    #[test]
    fn channel_admin_refuses_other_peoples_channels_and_the_intake_channel() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let caller = state
            .registry
            .find_session(&session_id)
            .and_then(|session| session.root_agent_id)
            .expect("root agent");
        let user_id = caller
            .strip_prefix("discord_user_")
            .expect("discord user")
            .to_string();
        own_topic_route(
            &state,
            "999999999999999999",
            "1600000000000000003",
            "別人的頻道",
        );
        own_topic_route(&state, &user_id, "1600000000000000004", "大廳");
        assert!(
            state
                .registry
                .mark_discord_route_intake("1600000000000000004")
        );
        own_topic_route(&state, &user_id, "1600000000000000005", "一般頻道");
        let (renames, deletes) = install_fake_channel_admin_hooks(&state);

        for (tool, channel) in [
            ("rename_discord_channel", "1600000000000000003"),
            ("delete_discord_channel", "1600000000000000003"),
            ("rename_discord_channel", "1600000000000000004"),
            ("delete_discord_channel", "1600000000000000004"),
            ("rename_discord_channel", "1600000000000000005"),
            ("delete_discord_channel", "1600000000000000005"),
        ] {
            let response = handle_mcp_call(
                &state,
                McpCall {
                    tool: String::from(tool),
                    args: json!({
                        "_caller_session": session_id,
                        "channelId": channel,
                        "name": "改過的名字",
                    }),
                },
            );
            assert_eq!(response["ok"], false, "{tool} {channel} → {response}");
        }
        assert!(renames.lock().unwrap().is_empty(), "不該碰到 Discord");
        assert!(deletes.lock().unwrap().is_empty(), "不該碰到 Discord");
    }

    #[test]
    fn deleting_a_channel_needs_a_second_confirmation_from_the_user() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let caller = state
            .registry
            .find_session(&session_id)
            .and_then(|session| session.root_agent_id)
            .expect("root agent");
        let user_id = caller
            .strip_prefix("discord_user_")
            .expect("discord user")
            .to_string();
        own_topic_route(&state, &user_id, "1600000000000000005", "舊的旅行頻道");
        let (_, deletes) = install_fake_channel_admin_hooks(&state);

        let first = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("delete_discord_channel"),
                args: json!({"_caller_session": session_id, "channelId": "1600000000000000005"}),
            },
        );
        assert_eq!(first["needsConfirm"], true, "{first}");
        let token = first["confirmToken"].as_str().expect("token").to_string();
        assert!(deletes.lock().unwrap().is_empty(), "第一次不能刪");

        let too_soon = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("delete_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1600000000000000005",
                    "confirmToken": token,
                }),
            },
        );
        assert_eq!(too_soon["ok"], false, "{too_soon}");
        assert!(deletes.lock().unwrap().is_empty(), "沒確認就不能刪");

        let guessed = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("delete_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1600000000000000005",
                    "confirmToken": "del_0000000000000000",
                }),
            },
        );
        assert_eq!(guessed["ok"], false, "{guessed}");

        std::thread::sleep(std::time::Duration::from_millis(2));
        state.record_agent_event(session_id.clone(), caller.clone(), "user", "確定刪掉沒關係");
        let confirmed = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("delete_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1600000000000000005",
                    "confirmToken": token,
                }),
            },
        );
        assert_eq!(confirmed["ok"], true, "{confirmed}");
        assert_eq!(confirmed["deleted"], true);
        assert_eq!(deletes.lock().unwrap().as_slice(), ["1600000000000000005"]);
        assert!(
            state
                .registry
                .find_discord_route("1600000000000000005")
                .is_none()
        );

        own_topic_route(&state, &user_id, "1600000000000000005", "舊的旅行頻道");
        let replay = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("delete_discord_channel"),
                args: json!({
                    "_caller_session": session_id,
                    "channelId": "1600000000000000005",
                    "confirmToken": token,
                }),
            },
        );
        assert_eq!(replay["ok"], false, "{replay}");
        assert_eq!(deletes.lock().unwrap().len(), 1, "不能重播刪除");
    }

    #[test]
    fn unwatch_channel_refuses_butler_and_other_users_routes() {
        let (state, session_id) = discord_user_state("100000000000000001");
        state
            .registry
            .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                channel_id: String::from("1700000000000000005"),
                kind: crate::model::DiscordRouteKind::Butler,
                butler_id: Some(String::from("butler_dd")),
                user_id: None,
                channel_name: Some(String::from("discord")),
            });
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("unwatch_discord_channel"),
                args: json!({"_caller_session": session_id, "channelId": "1700000000000000005"}),
            },
        );
        assert_eq!(response["ok"], false, "{response}");
        assert!(
            state
                .registry
                .find_discord_route("1700000000000000005")
                .is_some(),
            "管家路由必須原封不動"
        );
    }

    #[test]
    fn unwatch_channel_removes_route_but_never_the_channel() {
        let (state, session_id) = discord_user_state("100000000000000001");
        let _ = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("watch_discord_channel"),
                args: json!({
                    "channelId": "1700000000000000001",
                    "userId": "100000000000000001",
                    "name": "測試用的頻道",
                }),
            },
        );
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("unwatch_discord_channel"),
                args: json!({"_caller_session": session_id, "channelId": "1700000000000000001"}),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(
            response["channelDeleted"], false,
            "取消監控絕不能刪掉 Discord 上的頻道"
        );
        assert!(
            state
                .registry
                .find_discord_route("1700000000000000001")
                .is_none()
        );
    }

    #[test]
    fn list_channels_shows_only_the_callers_own() {
        let (state, session_id) = discord_user_state("100000000000000001");
        for (channel, user) in [
            ("1700000000000000001", "100000000000000001"),
            ("1700000000000000004", "1700000000000000006"),
        ] {
            state
                .registry
                .upsert_discord_route(crate::registry::UpsertDiscordRoute {
                    channel_id: String::from(channel),
                    kind: crate::model::DiscordRouteKind::User,
                    butler_id: None,
                    user_id: Some(String::from(user)),
                    channel_name: None,
                });
        }
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("list_discord_channels"),
                args: json!({"_caller_session": session_id}),
            },
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["count"], 1, "只該看到自己的那一個: {response}");
        assert_eq!(response["channels"][0]["channelId"], "1700000000000000001");
    }

    fn fresh_state_no_data() -> AppState {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        AppState::new(config)
    }

    fn install_fake_send_hook(
        state: &AppState,
    ) -> std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> {
        let captured: std::sync::Arc<std::sync::Mutex<Vec<(String, String)>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let cap_clone = std::sync::Arc::clone(&captured);
        state.set_discord_send_hook(Box::new(move |channel_id, content, _attachments| {
            cap_clone.lock().unwrap().push((channel_id, content));
            Ok(Some(String::from("msg-fake-1")))
        }));
        captured
    }

    #[test]
    fn discord_tools_appear_in_list_mcp_tools() {
        let names: Vec<String> = list_mcp_tools().into_iter().map(|t| t.name).collect();
        assert!(names.iter().any(|n| n == "discord_health"));
        assert!(names.iter().any(|n| n == "discord_recent_events"));
        assert!(names.iter().any(|n| n == "send_discord_message"));
    }

    #[test]
    fn save_memory_description_quotes_memory_guidance() {
        let save = list_mcp_tools()
            .into_iter()
            .find(|tool| tool.name == "save_memory")
            .expect("save_memory tool");
        assert!(
            save.description
                .contains(crate::memory_guidance::MEMORY_GUIDANCE),
            "save_memory description 應逐字含記憶書寫守則，實得：{}",
            save.description
        );
        assert!(save.description.contains("7 天"));
        assert!(save.description.contains("祈使句"));
    }

    #[test]
    fn discord_health_without_runtime_returns_not_initialised() {
        let state = fresh_state_no_data();
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("discord_health"),
                args: json!({}),
            },
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["health"]["state"], "not_initialised");
        assert!(response["health"]["botId"].is_null());
    }

    #[test]
    fn discord_recent_events_returns_newest_first() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind};

        let state = fresh_state_no_data();
        for i in 0..5 {
            state.discord_telemetry().record(
                DiscordEvent::new(DiscordEventKind::IncomingMessage, format!("m-{i}"))
                    .with_channel("c-1"),
            );
        }
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("discord_recent_events"),
                args: json!({}),
            },
        );
        assert_eq!(response["ok"], true);
        let events = response["events"].as_array().unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(events[0]["summary"], "m-4");
        assert_eq!(events[4]["summary"], "m-0");
    }

    #[test]
    fn discord_recent_events_honors_limit() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind};

        let state = fresh_state_no_data();
        for i in 0..5 {
            state.discord_telemetry().record(DiscordEvent::new(
                DiscordEventKind::IncomingMessage,
                format!("m-{i}"),
            ));
        }
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("discord_recent_events"),
                args: json!({"limit": 2}),
            },
        );
        let events = response["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn discord_recent_events_honors_channel_id_filter() {
        use crate::discord_telemetry::{DiscordEvent, DiscordEventKind};

        let state = fresh_state_no_data();
        state
            .discord_telemetry()
            .record(DiscordEvent::new(DiscordEventKind::IncomingMessage, "a").with_channel("c-A"));
        state
            .discord_telemetry()
            .record(DiscordEvent::new(DiscordEventKind::IncomingMessage, "b").with_channel("c-B"));
        state
            .discord_telemetry()
            .record(DiscordEvent::new(DiscordEventKind::IncomingMessage, "a2").with_channel("c-A"));
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("discord_recent_events"),
                args: json!({"channelId": "c-A"}),
            },
        );
        let events = response["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        for event in events {
            assert_eq!(event["channelId"], "c-A");
        }
    }

    #[test]
    fn send_discord_message_rejects_missing_channel_id() {
        let state = fresh_state_no_data();
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"content": "hi"}),
            },
        );
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "channelId is required");
    }

    #[test]
    fn send_discord_message_rejects_blank_channel_id() {
        let state = fresh_state_no_data();
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"channelId": "   ", "content": "hi"}),
            },
        );
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "channelId is required");
    }

    #[test]
    fn send_discord_message_rejects_empty_content() {
        let state = fresh_state_no_data();
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"channelId": "chan-1", "content": "   "}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap_or_default()
                .contains("content is empty")
        );
    }

    #[test]
    fn send_discord_message_rejects_oversized_content() {
        let state = fresh_state_no_data();
        let content = "a".repeat(2001);
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"channelId": "chan-1", "content": content}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap_or_default()
                .contains("exceeds 2000 characters")
        );
    }

    #[test]
    fn send_discord_message_without_runtime_returns_not_connected() {
        let state = fresh_state_no_data();
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"channelId": "chan-1", "content": "hi"}),
            },
        );
        assert_eq!(response["ok"], false);
        assert!(
            response["error"]
                .as_str()
                .unwrap_or_default()
                .contains("not connected")
        );
    }

    #[test]
    fn send_discord_message_calls_hook_and_records_outgoing_event() {
        let state = fresh_state_no_data();
        let captured = install_fake_send_hook(&state);
        let response = handle_mcp_call(
            &state,
            McpCall {
                tool: String::from("send_discord_message"),
                args: json!({"channelId": "chan-42", "content": "hello world"}),
            },
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["messageId"], "msg-fake-1");
        let snapshot = captured.lock().unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].0, "chan-42");
        assert_eq!(snapshot[0].1, "hello world");

        let events = state.discord_telemetry().recent(10, None);
        assert!(events.iter().any(|e| matches!(
            e.kind,
            crate::discord_telemetry::DiscordEventKind::OutgoingMessage
        ) && e.summary == "hello world"
            && e.channel_id.as_deref() == Some("chan-42")
            && e.message_id.as_deref() == Some("msg-fake-1")));
    }

    fn factory_state() -> (AppState, std::path::PathBuf) {
        let dir = crate::factory::testkit::temp_dir("mcp-bridge");
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        (AppState::new(config), dir)
    }

    /// 在新工廠目錄發布一支工具（參數規格沿用 testkit 的 city/days）。
    fn publish_tool(dir: &std::path::Path, tool_name: &str, purpose: &str, created_at: i64) {
        use crate::factory::{catalog, harness, model::JobStatus, store, testkit};
        let id = store::new_job_id(created_at);
        let mut job = testkit::job_with_card(&id, JobStatus::Verifying, tool_name);
        job.requester_identity = Some(String::from("discord_user_1"));
        if let Some(card) = job.task_card.as_mut() {
            card.program.purpose = String::from(purpose);
            card.program.limits = vec![String::from("只查公開資料")];
        }
        let run_js = harness::compose_run_js("emit(params.city);");
        store::write_text(&store::job_run_js(dir, &job.id), &run_js).expect("run.js");
        catalog::publish(dir, &job, created_at).expect("publish");
    }

    fn search(state: &AppState, args: Value) -> Value {
        handle_mcp_call(
            state,
            McpCall {
                tool: String::from("search_tools"),
                args,
            },
        )
    }

    #[test]
    fn search_tools_lists_new_catalog_with_params_schema() {
        let (state, dir) = factory_state();
        let empty = search(&state, json!({}));
        assert_eq!(empty["ok"], true, "{empty}");
        assert_eq!(empty["tools"], json!([]));

        publish_tool(&dir, "weather", "查天氣預報", 100);
        publish_tool(&dir, "fx_rate", "查匯率", 200);
        state.registry.publish_tool(crate::model::CatalogRecord {
            tool_name: String::from("legacy_tool"),
            purpose: String::from("舊工廠工具"),
            author_identity: None,
            source_job_id: String::from("job_x"),
            script_ref: String::from("factory/catalog/legacy_tool/run.js"),
            version: 1,
            review_status: String::from("approved"),
            created_at: 300,
        });

        let out = search(&state, json!({}));
        assert_eq!(out["ok"], true, "{out}");
        let tools = out["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["toolName"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(names, vec!["fx_rate", "weather"], "{out}");
        let obj = tools[0].as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            vec![
                "keywords", "limits", "params", "purpose", "toolName", "version"
            ]
        );
        assert_eq!(obj["purpose"], "查匯率");
        assert_eq!(obj["version"], 1);
        assert_eq!(obj["limits"], json!(["只查公開資料"]));
        assert_eq!(obj["params"][0]["name"], "city");
        assert_eq!(obj["params"][0]["type"], "string");
        assert_eq!(obj["params"][0]["required"], true);
        assert_eq!(obj["params"][1]["name"], "days");
        assert_eq!(obj["params"][1]["default"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_tools_query_filters_by_name_purpose_and_params() {
        let (state, dir) = factory_state();
        publish_tool(&dir, "weather", "查天氣預報", 100);
        publish_tool(&dir, "fx_rate", "外幣匯率查詢", 200);

        let hits = |query: &str| -> Vec<String> {
            search(&state, json!({"query": query}))["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tool| tool["toolName"].as_str().unwrap_or_default().to_string())
                .collect()
        };
        assert_eq!(hits("WEATH"), vec!["weather"]);
        assert_eq!(hits("匯率"), vec!["fx_rate"]);
        assert_eq!(hits("城市"), vec!["fx_rate", "weather"]);
        assert_eq!(hits("城市 天氣"), vec!["weather"]);
        assert!(hits("不存在xyz").is_empty());

        assert!(hits("換匯").is_empty());
        let mut entry = crate::factory::store::load_catalog_entry(&dir, "fx_rate").expect("entry");
        entry.keywords = vec![String::from("換匯"), String::from("Exchange Rate")];
        crate::factory::store::write_json(
            &crate::factory::store::catalog_tool_json(&dir, "fx_rate"),
            &entry,
        )
        .expect("write tool.json");
        assert_eq!(hits("換匯"), vec!["fx_rate"]);
        assert_eq!(hits("exchange"), vec!["fx_rate"]);
        let out = search(&state, json!({"query": "換匯"}));
        assert_eq!(
            out["tools"][0]["keywords"],
            json!(["換匯", "Exchange Rate"])
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 在新工廠存一件工作；`requester` 同時寫進需求者身分與 agent id（`factory2.request` 的寫法）。
    fn factory_job(
        dir: &std::path::Path,
        status: crate::factory::model::JobStatus,
        requester: Option<&str>,
    ) -> crate::factory::model::Job {
        use crate::factory::{store, testkit};
        let mut job = testkit::job(&store::new_job_id(store::now_ms()), status);
        job.requester_identity = requester.map(String::from);
        job.requester_agent_id = requester.map(String::from);
        store::save_job(dir, &job).expect("save job");
        job
    }

    fn status_as(state: &AppState, job_id: &str, identity: Option<&str>, readonly: bool) -> Value {
        handle_mcp_call_with_identity(
            state,
            McpCall {
                tool: String::from("factory_job_status"),
                args: json!({"jobId": job_id}),
            },
            identity,
            readonly,
        )
    }

    #[test]
    fn factory_job_status_reads_new_factory_jobs() {
        use crate::factory::model::JobStatus;
        let (state, dir) = factory_state();
        let mut job = crate::factory::testkit::job_with_card(
            &crate::factory::store::new_job_id(1),
            JobStatus::Reviewing,
            "weather",
        );
        job.repair_round = 1;
        job.last_findings = Some(String::from("輸出缺欄位"));
        crate::factory::store::save_job(&dir, &job).expect("save job");

        let out = status_as(&state, &job.id, None, false);
        assert_eq!(out["ok"], true, "{out}");
        assert_eq!(out["jobId"], job.id);
        assert_eq!(out["status"], "reviewing");
        assert_eq!(out["phase"], "執行");
        assert_eq!(out["terminal"], false);
        assert_eq!(out["decision"], "NEW");
        assert_eq!(out["toolName"], "weather");
        assert_eq!(out["repairRound"], 1);
        assert_eq!(out["lastFindings"], "輸出缺欄位");

        let bad = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("factory_job_status"),
                args: json!({}),
            },
            None,
            false,
        );
        assert_eq!(bad["ok"], false);
        let out = status_as(&state, "job_1733000000000_1", None, false);
        assert_eq!(out["error"], FACTORY_JOB_NOT_FOUND, "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn factory_job_status_self_scoped_for_platform_users() {
        use crate::factory::model::JobStatus;
        let (state, dir) = factory_state();
        let real = factory_job(&dir, JobStatus::Planning, Some("discord_user_100"));
        let keyed = factory_job(&dir, JobStatus::Planning, Some("discord:100"));
        let owners = factory_job(&dir, JobStatus::Planning, None);

        for job in [&real, &keyed] {
            let own = status_as(&state, &job.id, Some("discord:100"), false);
            assert_eq!(own["ok"], true, "{own}");
            assert_eq!(own["jobId"], job.id);
            let other = status_as(&state, &job.id, Some("discord:999"), false);
            assert_eq!(other["error"], FACTORY_JOB_NOT_FOUND, "{other}");
            let other_platform = status_as(&state, &job.id, Some("telegram:100"), false);
            assert_eq!(other_platform["ok"], false, "{other_platform}");
        }
        let hidden = status_as(&state, &owners.id, Some("discord:100"), false);
        assert_eq!(hidden["ok"], false);
        for job in [&real, &owners] {
            assert_eq!(status_as(&state, &job.id, None, false)["ok"], true);
            assert_eq!(status_as(&state, &job.id, None, true)["ok"], true);
        }

        let session =
            state
                .registry
                .ensure_user_session("999", "owner", crate::model::Provider::Claude);
        let via_session = handle_mcp_call_with_identity(
            &state,
            McpCall {
                tool: String::from("factory_job_status"),
                args: json!({"jobId": real.id, "_caller_session": session.id}),
            },
            None,
            false,
        );
        assert_eq!(via_session["error"], FACTORY_JOB_NOT_FOUND, "{via_session}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn factory_tools_registered_and_platform_user_allowed() {
        let names: Vec<String> = list_mcp_tools().into_iter().map(|t| t.name).collect();
        assert!(names.iter().any(|n| n == "search_tools"));
        assert!(names.iter().any(|n| n == "factory_job_status"));
        let class = crate::caller_class::CallerClass::PlatformUser {
            platform: "discord".into(),
            id: "1".into(),
        };
        assert_eq!(
            crate::caller_class::decide("search_tools", &class),
            crate::caller_class::Decision::Allow
        );
        assert_eq!(
            crate::caller_class::decide("factory_job_status", &class),
            crate::caller_class::Decision::Allow
        );
        assert!(!crate::caller_class::is_effect_tool("search_tools"));
        assert!(!crate::caller_class::is_effect_tool("factory_job_status"));
    }

    /// 造一件等補件中的工作（需求者＝discord_user_100，由任務審查發問）。
    fn awaiting_info_job(dir: &std::path::Path) -> crate::factory::model::Job {
        use crate::factory::model::JobStatus;
        let mut job = factory_job(dir, JobStatus::AwaitingInfo, Some("discord_user_100"));
        job.info_resume_status = Some(JobStatus::Planning);
        job.pending_questions = vec![String::from("要幾盆植物？（為什麼需要：決定花盆數量）")];
        job.info_round_count = 1;
        crate::factory::store::save_job(dir, &job).expect("save job");
        job
    }

    fn load_job(dir: &std::path::Path, id: &str) -> crate::factory::model::Job {
        crate::factory::store::load_job(dir, id).expect("job.json")
    }

    fn answer_as(
        state: &AppState,
        identity: Option<&str>,
        readonly: bool,
        args: serde_json::Value,
    ) -> serde_json::Value {
        handle_mcp_call_with_identity(
            state,
            McpCall {
                tool: String::from("answer_tool_questions"),
                args,
            },
            identity,
            readonly,
        )
    }

    #[test]
    fn answer_tool_questions_self_scoped_and_returns_to_asking_gate() {
        use crate::factory::model::JobStatus;
        let (state, dir) = factory_state();
        let job = awaiting_info_job(&dir);

        let foreign = answer_as(
            &state,
            Some("discord:999"),
            false,
            json!({"jobId": job.id, "answers": ["三盆"]}),
        );
        assert_eq!(foreign["ok"], false);
        assert_eq!(foreign["error"], FACTORY_JOB_NOT_FOUND);
        let ro = answer_as(
            &state,
            Some("discord:100"),
            true,
            json!({"jobId": job.id, "answers": ["三盆"]}),
        );
        assert_eq!(ro["ok"], false);
        let empty = answer_as(&state, Some("discord:100"), false, json!({"jobId": job.id}));
        assert_eq!(empty["ok"], false);
        assert_eq!(load_job(&dir, &job.id).status, JobStatus::AwaitingInfo);

        let mine = answer_as(
            &state,
            Some("discord:100"),
            false,
            json!({"jobId": job.id, "answers": "兩盆多肉"}),
        );
        assert_eq!(mine["ok"], true, "{mine}");
        assert_eq!(mine["status"], "planning");
        assert_eq!(mine["phase"], "執行");
        let after = load_job(&dir, &job.id);
        assert_eq!(after.status, JobStatus::Planning);
        assert_eq!(after.info_rounds.len(), 1);
        assert_eq!(after.info_rounds[0].answers, vec![String::from("兩盆多肉")]);
        assert!(after.pending_questions.is_empty());

        let again = answer_as(
            &state,
            Some("discord:100"),
            false,
            json!({"jobId": job.id, "answers": ["再答一次"]}),
        );
        assert_eq!(again["ok"], false, "{again}");
        assert_eq!(load_job(&dir, &job.id).info_rounds.len(), 1);

        let other = awaiting_info_job(&dir);
        let owner = answer_as(
            &state,
            None,
            false,
            json!({"jobId": other.id, "answers": ["x"]}),
        );
        assert_eq!(owner["ok"], true, "{owner}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answer_tool_questions_registered_allowed_and_effect() {
        let names: Vec<String> = list_mcp_tools().into_iter().map(|t| t.name).collect();
        assert!(names.iter().any(|n| n == "answer_tool_questions"));
        let class = crate::caller_class::CallerClass::PlatformUser {
            platform: "discord".into(),
            id: "1".into(),
        };
        assert_eq!(
            crate::caller_class::decide("answer_tool_questions", &class),
            crate::caller_class::Decision::Allow
        );
        assert!(crate::caller_class::is_effect_tool("answer_tool_questions"));
    }
}

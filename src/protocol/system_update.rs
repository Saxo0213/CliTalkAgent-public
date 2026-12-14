use super::*;

use crate::system_updates::{self as updates, Category, Source, UpdateEntry};

const OWNER_LIST_DEFAULT: usize = 50;
const OWNER_LIST_MAX: usize = 500;

fn text_field(payload: &Value, key: &str) -> String {
    clean_text(
        payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    )
}

fn has_caller_session(payload: &Value) -> bool {
    payload
        .get("_caller_session")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// 讀取 `updateId`，接受數字或字串（`"12"`、`"#12"`）；缺省回 `None`，非正整數回錯誤。
fn id_field(payload: &Value) -> Result<Option<u64>, String> {
    match payload.get("updateId") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_u64()
            .map(Some)
            .ok_or_else(|| String::from("id 要是正整數")),
        Some(Value::String(s)) => {
            let trimmed = s.trim().trim_start_matches('#').trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            trimmed
                .parse::<u64>()
                .map(Some)
                .map_err(|_| String::from("id 要是正整數"))
        }
        Some(_) => Err(String::from("id 要是正整數")),
    }
}

fn entry_json(entry: &UpdateEntry) -> Value {
    json!(entry)
}

fn ack(kind: &str, reference: Option<String>, mut body: Value) -> Value {
    if let Value::Object(map) = &mut body {
        map.insert(String::from("type"), json!("ack"));
        map.insert(String::from("kind"), json!(kind));
        map.insert(String::from("reference"), json!(reference));
        map.insert(String::from("ok"), json!(true));
    }
    body
}

/// `system_update.add`（owner 專用）：`{scope?, category, summary, detail?}` → `{entry}`。
pub(super) fn system_update_add(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    if has_caller_session(&payload) {
        return error_response(reference, "新增系統異動僅限 owner 操作");
    }
    if state.config.data_dir.is_none() {
        return error_response(reference, "系統未設定 data_dir，無法記錄系統異動");
    }
    let Some(category) = Category::parse(&text_field(&payload, "category")) else {
        return error_response(
            reference,
            "category 要是 tool、schedule、skill、capability 其中之一",
        );
    };
    let summary = text_field(&payload, "summary");
    if summary.is_empty() {
        return error_response(reference, "summary 不可為空");
    }
    let scope = text_field(&payload, "scope");
    let scope = if scope.is_empty() {
        String::from(updates::SCOPE_ALL)
    } else {
        scope
    };
    let detail = text_field(&payload, "detail");
    let Some(id) = updates::record(state, &scope, category, &summary, &detail, Source::Owner)
    else {
        return error_response(reference, "系統異動寫入失敗");
    };
    state.record_system_event(format!("system update #{id} added ({scope})"));
    let entry = updates::get_any(state, id);
    ack(
        "system_update.add",
        reference,
        json!({ "id": id, "entry": entry }),
    )
}

/// `system_update.list`（owner 專用）：`{butlerId?, limit?}` → `{entries}`（新到舊）。
/// 帶 `butlerId` → 只列該管家可見的異動。
pub(super) fn system_update_list(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    if has_caller_session(&payload) {
        return error_response(reference, "系統異動總表僅限 owner 查看");
    }
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| usize::try_from(n).unwrap_or(OWNER_LIST_MAX))
        .unwrap_or(OWNER_LIST_DEFAULT)
        .clamp(1, OWNER_LIST_MAX);
    let butler = text_field(&payload, "butlerId");
    let entries = if butler.is_empty() {
        updates::list_all(state, limit)
    } else {
        updates::list_for(state, &butler, limit)
    };
    let entries: Vec<Value> = entries.iter().map(entry_json).collect();
    ack(
        "system_update.list",
        reference,
        json!({ "entries": entries }),
    )
}

/// `system_update.query`（MCP 工具 `system_updates`）：`{id?}` → 帶 id 回該筆完整內容，
/// 沒帶回最近 [`updates::QUERY_LIMIT`] 筆。只回呼叫者可見的異動。
pub(super) fn system_update_query(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let butler_arg = text_field(&payload, "butlerId");
    let caller: Option<String> = match payload
        .get("_caller_session")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(session_id) => {
            match crate::mcp_manifest::resolve_caller_butler_id(state, session_id) {
                Some(caller) => Some(caller),
                None => return error_response(reference, "無法辨識呼叫者身分，拒絕查詢"),
            }
        }
        None => (!butler_arg.is_empty()).then_some(butler_arg),
    };
    let id = match id_field(&payload) {
        Ok(id) => id,
        Err(err) => return error_response(reference, &err),
    };
    match id {
        Some(id) => {
            let entry = match caller.as_deref() {
                Some(butler) => updates::get(state, butler, id),
                None => updates::get_any(state, id),
            };
            match entry {
                Some(entry) => ack(
                    "system_update.query",
                    reference,
                    json!({ "entry": entry_json(&entry) }),
                ),
                None => error_response(reference, &format!("找不到異動 #{id}")),
            }
        }
        None => {
            let entries = match caller.as_deref() {
                Some(butler) => updates::list_for(state, butler, updates::QUERY_LIMIT),
                None => updates::list_all(state, updates::QUERY_LIMIT),
            };
            let entries: Vec<Value> = entries.iter().map(entry_json).collect();
            ack(
                "system_update.query",
                reference,
                json!({ "entries": entries }),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::factory::testkit;
    use crate::protocol::execute_protocol_text;

    fn call(state: &Arc<AppState>, kind: &str, payload: Value) -> Value {
        let body = json!({"kind": kind, "payload": payload}).to_string();
        execute_protocol_text(Arc::clone(state), &body)
    }

    #[test]
    fn add_is_owner_only() {
        let dir = testkit::temp_dir("sysupd-add");
        let state = testkit::state_with(&dir);
        let caller = state
            .registry
            .ensure_user_session("100", "owner", Provider::Claude);

        let denied = call(
            &state,
            "system_update.add",
            json!({"category": "tool", "summary": "冒充公告", "_caller_session": caller.id}),
        );
        assert_eq!(denied["ok"], false, "{denied}");
        assert!(updates::list_all(&state, 10).is_empty());

        let denied_list = call(
            &state,
            "system_update.list",
            json!({"_caller_session": caller.id}),
        );
        assert_eq!(denied_list["ok"], false, "{denied_list}");

        let bad = call(
            &state,
            "system_update.add",
            json!({"category": "weather", "summary": "x"}),
        );
        assert_eq!(bad["ok"], false, "{bad}");

        let added = call(
            &state,
            "system_update.add",
            json!({"category": "capability", "summary": "助理可以查公車到站時間", "detail": "用 bus-arrival 技能"}),
        );
        assert_eq!(added["ok"], true, "{added}");
        assert_eq!(added["entry"]["scope"], "all");
        assert_eq!(added["entry"]["source"], "owner");
        let listed = call(&state, "system_update.list", json!({}));
        assert_eq!(listed["entries"].as_array().map(Vec::len), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn query_is_scoped_to_the_trusted_caller() {
        let dir = testkit::temp_dir("sysupd-query");
        let state = testkit::state_with(&dir);
        let mine = state
            .registry
            .ensure_user_session("100", "owner", Provider::Claude);
        let mine_id = mine.root_agent_id.clone().expect("root agent");
        let other_entry = updates::record(
            &state,
            "discord_user_999",
            Category::Schedule,
            "別人的排程",
            "私人細節",
            Source::Auto,
        )
        .expect("recorded");
        let my_entry = updates::record(
            &state,
            &mine_id,
            Category::Schedule,
            "我的排程",
            "我的細節",
            Source::Auto,
        )
        .expect("recorded");

        let listed = call(
            &state,
            "system_update.query",
            json!({"_caller_session": mine.id}),
        );
        assert_eq!(listed["ok"], true, "{listed}");
        let ids: Vec<u64> = listed["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["id"].as_u64())
            .collect();
        assert_eq!(ids, vec![my_entry]);

        let detail = call(
            &state,
            "system_update.query",
            json!({"_caller_session": mine.id, "updateId": format!("#{my_entry}")}),
        );
        assert_eq!(detail["entry"]["detail"], "我的細節", "{detail}");

        let foreign = call(
            &state,
            "system_update.query",
            json!({"_caller_session": mine.id, "butlerId": "discord_user_999", "updateId": other_entry}),
        );
        assert_eq!(foreign["ok"], false, "{foreign}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

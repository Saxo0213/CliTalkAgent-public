use super::*;

use std::collections::BTreeMap;

use crate::llm_sources::{self as llm, LlmSource, LlmSourcesState};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LlmSourceUpsertPayload {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    base_url: String,
    #[serde(default)]
    auth_style: String,
    #[serde(default)]
    model_map: BTreeMap<String, String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_key: bool,
}

fn llm_ack(
    state: &AppState,
    kind: &str,
    reference: Option<String>,
    snapshot: &LlmSourcesState,
    extra: Value,
) -> Value {
    let fallback_order = llm::normalized_fallback_order(snapshot);
    let mut body = json!({
        "type": "ack",
        "kind": kind,
        "reference": reference,
        "ok": true,
        "llmSources": source_views_value(state, snapshot),
        "defaults": llm::defaults_view(snapshot),
        "fallbackOrder": fallback_order,
        "modelAliases": llm::MODEL_ALIASES,
    });
    if let (Some(map), Value::Object(extra)) = (body.as_object_mut(), extra) {
        map.extend(extra);
    }
    body
}

fn decorated_source_view(
    state: &AppState,
    snapshot: &LlmSourcesState,
    source: &LlmSource,
) -> Value {
    let mut view = llm::source_view(source, snapshot, state.config.data_dir.as_deref());
    decorate_source_view(state, snapshot, source, &mut view);
    view
}

fn decorate_source_view(
    state: &AppState,
    snapshot: &LlmSourcesState,
    source: &LlmSource,
    view: &mut Value,
) {
    let failover = state.provider_failover.snapshot();
    let dynamic = failover.sources.get(&source.id);
    let in_use = state.registry.list_sessions(false).iter().any(|session| {
        session.source_id.as_deref() == Some(source.id.as_str())
            || (session.source_id.is_none()
                && llm::effective_default(snapshot, &source.provider) == source.id)
    });
    if let Some(map) = view.as_object_mut() {
        map.insert(String::from("inUseByAssistants"), Value::Bool(in_use));
        map.insert(
            String::from("fallbackEnabled"),
            Value::Bool(llm::fallback_enabled(snapshot, source)),
        );
        map.insert(
            String::from("blocked"),
            Value::Bool(dynamic.is_some_and(|entry| entry.blocked)),
        );
        map.insert(
            String::from("blockedUntilMs"),
            dynamic
                .and_then(|entry| entry.blocked_until_ms)
                .map_or(Value::Null, |value| json!(value)),
        );
        map.insert(
            String::from("failureKind"),
            dynamic.map_or(Value::Null, |entry| json!(entry.failure_kind)),
        );
        map.insert(
            String::from("failureCount"),
            dynamic.map_or_else(|| json!(0), |entry| json!(entry.failure_count)),
        );
        map.insert(
            String::from("lastUsageFetchedAt"),
            dynamic
                .and_then(|entry| entry.last_usage_fetched_at)
                .map_or(Value::Null, |value| json!(value)),
        );
        map.insert(
            String::from("lastUsageProbeAt"),
            dynamic
                .and_then(|entry| entry.last_usage_probe_at)
                .map_or(Value::Null, |value| json!(value)),
        );
    }
}

fn source_views_value(state: &AppState, snapshot: &LlmSourcesState) -> Value {
    let sources = llm::all_sources(snapshot);
    let mut views = llm::list_views(snapshot, state.config.data_dir.as_deref());
    if let Some(items) = views.as_array_mut() {
        for (source, view) in sources.iter().zip(items.iter_mut()) {
            decorate_source_view(state, snapshot, source, view);
        }
    }
    views
}

fn payload_id(payload: &Value) -> String {
    payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn source_view_value(state: &AppState, snapshot: &LlmSourcesState, id: &str) -> Value {
    llm::find_source(snapshot, id)
        .map(|source| decorated_source_view(state, snapshot, &source))
        .unwrap_or(Value::Null)
}

pub(super) fn llm_source_list(state: &AppState, reference: Option<String>) -> Value {
    let snapshot = state.registry.llm_sources_state();
    llm_ack(state, "llmSource.list", reference, &snapshot, json!({}))
}

pub(super) fn llm_source_usage(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    if id.is_empty() || llm::find_source(&state.registry.llm_sources_state(), &id).is_none() {
        return error_response(reference, "找不到這個來源");
    }
    let force_refresh = payload
        .get("forceRefresh")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let usage = crate::provider_usage::source_status(state, &id, force_refresh);
    crate::maintenance::record_usage_observation(
        state,
        &id,
        &usage,
        u128::from(crate::llm_sources::now_ms()),
    );
    json!({
        "type": "ack",
        "kind": "llmSource.usage",
        "reference": reference,
        "ok": true,
        "usage": usage,
    })
}

pub(super) fn llm_source_upsert(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<LlmSourceUpsertPayload>(payload) else {
        return error_response(reference, "invalid llm source payload");
    };
    let data_dir = state.config.data_dir.clone();
    let current = state.registry.llm_sources_state();
    let requested_id = input.id.as_deref().map(str::trim).unwrap_or("");
    let existing = (!requested_id.is_empty())
        .then(|| {
            current
                .sources
                .iter()
                .find(|source| source.id == requested_id)
                .cloned()
        })
        .flatten();
    if !requested_id.is_empty() && existing.is_none() {
        return error_response(
            reference,
            if requested_id == llm::SYSTEM_CLAUDE_ID || requested_id == llm::SYSTEM_CODEX_ID {
                "系統預設來源不能編輯"
            } else {
                "找不到這個來源"
            },
        );
    }

    let provider = existing
        .as_ref()
        .map(|source| source.provider.clone())
        .unwrap_or_else(|| clean_text(input.provider.clone()));
    let kind = existing
        .as_ref()
        .map(|source| source.kind.clone())
        .unwrap_or_else(|| clean_text(input.kind.clone()));
    if !llm::is_known_provider(&provider) {
        return error_response(reference, "provider 只能是 claude 或 codex");
    }
    if kind != llm::KIND_ACCOUNT && kind != llm::KIND_API_KEY {
        return error_response(reference, "kind 只能是 account 或 apiKey");
    }
    if kind == llm::KIND_API_KEY && provider != llm::SYSTEM_CLAUDE_ID {
        return error_response(reference, "API 來源目前只支援 Anthropic 相容端點（claude）");
    }

    let base_url = if kind == llm::KIND_API_KEY {
        match llm::normalize_base_url(&input.base_url) {
            Ok(url) => url,
            Err(err) => return error_response(reference, &err),
        }
    } else {
        String::new()
    };
    let auth_style = if kind != llm::KIND_API_KEY {
        String::new()
    } else if input.auth_style.trim() == llm::AUTH_STYLE_BEARER {
        llm::AUTH_STYLE_BEARER.to_string()
    } else {
        llm::AUTH_STYLE_API_KEY.to_string()
    };
    let model_map = if kind == llm::KIND_API_KEY {
        llm::normalize_model_map(&input.model_map)
    } else {
        BTreeMap::new()
    };
    let mut label = clean_text(input.label.clone());
    if label.is_empty() {
        label = match (kind.as_str(), provider.as_str()) {
            (llm::KIND_API_KEY, _) => String::from("API 來源"),
            (_, llm::SYSTEM_CODEX_ID) => String::from("Codex 帳號"),
            _ => String::from("Claude 帳號"),
        };
    }

    let id = existing
        .as_ref()
        .map(|source| source.id.clone())
        .unwrap_or_else(|| llm::new_source_id(&kind));
    let new_key = input
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty());
    let needs_disk = existing.is_none() && kind == llm::KIND_ACCOUNT
        || kind == llm::KIND_API_KEY && (new_key.is_some() || input.clear_key);
    if needs_disk && data_dir.is_none() {
        return error_response(reference, "後端沒有資料目錄，無法儲存這個來源");
    }
    if let Some(dir) = data_dir.as_deref() {
        if existing.is_none() && kind == llm::KIND_ACCOUNT {
            if let Err(err) = llm::create_account_dir(dir, &id) {
                return error_response(reference, &err);
            }
        }
        if kind == llm::KIND_API_KEY {
            if let Some(key) = new_key {
                if let Err(err) = llm::store_api_key(dir, &id, key) {
                    return error_response(reference, &err);
                }
            } else if input.clear_key {
                if let Err(err) = llm::clear_api_key(dir, &id) {
                    return error_response(reference, &err);
                }
            }
        }
    }

    let now = llm::now_ms();
    let fallback_enabled = existing
        .as_ref()
        .map(|source| source.fallback_enabled)
        .unwrap_or(kind == llm::KIND_ACCOUNT);
    let saved = LlmSource {
        id: id.clone(),
        provider,
        kind: kind.clone(),
        label,
        fallback_enabled,
        base_url,
        auth_style,
        model_map,
        created_at: existing
            .as_ref()
            .map(|source| source.created_at)
            .unwrap_or(now),
        updated_at: now,
    };
    let key_is_set = llm::key_set(data_dir.as_deref(), &id);
    let snapshot = state.registry.update_llm_sources(|sources| {
        match sources.sources.iter_mut().find(|source| source.id == id) {
            Some(slot) => *slot = saved.clone(),
            None => sources.sources.push(saved.clone()),
        }
        if kind == llm::KIND_API_KEY && (new_key.is_some() || input.clear_key) {
            let status = sources.status.entry(id.clone()).or_default();
            status.logged_in = Some(key_is_set);
            status.error = None;
            status.checked_at = Some(now);
        }
        true
    });
    state.record_system_event(format!("llm source saved: {id} ({kind})"));
    let source = source_view_value(state, &snapshot, &id);
    llm_ack(
        state,
        "llmSource.upsert",
        reference,
        &snapshot,
        json!({"source": source}),
    )
}

pub(super) fn llm_source_remove(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let current = state.registry.llm_sources_state();
    let Some(source) = current
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
    else {
        return error_response(
            reference,
            if id == llm::SYSTEM_CLAUDE_ID || id == llm::SYSTEM_CODEX_ID {
                "系統預設來源不能移除"
            } else {
                "找不到這個來源"
            },
        );
    };
    if let Some(dir) = state.config.data_dir.as_deref() {
        let cleanup = if source.kind == llm::KIND_ACCOUNT {
            llm::remove_account_dir(dir, &id)
        } else {
            llm::clear_api_key(dir, &id)
        };
        if let Err(err) = cleanup {
            return error_response(reference, &err);
        }
    }
    let snapshot = state.registry.update_llm_sources(|sources| {
        sources.sources.retain(|item| item.id != id);
        sources.status.remove(&id);
        sources.defaults.retain(|_, selected| *selected != id);
        sources.fallback_order.retain(|source_id| source_id != &id);
        sources.fallback_overrides.remove(&id);
        llm::mark_duplicates(sources);
        true
    });
    if let Err(err) = state.provider_failover.remove_source(&id) {
        state.record_system_event(format!("failed to remove failover state for {id}: {err}"));
    }
    state.record_system_event(format!("llm source removed: {id}"));
    llm_ack(
        state,
        "llmSource.remove",
        reference,
        &snapshot,
        json!({"removed": id}),
    )
}

pub(super) fn llm_source_set_default(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let current = state.registry.llm_sources_state();
    let Some(source) = llm::find_source(&current, &id) else {
        return error_response(reference, "找不到這個來源");
    };
    if source.provider != provider {
        return error_response(reference, "這個來源不屬於指定的 provider");
    }
    let snapshot = state.registry.update_llm_sources(|sources| {
        if source.kind == llm::KIND_SYSTEM {
            sources.defaults.remove(&provider).is_some()
        } else {
            sources
                .defaults
                .insert(provider.clone(), id.clone())
                .as_ref()
                != Some(&id)
        }
    });
    state.record_system_event(format!("llm source selected: {provider} → {id}"));
    llm_ack(
        state,
        "llmSource.setDefault",
        reference,
        &snapshot,
        json!({}),
    )
}

pub(super) fn llm_source_set_fallback_enabled(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return error_response(reference, "enabled 必須是布林值");
    };
    let current = state.registry.llm_sources_state();
    let Some(source) = llm::find_source(&current, &id) else {
        return error_response(reference, "找不到這個來源");
    };
    if !matches!(source.kind.as_str(), llm::KIND_SYSTEM | llm::KIND_ACCOUNT) {
        return error_response(reference, "只有 CLI 系統來源或受管帳號能加入輪替");
    }
    let snapshot = state.registry.update_llm_sources(|sources| {
        if source.kind == llm::KIND_SYSTEM {
            sources.fallback_overrides.insert(id.clone(), enabled);
        } else if let Some(item) = sources.sources.iter_mut().find(|item| item.id == id) {
            item.fallback_enabled = enabled;
            item.updated_at = llm::now_ms();
        }
        true
    });
    state.record_system_event(format!(
        "llm source rotation {}: {id}",
        if enabled { "enabled" } else { "paused" }
    ));
    let source = source_view_value(state, &snapshot, &id);
    llm_ack(
        state,
        "llmSource.setFallbackEnabled",
        reference,
        &snapshot,
        json!({"source": source}),
    )
}

pub(super) fn llm_source_set_fallback_order(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Some(ids) = payload.get("ids").and_then(Value::as_array) else {
        return error_response(reference, "ids 必須是來源 id 陣列");
    };
    let current = state.registry.llm_sources_state();
    let mut seen = std::collections::BTreeSet::new();
    let mut requested = Vec::new();
    for value in ids {
        let Some(id) = value.as_str().map(str::trim).filter(|id| !id.is_empty()) else {
            return error_response(reference, "來源 id 無效");
        };
        let Some(source) = llm::find_source(&current, id) else {
            return error_response(reference, "輪替順序包含未知來源");
        };
        if !matches!(source.kind.as_str(), llm::KIND_SYSTEM | llm::KIND_ACCOUNT) {
            return error_response(reference, "API Key 來源不能加入 CLI 輪替");
        }
        if seen.insert(id.to_string()) {
            requested.push(id.to_string());
        }
    }
    let snapshot = state.registry.update_llm_sources(|sources| {
        sources.fallback_order = requested;
        true
    });
    state.record_system_event(String::from("llm source rotation order updated"));
    llm_ack(
        state,
        "llmSource.setFallbackOrder",
        reference,
        &snapshot,
        json!({}),
    )
}

pub(super) fn llm_source_move_fallback(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let direction = payload
        .get("direction")
        .and_then(Value::as_str)
        .unwrap_or("");
    if direction != "up" && direction != "down" {
        return error_response(reference, "direction 只能是 up 或 down");
    }
    let current = state.registry.llm_sources_state();
    let Some(source) = llm::find_source(&current, &id) else {
        return error_response(reference, "找不到這個來源");
    };
    if !matches!(source.kind.as_str(), llm::KIND_SYSTEM | llm::KIND_ACCOUNT)
        || !llm::fallback_enabled(&current, &source)
    {
        return error_response(reference, "這個來源目前不在 CLI 輪替中");
    }
    let mut order = llm::normalized_fallback_order(&current);
    let Some(index) = order.iter().position(|source_id| source_id == &id) else {
        return error_response(reference, "這個來源不在輪替順序中");
    };
    let same_provider = |source_id: &String| {
        llm::find_source(&current, source_id)
            .is_some_and(|candidate| candidate.provider == source.provider)
    };
    let target = if direction == "up" {
        order[..index].iter().rposition(same_provider)
    } else {
        order[index + 1..]
            .iter()
            .position(same_provider)
            .map(|offset| index + 1 + offset)
    };
    if let Some(target) = target {
        order.swap(index, target);
    }
    let snapshot = state.registry.update_llm_sources(|sources| {
        sources.fallback_order = order;
        true
    });
    llm_ack(
        state,
        "llmSource.moveFallback",
        reference,
        &snapshot,
        json!({}),
    )
}

pub(super) fn llm_source_login(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let current = state.registry.llm_sources_state();
    let Some(source) = llm::find_source(&current, &id) else {
        return error_response(reference, "找不到這個來源");
    };
    if source.kind == llm::KIND_API_KEY {
        return error_response(reference, "API 來源不需要登入，請直接設定金鑰");
    }
    let launched = llm::launch_login(&source, state.config.data_dir.as_deref());
    state.record_system_event(format!("llm source login window: {id}"));
    let view = source_view_value(state, &current, &id);
    let mut body = llm_ack(
        state,
        "llmSource.login",
        reference,
        &current,
        json!({"source": view, "launched": launched.is_ok()}),
    );
    if let (Err(err), Some(map)) = (launched, body.as_object_mut()) {
        map.insert(String::from("warning"), Value::String(err));
    }
    body
}

pub(super) fn llm_source_check(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let current = state.registry.llm_sources_state();
    let Some(source) = llm::find_source(&current, &id) else {
        return error_response(reference, "找不到這個來源");
    };
    let status = llm::check_source(&source, state.config.data_dir.as_deref());
    let snapshot = state.registry.update_llm_sources(|sources| {
        let still_exists =
            source.kind == llm::KIND_SYSTEM || sources.sources.iter().any(|item| item.id == id);
        if still_exists {
            sources.status.insert(id.clone(), status);
            llm::mark_duplicates(sources);
        }
        still_exists
    });
    let view = source_view_value(state, &snapshot, &id);
    llm_ack(
        state,
        "llmSource.check",
        reference,
        &snapshot,
        json!({"source": view}),
    )
}

pub(super) fn llm_source_test(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let id = payload_id(&payload);
    let current = state.registry.llm_sources_state();
    let Some(source) = current
        .sources
        .iter()
        .find(|source| source.id == id)
        .cloned()
    else {
        return error_response(reference, "找不到這個來源");
    };
    if source.kind != llm::KIND_API_KEY {
        return error_response(reference, "只有 API 來源能測試連線；帳號請用「檢查」");
    }
    let Some(dir) = state.config.data_dir.clone() else {
        return error_response(reference, "後端沒有資料目錄，讀不到金鑰");
    };
    let key = match llm::load_api_key(&dir, &id) {
        Ok(Some(key)) => key,
        Ok(None) => return error_response(reference, "這個來源還沒設定金鑰"),
        Err(err) => return error_response(reference, &err),
    };
    let test = llm::test_endpoint(&source, &key);
    drop(key);
    let ok = test.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let message = test
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    let snapshot = state.registry.update_llm_sources(|sources| {
        if !sources.sources.iter().any(|item| item.id == id) {
            return false;
        }
        let status = sources.status.entry(id.clone()).or_default();
        status.logged_in = Some(ok);
        status.error = if ok { None } else { message };
        status.checked_at = Some(llm::now_ms());
        true
    });
    let view = source_view_value(state, &snapshot, &id);
    llm_ack(
        state,
        "llmSource.test",
        reference,
        &snapshot,
        json!({"source": view, "test": test}),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::sync::Arc;

    use serde_json::Value;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    fn state_without_data_dir() -> Arc<AppState> {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        Arc::new(AppState::new(config))
    }

    fn state_with_temp_data_dir(name: &str) -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-llm-rotation-{name}-{}-{}",
            std::process::id(),
            crate::llm_sources::now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        (Arc::new(AppState::new(config)), dir)
    }

    #[test]
    fn built_in_claude_and_codex_are_always_listed_and_cannot_be_removed() {
        let state = state_without_data_dir();
        let list = execute_protocol_text(Arc::clone(&state), r#"{"kind":"llmSource.list"}"#);
        let ids = list["llmSources"]
            .as_array()
            .expect("sources")
            .iter()
            .map(|source| source["id"].as_str().unwrap_or("").to_string())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["claude", "codex"]);
        assert_eq!(list["defaults"]["claude"], "claude");
        assert_eq!(list["llmSources"][0]["inUseByAssistants"], false);
        assert_eq!(list["llmSources"][0]["fallbackEnabled"], true);
        assert_eq!(list["llmSources"][0]["blocked"], false);
        assert_eq!(
            list["fallbackOrder"],
            serde_json::json!(["claude", "codex"])
        );

        let removed = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.remove","payload":{"id":"claude"},"confirm":true}"#,
        );
        assert_eq!(removed["ok"], false);
    }

    #[test]
    fn source_list_marks_the_effective_source_used_by_an_active_session() {
        let state = state_without_data_dir();
        let _ = state.registry.ensure_active_butler_session();

        let list = execute_protocol_text(Arc::clone(&state), r#"{"kind":"llmSource.list"}"#);
        let claude = list["llmSources"]
            .as_array()
            .expect("sources")
            .iter()
            .find(|source| source["id"] == "claude")
            .expect("built-in Claude source");

        assert_eq!(claude["inUseByAssistants"], true);
    }

    #[test]
    fn removing_a_source_requires_confirm() {
        let state = state_without_data_dir();
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.remove","payload":{"id":"api-x"}}"#,
        );
        assert_eq!(response["ok"], false);
        assert_eq!(response["needsConfirm"], true);
    }

    #[test]
    fn usage_query_is_scoped_to_the_requested_source() {
        let state = state_without_data_dir();
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.usage","payload":{"id":"claude","forceRefresh":false}}"#,
        );

        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["usage"]["sourceId"], "claude");
        assert_eq!(response["usage"]["provider"], "claude");
    }

    #[test]
    fn api_sources_are_claude_only_and_selecting_one_is_remembered() {
        let state = state_without_data_dir();
        let rejected = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.upsert","payload":{"provider":"codex","kind":"apiKey","label":"x"}}"#,
        );
        assert_eq!(rejected["ok"], false);

        let created = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.upsert","payload":{"provider":"claude","kind":"apiKey","label":"ExampleLLM","baseUrl":"https://example.com/anthropic/","authStyle":"bearer","modelMap":{"opus":"model-x","sonnet":" ","other":"y"}}}"#,
        );
        assert_eq!(created["ok"], true, "{created}");
        let id = created["source"]["id"].as_str().expect("id").to_string();
        assert_eq!(
            created["source"]["baseUrl"],
            "https://example.com/anthropic"
        );
        assert_eq!(created["source"]["keySet"], false);
        assert_eq!(
            created["source"]["modelMap"],
            serde_json::json!({"opus": "model-x"})
        );

        let selected = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"llmSource.setDefault","payload":{{"provider":"claude","id":"{id}"}}}}"#
            ),
        );
        assert_eq!(selected["defaults"]["claude"], Value::String(id.clone()));

        let removed = execute_protocol_text(
            Arc::clone(&state),
            &format!(r#"{{"kind":"llmSource.remove","payload":{{"id":"{id}"}},"confirm":true}}"#),
        );
        assert_eq!(removed["ok"], true, "{removed}");
        assert_eq!(removed["defaults"]["claude"], "claude");
    }

    #[test]
    fn rotation_operations_validate_dedupe_pause_move_and_persist() {
        let (state, dir) = state_with_temp_data_dir("operations");
        let create = |label: &str| {
            execute_protocol_text(
                Arc::clone(&state),
                &format!(
                    r#"{{"kind":"llmSource.upsert","payload":{{"provider":"claude","kind":"account","label":"{label}"}}}}"#
                ),
            )["source"]["id"]
                .as_str()
                .expect("account id")
                .to_string()
        };
        let account_a = create("Account A");
        let account_b = create("Account B");

        let ordered = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"llmSource.setFallbackOrder","payload":{{"ids":["{account_b}","{account_b}","claude","{account_a}","codex"]}}}}"#
            ),
        );
        assert_eq!(ordered["ok"], true, "{ordered}");
        assert_eq!(
            ordered["fallbackOrder"],
            serde_json::json!([account_b.clone(), "claude", account_a.clone(), "codex"])
        );

        let paused = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"llmSource.setFallbackEnabled","payload":{{"id":"{account_b}","enabled":false}}}}"#
            ),
        );
        assert_eq!(paused["ok"], true, "{paused}");
        assert_eq!(paused["source"]["fallbackEnabled"], false);
        assert!(
            !paused["fallbackOrder"]
                .as_array()
                .unwrap()
                .iter()
                .any(|id| id == &Value::String(account_b.clone()))
        );

        let moved = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"llmSource.moveFallback","payload":{{"id":"{account_a}","direction":"up"}}}}"#
            ),
        );
        assert_eq!(moved["ok"], true, "{moved}");
        assert_eq!(moved["fallbackOrder"][0], account_a);

        let unknown = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.setFallbackOrder","payload":{"ids":["missing"]}}"#,
        );
        assert_eq!(unknown["ok"], false);

        drop(state);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        let reloaded = Arc::new(AppState::new(config));
        let list = execute_protocol_text(reloaded, r#"{"kind":"llmSource.list"}"#);
        assert_eq!(list["fallbackOrder"][0], account_a);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn api_key_sources_cannot_join_cli_rotation() {
        let state = state_without_data_dir();
        let created = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"llmSource.upsert","payload":{"provider":"claude","kind":"apiKey","label":"API"}}"#,
        );
        let id = created["source"]["id"].as_str().unwrap();
        let response = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"llmSource.setFallbackEnabled","payload":{{"id":"{id}","enabled":true}}}}"#
            ),
        );
        assert_eq!(response["ok"], false);
    }
}

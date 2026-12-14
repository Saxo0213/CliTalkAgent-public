use super::*;

pub(super) fn memory_save(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<SaveMemoryInput>(payload) else {
        return error_response(reference, "invalid memory save payload");
    };
    if clean_text(input.text.clone()).is_empty() {
        return error_response(reference, "memory text is required");
    }
    match state.memory().save(input) {
        Ok(entry) => {
            let event = state.record_system_event(format!("memory saved: {}", entry.id));
            json!({
                "type": "ack",
                "kind": "memory.save",
                "reference": reference,
                "ok": true,
                "memory": entry,
                "event": event,
            })
        }
        Err(err) => error_response(reference, &format!("memory save failed: {err}")),
    }
}

pub(super) fn memory_search(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<SearchMemoryInput>(payload) else {
        return error_response(reference, "invalid memory search payload");
    };
    if clean_text(input.query.clone()).is_empty() {
        return error_response(reference, "memory query is required");
    }
    match state.memory().search_ranked(input) {
        Ok(hits) => {
            let entries = hits.iter().map(|hit| hit.entry.clone()).collect::<Vec<_>>();
            json!({
                "type": "ack",
                "kind": "memory.search",
                "reference": reference,
                "ok": true,
                "memories": entries,
                "hits": hits,
            })
        }
        Err(err) => error_response(reference, &format!("memory search failed: {err}")),
    }
}

pub(super) fn memory_semantic(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<SearchMemoryInput>(payload) else {
        return error_response(reference, "invalid semantic memory payload");
    };
    if clean_text(input.query.clone()).is_empty() {
        return error_response(reference, "semantic memory query is required");
    }
    match state.memory().search_semantic_ranked(input) {
        Ok(hits) => {
            let entries = hits.iter().map(|hit| hit.entry.clone()).collect::<Vec<_>>();
            json!({
                "type": "ack",
                "kind": "memory.semantic",
                "reference": reference,
                "ok": true,
                "memories": entries,
                "hits": hits,
            })
        }
        Err(err) => error_response(reference, &format!("semantic memory search failed: {err}")),
    }
}

pub(super) fn memory_list(state: &AppState, reference: Option<String>) -> Value {
    match state.memory().list() {
        Ok(entries) => json!({
            "type": "ack",
            "kind": "memory.list",
            "reference": reference,
            "ok": true,
            "memories": entries,
        }),
        Err(err) => error_response(reference, &format!("memory list failed: {err}")),
    }
}

pub(super) fn memory_status(state: &AppState, reference: Option<String>) -> Value {
    json!({
        "type": "ack",
        "kind": "memory.status",
        "reference": reference,
        "ok": true,
        "memory": memory_status_data(state),
    })
}

pub(super) fn memory_status_data(state: &AppState) -> Value {
    let store = state.memory();
    let count = store.list().map(|entries| entries.len()).unwrap_or(0);
    json!({
        "storeEntries": count,
        "runtimeDataDir": state.config.data_dir.as_ref().map(|path| path.display().to_string()),
    })
}

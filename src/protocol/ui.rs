use super::*;

pub(super) fn ui_request(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<UiRequestPayload>(payload) else {
        return error_response(reference, "invalid ui request payload");
    };
    let request = state.create_ui_request(
        input.kind.unwrap_or_else(|| String::from("ask")),
        input.title.unwrap_or_else(|| String::from("Agent request")),
        input.message.unwrap_or_default(),
        input.options.unwrap_or_default(),
    );
    json!({
        "type": "ack",
        "kind": "ui.request",
        "reference": reference,
        "ok": true,
        "request": request,
    })
}

pub(super) fn ui_resolve(
    state: &AppState,
    reference: Option<String>,
    id: Option<String>,
    payload: Value,
) -> Value {
    let Some(id) = id.as_deref() else {
        return error_response(reference, "ui request id is required");
    };
    let Ok(input) = serde_json::from_value::<UiResolvePayload>(payload) else {
        return error_response(reference, "invalid ui resolve payload");
    };
    match state.resolve_ui_request(id, clean_text(input.response)) {
        Some(request) => json!({
            "type": "ack",
            "kind": "ui.resolve",
            "reference": reference,
            "ok": true,
            "request": request,
        }),
        None => error_response(reference, "ui request not found"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn ui_requests_can_be_created_and_resolved() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let created = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"ui.request","payload":{"kind":"permission","title":"Allow tool","message":"Run search?","options":["approve","deny"]}}"#,
        );
        let request_id = created["request"]["id"].as_str().unwrap();

        let resolved = execute_protocol_text(
            Arc::clone(&state),
            &format!(
                r#"{{"kind":"ui.resolve","id":"{}","payload":{{"response":"approve"}}}}"#,
                request_id
            ),
        );

        assert_eq!(resolved["ok"], true);
        assert_eq!(resolved["request"]["status"], "resolved");
        assert_eq!(resolved["request"]["response"], "approve");
    }
}

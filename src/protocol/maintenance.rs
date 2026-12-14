use super::*;

pub(super) fn cx_run(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<CxRequest>(payload) else {
        return error_response(reference, "invalid cx payload");
    };
    match run_cx(input, state.config.data_dir.clone()) {
        Ok(result) => json!({
            "type": "ack",
            "kind": "cx.run",
            "reference": reference,
            "ok": result.ok,
            "cx": result,
        }),
        Err(err) => error_response(reference, &err),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn cx_command_reports_validation_errors() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"cx.run","payload":{"command":"definition"}}"#,
        );

        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "cx name is required");
    }
}

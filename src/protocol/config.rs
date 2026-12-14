use super::*;

const ALLOWED_FIELDS: [&str; 6] = [
    "allowIntegratedTerminal",
    "allowAdapterExecution",
    "providerTurnTimeoutSeconds",
    "providerTurnStallSeconds",
    "providerUsageRefreshSeconds",
    "providerFailoverEnabled",
];

const TIMEOUT_MIN: i64 = 30;
const TIMEOUT_MAX: i64 = 7200;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ConfigSetPayload {
    #[serde(default)]
    updates: serde_json::Map<String, Value>,
}

/// 處理 `config.set`：套用白名單欄位、寫回 config.json（atomic write）。
/// 白名單外的欄位或型別不符整批拒絕；只做持久化，變更於重啟後生效。
pub(super) fn config_set(state: &AppState, reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<ConfigSetPayload>(payload) else {
        return error_response(reference, "invalid config payload");
    };
    if input.updates.is_empty() {
        return error_response(reference, "config updates are required");
    }

    let mut validated: serde_json::Map<String, Value> = serde_json::Map::new();
    for (key, raw) in &input.updates {
        if !ALLOWED_FIELDS.contains(&key.as_str()) {
            return error_response(reference, &format!("config field not allowed: {key}"));
        }
        match key.as_str() {
            "allowIntegratedTerminal" | "allowAdapterExecution" | "providerFailoverEnabled" => {
                let Some(flag) = raw.as_bool() else {
                    return error_response(
                        reference,
                        &format!("config field {key} must be a boolean"),
                    );
                };
                validated.insert(key.clone(), Value::Bool(flag));
            }
            "providerTurnTimeoutSeconds" => {
                let Some(seconds) = raw.as_i64() else {
                    return error_response(
                        reference,
                        &format!("config field {key} must be an integer"),
                    );
                };
                let clamped = seconds.clamp(TIMEOUT_MIN, TIMEOUT_MAX);
                validated.insert(key.clone(), Value::from(clamped));
            }
            "providerTurnStallSeconds" => {
                let Some(seconds) = raw.as_i64() else {
                    return error_response(
                        reference,
                        &format!("config field {key} must be an integer"),
                    );
                };
                let normalised = if seconds <= 0 {
                    0
                } else {
                    seconds.clamp(TIMEOUT_MIN, TIMEOUT_MAX)
                };
                validated.insert(key.clone(), Value::from(normalised));
            }
            "providerUsageRefreshSeconds" => {
                let Some(seconds) = raw.as_i64() else {
                    return error_response(
                        reference,
                        &format!("config field {key} must be an integer"),
                    );
                };
                validated.insert(key.clone(), Value::from(seconds.clamp(60, 3600)));
            }
            _ => unreachable!("field already checked against whitelist"),
        }
    }

    let Some(data_dir) = state.config.data_dir.clone() else {
        return error_response(reference, "data directory is not configured");
    };
    let config_path = data_dir.join("config.json");
    let mut document = match read_config_document(&config_path) {
        Ok(value) => value,
        Err(err) => return error_response(reference, &err),
    };

    for (key, value) in validated {
        document.insert(key, value);
    }

    if let Err(err) = write_config_document(&config_path, &document) {
        return error_response(reference, &err);
    }

    let event = state.record_system_event("config updated via settings panel");
    json!({
        "type": "ack",
        "kind": "config.set",
        "reference": reference,
        "ok": true,
        "config": Value::Object(document),
        "restartRequired": true,
        "event": event,
    })
}

/// 讀取 config.json 為 JSON 物件；檔案不存在時以目前的 `RuntimeConfig` 預設為底。
fn read_config_document(path: &PathBuf) -> Result<serde_json::Map<String, Value>, String> {
    if !path.exists() {
        let defaults = crate::config::RuntimeConfig::default();
        let value = serde_json::to_value(&defaults)
            .map_err(|err| format!("failed to build default config: {err}"))?;
        return match value {
            Value::Object(map) => Ok(map),
            _ => Err(String::from("default config is not an object")),
        };
    }
    let raw =
        fs::read_to_string(path).map_err(|err| format!("failed to read config.json: {err}"))?;
    let raw = raw.trim_start_matches('\u{feff}');
    let value: Value =
        serde_json::from_str(raw).map_err(|err| format!("config.json is not valid JSON: {err}"))?;
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(String::from("config.json is not a JSON object")),
    }
}

/// 以 atomic write 寫回 config.json：先寫 `.tmp` 再 rename。
fn write_config_document(
    path: &PathBuf,
    document: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create data directory: {err}"))?;
    }
    let raw = serde_json::to_string_pretty(document)
        .map_err(|err| format!("failed to serialize config: {err}"))?;
    let tmp = crate::atomic_write::unique_tmp_path(path);
    fs::write(&tmp, raw).map_err(|err| format!("failed to write config.tmp: {err}"))?;
    fs::rename(&tmp, path).map_err(|err| format!("failed to commit config.json: {err}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    fn temp_state(tag: &str) -> (Arc<AppState>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "clitalk-rust-config-set-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::create_dir_all(&dir);
        let mut config = RuntimeConfig::default();
        config.data_dir = Some(dir.clone());
        (Arc::new(AppState::new(config)), dir)
    }

    #[test]
    fn config_set_persists_whitelisted_fields() {
        let (state, dir) = temp_state("persist");
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"allowIntegratedTerminal":true}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["config"]["allowIntegratedTerminal"], true);
        assert_eq!(response["restartRequired"], true);

        let raw = fs::read_to_string(dir.join("config.json")).expect("config.json written");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["allowIntegratedTerminal"], true);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_accepts_the_new_failover_flag() {
        let (state, dir) = temp_state("provider-failover");
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"providerFailoverEnabled":false}},"confirm":true}"#,
        );

        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["config"]["providerFailoverEnabled"], false);
        let raw = fs::read_to_string(dir.join("config.json")).expect("config.json written");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["providerFailoverEnabled"], false);

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_rejects_fields_outside_whitelist() {
        let (state, dir) = temp_state("reject");
        for field in [
            "host",
            "port",
            "authToken",
            "dataDir",
            "sessionQuotaManagementEnabled",
            "providerSwitchThresholdPercent",
        ] {
            let body = format!(
                r#"{{"kind":"config.set","payload":{{"updates":{{"{field}":"x"}}}},"confirm":true}}"#
            );
            let response = execute_protocol_text(Arc::clone(&state), &body);
            assert_eq!(response["ok"], false, "{field} should be rejected");
            assert!(
                response["error"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("not allowed"),
                "{field} error should mention not allowed"
            );
        }
        assert!(!dir.join("config.json").exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_clamps_timeout_values() {
        let (state, dir) = temp_state("clamp");
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"providerTurnTimeoutSeconds":99999}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true);
        assert_eq!(response["config"]["providerTurnTimeoutSeconds"], 7200);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_accepts_turn_stall_seconds_including_disable() {
        let (state, dir) = temp_state("stall");
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"providerTurnStallSeconds":180}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["config"]["providerTurnStallSeconds"], 180);

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"providerTurnStallSeconds":0}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(
            response["config"]["providerTurnStallSeconds"], 0,
            "0 ＝停用停滯偵測，必須原樣保留"
        );

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"providerTurnStallSeconds":99999}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true, "{response}");
        assert_eq!(response["config"]["providerTurnStallSeconds"], 7200);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_preserves_existing_fields() {
        let (state, dir) = temp_state("preserve");
        fs::write(
            dir.join("config.json"),
            r#"{"host":"0.0.0.0","port":4999,"customField":"keep-me","allowIntegratedTerminal":false}"#,
        )
        .expect("seed config");

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{"allowIntegratedTerminal":true}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], true);

        let raw = fs::read_to_string(dir.join("config.json")).expect("config.json");
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed["allowIntegratedTerminal"], true);
        assert_eq!(parsed["host"], "0.0.0.0");
        assert_eq!(parsed["port"], 4999);
        assert_eq!(parsed["customField"], "keep-me");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn config_set_requires_updates() {
        let (state, dir) = temp_state("empty");
        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"config.set","payload":{"updates":{}},"confirm":true}"#,
        );
        assert_eq!(response["ok"], false);
        let _ = fs::remove_dir_all(dir);
    }
}

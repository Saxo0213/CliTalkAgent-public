use super::*;
use crate::adapters::login_command;

pub(super) fn adapter_preview(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    let Ok(input) = serde_json::from_value::<AdapterPreviewPayload>(payload) else {
        return error_response(reference, "invalid adapter preview payload");
    };
    let Some(provider) = parse_provider(&input.provider) else {
        return error_response(reference, "unknown provider");
    };
    let prompt = clean_text(input.prompt);
    if prompt.is_empty() {
        return error_response(reference, "prompt is required");
    }
    let command = match build_adapter_api_command(
        state,
        &provider,
        AdapterPrompt {
            system_prompt: input.system_prompt,
            user_prompt: prompt,
        },
        input
            .cwd
            .map(clean_text)
            .filter(|value| !value.is_empty())
            .map(Into::into),
    ) {
        Ok(command) => command,
        Err(err) => return error_response(reference, &err),
    };
    let args = redacted_preview_args(&command.args);
    let stdin_length = command.stdin.as_ref().map_or(0, String::len);
    json!({
        "type": "ack",
        "kind": "adapter.preview",
        "reference": reference,
        "ok": true,
        "provider": provider_name(&provider),
        "command": {
            "program": command.program,
            "args": args,
            "cwd": command.cwd.map(|path| path.display().to_string()),
            "stdinPresent": command.stdin.is_some(),
            "stdinLength": stdin_length,
        }
    })
}

pub(super) fn adapter_execute(
    state: &AppState,
    reference: Option<String>,
    payload: Value,
) -> Value {
    if !state.config.allow_adapter_execution {
        return error_response(reference, "adapter execution is disabled");
    }
    let Ok(input) = serde_json::from_value::<AdapterPreviewPayload>(payload) else {
        return error_response(reference, "invalid adapter execution payload");
    };
    let Some(provider) = parse_provider(&input.provider) else {
        return error_response(reference, "unknown provider");
    };
    let prompt = clean_text(input.prompt);
    if prompt.is_empty() {
        return error_response(reference, "prompt is required");
    }
    let command = match build_adapter_api_command(
        state,
        &provider,
        AdapterPrompt {
            system_prompt: input.system_prompt,
            user_prompt: prompt,
        },
        input
            .cwd
            .map(clean_text)
            .filter(|value| !value.is_empty())
            .map(Into::into),
    ) {
        Ok(command) => command,
        Err(err) => return error_response(reference, &err),
    };
    match ProcessRunner::run(ProcessRequest {
        program: command.program,
        args: command.args,
        cwd: command.cwd,
        timeout: Some(Duration::from_secs(
            input
                .timeout_seconds
                .unwrap_or(state.config.provider_turn_timeout_seconds)
                .clamp(1, 7200),
        )),
        env: command.env,
        stdin: command.stdin,
        env_remove: command.env_remove,
        env_clear: false,
    }) {
        Ok(result) if result.code == Some(0) => {
            match parse_turn_output(&provider, &result.stdout) {
                Ok(turn) => {
                    let event = state.record_assistant_event(turn.text.clone());
                    json!({
                        "type": "turn",
                        "kind": "adapter.execute",
                        "reference": reference,
                        "ok": true,
                        "provider": provider_name(&provider),
                        "turn": {
                            "text": turn.text,
                            "providerSessionId": turn.provider_session_id,
                        },
                        "event": event,
                        "code": result.code,
                        "stdout": result.stdout,
                        "stderr": result.stderr,
                        "timedOut": result.timed_out,
                    })
                }
                Err(err) => json!({
                    "type": "turn",
                    "kind": "adapter.execute",
                    "reference": reference,
                    "ok": false,
                    "provider": provider_name(&provider),
                    "error": err,
                    "code": result.code,
                    "stdout": result.stdout,
                    "stderr": result.stderr,
                    "timedOut": result.timed_out,
                }),
            }
        }
        Ok(result) => {
            if result.timed_out {
                if let Ok(turn) = parse_turn_output(&provider, &result.stdout) {
                    let event = state.record_assistant_event(turn.text.clone());
                    return json!({
                        "type": "turn",
                        "kind": "adapter.execute",
                        "reference": reference,
                        "ok": false,
                        "provider": provider_name(&provider),
                        "turn": {
                            "text": turn.text,
                            "providerSessionId": turn.provider_session_id,
                        },
                        "event": event,
                        "partial": true,
                        "error": "adapter execution timed out after partial output",
                        "code": result.code,
                        "stdout": result.stdout,
                        "stderr": result.stderr,
                        "timedOut": true,
                    });
                }
            }
            let detail = adapter_failure_detail(&result);
            json!({
                "type": "turn",
                "kind": "adapter.execute",
                "reference": reference,
                "ok": false,
                "provider": provider_name(&provider),
                "error": detail,
                "code": result.code,
                "stdout": result.stdout,
                "stderr": result.stderr,
                "timedOut": result.timed_out,
            })
        }
        Err(err) => error_response(reference, &format!("adapter execution failed: {err}")),
    }
}

fn build_adapter_api_command(
    state: &AppState,
    provider: &Provider,
    prompt: AdapterPrompt,
    cwd: Option<PathBuf>,
) -> Result<crate::adapters::AdapterCommand, String> {
    let profile = build_adapter_profile(state, provider, None, None, false, None)
        .map_err(|err| err.to_string())?;
    let mut command =
        turn_command_from_parts_with_profile(provider, prompt, cwd, None, Some(&profile));
    command.env = crate::llm_sources::provider_runtime_env(
        &state.registry.llm_sources_state(),
        provider,
        state.config.data_dir.as_deref(),
    )?;
    command.env_remove = crate::llm_sources::provider_runtime_env_remove(
        &state.registry.llm_sources_state(),
        provider,
    )?;
    Ok(command)
}

fn redacted_preview_args(args: &[String]) -> Vec<String> {
    let mut redact_next = false;
    args.iter()
        .map(|arg| {
            if redact_next {
                redact_next = false;
                return String::from("<redacted>");
            }
            if matches!(
                arg.as_str(),
                "-c" | "-p" | "--append-system-prompt" | "--agents" | "--mcp-config"
            ) {
                redact_next = true;
            }
            arg.clone()
        })
        .collect()
}

fn adapter_failure_detail(result: &crate::process_runner::ProcessResult) -> String {
    if result.timed_out {
        return String::from("adapter execution timed out");
    }
    let stderr = result.stderr.trim();
    if !stderr.is_empty() {
        return stderr.to_string();
    }
    let stdout = result.stdout.trim();
    if !stdout.is_empty() {
        return stdout.to_string();
    }
    format!("adapter exited with code {:?}", result.code)
}

pub(super) fn provider_login(reference: Option<String>, payload: Value) -> Value {
    let Ok(input) = serde_json::from_value::<ProviderLoginPayload>(payload) else {
        return error_response(reference, "invalid provider login payload");
    };
    let Some(provider) = parse_provider(&input.provider) else {
        return error_response(reference, "unknown provider");
    };
    let login = login_command(provider.clone());
    let args = login.args.iter().map(String::as_str).collect::<Vec<_>>();
    let launched = launch_provider_login(&login.program, &args);
    let command = json!({
        "program": login.program,
        "args": login.args,
        "note": if launched.is_ok() {
            "Interactive login window was opened."
        } else {
            "Run this in an interactive terminal if the login window could not be opened."
        }
    });
    if let Err(err) = launched {
        return json!({
            "type": "ack",
            "kind": "provider.login",
            "reference": reference,
            "ok": true,
            "provider": provider_name(&provider),
            "command": command,
            "warning": err,
        });
    }
    json!({
        "type": "ack",
        "kind": "provider.login",
        "reference": reference,
        "ok": true,
        "provider": provider_name(&provider),
        "command": command,
        "launched": true,
    })
}

pub(super) fn launch_provider_login(program: &str, args: &[&str]) -> Result<(), String> {
    #[cfg(windows)]
    {
        let command_line = std::iter::once(program)
            .chain(args.iter().copied())
            .collect::<Vec<_>>()
            .join(" ");
        return Command::new("cmd")
            .args([
                "/C",
                "start",
                "CliTalkAgent Login",
                "cmd",
                "/K",
                &command_line,
            ])
            .spawn()
            .map(|_| ())
            .map_err(|err| err.to_string());
    }

    #[cfg(not(windows))]
    {
        let _ = program;
        let _ = args;
        Err(String::from(
            "interactive login launch is only implemented on Windows",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::redacted_preview_args;
    use std::sync::Arc;

    use crate::config::RuntimeConfig;
    use crate::model::Provider;
    use crate::protocol::execute_protocol_text;
    use crate::state::AppState;

    #[test]
    fn adapter_execution_can_be_disabled() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        config.allow_adapter_execution = false;
        let state = Arc::new(AppState::new(config));

        let response = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"adapter.execute","payload":{"provider":"claude","prompt":"hello"},"confirm":true}"#,
        );

        assert_eq!(response["ok"], false);
        assert_eq!(response["error"], "adapter execution is disabled");
    }

    #[test]
    fn preview_redacts_prompt_and_config_values() {
        assert_eq!(
            redacted_preview_args(&[
                String::from("exec"),
                String::from("-c"),
                String::from("mcp_servers.secret.env.TOKEN=top-secret"),
                String::from("-p"),
                String::from("private prompt"),
            ]),
            vec!["exec", "-c", "<redacted>", "-p", "<redacted>"]
        );
    }

    #[test]
    fn adapter_preview_and_execute_support_codex_without_leaking_prompt() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = Arc::new(AppState::new(config));

        let preview = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"adapter.preview","payload":{"provider":"codex","prompt":"secret prompt"}}"#,
        );
        assert_eq!(preview["ok"], true, "{preview}");
        assert_eq!(preview["provider"], "codex");
        assert_eq!(preview["command"]["stdinPresent"], true);
        assert_eq!(preview["command"]["stdinLength"], 13);
        assert!(
            !preview["command"]["args"]
                .to_string()
                .contains("secret prompt")
        );

        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("codex")
            .join("success.jsonl");
        let fake = std::env::temp_dir().join(format!(
            "clitalk-fake-codex-{}-{}.cmd",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::write(
            &fake,
            format!("@echo off\r\ntype \"{}\"\r\n", fixture.display()),
        )
        .expect("write fake codex");
        let _override = crate::adapters::set_test_provider_executable(
            Provider::Codex,
            String::from("cmd"),
            vec![String::from("/C"), fake.display().to_string()],
        );
        let executed = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"adapter.execute","payload":{"provider":"codex","prompt":"hello"},"confirm":true}"#,
        );
        assert_eq!(executed["ok"], true, "{executed}");
        assert_eq!(executed["turn"]["text"], "第一段\n第二段");
        assert_eq!(executed["turn"]["providerSessionId"], "thread_fixture_123");
        let _ = std::fs::remove_file(fake);

        let claude_preview = execute_protocol_text(
            Arc::clone(&state),
            r#"{"kind":"adapter.preview","payload":{"provider":"claude","prompt":"hello"}}"#,
        );
        assert_eq!(claude_preview["ok"], true);
        assert_eq!(claude_preview["command"]["program"], "claude");
    }
}

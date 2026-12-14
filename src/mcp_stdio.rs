use std::io::{self, BufRead, Write};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::mcp_bridge::{McpCall, handle_mcp_call, list_mcp_tools};
use crate::mcp_manifest::ManifestTool;
use crate::state::AppState;
use crate::version::runtime_version;

const JSONRPC: &str = "2.0";

/// 執行 MCP stdio 橋接。`manifest` 只用來組 `tools/list` 的展示描述；
/// `tools/call` 一律轉發回常駐後端執行。
pub fn run_mcp_stdio(state: Arc<AppState>, manifest: Vec<ManifestTool>) -> io::Result<()> {
    let stdin = io::stdin();
    let mut reader = io::BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = stdout.lock();

    while let Some(message) = read_mcp_message(&mut reader)? {
        if let Some(response) = handle_mcp_request(&state, &manifest, &message.body) {
            write_mcp_message(&mut writer, &message.format, &response)?;
        }
    }

    Ok(())
}

pub fn handle_mcp_request(
    state: &AppState,
    manifest: &[ManifestTool],
    raw: &str,
) -> Option<String> {
    let Ok(request) = serde_json::from_str::<Value>(raw.trim()) else {
        return Some(error_response(Value::Null, -32700, "Parse error").to_string());
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return Some(error_response(id, -32600, "Invalid Request").to_string());
    };

    if id.is_null() && method.starts_with("notifications/") {
        return None;
    }

    let response = match method {
        "initialize" => json!({
            "jsonrpc": JSONRPC,
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {
                        "listChanged": false
                    }
                },
                "serverInfo": {
                    "name": "clitalk-rust",
                    "version": runtime_version(&state.runtime_root)
                }
            }
        }),
        "ping" => json!({
            "jsonrpc": JSONRPC,
            "id": id,
            "result": {}
        }),
        "tools/list" => json!({
            "jsonrpc": JSONRPC,
            "id": id,
            "result": {
                "tools": mcp_tool_descriptors(manifest)
            }
        }),
        "tools/call" => handle_tools_call(state, id, request.get("params").cloned()),
        _ => error_response(id, -32601, "Method not found"),
    };

    Some(response.to_string())
}

fn handle_tools_call(state: &AppState, id: Value, params: Option<Value>) -> Value {
    let Some(params) = params else {
        return error_response(id, -32602, "Missing params");
    };
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return error_response(id, -32602, "Tool name is required");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let result = handle_mcp_call(
        state,
        McpCall {
            tool: name.to_string(),
            args,
        },
    );
    let is_error = result.get("ok").and_then(Value::as_bool) == Some(false);
    json!({
        "jsonrpc": JSONRPC,
        "id": id,
        "result": {
            "content": [
                {
                    "type": "text",
                    "text": serde_json::to_string_pretty(&result).unwrap_or_else(|_| result.to_string())
                }
            ],
            "isError": is_error
        }
    })
}

/// 組出 `tools/list` 的工具描述：硬編工具（schema 由 `mcp_bridge::input_schema_for` 提供）
/// ＋ manifest 條目（自帶 `inputSchema`）。
fn mcp_tool_descriptors(manifest: &[ManifestTool]) -> Vec<Value> {
    let hardcoded = list_mcp_tools().into_iter().map(|tool| {
        json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": crate::mcp_bridge::input_schema_for(&tool.name),
        })
    });
    let manifest_entries = manifest.iter().map(|tool| {
        json!({
            "name": tool.name,
            "description": tool.description,
            "inputSchema": tool.input_schema,
        })
    });
    hardcoded.chain(manifest_entries).collect()
}

fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": JSONRPC,
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum McpMessageFormat {
    ContentLength,
    JsonLine,
}

struct McpMessage {
    body: String,
    format: McpMessageFormat,
}

fn read_mcp_message<R: BufRead>(reader: &mut R) -> io::Result<Option<McpMessage>> {
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if trimmed.trim_start().starts_with('{') {
            return Ok(Some(McpMessage {
                body: trimmed.to_string(),
                format: McpMessageFormat::JsonLine,
            }));
        }
        headers.push(trimmed.to_string());
    }

    let content_length = headers
        .iter()
        .find_map(|header| {
            let (name, value) = header.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    if content_length == 0 {
        return Ok(None);
    }

    let mut buffer = vec![0_u8; content_length];
    reader.read_exact(&mut buffer)?;
    Ok(Some(McpMessage {
        body: String::from_utf8_lossy(&buffer).to_string(),
        format: McpMessageFormat::ContentLength,
    }))
}

fn write_mcp_message<W: Write>(
    writer: &mut W,
    format: &McpMessageFormat,
    body: &str,
) -> io::Result<()> {
    match format {
        McpMessageFormat::ContentLength => {
            write!(
                writer,
                "Content-Length: {}\r\n\r\n{}",
                body.as_bytes().len(),
                body
            )?;
        }
        McpMessageFormat::JsonLine => {
            writeln!(writer, "{body}")?;
        }
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::{Value, json};

    use crate::config::RuntimeConfig;
    use crate::mcp_manifest::{ManifestProtocolSpec, ManifestTool};
    use crate::state::AppState;

    use super::{McpMessageFormat, handle_mcp_request, read_mcp_message, write_mcp_message};

    #[test]
    fn handles_initialize_and_tool_list() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let response = handle_mcp_request(
            &state,
            &[],
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string(),
        )
        .expect("initialize response");
        let parsed: Value = serde_json::from_str(&response).expect("json");
        assert_eq!(parsed["result"]["serverInfo"]["name"], "clitalk-rust");

        let response = handle_mcp_request(
            &state,
            &[],
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string(),
        )
        .expect("tools response");
        let parsed: Value = serde_json::from_str(&response).expect("json");
        assert!(parsed["result"]["tools"].as_array().unwrap().len() >= 1);
    }

    #[test]
    fn calls_mcp_tool_through_json_rpc() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);

        let response = handle_mcp_request(
            &state,
            &[],
            &json!({
                "jsonrpc":"2.0",
                "id":3,
                "method":"tools/call",
                "params": {
                    "name": "permission_policy",
                    "arguments": {}
                }
            })
            .to_string(),
        )
        .expect("tool response");
        let parsed: Value = serde_json::from_str(&response).expect("json");
        assert_eq!(parsed["result"]["isError"], false);
        assert!(
            parsed["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("permission")
        );
    }

    /// manifest 工具出現在 `tools/list`，且帶著它自己宣告的 `inputSchema`。
    #[test]
    fn manifest_tool_appears_in_tools_list_with_its_own_schema() {
        let mut config = RuntimeConfig::default();
        config.data_dir = None;
        let state = AppState::new(config);
        let manifest = vec![ManifestTool {
            name: String::from("list_schedules"),
            description: String::from("列出排程"),
            input_schema: json!({"type": "object", "properties": {"includeArchived": {"type":"boolean"}}}),
            protocol: ManifestProtocolSpec {
                kind: String::from("query"),
                resource: Some(String::from("schedules")),
                payload_map: serde_json::Map::new(),
            },
            confirm_required: false,
        }];

        let response = handle_mcp_request(
            &state,
            &manifest,
            &json!({"jsonrpc":"2.0","id":9,"method":"tools/list"}).to_string(),
        )
        .expect("tools response");
        let parsed: Value = serde_json::from_str(&response).expect("json");
        let tools = parsed["result"]["tools"].as_array().expect("tools array");
        let entry = tools
            .iter()
            .find(|tool| tool["name"] == "list_schedules")
            .expect("manifest tool listed");
        assert_eq!(
            entry["inputSchema"]["properties"]["includeArchived"]["type"],
            "boolean"
        );
    }

    #[test]
    fn preserves_json_line_response_format() {
        let raw = br#"{"jsonrpc":"2.0","id":1,"method":"ping"}
"#;
        let mut reader = Cursor::new(raw);
        let message = read_mcp_message(&mut reader)
            .expect("read message")
            .expect("message");
        assert_eq!(message.format, McpMessageFormat::JsonLine);

        let mut output = Vec::new();
        write_mcp_message(&mut output, &message.format, r#"{"ok":true}"#).expect("write response");
        assert_eq!(String::from_utf8(output).expect("utf8"), "{\"ok\":true}\n");
    }

    #[test]
    fn preserves_content_length_response_format() {
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let raw = format!("Content-Length: {}\r\n\r\n{}", body.as_bytes().len(), body);
        let mut reader = Cursor::new(raw.as_bytes());
        let message = read_mcp_message(&mut reader)
            .expect("read message")
            .expect("message");
        assert_eq!(message.format, McpMessageFormat::ContentLength);

        let mut output = Vec::new();
        write_mcp_message(&mut output, &message.format, r#"{"ok":true}"#).expect("write response");
        assert_eq!(
            String::from_utf8(output).expect("utf8"),
            "Content-Length: 11\r\n\r\n{\"ok\":true}"
        );
    }
}

use std::io::{self, BufRead, Write};

use laminate_core::{
    backend::EdaBackend,
    command::{Command, CommandResult},
    error::EdaError,
};
use laminate_easyeda::file::EasyedaFileBackend;
use serde_json::{json, Value};

const PROTOCOL_VERSION: &str = "2024-11-05";

fn execute(command: Command) -> Result<CommandResult, EdaError> {
    EasyedaFileBackend.execute(&crate::envelope(command))
}

fn string_arg(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("missing string argument: {key}"))
}

fn command_for(name: &str, args: &Value) -> Result<Command, String> {
    match name {
        "health" => Ok(Command::Health),
        "project_info" => Ok(Command::ProjectInfo {
            path: string_arg(args, "path")?,
        }),
        "netlist_export" => Ok(Command::NetlistExport {
            path: string_arg(args, "path")?,
        }),
        "pcb_netlist_export" => Ok(Command::PcbNetlistExport {
            path: string_arg(args, "path")?,
        }),
        "netlist_diff" => Ok(Command::NetlistDiff {
            schematic: string_arg(args, "schematic")?,
            pcb: string_arg(args, "pcb")?,
        }),
        other => Err(format!("unknown tool: {other}")),
    }
}

fn tool(name: &str, description: &str, required: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    for key in required {
        properties.insert(
            (*key).to_string(),
            json!({ "type": "string", "description": format!("Path to the {key} source") }),
        );
    }
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
        }
    })
}

fn tools() -> Vec<Value> {
    vec![
        tool("health", "Check Laminate backend health", &[]),
        tool("project_info", "Inspect an EasyEDA project path", &["path"]),
        tool(
            "netlist_export",
            "Export a schematic netlist from .eprj3/.esch2 files",
            &["path"],
        ),
        tool(
            "pcb_netlist_export",
            "Export a PCB netlist from .epcb2 files",
            &["path"],
        ),
        tool(
            "netlist_diff",
            "Compare schematic and PCB netlists by designator and pin",
            &["schematic", "pcb"],
        ),
    ]
}

fn error(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// Handles one JSON-RPC message. Notifications return `None` because MCP
/// notifications must not produce a response on stdout.
pub fn handle_message(request: &Value) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");

    if method.starts_with("notifications/") {
        return None;
    }
    let Some(id) = id else {
        return None;
    };

    match method {
        "initialize" => Some(success(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "laminate",
                    "version": laminate_core::SCHEMA_VERSION,
                }
            }),
        )),
        "ping" => Some(success(id, json!({}))),
        "tools/list" => Some(success(id, json!({ "tools": tools() }))),
        "tools/call" => {
            let params = request.get("params").unwrap_or(&Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").unwrap_or(&Value::Null);
            let command = match command_for(name, arguments) {
                Ok(command) => command,
                Err(message) => return Some(error(id, -32602, message)),
            };
            match execute(command) {
                Ok(result) => Some(success(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&result.data).unwrap()
                        }],
                        "isError": false
                    }),
                )),
                Err(err) => Some(success(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": err.to_string() }],
                        "isError": true
                    }),
                )),
            }
        }
        _ => Some(error(id, -32601, format!("method not found: {method}"))),
    }
}

pub fn run() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut output = stdout.lock();
    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            break;
        };
        if line.trim().is_empty() {
            continue;
        }
        let Ok(request) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(response) = handle_message(&request) {
            let Ok(encoded) = serde_json::to_string(&response) else {
                continue;
            };
            if writeln!(output, "{encoded}").is_err() || output.flush().is_err() {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("laminate-easyeda")
            .join("tests/fixtures")
            .join(name)
            .to_string_lossy()
            .to_string()
    }

    #[test]
    fn initialize_returns_protocol_capabilities() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": PROTOCOL_VERSION }
        }))
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(response["result"]["serverInfo"]["name"], "laminate");
        assert!(response["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn notifications_do_not_produce_responses() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }));
        assert!(response.is_none());
    }

    #[test]
    fn tools_list_exposes_all_commands() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }))
        .unwrap();
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "health",
                "project_info",
                "netlist_export",
                "pcb_netlist_export",
                "netlist_diff"
            ]
        );
    }

    #[test]
    fn tool_call_exports_netlist() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "netlist_export",
                "arguments": { "path": fixture("mini/mini.eprj3") }
            }
        }))
        .unwrap();
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let netlist: Value = serde_json::from_str(text).unwrap();
        assert_eq!(netlist["nets"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn unknown_tool_returns_invalid_params() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "unknown", "arguments": {} }
        }))
        .unwrap();
        assert_eq!(response["error"]["code"], -32602);
    }
}

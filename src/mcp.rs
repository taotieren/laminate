use std::{
    collections::HashMap,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
};

use laminate_core::{
    analysis::{project_thermal_input, CadExporter, PowerModel, ThermalInput, ThermalSolver},
    backend::EdaBackend,
    command::{Command, CommandResult},
    domain::Capabilities,
    error::EdaError,
    netlist::validate_netlist,
    verification::{verify, ThermalContext, VerificationContext},
};
use laminate_3d::SimpleCadExporter;
use laminate_easyeda::{
    bridge::EasyedaBridgeBackend, cli::EasyedaCliBackend, file::EasyedaFileBackend,
};
use laminate_thermal::SimpleThermalSolver;
use laminate_verification::default_rules;
use serde_json::{json, Value};

const SUPPORTED_VERSIONS: &[&str] = &[
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
    "2026-07-28",
];
const DEFAULT_LEGACY_VERSION: &str = "2025-11-25";
const DEFAULT_MODERN_VERSION: &str = "2026-07-28";

const MODERN_VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

fn is_supported_version(version: &str) -> bool {
    SUPPORTED_VERSIONS.contains(&version)
}

/// Modern MCP reads the protocol version from `params._meta` using the
/// namespaced key. The plain top-level `_meta.protocolVersion` form is also
/// accepted so pre-release clients can interoperate.
fn request_version(request: &Value) -> Option<&str> {
    if let Some(version) = request
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get(MODERN_VERSION_KEY))
        .and_then(Value::as_str)
    {
        return Some(version);
    }
    request
        .get("params")
        .and_then(|params| params.get("_meta"))
        .and_then(|meta| meta.get("protocolVersion"))
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .get("_meta")
                .and_then(|meta| meta.get("protocolVersion"))
                .and_then(Value::as_str)
        })
}

fn negotiated_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(version) if is_supported_version(version) => SUPPORTED_VERSIONS
            .iter()
            .find(|candidate| **candidate == version)
            .copied()
            .unwrap_or(DEFAULT_LEGACY_VERSION),
        _ => DEFAULT_LEGACY_VERSION,
    }
}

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
        tool("capabilities", "List Laminate features and write support", &[]),
        tool("doctor", "Check schema version and available backends", &[]),
        tool(
            "netlist_validate",
            "Validate netlist invariants for a schematic or PCB project",
            &["path"],
        ),
        tool(
            "thermal_input",
            "Project a netlist into thermal analysis input with placed components",
            &["path"],
        ),
        tool(
            "thermal_profile",
            "Solve a steady-state thermal profile for a placed project",
            &["path"],
        ),
        tool(
            "cad_export",
            "Export an ASCII STL from the placed project geometry",
            &["path"],
        ),
        tool(
            "verify_thermal",
            "Run thermal verification rules and return a report",
            &["path"],
        ),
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

fn thermal_input_from_args(args: &Value) -> Result<ThermalInput, String> {
    let path = string_arg(args, "path")?;
    let kind = args
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("schematic");
    let netlist = match kind {
        "schematic" => laminate_easyeda::parser::parse_eprj3_netlist(&path)
            .map_err(|err| err.to_string())?,
        "pcb" => laminate_easyeda::parser::parse_epcb2_netlist(&path)
            .map_err(|err| err.to_string())?,
        other => return Err(format!("unknown netlist kind: {other}")),
    };
    let model = PowerModel {
        default_power_w: args
            .get("default_power_w")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        overrides: HashMap::new(),
    };
    let ambient_c = args
        .get("ambient_c")
        .and_then(Value::as_f64)
        .unwrap_or(25.0);
    Ok(project_thermal_input(&netlist, &model, ambient_c))
}

fn tool_data(name: &str, args: &Value) -> Result<Value, String> {
    match name {
        "capabilities" => serde_json::to_value(Capabilities {
            features: vec![
                "schematic_netlist".into(),
                "pcb_netlist".into(),
                "netlist_diff".into(),
                "netlist_validate".into(),
                "thermal_input".into(),
                "thermal_profile".into(),
                "cad_export".into(),
                "verification".into(),
                "mcp_stdio".into(),
                "mcp_http".into(),
            ],
            supports_write: false,
        })
        .map_err(|err| err.to_string()),
        "doctor" => Ok(json!({
            "schema_version": laminate_core::SCHEMA_VERSION,
            "status": "ok",
            "backends": [
                EasyedaFileBackend.id(),
                EasyedaCliBackend.id(),
                EasyedaBridgeBackend::new().id(),
            ],
        })),
        "netlist_validate" => {
            let path = string_arg(args, "path")?;
            let kind = args
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("schematic");
            let netlist = match kind {
                "schematic" => laminate_easyeda::parser::parse_eprj3_netlist(&path)
                    .map_err(|err| err.to_string())?,
                "pcb" => laminate_easyeda::parser::parse_epcb2_netlist(&path)
                    .map_err(|err| err.to_string())?,
                other => return Err(format!("unknown netlist kind: {other}")),
            };
            let validation = validate_netlist(&netlist);
            Ok(json!({
                "valid": validation.is_ok(),
                "error": validation.err().map(|err| err.to_string()),
                "components": netlist.components.len(),
                "nets": netlist.nets.len(),
                "warnings": netlist.warnings,
            }))
        }
        "thermal_input" => serde_json::to_value(thermal_input_from_args(args)?)
            .map_err(|err| err.to_string()),
        "thermal_profile" => {
            let input = thermal_input_from_args(args)?;
            let profile = SimpleThermalSolver::default()
                .solve(&input)
                .map_err(|err| err.to_string())?;
            serde_json::to_value(profile).map_err(|err| err.to_string())
        }
        "cad_export" => {
            let input = thermal_input_from_args(args)?;
            let artifact = SimpleCadExporter::default()
                .export(&input)
                .map_err(|err| err.to_string())?;
            Ok(json!({
                "format": artifact.format,
                "name": artifact.name,
                "bytes": artifact.bytes.len(),
                "content": String::from_utf8_lossy(&artifact.bytes),
            }))
        }
        "verify_thermal" => {
            let input = thermal_input_from_args(args)?;
            let profile = SimpleThermalSolver::default()
                .solve(&input)
                .map_err(|err| err.to_string())?;
            let context = VerificationContext {
                thermal: Some(ThermalContext { input, profile }),
            };
            let rules = default_rules();
            let refs: Vec<&dyn laminate_core::verification::VerificationRule> =
                rules.iter().map(|rule| rule.as_ref()).collect();
            let report = verify(&context, &refs);
            serde_json::to_value(report).map_err(|err| err.to_string())
        }
        _ => {
            let command = command_for(name, args)?;
            let result = execute(command).map_err(|err| err.to_string())?;
            Ok(result.data)
        }
    }
}

fn unsupported_version(id: Value, requested: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32022,
            "message": "Unsupported protocol version",
            "data": {
                "supported": SUPPORTED_VERSIONS,
                "requested": requested
            }
        }
    })
}

fn server_info() -> Value {
    json!({
        "name": "laminate",
        "version": laminate_core::SCHEMA_VERSION,
    })
}

/// Handles one JSON-RPC message. Notifications return `None` because MCP
/// notifications must not produce a response on stdout.
pub fn handle_message(request: &Value) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let meta_version = request_version(request);

    if method.starts_with("notifications/") {
        return None;
    }
    let Some(id) = id else {
        return None;
    };

    if let Some(version) = meta_version {
        if !is_supported_version(version) {
            return Some(unsupported_version(id, version));
        }
        if method == "initialize" {
            return Some(error(
                id,
                -32601,
                "initialize is not available in modern protocol",
            ));
        }
    }

    match method {
        "server/discover" => {
            let mut versions = vec![DEFAULT_MODERN_VERSION];
            versions.extend(
                SUPPORTED_VERSIONS
                    .iter()
                    .copied()
                    .filter(|version| *version != DEFAULT_MODERN_VERSION),
            );
            Some(success(
                id,
                json!({
                    "resultType": "complete",
                    "supportedVersions": versions,
                    "capabilities": { "tools": {}, "resources": {} },
                    "_meta": { "io.modelcontextprotocol/serverInfo": server_info() },
                    "instructions": "Laminate EDA read-only tools for netlist inspection.",
                    "ttlMs": 3600000,
                    "cacheScope": "public"
                }),
            ))
        }
        "initialize" => {
            let requested = request
                .get("params")
                .and_then(|params| params.get("protocolVersion"))
                .and_then(Value::as_str);
            Some(success(
                id,
                json!({
                    "protocolVersion": negotiated_version(requested),
                    "capabilities": { "tools": {} },
                    "serverInfo": server_info(),
                }),
            ))
        }
        "ping" => Some(success(id, json!({}))),
        "tools/list" => Some(success(id, json!({ "tools": tools() }))),
        "tools/call" => {
            let params = request.get("params").unwrap_or(&Value::Null);
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").unwrap_or(&Value::Null);
            match tool_data(name, arguments) {
                Ok(data) => Some(success(
                    id,
                    json!({
                        "content": [{
                            "type": "text",
                            "text": serde_json::to_string_pretty(&data).unwrap()
                        }],
                        "isError": false
                    }),
                )),
                Err(message) => Some(success(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": message }],
                        "isError": true
                    }),
                )),
            }
        }
        _ => Some(error(id, -32601, format!("method not found: {method}"))),
    }
}

/// Handles a JSON-RPC batch. Notifications are dropped from the response array.
pub fn handle_batch(messages: &[Value]) -> Option<Value> {
    let responses: Vec<Value> = messages.iter().filter_map(handle_message).collect();
    if responses.is_empty() {
        None
    } else {
        Some(Value::Array(responses))
    }
}

fn read_frame(reader: &mut impl BufRead, first_line: &str) -> Option<(String, bool)> {
    if first_line.to_ascii_lowercase().starts_with("content-length:") {
        let length: usize = first_line
            .split_once(':')
            .and_then(|(_, value)| value.trim().parse().ok())?;
        let mut header = String::new();
        loop {
            header.clear();
            if reader.read_line(&mut header).ok()? == 0 {
                return None;
            }
            if header.trim().is_empty() {
                break;
            }
        }
        let mut body = vec![0u8; length];
        reader.read_exact(&mut body).ok()?;
        return Some((String::from_utf8_lossy(&body).to_string(), true));
    }
    Some((first_line.trim().to_string(), false))
}

fn write_response(output: &mut impl Write, response: &Value, framed: bool) -> io::Result<()> {
    let encoded = serde_json::to_string(response).expect("JSON-RPC response is serializable");
    if framed {
        write!(output, "Content-Length: {}\r\n\r\n{}", encoded.len(), encoded)?;
    } else {
        writeln!(output, "{encoded}")?;
    }
    output.flush()
}

pub fn run() {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let stdout = io::stdout();
    let mut output = stdout.lock();

    loop {
        let mut first_line = String::new();
        match reader.read_line(&mut first_line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let Some((frame, is_framed)) = read_frame(&mut reader, &first_line) else {
            break;
        };
        if frame.is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&frame) else {
            continue;
        };
        let response = if message.is_array() {
            handle_batch(message.as_array().unwrap())
        } else {
            handle_message(&message)
        };
        if let Some(response) = response {
            if write_response(&mut output, &response, is_framed).is_err() {
                break;
            }
        }
    }
}

const MAX_HTTP_BODY: usize = 1024 * 1024;

fn constant_time_eq(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in left.bytes().zip(right.bytes()) {
        difference |= a ^ b;
    }
    difference == 0
}

fn write_http(stream: &mut TcpStream, status: &str, body: &str) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn handle_http_connection(stream: &mut TcpStream, token: Option<&str>) -> io::Result<()> {
    let mut reader = BufReader::new(&mut *stream);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let parts: Vec<&str> = request_line.trim().split_whitespace().collect();
    if parts.len() < 2 || parts[0] != "POST" || parts[1] != "/mcp" {
        drop(reader);
        return write_http(stream, "404 Not Found", "{\"error\":\"not found\"}");
    }

    let mut content_length = 0usize;
    let mut authorized = token.is_none();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
        if let Some(expected) = token {
            if lower.starts_with("authorization:") {
                let raw = line.split_once(':').map(|(_, value)| value.trim()).unwrap_or("");
                let provided = raw
                    .strip_prefix("Bearer ")
                    .or_else(|| raw.strip_prefix("bearer "))
                    .unwrap_or("");
                authorized = constant_time_eq(provided, expected);
            }
        }
    }

    if !authorized {
        drop(reader);
        return write_http(stream, "401 Unauthorized", "{\"error\":\"unauthorized\"}");
    }
    if content_length == 0 || content_length > MAX_HTTP_BODY {
        drop(reader);
        return write_http(stream, "400 Bad Request", "{\"error\":\"invalid body\"}");
    }

    let mut body = vec![0u8; content_length];
    reader.read_exact(&mut body)?;
    drop(reader);

    let response = match serde_json::from_slice::<Value>(&body) {
        Ok(message) if message.is_array() => handle_batch(message.as_array().unwrap()),
        Ok(message) => handle_message(&message),
        Err(_) => Some(json!({
            "jsonrpc": "2.0",
            "id": Value::Null,
            "error": { "code": -32700, "message": "Parse error" }
        })),
    };
    let encoded = serde_json::to_string(&response.unwrap_or(Value::Null))
        .unwrap_or_else(|_| "null".to_string());
    write_http(stream, "200 OK", &encoded)
}

/// Serves the same JSON-RPC tools over a single local HTTP endpoint (`POST /mcp`).
/// The listener is bound to loopback only; an optional bearer token gates access.
pub fn run_http(port: u16, token: Option<String>) -> io::Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", port))?;
    eprintln!("laminate mcp http listening on 127.0.0.1:{port}");
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            continue;
        };
        if let Err(err) = handle_http_connection(&mut stream, token.as_deref()) {
            eprintln!("laminate http: {err}");
        }
    }
    Ok(())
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
    fn initialize_echoes_supported_legacy_version() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "2025-06-18" }
        }))
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(response["result"]["serverInfo"]["name"], "laminate");
        assert!(response["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn initialize_falls_back_for_unknown_version() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": { "protocolVersion": "1900-01-01" }
        }))
        .unwrap();
        assert_eq!(response["result"]["protocolVersion"], DEFAULT_LEGACY_VERSION);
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
                "capabilities",
                "doctor",
                "netlist_validate",
                "thermal_input",
                "thermal_profile",
                "cad_export",
                "verify_thermal",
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
    fn unknown_tool_returns_tool_error() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "unknown", "arguments": {} }
        }))
        .unwrap();
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("unknown tool"), "{text}");
    }

    #[test]
    fn modern_request_accepts_namespaced_protocol_version() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/list",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
            }
        }))
        .unwrap();
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 12);
    }

    #[test]
    fn plain_meta_version_is_still_accepted() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/list",
            "_meta": { "protocolVersion": "2026-07-28" }
        }))
        .unwrap();
        assert_eq!(response["result"]["tools"].as_array().unwrap().len(), 12);
    }

    #[test]
    fn modern_request_rejects_unsupported_version() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/list",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "1900-01-01" }
            }
        }))
        .unwrap();
        assert_eq!(response["error"]["code"], -32022);
        assert_eq!(response["error"]["data"]["requested"], "1900-01-01");
        assert_eq!(
            response["error"]["data"]["supported"].as_array().unwrap().len(),
            5
        );
    }

    #[test]
    fn modern_request_rejects_initialize_handshake() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "initialize",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" },
                "protocolVersion": "2026-07-28"
            }
        }))
        .unwrap();
        assert_eq!(response["error"]["code"], -32601);
    }

    #[test]
    fn server_discover_matches_modern_result_shape() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "server/discover",
            "params": {
                "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
            }
        }))
        .unwrap();
        assert_eq!(response["result"]["resultType"], "complete");
        assert_eq!(response["result"]["cacheScope"], "public");
        assert_eq!(response["result"]["ttlMs"], 3600000);
        assert_eq!(
            response["result"]["supportedVersions"].as_array().unwrap().len(),
            5
        );
        assert_eq!(
            response["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "laminate"
        );
    }

    #[test]
    fn batch_drops_notifications() {
        let response = handle_batch(&[
            json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ])
        .unwrap();
        let responses = response.as_array().unwrap();
        assert_eq!(responses.len(), 2);
        assert_eq!(responses[0]["id"], 1);
        assert_eq!(responses[1]["id"], 2);
    }

    #[test]
    fn capabilities_tool_lists_features() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "capabilities", "arguments": {} }
        }))
        .unwrap();
        assert_eq!(response["result"]["isError"], false);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data["supports_write"], false);
        assert!(data["features"].as_array().unwrap().len() >= 4);
    }

    #[test]
    fn doctor_tool_reports_backends() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "doctor", "arguments": {} }
        }))
        .unwrap();
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data["backends"].as_array().unwrap().len(), 3);
        assert_eq!(data["schema_version"], laminate_core::SCHEMA_VERSION);
    }

    #[test]
    fn netlist_validate_tool_reports_valid_project() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "netlist_validate",
                "arguments": { "path": fixture("wired/wired.eprj3") }
            }
        }))
        .unwrap();
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data["valid"], true);
        assert_eq!(data["components"], 3);
        assert_eq!(data["nets"], 2);
    }

    #[test]
    fn thermal_input_tool_projects_placed_components() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "thermal_input",
                "arguments": {
                    "path": fixture("wired/wired.eprj3"),
                    "default_power_w": 0.5,
                    "ambient_c": 30.0
                }
            }
        }))
        .unwrap();
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let data: Value = serde_json::from_str(text).unwrap();
        assert_eq!(data["ambient_c"], 30.0);
        assert_eq!(data["nodes"].as_array().unwrap().len(), 3);
        assert_eq!(data["nodes"][0]["power_w"], 0.5);
        assert_ne!(data["input_hash"], 0);
    }

    #[test]
    fn analysis_tools_solve_and_export() {
        let arguments = json!({
            "path": fixture("wired/wired.eprj3"),
            "default_power_w": 0.5,
            "ambient_c": 30.0
        });
        let profile = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": { "name": "thermal_profile", "arguments": arguments.clone() }
        }))
        .unwrap();
        let profile_text = profile["result"]["content"][0]["text"].as_str().unwrap();
        let profile_data: Value = serde_json::from_str(profile_text).unwrap();
        assert_eq!(profile_data["samples"].as_array().unwrap().len(), 3);
        assert!(profile_data["samples"][0]["temperature_c"].as_f64().unwrap() > 30.0);

        let cad = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": { "name": "cad_export", "arguments": arguments }
        }))
        .unwrap();
        let cad_text = cad["result"]["content"][0]["text"].as_str().unwrap();
        let cad_data: Value = serde_json::from_str(cad_text).unwrap();
        assert_eq!(cad_data["format"], "stl");
        assert!(cad_data["content"].as_str().unwrap().contains("solid laminate"));
    }

    #[test]
    fn verify_thermal_tool_returns_report() {
        let response = handle_message(&json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": {
                "name": "verify_thermal",
                "arguments": {
                    "path": fixture("wired/wired.eprj3"),
                    "default_power_w": 0.0,
                    "ambient_c": 25.0
                }
            }
        }))
        .unwrap();
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        let report: Value = serde_json::from_str(text).unwrap();
        assert!(report["source"]
            .as_str()
            .unwrap()
            .ends_with("wired/wired.eprj3"));
        assert!(report["passed"].as_bool().unwrap());
        assert!(report["violations"].as_array().unwrap().is_empty());
    }
}

//! Drives the real binary over stdio with plain JSON-RPC, as an MCP client would.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn start(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" } }),
        );
        assert_eq!(init["serverInfo"]["name"], "hardware-mcp");
        client.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        client
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Send a request and return the whole response message, error or not.
    fn exchange(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id {
                return message;
            }
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let message = self.exchange(method, params);
        assert!(message.get("error").is_none(), "{message}");
        message["result"].clone()
    }

    fn call(&mut self, tool: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({ "name": tool, "arguments": arguments }))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn lists_the_tool_surface() {
    let mut client = Client::start(&["serve"]);
    let tools = client.request("tools/list", json!({}));
    let mut names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["connect", "devices", "disconnect", "measure", "raw"]);
}

#[test]
fn reads_a_voltage() {
    let mut client = Client::start(&["serve"]);
    assert_eq!(
        client.call("devices", json!({}))["structuredContent"]["devices"],
        json!([])
    );

    let connected = client.call("connect", json!({ "address": "sim://dmm", "alias": "bench-dmm" }));
    assert_eq!(connected["structuredContent"]["driver"], "sim.dmm");

    let reading = client.call(
        "measure",
        json!({ "device": "bench-dmm", "quantity": "voltage_dc" }),
    );
    let reading = &reading["structuredContent"];
    assert_eq!(reading["unit"], "V");
    assert!((reading["value"].as_f64().unwrap() - 3.3).abs() < 0.01);

    let gone = client.call("disconnect", json!({ "device": "bench-dmm" }));
    assert_eq!(gone["structuredContent"]["disconnected"], "bench-dmm");
}

#[test]
fn errors_are_tool_errors_not_protocol_errors() {
    let mut client = Client::start(&["serve", "--sim", "dmm"]);
    // Raw is denied by default.
    let denied = client.call("raw", json!({ "device": "sim-dmm", "command": "*IDN?" }));
    assert_eq!(denied["isError"], true);
    assert!(denied["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("--allow-raw"));

    let missing = client.call("measure", json!({ "device": "nope", "quantity": "voltage_dc" }));
    assert_eq!(missing["isError"], true);
}

#[test]
fn raw_queries_when_allowed() {
    let mut client = Client::start(&["serve", "--sim", "dmm", "--allow-raw", "queries"]);
    let idn = client.call("raw", json!({ "device": "sim-dmm", "command": "*IDN?" }));
    assert!(idn["structuredContent"]["response"]
        .as_str()
        .unwrap()
        .contains("SIM-DMM"));
    let write = client.call("raw", json!({ "device": "sim-dmm", "command": "*RST" }));
    assert_eq!(write["isError"], true);
}

#[test]
fn tools_describe_their_arguments_and_safety() {
    let mut client = Client::start(&["serve"]);
    let tools = client.request("tools/list", json!({}));
    for tool in tools["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        assert!(
            tool["description"].as_str().is_some_and(|d| d.len() > 20),
            "{name} needs a description"
        );
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        if let Some(properties) = tool["inputSchema"]["properties"].as_object() {
            for (argument, schema) in properties {
                assert!(
                    schema["description"].is_string(),
                    "{name}.{argument} needs a description"
                );
            }
        }
        // Clients use these hints for their approval rules.
        let read_only = tool["annotations"]["readOnlyHint"].as_bool().unwrap();
        assert_eq!(read_only, name == "devices", "{name}");
        if name == "raw" {
            assert_eq!(tool["annotations"]["destructiveHint"], true);
        }
    }
}

#[test]
fn malformed_calls_are_rejected_and_the_server_keeps_running() {
    let mut client = Client::start(&["serve", "--sim", "dmm"]);
    // Missing required argument.
    let missing = client.exchange(
        "tools/call",
        json!({ "name": "measure", "arguments": { "device": "sim-dmm" } }),
    );
    assert!(
        missing.get("error").is_some() || missing["result"]["isError"] == true,
        "{missing}"
    );
    // Wrong argument type.
    let wrong = client.exchange(
        "tools/call",
        json!({ "name": "measure", "arguments": { "device": 7, "quantity": [] } }),
    );
    assert!(
        wrong.get("error").is_some() || wrong["result"]["isError"] == true,
        "{wrong}"
    );
    // Unknown tool.
    let unknown = client.exchange("tools/call", json!({ "name": "self_destruct", "arguments": {} }));
    assert!(
        unknown.get("error").is_some() || unknown["result"]["isError"] == true,
        "{unknown}"
    );
    // Still alive and correct afterwards.
    let reading = client.call(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
    );
    assert_eq!(reading["structuredContent"]["unit"], "V");
}

#[test]
fn instrument_text_cannot_break_the_protocol_stream() {
    // Every line on stdout must be one valid JSON-RPC message, whatever tools return.
    let mut client = Client::start(&["serve", "--sim", "dmm", "--allow-raw", "all"]);
    let rejected = client.call(
        "raw",
        json!({ "device": "sim-dmm", "command": "\"quoted\" {json} ?" }),
    );
    assert_eq!(rejected["isError"], true);
    let idn = client.call("raw", json!({ "device": "sim-dmm", "command": "*IDN?" }));
    assert_eq!(idn["isError"], false);
}

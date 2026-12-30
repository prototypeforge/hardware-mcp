//! Drives the real binary over stdio with plain JSON-RPC, as an MCP client would.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

struct Client {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    /// How to answer when the server asks the user to confirm something.
    answer: &'static str,
    /// The confirmation questions the server asked.
    asked: Vec<String>,
}

impl Client {
    fn start(args: &[&str]) -> Self {
        Self::start_with(args, json!({}))
    }

    /// Start with the given client capabilities, e.g. `{"elicitation": {}}`.
    fn start_with(args: &[&str], capabilities: Value) -> Self {
        Self::launch(args, capabilities, false)
    }

    fn launch(args: &[&str], capabilities: Value, isolated: bool) -> Self {
        Self::launch_at(args, capabilities, isolated, None)
    }

    /// Start as a user whose home directory is `home`, with no data directory chosen.
    fn start_at_home(args: &[&str], home: &std::path::Path) -> Self {
        Self::launch_at(args, json!({}), false, Some(home))
    }

    fn launch_at(args: &[&str], capabilities: Value, isolated: bool, home: Option<&std::path::Path>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"));
        if isolated {
            cmd.env("PATH", "");
        }
        cmd.args(args)
            // Tests never read or write the real bench or data of whoever runs them;
            // `--bench` and `--data-dir` override these.
            .env(
                "HARDWARE_MCP_DATA",
                std::env::temp_dir().join(format!("hwmcp-test-data-{}", std::process::id())),
            )
            .env(
                "HARDWARE_MCP_BENCH",
                std::env::temp_dir()
                    .join(format!("hwmcp-test-bench-{}", std::process::id()))
                    .join("none.toml"),
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(home) = home {
            cmd.env_remove("HARDWARE_MCP_DATA")
                .env_remove("XDG_DATA_HOME")
                .env("HOME", home)
                .env("LOCALAPPDATA", home);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
            answer: "accept",
            asked: Vec::new(),
        };
        let init = client.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": capabilities,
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
            if message["method"] == "elicitation/create" {
                self.asked
                    .push(message["params"]["message"].as_str().unwrap().to_string());
                assert_eq!(message["params"]["requestedSchema"]["type"], "object");
                let result = json!({ "action": self.answer, "content": {} });
                self.send(json!({ "jsonrpc": "2.0", "id": message["id"], "result": result }));
            } else if message["id"] == id && message.get("method").is_none() {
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
    assert_eq!(
        names,
        [
            "capture",
            "connect",
            "describe",
            "devices",
            "disconnect",
            "discover",
            "forget",
            "invoke",
            "measure",
            "print_label",
            "raw",
            "remember",
            "restore",
            "screenshot",
            "search_commands",
            "sequence",
            "snapshot",
            "spectrum",
            "sweep"
        ]
    );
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
        let expected = [
            "devices",
            "describe",
            "discover",
            "search_commands",
            "screenshot",
            "snapshot",
        ]
        .contains(&name);
        if name == "restore" {
            assert_eq!(tool["annotations"]["destructiveHint"], true);
        }
        assert_eq!(read_only, expected, "{name}");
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

/// A scratch directory that is removed when the test ends.
struct DataDir(std::path::PathBuf);

impl DataDir {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("hwmcp-stdio-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        Self(path)
    }

    fn arg(&self) -> &str {
        self.0.to_str().unwrap()
    }
}

impl Drop for DataDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn explore_and_configure_an_oscilloscope() {
    let mut client = Client::start(&["serve", "--sim", "scope"]);

    let overview = client.call("describe", json!({ "device": "sim-scope" }));
    let overview = &overview["structuredContent"];
    assert_eq!(overview["channels"], 2);
    assert_eq!(overview["capabilities"]["waveform_capture"], true);
    assert_eq!(overview["device"]["identity"]["model"], "SIM-SCOPE");

    let found = client.call(
        "search_commands",
        json!({ "device": "sim-scope", "query": "volts per division" }),
    );
    let command = &found["structuredContent"]["commands"][0];
    assert_eq!(command["id"], "channel.scale");
    assert_eq!(command["set_args"], json!(["channel", "value"]));

    let set = client.call(
        "invoke",
        json!({ "device": "sim-scope", "command": "channel.scale", "args": { "channel": 1, "value": "200mV" } }),
    );
    assert_eq!(set["structuredContent"]["operation"], "set");
    let get = client.call(
        "invoke",
        json!({ "device": "sim-scope", "command": "channel.scale", "args": { "channel": 1 } }),
    );
    assert_eq!(
        get["structuredContent"]["value"],
        json!({ "value": 0.2, "unit": "V" })
    );

    // `args` may be omitted for commands without arguments.
    let stop = client.call(
        "invoke",
        json!({ "device": "sim-scope", "command": "acquisition.stop" }),
    );
    assert_eq!(stop["structuredContent"]["operation"], "action");

    let frequency = client.call(
        "measure",
        json!({ "device": "sim-scope", "quantity": "frequency", "channel": 1 }),
    );
    assert_eq!(frequency["structuredContent"]["value"], 1000.0);

    let nothing = client.call(
        "search_commands",
        json!({ "device": "sim-scope", "query": "espresso" }),
    );
    assert_eq!(nothing["structuredContent"]["count"], 0);
    assert!(nothing["structuredContent"]["hint"]
        .as_str()
        .unwrap()
        .contains("no command matches"));

    let invalid = client.call(
        "invoke",
        json!({ "device": "sim-scope", "command": "channel.scale", "args": { "channel": 7, "value": 1 } }),
    );
    assert_eq!(invalid["isError"], true);
    assert!(invalid["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("channel number from 1 to 2"));
}

#[test]
fn capture_returns_a_summary_and_saves_the_data() {
    let data = DataDir::new("capture");
    let mut client = Client::start(&["serve", "--sim", "scope", "--data-dir", data.arg()]);
    let result = client.call(
        "capture",
        json!({ "device": "sim-scope", "channel": 1, "preview_points": 12 }),
    );
    let capture = &result["structuredContent"];

    assert_eq!(capture["stats"]["points"], 1200);
    assert_eq!(capture["stats"]["peak_to_peak"], 2.0);
    assert_eq!(capture["stats"]["mean"], 0.0);
    assert_eq!(capture["stats"]["frequency_estimate_hz"], 1000.0);
    assert_eq!(capture["unit"], "V");
    let preview = capture["preview"]["values"].as_array().unwrap();
    assert_eq!(preview.len(), 12);
    assert_eq!(capture["preview"]["time_s"].as_array().unwrap().len(), 12);

    // The reply stays small; the full data is in the file.
    assert!(
        result.to_string().len() < 3000,
        "{} bytes",
        result.to_string().len()
    );
    let file = std::fs::read_to_string(capture["file"].as_str().unwrap()).unwrap();
    assert_eq!(file.lines().count(), 1201);
    assert!(file.starts_with("time_s,value_V\n"));
    assert!(capture["file"]
        .as_str()
        .unwrap()
        .starts_with(data.0.canonicalize().unwrap().to_str().unwrap()));
}

#[test]
fn screenshot_returns_an_image_and_saves_it() {
    use base64::Engine;
    let data = DataDir::new("screenshot");
    let mut client = Client::start(&["serve", "--sim", "scope", "--data-dir", data.arg()]);
    let result = client.call("screenshot", json!({ "device": "sim-scope" }));
    let content = result["content"].as_array().unwrap();

    let summary: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(summary["mime_type"], "image/png");
    assert_eq!(content[1]["type"], "image");
    assert_eq!(content[1]["mimeType"], "image/png");
    let inline = base64::engine::general_purpose::STANDARD
        .decode(content[1]["data"].as_str().unwrap())
        .unwrap();
    let saved = std::fs::read(summary["file"].as_str().unwrap()).unwrap();
    assert_eq!(inline, saved);
    assert!(saved.starts_with(b"\x89PNG\r\n\x1a\n"));
    assert_eq!(summary["bytes"], saved.len());

    // A multimeter has no screen to grab.
    let unsupported = client.call("connect", json!({ "address": "sim://dmm" }));
    assert_eq!(unsupported["structuredContent"]["can_screenshot"], false);
    assert_eq!(
        client.call("screenshot", json!({ "device": "sim-dmm" }))["isError"],
        true
    );
}

#[test]
fn several_simulated_instruments_at_once() {
    let mut client = Client::start(&["serve", "--sim", "dmm,scope"]);
    let devices = client.call("devices", json!({}));
    let devices = devices["structuredContent"]["devices"].as_array().unwrap();
    let aliases: Vec<&str> = devices.iter().map(|d| d["alias"].as_str().unwrap()).collect();
    assert_eq!(aliases, ["sim-dmm", "sim-scope"]);
    assert_eq!(devices[1]["channels"], 2);
    assert!(devices[0].get("channels").is_none());
}

/// A fresh directory under the system's temporary directory.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hwmcp-stdio-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn error_text(result: &Value) -> String {
    assert_eq!(result["isError"], true, "{result}");
    result["content"][0]["text"].as_str().unwrap().to_string()
}

#[test]
fn raw_writes_ask_the_user_when_the_policy_says_confirm() {
    let args = ["serve", "--sim", "dmm", "--allow-raw", "confirm"];
    let mut client = Client::start_with(&args, json!({ "elicitation": {} }));

    // Queries pass without a question.
    let idn = client.call("raw", json!({ "device": "sim-dmm", "command": "*IDN?" }));
    assert!(idn["structuredContent"]["response"]
        .as_str()
        .unwrap()
        .contains("SIM-DMM"));
    assert!(client.asked.is_empty());

    // A write is put to the user, naming the instrument and the exact command.
    let range = |client: &mut Client| {
        let reply = client.call(
            "raw",
            json!({ "device": "sim-dmm", "command": "SENS:VOLT:DC:RANG?" }),
        );
        reply["structuredContent"]["response"]
            .as_str()
            .unwrap()
            .parse::<f64>()
            .unwrap()
    };
    assert_eq!(range(&mut client), 10.0);
    let sent = client.call(
        "raw",
        json!({ "device": "sim-dmm", "command": "SENS:VOLT:DC:RANG 100" }),
    );
    assert_eq!(sent["isError"], false, "{sent}");
    assert_eq!(client.asked.len(), 1);
    assert!(client.asked[0].contains("sim-dmm") && client.asked[0].contains("SENS:VOLT:DC:RANG 100"));
    assert_eq!(range(&mut client), 100.0);

    // Declined: nothing is sent.
    client.answer = "decline";
    let declined = client.call(
        "raw",
        json!({ "device": "sim-dmm", "command": "SENS:VOLT:DC:RANG 1" }),
    );
    assert!(error_text(&declined).contains("declined"));
    assert_eq!(client.asked.len(), 2);
    assert_eq!(range(&mut client), 100.0);
}

#[test]
fn confirmation_fails_closed_for_clients_that_cannot_ask() {
    let mut client = Client::start(&["serve", "--sim", "dmm", "--allow-raw", "confirm"]);
    let refused = client.call(
        "raw",
        json!({ "device": "sim-dmm", "command": "SENS:VOLT:DC:RANG 100" }),
    );
    assert!(error_text(&refused).contains("elicitation"));
    assert!(client.asked.is_empty());
    let reply = client.call(
        "raw",
        json!({ "device": "sim-dmm", "command": "SENS:VOLT:DC:RANG?" }),
    );
    let range: f64 = reply["structuredContent"]["response"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(range, 10.0, "the write was not sent");
}

#[test]
fn a_config_file_sets_policy_limits_and_startup_connections() {
    let dir = scratch("config");
    let config = dir.join("hardware-mcp.toml");
    std::fs::write(
        &config,
        r#"
        [policy]
        raw = "queries"
        [policy.limits]
        "timebase.scale" = { max = "10ms" }

        [[policy.device]]
        model = "SIM-DMM"
        raw = "deny"

        [[connect]]
        address = "sim://scope"
        alias = "bench-scope"
        [[connect]]
        address = "sim://dmm"
        alias = "bench-dmm"
        [[connect]]
        address = "tcp://127.0.0.1:1"
        alias = "switched-off"
        "#,
    )
    .unwrap();
    let mut client = Client::start(&["serve", "--config", config.to_str().unwrap()]);

    // The unreachable instrument did not keep the server from starting.
    let devices = client.call("devices", json!({}));
    let devices = devices["structuredContent"]["devices"]
        .as_array()
        .unwrap()
        .clone();
    let aliases: Vec<_> = devices.iter().map(|d| d["alias"].as_str().unwrap()).collect();
    assert_eq!(aliases, ["bench-dmm", "bench-scope"]);
    assert_eq!(devices[0]["policy"]["raw"], "deny");
    assert_eq!(
        devices[1]["policy"],
        json!({ "raw": "queries", "actuate": "deny", "limits": 1 })
    );

    // The operator's limit is tighter than the instrument's own range.
    let ok = client.call(
        "invoke",
        json!({ "device": "bench-scope", "command": "timebase.scale", "args": { "value": "5ms" } }),
    );
    assert_eq!(ok["isError"], false, "{ok}");
    let over = client.call(
        "invoke",
        json!({ "device": "bench-scope", "command": "timebase.scale", "args": { "value": "20ms" } }),
    );
    assert!(error_text(&over).contains("operator's limit"));
    let scale = client.call(
        "invoke",
        json!({ "device": "bench-scope", "command": "timebase.scale" }),
    );
    assert_eq!(scale["structuredContent"]["value"]["value"], 0.005);

    // Per-device raw rules.
    let allowed = client.call("raw", json!({ "device": "bench-scope", "command": "*IDN?" }));
    assert_eq!(allowed["isError"], false);
    let denied = client.call("raw", json!({ "device": "bench-dmm", "command": "*IDN?" }));
    assert!(error_text(&denied).contains("model \"SIM-DMM\""));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_sequence_returns_one_table() {
    let data = scratch("sequence");
    let dir = data.to_str().unwrap();
    let mut client = Client::start(&["serve", "--sim", "psu", "--allow-actuate", "--data-dir", dir]);
    let sweep = json!({
        "device": "sim-psu",
        "for": { "v": { "from": 1, "to": 2, "step": 0.5 } },
        "first": [{ "command": "output.enabled", "args": { "state": true } }],
        "steps": [
            { "command": "output.voltage", "args": { "value": "$v" } },
            { "wait_s": 0.01 },
            { "command": "output.voltage" },
        ],
        "finally": [{ "command": "output.enabled", "args": { "state": false } }],
    });
    let result = client.call("sequence", sweep);
    assert_eq!(result["isError"], false, "{result}");
    let table = &result["structuredContent"];
    assert_eq!(table["columns"], json!(["v", "output.voltage (V)"]));
    assert_eq!(table["rows"], json!([[1, 1.0], [1.5, 1.5], [2, 2.0]]));
    let off = client.call(
        "invoke",
        json!({ "device": "sim-psu", "command": "output.enabled" }),
    );
    assert_eq!(off["structuredContent"]["value"], false);

    // A long table goes to a file, and the reply stays short.
    let log = client.call(
        "sequence",
        json!({ "device": "sim-psu", "repeat": 150, "steps": [{ "command": "output.voltage" }] }),
    );
    let log = &log["structuredContent"];
    assert_eq!(log["rows"].as_array().unwrap().len(), 20);
    assert_eq!(log["stats"]["output.voltage (V)"]["mean"], 2.0);
    let csv = std::fs::read_to_string(log["file"].as_str().unwrap()).unwrap();
    assert!(csv.starts_with("time (s),output.voltage (V)\n"));
    assert_eq!(csv.lines().count(), 151);

    // Mistakes are explained, and nothing is sent.
    for (steps, why) in [
        (json!([]), "at least one"),
        (json!([{ "measure": "voltage_dc", "wait_s": 1 }]), "exactly one"),
        (
            json!([{ "command": "output.voltage", "channel": 1 }]),
            "in `args`",
        ),
        (
            json!([{ "command": "output.voltage", "args": { "value": 1000 } }]),
            "nothing was sent",
        ),
        (json!([{ "wait_s": 1e9 }]), "from 0 to"),
    ] {
        let refused = client.call("sequence", json!({ "device": "sim-psu", "steps": steps }));
        assert!(error_text(&refused).contains(why), "{why}: {refused}");
    }
}

#[test]
fn a_sequence_is_approved_as_a_whole() {
    let config = scratch("sequence-confirm").with_extension("toml");
    std::fs::write(&config, "[policy]\nactuate = \"confirm\"\n").unwrap();
    let args = ["serve", "--sim", "psu", "--config", config.to_str().unwrap()];
    let mut client = Client::start_with(&args, json!({ "elicitation": {} }));
    let sweep = json!({
        "device": "sim-psu",
        "for": { "v": [1, 2] },
        "steps": [{ "command": "output.voltage", "args": { "value": "$v" } }, { "command": "output.voltage" }],
    });
    client.answer = "decline";
    assert!(error_text(&client.call("sequence", sweep.clone())).contains("declined"));
    client.answer = "accept";
    let result = client.call("sequence", sweep);
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(client.asked.len(), 2, "one question for each sequence");
    let _ = std::fs::remove_file(config);
}

#[test]
fn what_every_session_carries_stays_small() {
    let mut client = Client::start(&["serve"]);
    let tools = client.request("tools/list", json!({}))["tools"].to_string();
    // About 4 characters a token. Say things once, here or in `describe`, not in every tool.
    assert!(tools.len() < 14_500, "{} characters", tools.len());
}

#[test]
fn snapshot_then_restore_brings_a_setup_back() {
    let dir = scratch("snapshot");
    let mut client = Client::start(&["serve", "--sim", "scope,dmm", "--data-dir", dir.to_str().unwrap()]);
    let set = |client: &mut Client, value: &str| {
        let done = client.call(
            "invoke",
            json!({ "device": "sim-scope", "command": "timebase.scale", "args": { "value": value } }),
        );
        assert_eq!(done["isError"], false, "{done}");
    };
    set(&mut client, "5ms");
    let snapshot = client.call("snapshot", json!({ "device": "sim-scope" }));
    let snapshot = &snapshot["structuredContent"];
    assert!(snapshot["settings"].as_u64().unwrap() >= 8, "{snapshot}");
    let name = snapshot["name"].as_str().unwrap().to_string();
    assert!(name.ends_with("-sim-scope-snapshot.json"));
    assert!(std::path::Path::new(snapshot["file"].as_str().unwrap()).is_file());

    set(&mut client, "1us");
    let restored = client.call("restore", json!({ "device": "sim-scope", "snapshot": name }));
    assert_eq!(restored["structuredContent"]["applied"], snapshot["settings"]);
    let scale = client.call(
        "invoke",
        json!({ "device": "sim-scope", "command": "timebase.scale" }),
    );
    assert_eq!(scale["structuredContent"]["value"]["value"], 0.005);

    // The resource URI works as well as the name; other paths and other instruments do not.
    let by_uri = client.call(
        "restore",
        json!({ "device": "sim-scope", "snapshot": snapshot["resource"] }),
    );
    assert_eq!(by_uri["isError"], false, "{by_uri}");
    let wrong_device = client.call("restore", json!({ "device": "sim-dmm", "snapshot": name }));
    assert!(error_text(&wrong_device).contains("driver"));
    for outside in ["../../etc/passwd", "/etc/passwd", "missing.json"] {
        let refused = client.call("restore", json!({ "device": "sim-scope", "snapshot": outside }));
        assert_eq!(refused["isError"], true, "{outside}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn saved_data_is_offered_as_resources() {
    let dir = scratch("resources");
    std::fs::write(dir.join(".hidden"), "secret").unwrap();
    let mut client = Client::start(&["serve", "--sim", "scope", "--data-dir", dir.to_str().unwrap()]);
    let init_capabilities = client.request("resources/list", json!({}));
    assert_eq!(
        init_capabilities["resources"].as_array().unwrap().len(),
        1,
        "only the device list"
    );

    let capture = client.call("capture", json!({ "device": "sim-scope", "channel": 1 }));
    let csv_uri = capture["structuredContent"]["resource"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(csv_uri.starts_with("hwmcp://data/") && csv_uri.ends_with("-sim-scope-ch1.csv"));
    client.call("screenshot", json!({ "device": "sim-scope" }));

    let listed = client.request("resources/list", json!({}));
    let listed = listed["resources"].as_array().unwrap();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[0]["uri"], "hwmcp://devices");
    let types: Vec<_> = listed.iter().map(|r| r["mimeType"].as_str().unwrap()).collect();
    assert!(
        types.contains(&"text/csv") && types.contains(&"image/png"),
        "{types:?}"
    );
    assert!(listed
        .iter()
        .all(|r| !r["uri"].as_str().unwrap().contains("hidden")));

    let csv = client.request("resources/read", json!({ "uri": csv_uri }));
    let text = csv["contents"][0]["text"].as_str().unwrap();
    assert_eq!(text.lines().count(), 1201);
    assert_eq!(csv["contents"][0]["mimeType"], "text/csv");

    let png_uri = listed
        .iter()
        .find(|r| r["mimeType"] == "image/png")
        .map(|r| r["uri"].as_str().unwrap().to_string())
        .unwrap();
    let png = client.request("resources/read", json!({ "uri": png_uri }));
    let blob = png["contents"][0]["blob"].as_str().unwrap();
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD.decode(blob).unwrap();
    assert!(bytes.starts_with(b"\x89PNG"));

    let devices = client.request("resources/read", json!({ "uri": "hwmcp://devices" }));
    let devices: Value = serde_json::from_str(devices["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(devices["devices"][0]["alias"], "sim-scope");

    for bad in [
        "hwmcp://data/.hidden",
        "hwmcp://data/../../etc/passwd",
        "hwmcp://data/missing.csv",
        "file:///etc/passwd",
    ] {
        let refused = client.exchange("resources/read", json!({ "uri": bad }));
        assert!(refused.get("error").is_some(), "{bad}: {refused}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn discover_answers_even_when_nothing_is_found() {
    let mut client = Client::start(&["serve", "--sim", "dmm"]);
    let report = client.call("discover", json!({ "wait_seconds": 0.2 }));
    let report = &report["structuredContent"];
    assert!(report["found"].is_array(), "{report}");
    assert_eq!(report["already_connected"], json!(["sim://dmm"]));
}

#[test]
fn a_recorded_session_replays_and_a_changed_one_fails() {
    let dir = scratch("record");
    let sessions = dir.join("sessions");
    {
        let args = [
            "serve",
            "--sim",
            "dmm,scope",
            "--record",
            sessions.to_str().unwrap(),
        ];
        let data = dir.join("data");
        let mut args = args.to_vec();
        args.extend(["--data-dir", data.to_str().unwrap()]);
        let mut client = Client::start(&args);
        client.call(
            "measure",
            json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
        );
        client.call("capture", json!({ "device": "sim-scope", "channel": 1 }));
        client.call(
            "invoke",
            json!({ "device": "sim-scope", "command": "timebase.scale", "args": { "value": "1ms" } }),
        );
    }
    let files: Vec<_> = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 2, "one transcript per device: {files:?}");

    let replay = |path: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
            .args(["replay", path.to_str().unwrap()])
            .output()
            .unwrap()
    };
    let ok = replay(&sessions);
    let stdout = String::from_utf8_lossy(&ok.stdout).into_owned();
    assert!(ok.status.success(), "{stdout}");
    assert_eq!(stdout.matches("ok ").count(), 2, "{stdout}");
    assert!(stdout.contains("sim.scope") && stdout.contains("sim.dmm"));

    // The instrument "used to" be sent a different command: the driver has drifted.
    let scope = files
        .iter()
        .find(|f| f.to_str().unwrap().contains("scope"))
        .unwrap();
    let text = std::fs::read_to_string(scope).unwrap();
    assert!(text.contains("> :TIMebase:MAIN:SCALe 0.001"), "{text}");
    std::fs::write(
        scope,
        text.replace("> :TIMebase:MAIN:SCALe 0.001", "> :TIM:SCAL 0.001"),
    )
    .unwrap();
    let failed = replay(&sessions);
    let stdout = String::from_utf8_lossy(&failed.stdout).into_owned();
    assert!(!failed.status.success());
    assert!(
        stdout.contains("FAILED") && stdout.contains(":TIM:SCAL 0.001"),
        "{stdout}"
    );
    assert_eq!(
        stdout.matches("ok ").count(),
        1,
        "the other transcript still replays: {stdout}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_power_supply_is_driven_over_modbus_within_the_policy() {
    // Default policy: reading is fine, energizing is not.
    let mut cautious = Client::start(&["serve", "--sim", "psu"]);
    let devices = cautious.call("devices", json!({}));
    let device = &devices["structuredContent"]["devices"][0];
    assert_eq!(device["driver"], "sim.psu");
    assert_eq!(device["identity"]["model"], "SIM-PSU");
    assert_eq!(device["classes"], json!(["power_supply"]));
    let denied = cautious.call(
        "invoke",
        json!({ "device": "sim-psu", "command": "output.enabled", "args": { "state": true } }),
    );
    assert_eq!(denied["isError"], true);
    assert!(denied["content"][0]["text"].as_str().unwrap().contains("policy"));
    let reading = cautious.call(
        "measure",
        json!({ "device": "sim-psu", "quantity": "voltage_dc" }),
    );
    assert_eq!(reading["structuredContent"]["value"], 0.0);

    let mut client = Client::start(&["serve", "--sim", "psu", "--allow-actuate"]);
    let overview = client.call("describe", json!({ "device": "sim-psu" }));
    assert_eq!(overview["structuredContent"]["protocol"], "modbus");
    for (command, args) in [
        ("output.voltage", json!({ "value": "12V" })),
        ("output.current_limit", json!({ "value": 2 })),
        ("output.enabled", json!({ "state": true })),
    ] {
        let result = client.call(
            "invoke",
            json!({ "device": "sim-psu", "command": command, "args": args }),
        );
        assert_ne!(result["isError"], true, "{command}: {result}");
    }
    let reading = client.call(
        "measure",
        json!({ "device": "sim-psu", "quantity": "current_dc" }),
    );
    assert_eq!(reading["structuredContent"]["value"], 1.2);
    assert_eq!(reading["structuredContent"]["unit"], "A");
    let power = client.call("measure", json!({ "device": "sim-psu", "quantity": "power" }));
    assert_eq!(power["structuredContent"]["value"], 14.4);
}

#[test]
fn sweep_returns_a_summary_and_saves_a_touchstone_file() {
    let data = DataDir::new("sweep");
    let mut client = Client::start(&["serve", "--sim", "vna", "--data-dir", data.arg()]);
    let devices = client.call("devices", json!({}));
    assert_eq!(devices["structuredContent"]["devices"][0]["can_sweep"], true);
    let overview = client.call("describe", json!({ "device": "sim-vna" }));
    let capability = &overview["structuredContent"]["capabilities"]["sweep"];
    assert_eq!(capability["parameters"], json!(["S11", "S21"]));
    assert_eq!(capability["max_points"], 101);

    let result = client.call(
        "sweep",
        json!({ "device": "sim-vna", "start_hz": 80e6, "stop_hz": 120e6, "points": 41 }),
    );
    let sweep = &result["structuredContent"];
    assert_eq!(sweep["points"], 41);
    assert_eq!(sweep["start_hz"], 80e6);
    assert_eq!(sweep["stop_hz"], 120e6);
    // The simulated device is a band-pass filter centered on 100 MHz.
    assert_eq!(sweep["parameters"][0]["name"], "S11");
    assert_eq!(sweep["parameters"][0]["min_db_at_hz"], 100e6);
    assert!(sweep["parameters"][0]["best_vswr"].as_f64().unwrap() < 1.01);
    assert_eq!(sweep["parameters"][1]["name"], "S21");
    assert_eq!(sweep["parameters"][1]["max_db_at_hz"], 100e6);
    assert_eq!(sweep["parameters"][1]["max_db"], 0.0);
    assert!(sweep["parameters"][1].get("best_vswr").is_none());
    assert!(result.to_string().len() < 2000, "the reply stays small");
    // This analyzer applies its own calibration, so there is nothing to warn about.
    assert_eq!(sweep["calibrated"], true);
    assert!(sweep.get("caution").is_none());

    // One that hands out raw data says so with every result.
    let mut raw = Client::start(&["serve", "--sim", "vna2", "--data-dir", data.arg()]);
    let alias = raw.call("devices", json!({}))["structuredContent"]["devices"][0]["alias"]
        .as_str()
        .unwrap()
        .to_string();
    let overview = raw.call("describe", json!({ "device": alias }));
    assert_eq!(overview["structuredContent"]["protocol"], "nanovna_v2");
    assert_eq!(
        overview["structuredContent"]["capabilities"]["sweep"]["calibrated"],
        false
    );
    let result = raw.call(
        "sweep",
        json!({ "device": alias, "start_hz": 80e6, "stop_hz": 120e6, "points": 41 }),
    );
    let sweep = &result["structuredContent"];
    assert_eq!(sweep["isError"], serde_json::Value::Null);
    assert_eq!(
        (&sweep["points"], &sweep["calibrated"]),
        (&json!(41), &json!(false))
    );
    assert!(sweep["caution"].as_str().unwrap().starts_with("UNCALIBRATED"));
    assert_eq!(sweep["parameters"][1]["max_db_at_hz"], 100e6);

    let path = sweep["file"].as_str().unwrap();
    assert!(path.ends_with(".s2p"), "{path}");
    let file = std::fs::read_to_string(path).unwrap();
    assert!(file.contains("# Hz S RI R 50\n"));
    assert_eq!(file.lines().filter(|l| !l.starts_with(['!', '#'])).count(), 41);
    // The file is also offered as a resource.
    let uri = sweep["resource"].as_str().unwrap();
    let read = client.request("resources/read", json!({ "uri": uri }));
    assert_eq!(read["contents"][0]["mimeType"], "text/plain");
    assert_eq!(read["contents"][0]["text"], file);

    // Out of range, and on a device that cannot sweep: explained, nothing sent.
    let wide = client.call(
        "sweep",
        json!({ "device": "sim-vna", "start_hz": 1e6, "stop_hz": 5e9 }),
    );
    assert_eq!(wide["isError"], true);
    assert!(wide["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("2700000000 Hz"));
    let mut dmm = Client::start(&["serve", "--sim", "dmm"]);
    let refused = dmm.call(
        "sweep",
        json!({ "device": "sim-dmm", "start_hz": 1e6, "stop_hz": 2e6 }),
    );
    assert!(refused["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("cannot sweep"));
}

#[test]
fn scans_the_spectrum_with_an_ubertooth_and_saves_every_bin() {
    let data = DataDir::new("spectrum");
    let mut client = Client::start(&["serve", "--sim", "ubertooth,dmm", "--data-dir", data.arg()]);
    let listed = client.call("devices", json!({}));
    let device = listed["structuredContent"]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["driver"] == "sim.ubertooth")
        .unwrap()
        .clone();
    // Named after what the device calls itself; the simulator reports a made-up board.
    assert_eq!(device["alias"], "board-83");
    assert_eq!(device["can_scan_spectrum"], true);
    assert_eq!(device["identity"]["model"], "board 83");

    let overview = client.call("describe", json!({ "device": "board-83" }));
    let overview = &overview["structuredContent"];
    assert_eq!(overview["protocol"], "ubertooth");
    let capability = &overview["capabilities"]["spectrum"];
    assert_eq!(capability["traces"], json!(["peak", "average"]));
    assert_eq!(capability["calibrated"], false);
    assert_eq!(
        (&capability["min_frequency_hz"], &capability["max_frequency_hz"]),
        (&json!(2.4e9), &json!(2.483e9))
    );

    // No address, no range: "the spectrum analyzer" and the whole band.
    let result = client.call("spectrum", json!({ "device": "spectrum analyzer", "passes": 6 }));
    let scan = &result["structuredContent"];
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(scan["device"], "board-83");
    assert_eq!((&scan["bins"], &scan["passes"]), (&json!(84), &json!(6)));
    assert_eq!(
        (&scan["start_hz"], &scan["stop_hz"]),
        (&json!(2.4e9), &json!(2.483e9))
    );
    assert_eq!(scan["resolution_hz"], 1e6);
    assert_eq!(scan["traces"][0]["name"], "peak");
    assert_eq!(scan["traces"][0]["max_dbm"], -58.0);
    assert_eq!(scan["traces"][0]["max_dbm_at_hz"], 2.437e9);
    assert_eq!(scan["traces"][1]["name"], "average");
    // Most of the band is empty, so the median is the noise floor.
    assert!(scan["traces"][0]["median_dbm"].as_f64().unwrap() < -90.0);
    let peaks = scan["peaks"]["found"].as_array().unwrap();
    assert_eq!(peaks[0], json!({ "hz": 2.437e9, "dbm": -58.0 }));
    assert_eq!(peaks[1], json!({ "hz": 2.402e9, "dbm": -70.0 }));
    assert_eq!(scan["calibrated"], false);
    assert!(scan["caution"].as_str().unwrap().starts_with("UNCALIBRATED"));
    assert!(result.to_string().len() < 2500, "the reply stays small");

    let path = scan["file"].as_str().unwrap();
    assert!(path.ends_with("-board-83-spectrum.csv"), "{path}");
    let file = std::fs::read_to_string(path).unwrap();
    let mut lines = file.lines();
    assert_eq!(lines.next(), Some("frequency_hz,peak_dbm,average_dbm"));
    assert_eq!(lines.clone().count(), 84);
    assert!(lines.any(|l| l.starts_with("2437000000,-58,-58")), "{file}");
    let read = client.request("resources/read", json!({ "uri": scan["resource"] }));
    assert_eq!(read["contents"][0]["text"], file);

    // A part of the band, with the default number of passes.
    let narrow = client.call(
        "spectrum",
        json!({ "device": "board-83", "start_hz": 2.43e9, "stop_hz": 2.445e9 }),
    );
    assert_eq!(narrow["structuredContent"]["bins"], 16);
    assert_eq!(narrow["structuredContent"]["passes"], 10);

    // Out of the band, and on a device that cannot scan: explained.
    let wide = client.call(
        "spectrum",
        json!({ "device": "board-83", "start_hz": 2.3e9, "stop_hz": 2.5e9 }),
    );
    assert_eq!(wide["isError"], true);
    assert!(wide["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("2483000000 Hz"));
    let refused = client.call("spectrum", json!({ "device": "sim-dmm" }));
    assert_eq!(refused["isError"], true);
    assert!(refused["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("cannot scan a spectrum"));

    // Device commands go through `invoke`; raw access cannot reach a transmitter either.
    let board = client.call(
        "invoke",
        json!({ "device": "board-83", "command": "system.api_version" }),
    );
    assert_eq!(board["structuredContent"]["value"], "1.07");
    let found = client.call(
        "search_commands",
        json!({ "device": "board-83", "query": "transmit" }),
    );
    let ids = found["structuredContent"].to_string();
    assert!(!ids.contains("jam") && !ids.contains("tx_test"), "{ids}");
}

#[test]
fn a_configured_plugin_is_reachable_by_name_and_nothing_else_is() {
    let data = DataDir::new("plugin");
    std::fs::create_dir_all(&data.0).unwrap();
    let script = data.0.join("bridge.sh");
    std::fs::write(
        &script,
        "while IFS= read -r line; do\n  case \"$line\" in\n    \"*IDN?\") echo \"ACME,BRIDGE-1,B007,2.0\" ;;\n    \"SYSTem:ERRor?\") echo '0,\"No error\"' ;;\n    \"TEMP?\") echo \"21.5\" ;;\n  esac\ndone\n",
    )
    .unwrap();
    let config = data.0.join("config.toml");
    std::fs::write(
        &config,
        format!(
            "[policy]\nraw = \"queries\"\n\n[[plugin]]\nname = \"oven\"\ncommand = [\"sh\", {:?}]\n",
            script.to_str().unwrap()
        ),
    )
    .unwrap();
    let mut client = Client::start(&["serve", "--config", config.to_str().unwrap()]);

    let connected = client.call("connect", json!({ "address": "plugin://oven", "alias": "oven" }));
    assert_eq!(
        connected["structuredContent"]["identity"]["model"], "BRIDGE-1",
        "{connected}"
    );
    assert_eq!(connected["structuredContent"]["driver"], "generic.scpi");
    let reading = client.call("raw", json!({ "device": "oven", "command": "TEMP?" }));
    assert_eq!(reading["structuredContent"]["response"], "21.5", "{reading}");

    // A model cannot make the server run a program of its choosing.
    for address in ["plugin://sh", "plugin:///bin/sh", "plugin://oven;id"] {
        let refused = client.call("connect", json!({ "address": address }));
        assert_eq!(refused["isError"], true, "{address}: {refused}");
    }
}

/// A bench file in a fresh directory, with the given contents.
fn bench_file(name: &str, contents: &str) -> std::path::PathBuf {
    let path = scratch(name).join("bench.toml");
    if !contents.is_empty() {
        std::fs::write(&path, contents).unwrap();
    }
    path
}

#[test]
fn a_saved_device_is_used_by_name_without_connecting_first() {
    let bench = bench_file(
        "bench-lazy",
        "[[device]]\nname = \"vna\"\naddress = \"sim://vna2\"\ndescription = \"LiteVNA on the RF bench, port 1 to the filter\"\n",
    );
    let mut client = Client::start(&["serve", "--bench", bench.to_str().unwrap()]);

    // Nothing is connected, and the saved device is offered with its description.
    let listed = client.call("devices", json!({}));
    let listed = &listed["structuredContent"];
    assert_eq!(listed["devices"], json!([]));
    assert_eq!(listed["saved"][0]["name"], "vna");
    assert_eq!(listed["saved"][0]["connected"], false);
    assert_eq!(
        listed["saved"][0]["description"],
        "LiteVNA on the RF bench, port 1 to the filter"
    );

    // The user says "sweep with the VNA": no address, no connect call.
    let sweep = client.call(
        "sweep",
        json!({ "device": "VNA", "start_hz": 50e6, "stop_hz": 150e6, "points": 11 }),
    );
    let sweep = &sweep["structuredContent"];
    assert_eq!(sweep["device"], "vna", "{sweep}");
    assert_eq!(sweep["points"], 11);

    // Now it is connected, under its saved name and with its description.
    let listed = client.call("devices", json!({}));
    let listed = &listed["structuredContent"];
    assert_eq!(listed["saved"], json!([]));
    assert_eq!(listed["devices"][0]["alias"], "vna");
    assert_eq!(listed["devices"][0]["driver"], "sim.vna2");
    assert_eq!(
        listed["devices"][0]["description"],
        "LiteVNA on the RF bench, port 1 to the filter"
    );

    // What it turned out to be is written back, so the next run can find it by kind.
    let text = std::fs::read_to_string(&bench).unwrap();
    assert!(text.contains("classes = [\"vna\"]"), "{text}");
    assert!(text.contains("kind = "), "{text}");
    assert!(
        text.contains("description = \"LiteVNA on the RF bench, port 1 to the filter\""),
        "{text}"
    );

    // Disconnected, it is offered as saved again, and comes back when asked for by kind.
    client.call("disconnect", json!({ "device": "vna" }));
    let listed = client.call("devices", json!({}));
    assert_eq!(listed["structuredContent"]["saved"][0]["classes"], json!(["vna"]));
    let again = client.call("describe", json!({ "device": "network analyzer" }));
    assert_eq!(again["isError"], json!(false), "{again}");
    let listed = client.call("devices", json!({}));
    assert_eq!(listed["structuredContent"]["devices"][0]["alias"], "vna");
}

#[test]
fn a_device_is_found_by_its_kind_when_there_is_only_one() {
    let bench = bench_file("bench-kind", "");
    let mut client = Client::start(&["serve", "--sim", "dmm,scope", "--bench", bench.to_str().unwrap()]);
    for wanted in ["multimeter", "DMM", "the multimeter"] {
        let reading = client.call("measure", json!({ "device": wanted, "quantity": "voltage_dc" }));
        assert_eq!(reading["structuredContent"]["unit"], "V", "{wanted}: {reading}");
    }
    let reading = client.call(
        "measure",
        json!({ "device": "scope", "quantity": "frequency", "channel": 1 }),
    );
    assert_eq!(reading["structuredContent"]["unit"], "Hz", "{reading}");

    // Nothing of that kind: the answer says what there is.
    let none = error_text(&client.call(
        "sweep",
        json!({ "device": "vna", "start_hz": 1e6, "stop_hz": 2e6 }),
    ));
    assert!(none.contains("no device named \"vna\""), "{none}");
    assert!(none.contains("sim-dmm") && none.contains("sim-scope"), "{none}");

    // Two of a kind: it does not guess, and says how to tell them apart.
    let mut two = Client::start(&[
        "serve",
        "--sim",
        "dmm,vna,vna2",
        "--bench",
        bench.to_str().unwrap(),
    ]);
    let which = error_text(&two.call(
        "sweep",
        json!({ "device": "vna", "start_hz": 50e6, "stop_hz": 150e6 }),
    ));
    assert!(which.contains("could be any of"), "{which}");
    assert!(which.contains("Ask the user which one"), "{which}");
    // By name it still works.
    let listed = two.call("devices", json!({}));
    let names: Vec<&str> = listed["structuredContent"]["devices"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|d| d["classes"] == json!(["vna"]))
        .map(|d| d["alias"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 2, "{listed}");
    let sweep = two.call(
        "sweep",
        json!({ "device": names[0], "start_hz": 50e6, "stop_hz": 150e6, "points": 5 }),
    );
    assert_eq!(sweep["structuredContent"]["points"], 5, "{sweep}");
}

#[test]
fn a_remembered_device_is_known_by_its_name_after_a_restart() {
    let bench = bench_file("bench-remember", "");
    let arg = bench.to_str().unwrap();
    {
        let mut client = Client::start(&["serve", "--bench", arg]);
        client.call("connect", json!({ "address": "sim://dmm" }));
        // The user says: "call this one bench-dmm, it sits on the 3.3 V rail".
        let saved = client.call(
            "remember",
            json!({ "device": "sim-dmm", "name": "bench-dmm", "description": "on the 3.3 V rail of the test board" }),
        );
        let saved = &saved["structuredContent"];
        assert_eq!(saved["remembered"]["name"], "bench-dmm", "{saved}");
        assert_eq!(saved["remembered"]["address"], "sim://dmm");
        assert_eq!(saved["remembered"]["classes"], json!(["multimeter"]));
        assert_eq!(saved["saved_to"], arg);

        // The connected device carries the new name at once; the old one is gone.
        let reading = client.call(
            "measure",
            json!({ "device": "bench-dmm", "quantity": "voltage_dc" }),
        );
        assert_eq!(reading["structuredContent"]["unit"], "V");
        let old = error_text(&client.call(
            "measure",
            json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
        ));
        assert!(
            old.contains("bench-dmm (on the 3.3 V rail of the test board)"),
            "{old}"
        );

        // Changing only the description keeps the name.
        let saved = client.call(
            "remember",
            json!({ "device": "bench-dmm", "description": "moved to the 5 V rail" }),
        );
        assert_eq!(saved["structuredContent"]["remembered"]["name"], "bench-dmm");
        // A name that cannot be an alias is refused, and nothing changes.
        let bad = error_text(&client.call("remember", json!({ "device": "bench-dmm", "name": "my meter" })));
        assert!(bad.contains("must be 1-64 characters"), "{bad}");
    }

    // A new server process: the device is there by name, with nothing connected.
    let mut client = Client::start(&["serve", "--bench", arg]);
    let listed = client.call("devices", json!({}));
    let listed = &listed["structuredContent"];
    assert_eq!(listed["devices"], json!([]));
    assert_eq!(listed["saved"].as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed["saved"][0]["name"], "bench-dmm");
    assert_eq!(listed["saved"][0]["description"], "moved to the 5 V rail");
    let reading = client.call(
        "measure",
        json!({ "device": "bench-dmm", "quantity": "voltage_dc" }),
    );
    assert!((reading["structuredContent"]["value"].as_f64().unwrap() - 3.3).abs() < 0.01);

    // A saved device can be renamed while it is not connected, and forgotten.
    client.call("disconnect", json!({ "device": "bench-dmm" }));
    let renamed = client.call("remember", json!({ "device": "bench-dmm", "name": "rail-meter" }));
    assert_eq!(
        renamed["structuredContent"]["remembered"]["name"], "rail-meter",
        "{renamed}"
    );
    assert_eq!(
        renamed["structuredContent"]["remembered"]["description"],
        "moved to the 5 V rail"
    );
    let listed = client.call("devices", json!({}));
    assert_eq!(listed["structuredContent"]["saved"].as_array().unwrap().len(), 1);
    let gone = client.call("forget", json!({ "device": "rail-meter" }));
    assert_eq!(gone["structuredContent"]["forgotten"], "rail-meter");
    let listed = client.call("devices", json!({}));
    assert_eq!(listed["structuredContent"]["saved"], json!([]));
    let missing = error_text(&client.call("forget", json!({ "device": "rail-meter" })));
    assert!(missing.contains("no saved device"), "{missing}");
    assert!(!std::fs::read_to_string(&bench).unwrap().contains("[[device]]"));
}

#[test]
fn a_saved_device_that_is_not_there_says_so_plainly() {
    // Nothing listens on port 1.
    let bench = bench_file(
        "bench-absent",
        "[[device]]\nname = \"scope\"\naddress = \"tcp://127.0.0.1:1\"\ndescription = \"the Rigol on the left\"\n",
    );
    let mut client = Client::start(&["serve", "--bench", bench.to_str().unwrap()]);
    let said = error_text(&client.call(
        "measure",
        json!({ "device": "scope", "quantity": "frequency", "channel": 1 }),
    ));
    assert!(
        said.contains("the saved device \"scope\" at tcp://127.0.0.1:1 could not be connected"),
        "{said}"
    );
    assert!(said.contains("plugged in and switched on"), "{said}");
    // Disconnecting something that is only saved does not connect it first.
    let said = error_text(&client.call("disconnect", json!({ "device": "scope" })));
    assert!(said.contains("\"scope\" is not connected"), "{said}");
    // The file is exactly as the user wrote it.
    assert!(!std::fs::read_to_string(&bench).unwrap().contains("kind"));
}

#[test]
fn connecting_a_saved_address_uses_its_saved_name() {
    let bench = bench_file(
        "bench-address",
        "[[device]]\nname = \"left-scope\"\naddress = \"sim://scope\"\ndescription = \"probes on the clock line\"\n",
    );
    let mut client = Client::start(&["serve", "--bench", bench.to_str().unwrap()]);
    let connected = client.call("connect", json!({ "address": "sim://scope" }));
    let connected = &connected["structuredContent"];
    assert_eq!(connected["alias"], "left-scope", "{connected}");
    assert_eq!(connected["description"], "probes on the clock line");
    assert!(std::fs::read_to_string(&bench)
        .unwrap()
        .contains("classes = [\"oscilloscope\"]"));
}

#[test]
fn a_broken_bench_file_stops_the_server_with_a_reason() {
    let bench = bench_file(
        "bench-broken",
        "[[device]]\nname = \"a b\"\naddress = \"sim://dmm\"\n",
    );
    let output = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
        .args(["serve", "--bench", bench.to_str().unwrap()])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let said = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        said.contains("bench.toml") && said.contains("must be 1-64 characters"),
        "{said}"
    );
}

#[test]
fn bp5_builtin_works_without_external_programs() {
    let mut c = Client::launch(&["serve", "--allow-raw", "all"], json!({}), true);
    let connected = c.call("connect", json!({"address":"sim://bp5","alias":"bp"}));
    assert_eq!(
        connected["structuredContent"]["driver"], "buspirate.5",
        "{connected}"
    );
    let descriptor = c.call("describe", json!({"device":"bp"}));
    assert!(descriptor.to_string().contains("bpio2"), "{descriptor}");
    let commands = c.call("search_commands", json!({"device":"bp","query":"status"}));
    assert!(commands.to_string().contains("status.device"), "{commands}");
    let denied = c.call("raw", json!({"device":"bp","command":"DEVICE?"}));
    assert_eq!(denied["isError"], true);
    for _ in 0..10 {
        let reply = c.call(
            "invoke",
            json!({"device":"bp","command":"status.device","args":{}}),
        );
        let status: Value =
            serde_json::from_str(reply["structuredContent"]["value"].as_str().expect("status text")).unwrap();
        assert_eq!(status["firmware"], "SIMULATED");
        assert_eq!(status["protocol"], "2.0");
        assert_eq!(status["power"]["enabled"], false);
        assert!(status["pins"]["labels"].is_null());
    }
    // Bus traffic and the supply stay off without --allow-actuate, whatever --allow-raw says.
    for command in ["i2c.scan", "power.enable"] {
        let denied = c.call("invoke", json!({"device":"bp","command":command,"args":{}}));
        assert_eq!(denied["isError"], true, "{denied}");
    }
    let disconnected = c.call("disconnect", json!({"device":"bp"}));
    assert_ne!(disconnected["isError"], true, "{disconnected}");
}

/// A local port that accepts connections and counts them.
fn listening_port() -> (u16, std::sync::Arc<std::sync::atomic::AtomicU32>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let counted = std::sync::Arc::clone(&count);
    std::thread::spawn(move || {
        for socket in listener.incoming().flatten() {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(socket);
        }
    });
    (port, count)
}

#[test]
fn connect_only_reaches_known_addresses_unless_the_operator_allows_more() {
    use std::sync::atomic::Ordering;
    let (port, connections) = listening_port();
    let address = format!("tcp://127.0.0.1:{port}");

    // By default an address from nowhere is refused, and nothing is opened.
    let mut client = Client::start(&["serve"]);
    for unknown in [
        address.as_str(),
        "serial:///dev/console",
        "tcp://169.254.169.254:80",
    ] {
        let refused = client.call("connect", json!({ "address": unknown }));
        assert_eq!(refused["isError"], true, "{refused}");
        let text = error_text(&refused);
        assert!(
            text.contains("denied by policy") && text.contains("--allow-connect"),
            "{text}"
        );
    }
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    // Files are not serial ports, whatever the policy.
    let file = client.call("connect", json!({ "address": "serial:///etc/hostname" }));
    assert!(error_text(&file).contains("invalid address"), "{file}");
    // Simulators need no permission.
    let sim = client.call("connect", json!({ "address": "sim://dmm" }));
    assert_eq!(sim["structuredContent"]["driver"], "sim.dmm", "{sim}");
    drop(client);

    // The operator allows the host: now the connection is attempted (and finds no instrument).
    let mut allowed = Client::start(&["serve", "--allow-connect", "127.0.0.1"]);
    let attempted = allowed.call("connect", json!({ "address": address }));
    assert!(
        !error_text(&attempted).contains("denied by policy"),
        "{attempted}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 1);
    drop(allowed);

    // A device the user saved is reachable by name and by its address.
    let bench = bench_file(
        "bench-reach",
        &format!("[[device]]\nname = \"meter\"\naddress = \"{address}\"\n"),
    );
    let mut saved = Client::start(&["serve", "--bench", bench.to_str().unwrap()]);
    let by_address = saved.call("connect", json!({ "address": address }));
    assert!(
        !error_text(&by_address).contains("denied by policy"),
        "{by_address}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 2, "{by_address}");
    drop(saved);
    let mut saved = Client::start(&["serve", "--bench", bench.to_str().unwrap()]);
    let by_name = saved.call("measure", json!({ "device": "meter", "quantity": "voltage_dc" }));
    assert!(!error_text(&by_name).contains("denied by policy"), "{by_name}");
    let by_address = saved.call("connect", json!({ "address": address }));
    assert!(
        !error_text(&by_address).contains("denied by policy"),
        "{by_address}"
    );
    assert_eq!(connections.load(Ordering::SeqCst), 4, "{by_name}\n{by_address}");

    // A list that cannot be read stops the server instead of allowing nothing or everything.
    let output = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
        .args(["serve", "--allow-connect", "10.0.0.0/40"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("prefix length"));
}

#[cfg(unix)]
#[test]
fn saved_files_are_private_and_never_written_through_a_link() {
    use std::os::unix::fs::PermissionsExt;
    let parent = scratch("private-data");
    let data = parent.join("data");
    let mut client = Client::start(&["serve", "--sim", "scope", "--data-dir", data.to_str().unwrap()]);
    let capture = client.call("capture", json!({ "device": "scope", "channel": 1 }));
    let path = capture["structuredContent"]["file"].as_str().unwrap().to_string();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(std::path::Path::new(&path)), 0o600);

    // A link planted in the data directory is not served as a saved file.
    let secret = parent.join("secret.txt");
    std::fs::write(&secret, "secret").unwrap();
    std::os::unix::fs::symlink(&secret, data.join("1-000-scope-planted.csv")).unwrap();
    let read = client.exchange(
        "resources/read",
        json!({ "uri": "hwmcp://data/1-000-scope-planted.csv" }),
    );
    assert!(
        read["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no saved file"),
        "{read}"
    );
    let listed = client.request("resources/list", json!({})).to_string();
    assert!(!listed.contains("planted"), "{listed}");
    drop(client);

    // A directory other users can write to is refused.
    let shared = parent.join("shared");
    std::fs::create_dir_all(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o777)).unwrap();
    let mut client = Client::start(&["serve", "--sim", "scope", "--data-dir", shared.to_str().unwrap()]);
    let refused = client.call("capture", json!({ "device": "scope", "channel": 1 }));
    assert!(error_text(&refused).contains("other users"), "{refused}");
    assert!(std::fs::read_dir(&shared).unwrap().next().is_none());
}

#[test]
fn without_a_data_directory_files_go_under_the_users_own() {
    let home = scratch("home");
    let mut client = Client::start_at_home(&["serve", "--sim", "scope"], &home);
    let capture = client.call("capture", json!({ "device": "scope", "channel": 1 }));
    let path = std::path::PathBuf::from(capture["structuredContent"]["file"].as_str().unwrap());
    let home = home.canonicalize().unwrap();
    assert!(
        path.starts_with(&home),
        "{} is not under {}",
        path.display(),
        home.display()
    );
    assert!(
        path.parent().unwrap().ends_with("hardware-mcp/data"),
        "{}",
        path.display()
    );
}

#[test]
fn saved_files_beyond_the_limit_make_room_oldest_first() {
    let data = scratch("retention");
    let mut client = Client::start(&[
        "serve",
        "--sim",
        "scope",
        "--data-dir",
        data.to_str().unwrap(),
        "--data-limit",
        "1",
    ]);
    std::fs::write(data.join("my-notes.txt"), "kept").unwrap();
    // Save until well over the limit has been written.
    let (mut files, mut written) = (Vec::new(), 0u64);
    while written < (5 << 20) / 2 {
        assert!(
            files.len() < 2000,
            "captures are too small for this test: {written} bytes"
        );
        let capture = client.call("capture", json!({ "device": "sim-scope", "channel": 1 }));
        let file = capture["structuredContent"]["file"].as_str().unwrap().to_string();
        written += std::fs::metadata(&file).unwrap().len();
        files.push(file);
    }
    let exists = |path: &String| std::path::Path::new(path).exists();
    assert!(exists(files.last().unwrap()), "the newest file is always kept");
    assert!(!exists(&files[0]), "the oldest made room");
    let kept: u64 = files
        .iter()
        .filter(|f| exists(f))
        .map(|f| std::fs::metadata(f).unwrap().len())
        .sum();
    assert!(kept <= 1 << 20, "{kept} bytes kept");
    assert!(
        files.iter().filter(|f| exists(f)).count() >= 2,
        "more than one fits"
    );
    assert!(
        data.join("my-notes.txt").exists(),
        "files the server did not save are left alone"
    );
}

/// The size of a PNG, from its header.
fn png_size(file: &[u8]) -> (u32, u32) {
    assert_eq!(&file[..8], b"\x89PNG\r\n\x1a\n");
    let field = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
    (field(16), field(20))
}

#[test]
fn previews_a_label_and_prints_it_only_when_the_operator_allows() {
    use base64::Engine;
    let data = DataDir::new("label");
    let mut client = Client::start(&["serve", "--sim", "d11s,dmm", "--data-dir", data.arg()]);
    let listed = client.call("devices", json!({}));
    let devices = listed["structuredContent"]["devices"].as_array().unwrap();
    let printer = devices.iter().find(|d| d["driver"] == "fichero.d11s").unwrap();
    assert_eq!(printer["can_print_labels"], true);
    assert_eq!(printer["classes"], json!(["label_printer"]));
    let name = printer["alias"].as_str().unwrap().to_string();
    let overview = client.call("describe", json!({ "device": "label printer" }));
    assert_eq!(
        overview["structuredContent"]["capabilities"]["print_label"],
        json!({ "tape_width_mm": 12.0, "default_length_mm": 30, "min_length_mm": 10, "max_length_mm": 100, "max_copies": 10 })
    );

    // A preview is an image of the label, four pixels a dot with a border, and a file.
    let label =
        json!({ "device": "label printer", "text": "PSU-07\n5 V 3 A", "qr": "https://example.com/i/7" });
    let mut preview = label.clone();
    preview["preview"] = json!(true);
    let result = client.call("print_label", preview);
    assert_ne!(result["isError"], true, "{result}");
    let summary: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(summary["device"], name.as_str());
    assert_eq!(
        (&summary["printed"], &summary["length_mm"], &summary["width_mm"]),
        (&json!(0), &json!(30), &json!(12))
    );
    assert!(summary["note"].as_str().unwrap().contains("nothing was printed"));
    assert_eq!(result["content"][1]["mimeType"], "image/png");
    let image = base64::engine::general_purpose::STANDARD
        .decode(result["content"][1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(png_size(&image), (240 * 4 + 16, 96 * 4 + 16));
    let path = summary["file"].as_str().unwrap();
    assert!(path.ends_with(&format!("-{name}-label.png")), "{path}");
    assert_eq!(std::fs::read(path).unwrap(), image);
    let longer = client.call(
        "print_label",
        json!({ "device": name, "text": "Rack 3 patch panel", "length_mm": 50, "preview": true }),
    );
    let image = base64::engine::general_purpose::STANDARD
        .decode(longer["content"][1]["data"].as_str().unwrap())
        .unwrap();
    assert_eq!(png_size(&image), (400 * 4 + 16, 96 * 4 + 16));

    // Printing uses up a label: not without the operator's word.
    let refused = client.call("print_label", label.clone());
    assert_eq!(refused["isError"], true);
    let why = refused["content"][0]["text"].as_str().unwrap();
    assert!(
        why.contains("printing uses up labels") && why.contains("--allow-actuate=confirm"),
        "{why}"
    );

    // What cannot be printed is explained, preview or not.
    for (arguments, expected) in [
        (json!({ "device": name, "preview": true }), "needs text"),
        (
            json!({ "device": name, "text": "x", "length_mm": 5, "preview": true }),
            "10 to 100 mm",
        ),
        (
            json!({ "device": name, "text": "a very long line that cannot fit on this label", "preview": true }),
            "does not fit",
        ),
        (
            json!({ "device": name, "text": "x", "copies": 11 }),
            "1 to 10 copies",
        ),
        (
            json!({ "device": "sim-dmm", "text": "x", "preview": true }),
            "cannot print labels",
        ),
    ] {
        let result = client.call("print_label", arguments.clone());
        assert_eq!(result["isError"], true, "{arguments}");
        let why = result["content"][0]["text"].as_str().unwrap();
        assert!(why.contains(expected), "{arguments}: {why}");
    }

    // With the operator's word, it prints, and says how many.
    let mut client = Client::start(&[
        "serve",
        "--sim",
        "d11s",
        "--allow-actuate",
        "--data-dir",
        data.arg(),
    ]);
    let mut two = label.clone();
    two["copies"] = json!(2);
    let result = client.call("print_label", two);
    assert_ne!(result["isError"], true, "{result}");
    let summary: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(summary["printed"], 2);
    assert!(summary["note"].as_str().unwrap().contains("finished"));
    let state = client.call(
        "invoke",
        json!({ "device": "label printer", "command": "status.state" }),
    );
    assert_eq!(state["structuredContent"]["value"], "ready");
}

#[test]
fn asks_before_printing_a_label_and_says_what_it_prints() {
    let mut client = Client::start_with(
        &["serve", "--sim", "d11s", "--allow-actuate=confirm"],
        json!({ "elicitation": {} }),
    );
    let arguments = json!({ "device": "label printer", "text": "Fragile", "qr": "INV-0042" });
    client.answer = "decline";
    let result = client.call("print_label", arguments.clone());
    let question = client.asked.last().unwrap().clone();
    assert!(
        question.contains("This prints 1 label of 30 x 12 mm"),
        "{question}"
    );
    assert!(
        question.contains("with the text \"Fragile\" and a QR code for \"INV-0042\""),
        "{question}"
    );
    assert!(
        !question.contains("PRINT "),
        "the user is not asked about rows of dots: {question}"
    );
    assert_eq!(result["isError"], true);
    assert!(error_text(&result).contains("declined"));
    // A preview asks nothing.
    let mut preview = arguments.clone();
    preview["preview"] = json!(true);
    assert_ne!(client.call("print_label", preview)["isError"], true);
    assert_eq!(client.asked.len(), 1);
    client.answer = "accept";
    let result = client.call("print_label", arguments);
    assert_ne!(result["isError"], true, "{result}");
    assert_eq!(client.asked.len(), 2);
}

#[test]
fn a_label_is_drawn_to_the_printer_it_is_for() {
    use base64::Engine;
    let data = DataDir::new("labels-two");
    let mut client = Client::start(&[
        "serve",
        "--sim",
        "lm280,d11s",
        "--allow-actuate",
        "--data-dir",
        data.arg(),
    ]);
    // Two printers: "label printer" alone does not say which.
    let unclear = client.call(
        "print_label",
        json!({ "device": "label printer", "text": "x", "preview": true }),
    );
    assert_eq!(unclear["isError"], true);
    let listed = client.call("devices", json!({}));
    let devices = listed["structuredContent"]["devices"].as_array().unwrap();
    let name_of = |driver: &str| {
        let device = devices.iter().find(|d| d["driver"] == driver).unwrap();
        device["alias"].as_str().unwrap().to_string()
    };
    for (driver, size) in [
        ("dymo.labelmanager", (210 * 4 + 16, 64 * 4 + 16)),
        ("fichero.d11s", (240 * 4 + 16, 96 * 4 + 16)),
    ] {
        let result = client.call(
            "print_label",
            json!({ "device": name_of(driver), "text": "HDMI 2" }),
        );
        assert_ne!(result["isError"], true, "{result}");
        let summary: Value = serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(summary["printed"], 1, "{driver}");
        let image = base64::engine::general_purpose::STANDARD
            .decode(result["content"][1]["data"].as_str().unwrap())
            .unwrap();
        assert_eq!(png_size(&image), size, "{driver}");
    }
}

//! Drives the real binary as a daemon over HTTP: several MCP clients sharing
//! one bench, the live view's API, and who is let in.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use ureq::Agent;

const TOKEN: &str = "correct-horse-battery-staple";

struct Daemon {
    child: Child,
    base: String,
}

impl Daemon {
    fn start(args: &[&str]) -> Self {
        Self::start_on("127.0.0.1:0", args)
    }

    fn start_on(listen: &str, args: &[&str]) -> Self {
        Self::start_in("", listen, args)
    }

    /// A daemon with its own saved files, for tests that change them.
    fn start_in(own: &str, listen: &str, args: &[&str]) -> Self {
        let dir = std::env::temp_dir().join(format!("hwmcp-daemon-test-{}{own}", std::process::id()));
        let mut child = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
            .args(["daemon", "--listen", listen, "--data-dir"])
            .arg(&dir)
            .args(args)
            .env_remove("HARDWARE_MCP_TOKEN")
            .env("HARDWARE_MCP_BENCH", dir.join("bench.toml"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut base = None;
        let mut said = String::new();
        loop {
            let mut line = String::new();
            if stderr.read_line(&mut line).unwrap() == 0 {
                break;
            }
            if let Some(url) = line.trim().strip_prefix("hardware-mcp: listening on ") {
                base = Some(url.to_string());
                break;
            }
            said.push_str(&line);
        }
        let base = base.unwrap_or_else(|| panic!("the daemon did not start: {said}"));
        // Keep reading so the daemon never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut rest = String::new();
            let _ = stderr.read_to_string(&mut rest);
        });
        Self { child, base }
    }

    fn port(&self) -> &str {
        self.base.rsplit(':').next().unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn agent() -> Agent {
    Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_secs(20)))
        .build()
        .into()
}

/// GET with extra headers; returns status and body.
fn get(url: &str, headers: &[(&str, &str)]) -> (u16, String) {
    let mut request = agent().get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.call().unwrap();
    let body = response.body_mut().read_to_string().unwrap();
    (response.status().as_u16(), body)
}

fn get_json(url: &str) -> Value {
    let (status, body) = get(url, &[]);
    assert_eq!(status, 200, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// One MCP client session over streamable HTTP.
struct Client {
    agent: Agent,
    url: String,
    session: String,
    token: Option<String>,
    /// Send this Host header, as a tunnel would.
    host: Option<String>,
    next_id: u64,
}

impl Client {
    fn connect(daemon: &Daemon) -> Self {
        Self::connect_with(daemon, None)
    }

    fn connect_with(daemon: &Daemon, token: Option<&str>) -> Self {
        let mut client = Self {
            agent: agent(),
            // A daemon on every interface is reached through loopback: Windows will not connect to 0.0.0.0.
            url: format!("{}/mcp", daemon.base.replace("0.0.0.0", "127.0.0.1")),
            session: String::new(),
            token: token.map(str::to_string),
            host: None,
            next_id: 1,
        };
        let init = client.request(
            "initialize",
            json!({ "protocolVersion": "2025-06-18", "capabilities": {},
                    "clientInfo": { "name": "test", "version": "0" } }),
        );
        assert_eq!(init["result"]["serverInfo"]["name"], "hardware-mcp", "{init}");
        assert!(!client.session.is_empty(), "the server assigned no session id");
        let (status, _) = client.post(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        assert!((200..300).contains(&status));
        client
    }

    fn post(&mut self, message: Value) -> (u16, String) {
        let mut request = self
            .agent
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        if !self.session.is_empty() {
            request = request.header("Mcp-Session-Id", &self.session);
        }
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(host) = &self.host {
            request = request
                .header("Host", host)
                .header("X-Forwarded-For", "203.0.113.9");
        }
        let mut response = request.send(message.to_string()).unwrap();
        if let Some(id) = response.headers().get("mcp-session-id") {
            self.session = id.to_str().unwrap().to_string();
        }
        let body = response.body_mut().read_to_string().unwrap();
        (response.status().as_u16(), body)
    }

    /// Send a request and return the response message, taken from the reply's event stream.
    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let (status, body) =
            self.post(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        assert_eq!(status, 200, "{body}");
        body.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|message| message["id"] == id)
            .unwrap_or_else(|| panic!("no response to {method} in: {body}"))
    }

    /// Call a tool; returns whether it failed and its text.
    fn call(&mut self, tool: &str, arguments: Value) -> (bool, String) {
        let response = self.request("tools/call", json!({ "name": tool, "arguments": arguments }));
        let result = &response["result"];
        assert!(result.is_object(), "{response}");
        (
            result["isError"].as_bool().unwrap_or(false),
            result["content"][0]["text"].as_str().unwrap_or("").to_string(),
        )
    }

    fn ok(&mut self, tool: &str, arguments: Value) -> Value {
        let (failed, text) = self.call(tool, arguments);
        assert!(!failed, "{tool} failed: {text}");
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }
}

/// Read events from the stream until `enough` says so. Returns the events and their ids.
fn events(url: &str, headers: &[(&str, &str)], mut enough: impl FnMut(&[Value]) -> bool) -> Vec<Value> {
    let mut request = agent().get(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let response = request.call().unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let content_type = response.headers().get("content-type").unwrap().to_str().unwrap();
    assert!(content_type.starts_with("text/event-stream"), "{content_type}");
    let mut found = Vec::new();
    let (mut id, mut reader) = (String::new(), BufReader::new(response.into_body().into_reader()));
    while !enough(&found) {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0, "the event stream ended");
        if let Some(value) = line.trim_end().strip_prefix("id: ") {
            id = value.to_string();
        } else if let Some(data) = line.trim_end().strip_prefix("data: ") {
            let mut event: Value = serde_json::from_str(data).unwrap();
            assert!(
                id.ends_with(&format!("-{}", event["seq"])),
                "{id}: the event id is the server run and the sequence number"
            );
            event["id"] = json!(id);
            found.push(event);
        }
    }
    found
}

#[test]
fn serves_health_state_and_the_live_view() {
    let daemon = Daemon::start(&["--sim", "dmm,psu"]);
    assert_eq!(
        get(&format!("{}/healthz", daemon.base), &[]),
        (200, "ok\n".to_string())
    );

    let state = get_json(&format!("{}/api/state", daemon.base));
    assert_eq!(state["version"], env!("CARGO_PKG_VERSION"));
    let aliases: Vec<_> = state["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["alias"].as_str().unwrap())
        .collect();
    assert_eq!(aliases, ["sim-dmm", "sim-psu"]);
    assert_eq!(state["devices"][0]["policy"]["actuate"], "deny");
    assert!(state["drivers"].as_u64().unwrap() >= 12);

    let (status, page) = get(&format!("{}/", daemon.base), &[]);
    assert_eq!(status, 200);
    assert!(page.starts_with("<!doctype html>"));
    assert!(page.contains("/api/events") && page.contains("/api/state"));
    // The page is self-contained: it works on a bench with no internet.
    assert!(!page.contains("https://") && !page.contains("src=\"http"));
    // And it never builds markup from what instruments say.
    assert!(!page.contains("innerHTML"));

    assert_eq!(get(&format!("{}/nope", daemon.base), &[]).0, 404);
}

#[test]
fn clients_share_the_bench() {
    let daemon = Daemon::start(&["--sim", "dmm"]);
    let mut alice = Client::connect(&daemon);
    let mut bob = Client::connect(&daemon);
    assert_ne!(alice.session, bob.session);

    // What one client connects, the other can use.
    alice.ok(
        "connect",
        json!({ "address": "sim://scope", "alias": "shared-scope" }),
    );
    let seen = bob.ok("devices", json!({}));
    assert!(seen.to_string().contains("shared-scope"), "{seen}");
    let reading = bob.ok(
        "measure",
        json!({ "device": "shared-scope", "quantity": "frequency", "channel": 1 }),
    );
    assert_eq!(reading["unit"], "Hz");

    // The live view's API sees the same bench.
    let state = get_json(&format!("{}/api/state", daemon.base));
    assert_eq!(state["devices"].as_array().unwrap().len(), 2);

    // And what one disconnects is gone for the other.
    bob.ok("disconnect", json!({ "device": "shared-scope" }));
    let (failed, text) = alice.call(
        "measure",
        json!({ "device": "shared-scope", "quantity": "frequency", "channel": 1 }),
    );
    assert!(
        failed && text.contains("no device named \"shared-scope\""),
        "{text}"
    );
    alice.ok(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
    );
}

#[test]
fn many_clients_at_once_each_get_their_own_answer() {
    let daemon = Daemon::start(&["--sim", "dmm,psu"]);
    let workers: Vec<_> = (0..8)
        .map(|n| {
            let mut client = Client::connect(&daemon);
            std::thread::spawn(move || {
                for _ in 0..10 {
                    // Half ask the meter for volts, half ask the supply for amps.
                    let (device, quantity, unit) = if n % 2 == 0 {
                        ("sim-dmm", "resistance", "Ohm")
                    } else {
                        ("sim-psu", "current_dc", "A")
                    };
                    let reading = client.ok("measure", json!({ "device": device, "quantity": quantity }));
                    assert_eq!(reading["quantity"], quantity);
                    assert_eq!(reading["unit"], unit);
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
}

#[test]
fn events_report_what_happened_and_resume_where_a_viewer_left_off() {
    let daemon = Daemon::start(&["--sim", "dmm"]);
    let mut client = Client::connect(&daemon);
    client.ok(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
    );
    let (failed, _) = client.call("raw", json!({ "device": "sim-dmm", "command": "*RST" }));
    assert!(failed);
    let (failed, _) = client.call("measure", json!({ "device": "sim-dmm", "quantity": "bogus" }));
    assert!(failed);
    client.ok("connect", json!({ "address": "sim://psu" }));
    client.ok("disconnect", json!({ "device": "sim-psu" }));

    let url = format!("{}/api/events", daemon.base);
    let all = events(&url, &[], |found| found.len() == 6);
    let kinds: Vec<_> = all.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "connected",
            "operation",
            "operation",
            "operation",
            "connected",
            "disconnected"
        ]
    );
    assert_eq!(
        all.iter().map(|e| e["seq"].as_u64().unwrap()).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
    assert_eq!(all[0]["info"]["identity"]["model"], "SIM-DMM");

    let measured = &all[1];
    assert_eq!(
        (measured["op"].as_str(), measured["ok"].as_bool()),
        (Some("measure"), Some(true))
    );
    assert_eq!(measured["request"]["quantity"], "voltage_dc");
    assert!(
        measured["summary"].as_str().unwrap().ends_with(" V"),
        "{measured}"
    );

    let denied = &all[2];
    assert_eq!(
        (denied["op"].as_str(), denied["ok"].as_bool()),
        (Some("raw"), Some(false))
    );
    assert_eq!(denied["denied"], true);
    assert_eq!(denied["request"]["command"], "*RST");

    let wrong = &all[3];
    assert_eq!(
        (wrong["ok"].as_bool(), wrong["denied"].as_bool()),
        (Some(false), Some(false))
    );
    assert_eq!(all[5]["device"], "sim-psu");

    // A browser that reconnects says what it saw last and gets only the rest.
    let run = all[0]["id"]
        .as_str()
        .unwrap()
        .split('-')
        .next()
        .unwrap()
        .to_string();
    let id = move |seq: u64| format!("{run}-{seq}");
    let rest = events(&url, &[("Last-Event-ID", &id(4))], |found| found.len() == 2);
    assert_eq!(rest[0]["seq"], 5);

    // A browser that was watching before a restart names an event of the earlier run.
    // Its number means nothing now, so it gets everything, not "the rest" after it.
    for stale in ["12345-4", "4", "nonsense"] {
        let again = events(&url, &[("Last-Event-ID", stale)], |found| found.len() == 6);
        assert_eq!(again[0]["seq"], 1, "{stale}");
    }

    // A viewer that is already watching sees new activity as it happens.
    let base = daemon.base.clone();
    let watcher = std::thread::spawn(move || {
        events(
            &format!("{base}/api/events"),
            &[("Last-Event-ID", &id(6))],
            |found| !found.is_empty(),
        )
    });
    std::thread::sleep(Duration::from_millis(300));
    client.ok(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "resistance" }),
    );
    let live = watcher.join().unwrap();
    assert_eq!(live[0]["seq"], 7);
    assert_eq!(live[0]["request"]["quantity"], "resistance");
}

#[test]
fn requests_a_web_page_could_forge_are_refused() {
    let daemon = Daemon::start(&["--sim", "dmm"]);
    let port = daemon.port();
    for path in ["/", "/api/state", "/api/events", "/mcp"] {
        let url = format!("{}{path}", daemon.base);
        // A page elsewhere whose name resolves to this machine (DNS rebinding).
        let (status, body) = get(&url, &[("Host", "evil.example")]);
        assert_eq!(status, 403, "{path}: {body}");
        let (status, _) = get(&url, &[("Host", &format!("127.0.0.1.evil.example:{port}"))]);
        assert_eq!(status, 403, "{path}");
        // A page on another site calling straight in.
        let (status, _) = get(&url, &[("Origin", "http://evil.example")]);
        assert_eq!(status, 403, "{path}");
        let (status, _) = get(&url, &[("Origin", "null")]);
        assert_eq!(status, 403, "{path}");
    }
    // The live view's own requests carry its own origin, under either loopback name.
    let own = format!("http://127.0.0.1:{port}");
    assert_eq!(
        get(&format!("{}/api/state", daemon.base), &[("Origin", &own)]).0,
        200
    );
    let by_name = format!("http://localhost:{port}/api/state");
    let host = format!("localhost:{port}");
    let origin = format!("http://{host}");
    assert_eq!(get(&by_name, &[("Host", &host), ("Origin", &origin)]).0, 200);
}

#[test]
fn the_live_view_offers_setup_instructions_for_this_daemon() {
    let daemon = Daemon::start(&["--sim", "dmm"]);
    let page = get(&format!("{}/", daemon.base), &[]).1;
    assert!(
        page.contains("Connect an AI client") && page.contains("/api/clients"),
        "the page has the panel"
    );

    let listed = get_json(&format!("{}/api/clients", daemon.base));
    // The address in the instructions is the one this daemon really listens on.
    let mcp_url = format!("{}/mcp", daemon.base);
    assert_eq!(listed["mcp_url"], mcp_url);
    assert_eq!(listed["token_required"], false);
    let clients = listed["clients"].as_array().unwrap();
    let by_id = |id: &str| {
        clients
            .iter()
            .find(|c| c["id"] == id)
            .unwrap_or_else(|| panic!("no {id}"))
    };
    for id in [
        "claude-code",
        "claude-desktop",
        "chatgpt",
        "codex",
        "grok-build",
        "gemini-cli",
        "vscode",
        "cursor",
        "tunnel",
    ] {
        assert!(!by_id(id)["text"].as_str().unwrap().is_empty(), "{id}");
    }
    let claude = by_id("claude-code")["text"].as_str().unwrap();
    assert!(
        claude.contains(&format!("claude mcp add --transport http hardware {mcp_url}")),
        "{claude}"
    );
    // The path is the daemon's own binary, ready to paste.
    assert!(claude.contains(env!("CARGO_BIN_EXE_hardware-mcp")), "{claude}");
    assert_eq!(by_id("chatgpt")["reach"], "cloud");
    assert_eq!(by_id("claude-code")["reach"], "local");

    // Behind a token like everything else.
    let locked = Daemon::start(&["--sim", "dmm", "--token", TOKEN]);
    let url = format!("{}/api/clients", locked.base);
    assert_eq!(get(&url, &[]).0, 401);
    let (status, body) = get(&format!("{url}?token={TOKEN}"), &[]);
    assert_eq!(status, 200);
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["token_required"], true);
    // The token itself is never written into the instructions.
    assert!(!body.to_string().contains(TOKEN));
}

#[test]
fn a_tunnel_gets_in_only_with_a_token() {
    // No token: a request that a tunnel passed on is refused, whatever it calls the host.
    let open = Daemon::start(&["--sim", "dmm"]);
    for path in ["/", "/api/state", "/mcp"] {
        let url = format!("{}{path}", open.base);
        let (status, body) = get(&url, &[("Host", "bench.trycloudflare.example")]);
        assert_eq!(status, 403, "{path}");
        assert!(body.contains("--token"), "{body}");
        // A tunnel told to rewrite the Host header still gives itself away.
        for header in [
            "X-Forwarded-For",
            "X-Forwarded-Host",
            "Forwarded",
            "Cf-Connecting-Ip",
            "X-Real-Ip",
            "Via",
            "True-Client-Ip",
            "X-Forwarded-Port",
            "Fly-Client-Ip",
        ] {
            let (status, body) = get(&url, &[(header, "203.0.113.9")]);
            assert_eq!(status, 403, "{path} {header}");
            assert!(body.contains("proxy or tunnel"), "{body}");
        }
    }

    // With a token the same requests are served, and the token is still required.
    let daemon = Daemon::start(&["--sim", "dmm", "--token", TOKEN]);
    let url = format!("{}/api/state", daemon.base);
    let bearer = format!("Bearer {TOKEN}");
    let tunnel = [
        ("Host", "bench.trycloudflare.example"),
        ("X-Forwarded-For", "203.0.113.9"),
    ];
    assert_eq!(get(&url, &tunnel).0, 401);
    let mut with_token = tunnel.to_vec();
    with_token.push(("Authorization", &bearer));
    assert_eq!(get(&url, &with_token).0, 200);
    // Clients that can only be given a URL carry the token in it.
    assert_eq!(get(&format!("{url}?token={TOKEN}"), &tunnel).0, 200);

    // A whole MCP session under the tunnel's host name.
    let mut client = Client::connect_with(&daemon, Some(TOKEN));
    client.host = Some("bench.trycloudflare.example".into());
    let reading = client.ok(
        "measure",
        json!({ "device": "multimeter", "quantity": "voltage_dc" }),
    );
    assert_eq!(reading["unit"], "V");
}

#[test]
fn a_token_when_set_is_required_everywhere_but_the_health_check() {
    let daemon = Daemon::start(&["--sim", "dmm", "--token", TOKEN]);
    assert_eq!(get(&format!("{}/healthz", daemon.base), &[]).0, 200);
    for path in ["/", "/api/state", "/api/events", "/mcp"] {
        let url = format!("{}{path}", daemon.base);
        assert_eq!(get(&url, &[]).0, 401, "{path}");
        assert_eq!(
            get(&url, &[("Authorization", "Bearer wrong-wrong-wrong-wrong")]).0,
            401,
            "{path}"
        );
        assert_eq!(get(&format!("{url}?token={TOKEN}x"), &[]).0, 401, "{path}");
    }
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        get(
            &format!("{}/api/state", daemon.base),
            &[("Authorization", &bearer)]
        )
        .0,
        200
    );
    // The live view cannot set headers on its event stream, so it passes the token in the URL.
    assert_eq!(get(&format!("{}/?token={TOKEN}", daemon.base), &[]).0, 200);
    // Written the way a browser or library may encode it.
    let encoded: String = TOKEN.bytes().map(|b| format!("%{b:02X}")).collect();
    assert_eq!(
        get(&format!("{}/api/state?token={encoded}", daemon.base), &[]).0,
        200
    );
    assert_eq!(
        get(&format!("{}/api/state?token={encoded}%41", daemon.base), &[]).0,
        401
    );
    assert_eq!(
        get(&format!("{}/api/state?token={TOKEN}", daemon.base), &[]).0,
        200
    );

    let mut client = Client::connect_with(&daemon, Some(TOKEN));
    let reading = client.ok(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
    );
    assert_eq!(reading["unit"], "V");
}

/// Start a daemon that must refuse to start; returns what it said.
/// A daemon that starts anyway is stopped, so the test fails instead of hanging.
fn refusal(args: &[&str], token_in_env: Option<&str>) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"));
    command.arg("daemon").args(args).env_remove("HARDWARE_MCP_TOKEN");
    if let Some(token) = token_in_env {
        command.env("HARDWARE_MCP_TOKEN", token);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the daemon started with {args:?} instead of refusing");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success(), "the daemon should have refused to start");
    let mut said = String::new();
    child.stderr.take().unwrap().read_to_string(&mut said).unwrap();
    said
}

#[test]
fn refuses_to_face_the_network_without_a_token() {
    let said = refusal(&["--listen", "0.0.0.0:0"], None);
    assert!(said.contains("--token"), "{said}");
    let said = refusal(&["--listen", "0.0.0.0:0", "--token", "short"], None);
    assert!(said.contains("at least 16 characters"), "{said}");
    // With a token it starts, and answers to whatever name the network gives the machine.
    let daemon = Daemon::start_on("0.0.0.0:0", &["--sim", "dmm", "--token", TOKEN]);
    let url = format!("http://127.0.0.1:{}/api/state", daemon.port());
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        get(&url, &[("Host", "bench-pc.lan"), ("Authorization", &bearer)]).0,
        200
    );
    assert_eq!(get(&url, &[("Host", "bench-pc.lan")]).0, 401);
    let mut client = Client::connect_with(&daemon, Some(TOKEN));
    client.ok("devices", json!({}));
}

#[test]
fn the_token_can_come_from_the_environment() {
    // It got as far as judging the token, so the variable was read.
    let said = refusal(&["--listen", "0.0.0.0:0"], Some("short"));
    assert!(said.contains("at least 16 characters"), "{said}");
}

#[test]
fn a_token_with_characters_urls_encode_works_in_the_url() {
    let token = "p+a/s=s&w#o%rd with space!";
    let daemon = Daemon::start(&["--sim", "dmm", "--token", token]);
    let url = format!("{}/api/state", daemon.base);
    assert_eq!(get(&url, &[("Authorization", &format!("Bearer {token}"))]).0, 200);
    assert_eq!(
        get(
            &format!("{url}?token=p%2Ba%2Fs%3Ds%26w%23o%25rd%20with%20space!"),
            &[]
        )
        .0,
        200
    );
    assert_eq!(get(&format!("{url}?token=p+a/s=s"), &[]).0, 401);
}

#[test]
fn every_loopback_address_is_this_machine() {
    // 127.0.0.0/8 is all loopback; on Linux any of it can be listened on.
    if !cfg!(target_os = "linux") {
        return;
    }
    let daemon = Daemon::start_on("127.0.0.2:0", &["--sim", "dmm"]);
    assert!(daemon.base.starts_with("http://127.0.0.2:"), "{}", daemon.base);
    assert_eq!(get(&format!("{}/api/state", daemon.base), &[]).0, 200);
    let mut client = Client::connect(&daemon);
    client.ok(
        "measure",
        json!({ "device": "sim-dmm", "quantity": "voltage_dc" }),
    );
    // A name that only looks like one is still refused.
    let (status, _) = get(
        &format!("{}/api/state", daemon.base),
        &[("Host", "127.0.0.2.evil.example")],
    );
    assert_eq!(status, 403);
}

#[test]
fn responses_carry_headers_that_keep_the_page_to_itself() {
    let daemon = Daemon::start(&["--sim", "dmm"]);
    for path in ["/", "/api/state"] {
        let response = agent().get(&format!("{}{path}", daemon.base)).call().unwrap();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .map(|v| v.to_str().unwrap().to_string())
                .unwrap_or_default()
        };
        assert_eq!(header("x-content-type-options"), "nosniff", "{path}");
        assert_eq!(header("x-frame-options"), "DENY", "{path}");
        assert_eq!(header("referrer-policy"), "no-referrer", "{path}");
        if path == "/" {
            let policy = header("content-security-policy");
            assert!(
                policy.contains("default-src 'none'") && policy.contains("frame-ancestors 'none'"),
                "{policy}"
            );
            assert!(policy.contains("connect-src 'self'"), "{policy}");
        }
    }
}

// ---- the virtual bench ---------------------------------------------------------

/// PUT a body; returns status and reply.
fn put(url: &str, headers: &[(&str, &str)], body: &str) -> (u16, String) {
    let mut request = agent().put(url);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut response = request.send(body).unwrap();
    let reply = response.body_mut().read_to_string().unwrap();
    (response.status().as_u16(), reply)
}

const JSON: (&str, &str) = ("Content-Type", "application/json");

#[test]
fn the_virtual_bench_lists_and_reads_what_drivers_mark_for_it() {
    let daemon = Daemon::start(&["--sim", "psu,scope,vna"]);
    let (status, page) = get(&format!("{}/bench", daemon.base), &[]);
    assert_eq!(status, 200);
    assert!(
        page.contains("virtual bench") && page.contains("/api/bench/read"),
        "the page is not the bench"
    );

    let offered = get_json(&format!("{}/api/bench/values", daemon.base));
    let device = |alias: &str| {
        offered["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["alias"] == alias)
            .unwrap_or_else(|| panic!("{alias} is not offered: {offered}"))
            .clone()
    };
    let psu = device("sim-psu");
    assert_eq!(psu["name"], "hardware-mcp SIM-PSU");
    let voltage = &psu["values"][0];
    assert_eq!(
        (
            voltage["id"].as_str(),
            voltage["label"].as_str(),
            voltage["unit"].as_str(),
            voltage["kind"].as_str()
        ),
        (
            Some("measure:voltage_dc"),
            Some("Output voltage"),
            Some("V"),
            Some("number")
        )
    );
    let frequency = device("sim-scope")["values"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["id"] == "measure:frequency")
        .unwrap()
        .clone();
    assert_eq!(frequency["channels"], 2);
    // A device whose driver marks nothing is listed, with nothing to place.
    assert_eq!(device("sim-vna")["values"], json!([]));

    let read = |query: &str| get(&format!("{}/api/bench/read?{query}", daemon.base), &[]);
    let (status, body) = read("device=sim-psu&value=measure:voltage_dc");
    let reading: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, 200, "{body}");
    assert!(
        reading["value"].is_number() && reading["unit"] == "V" && reading["overload"] == false,
        "{body}"
    );
    let (_, body) = read("device=sim-psu&value=command:output.enabled");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap()["value"],
        false,
        "{body}"
    );
    let (status, body) = read("device=sim-scope&value=measure:frequency&channel=1");
    assert_eq!(
        (
            status,
            serde_json::from_str::<Value>(&body).unwrap()["value"].as_f64()
        ),
        (200, Some(1000.0)),
        "{body}"
    );

    // What is not marked cannot be read from a browser, and a missing device is told apart.
    for (query, expected) in [
        ("device=sim-psu&value=command:protection.over_voltage", 422),
        ("device=sim-psu&value=measure:nope", 422),
        ("device=sim-scope&value=measure:frequency", 422),
        ("device=nobody&value=measure:voltage_dc", 404),
        ("device=sim-psu", 400),
    ] {
        let (status, body) = read(query);
        assert_eq!(status, expected, "{query}: {body}");
    }

    // Reading for the bench does not fill the activity feed.
    let state = get_json(&format!("{}/api/state", daemon.base));
    assert_eq!(state["devices"].as_array().unwrap().len(), 3);
    let (_, events) = get_events(&daemon.base);
    assert!(!events.contains("\"op\""), "bench reads were published: {events}");
}

/// The events sent so far, read until the stream goes quiet.
fn get_events(base: &str) -> (u16, String) {
    let agent: Agent = Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .timeout_global(Some(Duration::from_millis(700)))
        .build()
        .into();
    let mut response = agent.get(&format!("{base}/api/events")).call().unwrap();
    let status = response.status().as_u16();
    let mut text = Vec::new();
    let mut reader = response.body_mut().as_reader();
    let mut chunk = [0u8; 4096];
    while let Ok(n) = reader.read(&mut chunk) {
        if n == 0 {
            break;
        }
        text.extend_from_slice(&chunk[..n]);
    }
    (status, String::from_utf8_lossy(&text).into_owned())
}

#[test]
fn the_virtual_bench_keeps_its_layout_and_only_takes_it_from_its_own_page() {
    let daemon = Daemon::start_in("-layout", "127.0.0.1:0", &["--sim", "psu"]);
    let url = format!("{}/api/bench/layout", daemon.base);
    let layout = json!({ "tiles": [
        { "device": "sim-psu", "value": "measure:voltage_dc", "title": "Rail", "x": 2, "y": 1, "w": 5, "h": 4, "period_ms": 2000, "span_s": 900, "low": -0.5, "high": 5.0 },
        { "device": "scope", "value": "measure:frequency", "channel": 2, "x": 99, "y": 0, "w": 5, "h": 4, "junk": "<script>" },
    ] });
    let (status, body) = put(&url, &[JSON], &layout.to_string());
    assert_eq!(status, 200, "{body}");
    let saved = get_json(&url);
    assert_eq!(saved["tiles"][0], layout["tiles"][0]);
    // A tile beyond the edge is brought back in, and what the page does not know is dropped.
    assert_eq!(
        saved["tiles"][1],
        json!({ "device": "scope", "value": "measure:frequency", "channel": 2, "x": 19, "y": 0, "w": 5, "h": 4, "period_ms": 1000 })
    );

    // Another site's page cannot replace it, nor can a form post.
    let origin = ("Origin", "http://evil.example");
    assert_eq!(put(&url, &[JSON, origin], r#"{"tiles":[]}"#).0, 403);
    assert_eq!(
        put(&url, &[("Content-Type", "text/plain")], r#"{"tiles":[]}"#).0,
        415
    );
    // Nor is anything stored that is not a layout, or is too much of one.
    assert_eq!(
        put(
            &url,
            &[JSON],
            r#"{"tiles":[{"device":"","value":"v","x":0,"y":0,"w":2,"h":2}]}"#
        )
        .0,
        422
    );
    assert_eq!(
        put(
            &url,
            &[JSON],
            r#"{"tiles":[{"device":"d","value":"v","x":0,"y":0,"w":2,"h":2,"period_ms":1}]}"#
        )
        .0,
        422
    );
    let tile = r#"{"device":"d","value":"v","x":0,"y":0,"w":2,"h":2}"#;
    assert_eq!(
        put(
            &url,
            &[JSON],
            &format!(r#"{{"tiles":[{}]}}"#, vec![tile; 201].join(","))
        )
        .0,
        422
    );
    let huge = format!(r#"{{"tiles":[],"pad":"{}"}}"#, "x".repeat(300 * 1024));
    assert_eq!(put(&url, &[JSON], &huge).0, 413);
    assert_eq!(get_json(&url), saved, "a refused layout replaced the saved one");

    // It outlives the daemon.
    drop(daemon);
    let again = Daemon::start_in("-layout", "127.0.0.1:0", &["--sim", "psu"]);
    assert_eq!(get_json(&format!("{}/api/bench/layout", again.base)), saved);
    let (_, body) = put(
        &format!("{}/api/bench/layout", again.base),
        &[JSON],
        r#"{"tiles":[]}"#,
    );
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({ "tiles": [] })
    );
}

#[test]
fn the_virtual_bench_needs_the_token_when_one_is_set() {
    let daemon = Daemon::start_in("-token", "127.0.0.1:0", &["--sim", "psu", "--token", TOKEN]);
    for path in [
        "/bench",
        "/api/bench/values",
        "/api/bench/layout",
        "/api/bench/read?device=sim-psu&value=measure:voltage_dc",
    ] {
        assert_eq!(get(&format!("{}{path}", daemon.base), &[]).0, 401, "{path}");
        let with = if path.contains('?') {
            format!("{path}&token={TOKEN}")
        } else {
            format!("{path}?token={TOKEN}")
        };
        assert_eq!(get(&format!("{}{with}", daemon.base), &[]).0, 200, "{with}");
    }
    let url = format!("{}/api/bench/layout", daemon.base);
    assert_eq!(put(&url, &[JSON], r#"{"tiles":[]}"#).0, 401);
    assert_eq!(
        put(
            &url,
            &[JSON, ("Authorization", &format!("Bearer {TOKEN}"))],
            r#"{"tiles":[]}"#
        )
        .0,
        200
    );
}

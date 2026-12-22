//! The command line of the `hardware-mcp` binary.

use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
        .args(args)
        .env_remove("HARDWARE_MCP_BENCH")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn drivers_lists_the_library() {
    let output = run(&["drivers"]);
    assert!(output.status.success());
    let stdout = text(&output.stdout);
    for id in [
        "generic.scpi",
        "keysight.truevolt",
        "rigol.ds1000z",
        "rigol.dp800",
        "rigol.dg1000z",
        "riden.rd6006",
        "riden.rd6012_18_24",
        "nanovna.nanovna",
        "sim.dmm",
        "sim.scope",
        "sim.psu",
        "sim.vna",
    ] {
        assert!(stdout.contains(id), "{id} missing from:\n{stdout}");
    }
}

#[test]
fn version_and_help_work() {
    assert!(text(&run(&["--version"]).stdout).starts_with("hardware-mcp "));
    let help = text(&run(&["serve", "--help"]).stdout);
    for flag in ["--sim", "--allow-raw", "--allow-actuate", "--data-dir"] {
        assert!(help.contains(flag), "{flag} missing from:\n{help}");
    }
}

#[test]
fn unknown_simulated_model_fails_at_startup() {
    let output = run(&["serve", "--sim", "toaster"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("toaster"));
    assert!(output.stdout.is_empty(), "nothing but protocol may go to stdout");
}

#[test]
fn broken_driver_directory_fails_at_startup() {
    let dir = std::env::temp_dir().join(format!("hwmcp-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("bad.toml"), "this is not a descriptor").unwrap();
    let output = run(&["--drivers", dir.to_str().unwrap(), "drivers"]);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(text(&output.stderr).contains("bad.toml"));
}

#[test]
fn invalid_flags_are_usage_errors() {
    assert_eq!(
        run(&["serve", "--allow-raw", "everything"]).status.code(),
        Some(2)
    );
    assert_eq!(run(&[]).status.code(), Some(2));
}

#[test]
fn server_exits_cleanly_when_the_client_goes_away() {
    // stdin is closed immediately: the server must not hang.
    let output = run(&["serve", "--sim", "dmm"]);
    assert!(output.stdout.is_empty());
    assert!(text(&output.stderr).contains("sim-dmm"));
}

#[test]
fn a_broken_config_file_stops_the_server_with_an_explanation() {
    let dir = std::env::temp_dir().join(format!("hwmcp-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, contents, expected) in [
        ("typo.toml", "[policy]\nraw = \"sometimes\"", "sometimes"),
        ("unknown.toml", "[polcy]\nraw = \"deny\"", "polcy"),
        (
            "selector.toml",
            "[[policy.device]]\nactuate = \"allow\"",
            "serial, address, model",
        ),
        (
            "limit.toml",
            "[policy.limits]\n\"output.voltage\" = {}",
            "min or max",
        ),
    ] {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        let output = run(&["serve", "--config", path.to_str().unwrap()]);
        assert!(!output.status.success(), "{name}");
        let stderr = text(&output.stderr);
        assert!(
            stderr.contains(expected) && stderr.contains(name),
            "{name}: {stderr}"
        );
    }
    let missing = run(&["serve", "--config", "/nonexistent/hardware-mcp.toml"]);
    assert!(!missing.status.success());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn replay_needs_transcripts() {
    let none = run(&["replay", "/nonexistent/session"]);
    assert!(!none.status.success());
    assert!(text(&none.stderr).contains("/nonexistent/session"));
    let dir = std::env::temp_dir().join(format!("hwmcp-cli-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let empty = run(&["replay", dir.to_str().unwrap()]);
    assert!(!empty.status.success());
    assert!(text(&empty.stderr).contains("no *.session"));
    let garbage = dir.join("bad.session");
    std::fs::write(&garbage, "this is not a transcript").unwrap();
    let bad = run(&["replay", garbage.to_str().unwrap()]);
    assert!(!bad.status.success());
    assert!(text(&bad.stdout).contains("FAILED"));
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn discover_runs_and_reports() {
    let output = run(&["discover", "--wait", "0.2"]);
    assert!(output.status.success(), "{}", text(&output.stderr));
    assert!(!text(&output.stdout).is_empty());
}

fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hwmcp-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn repository(path: &str) -> String {
    format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn driver_lint_passes_the_library_and_fails_a_bad_descriptor() {
    let library = run(&["driver", "lint", "--strict"]);
    let stdout = text(&library.stdout);
    assert!(library.status.success(), "{stdout}{}", text(&library.stderr));
    assert!(stdout.contains("ok       riden.rd6006"), "{stdout}");
    assert!(stdout.contains("ok       buspirate.5"), "{stdout}");
    assert!(stdout.contains("0 error(s), 0 warning(s)"), "{stdout}");

    // The descriptor files in the repository, checked from disk.
    let files = run(&["driver", "lint", "--strict", &repository("drivers")]);
    assert!(files.status.success(), "{}", text(&files.stdout));
    // As many as are compiled in.
    let summary = |out: &str| out.lines().last().unwrap_or_default().to_string();
    let counted = summary(&text(&files.stdout));
    assert!(counted.contains("descriptor(s) checked"), "{counted}");
    assert_eq!(counted, summary(&stdout));

    let dir = scratch("lint");
    let good = std::fs::read_to_string(repository("drivers/sim/psu.toml")).unwrap();
    // A register address that cannot exist, and no longer an energizing class.
    let bad = good
        .replace("REG 8 x100 {value}", "REG 80000 x100 {value}")
        .replace(
            "whatever is connected.\"\nsafety = \"actuate\"",
            "whatever is connected.\"\nsafety = \"configure\"",
        );
    assert_ne!(bad, good);
    std::fs::write(dir.join("psu.toml"), bad).unwrap();
    let output = run(&["driver", "lint", dir.to_str().unwrap()]);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.contains("error  ") && stdout.contains("register address"),
        "{stdout}"
    );
    assert!(
        stdout.contains("warning") && stdout.contains("output.enabled: looks like it energizes"),
        "{stdout}"
    );
    assert!(text(&output.stderr).contains("1 error(s)"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn driver_lint_strict_fails_on_warnings_only() {
    let dir = scratch("strict");
    let source = std::fs::read_to_string(repository("drivers/rigol/dp800.toml")).unwrap();
    let start = source.find("notes = \"\"\"").unwrap();
    let end = source[start + 11..].find("\"\"\"").unwrap() + start + 14;
    let without_notes = format!("{}{}", &source[..start], &source[end..]);
    std::fs::write(dir.join("dp800.toml"), without_notes).unwrap();

    let lenient = run(&["driver", "lint", dir.to_str().unwrap()]);
    assert!(lenient.status.success(), "{}", text(&lenient.stdout));
    assert!(text(&lenient.stdout).contains("warning  ") && text(&lenient.stdout).contains("no notes"));
    let strict = run(&["driver", "lint", "--strict", dir.to_str().unwrap()]);
    assert_eq!(strict.status.code(), Some(1));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn driver_coverage_counts_what_recorded_sessions_exercise() {
    let sessions = repository("drivers");
    let table = run(&["driver", "coverage", "--sessions", &sessions]);
    let stdout = text(&table.stdout);
    assert!(table.status.success(), "{stdout}{}", text(&table.stderr));
    for id in ["sim.dmm", "sim.scope", "sim.psu", "sim.vna"] {
        let row = stdout.lines().find(|l| l.starts_with(&format!("{id} "))).unwrap();
        let sessions: usize = row.split_whitespace().nth(3).unwrap().parse().unwrap();
        assert!(sessions >= 1, "{row}");
    }
    let untested = stdout.lines().find(|l| l.starts_with("rigol.dp800 ")).unwrap();
    assert!(
        untested.contains("untested") && untested.contains("0/9"),
        "{untested}"
    );

    let dir = scratch("coverage");
    let reference = dir.join("dp800.txt");
    std::fs::write(
        &reference,
        ":SOURce[<n>]:CURRent[:LEVel] <value>\n:SYSTem:BEEPer {ON|OFF}\n",
    )
    .unwrap();
    let detail = run(&[
        "driver",
        "coverage",
        "--driver",
        "rigol.dp800",
        "--reference",
        reference.to_str().unwrap(),
    ]);
    let stdout = text(&detail.stdout);
    assert!(detail.status.success(), "{}", text(&detail.stderr));
    assert!(
        stdout.contains("reference list: 2 commands, 1 mapped by the driver, 1 not mapped"),
        "{stdout}"
    );
    assert!(stdout.contains("not mapped: SYST:BEEP"), "{stdout}");

    let unknown = run(&["driver", "coverage", "--driver", "acme.none"]);
    assert_eq!(unknown.status.code(), Some(1));
    assert_eq!(
        run(&["driver", "coverage", "--reference", "x"]).status.code(),
        Some(2)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_plugin_defined_twice_is_a_configuration_error() {
    let dir = scratch("plugins");
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "[[plugin]]\nname = \"a\"\ncommand = [\"true\"]\n[[plugin]]\nname = \"a\"\ncommand = [\"false\"]\n",
    )
    .unwrap();
    let output = run(&["serve", "--config", config.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("defined twice"),
        "{}",
        text(&output.stderr)
    );

    std::fs::write(&config, "[[plugin]]\nname = \"bad name\"\ncommand = [\"true\"]\n").unwrap();
    let output = run(&["serve", "--config", config.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        text(&output.stderr).contains("plugin name"),
        "{}",
        text(&output.stderr)
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_adds_lists_and_removes_saved_devices() {
    let dir = std::env::temp_dir().join(format!("hwmcp-cli-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let file = dir.join("bench.toml");
    let file = file.to_str().unwrap();

    let empty = run(&["bench", "list", "--bench", file]);
    assert!(empty.status.success());
    assert!(text(&empty.stdout).contains("0 saved device(s)"));
    assert_eq!(
        text(&run(&["bench", "path", "--bench", file]).stdout).trim(),
        file
    );

    let added = run(&[
        "bench",
        "add",
        "vna",
        "nanovna2:///dev/ttyACM0",
        "--description",
        "LiteVNA on the RF bench",
        "--bench",
        file,
    ]);
    assert!(added.status.success(), "{}", text(&added.stderr));
    assert!(run(&["bench", "add", "dmm", "tcp://10.0.0.5", "--bench", file])
        .status
        .success());

    let listed = text(&run(&["bench", "list", "--bench", file]).stdout);
    assert!(
        listed.contains("vna") && listed.contains("nanovna2:///dev/ttyACM0"),
        "{listed}"
    );
    assert!(listed.contains("LiteVNA on the RF bench"), "{listed}");
    assert!(listed.contains("2 saved device(s)"), "{listed}");

    // Bad input is refused with a reason and changes nothing.
    let bad: [(&[&str], &str); 3] = [
        (
            &["bench", "add", "my vna", "sim://vna", "--bench", file],
            "must be 1-64 characters",
        ),
        (&["bench", "add", "x", "nowhere", "--bench", file], "address"),
        (&["bench", "remove", "nope", "--bench", file], "no saved device"),
    ];
    for (args, why) in bad {
        let output = run(args);
        assert!(!output.status.success(), "{args:?}");
        assert!(text(&output.stderr).contains(why), "{}", text(&output.stderr));
    }
    assert!(text(&run(&["bench", "list", "--bench", file]).stdout).contains("2 saved device(s)"));

    let removed = run(&["bench", "remove", "VNA", "--bench", file]);
    assert!(
        text(&removed.stdout).contains("removed \"vna\""),
        "{}",
        text(&removed.stdout)
    );
    assert!(text(&run(&["bench", "list", "--bench", file]).stdout).contains("1 saved device(s)"));

    // Without --bench the file comes from the environment, or the configuration directory.
    let from_env = Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
        .args(["bench", "path"])
        .env("HARDWARE_MCP_BENCH", file)
        .output()
        .unwrap();
    assert_eq!(text(&from_env.stdout).trim(), file);
    let default = text(&run(&["bench", "path"]).stdout);
    assert!(
        default.trim().ends_with("bench.toml") && default.contains("hardware-mcp"),
        "{default}"
    );
}

#[test]
fn setup_shows_how_to_connect_each_client() {
    let listed = text(&run(&["setup"]).stdout);
    for id in [
        "claude-code",
        "claude-desktop",
        "chatgpt",
        "codex",
        "grok-build",
        "gemini-cli",
        "tunnel",
    ] {
        assert!(listed.contains(id), "{id} is missing from:\n{listed}");
    }
    assert!(listed.contains("hardware-mcp setup <client>"), "{listed}");

    // The instructions carry this binary's real path, and the address asked for.
    let binary = env!("CARGO_BIN_EXE_hardware-mcp");
    let desktop = text(&run(&["setup", "Claude Desktop"]).stdout);
    assert!(
        desktop.contains("claude_desktop_config.json") && desktop.contains("\"args\": [\"serve\"]"),
        "{desktop}"
    );
    assert!(desktop.contains(&binary.replace('\\', "\\\\")), "{desktop}");
    let codex = text(&run(&["setup", "codex", "--url", "http://127.0.0.1:9999/mcp"]).stdout);
    assert!(
        codex.contains("codex mcp add hardware --url http://127.0.0.1:9999/mcp"),
        "{codex}"
    );
    assert!(codex.contains("[mcp_servers.hardware]"), "{codex}");
    let tunnel = text(&run(&["setup", "tunnel"]).stdout);
    assert!(
        tunnel.contains("--token") && tunnel.contains("?token=YOUR-TOKEN"),
        "{tunnel}"
    );

    let unknown = run(&["setup", "netscape"]);
    assert!(!unknown.status.success());
    assert!(text(&unknown.stderr).contains("run `hardware-mcp setup` for the list"));
}

#[test]
fn the_client_guide_in_the_repository_is_the_generated_one() {
    let generated = text(&run(&["setup", "--markdown"]).stdout);
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/CLIENTS.md");
    let stored = std::fs::read_to_string(path).unwrap_or_default();
    assert!(
        stored == generated,
        "docs/CLIENTS.md is out of date; regenerate it with: hardware-mcp setup --markdown > docs/CLIENTS.md"
    );
    assert!(generated.contains("# Connecting AI clients") && generated.contains("/path/to/hardware-mcp"));
}

#[test]
fn discover_takes_a_number_of_seconds() {
    for wait in ["nan", "inf", "NaN"] {
        let output = run(&["discover", "--wait", wait]);
        assert!(!output.status.success(), "{wait}");
        let said = text(&output.stderr);
        assert!(said.contains("number of seconds"), "{wait}: {said}");
        assert!(!said.contains("panicked"), "{said}");
    }
}

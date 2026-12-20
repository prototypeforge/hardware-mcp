//! The command line of the `hardware-mcp` binary.

use std::process::{Command, Output, Stdio};

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hardware-mcp"))
        .args(args)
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
        "sim.dmm",
        "sim.scope",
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

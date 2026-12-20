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

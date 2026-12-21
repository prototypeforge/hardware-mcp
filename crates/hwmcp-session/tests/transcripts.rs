//! Recording sessions, replaying them without the instrument, and
//! snapshot / restore of instrument settings.

use std::path::{Path, PathBuf};

use hwmcp_core::Error;
use hwmcp_driver::{Driver, Registry};
use hwmcp_session::transcript::{Entry, Transcript};
use hwmcp_session::{replay, ActuatePolicy, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use serde_json::{json, Map, Value};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn open() -> Policy {
    Policy::new(RawPolicy::All, ActuatePolicy::Allow)
}

/// A fresh directory under the system's temporary directory.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hwmcp-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn only_transcript(dir: &Path) -> Transcript {
    let files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(files[0].extension().unwrap(), "session");
    Transcript::load(&files[0]).unwrap()
}

/// Drive the simulated oscilloscope through every kind of operation, including failures.
async fn record_scope(dir: &Path) -> Transcript {
    let m = SessionManager::new(Registry::builtin().unwrap(), open()).with_recording(dir);
    m.connect("sim://scope", Some("scope")).await.unwrap();
    m.measure_channel("scope", "frequency", Some(1)).await.unwrap();
    m.invoke("scope", "timebase.scale", &args(json!({ "value": "2ms" })))
        .await
        .unwrap();
    m.invoke("scope", "timebase.scale", &Map::new()).await.unwrap();
    m.capture("scope", 2).await.unwrap();
    m.screenshot("scope").await.unwrap();
    m.raw("scope", "*OPC?").await.unwrap();
    assert!(m.raw("scope", "BOGUS:COMMAND 1").await.is_err());
    m.disconnect("scope").await.unwrap();
    only_transcript(dir)
}

#[tokio::test]
async fn a_recorded_session_holds_operations_messages_and_outcomes() {
    let dir = scratch("record");
    let transcript = record_scope(&dir).await;
    assert_eq!(transcript.header["address"], "sim://scope");
    assert_eq!(transcript.entries[0], Entry::Write(b"*IDN?".to_vec()));

    let count = |f: fn(&Entry) -> bool| transcript.entries.iter().filter(|e| f(e)).count();
    assert_eq!(count(|e| matches!(e, Entry::Op(_))), 7);
    assert_eq!(count(|e| matches!(e, Entry::Outcome(_))), 7);
    assert_eq!(
        count(|e| matches!(e, Entry::Block(_))),
        2,
        "waveform and screenshot"
    );
    let outcomes: Vec<&Value> = transcript
        .entries
        .iter()
        .filter_map(|e| match e {
            Entry::Outcome(v) => Some(v),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes[0]["ok"]["unit"], "Hz");
    assert_eq!(outcomes[3]["ok"]["points"], 1200);
    assert!(
        outcomes[6]["error"].is_string(),
        "the failed command is recorded as a failure"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_recording_replays_without_the_instrument() {
    let dir = scratch("replay");
    let transcript = record_scope(&dir).await;
    let report = replay(Registry::builtin().unwrap(), &transcript).await.unwrap();
    assert_eq!(report.driver, "sim.scope");
    assert_eq!(report.operations, 7);
    assert!(report.messages > 10);
    assert_eq!(report.differences, Vec::<String>::new());

    // The text form on disk replays the same way.
    let reparsed = Transcript::parse(&transcript.to_string()).unwrap();
    let report = replay(Registry::builtin().unwrap(), &reparsed).await.unwrap();
    assert!(report.differences.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replay_catches_a_driver_that_now_sends_something_else() {
    let dir = scratch("drift");
    let transcript = record_scope(&dir).await;

    // The same driver with one command template changed.
    let source = include_str!("../../../drivers/sim/scope.toml");
    assert!(source.contains(":TIMebase:MAIN:SCALe {value}"));
    let changed = source.replace(":TIMebase:MAIN:SCALe {value}", ":TIMebase:SCALe {value}");
    let mut registry = Registry::builtin().unwrap();
    registry
        .add(Driver::from_toml(&changed, "changed").unwrap())
        .unwrap();

    let report = replay(registry, &transcript).await.unwrap();
    assert_eq!(report.differences.len(), 1);
    assert!(
        report.differences[0].contains("TIMebase"),
        "{:?}",
        report.differences
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn replay_catches_a_changed_outcome() {
    let dir = scratch("outcome");
    let mut transcript = record_scope(&dir).await;
    // Pretend the instrument used to answer something else.
    let reply = transcript
        .entries
        .iter_mut()
        .find(|e| matches!(e, Entry::Read(r) if r.as_slice() == b"1"))
        .expect("the *OPC? reply");
    *reply = Entry::Read(b"0".to_vec());
    let report = replay(Registry::builtin().unwrap(), &transcript).await.unwrap();
    assert_eq!(report.differences.len(), 1);
    assert!(
        report.differences[0].contains("recorded"),
        "{:?}",
        report.differences
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn timeouts_are_recorded_and_replayed_without_waiting() {
    let dir = scratch("timeout");
    let m = SessionManager::new(Registry::builtin().unwrap(), open())
        .with_timeout(std::time::Duration::from_millis(50))
        .with_recording(&dir);
    // An instrument that says nothing to one query and has no error to explain it.
    let instrument = Scripted::new("ACME,QUIET,1,1").reply("SYST:ERR?", "0,\"No error\"");
    m.connect_transport(
        "test://quiet",
        Box::new(SimTransport::new(Box::new(instrument))),
        Some("q"),
    )
    .await
    .unwrap();
    assert!(m.raw("q", "SILENT?").await.is_err());
    m.disconnect("q").await.unwrap();

    let transcript = only_transcript(&dir);
    assert!(transcript
        .entries
        .iter()
        .any(|e| matches!(e, Entry::ReadError(_))));
    let started = std::time::Instant::now();
    let report = replay(Registry::builtin().unwrap(), &transcript).await.unwrap();
    assert!(report.differences.is_empty(), "{:?}", report.differences);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn snapshot_and_restore_bring_settings_back() {
    let m = SessionManager::new(Registry::builtin().unwrap(), open());
    m.connect("sim://scope", Some("scope")).await.unwrap();
    let get = |command: &'static str, a: Value| {
        let m = &m;
        async move { m.invoke("scope", command, &args(a)).await.unwrap().value.unwrap() }
    };

    m.invoke("scope", "timebase.scale", &args(json!({ "value": "5ms" })))
        .await
        .unwrap();
    m.invoke(
        "scope",
        "channel.scale",
        &args(json!({ "channel": 2, "value": 0.5 })),
    )
    .await
    .unwrap();
    let snapshot = m.snapshot("scope").await.unwrap();
    assert_eq!(snapshot.driver, "sim.scope");
    assert!(
        snapshot.settings.len() >= 8,
        "{} settings",
        snapshot.settings.len()
    );
    assert!(snapshot.skipped.is_empty(), "{:?}", snapshot.skipped);
    let per_channel = snapshot
        .settings
        .iter()
        .filter(|s| s.command == "channel.scale")
        .count();
    assert_eq!(per_channel, 2, "one entry per channel");

    // It survives being written to a file and read back.
    let saved = serde_json::to_string(&snapshot).unwrap();
    let snapshot: hwmcp_session::Snapshot = serde_json::from_str(&saved).unwrap();

    m.invoke("scope", "timebase.scale", &args(json!({ "value": "1us" })))
        .await
        .unwrap();
    m.invoke(
        "scope",
        "channel.scale",
        &args(json!({ "channel": 2, "value": 5 })),
    )
    .await
    .unwrap();
    let restored = m.restore("scope", &snapshot).await.unwrap();
    assert_eq!(restored.applied, snapshot.settings.len());
    assert!(restored.skipped.is_empty(), "{:?}", restored.skipped);
    assert_eq!(restored.other_instrument, None, "the same unit");

    // The live view and the event log show a restore like any other operation.
    let (history, _) = m.subscribe();
    let shown = history
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .find(|e| e["op"] == "restore")
        .expect("a restore event");
    assert_eq!(shown["ok"], true, "{shown}");
    assert!(shown["summary"].as_str().unwrap().contains("applied"), "{shown}");

    // A snapshot from another unit of the same model is written, and says so.
    let mut from_elsewhere = snapshot.clone();
    from_elsewhere.identity.serial = "OTHER-UNIT-7".into();
    let copied = m.restore("scope", &from_elsewhere).await.unwrap();
    assert_eq!(copied.applied, snapshot.settings.len());
    let note = copied.other_instrument.expect("a note about the other unit");
    assert!(note.contains("OTHER-UNIT-7"), "{note}");
    assert_eq!(get("timebase.scale", json!({})).await["value"], 0.005);
    assert_eq!(get("channel.scale", json!({ "channel": 2 })).await["value"], 0.5);
    assert_eq!(m.snapshot("scope").await.unwrap(), snapshot);
}

#[tokio::test]
async fn a_snapshot_only_fits_the_driver_it_was_taken_with() {
    let m = SessionManager::new(Registry::builtin().unwrap(), open());
    m.connect("sim://scope", Some("scope")).await.unwrap();
    m.connect("sim://dmm", Some("dmm")).await.unwrap();
    let snapshot = m.snapshot("scope").await.unwrap();
    let refused = m.restore("dmm", &snapshot).await.unwrap_err();
    assert!(matches!(refused, Error::Unsupported(_)), "{refused}");
    assert!(matches!(m.snapshot("nope").await, Err(Error::NotFound(_))));
}

#[tokio::test]
async fn restore_leaves_energizing_settings_alone_unless_allowed() {
    let source = r#"
        [driver]
        id = "test.psu"
        name = "Test supply"
        class = ["power_supply"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,PSU1,1,1"]
        [[match]]
        idn = { manufacturer = "ACME", model = "PSU1" }
        [[command]]
        id = "output.voltage"
        doc = "Output voltage setpoint."
        safety = "actuate"
        args = [{ name = "value", type = "quantity", unit = "V", min = 0, max = 30 }]
        set = "VOLT {value}"
        get = "VOLT?"
        [[command]]
        id = "display.brightness"
        safety = "configure"
        doc = "Display brightness."
        args = [{ name = "value", type = "int", min = 0, max = 10 }]
        set = "DISP:BRIG {value}"
        get = "DISP:BRIG?"
        [[command]]
        id = "sense.range"
        safety = "configure"
        doc = "A setting this unit cannot report."
        args = [{ name = "value", type = "quantity", unit = "V" }]
        set = "RANG {value}"
        get = "RANG?"
    "#;
    for (actuate, expected) in [
        (ActuatePolicy::Deny, vec!["DISP:BRIG 3"]),
        (ActuatePolicy::Confirm, vec!["DISP:BRIG 3"]),
        (ActuatePolicy::Allow, vec!["VOLT 5", "DISP:BRIG 3"]),
    ] {
        let mut registry = Registry::builtin().unwrap();
        registry.add(Driver::from_toml(source, "test").unwrap()).unwrap();
        let instrument = Scripted::new("ACME,PSU1,1,1")
            .reply("VOLT?", "5.000")
            .reply("DISP:BRIG?", "3")
            .reply("RANG?", "9.9E37")
            .accept("VOLT 5")
            .accept("DISP:BRIG 3");
        let log = instrument.log();
        let m = SessionManager::new(registry, Policy::new(RawPolicy::Deny, actuate));
        m.connect_transport(
            "test://psu",
            Box::new(SimTransport::new(Box::new(instrument))),
            Some("psu"),
        )
        .await
        .unwrap();

        let snapshot = m.snapshot("psu").await.unwrap();
        assert_eq!(snapshot.settings.len(), 2);
        assert_eq!(
            snapshot.skipped.len(),
            1,
            "the overloaded range has no value to restore"
        );
        assert_eq!(snapshot.skipped[0].command, "sense.range");
        log.lock().unwrap().clear();

        let restored = m.restore("psu", &snapshot).await.unwrap();
        assert_eq!(*log.lock().unwrap(), expected, "{actuate:?}");
        assert_eq!(restored.applied, expected.len());
        assert_eq!(restored.skipped.len(), 2 - expected.len());
    }
}

/// Every transcript stored next to a driver (`drivers/<vendor>/sessions/*.session`)
/// must still replay. Recording one on a real instrument puts its driver under
/// test here without further work.
#[tokio::test]
async fn every_transcript_in_the_driver_library_replays() {
    fn collect(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, found);
            } else if path.extension().is_some_and(|e| e == "session") {
                found.push(path);
            }
        }
    }
    let mut files = Vec::new();
    collect(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../drivers"),
        &mut files,
    );
    files.sort();
    assert!(
        files.len() >= 2,
        "the simulated instruments' transcripts are missing"
    );
    for file in files {
        let transcript = Transcript::load(&file).unwrap();
        let report = replay(Registry::builtin().unwrap(), &transcript).await.unwrap();
        assert!(report.operations > 0, "{} has no operations", file.display());
        assert_eq!(report.differences, Vec::<String>::new(), "{}", file.display());
    }
}

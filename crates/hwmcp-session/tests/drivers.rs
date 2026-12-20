//! Conformance: every driver in the library is exercised end to end against a
//! scripted instrument built from its own descriptor. Adding a descriptor to
//! `drivers/` automatically puts it, and every command in it, under test here.

use std::sync::Arc;

use hwmcp_driver::value::{Kind, TypeSpec};
use hwmcp_driver::{Driver, Operation, Registry};
use hwmcp_session::{Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use serde_json::{json, Map, Value};

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

fn manager() -> SessionManager {
    // Everything allowed: this suite checks drivers, not policy.
    SessionManager::new(
        Registry::builtin().unwrap(),
        Policy {
            raw: RawPolicy::All,
            actuate: true,
        },
    )
}

/// A valid sample value for an argument of the given type.
fn sample(spec: &TypeSpec) -> Value {
    match spec.kind {
        Kind::Quantity => json!(spec.min.or(spec.max).unwrap_or(1.0)),
        Kind::Int => json!(spec.min.or(spec.max).unwrap_or(1.0) as i64),
        Kind::Bool => json!(true),
        Kind::Enum => json!(spec.keywords[0].name),
        Kind::String => json!("TEST"),
        Kind::Channel => json!(1),
    }
}

/// What an instrument would answer for a value of the given type.
fn response(spec: &TypeSpec) -> String {
    match spec.kind {
        Kind::Quantity => "1.500000e+00".into(),
        Kind::Int => "2".into(),
        Kind::Bool => "1".into(),
        Kind::Enum => spec.keywords[0].name.to_ascii_uppercase(),
        Kind::String => "\"TEXT\"".into(),
        Kind::Channel => "1".into(),
    }
}

/// Every way each command can be called: (command id, arguments, expected operation).
fn invocations(driver: &Driver) -> Vec<(String, Map<String, Value>, Operation)> {
    let mut out = Vec::new();
    for command in &driver.commands {
        for (operation, template) in [
            (Operation::Set, &command.set),
            (Operation::Get, &command.get),
            (Operation::Action, &command.action),
        ] {
            let Some(template) = template else { continue };
            let args: Map<String, Value> = command
                .args
                .iter()
                .filter(|a| template.placeholders().contains(&a.name))
                .map(|a| (a.name.clone(), sample(&a.spec)))
                .collect();
            out.push((command.id.clone(), args, operation));
        }
    }
    out
}

async fn connect(manager: &SessionManager, instrument: Scripted, alias: &str) {
    manager
        .connect_transport(
            "test://scripted",
            Box::new(SimTransport::new(Box::new(instrument))),
            Some(alias),
        )
        .await
        .unwrap();
}

fn drivers() -> Vec<(Arc<Driver>, String)> {
    let registry = Registry::builtin().unwrap();
    registry
        .drivers()
        .iter()
        .flat_map(|d| {
            d.idn_examples
                .iter()
                .map(|example| (Arc::clone(d), example.clone()))
        })
        .collect()
}

#[tokio::test]
async fn every_driver_measures_every_quantity_it_declares() {
    let manager = manager();
    let mut checked = 0;
    for (n, (driver, example)) in drivers().into_iter().enumerate() {
        let channel = driver.channels.as_ref().map(|c| c.count);
        let queries: Vec<String> = driver
            .measures
            .iter()
            .map(|m| {
                driver
                    .measure_query(&m.quantity, channel.filter(|_| m.needs_channel()))
                    .unwrap()
                    .1
            })
            .collect();
        let mut instrument = Scripted::new(&example);
        for query in &queries {
            assert!(
                !query.contains('{'),
                "{}: unfilled placeholder in {query:?}",
                driver.id
            );
            instrument = instrument.reply(query, "+1.25000000E+00");
        }
        let log = instrument.log();
        let alias = format!("dut-{n}");
        connect(&manager, instrument, &alias).await;

        for measure in &driver.measures {
            let reading = manager
                .measure_channel(
                    &alias,
                    &measure.quantity,
                    channel.filter(|_| measure.needs_channel()),
                )
                .await
                .unwrap_or_else(|e| panic!("{}: {}: {e}", driver.id, measure.quantity));
            assert_eq!(reading.value, Some(1.25));
            assert_eq!(reading.unit, measure.unit);
            assert_eq!(reading.quantity, measure.quantity);
        }
        // The instrument saw exactly the declared queries, in order.
        assert_eq!(*log.lock().unwrap(), queries, "{}", driver.id);
        checked += driver.measures.len();
    }
    assert!(
        checked >= 30,
        "expected the library to declare measurements, found {checked}"
    );
}

// Virtual time: commands that pause while the instrument is busy do not slow the suite down.
#[tokio::test(start_paused = true)]
async fn every_command_can_be_invoked_in_every_form() {
    let manager = manager();
    let mut checked = 0;
    for (n, (driver, example)) in drivers().into_iter().enumerate() {
        let calls = invocations(&driver);
        let mut instrument = Scripted::new(&example);
        let mut expected = Vec::new();
        for (id, args, operation) in &calls {
            let plan = driver
                .plan(id, args)
                .unwrap_or_else(|e| panic!("{}: {id}: {e}", driver.id));
            assert_eq!(plan.operation, *operation, "{}: {id}", driver.id);
            assert!(
                !plan.message.contains(['{', '}']),
                "{}: {id}: unfilled placeholder in {:?}",
                driver.id,
                plan.message
            );
            instrument = match operation {
                Operation::Get => {
                    instrument.reply(&plan.message, &response(&driver.command(id).unwrap().returns))
                }
                _ => instrument.accept(&plan.message),
            };
            expected.push(plan.message);
        }
        let log = instrument.log();
        let alias = format!("dut-{n}");
        connect(&manager, instrument, &alias).await;

        for (id, args, operation) in &calls {
            let result = manager
                .invoke(&alias, id, args)
                .await
                .unwrap_or_else(|e| panic!("{}: {id} ({operation:?}): {e}", driver.id));
            assert_eq!(result.operation, *operation);
            // A get returns a parsed value of the declared type, not the raw text.
            assert_eq!(
                result.value.is_some(),
                *operation == Operation::Get,
                "{}: {id}",
                driver.id
            );
            if let Some(value) = &result.value {
                let spec = &driver.command(id).unwrap().returns;
                let typed = match spec.kind {
                    Kind::Quantity => value["value"] == json!(1.5),
                    Kind::Int => *value == json!(2),
                    Kind::Bool => *value == json!(true),
                    Kind::Enum => *value == json!(spec.keywords[0].name),
                    Kind::String => *value == json!("TEXT"),
                    Kind::Channel => *value == json!(1),
                };
                assert!(typed, "{}: {id}: unexpected value {value}", driver.id);
            }
        }
        assert_eq!(*log.lock().unwrap(), expected, "{}", driver.id);
        checked += calls.len();
    }
    assert!(
        checked >= 100,
        "expected the library to declare commands, found {checked} forms"
    );
}

#[tokio::test]
async fn every_capture_capability_runs_its_declared_sequence() {
    let manager = manager();
    let mut checked = 0;
    for (n, (driver, example)) in drivers().into_iter().enumerate() {
        let mut instrument = Scripted::new(&example);
        let mut expected = Vec::new();
        if driver.waveform.is_some() {
            let (capability, setup) = driver.waveform_setup(1).unwrap();
            for message in &setup {
                instrument = instrument.accept(message);
            }
            instrument = instrument
                .reply(
                    &capability.preamble,
                    "0,0,4,1,1.000000e-06,-2.000000e-06,0,4.000000e-02,0,127",
                )
                .reply_block(&capability.data, &[127, 152, 102, 127]);
            expected.extend(setup);
            expected.extend([capability.preamble.clone(), capability.data.clone()]);
        }
        if let Some(screenshot) = &driver.screenshot {
            instrument = instrument.reply_block(&screenshot.query, PNG_MAGIC);
            expected.push(screenshot.query.clone());
        }
        if expected.is_empty() {
            continue;
        }
        let log = instrument.log();
        let alias = format!("dut-{n}");
        connect(&manager, instrument, &alias).await;

        if driver.waveform.is_some() {
            let waveform = manager
                .capture(&alias, 1)
                .await
                .unwrap_or_else(|e| panic!("{}: {e}", driver.id));
            assert_eq!(waveform.samples.len(), 4);
            assert!((waveform.samples[1] - 1.0).abs() < 1e-9 && (waveform.samples[2] + 1.0).abs() < 1e-9);
            assert_eq!(waveform.x_increment, 1e-6);
        }
        if driver.screenshot.is_some() {
            assert_eq!(manager.screenshot(&alias).await.unwrap(), PNG_MAGIC);
        }
        assert_eq!(*log.lock().unwrap(), expected, "{}", driver.id);
        checked += 1;
    }
    assert!(checked >= 2);
}

#[tokio::test]
async fn simulators_implement_everything_their_drivers_declare() {
    // Each simulator and its descriptor are maintained separately; keep them in step.
    for model in hwmcp_sim::MODELS {
        let manager = manager();
        let info = manager
            .connect(&format!("sim://{model}"), Some("sim"))
            .await
            .unwrap();
        let driver = Registry::builtin()
            .unwrap()
            .drivers()
            .iter()
            .find(|d| d.id == info.driver)
            .unwrap()
            .clone();
        assert!(driver.id.starts_with("sim."), "{model} resolved to {}", driver.id);

        for (id, args, operation) in invocations(&driver) {
            manager
                .invoke("sim", &id, &args)
                .await
                .unwrap_or_else(|e| panic!("{model}: {id} ({operation:?}): {e}"));
        }
        // Reset, so the measurements below see the default setup again.
        manager.invoke("sim", "system.reset", &Map::new()).await.unwrap();
        for channel in 1..=info.channels.unwrap_or(1) {
            for measure in &driver.measures {
                let channel = measure.needs_channel().then_some(channel);
                manager
                    .measure_channel("sim", &measure.quantity, channel)
                    .await
                    .unwrap_or_else(|e| panic!("{model}: {}: {e}", measure.quantity));
            }
            if info.can_capture_waveform {
                assert!(!manager.capture("sim", channel).await.unwrap().samples.is_empty());
            }
        }
        if info.can_screenshot {
            assert!(manager.screenshot("sim").await.unwrap().starts_with(PNG_MAGIC));
        }
    }
}

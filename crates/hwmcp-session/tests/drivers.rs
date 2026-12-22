//! Conformance: every driver in the library is exercised end to end against a
//! scripted instrument built from its own descriptor. Adding a descriptor to
//! `drivers/` automatically puts it, and every command in it, under test here.

use std::sync::Arc;

use hwmcp_core::Identity;
use hwmcp_driver::value::{Kind, TypeSpec};
use hwmcp_driver::{Driver, Operation, Registry};
use hwmcp_session::{ActuatePolicy, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use serde_json::{json, Map, Value};

const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";

fn manager() -> SessionManager {
    // Everything allowed: this suite checks drivers, not policy.
    SessionManager::new(
        Registry::builtin().unwrap(),
        Policy::new(RawPolicy::All, ActuatePolicy::Allow),
    )
}

/// What an instrument would answer for a value of the given type.
fn response(spec: &TypeSpec) -> String {
    match spec.kind {
        Kind::Quantity => "1.500000e+00".into(),
        Kind::Int => "2".into(),
        Kind::Bool => "1".into(),
        Kind::Enum => spec.keywords[0].name.to_ascii_uppercase(),
        Kind::String => "\"TEXT\"".into(),
        Kind::Bytes => "0AFF".into(),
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
                .map(|a| (a.name.clone(), a.spec.sample()))
                .collect();
            out.push((command.id.clone(), args, operation));
        }
    }
    out
}

/// A scripted instrument that identifies as `example` the way `driver` asks:
/// with `*IDN?`, or with the driver's own identity queries.
fn scripted(driver: &Driver, example: &str) -> Scripted {
    let identity = Identity::parse_idn(example).unwrap();
    driver
        .identify_script(&identity)
        .into_iter()
        .fold(Scripted::new(example), |instrument, (query, answer)| {
            instrument.identity(&query, &answer)
        })
}

async fn connect(manager: &SessionManager, driver: &Driver, instrument: Scripted, alias: &str) {
    let info = manager
        .connect_transport_as(
            "test://scripted",
            Box::new(SimTransport::new(Box::new(instrument))),
            Some(alias),
            &driver.id,
        )
        .await
        .unwrap_or_else(|e| panic!("{}: {e}", driver.id));
    assert_eq!(info.driver, driver.id);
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
        let mut instrument = scripted(&driver, &example);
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
        connect(&manager, &driver, instrument, &alias).await;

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
        let mut instrument = scripted(&driver, &example);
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
        connect(&manager, &driver, instrument, &alias).await;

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
                    Kind::Bytes => *value == json!("0AFF"),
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
        let mut instrument = scripted(&driver, &example);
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
        connect(&manager, &driver, instrument, &alias).await;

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
        if *model == "bp5" {
            // Exercise the real status descriptor against a simulated binary endpoint.
            assert_eq!(driver.id, "buspirate.5");
        } else if *model == "dps150" {
            // The real descriptor, against a simulated supply.
            assert_eq!(driver.id, "fnirsi.dps150");
        } else if *model == "fnb58" {
            assert_eq!(driver.id, "fnirsi.fnb58");
        } else if *model == "logicmso" {
            assert_eq!(driver.id, "saleae.mso");
        } else if model.starts_with("logic") {
            assert_eq!(driver.id, "saleae.logic");
        } else if *model == "robotell" {
            assert_eq!(driver.id, "robotell.usb_can");
        } else if *model == "ch9143" {
            assert_eq!(driver.id, "wch.ch9143");
        } else if *model == "fx2logic" {
            assert_eq!(driver.id, "cypress.fx2_logic8");
        } else if *model == "ccdebugger" {
            assert_eq!(driver.id, "ti.cc_debugger");
        } else if *model == "rtlsdr" {
            assert_eq!(driver.id, "realtek.rtlsdr_r820t");
        } else if *model == "ft4232h" {
            assert_eq!(driver.id, "ftdi.ft4232h");
        } else if *model == "weact" {
            assert_eq!(driver.id, "weact.power_monitor_mini");
        } else {
            assert!(driver.id.starts_with("sim."), "{model} resolved to {}", driver.id);
        }

        for (id, mut args, operation) in invocations(&driver) {
            if *model == "bp5" && args.contains_key("address") {
                // The simulated bus has one device; the lowest address is empty.
                args.insert("address".into(), json!(hwmcp_sim::bpio::SENSOR));
            }
            if *model == "fx2logic" {
                // Its arguments are valid one by one, but not against each other.
                let mut put = |name: &str, value| {
                    if args.contains_key(name) {
                        args.insert(name.into(), value);
                    }
                };
                put("rate", json!(1_000_000));
                put("seconds", json!(0.02));
                put("before", json!(0));
                put("after", json!(0.01));
                put("wait", json!(0.1));
                put("min", json!(0));
                put("max", json!(0.001));
                put("clock", json!(4));
                put("scl", json!(3));
                put("mosi", json!(5));
                put("miso", json!(6));
                put("enable", json!(7));
                put("baud", json!(115_200));
            }
            if model.starts_with("logic") {
                // Its samples are valid one by one, but not against each other.
                let mut put = |name: &str, value| {
                    if args.contains_key(name) {
                        args.insert(name.into(), value);
                    }
                };
                put("channels", json!("0-3"));
                put("rate", json!(1_000_000));
                put("seconds", json!(0.01));
                put("clock", json!(2));
                put("scl", json!(1));
                put("mosi", json!(1));
                put("volts", json!(1.8));
                put("min", json!(0));
                put("stop", json!(1));
                if id == "threshold" && *model == "logic8" {
                    continue;
                }
            }
            if *model == "ft4232h" && args.contains_key("address") {
                args.insert("address".into(), json!(hwmcp_sim::ft4232h::MEMORY));
            }
            if *model == "weact" && args.contains_key("voltage") {
                // The simulated source offers 5 V and up as its steps.
                args.insert("voltage".into(), json!("5V"));
            }
            manager
                .invoke("sim", &id, &args)
                .await
                .unwrap_or_else(|e| panic!("{model}: {id} ({operation:?}): {e}"));
        }
        // Reset, so the measurements below see the default setup again.
        if driver.command("system.reset").is_ok() {
            manager.invoke("sim", "system.reset", &Map::new()).await.unwrap();
        }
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
        if let Some(sweep) = &driver.sweep {
            let result = manager
                .sweep("sim", sweep.min_frequency, sweep.max_frequency, None)
                .await
                .unwrap_or_else(|e| panic!("{model}: sweep: {e}"));
            assert_eq!(result.frequencies.len(), sweep.default_points as usize);
            assert_eq!(result.parameters.len(), sweep.parameters.len());
        }
        assert_eq!(info.can_scan_spectrum, driver.spectrum.is_some(), "{model}");
        if let Some(spectrum) = &driver.spectrum {
            let result = manager
                .spectrum("sim", spectrum.min_frequency, spectrum.max_frequency, None)
                .await
                .unwrap_or_else(|e| panic!("{model}: spectrum: {e}"));
            let bins = ((spectrum.max_frequency - spectrum.min_frequency) / spectrum.resolution) as usize + 1;
            assert_eq!(result.frequencies.len(), bins, "{model}");
            assert_eq!(result.traces.len(), spectrum.traces.len());
        }
    }
}

#[tokio::test]
async fn every_spectrum_capability_sends_its_declared_query_and_decodes_the_answer() {
    let manager = manager();
    let mut checked = 0;
    for (n, (driver, example)) in drivers().into_iter().enumerate() {
        let Some(spectrum) = &driver.spectrum else {
            continue;
        };
        let (start, stop) = (spectrum.min_frequency, spectrum.max_frequency);
        let query = spectrum.query(start, stop, Some(spectrum.max_passes)).unwrap();
        assert!(!query.contains(['{', '}']), "{}: {query:?}", driver.id);
        // Two bins, each a frequency and one level per trace.
        let levels = " -60.5".repeat(spectrum.traces.len());
        let answer = format!("{start}{levels}\n{stop}{levels}");
        let instrument = scripted(&driver, &example).reply(&query, &answer);
        let log = instrument.log();
        let alias = format!("rx-{n}");
        connect(&manager, &driver, instrument, &alias).await;

        let result = manager
            .spectrum(&alias, start, stop, Some(spectrum.max_passes))
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", driver.id));
        assert_eq!(result.frequencies, [start, stop]);
        let names: Vec<&str> = result.traces.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, spectrum.traces);
        assert!(result.traces.iter().all(|t| t.dbm == [-60.5; 2]));
        assert_eq!(*log.lock().unwrap(), [query], "{}", driver.id);

        // Outside the declared range or pass count: refused before anything is sent.
        for (a, b, passes) in [
            (start - 1e6, stop, None),
            (start, stop + 1e6, None),
            (stop, start, None),
            (start, stop, Some(spectrum.max_passes + 1)),
            (start, stop, Some(0)),
        ] {
            let refused = manager.spectrum(&alias, a, b, passes).await.unwrap_err();
            assert!(refused.to_string().contains("spectrum scan"), "{refused}");
        }
        assert_eq!(log.lock().unwrap().len(), 1, "{}", driver.id);
        checked += 1;
    }
    assert!(
        checked >= 2,
        "expected spectrum capabilities in the library, found {checked}"
    );
}

#[tokio::test]
async fn every_sweep_capability_sends_its_declared_query_and_decodes_the_answer() {
    let manager = manager();
    let mut checked = 0;
    for (n, (driver, example)) in drivers().into_iter().enumerate() {
        let Some(sweep) = &driver.sweep else { continue };
        let (start, stop) = (sweep.min_frequency, sweep.max_frequency);
        let query = sweep.query(start, stop, Some(sweep.min_points)).unwrap();
        assert!(!query.contains(['{', '}']), "{}: {query:?}", driver.id);
        // Two points, each a frequency and one complex value per parameter.
        let pairs = " 0.5 -0.25".repeat(sweep.parameters.len());
        let answer = format!("{start}{pairs}\n{stop}{pairs}");
        let instrument = scripted(&driver, &example).reply(&query, &answer);
        let log = instrument.log();
        let alias = format!("dut-{n}");
        connect(&manager, &driver, instrument, &alias).await;

        let result = manager
            .sweep(&alias, start, stop, Some(sweep.min_points))
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", driver.id));
        assert_eq!(result.frequencies, [start, stop]);
        let names: Vec<&str> = result.parameters.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, sweep.parameters);
        assert!(result.parameters.iter().all(|p| p.points == [[0.5, -0.25]; 2]));
        assert_eq!(*log.lock().unwrap(), [query], "{}", driver.id);
        checked += 1;
    }
    assert!(
        checked >= 2,
        "expected sweep capabilities in the library, found {checked}"
    );
}

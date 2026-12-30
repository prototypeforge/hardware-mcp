//! Sequences: one table from many steps, and nothing sent that was not checked first.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::Error;
use hwmcp_driver::{Driver, Registry};
use hwmcp_session::sequence::{Sequence, Step, MAX_STEPS};
use hwmcp_session::{ActuatePolicy, Answer, Confirmer, DeviceInfo, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Instrument, SimTransport};
use serde_json::{json, Value};

const DRIVER: &str = r#"
    [driver]
    id = "test.psu"
    name = "Test supply"
    class = ["power_supply"]
    protocol = "scpi"
    status = "untested"
    idn_examples = ["ACME,PSU1,SN001,1"]
    [[match]]
    idn = { manufacturer = "ACME", model = "PSU1" }
    [[capability.measure]]
    quantity = "voltage_dc"
    unit = "V"
    query = "MEAS?"
    doc = "Output voltage."
    [[command]]
    id = "output.voltage"
    doc = "Output voltage setpoint."
    safety = "actuate"
    args = [{ name = "value", type = "quantity", unit = "V", min = 0, max = 30 }]
    set = "VOLT {value}"
    get = "VOLT?"
    [[command]]
    id = "output.enabled"
    doc = "Output on or off."
    safety = "actuate"
    args = [{ name = "state", type = "bool" }]
    set = "OUTP {state}"
    get = "OUTP?"
    [[command]]
    id = "display.brightness"
    safety = "configure"
    doc = "Display brightness."
    args = [{ name = "value", type = "int", min = 0, max = 10 }]
    set = "DISP:BRIG {value}"
    get = "DISP:BRIG?"
"#;

type Log = Arc<Mutex<Vec<String>>>;

/// A supply that measures what it is set to, overloads at 9 V and refuses 7 V.
struct Supply {
    volts: f64,
    error: bool,
    log: Log,
}

impl Instrument for Supply {
    fn handle(&mut self, message: &str) -> Option<Vec<u8>> {
        let text = match message {
            "*IDN?" => "ACME,PSU1,SN001,1".to_string(),
            "*OPC?" => "1".into(),
            "SYST:ERR?" | "SYSTem:ERRor?" | "SYST:ERR:NEXT?" => {
                if std::mem::take(&mut self.error) {
                    "-222,\"Data out of range\"".into()
                } else {
                    "0,\"No error\"".into()
                }
            }
            "MEAS?" if self.volts == 9.0 => "9.9E37".into(),
            "MEAS?" | "VOLT?" => self.volts.to_string(),
            "DISP:BRIG?" => "3".into(),
            other => {
                self.log.lock().unwrap().push(other.to_string());
                match other.strip_prefix("VOLT ").map(|v| v.parse::<f64>().unwrap()) {
                    Some(7.0) => self.error = true,
                    Some(volts) => self.volts = volts,
                    None => {}
                }
                return None;
            }
        };
        Some(text.into_bytes())
    }
}

async fn supply(policy: Policy, aliases: &[&str]) -> (SessionManager, Log) {
    let log = Log::default();
    let mut registry = Registry::builtin().unwrap();
    registry.add(Driver::from_toml(DRIVER, "test").unwrap()).unwrap();
    let m = SessionManager::new(registry, policy);
    for (i, alias) in aliases.iter().enumerate() {
        let supply = Supply {
            volts: 0.0,
            error: false,
            log: Arc::clone(&log),
        };
        m.connect_transport(
            &format!("tcp://192.0.2.{}", i + 1),
            Box::new(SimTransport::new(Box::new(supply))),
            Some(alias),
        )
        .await
        .unwrap();
    }
    log.lock().unwrap().clear();
    (m, log)
}

fn allow() -> Policy {
    Policy::new(RawPolicy::Deny, ActuatePolicy::Allow)
}

fn set(command: &str, args: Value) -> Step {
    on("psu", command, args)
}

fn on(device: &str, command: &str, args: Value) -> Step {
    Step::Command {
        device: device.into(),
        command: command.into(),
        args: args.as_object().unwrap().clone(),
    }
}

fn volts() -> Step {
    Step::Measure {
        device: "psu".into(),
        quantity: "voltage_dc".into(),
        channel: None,
    }
}

fn sweep(values: &[f64]) -> Sequence {
    Sequence {
        first: vec![set("output.enabled", json!({ "state": true }))],
        steps: vec![
            set("output.voltage", json!({ "value": "$v" })),
            volts(),
            set("output.voltage", json!({})),
        ],
        finally: vec![set("output.enabled", json!({ "state": false }))],
        vary: Some(("v".into(), values.iter().map(|v| json!(v)).collect())),
        ..Sequence::default()
    }
}

const NEVER: &(dyn Fn() -> bool + Sync) = &|| false;

#[tokio::test]
async fn a_loop_becomes_one_table() {
    let (m, log) = supply(allow(), &["psu"]).await;
    let table = m.sequence(&sweep(&[1.0, 2.5, 9.0]), None, NEVER).await.unwrap();
    assert_eq!(table.columns, ["v", "voltage_dc (V)", "output.voltage (V)"]);
    assert_eq!(
        table.rows,
        [
            vec![json!(1.0), json!(1.0), json!(1.0)],
            vec![json!(2.5), json!(2.5), json!(2.5)],
            vec![json!(9.0), json!("overload"), json!(9.0)],
        ]
    );
    assert_eq!(table.stopped, None);
    assert_eq!(
        *log.lock().unwrap(),
        ["OUTP ON", "VOLT 1", "VOLT 2.5", "VOLT 9", "OUTP OFF"]
    );
}

#[tokio::test]
async fn without_values_it_logs_over_time() {
    let (m, _) = supply(allow(), &["psu"]).await;
    let s = Sequence {
        steps: vec![volts(), volts()],
        repeat: 3,
        every: Some(Duration::from_millis(40)),
        ..Sequence::default()
    };
    let table = m.sequence(&s, None, NEVER).await.unwrap();
    assert_eq!(table.columns, ["time (s)", "voltage_dc (V)", "voltage_dc #2 (V)"]);
    let times: Vec<f64> = table.rows.iter().map(|r| r[0].as_f64().unwrap()).collect();
    assert_eq!(times.len(), 3);
    assert!(times[1] >= 0.039 && times[2] >= 0.079, "{times:?}");
}

#[tokio::test]
async fn nothing_is_sent_when_any_step_cannot_run() {
    // The last value is out of range for the driver, or beyond the operator's limit.
    let limited: Policy =
        toml::from_str("actuate = \"allow\"\n[limits]\n\"output.voltage\" = { max = \"5.5V\" }").unwrap();
    for (policy, last, why) in [(allow(), 31.0, "v = 31"), (limited, 6.0, "limit")] {
        let (m, log) = supply(policy, &["psu"]).await;
        let e = m
            .sequence(&sweep(&[1.0, 2.0, last]), None, NEVER)
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains(why) && e.contains("nothing was sent"), "{e}");
        assert!(log.lock().unwrap().is_empty());
    }
    // Commands that switch hardware are off by default, in `finally` too.
    let (m, log) = supply(Policy::default(), &["psu"]).await;
    let mut s = Sequence {
        steps: vec![volts()],
        finally: vec![set("output.enabled", json!({ "state": false }))],
        ..Sequence::default()
    };
    assert!(matches!(
        m.sequence(&s, None, NEVER).await,
        Err(Error::PolicyDenied(_))
    ));
    s.finally = vec![volts()];
    assert!(m
        .sequence(&s, None, NEVER)
        .await
        .unwrap_err()
        .to_string()
        .contains("only `steps` can read"));
    s.finally.clear();
    s.repeat = MAX_STEPS + 1;
    assert!(m.sequence(&s, None, NEVER).await.is_err());
    s.repeat = 2;
    s.steps.push(Step::Wait(Duration::from_secs(200)));
    assert!(m
        .sequence(&s, None, NEVER)
        .await
        .unwrap_err()
        .to_string()
        .contains("split it up"));
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failure_keeps_the_rows_and_still_runs_finally() {
    let (m, log) = supply(allow(), &["psu"]).await;
    let table = m.sequence(&sweep(&[1.0, 7.0, 2.0]), None, NEVER).await.unwrap();
    assert_eq!(table.rows.len(), 1);
    let why = table.stopped.unwrap();
    assert!(
        why.contains("pass 2, step 1") && why.contains("out of range"),
        "{why}"
    );
    assert_eq!(*log.lock().unwrap(), ["OUTP ON", "VOLT 1", "VOLT 7", "OUTP OFF"]);
}

#[tokio::test]
async fn cancelling_ends_a_wait_and_still_runs_finally() {
    let (m, log) = supply(allow(), &["psu"]).await;
    let mut s = sweep(&[1.0, 2.0]);
    s.steps.insert(1, Step::Wait(Duration::from_secs(60)));
    let asked = AtomicUsize::new(0);
    let table = m
        .sequence(&s, None, &|| asked.fetch_add(1, Ordering::Relaxed) > 5)
        .await
        .unwrap();
    assert_eq!(table.stopped.as_deref(), Some("cancelled"));
    assert!(table.seconds < 10.0);
    assert_eq!(*log.lock().unwrap(), ["OUTP ON", "VOLT 1", "OUTP OFF"]);
}

struct Fixed(Answer, Mutex<Vec<String>>);

#[async_trait]
impl Confirmer for Fixed {
    async fn confirm(&self, device: &DeviceInfo, question: &str) -> Answer {
        self.1
            .lock()
            .unwrap()
            .push(format!("{}: {question}", device.alias));
        self.0
    }
}

#[tokio::test]
async fn the_user_approves_all_of_it_once_or_none() {
    let confirm = || Policy::new(RawPolicy::Deny, ActuatePolicy::Confirm);
    let (m, log) = supply(confirm(), &["psu"]).await;
    let no = Fixed(Answer::Declined, Mutex::default());
    assert!(m.sequence(&sweep(&[1.0, 2.0]), Some(&no), NEVER).await.is_err());
    assert!(m.sequence(&sweep(&[1.0, 2.0]), None, NEVER).await.is_err());
    assert!(log.lock().unwrap().is_empty());

    let yes = Fixed(Answer::Approved, Mutex::default());
    m.sequence(&sweep(&[1.0, 2.0]), Some(&yes), NEVER).await.unwrap();
    let asked = yes.1.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].contains("OUTP ON; VOLT 1; VOLT 2; OUTP OFF"),
        "{asked:?}"
    );

    // A list nobody would read is not put to the user.
    let many: Vec<f64> = (0..40).map(|i| f64::from(i) / 10.0).collect();
    let e = m.sequence(&sweep(&many), Some(&yes), NEVER).await.unwrap_err();
    assert!(matches!(e, Error::PolicyDenied(_)));
    assert_eq!(yes.1.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn columns_name_the_device_when_there_are_several() {
    let (m, _) = supply(allow(), &["psu", "other"]).await;
    let s = Sequence {
        steps: vec![volts(), on("other", "display.brightness", json!({}))],
        ..Sequence::default()
    };
    let table = m.sequence(&s, None, NEVER).await.unwrap();
    assert_eq!(
        table.columns,
        ["time (s)", "psu voltage_dc (V)", "other display.brightness"]
    );
    assert_eq!(table.rows[0][2], json!(3));
}

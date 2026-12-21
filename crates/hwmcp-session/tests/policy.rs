//! The operator's policy: per-device rules, argument limits and confirmations.
//! Every refusal must happen before anything reaches the instrument.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hwmcp_core::Error;
use hwmcp_driver::{Driver, Registry};
use hwmcp_session::{ActuatePolicy, Answer, Confirmer, DeviceInfo, Policy, RawPolicy, SessionManager};
use hwmcp_sim::{Scripted, SimTransport};
use serde::Deserialize;
use serde_json::{json, Map, Value};

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

fn registry() -> Registry {
    let source = r#"
        [driver]
        id = "test.psu"
        name = "Test supply"
        class = ["power_supply"]
        protocol = "scpi"
        status = "untested"
        idn_examples = ["ACME,PSU1,SN001,1"]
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
        id = "output.ramp"
        doc = "Ramp to a voltage over a time."
        safety = "actuate"
        args = [
            { name = "target", type = "quantity", unit = "V", min = 0, max = 30 },
            { name = "time", type = "quantity", unit = "s", min = 0, max = 60 },
        ]
        action = "RAMP {target},{time}"
        [[command]]
        id = "display.brightness"
        safety = "configure"
        doc = "Display brightness."
        args = [{ name = "value", type = "int", min = 0, max = 10 }]
        set = "DISP:BRIG {value}"
        get = "DISP:BRIG?"
        [[command]]
        id = "display.text"
        safety = "configure"
        doc = "Text on the display."
        args = [{ name = "text", type = "string" }]
        set = "DISP:TEXT {text}"
        get = "DISP:TEXT?"
    "#;
    let mut registry = Registry::builtin().unwrap();
    registry.add(Driver::from_toml(source, "test").unwrap()).unwrap();
    registry
}

fn policy(toml_text: &str) -> Policy {
    #[derive(Deserialize)]
    struct File {
        policy: Policy,
    }
    let policy = toml::from_str::<File>(toml_text).unwrap().policy;
    policy.validate().unwrap();
    policy
}

type Log = Arc<Mutex<Vec<String>>>;

async fn connect(policy: Policy, serial: &str, address: &str) -> (SessionManager, Log) {
    let instrument = Scripted::new(&format!("ACME,PSU1,{serial},1"))
        .accept("VOLT 5")
        .accept("VOLT 12")
        .accept("RAMP 5,2")
        .accept("DISP:BRIG 3")
        .accept("*RST")
        .reply("VOLT?", "5.000");
    let log = instrument.log();
    let m = SessionManager::new(registry(), policy);
    m.connect_transport(
        address,
        Box::new(SimTransport::new(Box::new(instrument))),
        Some("psu"),
    )
    .await
    .unwrap();
    (m, log)
}

/// Answers every question the same way and remembers what was asked.
struct Fixed(Answer, Mutex<Vec<String>>, AtomicUsize);

impl Fixed {
    fn new(answer: Answer) -> Self {
        Self(answer, Mutex::default(), AtomicUsize::new(0))
    }
}

#[async_trait]
impl Confirmer for Fixed {
    async fn confirm(&self, device: &DeviceInfo, question: &str) -> Answer {
        self.2.fetch_add(1, Ordering::Relaxed);
        self.1
            .lock()
            .unwrap()
            .push(format!("{}: {question}", device.alias));
        self.0
    }
}

#[test]
fn policy_files_parse_and_bad_ones_are_rejected() {
    let p = policy(
        r#"
        [policy]
        raw = "queries"
        actuate = "confirm"
        [policy.limits]
        "output.voltage" = { max = "5.5V" }
        [[policy.device]]
        serial = "SN001"
        actuate = "allow"
        limits = { "output.voltage" = { min = 1, max = 12 } }
        "#,
    );
    assert_eq!(p.raw, RawPolicy::Queries);
    assert_eq!(p.actuate, ActuatePolicy::Confirm);
    assert_eq!(p.devices.len(), 1);

    #[derive(Deserialize, Debug)]
    struct File {
        policy: Policy,
    }
    for bad in [
        "[policy]\nraw = \"sometimes\"",
        "[policy]\nactuate = true",
        "[policy]\nunknown = 1",
        "[[policy.device]]\nalias = \"psu\"\nactuate = \"allow\"",
        "[policy.limits]\n\"output.voltage\" = { maximum = 5 }",
    ] {
        assert!(toml::from_str::<File>(bad).is_err(), "{bad:?} should not parse");
    }
    // Parses, but can never be meant.
    for invalid in [
        "[[policy.device]]\nactuate = \"allow\"",
        "[policy.limits]\n\"output.voltage\" = { arg = \"value\" }",
    ] {
        let parsed = toml::from_str::<File>(invalid).unwrap().policy;
        assert!(parsed.validate().is_err(), "{invalid:?} should not validate");
    }
}

#[tokio::test]
async fn device_rules_select_by_serial_address_and_model_not_alias() {
    let text = r#"
        [policy]
        [[policy.device]]
        serial = "sn001"
        address = "tcp://bench-psu"
        actuate = "allow"
        raw = "all"
    "#;
    // Both selectors match (address in canonical form, serial ignoring case).
    let (m, log) = connect(policy(text), "SN001", "tcp://bench-psu:5025").await;
    let info = &m.devices().await[0];
    assert_eq!(info.policy.actuate, ActuatePolicy::Allow);
    assert_eq!(info.policy.raw, RawPolicy::All);
    m.invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap();
    assert_eq!(*log.lock().unwrap(), ["VOLT 5"]);

    // Another unit of the same model, given the same alias, gets the defaults.
    for (serial, address) in [
        ("SN002", "tcp://bench-psu:5025"),
        ("SN001", "tcp://elsewhere:5025"),
    ] {
        let (m, log) = connect(policy(text), serial, address).await;
        assert_eq!(m.devices().await[0].policy.actuate, ActuatePolicy::Deny);
        let denied = m
            .invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
            .await
            .unwrap_err();
        assert!(matches!(denied, Error::PolicyDenied(_)), "{denied}");
        assert!(matches!(m.raw("psu", "*RST").await, Err(Error::PolicyDenied(_))));
        assert!(log.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_device_rule_can_also_tighten_the_defaults() {
    let text = r#"
        [policy]
        actuate = "allow"
        raw = "all"
        [[policy.device]]
        model = "PSU1"
        actuate = "deny"
        raw = "deny"
    "#;
    let (m, log) = connect(policy(text), "SN001", "test://psu").await;
    let denied = m
        .invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap_err();
    assert!(
        denied.to_string().contains("model \"PSU1\""),
        "names the rule: {denied}"
    );
    assert!(m.raw("psu", "VOLT?").await.is_err());
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn operator_limits_are_tighter_than_the_driver_and_checked_before_sending() {
    let text = r#"
        [policy]
        actuate = "allow"
        [policy.limits]
        "output.voltage" = { max = "5.5V" }
        "output.ramp" = { arg = "target", max = 5 }
        "display.brightness" = { min = 2, max = 8 }
        "trigger.level" = { max = 1 }
    "#;
    let (m, log) = connect(policy(text), "SN001", "test://psu").await;
    assert_eq!(
        m.devices().await[0].policy.limits,
        3,
        "limits on commands this driver lacks are dropped"
    );

    for (command, bad) in [
        ("output.voltage", json!({ "value": 12 })),
        ("output.voltage", json!({ "value": "5501mV" })),
        ("output.ramp", json!({ "target": 6, "time": 2 })),
        ("display.brightness", json!({ "value": 1 })),
        ("display.brightness", json!({ "value": 9 })),
    ] {
        let denied = m.invoke("psu", command, &args(bad.clone())).await.unwrap_err();
        assert!(
            matches!(denied, Error::PolicyDenied(_)),
            "{command} {bad}: {denied}"
        );
        assert!(denied.to_string().contains("operator's limit"), "{denied}");
    }
    assert!(log.lock().unwrap().is_empty(), "nothing over a limit is sent");

    m.invoke("psu", "output.voltage", &args(json!({ "value": 5 })))
        .await
        .unwrap();
    m.invoke("psu", "output.ramp", &args(json!({ "target": 5, "time": 2 })))
        .await
        .unwrap();
    m.invoke("psu", "display.brightness", &args(json!({ "value": 3 })))
        .await
        .unwrap();
    // Reading a setting back is never limited.
    m.invoke("psu", "output.voltage", &Map::new()).await.unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        ["VOLT 5", "RAMP 5,2", "DISP:BRIG 3", "VOLT?"]
    );
}

#[tokio::test]
async fn a_device_limit_replaces_the_global_one() {
    let text = r#"
        [policy]
        actuate = "allow"
        [policy.limits]
        "output.voltage" = { max = 5.5 }
        [[policy.device]]
        serial = "SN001"
        limits = { "output.voltage" = { max = 12 } }
    "#;
    let (m, log) = connect(policy(text), "SN001", "test://psu").await;
    m.invoke("psu", "output.voltage", &args(json!({ "value": 12 })))
        .await
        .unwrap();
    assert!(m
        .invoke("psu", "output.voltage", &args(json!({ "value": 12.5 })))
        .await
        .is_err());
    assert_eq!(*log.lock().unwrap(), ["VOLT 12"]);
}

#[tokio::test]
async fn a_device_limit_that_cannot_be_enforced_refuses_the_connection() {
    for limits in [
        r#"{ "output.volts" = { max = 5 } }"#,
        r#"{ "output.ramp" = { max = 5 } }"#,
        r#"{ "output.ramp" = { arg = "speed", max = 5 } }"#,
        r#"{ "display.text" = { max = 5 } }"#,
        r#"{ "output.voltage" = { max = "5A" } }"#,
        r#"{ "output.voltage" = { min = 6, max = 5 } }"#,
    ] {
        let text = format!("[policy]\n[[policy.device]]\nserial = \"SN001\"\nlimits = {limits}");
        let m = SessionManager::new(registry(), policy(&text));
        let instrument = Scripted::new("ACME,PSU1,SN001,1");
        let refused = m
            .connect_transport(
                "test://psu",
                Box::new(SimTransport::new(Box::new(instrument))),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("cannot be enforced"),
            "{limits}: {refused}"
        );
        assert!(m.devices().await.is_empty());
    }
}

#[tokio::test]
async fn confirmation_gates_actuating_commands() {
    let confirm = || Policy::new(RawPolicy::Deny, ActuatePolicy::Confirm);
    let five_volts = args(json!({ "value": 5 }));

    // Approved: asked once, with the exact message that will be sent.
    let (m, log) = connect(confirm(), "SN001", "test://psu").await;
    let yes = Fixed::new(Answer::Approved);
    m.invoke_with("psu", "output.voltage", &five_volts, Some(&yes))
        .await
        .unwrap();
    assert_eq!(*log.lock().unwrap(), ["VOLT 5"]);
    let asked = yes.1.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert!(
        asked[0].starts_with("psu: ") && asked[0].contains("VOLT 5"),
        "{asked:?}"
    );

    // Reads and harmless settings never ask.
    m.invoke_with("psu", "output.voltage", &Map::new(), Some(&yes))
        .await
        .unwrap();
    m.invoke_with(
        "psu",
        "display.brightness",
        &args(json!({ "value": 3 })),
        Some(&yes),
    )
    .await
    .unwrap();
    assert_eq!(yes.2.load(Ordering::Relaxed), 1);

    // Declined, unable to ask, and no confirmer at all: nothing is sent.
    for confirmer in [
        Some(Fixed::new(Answer::Declined)),
        Some(Fixed::new(Answer::Unavailable)),
        None,
    ] {
        let (m, log) = connect(confirm(), "SN001", "test://psu").await;
        let confirmer_ref = confirmer.as_ref().map(|c| c as &dyn Confirmer);
        let denied = m
            .invoke_with("psu", "output.voltage", &five_volts, confirmer_ref)
            .await
            .unwrap_err();
        assert!(matches!(denied, Error::PolicyDenied(_)), "{denied}");
        assert!(log.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn invalid_or_over_limit_requests_never_reach_the_user() {
    let text = r#"
        [policy]
        actuate = "confirm"
        [policy.limits]
        "output.voltage" = { max = 5.5 }
    "#;
    let (m, log) = connect(policy(text), "SN001", "test://psu").await;
    let yes = Fixed::new(Answer::Approved);
    for bad in [
        json!({ "value": 12 }),
        json!({ "value": 99 }),
        json!({ "value": "high" }),
    ] {
        assert!(m
            .invoke_with("psu", "output.voltage", &args(bad), Some(&yes))
            .await
            .is_err());
    }
    assert_eq!(
        yes.2.load(Ordering::Relaxed),
        0,
        "the user is not asked to approve a refused request"
    );
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn raw_confirm_lets_queries_through_and_asks_for_writes() {
    let (m, log) = connect(
        Policy::new(RawPolicy::Confirm, ActuatePolicy::Deny),
        "SN001",
        "test://psu",
    )
    .await;
    let no = Fixed::new(Answer::Declined);
    assert_eq!(
        m.raw_with("psu", "VOLT?", Some(&no)).await.unwrap().as_deref(),
        Some("5.000")
    );
    assert_eq!(no.2.load(Ordering::Relaxed), 0);
    assert!(m.raw_with("psu", "*RST", Some(&no)).await.is_err());
    // A query with a command chained on is a write.
    assert!(m.raw_with("psu", "VOLT?;*RST", Some(&no)).await.is_err());
    assert_eq!(no.2.load(Ordering::Relaxed), 2);
    assert_eq!(*log.lock().unwrap(), ["VOLT?"]);

    let yes = Fixed::new(Answer::Approved);
    m.raw_with("psu", "*RST", Some(&yes)).await.unwrap();
    assert!(yes.1.lock().unwrap()[0].contains("*RST"));
    assert_eq!(*log.lock().unwrap(), ["VOLT?", "*RST"]);
}

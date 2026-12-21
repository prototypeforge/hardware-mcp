//! Ways around the safety policy that a review found, each pinned shut.
//! Every test here failed before its fix.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use hwmcp_core::Error;
use hwmcp_driver::Registry;
use hwmcp_session::{ActuatePolicy, Answer, Confirmer, DeviceInfo, Policy, RawPolicy, SessionManager};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

/// The fake instruments in these tests listen on this computer.
fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

type Log = Arc<Mutex<Vec<String>>>;

fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

/// A SCPI instrument on a local TCP port that logs every line it receives.
/// `*IDN?` is answered after `idn_delay`, so a connect can be made to take a while.
async fn instrument(idn: &'static str, idn_delay: Duration) -> (u16, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Log::default();
    let received = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let log = Arc::clone(&received);
            tokio::spawn(async move {
                let (read, mut write) = socket.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log.lock().unwrap().push(line.clone());
                    let reply = match line.as_str() {
                        "*IDN?" => {
                            tokio::time::sleep(idn_delay).await;
                            Some(format!("{idn}\n"))
                        }
                        "SYSTem:ERRor?" => Some("+0,\"No error\"\n".to_string()),
                        query if query.split(' ').next().unwrap_or("").ends_with('?') => Some("1\n".into()),
                        _ => None,
                    };
                    if let Some(reply) = reply {
                        let _ = write.write_all(reply.as_bytes()).await;
                    }
                }
            });
        }
    });
    (port, log)
}

fn manager(policy: Policy) -> SessionManager {
    SessionManager::new(Registry::builtin().unwrap(), lab(policy)).with_timeout(Duration::from_secs(2))
}

fn policy(text: &str) -> Policy {
    let policy: Policy = toml::from_str(text).unwrap();
    policy.validate().unwrap();
    policy
}

fn denied(result: Result<impl std::fmt::Debug, Error>) -> String {
    match result {
        Err(Error::PolicyDenied(why)) => why,
        other => panic!("expected a policy refusal, got {other:?}"),
    }
}

/// The shell adapter strips a `?` from the command word, so on such a device the
/// client decides what looks like a query. "queries" must not go by that.
#[tokio::test]
async fn a_question_mark_does_not_turn_a_shell_write_into_a_read() {
    let m = manager(Policy::new(RawPolicy::Queries, ActuatePolicy::Deny));
    m.connect("sim://vna", Some("vna")).await.unwrap();
    denied(m.raw("vna", "sweep start 123456789").await);
    let why = denied(m.raw("vna", "sweep? start 123456789").await);
    assert!(why.contains("does not make a command a read"), "{why}");
    for smuggled in ["reset? dfu", "clearconfig? 1234", "saveconfig?", "sweep?"] {
        denied(m.raw("vna", smuggled).await);
    }

    // Under "confirm" the same line is put to the user instead of being let through.
    let m = manager(Policy::new(RawPolicy::Confirm, ActuatePolicy::Deny));
    m.connect("sim://vna", Some("vna")).await.unwrap();
    let why = denied(m.raw("vna", "sweep? start 123456789").await);
    assert!(why.contains("confirm"), "{why}");
}

/// Self-test and calibration are spelled as queries and are not reads.
#[tokio::test]
async fn scpi_queries_that_act_are_not_let_through_as_reads() {
    let (port, log) = instrument("ACME,X1,SN1,1.0", Duration::ZERO).await;
    let m = manager(Policy::new(RawPolicy::Queries, ActuatePolicy::Deny));
    m.connect(&format!("tcp://127.0.0.1:{port}"), Some("x"))
        .await
        .unwrap();
    for acting in [
        "*TST?",
        "*CAL?",
        "CALibration:ALL?",
        ":CAL:SEC:STAT?",
        "DIAG:RELAY? 3",
        "*tst?",
    ] {
        let why = denied(m.raw("x", acting).await);
        assert!(
            why.contains("self-test, calibration or diagnostic"),
            "{acting}: {why}"
        );
    }
    assert_eq!(m.raw("x", "MEAS:VOLT?").await.unwrap().as_deref(), Some("1"));
    let sent = log.lock().unwrap().join("|");
    assert!(
        !sent.to_uppercase().contains("TST") && !sent.to_uppercase().contains("CAL"),
        "{sent}"
    );
}

/// What protects the load, and what a generator puts out, is not "configuration".
#[tokio::test]
async fn protection_and_generator_levels_need_the_operators_permission() {
    let (psu, psu_log) = instrument("RIGOL TECHNOLOGIES,DP832,SN1,1.0", Duration::ZERO).await;
    let (generator, generator_log) = instrument("Rigol Technologies,DG1022Z,SN2,1.0", Duration::ZERO).await;
    let m = manager(Policy::default());
    assert_eq!(
        m.connect(&format!("tcp://127.0.0.1:{psu}"), Some("psu"))
            .await
            .unwrap()
            .driver,
        "rigol.dp800"
    );
    assert_eq!(
        m.connect(&format!("tcp://127.0.0.1:{generator}"), Some("gen"))
            .await
            .unwrap()
            .driver,
        "rigol.dg1000z"
    );
    for (device, command, arguments) in [
        (
            "psu",
            "protection.over_voltage_enabled",
            json!({"channel": 1, "state": false}),
        ),
        (
            "psu",
            "protection.over_voltage",
            json!({"channel": 1, "value": 33}),
        ),
        (
            "psu",
            "protection.over_current_enabled",
            json!({"channel": 1, "state": false}),
        ),
        ("psu", "system.reset", json!({})),
        ("gen", "source.amplitude", json!({"channel": 1, "value": 20})),
        ("gen", "source.offset", json!({"channel": 1, "value": 10})),
    ] {
        let why = denied(m.invoke(device, command, &args(arguments)).await);
        assert!(
            why.contains("can energize or switch hardware"),
            "{command}: {why}"
        );
    }
    for log in [psu_log, generator_log] {
        let sent = log.lock().unwrap().clone();
        assert_eq!(sent, ["*IDN?"], "only the identification was sent");
    }
}

/// Renames the confirmed device away, and another one into its name, while the
/// user is looking at the question. A second client can do this with `remember`.
struct SwapsAliases(Arc<SessionManager>);

#[async_trait::async_trait]
impl Confirmer for SwapsAliases {
    async fn confirm(&self, device: &DeviceInfo, _question: &str) -> Answer {
        assert_eq!(
            device.identity.serial, "SAFE01",
            "the user is asked about this unit"
        );
        self.0.rename("a", "elsewhere").await.unwrap();
        self.0.rename("b", "a").await.unwrap();
        Answer::Approved
    }
}

/// Closes the confirmed device while the question is open.
struct Disconnects(Arc<SessionManager>);

#[async_trait::async_trait]
impl Confirmer for Disconnects {
    async fn confirm(&self, _device: &DeviceInfo, _question: &str) -> Answer {
        self.0.disconnect("a").await.unwrap();
        Answer::Approved
    }
}

#[tokio::test]
async fn what_the_user_approved_for_one_instrument_never_reaches_another() {
    let (safe, safe_log) = instrument("RIGOL TECHNOLOGIES,DP832,SAFE01,1.0", Duration::ZERO).await;
    let (critical, critical_log) =
        instrument("RIGOL TECHNOLOGIES,DP832,CRITICAL02,1.0", Duration::ZERO).await;
    let m = Arc::new(manager(policy(
        r#"
        actuate = "confirm"
        raw = "confirm"
        [[device]]
        serial = "CRITICAL02"
        actuate = "deny"
        raw = "deny"
        "#,
    )));
    m.connect(&format!("tcp://127.0.0.1:{safe}"), Some("a"))
        .await
        .unwrap();
    m.connect(&format!("tcp://127.0.0.1:{critical}"), Some("b"))
        .await
        .unwrap();
    let thirty_volts = args(json!({"channel": 1, "value": 30}));
    denied(m.invoke("b", "source.voltage", &thirty_volts).await);

    let swap = SwapsAliases(Arc::clone(&m));
    m.invoke_with("a", "source.voltage", &thirty_volts, Some(&swap))
        .await
        .unwrap();
    assert!(safe_log
        .lock()
        .unwrap()
        .iter()
        .any(|l| l == ":SOURce1:VOLTage 30"));
    assert_eq!(
        *critical_log.lock().unwrap(),
        ["*IDN?"],
        "the other unit saw nothing"
    );

    // The same for a raw command: the names are now swapped back by the confirmer's rename.
    m.rename("a", "b").await.unwrap();
    m.rename("elsewhere", "a").await.unwrap();
    let swap = SwapsAliases(Arc::clone(&m));
    m.raw_with("a", "OUTP CH1,ON", Some(&swap)).await.unwrap();
    assert!(safe_log.lock().unwrap().iter().any(|l| l == "OUTP CH1,ON"));
    assert_eq!(*critical_log.lock().unwrap(), ["*IDN?"]);
}

#[tokio::test]
async fn a_command_approved_for_a_session_that_has_ended_is_not_sent() {
    let (port, log) = instrument("RIGOL TECHNOLOGIES,DP832,SAFE01,1.0", Duration::ZERO).await;
    let m = Arc::new(manager(Policy::new(RawPolicy::Deny, ActuatePolicy::Confirm)));
    m.connect(&format!("tcp://127.0.0.1:{port}"), Some("a"))
        .await
        .unwrap();
    let closes = Disconnects(Arc::clone(&m));
    let error = m
        .invoke_with(
            "a",
            "source.voltage",
            &args(json!({"channel": 1, "value": 5})),
            Some(&closes),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("nothing was sent"), "{error}");
    assert_eq!(*log.lock().unwrap(), ["*IDN?"]);
}

/// A rule selected by address applies to the endpoint, however it is spelled,
/// and an endpoint that is connected cannot be opened again under another spelling.
#[tokio::test]
async fn respelling_an_address_gets_neither_another_policy_nor_a_second_connection() {
    let (port, log) = instrument("RIGOL TECHNOLOGIES,DP832,SN9,1.0", Duration::ZERO).await;
    let rules = format!(
        r#"
        raw = "all"
        actuate = "allow"
        connect = ["any"]
        [[device]]
        address = "tcp://127.0.0.1:{port}"
        raw = "deny"
        actuate = "deny"
        "#
    );
    let mut spellings = vec![
        format!("tcp://localhost:{port}"),
        format!("TCP://LOCALHOST:{port}/"),
    ];
    // The C library's shorthand for IPv4 addresses; other resolvers do not take it.
    if cfg!(target_os = "linux") {
        spellings.extend([format!("tcp://127.1:{port}"), format!("tcp://2130706433:{port}")]);
    }
    for spelling in &spellings {
        let m = manager(policy(&rules));
        let info = m.connect(spelling, None).await.unwrap();
        assert_eq!(
            (info.policy.raw, info.policy.actuate),
            (RawPolicy::Deny, ActuatePolicy::Deny),
            "{spelling} is the endpoint the rule names"
        );
        for again in spellings.iter().chain([&format!("tcp://127.0.0.1:{port}")]) {
            let error = m.connect(again, None).await.unwrap_err().to_string();
            assert!(error.contains("already connected as"), "{again}: {error}");
        }
        assert_eq!(m.devices().await.len(), 1);
    }
    let identifications = log.lock().unwrap().iter().filter(|l| *l == "*IDN?").count();
    assert_eq!(
        identifications,
        spellings.len(),
        "refused connects never reached the instrument"
    );
}

#[tokio::test]
async fn two_connects_to_one_endpoint_at_the_same_time_leave_one_session() {
    let (port, log) = instrument("ACME,SLOW9000,SN1,1.0", Duration::from_millis(300)).await;
    let m = manager(Policy::default());
    let (by_number, by_name) = (
        format!("tcp://127.0.0.1:{port}"),
        format!("tcp://localhost:{port}"),
    );
    let (first, second) = tokio::join!(m.connect(&by_number, None), m.connect(&by_name, None));
    let (connected, refused) = match (first, second) {
        (Ok(info), Err(e)) | (Err(e), Ok(info)) => (info, e.to_string()),
        other => panic!("expected exactly one connection, got {other:?}"),
    };
    assert!(refused.contains("already being opened"), "{refused}");
    assert_eq!(m.devices().await.len(), 1);
    assert_eq!(log.lock().unwrap().iter().filter(|l| *l == "*IDN?").count(), 1);

    // The place is free again once its session is closed, and after a failed connect.
    m.disconnect(&connected.alias).await.unwrap();
    m.connect(&format!("tcp://localhost:{port}"), None).await.unwrap();
    let nobody = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    for _ in 0..2 {
        let error = m
            .connect(&format!("tcp://127.0.0.1:{nobody}"), None)
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("already"), "{error}");
    }
}

/// A preset holds levels the limits cannot see, and a limit that names a
/// command the driver does not have limits nothing: both are made visible.
#[tokio::test]
async fn operator_limits_are_not_sidestepped_by_presets_or_lost_by_naming() {
    let limited = r#"
        actuate = "allow"
        [limits."output.voltage"]
        max = 5.0
        "#;
    let m = manager(policy(limited));
    let psu = m.connect("sim://psu", Some("psu")).await.unwrap();
    assert!(psu.policy.limits_not_applied.is_empty());
    denied(
        m.invoke("psu", "output.voltage", &args(json!({"value": 12})))
            .await,
    );

    // The RD6006's preset recall: with a limit in force it is refused, without one it is allowed.
    let registry = Registry::builtin().unwrap();
    let rd6006 = registry.get("riden.rd6006").unwrap();
    let identity = hwmcp_core::Identity {
        manufacturer: "RIDEN".into(),
        model: "RD6006".into(),
        serial: "1".into(),
        firmware: "1".into(),
    };
    let recall = rd6006.plan("memory.recall", &args(json!({"slot": 9}))).unwrap();
    let with_limit = policy(limited)
        .for_device("modbus:///dev/ttyUSB0", &identity, &rd6006)
        .unwrap();
    let why = denied(with_limit.check(&recall));
    assert!(why.contains("loads settings stored in the instrument"), "{why}");
    let without = policy("actuate = \"allow\"")
        .for_device("modbus:///dev/ttyUSB0", &identity, &rd6006)
        .unwrap();
    without.check(&recall).unwrap();

    // The DP800 calls the same quantity source.voltage, so this limit does not apply to it,
    // and the device says so instead of silently running unlimited.
    let (port, _log) = instrument("RIGOL TECHNOLOGIES,DP832,SN1,1.0", Duration::ZERO).await;
    let dp832 = m.connect(&format!("tcp://127.0.0.1:{port}"), None).await.unwrap();
    assert_eq!(dp832.policy.limits_not_applied, ["output.voltage"]);
    let shown = serde_json::to_value(&dp832.policy).unwrap();
    assert_eq!(shown["limits_not_applied"], json!(["output.voltage"]));
}

/// A listener that counts connections and what it was sent; it never answers.
async fn bystander() -> (u16, Arc<Mutex<Vec<u8>>>, Arc<Mutex<u32>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (bytes, connections) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(0)));
    let (seen, counted) = (Arc::clone(&bytes), Arc::clone(&connections));
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            *counted.lock().unwrap() += 1;
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut buffer = [0u8; 256];
                while let Ok(n @ 1..) = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer).await {
                    seen.lock().unwrap().extend_from_slice(&buffer[..n]);
                }
            });
        }
    });
    (port, bytes, connections)
}

#[tokio::test]
async fn connect_does_not_reach_a_host_nobody_vouched_for() {
    // Some other service on this computer or network: not an instrument, and
    // nothing the operator, the bench or discovery named.
    let (port, bytes, connections) = bystander().await;
    let strict = SessionManager::new(Registry::builtin().unwrap(), Policy::default())
        .with_timeout(Duration::from_millis(300));
    for spelling in [
        format!("tcp://127.0.0.1:{port}"),
        format!("tcp://localhost:{port}"),
        format!("hislip://127.0.0.1:{port}"),
        format!("vxi11://127.0.0.1:{port}"),
        format!("modbus-tcp://127.0.0.1:{port}"),
        format!("tcp://127.1:{port}"),
    ] {
        let refused = strict.connect(&spelling, None).await.unwrap_err();
        assert!(
            matches!(&refused, hwmcp_core::Error::PolicyDenied(why) if why.contains("--allow-connect")),
            "{spelling}: {refused}"
        );
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *connections.lock().unwrap(),
        0,
        "a refused address is not even connected to"
    );
    assert!(bytes.lock().unwrap().is_empty());

    // Simulators stay reachable, and vouching for the host opens it (and only it).
    strict.connect("sim://dmm", None).await.unwrap();
    strict.trust(&format!("tcp://127.0.0.1:{}", port.wrapping_add(1).max(1)));
    let not_scpi = strict
        .connect(&format!("tcp://127.0.0.1:{port}"), None)
        .await
        .unwrap_err();
    assert!(
        not_scpi.to_string().contains("did not answer *IDN?"),
        "{not_scpi}"
    );
    assert_eq!(*connections.lock().unwrap(), 1);
    assert!(strict
        .connect(&format!("tcp://localhost:{port}"), None)
        .await
        .is_err());
}

#[tokio::test]
async fn what_a_non_instrument_answers_is_not_passed_on() {
    // A service that greets with a banner, as many do. The banner must not come
    // back through the error: that would make connect a way to read other services.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                // Greets, then answers every line, as a real service would.
                let _ = socket
                    .write_all(b"220 mail.internal ESMTP secret-build-7\r\n")
                    .await;
                let mut buffer = [0u8; 256];
                while let Ok(1..) = tokio::io::AsyncReadExt::read(&mut socket, &mut buffer).await {
                    let _ = socket
                        .write_all(b"500 mail.internal secret-build-7 unknown\r\n")
                        .await;
                }
            });
        }
    });
    let m = manager(Policy::default());
    let refused = m
        .connect(&format!("tcp://127.0.0.1:{port}"), None)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("not an instrument identification"), "{refused}");
    assert!(refused.contains("bytes"), "{refused}");
    for leaked in ["mail.internal", "ESMTP", "secret-build-7", "220"] {
        assert!(!refused.contains(leaked), "{refused}");
    }
}

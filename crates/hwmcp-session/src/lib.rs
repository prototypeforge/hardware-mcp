//! Device sessions: the frontend-agnostic core API.
//!
//! Every connected device is owned by one actor task that executes requests
//! strictly one at a time, because instruments are sequential machines.
//! Frontends (MCP, CLI, later a GUI) only talk to [`SessionManager`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use hwmcp_core::{DeviceClass, Error, Identity, Reading, Result, Waveform};
use hwmcp_driver::{Driver, Operation, Plan, Registry, Status};
use hwmcp_protocol::scpi::{self, ScpiClient};
use hwmcp_sim::SimTransport;
use hwmcp_transport::{Address, HislipTransport, SerialTransport, TcpTransport, Transport, Vxi11Transport};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Mutex};

mod policy;
pub mod transcript;

pub use policy::{ActuatePolicy, Bound, Decision, DevicePolicy, DeviceRule, Limit, Policy, RawPolicy};
use transcript::{Entry, Recorder, Recording, Replay, Transcript};

/// Asks the person at the keyboard to approve something the policy marks
/// `confirm`. Frontends implement it (the MCP server uses elicitation).
#[async_trait]
pub trait Confirmer: Send + Sync {
    async fn confirm(&self, device: &DeviceInfo, question: &str) -> Answer;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Approved,
    Declined,
    /// The frontend has no way to ask.
    Unavailable,
}

/// What the operator's policy allows on a device, so a model can see it up front.
#[derive(Debug, Clone, Serialize)]
pub struct PolicySummary {
    pub raw: RawPolicy,
    pub actuate: ActuatePolicy,
    /// Number of operator limits on command arguments.
    pub limits: usize,
}

/// A connected device as seen by frontends.
#[derive(Debug, Clone, Serialize)]
pub struct DeviceInfo {
    pub alias: String,
    pub address: String,
    pub identity: Identity,
    pub driver: String,
    pub driver_name: String,
    pub driver_status: Status,
    pub classes: Vec<DeviceClass>,
    /// Number of channels, for instruments that have them.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channels: Option<u32>,
    /// Quantities accepted by `measure` for this device.
    pub quantities: Vec<String>,
    /// How many device commands `search_commands` / `invoke` offer.
    pub commands: usize,
    pub can_capture_waveform: bool,
    pub can_screenshot: bool,
    pub policy: PolicySummary,
}

/// The outcome of [`SessionManager::invoke`].
#[derive(Debug, Clone, Serialize)]
pub struct Invocation {
    pub command: String,
    pub operation: Operation,
    /// The protocol message that was sent, for transparency and debugging.
    pub sent: String,
    /// The value read back, for `get` operations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<Value>,
}

enum Request {
    Measure {
        query: String,
        quantity: String,
        unit: String,
        channel: Option<u32>,
        reply: oneshot::Sender<Result<Reading>>,
    },
    Invoke {
        plan: Plan,
        /// The arguments as given, kept for the transcript.
        args: Map<String, Value>,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    Capture {
        channel: u32,
        reply: oneshot::Sender<Result<Waveform>>,
    },
    Screenshot {
        reply: oneshot::Sender<Result<Vec<u8>>>,
    },
    Raw {
        command: String,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
}

impl Request {
    /// The operation as it appears in a transcript.
    fn describe(&self) -> Value {
        match self {
            Self::Measure {
                quantity, channel, ..
            } => {
                json!({ "op": "measure", "quantity": quantity, "channel": channel })
            }
            Self::Invoke { plan, args, .. } => {
                json!({ "op": "invoke", "command": plan.command, "args": args })
            }
            Self::Capture { channel, .. } => json!({ "op": "capture", "channel": channel }),
            Self::Screenshot { .. } => json!({ "op": "screenshot" }),
            Self::Raw { command, .. } => json!({ "op": "raw", "command": command }),
        }
    }
}

/// One instrument setting as read by [`SessionManager::snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Setting {
    pub command: String,
    /// What selects the setting, e.g. `{"channel": 1}`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
    pub value: Value,
}

/// A setting that could not be read or written, and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Skipped {
    pub command: String,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub args: Map<String, Value>,
    pub reason: String,
}

/// The readable and writable settings of an instrument at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub driver: String,
    pub identity: Identity,
    pub settings: Vec<Setting>,
    #[serde(default)]
    pub skipped: Vec<Skipped>,
}

/// The outcome of [`SessionManager::restore`].
#[derive(Debug, Clone, Serialize)]
pub struct Restored {
    pub applied: usize,
    /// Settings left alone, with the reason (policy, or the instrument refused).
    pub skipped: Vec<Skipped>,
}

/// The outcome of [`replay`].
#[derive(Debug, Clone, Serialize)]
pub struct ReplayReport {
    pub driver: String,
    pub operations: usize,
    pub messages: usize,
    /// Empty when the replay matched the transcript.
    pub differences: Vec<String>,
}

struct Session {
    info: DeviceInfo,
    driver: Arc<Driver>,
    policy: DevicePolicy,
    requests: mpsc::Sender<Request>,
}

pub struct SessionManager {
    registry: Arc<Registry>,
    policy: Policy,
    timeout: Duration,
    /// Where session transcripts are written, when recording.
    recording: Option<PathBuf>,
    sequence: AtomicU32,
    /// Honor the settle times commands declare. Off when replaying.
    settle: bool,
    sessions: Mutex<HashMap<String, Session>>,
}

impl SessionManager {
    pub fn new(registry: Registry, policy: Policy) -> Self {
        Self {
            registry: Arc::new(registry),
            policy,
            timeout: scpi::DEFAULT_TIMEOUT,
            recording: None,
            sequence: AtomicU32::new(1),
            settle: true,
            sessions: Mutex::default(),
        }
    }

    /// Record every session to a transcript file in `dir`.
    pub fn with_recording(mut self, dir: &Path) -> Self {
        self.recording = Some(dir.to_path_buf());
        self
    }

    fn recorder(&self, address: &str) -> Result<Option<Recorder>> {
        let Some(dir) = &self.recording else {
            return Ok(None);
        };
        std::fs::create_dir_all(dir)
            .map_err(|e| Error::Transport(format!("cannot create {}: {e}", dir.display())))?;
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // "tcp://10.0.0.2:5025" becomes "tcp-10-0-0-2-5025".
        let slug = address
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{seconds}-{sequence:03}-{slug}.session"));
        Recorder::create(&path, &[("address", address)]).map(Some)
    }

    /// How long to wait for an instrument to answer a query.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Open a device, identify it, attach the matching driver and start its actor.
    pub async fn connect(&self, address: &str, alias: Option<&str>) -> Result<DeviceInfo> {
        let address = Address::parse(address)?;
        if let Some(alias) = alias {
            validate_alias(alias)?;
        }
        if let Some(existing) = self
            .sessions
            .lock()
            .await
            .values()
            .find(|s| s.info.address == address.to_string())
        {
            return Err(Error::Unsupported(format!(
                "{address} is already connected as {:?}; most instruments accept one controller at a time",
                existing.info.alias
            )));
        }

        let transport: Box<dyn Transport> = match &address {
            Address::Tcp { host, port } => Box::new(TcpTransport::connect(host, *port).await?),
            Address::Hislip {
                host,
                port,
                sub_address,
            } => Box::new(HislipTransport::connect(host, *port, sub_address).await?),
            Address::Vxi11 { host, port, device } => {
                Box::new(Vxi11Transport::connect(host, *port, device).await?)
            }
            Address::Serial { path, baud } => Box::new(SerialTransport::open(path, *baud)?),
            Address::Usbtmc {
                vendor,
                product,
                serial,
            } => Box::new(hwmcp_transport::usb::open(*vendor, *product, serial.as_deref()).await?),
            Address::Sim { model } => Box::new(SimTransport::new(hwmcp_sim::create(model)?)),
        };
        let recorder = self.recorder(&address.to_string())?;
        self.attach(&address.to_string(), transport, alias, recorder)
            .await
    }

    /// Attach an already opened transport. `address` labels the device in listings.
    /// This is the entry point for custom transports and for tests.
    pub async fn connect_transport(
        &self,
        address: &str,
        transport: Box<dyn Transport>,
        alias: Option<&str>,
    ) -> Result<DeviceInfo> {
        if let Some(alias) = alias {
            validate_alias(alias)?;
        }
        let recorder = self.recorder(address)?;
        self.attach(address, transport, alias, recorder).await
    }

    async fn attach(
        &self,
        address: &str,
        transport: Box<dyn Transport>,
        alias: Option<&str>,
        recorder: Option<Recorder>,
    ) -> Result<DeviceInfo> {
        let transport: Box<dyn Transport> = match &recorder {
            Some(recorder) => Box::new(Recording::new(transport, recorder.clone())),
            None => transport,
        };
        let mut client = ScpiClient::new(transport).with_timeout(self.timeout);
        let identity = client.identify().await.map_err(|e| match e {
            Error::Timeout(_) => Error::Protocol(format!(
                "{address} did not answer *IDN?; it may not speak SCPI on this port"
            )),
            other => other,
        })?;
        let driver = self
            .registry
            .find(&identity)
            .ok_or_else(|| Error::Driver("no driver matches and no fallback driver is loaded".into()))?;
        let policy = self.policy.for_device(address, &identity, &driver)?;
        if let Some(recorder) = &recorder {
            recorder.comment("driver", &driver.id);
        }

        let mut sessions = self.sessions.lock().await;
        let alias = match alias {
            Some(a) if sessions.contains_key(a) => {
                return Err(Error::Unsupported(format!("alias {a:?} is already in use")))
            }
            Some(a) => a.to_string(),
            None => unique_alias(&identity.model, |a| sessions.contains_key(a)),
        };
        let info = DeviceInfo {
            alias: alias.clone(),
            address: address.to_string(),
            identity,
            driver: driver.id.clone(),
            driver_name: driver.name.clone(),
            driver_status: driver.status,
            classes: driver.classes.clone(),
            channels: driver.channels.as_ref().map(|c| c.count),
            quantities: driver.quantities(),
            commands: driver.commands.len(),
            can_capture_waveform: driver.waveform.is_some(),
            can_screenshot: driver.screenshot.is_some(),
            policy: PolicySummary {
                raw: policy.raw,
                actuate: policy.actuate,
                limits: policy.limit_count(),
            },
        };
        let (requests, inbox) = mpsc::channel(16);
        let settle = self.settle;
        tokio::spawn(run_actor(
            client,
            Arc::clone(&driver),
            inbox,
            self.timeout,
            recorder,
            settle,
        ));
        sessions.insert(
            alias,
            Session {
                info: info.clone(),
                driver,
                policy,
                requests,
            },
        );
        Ok(info)
    }

    /// Close a session. Dropping the request channel stops the actor and closes the transport.
    pub async fn disconnect(&self, alias: &str) -> Result<DeviceInfo> {
        self.sessions
            .lock()
            .await
            .remove(alias)
            .map(|s| s.info)
            .ok_or_else(|| not_connected(alias))
    }

    pub async fn devices(&self) -> Vec<DeviceInfo> {
        let mut devices: Vec<_> = self
            .sessions
            .lock()
            .await
            .values()
            .map(|s| s.info.clone())
            .collect();
        devices.sort_by(|a, b| a.alias.cmp(&b.alias));
        devices
    }

    /// Take one measurement of `quantity` (for example `voltage_dc`).
    pub async fn measure(&self, alias: &str, quantity: &str) -> Result<Reading> {
        self.measure_channel(alias, quantity, None).await
    }

    /// Like [`measure`](Self::measure), for instruments that measure per channel.
    pub async fn measure_channel(
        &self,
        alias: &str,
        quantity: &str,
        channel: Option<u32>,
    ) -> Result<Reading> {
        let driver = self.driver(alias).await?;
        let (measure, query) = driver.measure_query(quantity, channel)?;
        let (quantity, unit) = (measure.quantity.clone(), measure.unit.clone());
        self.request(alias, |reply| Request::Measure {
            query,
            quantity,
            unit,
            channel,
            reply,
        })
        .await
    }

    /// Overview of a device: identity, capabilities and command groups.
    pub async fn describe(&self, alias: &str) -> Result<Value> {
        let sessions = self.sessions.lock().await;
        let session = sessions.get(alias).ok_or_else(|| not_connected(alias))?;
        let mut overview = session.driver.describe();
        overview["device"] = serde_json::to_value(&session.info).unwrap_or_default();
        Ok(overview)
    }

    /// Find device commands by free text. An empty query lists all of them.
    pub async fn search_commands(&self, alias: &str, query: &str, limit: usize) -> Result<Vec<Value>> {
        Ok(self.driver(alias).await?.search(query, limit))
    }

    /// Run one device command. The arguments decide whether it sets, gets or runs.
    /// Everything is validated, and checked against the policy, before any I/O.
    /// Commands the policy marks `confirm` are refused here; see [`invoke_with`](Self::invoke_with).
    pub async fn invoke(&self, alias: &str, command: &str, args: &Map<String, Value>) -> Result<Invocation> {
        self.invoke_with(alias, command, args, None).await
    }

    /// Like [`invoke`](Self::invoke), asking `confirmer` where the policy requires confirmation.
    pub async fn invoke_with(
        &self,
        alias: &str,
        command: &str,
        args: &Map<String, Value>,
        confirmer: Option<&dyn Confirmer>,
    ) -> Result<Invocation> {
        let (driver, policy, info) = self.session(alias).await?;
        let plan = driver.plan(command, args)?;
        settle_decision(policy.check(&plan)?, confirmer, &info).await?;
        let (operation, sent) = (plan.operation, plan.message.clone());
        let args = args.clone();
        let response = self
            .request(alias, |reply| Request::Invoke { plan, args, reply })
            .await?;
        let value = response
            .map(|text| driver.parse_response(command, &text))
            .transpose()?;
        Ok(Invocation {
            command: command.to_string(),
            operation,
            sent,
            value,
        })
    }

    /// Read every setting the driver can both read and write.
    pub async fn snapshot(&self, alias: &str) -> Result<Snapshot> {
        let (driver, _, info) = self.session(alias).await?;
        let mut snapshot = Snapshot {
            driver: driver.id.clone(),
            identity: info.identity,
            settings: Vec::new(),
            skipped: Vec::new(),
        };
        for spec in driver.settings() {
            let command = spec.command;
            for args in spec.selections {
                let skip = |reason: String| Skipped {
                    command: command.id.clone(),
                    args: args.clone(),
                    reason,
                };
                match self.invoke(alias, &command.id, &args).await {
                    // A session that ended will not answer the next query either.
                    Err(e @ Error::NotFound(_)) => return Err(e),
                    Err(e) => snapshot.skipped.push(skip(e.to_string())),
                    Ok(invocation) => match plain_value(invocation.value) {
                        Some(value) => snapshot.settings.push(Setting {
                            command: command.id.clone(),
                            args,
                            value,
                        }),
                        None => snapshot
                            .skipped
                            .push(skip("the instrument reported no value".into())),
                    },
                }
            }
        }
        Ok(snapshot)
    }

    /// Write a snapshot's settings back, in the order they were read.
    /// Settings classed `actuate` are only written when the policy allows them
    /// outright; a restore never asks for confirmation.
    pub async fn restore(&self, alias: &str, snapshot: &Snapshot) -> Result<Restored> {
        let (driver, policy, _) = self.session(alias).await?;
        if driver.id != snapshot.driver {
            return Err(Error::Unsupported(format!(
                "the snapshot was taken with driver {:?} ({} {}), but {alias:?} uses driver {:?}",
                snapshot.driver, snapshot.identity.manufacturer, snapshot.identity.model, driver.id
            )));
        }
        let writable = driver.settings();
        let mut restored = Restored {
            applied: 0,
            skipped: Vec::new(),
        };
        for setting in &snapshot.settings {
            let skip = |reason: String| Skipped {
                command: setting.command.clone(),
                args: setting.args.clone(),
                reason,
            };
            let Some(spec) = writable.iter().find(|s| s.command.id == setting.command) else {
                restored
                    .skipped
                    .push(skip("the driver cannot write this setting".into()));
                continue;
            };
            let mut args = setting.args.clone();
            args.insert(spec.value_arg.to_string(), setting.value.clone());
            let outcome = match driver.plan(&setting.command, &args) {
                Err(e) => Err(e),
                Ok(plan) => match policy.check(&plan) {
                    Err(e) => Err(e),
                    Ok(Decision::Confirm(_)) => Err(Error::PolicyDenied(
                        "needs confirmation, which a restore does not ask for; set it with invoke".into(),
                    )),
                    Ok(Decision::Allow) => {
                        self.request(alias, |reply| Request::Invoke { plan, args, reply })
                            .await
                    }
                },
            };
            match outcome {
                Ok(_) => restored.applied += 1,
                Err(e @ Error::NotFound(_)) => return Err(e),
                Err(e) => restored.skipped.push(skip(e.to_string())),
            }
        }
        Ok(restored)
    }

    /// Acquire the waveform currently on a channel.
    pub async fn capture(&self, alias: &str, channel: u32) -> Result<Waveform> {
        // Fail on an unsupported device or channel before queueing work.
        self.driver(alias).await?.waveform_setup(channel)?;
        self.request(alias, |reply| Request::Capture { channel, reply })
            .await
    }

    /// Grab the instrument's display as an image file (usually PNG or BMP).
    pub async fn screenshot(&self, alias: &str) -> Result<Vec<u8>> {
        let driver = self.driver(alias).await?;
        if driver.screenshot.is_none() {
            return Err(Error::Unsupported(format!(
                "driver {:?} cannot take screenshots",
                driver.id
            )));
        }
        self.request(alias, |reply| Request::Screenshot { reply }).await
    }

    async fn session(&self, alias: &str) -> Result<(Arc<Driver>, DevicePolicy, DeviceInfo)> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(alias)
            .map(|s| (Arc::clone(&s.driver), s.policy.clone(), s.info.clone()))
            .ok_or_else(|| not_connected(alias))
    }

    async fn driver(&self, alias: &str) -> Result<Arc<Driver>> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(alias)
            .map(|s| Arc::clone(&s.driver))
            .ok_or_else(|| not_connected(alias))
    }

    /// Send a raw protocol command, subject to the raw policy.
    /// Returns the response for queries and `None` for writes.
    pub async fn raw(&self, alias: &str, command: &str) -> Result<Option<String>> {
        self.raw_with(alias, command, None).await
    }

    /// Like [`raw`](Self::raw), asking `confirmer` where the policy requires confirmation.
    pub async fn raw_with(
        &self,
        alias: &str,
        command: &str,
        confirmer: Option<&dyn Confirmer>,
    ) -> Result<Option<String>> {
        let (_, policy, info) = self.session(alias).await?;
        settle_decision(policy.check_raw(command)?, confirmer, &info).await?;
        let command = command.to_string();
        self.request(alias, |reply| Request::Raw { command, reply }).await
    }

    async fn request<T>(
        &self,
        alias: &str,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        // Clone the sender so the session map is not locked while the instrument works.
        let requests = self
            .sessions
            .lock()
            .await
            .get(alias)
            .map(|s| s.requests.clone())
            .ok_or_else(|| not_connected(alias))?;
        let (reply, response) = oneshot::channel();
        let gone = || Error::Transport("the device session has ended".into());
        requests.send(make(reply)).await.map_err(|_| gone())?;
        response.await.map_err(|_| gone())?
    }
}

/// Turn a policy decision into permission to proceed, asking the user if needed.
async fn settle_decision(
    decision: Decision,
    confirmer: Option<&dyn Confirmer>,
    device: &DeviceInfo,
) -> Result<()> {
    let Decision::Confirm(question) = decision else {
        return Ok(());
    };
    let answer = match confirmer {
        Some(confirmer) => confirmer.confirm(device, &question).await,
        None => Answer::Unavailable,
    };
    match answer {
        Answer::Approved => Ok(()),
        Answer::Declined => Err(Error::PolicyDenied(
            "the user declined to confirm this action; do not retry it unless they ask".into(),
        )),
        Answer::Unavailable => Err(Error::PolicyDenied(
            "this action needs the user's confirmation, but this client cannot ask for it \
             (it does not support MCP elicitation); the operator can allow it outright in the policy"
                .into(),
        )),
    }
}

/// The bare value of a setting as `invoke` accepts it, or `None` when the
/// instrument reported nothing usable (for example an overload).
fn plain_value(value: Option<Value>) -> Option<Value> {
    match value? {
        Value::Object(fields) => fields.get("value").filter(|v| v.is_number()).cloned(),
        Value::Null => None,
        other => Some(other),
    }
}

/// Re-run a transcript's operations against its recorded replies and compare.
/// The driver must send exactly the recorded messages and reach the recorded
/// outcomes; anything else is reported as a difference.
pub async fn replay(registry: Registry, transcript: &Transcript) -> Result<ReplayReport> {
    let mut manager = SessionManager::new(registry, Policy::new(RawPolicy::All, ActuatePolicy::Allow));
    manager.settle = false;
    let address = transcript
        .header
        .get("address")
        .map_or("replay://transcript", String::as_str);
    let sink = SharedBuffer::default();
    let recorder = Recorder::new(Box::new(sink.clone()), &[]);
    let info = manager
        .attach(
            address,
            Box::new(Replay::new(transcript)),
            Some("replay"),
            Some(recorder),
        )
        .await?;

    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_string();
    let channel = |value: &Value| value["channel"].as_u64().map(|c| c as u32);
    let mut operations = 0;
    for entry in &transcript.entries {
        let Entry::Op(op) = entry else { continue };
        operations += 1;
        // Failures are part of the transcript: they show up as recorded outcomes.
        match op["op"].as_str() {
            Some("measure") => {
                let _ = manager
                    .measure_channel("replay", &text(op, "quantity"), channel(op))
                    .await;
            }
            Some("invoke") => {
                let args = op["args"].as_object().cloned().unwrap_or_default();
                let _ = manager.invoke("replay", &text(op, "command"), &args).await;
            }
            Some("capture") => {
                let _ = manager.capture("replay", channel(op).unwrap_or(0)).await;
            }
            Some("screenshot") => {
                let _ = manager.screenshot("replay").await;
            }
            Some("raw") => {
                let _ = manager.raw("replay", &text(op, "command")).await;
            }
            _ => {
                return Err(Error::Protocol(format!(
                    "transcript has an unknown operation: {op}"
                )))
            }
        }
    }
    manager.disconnect("replay").await?;

    let replayed = Transcript::parse(&sink.text())?;
    let mut differences = Vec::new();
    let line = |entry: Option<&Entry>| entry.map_or("(nothing)".to_string(), ToString::to_string);
    for index in 0..transcript.entries.len().max(replayed.entries.len()) {
        let (recorded, now) = (transcript.entries.get(index), replayed.entries.get(index));
        if recorded != now {
            differences.push(format!(
                "entry {}: recorded {:?}, replay gave {:?}",
                index + 1,
                line(recorded),
                line(now)
            ));
            // Everything after the first divergence is noise.
            break;
        }
    }
    let messages = transcript
        .entries
        .iter()
        .filter(|e| matches!(e, Entry::Write(_)))
        .count();
    Ok(ReplayReport {
        driver: info.driver,
        operations,
        messages,
        differences,
    })
}

/// An in-memory transcript sink.
#[derive(Clone, Default)]
struct SharedBuffer(Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedBuffer {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("buffer lock")).into_owned()
    }
}

impl std::io::Write for SharedBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("buffer lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn validate_alias(alias: &str) -> Result<()> {
    let ok = !alias.is_empty()
        && alias.len() <= 64
        && alias
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ok.then_some(()).ok_or_else(|| {
        Error::Unsupported(format!(
            "alias {alias:?} must be 1-64 characters of letters, digits, '-', '_' or '.'"
        ))
    })
}

/// Derive an alias from the model name: "SIM-DMM" -> "sim-dmm", then "sim-dmm-2", ...
fn unique_alias(model: &str, taken: impl Fn(&str) -> bool) -> String {
    let base: String = model
        .to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let base = if base.trim_matches('-').is_empty() {
        "device".to_string()
    } else {
        base
    };
    if !taken(&base) {
        return base;
    }
    (2..)
        .map(|n| format!("{base}-{n}"))
        .find(|a| !taken(a))
        .expect("unbounded range")
}

fn not_connected(alias: &str) -> Error {
    Error::NotFound(format!(
        "no connected device named {alias:?}; use devices to list them"
    ))
}

async fn run_actor(
    mut client: ScpiClient,
    driver: Arc<Driver>,
    mut inbox: mpsc::Receiver<Request>,
    timeout: Duration,
    recorder: Option<Recorder>,
    settle: bool,
) {
    // Binary transfers (waveforms, screenshots) take longer than a text reply.
    let block_timeout = timeout * 6;
    // Record the outcome in the transcript, then hand the result to the caller.
    fn finish<T>(
        recorder: &Option<Recorder>,
        reply: oneshot::Sender<Result<T>>,
        result: Result<T>,
        summary: impl FnOnce(&T) -> Value,
    ) {
        if let Some(recorder) = recorder {
            recorder.entry(&Entry::Outcome(match &result {
                Ok(value) => json!({ "ok": summary(value) }),
                Err(e) => json!({ "error": e.to_string() }),
            }));
        }
        let _ = reply.send(result);
    }
    while let Some(request) = inbox.recv().await {
        if let Some(recorder) = &recorder {
            recorder.entry(&Entry::Op(request.describe()));
        }
        match request {
            Request::Measure {
                query,
                quantity,
                unit,
                channel,
                reply,
            } => {
                let result = measure(&mut client, &query, &quantity, &unit)
                    .await
                    .map(|mut reading| {
                        reading.channel = channel;
                        reading
                    });
                finish(&recorder, reply, result, |r| json!(r));
            }
            Request::Invoke { plan, reply, .. } => {
                let result = invoke(&mut client, &plan, settle).await;
                finish(&recorder, reply, result, |r| json!(r));
            }
            Request::Capture { channel, reply } => {
                let result = capture(&mut client, &driver, channel, block_timeout).await;
                finish(&recorder, reply, result, |w| {
                    let stats = w.stats();
                    json!({
                        "points": w.samples.len(),
                        "min": stats.as_ref().map(|s| s.min),
                        "max": stats.as_ref().map(|s| s.max),
                    })
                });
            }
            Request::Screenshot { reply } => {
                let result = screenshot(&mut client, &driver, block_timeout).await;
                finish(&recorder, reply, result, |image| json!({ "bytes": image.len() }));
            }
            Request::Raw { command, reply } => {
                let result = raw(&mut client, &command).await;
                finish(&recorder, reply, result, |r| json!(r));
            }
        }
    }
}

async fn measure(client: &mut ScpiClient, query: &str, quantity: &str, unit: &str) -> Result<Reading> {
    let response = client.query_f64(query).await;
    let value = explain_timeout(client, response).await?;
    check_errors(client).await?;
    Ok(Reading::new(quantity, value, unit))
}

async fn invoke(client: &mut ScpiClient, plan: &Plan, settle: bool) -> Result<Option<String>> {
    if plan.operation == Operation::Get {
        let response = client.query(&plan.message).await;
        return explain_timeout(client, response).await.map(Some);
    }
    client.write(&plan.message).await?;
    if settle && !plan.settle.is_zero() {
        // Some operations (autoscale, reset) keep the instrument busy for a while.
        tokio::time::sleep(plan.settle).await;
    }
    check_errors(client).await?;
    Ok(None)
}

async fn capture(
    client: &mut ScpiClient,
    driver: &Driver,
    channel: u32,
    timeout: Duration,
) -> Result<Waveform> {
    let (capability, setup) = driver.waveform_setup(channel)?;
    for message in &setup {
        client.write(message).await?;
    }
    check_errors(client).await?;
    let preamble = client.query(&capability.preamble).await;
    let preamble = explain_timeout(client, preamble).await?;
    let data = client.query_block(&capability.data, timeout).await;
    let data = explain_timeout(client, data).await?;
    capability.decode(&preamble, &data)
}

async fn screenshot(client: &mut ScpiClient, driver: &Driver, timeout: Duration) -> Result<Vec<u8>> {
    let capability = driver
        .screenshot
        .as_ref()
        .ok_or_else(|| Error::Unsupported("no screenshot capability".into()))?;
    let image = client.query_block(&capability.query, timeout).await;
    explain_timeout(client, image).await
}

async fn raw(client: &mut ScpiClient, command: &str) -> Result<Option<String>> {
    if scpi::is_query(command) {
        let response = client.query(command).await;
        explain_timeout(client, response).await.map(Some)
    } else {
        client.write(command).await?;
        // Reading the error queue also proves the instrument accepted the command.
        check_errors(client).await?;
        Ok(None)
    }
}

/// An instrument that rejects a query stays silent and queues an error. Turn the
/// resulting timeout into the instrument's own explanation when there is one.
async fn explain_timeout<T>(client: &mut ScpiClient, result: Result<T>) -> Result<T> {
    if let Err(Error::Timeout(_)) = &result {
        if let Ok(errors) = client.drain_errors().await {
            if !errors.is_empty() {
                return Err(Error::Instrument(errors));
            }
        }
    }
    result
}

async fn check_errors(client: &mut ScpiClient) -> Result<()> {
    let errors = client.drain_errors().await?;
    if errors.is_empty() {
        Ok(())
    } else {
        Err(Error::Instrument(errors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases() {
        assert_eq!(unique_alias("SIM-DMM", |_| false), "sim-dmm");
        assert_eq!(
            unique_alias("SIM-DMM", |a| a == "sim-dmm" || a == "sim-dmm-2"),
            "sim-dmm-3"
        );
        assert_eq!(unique_alias("DS1054Z/x", |_| false), "ds1054z-x");
        assert_eq!(unique_alias("//", |_| false), "device");
        assert!(validate_alias("bench-dmm_1.a").is_ok());
        assert!(validate_alias("bench dmm").is_err());
        assert!(validate_alias("").is_err());
    }
}

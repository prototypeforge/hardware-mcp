//! Device sessions: the frontend-agnostic core API.
//!
//! Every connected device is owned by one actor task that executes requests
//! strictly one at a time, because instruments are sequential machines.
//! Frontends (MCP, CLI, later a GUI) only talk to [`SessionManager`].

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use hwmcp_core::{DeviceClass, Error, Identity, Reading, Result, Spectrum, Sweep, Waveform};
use hwmcp_devices::{parse_address, OnDisconnect};
use hwmcp_driver::{Driver, LeadingEdge, Operation, Plan, Protocol, Registry, Status};
pub use hwmcp_label::{Bitmap, Label};
use hwmcp_protocol::modbus::{Framing, ModbusClient, ModbusFacade};
use hwmcp_protocol::scpi::{self, ScpiClient};
use hwmcp_protocol::shell::{ShellFacade, ShellSettings};
use hwmcp_sim::SimTransport;
use hwmcp_transport::{
    open_serial, open_tcp, Address, BoxStream, DeviceAddress, DevicePlace, HislipTransport, SerialTransport,
    TcpTransport, Transport, Vxi11Transport,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Mutex};

pub mod events;
mod place;
mod plugin;
mod policy;
mod reach;
pub mod sequence;
pub mod transcript;

pub use events::{Event, EventKind};
use place::Place;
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
    /// Commands the operator limited for all devices that this device's driver
    /// does not have under that name, so the limit does not apply here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limits_not_applied: Vec<String>,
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
    /// Whether `sweep` works on this device (network analyzers).
    pub can_sweep: bool,
    /// Whether `spectrum` works on this device (spectrum analyzers, scanning receivers).
    pub can_scan_spectrum: bool,
    /// Whether `print_label` works on this device (label printers).
    pub can_print_labels: bool,
    pub policy: PolicySummary,
}

/// A label as a printer will print it, or has printed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrawnLabel {
    /// The label the way it is read.
    pub image: Bitmap,
    /// Its length along the tape and its width across, in millimetres.
    pub length_mm: u32,
    pub width_mm: u32,
    /// How many were printed; 0 for a preview.
    pub copies: u32,
}

/// One reading for the virtual bench; see [`SessionManager::watch`].
#[derive(Debug, Clone, Serialize)]
pub struct Watched {
    /// A number, a boolean or text; null when the instrument reported overload.
    pub value: Value,
    pub unit: String,
    pub overload: bool,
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
    Sweep {
        start: f64,
        stop: f64,
        points: Option<u32>,
        reply: oneshot::Sender<Result<Sweep>>,
    },
    Spectrum {
        start: f64,
        stop: f64,
        passes: Option<u32>,
        reply: oneshot::Sender<Result<Spectrum>>,
    },
    Raw {
        command: String,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    /// End the session, after switching the device off where the adapter does that.
    ShutDown {
        reply: oneshot::Sender<Result<()>>,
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
            Self::Sweep {
                start, stop, points, ..
            } => json!({ "op": "sweep", "start": start, "stop": stop, "points": points }),
            Self::Spectrum {
                start, stop, passes, ..
            } => json!({ "op": "spectrum", "start": start, "stop": stop, "passes": passes }),
            Self::Raw { command, .. } => json!({ "op": "raw", "command": command }),
            Self::ShutDown { .. } => json!({ "op": "shut_down" }),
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
    /// Set when the snapshot came from a different unit than the one written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_instrument: Option<String>,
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
    /// Never reused: tells this session from a later one under the same alias.
    id: u64,
    /// Where its address leads, for the one-controller-per-instrument check.
    place: Place,
    info: DeviceInfo,
    driver: Arc<Driver>,
    policy: DevicePolicy,
    requests: mpsc::Sender<Request>,
    /// The task that talks to the instrument.
    actor: tokio::task::JoinHandle<()>,
}

/// How long a closed session's task may take to finish what it is doing
/// before it is stopped, so a stuck instrument cannot keep a port open.
const CLOSE_GRACE: Duration = Duration::from_secs(10);

/// One session as it was when an operation began. An operation that checks the
/// policy, or asks the user, works on this and sends on its channel: an alias
/// can be given to another device while a confirmation is open, and what the
/// user approved for one instrument must not reach another.
struct Held {
    id: u64,
    driver: Arc<Driver>,
    policy: DevicePolicy,
    info: DeviceInfo,
    requests: mpsc::Sender<Request>,
}

/// A place a connect is in progress for; freed when the connect ends either way.
struct Reserved<'a> {
    places: &'a std::sync::Mutex<Vec<Place>>,
    place: Place,
}

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        let mut places = self.places.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(index) = places.iter().position(|p| p == &self.place) {
            places.swap_remove(index);
        }
    }
}

/// Run a lookup that may wait on DNS without holding up the async workers.
async fn off_worker<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Transport(format!("address lookup failed: {e}")))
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
    /// Bridge programs the operator configured, by the name used in `plugin://name`.
    plugins: BTreeMap<String, Vec<String>>,
    making_safe: Mutex<()>,
    sessions: Mutex<HashMap<String, Session>>,
    /// Places being connected to right now.
    connecting: std::sync::Mutex<Vec<Place>>,
    /// Where `connect` may lead.
    reach: Arc<reach::Reach>,
    next_session: AtomicU64,
    events: events::Bus,
}

impl SessionManager {
    pub fn new(registry: Registry, policy: Policy) -> Self {
        Self {
            // `Policy::validate` reports a list that cannot be read; without it, nothing is allowed.
            reach: Arc::new(reach::Reach::new(&policy.connect).unwrap_or_default()),
            registry: Arc::new(registry),
            policy,
            timeout: scpi::DEFAULT_TIMEOUT,
            recording: None,
            sequence: AtomicU32::new(1),
            settle: true,
            plugins: BTreeMap::new(),
            making_safe: Mutex::default(),
            sessions: Mutex::default(),
            connecting: std::sync::Mutex::default(),
            next_session: AtomicU64::new(1),
            events: events::Bus::default(),
        }
    }

    /// Vouch for an address: its host or serial port can be connected from now
    /// on. For addresses that did not come from the model: discovery results,
    /// saved devices, the operator's configuration.
    pub fn trust(&self, address: &str) {
        if let Ok(address) = parse_address(address) {
            self.reach.trust(&address);
        }
    }

    /// Make bridge programs available as `plugin://<name>`. Each is a command
    /// line; the program speaks line-based SCPI on its standard input and
    /// output and translates to whatever its instrument needs.
    pub fn with_plugins(mut self, plugins: BTreeMap<String, Vec<String>>) -> Result<Self> {
        for (name, command) in &plugins {
            validate_alias(name).map_err(|_| {
                Error::Unsupported(format!(
                    "plugin name {name:?} must be 1-64 characters of letters, digits, '-', '_' or '.'"
                ))
            })?;
            if command.first().is_none_or(|program| program.is_empty()) {
                return Err(Error::Unsupported(format!("plugin {name:?} has no command")));
            }
        }
        self.plugins = plugins;
        Ok(self)
    }

    /// The names of the configured bridge programs.
    pub fn plugins(&self) -> Vec<String> {
        self.plugins.keys().cloned().collect()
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
        let address = parse_address(address)?;
        if let Some(alias) = alias {
            validate_alias(alias)?;
        }
        // Keep duplicate detection and registration atomic across the handshake.
        let adapter = hwmcp_devices::at(&address);
        let _guard = match adapter.map(|a| a.on_disconnect()) {
            Some(OnDisconnect::MakeSafe { .. }) => Some(self.making_safe.lock().await),
            _ => None,
        };
        // Before anything is resolved or opened: may this address be reached at all?
        {
            let (reach, address) = (self.reach.clone(), address.clone());
            off_worker(move || reach.permits(&address)).await??;
        }
        // Compare where the address leads, not its spelling, and hold the place for the
        // whole handshake: a second connect to it must not start while this one runs.
        let place = {
            let address = address.clone();
            off_worker(move || Place::of(&address)).await?
        };
        let _reserved = {
            let sessions = self.sessions.lock().await;
            if let Some(existing) = sessions.values().find(|s| s.place.same(&place)) {
                return Err(Error::Unsupported(format!(
                    "{address} is already connected as {:?}; most instruments accept one controller at a time",
                    existing.info.alias
                )));
            }
            let mut connecting = self.connecting.lock().unwrap_or_else(|e| e.into_inner());
            if connecting.iter().any(|p| p.same(&place)) {
                return Err(Error::Unsupported(format!(
                    "a connection to {address} is already being opened; \
                     most instruments accept one controller at a time"
                )));
            }
            connecting.push(place.clone());
            Reserved {
                places: &self.connecting,
                place,
            }
        };

        let mut known = None;
        let transport: Box<dyn Transport> = match &address {
            Address::Device(device) => {
                let adapter =
                    adapter.ok_or_else(|| Error::Unsupported(format!("no adapter opens {address}")))?;
                let transport = adapter.open(device, self.timeout).await?;
                let (transport, found) = self.recognize(adapter, transport, &address).await?;
                known = Some(found);
                transport
            }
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
            Address::Plugin { name } => {
                let command = self.plugins.get(name).ok_or_else(|| {
                    Error::NotFound(format!(
                        "plugin {name:?}; plugins are defined by the operator in the configuration file \
                         (configured: {})",
                        if self.plugins.is_empty() {
                            "none".to_string()
                        } else {
                            self.plugins().join(", ")
                        }
                    ))
                })?;
                Box::new(plugin::PluginTransport::spawn(name, command)?)
            }
            Address::Modbus { .. } | Address::ModbusTcp { .. } => {
                let (stream, framing, unit): (BoxStream, _, _) = match &address {
                    Address::Modbus { path, baud, unit } => {
                        (Box::new(open_serial(path, *baud)?), Framing::Rtu, *unit)
                    }
                    Address::ModbusTcp { host, port, unit } => {
                        (Box::new(open_tcp(host, *port).await?), Framing::Tcp, *unit)
                    }
                    _ => unreachable!("matched above"),
                };
                let (transport, found) = self.open_modbus(stream, framing, unit, &address).await?;
                known = Some(found);
                transport
            }
            Address::Sim { model } if model == "psu" => {
                let (stream, unit) = (hwmcp_sim::psu::connect(), hwmcp_sim::psu::UNIT);
                let (transport, found) = self.open_modbus(stream, Framing::Rtu, unit, &address).await?;
                known = Some(found);
                transport
            }
            Address::Shell { .. } | Address::Sim { .. } if is_shell(&address) => {
                let (transport, found) = self.open_shell(&address).await?;
                known = Some(found);
                transport
            }
            Address::Shell { .. } => unreachable!("handled by the guard above"),
            Address::Sim { model } => match adapter {
                Some(adapter) => {
                    let transport = adapter.simulate(model, self.timeout).await?;
                    let (transport, found) = self.recognize(adapter, transport, &address).await?;
                    known = Some(found);
                    transport
                }
                None if hwmcp_sim::MODELS.contains(&model.as_str()) => {
                    Box::new(SimTransport::new(hwmcp_sim::create(model)?))
                }
                None => {
                    return Err(Error::NotFound(format!(
                        "simulated instrument {model:?} (available: {})",
                        hwmcp_devices::models().join(", ")
                    )))
                }
            },
        };
        let recorder = self.recorder(&address.to_string())?;
        self.attach(&address.to_string(), transport, alias, recorder, known)
            .await
    }

    /// Wrap a Modbus line and find the driver whose identity registers answer as it expects.
    async fn open_modbus(
        &self,
        stream: BoxStream,
        framing: Framing,
        unit: u8,
        address: &Address,
    ) -> Result<(Box<dyn Transport>, (Arc<Driver>, Identity))> {
        let modbus = ModbusClient::new(stream, framing, unit)
            .with_timeout(self.timeout.min(hwmcp_protocol::modbus::DEFAULT_TIMEOUT));
        let mut client = ScpiClient::new(Box::new(ModbusFacade::new(modbus))).with_timeout(self.timeout);
        for driver in self.registry.speaking(Protocol::Modbus) {
            let identity = identify_as(&mut client, &driver).await.map_err(|e| match e {
                Error::Timeout(_) => Error::Protocol(format!(
                    "{address} did not answer Modbus requests as unit {unit}; check the wiring, \
                     the baud rate and the unit address"
                )),
                other => other,
            })?;
            if let Some(identity) = identity {
                return Ok((client.into_transport(), (driver, identity)));
            }
        }
        Err(Error::Driver(format!(
            "{address} answers Modbus, but no driver recognizes it; Modbus has no generic driver, \
             so a descriptor for this device is needed"
        )))
    }

    /// Open a serial shell with each shell driver's settings until one recognizes the device.
    async fn open_shell(&self, address: &Address) -> Result<(Box<dyn Transport>, (Arc<Driver>, Identity))> {
        let mut last = None;
        for driver in self.registry.speaking(Protocol::Shell) {
            let Some(shell) = &driver.shell else { continue };
            let stream: BoxStream = match address {
                Address::Shell { path, baud } => Box::new(open_serial(path, *baud)?),
                _ => hwmcp_sim::vna::connect(),
            };
            let settings = ShellSettings {
                prompt: shell.prompt.clone(),
                terminator: shell.terminator.clone(),
                echo: shell.echo,
                error_suffix: shell.error_suffix.clone(),
            };
            let facade = match ShellFacade::connect(stream, settings, self.timeout).await {
                Ok(facade) => facade,
                Err(e @ Error::Protocol(_)) => {
                    last = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let mut client = ScpiClient::new(Box::new(facade)).with_timeout(self.timeout);
            if let Some(identity) = identify_as(&mut client, &driver).await? {
                return Ok((client.into_transport(), (driver, identity)));
            }
        }
        Err(last
            .unwrap_or_else(|| Error::Driver(format!("{address} has a shell, but no driver recognizes it"))))
    }

    /// Find the driver that recognizes a device its adapter has opened.
    async fn recognize(
        &self,
        adapter: &dyn hwmcp_devices::Adapter,
        facade: Box<dyn Transport>,
        address: &Address,
    ) -> Result<(Box<dyn Transport>, (Arc<Driver>, Identity))> {
        let mut client = ScpiClient::new(facade).with_timeout(self.timeout);
        for driver in self.registry.speaking(Protocol::Device(adapter.protocol())) {
            if let Some(identity) = identify_as(&mut client, &driver).await? {
                return Ok((client.into_transport(), (driver, identity)));
            }
        }
        Err(Error::Driver(format!(
            "{address} answers like a device of the {} kind, but no driver recognizes it",
            adapter.name()
        )))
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
        self.attach(address, transport, alias, recorder, None).await
    }

    /// Like [`connect_transport`](Self::connect_transport), for a transport
    /// that speaks the protocol of the driver `driver_id` rather than SCPI:
    /// the instrument is identified the way that driver describes.
    pub async fn connect_transport_as(
        &self,
        address: &str,
        transport: Box<dyn Transport>,
        alias: Option<&str>,
        driver_id: &str,
    ) -> Result<DeviceInfo> {
        if let Some(alias) = alias {
            validate_alias(alias)?;
        }
        let driver = self
            .registry
            .get(driver_id)
            .ok_or_else(|| Error::NotFound(format!("driver {driver_id:?}")))?;
        let mut known = None;
        let mut transport = transport;
        if driver.identify.is_some() {
            let mut client = ScpiClient::new(transport).with_timeout(self.timeout);
            let identity = identify_as(&mut client, &driver).await?.ok_or_else(|| {
                Error::Driver(format!(
                    "{address} is not a device driver {driver_id:?} recognizes"
                ))
            })?;
            transport = client.into_transport();
            known = Some((driver, identity));
        }
        let recorder = self.recorder(address)?;
        self.attach(address, transport, alias, recorder, known).await
    }

    async fn attach(
        &self,
        address: &str,
        transport: Box<dyn Transport>,
        alias: Option<&str>,
        recorder: Option<Recorder>,
        // The driver and identity, where they were established without `*IDN?`.
        known: Option<(Arc<Driver>, Identity)>,
    ) -> Result<DeviceInfo> {
        let transport: Box<dyn Transport> = match &recorder {
            Some(recorder) => Box::new(Recording::new(transport, recorder.clone())),
            None => transport,
        };
        let mut client = ScpiClient::new(transport).with_timeout(self.timeout);
        let (driver, identity) = match known {
            Some((driver, identity)) => {
                // Identification happened before recording started; a replay
                // takes the driver and identity from these header lines.
                if let Some(recorder) = &recorder {
                    recorder.comment("driver", &driver.id);
                    recorder.comment("identity", &idn_text(&identity));
                }
                (driver, identity)
            }
            None => {
                let identity = client.identify().await.map_err(|e| match e {
                    Error::Timeout(_) => Error::Protocol(format!(
                        "{address} did not answer *IDN?; it may not speak SCPI on this port"
                    )),
                    other => other,
                })?;
                let driver = self.registry.find(&identity).ok_or_else(|| {
                    Error::Driver("no driver matches and no fallback driver is loaded".into())
                })?;
                if let Some(recorder) = &recorder {
                    recorder.comment("driver", &driver.id);
                }
                (driver, identity)
            }
        };
        // Matching a rule's address can wait on DNS.
        let (place, policy) = {
            let (policy, address) = (self.policy.clone(), address.to_string());
            let (identity, driver) = (identity.clone(), Arc::clone(&driver));
            off_worker(move || {
                (
                    Place::of_text(&address),
                    policy.for_device(&address, &identity, &driver),
                )
            })
            .await?
        };
        let mut policy = policy?;
        // Most façades have no raw form a policy could classify.
        if adapter_of(&driver).is_some_and(|a| !a.raw()) {
            policy.raw = RawPolicy::Deny;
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
            can_sweep: driver.sweep.is_some(),
            can_scan_spectrum: driver.spectrum.is_some(),
            can_print_labels: driver.print.is_some(),
            policy: PolicySummary {
                raw: policy.raw,
                actuate: policy.actuate,
                limits: policy.limit_count(),
                limits_not_applied: policy.limits_not_applied().to_vec(),
            },
        };
        let (requests, inbox) = mpsc::channel(16);
        let settle = self.settle;
        let actor = tokio::spawn(run_actor(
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
                id: self.next_session.fetch_add(1, Ordering::Relaxed),
                place,
                info: info.clone(),
                driver,
                policy,
                requests,
                actor,
            },
        );
        self.events.publish(
            &info.alias,
            EventKind::Connected {
                info: Box::new(info.clone()),
            },
        );
        Ok(info)
    }

    /// Close a session. Dropping the request channel stops the actor and closes the transport.
    /// An error means the session is closed but the device was not left in its safe state.
    pub async fn disconnect(&self, alias: &str) -> Result<DeviceInfo> {
        let session = self
            .sessions
            .lock()
            .await
            .remove(alias)
            .ok_or_else(|| not_connected(alias))?;
        let info = session.info.clone();
        let left_safe = self.shut_down(session).await;
        self.events.publish(alias, EventKind::Disconnected);
        left_safe.map(|()| info)
    }

    /// Close every session, for a server that is about to exit. Returns what went wrong, by device.
    pub async fn disconnect_all(&self) -> Vec<(String, Error)> {
        let aliases: Vec<String> = self.sessions.lock().await.keys().cloned().collect();
        let mut failed = Vec::new();
        for alias in aliases {
            match self.disconnect(&alias).await {
                Ok(_) | Err(Error::NotFound(_)) => {}
                Err(e) => failed.push((alias, e)),
            }
        }
        failed
    }

    /// End a session's task. A device that has to be made safe is, on the way out,
    /// and only that is waited for.
    async fn shut_down(&self, session: Session) -> Result<()> {
        let Session {
            info,
            driver,
            requests,
            mut actor,
            ..
        } = session;
        let on_disconnect = adapter_of(&driver).map_or(OnDisconnect::Nothing, |a| a.on_disconnect());
        let left_safe = match on_disconnect {
            OnDisconnect::MakeSafe { warning } => {
                // Nobody may open the port again before it is free.
                let _guard = self.making_safe.lock().await;
                let (reply, done) = oneshot::channel();
                let closing = async {
                    // Without an actor there is no link to switch anything off through.
                    let gone = |_| {
                        Error::Transport(format!(
                            "the session of {:?} ended before the device was made safe; {warning}",
                            info.alias
                        ))
                    };
                    requests
                        .send(Request::ShutDown { reply })
                        .await
                        .map_err(|_| gone(()))?;
                    done.await.map_err(|_| gone(()))?
                };
                // An operation in progress is finished first.
                tokio::time::timeout(CLOSE_GRACE, closing)
                    .await
                    .unwrap_or_else(|_| {
                        Err(Error::Transport(format!(
                            "{:?} is still busy with an earlier operation; {warning}",
                            info.alias
                        )))
                    })
            }
            OnDisconnect::Try => {
                let (reply, done) = oneshot::channel();
                if requests.send(Request::ShutDown { reply }).await.is_ok() {
                    let _ = tokio::time::timeout(CLOSE_GRACE, done).await;
                }
                Ok(())
            }
            OnDisconnect::Nothing => Ok(()),
        };
        // With its channel closed the task ends by itself once it is idle. One that is
        // stuck in an exchange is stopped, which closes the port or socket it holds.
        // A serial port or USB device is waited for: it cannot be opened again while it is held.
        let holds_device = parse_address(&info.address).is_ok_and(|a| {
            let here = |d: &DeviceAddress| !matches!(d.place, DevicePlace::Host(_));
            a.port_path().is_some() || matches!(&a, Address::Device(d) if here(d))
        });
        drop(requests);
        let closing = async move {
            if tokio::time::timeout(CLOSE_GRACE, &mut actor).await.is_err() {
                actor.abort();
                let _ = actor.await;
            }
        };
        if holds_device {
            closing.await;
        } else {
            tokio::spawn(closing);
        }
        left_safe
    }

    /// Give a connected device another name. Everything about the session stays as it is.
    pub async fn rename(&self, alias: &str, new: &str) -> Result<DeviceInfo> {
        validate_alias(new)?;
        let mut sessions = self.sessions.lock().await;
        if alias == new {
            return sessions
                .get(alias)
                .map(|s| s.info.clone())
                .ok_or_else(|| not_connected(alias));
        }
        if sessions.contains_key(new) {
            return Err(Error::Unsupported(format!("alias {new:?} is already in use")));
        }
        let mut session = sessions.remove(alias).ok_or_else(|| not_connected(alias))?;
        session.info.alias = new.to_string();
        let info = session.info.clone();
        sessions.insert(new.to_string(), session);
        drop(sessions);
        // Watchers know devices by name: the old one is gone and a new one is here.
        self.events.publish(alias, EventKind::Disconnected);
        self.events.publish(
            new,
            EventKind::Connected {
                info: Box::new(info.clone()),
            },
        );
        Ok(info)
    }

    /// Recent events, oldest first, and a receiver for everything after them.
    /// A receiver that falls behind is told how many events it lost.
    pub fn subscribe(&self) -> (Vec<Event>, tokio::sync::broadcast::Receiver<Event>) {
        self.events.subscribe()
    }

    /// Run one operation and publish what came of it.
    async fn observe<T>(
        &self,
        alias: &str,
        op: &'static str,
        request: Value,
        summary: impl FnOnce(&T) -> String,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let started = Instant::now();
        let result = work.await;
        // Asking about a device that is not there is not something that happened to a device.
        if !matches!(result, Err(Error::NotFound(_))) {
            self.events.publish(
                alias,
                EventKind::Operation {
                    op,
                    request,
                    ok: result.is_ok(),
                    denied: matches!(result, Err(Error::PolicyDenied(_))),
                    summary: events::shorten(&match &result {
                        Ok(value) => summary(value),
                        Err(e) => e.to_string(),
                    }),
                    duration_ms: started.elapsed().as_millis() as u64,
                },
            );
        }
        result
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
        let work = async {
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
        };
        let request = json!({ "quantity": quantity, "channel": channel });
        let summary = |r: &Reading| match r.value {
            Some(value) => format!("{value} {}", r.unit),
            None => "overload".to_string(),
        };
        self.observe(alias, "measure", request, summary, work).await
    }

    /// The values a device offers to the virtual bench.
    pub async fn dashboard(&self, alias: &str) -> Result<Vec<hwmcp_driver::DashboardValue>> {
        Ok(self.driver(alias).await?.dashboard())
    }

    /// Read one dashboard value for a display that shows it continuously. Only
    /// values the driver marks `dashboard` can be read, the policy applies as
    /// to any read, and nothing is published to the event feed: a bench that
    /// reads every second would bury what the clients do.
    pub async fn watch(&self, alias: &str, id: &str, channel: Option<u32>) -> Result<Watched> {
        let held = self.session(alias).await?;
        match held.driver.dashboard_read(id, channel)? {
            hwmcp_driver::DashboardRead::Measure {
                quantity,
                unit,
                query,
            } => {
                let reading: Reading = self
                    .request_on(&held, |reply| Request::Measure {
                        query,
                        quantity,
                        unit,
                        channel,
                        reply,
                    })
                    .await?;
                Ok(Watched {
                    value: reading.value.map_or(Value::Null, Value::from),
                    unit: reading.unit,
                    overload: reading.overload,
                })
            }
            hwmcp_driver::DashboardRead::Command { command, args } => {
                let plan = held.driver.plan(&command, &args)?;
                // A read that needs confirmation cannot be asked for by a display.
                settle_decision(held.policy.check(&plan)?, None, &held.info).await?;
                let unit = held.driver.command(&command)?.returns.unit.clone();
                let response = self
                    .request_on(&held, |reply| Request::Invoke { plan, args, reply })
                    .await?;
                let value = response
                    .map(|text| held.driver.parse_response(&command, &text))
                    .transpose()?
                    .unwrap_or(Value::Null);
                // A quantity reads back as a number with its unit; the display wants the number.
                let (value, unit) = match value {
                    Value::Object(mut parts) if parts.contains_key("value") => {
                        let said = parts.get("unit").and_then(Value::as_str).map(str::to_string);
                        (parts.remove("value").unwrap_or(Value::Null), said.unwrap_or(unit))
                    }
                    other => (other, unit),
                };
                Ok(Watched {
                    value,
                    unit,
                    overload: false,
                })
            }
        }
    }

    /// Overview of a device: identity, capabilities and command groups.
    pub async fn describe(&self, alias: &str) -> Result<Value> {
        let sessions = self.sessions.lock().await;
        let session = sessions.get(alias).ok_or_else(|| not_connected(alias))?;
        let mut overview = session.driver.describe();
        // The rest of `DeviceInfo` is in the overview already.
        let info = &session.info;
        overview["device"] = json!({ "alias": info.alias, "address": info.address, "identity": info.identity, "policy": info.policy });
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
        let work = async {
            let held = self.session(alias).await?;
            let plan = held.driver.plan(command, args)?;
            settle_decision(held.policy.check(&plan)?, confirmer, &held.info).await?;
            let (operation, sent) = (plan.operation, plan.message.clone());
            let args = args.clone();
            let response = self
                .request_on(&held, |reply| Request::Invoke { plan, args, reply })
                .await?;
            let value = response
                .map(|text| held.driver.parse_response(command, &text))
                .transpose()?;
            Ok(Invocation {
                command: command.to_string(),
                operation,
                sent,
                value,
            })
        };
        let request = json!({ "command": command, "args": args });
        let summary = |i: &Invocation| match &i.value {
            Some(value) => value.to_string(),
            None => format!("sent {}", i.sent),
        };
        self.observe(alias, "invoke", request, summary, work).await
    }

    /// Read every setting the driver can both read and write.
    pub async fn snapshot(&self, alias: &str) -> Result<Snapshot> {
        let Held { driver, info, .. } = self.session(alias).await?;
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
        let request = json!({ "settings": snapshot.settings.len(), "from": snapshot.identity.serial });
        let summary = |r: &Restored| format!("{} applied, {} skipped", r.applied, r.skipped.len());
        self.observe(
            alias,
            "restore",
            request,
            summary,
            self.restore_settings(alias, snapshot),
        )
        .await
    }

    async fn restore_settings(&self, alias: &str, snapshot: &Snapshot) -> Result<Restored> {
        let held = self.session(alias).await?;
        let (driver, policy) = (&held.driver, &held.policy);
        if driver.id != snapshot.driver {
            return Err(Error::Unsupported(format!(
                "the snapshot was taken with driver {:?} ({} {}), but {alias:?} uses driver {:?}",
                snapshot.driver, snapshot.identity.manufacturer, snapshot.identity.model, driver.id
            )));
        }
        let writable = driver.settings();
        // Copying a setup to a second unit of the same model is a normal thing to do; doing
        // it by accident, to the wrong instrument on the bench, should not pass unnoticed.
        let (from, to) = (snapshot.identity.serial.trim(), held.info.identity.serial.trim());
        let other_instrument = (!from.is_empty() && !from.eq_ignore_ascii_case(to)).then(|| {
            format!(
                "the snapshot was taken on serial number {from:?}; {alias:?} is {to:?}, \
                 another instrument of the same kind"
            )
        });
        let mut restored = Restored {
            applied: 0,
            skipped: Vec::new(),
            other_instrument,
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
                        self.request_on(&held, |reply| Request::Invoke { plan, args, reply })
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
        let work = async {
            // Fail on an unsupported device or channel before queueing work.
            self.driver(alias).await?.waveform_setup(channel)?;
            self.request(alias, |reply| Request::Capture { channel, reply })
                .await
        };
        let summary = |w: &Waveform| format!("{} samples", w.samples.len());
        self.observe(alias, "capture", json!({ "channel": channel }), summary, work)
            .await
    }

    /// Run one frequency sweep on a network analyzer. `points` defaults to
    /// what the driver suggests.
    pub async fn sweep(&self, alias: &str, start: f64, stop: f64, points: Option<u32>) -> Result<Sweep> {
        let work = async {
            let driver = self.driver(alias).await?;
            // Fail on an unsupported device or range before queueing work.
            sweep_capability(&driver)?.query(start, stop, points)?;
            self.request(alias, |reply| Request::Sweep {
                start,
                stop,
                points,
                reply,
            })
            .await
        };
        let request = json!({ "start_hz": start, "stop_hz": stop, "points": points });
        let summary = |s: &Sweep| {
            let names: Vec<_> = s.parameters.iter().map(|p| p.name.as_str()).collect();
            format!("{} points of {}", s.frequencies.len(), names.join(", "))
        };
        self.observe(alias, "sweep", request, summary, work).await
    }

    /// Scan a frequency range and return power against frequency. `passes` (how many scans are
    /// combined) defaults to what the driver suggests.
    pub async fn spectrum(
        &self,
        alias: &str,
        start: f64,
        stop: f64,
        passes: Option<u32>,
    ) -> Result<Spectrum> {
        let work = async {
            let driver = self.driver(alias).await?;
            // Fail on an unsupported device or range before queueing work.
            spectrum_capability(&driver)?.query(start, stop, passes)?;
            self.request(alias, |reply| Request::Spectrum {
                start,
                stop,
                passes,
                reply,
            })
            .await
        };
        let request = json!({ "start_hz": start, "stop_hz": stop, "passes": passes });
        let summary = |s: &Spectrum| match s.stats().first() {
            Some(first) => format!(
                "{} bins, strongest {} dBm at {} Hz",
                s.frequencies.len(),
                first.max_dbm,
                first.max_dbm_at_hz
            ),
            None => format!("{} bins", s.frequencies.len()),
        };
        self.observe(alias, "spectrum", request, summary, work).await
    }

    /// Draw a label the way the device would print it. Nothing is sent to the device.
    pub async fn draw_label(&self, alias: &str, label: &Label, length_mm: Option<u32>) -> Result<DrawnLabel> {
        let driver = self.driver(alias).await?;
        draw_label(print_capability(&driver)?, label, length_mm)
    }

    /// Print a label, `copies` times. Printing is classed `actuate`: under a policy that
    /// asks, `confirmer` is shown what the label says before anything is sent.
    pub async fn print_label(
        &self,
        alias: &str,
        label: &Label,
        length_mm: Option<u32>,
        copies: Option<u32>,
        confirmer: Option<&dyn Confirmer>,
    ) -> Result<DrawnLabel> {
        let work = async {
            let held = self.session(alias).await?;
            let capability = print_capability(&held.driver)?;
            let copies = capability.copies(copies)?;
            let mut drawn = draw_label(capability, label, length_mm)?;
            let leading = match capability.leading {
                LeadingEdge::Left => hwmcp_label::Leading::Left,
                LeadingEdge::Right => hwmcp_label::Leading::Right,
            };
            let rows: String = drawn
                .image
                .head_rows(leading)
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect();
            let mut args = Map::new();
            args.insert(capability.argument.clone(), json!(rows));
            let plan = held.driver.plan(&capability.command, &args)?;
            let decision = match held.policy.check(&plan) {
                Ok(Decision::Confirm(_)) => Decision::Confirm(print_question(label, &drawn, copies)),
                Err(Error::PolicyDenied(_)) if held.policy.actuate == ActuatePolicy::Deny => {
                    return Err(Error::PolicyDenied(
                        "printing uses up labels and is disabled by the operator's policy; the operator \
                         can start the server with --allow-actuate=confirm to be asked before each \
                         print, or with --allow-actuate to allow printing. A preview needs neither"
                            .into(),
                    ));
                }
                other => other?,
            };
            settle_decision(decision, confirmer, &held.info).await?;
            for done in 0..copies {
                let (plan, args) = (plan.clone(), args.clone());
                let sent = self
                    .request_on(&held, |reply| Request::Invoke { plan, args, reply })
                    .await;
                match sent {
                    Ok(_) => drawn.copies = done + 1,
                    Err(e) if done == 0 => return Err(e),
                    Err(e) => {
                        return Err(Error::Transport(format!(
                            "{done} of {copies} copies were printed, then: {e}"
                        )))
                    }
                }
            }
            Ok(drawn)
        };
        let request = json!({
            "text": label.text, "qr": label.qr, "length_mm": length_mm, "copies": copies,
        });
        let summary = |d: &DrawnLabel| format!("printed {} of {} x {} mm", d.copies, d.length_mm, d.width_mm);
        self.observe(alias, "print_label", request, summary, work).await
    }

    /// Grab the instrument's display, or what a camera sees, as an image file (PNG, BMP or JPEG).
    pub async fn screenshot(&self, alias: &str) -> Result<Vec<u8>> {
        let work = async {
            let driver = self.driver(alias).await?;
            if driver.screenshot.is_none() {
                return Err(Error::Unsupported(format!(
                    "driver {:?} cannot take screenshots",
                    driver.id
                )));
            }
            self.request(alias, |reply| Request::Screenshot { reply }).await
        };
        let summary = |image: &Vec<u8>| format!("{} bytes", image.len());
        self.observe(alias, "screenshot", json!({}), summary, work).await
    }

    async fn session(&self, alias: &str) -> Result<Held> {
        let sessions = self.sessions.lock().await;
        sessions
            .get(alias)
            .map(|s| Held {
                id: s.id,
                driver: Arc::clone(&s.driver),
                policy: s.policy.clone(),
                info: s.info.clone(),
                requests: s.requests.clone(),
            })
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
        let work = async {
            let held = self.session(alias).await?;
            settle_decision(held.policy.check_raw(command)?, confirmer, &held.info).await?;
            let command = command.to_string();
            self.request_on(&held, |reply| Request::Raw { command, reply })
                .await
        };
        let summary = |reply: &Option<String>| reply.clone().unwrap_or_else(|| "sent".to_string());
        self.observe(alias, "raw", json!({ "command": command }), summary, work)
            .await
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
        send(&requests, make).await
    }

    /// Send to the session an operation began on, whatever its alias names now.
    /// The request reaches that instrument or nothing: a session that was
    /// closed in the meantime fails it.
    async fn request_on<T>(
        &self,
        held: &Held,
        make: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
    ) -> Result<T> {
        let open = self.sessions.lock().await.values().any(|s| s.id == held.id);
        if !open {
            return Err(Error::NotFound(format!(
                "the session of {:?} ended before the command was sent; nothing was sent",
                held.info.alias
            )));
        }
        send(&held.requests, make).await
    }
}

async fn send<T>(
    requests: &mpsc::Sender<Request>,
    make: impl FnOnce(oneshot::Sender<Result<T>>) -> Request,
) -> Result<T> {
    let (reply, response) = oneshot::channel();
    let gone = || Error::Transport("the device session has ended".into());
    requests.send(make(reply)).await.map_err(|_| gone())?;
    response.await.map_err(|_| gone())?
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
    // Sessions with instruments that have no *IDN? name their driver and identity up front.
    let known = match (transcript.header.get("driver"), transcript.header.get("identity")) {
        (Some(id), Some(identity)) => {
            let driver = manager.registry.get(id).ok_or_else(|| {
                Error::Driver(format!(
                    "the transcript was recorded with driver {id:?}, which is not loaded"
                ))
            })?;
            Some((driver, Identity::parse_idn(identity)?))
        }
        _ => None,
    };
    let info = manager
        .attach(
            address,
            Box::new(Replay::new(transcript)),
            Some("replay"),
            Some(recorder),
            known,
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
            Some("sweep") => {
                let frequency = |key: &str| op[key].as_f64().unwrap_or(f64::NAN);
                let points = op["points"].as_u64().map(|p| p as u32);
                let _ = manager
                    .sweep("replay", frequency("start"), frequency("stop"), points)
                    .await;
            }
            Some("spectrum") => {
                let frequency = |key: &str| op[key].as_f64().unwrap_or(f64::NAN);
                let passes = op["passes"].as_u64().map(|p| p as u32);
                let _ = manager
                    .spectrum("replay", frequency("start"), frequency("stop"), passes)
                    .await;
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

/// An identity in `*IDN?` form.
fn idn_text(identity: &Identity) -> String {
    format!(
        "{},{},{},{}",
        identity.manufacturer, identity.model, identity.serial, identity.firmware
    )
}

/// Whether an address leads to a serial shell rather than a message transport.
fn is_shell(address: &Address) -> bool {
    match address {
        Address::Shell { .. } => true,
        Address::Sim { model } => model == "vna",
        _ => false,
    }
}

fn print_capability(driver: &Driver) -> Result<&hwmcp_driver::PrintCapability> {
    driver.print.as_ref().ok_or_else(|| {
        Error::Unsupported(format!(
            "driver {:?} cannot print labels; that is for label printers",
            driver.id
        ))
    })
}

fn draw_label(
    capability: &hwmcp_driver::PrintCapability,
    label: &Label,
    length_mm: Option<u32>,
) -> Result<DrawnLabel> {
    let (length, height) = capability.dots(length_mm)?;
    Ok(DrawnLabel {
        image: hwmcp_label::render(label, length, height)?,
        length_mm: length_mm.unwrap_or(capability.default_length_mm),
        width_mm: capability.head_dots / capability.dots_per_mm,
        copies: 0,
    })
}

/// What the user is asked before a label is printed. The text is what was asked
/// for, quoted, so that nothing in it reads as part of the question.
fn print_question(label: &Label, drawn: &DrawnLabel, copies: u32) -> String {
    let mut question = format!(
        "This prints {copies} label{} of {} x {} mm",
        if copies == 1 { "" } else { "s" },
        drawn.length_mm,
        drawn.width_mm
    );
    if !label.text.trim().is_empty() {
        question.push_str(&format!(" with the text {:?}", label.text.trim()));
    }
    if let Some(code) = label.qr.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        question.push_str(&format!(" and a QR code for {code:?}"));
    }
    question.push('.');
    question
}

fn spectrum_capability(driver: &Driver) -> Result<&hwmcp_driver::SpectrumCapability> {
    driver.spectrum.as_ref().ok_or_else(|| {
        Error::Unsupported(format!(
            "driver {:?} cannot scan a spectrum; that is for spectrum analyzers and scanning receivers",
            driver.id
        ))
    })
}

fn sweep_capability(driver: &Driver) -> Result<&hwmcp_driver::SweepCapability> {
    driver.sweep.as_ref().ok_or_else(|| {
        Error::Unsupported(format!(
            "driver {:?} cannot sweep; sweeps are for network analyzers",
            driver.id
        ))
    })
}

/// The adapter whose protocol a driver speaks, if it is one device's own.
fn adapter_of(driver: &Driver) -> Option<&'static dyn hwmcp_devices::Adapter> {
    match driver.protocol {
        Protocol::Device(name) => hwmcp_devices::speaking(name),
        _ => None,
    }
}

/// Ask an instrument the questions a driver's [identify] section lists.
/// `Ok(None)` means it answered, but not as a device this driver is for.
async fn identify_as(client: &mut ScpiClient, driver: &Driver) -> Result<Option<Identity>> {
    let Some(identify) = &driver.identify else {
        return Ok(None);
    };
    let mut fields = Vec::new();
    for field in identify.fields() {
        if !scpi::is_query(field) {
            fields.push(field.to_string());
            continue;
        }
        match client.query(field).await {
            Ok(answer) => fields.push(answer.lines().next().unwrap_or_default().trim().to_string()),
            Err(Error::Timeout(ms)) => {
                // Silence with a queued error is a refusal: a register this device does not have.
                return match client.drain_errors().await?.is_empty() {
                    true => Err(Error::Timeout(ms)),
                    false => Ok(None),
                };
            }
            Err(e) => return Err(e),
        }
    }
    let identity = Identity {
        manufacturer: fields[0].clone(),
        model: fields[1].clone(),
        serial: fields[2].clone(),
        firmware: fields[3].clone(),
    };
    Ok(driver.matches(&identity).then_some(identity))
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
    // Leave room for a number: the result must pass `validate_alias` (64 characters).
    let base: String = base.trim_matches('-').chars().take(56).collect();
    let base = if base.trim_matches('-').is_empty() {
        "device".to_string()
    } else {
        base.trim_end_matches('-').to_string()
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
    let mut closing = None;
    while let Some(request) = inbox.recv().await {
        // Not an operation, so not part of a transcript.
        if let Request::ShutDown { reply } = request {
            closing = Some(reply);
            break;
        }
        if let Some(recorder) = &recorder {
            recorder.entry(&Entry::Op(request.describe()));
        }
        match request {
            Request::ShutDown { .. } => unreachable!("handled above"),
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
            Request::Spectrum {
                start,
                stop,
                passes,
                reply,
            } => {
                let result = spectrum(&mut client, &driver, start, stop, passes).await;
                finish(&recorder, reply, result, |s| {
                    json!({
                        "bins": s.frequencies.len(),
                        "traces": s.traces.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
                    })
                });
            }
            Request::Sweep {
                start,
                stop,
                points,
                reply,
            } => {
                let result = sweep(&mut client, &driver, start, stop, points).await;
                finish(&recorder, reply, result, |s| {
                    json!({
                        "points": s.frequencies.len(),
                        "parameters": s.parameters.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
                    })
                });
            }
            Request::Raw { command, reply } => {
                let result = raw(&mut client, &command).await;
                finish(&recorder, reply, result, |r| json!(r));
            }
        }
    }
    let mut transport = client.into_transport();
    let result = transport.shut_down().await;
    // Free the port before saying so: the caller may connect again at once.
    drop(transport);
    if let Some(reply) = closing {
        let _ = reply.send(result);
    }
}

async fn measure(client: &mut ScpiClient, query: &str, quantity: &str, unit: &str) -> Result<Reading> {
    let response = client.query_f64(query).await;
    let value = explain_timeout(client, response).await?;
    check_errors(client).await?;
    Ok(Reading::new(quantity, value, unit))
}

async fn invoke(client: &mut ScpiClient, plan: &Plan, settle: bool) -> Result<Option<String>> {
    if plan.block {
        let block = client.query_block(&plan.message, client.timeout()).await;
        let block = explain_timeout(client, block).await?;
        return Ok(Some(block_text(&block)));
    }
    if plan.lines {
        let lines = client.query_lines(&plan.message).await;
        return explain_timeout(client, lines).await.map(Some);
    }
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

/// The most of a block that is handed on as text, in bytes. It goes to a model.
const BLOCK_TEXT_BYTES: usize = 64 * 1024;

/// A block as text, with a note at the end when it is too long to hand on whole.
fn block_text(block: &[u8]) -> String {
    let kept = &block[..block.len().min(BLOCK_TEXT_BYTES)];
    let mut text = hwmcp_core::device_text(&String::from_utf8_lossy(kept));
    if kept.len() < block.len() {
        text.push_str(&format!(
            "\n[cut here: the first {} of {} bytes]",
            kept.len(),
            block.len()
        ));
    }
    text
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

async fn spectrum(
    client: &mut ScpiClient,
    driver: &Driver,
    start: f64,
    stop: f64,
    passes: Option<u32>,
) -> Result<Spectrum> {
    let capability = spectrum_capability(driver)?;
    let query = capability.query(start, stop, passes)?;
    let text = client.query_within(&query, capability.timeout).await;
    let text = explain_timeout(client, text).await?;
    capability.decode(&text)
}

async fn sweep(
    client: &mut ScpiClient,
    driver: &Driver,
    start: f64,
    stop: f64,
    points: Option<u32>,
) -> Result<Sweep> {
    let capability = sweep_capability(driver)?;
    let query = capability.query(start, stop, points)?;
    let text = client.query_within(&query, capability.timeout).await;
    let text = explain_timeout(client, text).await?;
    capability.decode(&text)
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
    fn a_long_block_is_cut_and_says_so() {
        assert_eq!(block_text(b"RS232\nTime,TX,\n"), "RS232\nTime,TX,\n");
        let text = block_text(&vec![b'x'; BLOCK_TEXT_BYTES + 5]);
        assert!(
            text.ends_with("the first 65536 of 65541 bytes]"),
            "{}",
            &text[65530..]
        );
    }

    #[test]
    fn aliases() {
        assert_eq!(unique_alias("SIM-DMM", |_| false), "sim-dmm");
        assert_eq!(
            unique_alias("SIM-DMM", |a| a == "sim-dmm" || a == "sim-dmm-2"),
            "sim-dmm-3"
        );
        assert_eq!(unique_alias("DS1054Z/x", |_| false), "ds1054z-x");
        assert_eq!(unique_alias("//", |_| false), "device");
        // A model name at the length limit, with every shorter alias taken.
        let long = format!("{}…", "M".repeat(64));
        let alias = unique_alias(&long, |a| !a.ends_with("-999"));
        assert!(alias.len() <= 64 && alias.ends_with("-999"), "{alias}");
        validate_alias(&alias).unwrap();
        validate_alias(&unique_alias(&long, |_| false)).unwrap();
        assert!(validate_alias("bench-dmm_1.a").is_ok());
        assert!(validate_alias("bench dmm").is_err());
        assert!(validate_alias("").is_err());
    }
}

//! Device sessions: the frontend-agnostic core API.
//!
//! Every connected device is owned by one actor task that executes requests
//! strictly one at a time, because instruments are sequential machines.
//! Frontends (MCP, CLI, later a GUI) only talk to [`SessionManager`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use hwmcp_core::{DeviceClass, Error, Identity, Reading, Result, SafetyClass, Waveform};
use hwmcp_driver::{Driver, Operation, Plan, Registry, Status};
use hwmcp_protocol::scpi::{self, ScpiClient};
use hwmcp_sim::SimTransport;
use hwmcp_transport::{Address, SerialTransport, TcpTransport, Transport};
use serde::Serialize;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot, Mutex};

/// What the `raw` escape hatch may do. The server cannot classify an arbitrary
/// command string, so writes are the most dangerous thing it can pass on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RawPolicy {
    /// No raw access at all.
    #[default]
    Deny,
    /// Only queries (commands whose header ends in `?`).
    Queries,
    /// Queries and writes.
    All,
}

/// What frontends may do to instruments. Per-device rules and argument
/// limits will extend this in M2.
#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    pub raw: RawPolicy,
    /// Allow commands classed `actuate`: those that energize or switch
    /// something (output enable, source levels, relays).
    pub actuate: bool,
}

impl Policy {
    /// Decide whether a command of the given safety class may run.
    pub fn check(&self, command: &str, safety: SafetyClass) -> Result<()> {
        match safety {
            SafetyClass::Read | SafetyClass::Configure => Ok(()),
            SafetyClass::Actuate if self.actuate => Ok(()),
            SafetyClass::Actuate => Err(Error::PolicyDenied(format!(
                "{command:?} can energize or switch hardware and is disabled; \
                 the operator can enable such commands with --allow-actuate"
            ))),
            SafetyClass::Dangerous => Err(Error::PolicyDenied(format!(
                "{command:?} is classed dangerous (calibration, firmware, protection settings) \
                 and cannot be run through this server"
            ))),
        }
    }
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
        reply: oneshot::Sender<Result<Reading>>,
    },
    Invoke {
        plan: Plan,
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

struct Session {
    info: DeviceInfo,
    driver: Arc<Driver>,
    requests: mpsc::Sender<Request>,
}

pub struct SessionManager {
    registry: Arc<Registry>,
    policy: Policy,
    timeout: Duration,
    sessions: Mutex<HashMap<String, Session>>,
}

impl SessionManager {
    pub fn new(registry: Registry, policy: Policy) -> Self {
        Self {
            registry: Arc::new(registry),
            policy,
            timeout: scpi::DEFAULT_TIMEOUT,
            sessions: Mutex::default(),
        }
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
            Address::Serial { path, baud } => Box::new(SerialTransport::open(path, *baud)?),
            Address::Usbtmc {
                vendor,
                product,
                serial,
            } => Box::new(hwmcp_transport::usb::open(*vendor, *product, serial.as_deref()).await?),
            Address::Sim { model } => Box::new(SimTransport::new(hwmcp_sim::create(model)?)),
        };
        self.attach(&address.to_string(), transport, alias).await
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
        self.attach(address, transport, alias).await
    }

    async fn attach(
        &self,
        address: &str,
        transport: Box<dyn Transport>,
        alias: Option<&str>,
    ) -> Result<DeviceInfo> {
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
        };
        let (requests, inbox) = mpsc::channel(16);
        tokio::spawn(run_actor(client, Arc::clone(&driver), inbox, self.timeout));
        sessions.insert(
            alias,
            Session {
                info: info.clone(),
                driver,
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
        let mut reading = self
            .request(alias, |reply| Request::Measure {
                query,
                quantity,
                unit,
                reply,
            })
            .await?;
        reading.channel = channel;
        Ok(reading)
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
    pub async fn invoke(&self, alias: &str, command: &str, args: &Map<String, Value>) -> Result<Invocation> {
        let driver = self.driver(alias).await?;
        let plan = driver.plan(command, args)?;
        self.policy.check(&plan.command, plan.safety)?;
        let (operation, sent) = (plan.operation, plan.message.clone());
        let response = self
            .request(alias, |reply| Request::Invoke { plan, reply })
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
        let allowed = match self.policy.raw {
            RawPolicy::Deny => false,
            RawPolicy::Queries => scpi::is_query(command) && !command.contains(';'),
            RawPolicy::All => true,
        };
        if !allowed {
            return Err(Error::PolicyDenied(match self.policy.raw {
                RawPolicy::Queries => "raw access is limited to single queries (commands ending in '?'); \
                     the operator can allow writes with --allow-raw all"
                    .into(),
                _ => "raw access is disabled; the operator can enable it with \
                     --allow-raw queries or --allow-raw all"
                    .into(),
            }));
        }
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
) {
    // Binary transfers (waveforms, screenshots) take longer than a text reply.
    let block_timeout = timeout * 6;
    while let Some(request) = inbox.recv().await {
        match request {
            Request::Measure {
                query,
                quantity,
                unit,
                reply,
            } => {
                let _ = reply.send(measure(&mut client, &query, &quantity, &unit).await);
            }
            Request::Invoke { plan, reply } => {
                let _ = reply.send(invoke(&mut client, &plan).await);
            }
            Request::Capture { channel, reply } => {
                let _ = reply.send(capture(&mut client, &driver, channel, block_timeout).await);
            }
            Request::Screenshot { reply } => {
                let _ = reply.send(screenshot(&mut client, &driver, block_timeout).await);
            }
            Request::Raw { command, reply } => {
                let _ = reply.send(raw(&mut client, &command).await);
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

async fn invoke(client: &mut ScpiClient, plan: &Plan) -> Result<Option<String>> {
    if plan.operation == Operation::Get {
        let response = client.query(&plan.message).await;
        return explain_timeout(client, response).await.map(Some);
    }
    client.write(&plan.message).await?;
    if !plan.settle.is_zero() {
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

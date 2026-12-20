//! Device sessions: the frontend-agnostic core API.
//!
//! Every connected device is owned by one actor task that executes requests
//! strictly one at a time, because instruments are sequential machines.
//! Frontends (MCP, CLI, later a GUI) only talk to [`SessionManager`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use hwmcp_core::{DeviceClass, Error, Identity, Reading, Result};
use hwmcp_driver::{Driver, Registry, Status};
use hwmcp_protocol::scpi::{self, ScpiClient};
use hwmcp_sim::SimTransport;
use hwmcp_transport::{Address, TcpTransport, Transport};
use serde::Serialize;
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

#[derive(Debug, Clone, Copy, Default)]
pub struct Policy {
    pub raw: RawPolicy,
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
    /// Quantities accepted by `measure` for this device.
    pub quantities: Vec<String>,
}

enum Request {
    Measure {
        quantity: String,
        reply: oneshot::Sender<Result<Reading>>,
    },
    Raw {
        command: String,
        reply: oneshot::Sender<Result<Option<String>>>,
    },
}

struct Session {
    info: DeviceInfo,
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
            quantities: driver.quantities(),
        };
        let (requests, inbox) = mpsc::channel(16);
        tokio::spawn(run_actor(client, driver, inbox));
        sessions.insert(
            alias,
            Session {
                info: info.clone(),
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
            .ok_or_else(|| Error::NotFound(format!("no connected device named {alias:?}")))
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
        let quantity = quantity.to_string();
        self.request(alias, |reply| Request::Measure { quantity, reply })
            .await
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
            .ok_or_else(|| Error::NotFound(format!("no connected device named {alias:?}")))?;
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

async fn run_actor(mut client: ScpiClient, driver: Arc<Driver>, mut inbox: mpsc::Receiver<Request>) {
    while let Some(request) = inbox.recv().await {
        match request {
            Request::Measure { quantity, reply } => {
                let _ = reply.send(measure(&mut client, &driver, &quantity).await);
            }
            Request::Raw { command, reply } => {
                let _ = reply.send(raw(&mut client, &command).await);
            }
        }
    }
}

async fn measure(client: &mut ScpiClient, driver: &Driver, quantity: &str) -> Result<Reading> {
    let capability = driver.measure(quantity).ok_or_else(|| {
        let available = driver.quantities();
        Error::Unsupported(if available.is_empty() {
            format!("driver {:?} has no measure capability", driver.id)
        } else {
            format!(
                "quantity {quantity:?}; this device supports: {}",
                available.join(", ")
            )
        })
    })?;
    let response = client.query_f64(&capability.query).await;
    let value = explain_timeout(client, response).await?;
    check_errors(client).await?;
    Ok(Reading::new(&capability.quantity, value, &capability.unit))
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

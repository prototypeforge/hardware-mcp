//! Many steps in one call: set, wait and read in a loop, and return one table.
//!
//! A frontend that goes through a model pays for every call with a round trip.
//! A sequence runs here instead, with even spacing. It adds no new way to an
//! instrument: each step is a device command or a measurement like any other,
//! and all of them are validated, checked against the policy and, where that
//! asks for it, confirmed before the first one is sent.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Reading, Result};
use hwmcp_driver::{Operation, Plan};
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::{settle_decision, Confirmer, Decision, Held, Request, SessionManager};

/// The most steps one sequence may run, counting every pass.
pub const MAX_STEPS: usize = 2000;
/// The longest a sequence may take. Its `finally` steps run even after that.
pub const MAX_TIME: Duration = Duration::from_secs(300);
/// The most different commands a user is asked to approve in one question.
const MAX_QUESTIONS: usize = 30;
/// How often a wait looks whether it was cancelled.
const TICK: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq)]
pub enum Step {
    /// A device command. An argument `"$name"` takes the loop's value.
    Command {
        device: String,
        command: String,
        args: Map<String, Value>,
    },
    Measure {
        device: String,
        quantity: String,
        channel: Option<u32>,
    },
    Wait(Duration),
}

#[derive(Debug, Clone, Default)]
pub struct Sequence {
    /// Run once before the loop.
    pub first: Vec<Step>,
    /// Run on every pass; what they read becomes a row of the table.
    pub steps: Vec<Step>,
    /// Run once at the end, also after a failure or a cancellation.
    pub finally: Vec<Step>,
    /// The loop's variable and its values, one pass each.
    pub vary: Option<(String, Vec<Value>)>,
    /// How many times to go through all values; 0 counts as 1.
    pub repeat: usize,
    /// Begin a pass this often. A pass that takes longer delays the next.
    pub every: Option<Duration>,
}

/// What a sequence read: a row for each pass, a column for each reading.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Table {
    /// With the unit in brackets where there is one.
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub seconds: f64,
    /// Why it ended early. The rows up to there are valid; the last can be short.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// `finally` steps that failed, so the instrument may not be as intended.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub finally_failed: Vec<String>,
}

/// A step that passed every check, rendered for the wire.
enum Ready {
    Command {
        device: String,
        plan: Plan,
        args: Map<String, Value>,
    },
    Measure {
        device: String,
        query: String,
        quantity: String,
        unit: String,
        channel: Option<u32>,
    },
    Wait(Duration),
}

type Devices = BTreeMap<String, Held>;

impl Step {
    fn device(&self) -> Option<&str> {
        match self {
            Self::Command { device, .. } | Self::Measure { device, .. } => Some(device),
            Self::Wait(_) => None,
        }
    }

    fn name(&self) -> String {
        match self {
            Self::Command { command, .. } => command.clone(),
            Self::Measure { quantity, .. } => format!("measure {quantity}"),
            Self::Wait(_) => "wait".into(),
        }
    }

    fn prepare(&self, devices: &Devices, loop_value: Option<(&str, &Value)>) -> Result<Ready> {
        Ok(match self {
            Self::Wait(time) => Ready::Wait(*time),
            Self::Command {
                device,
                command,
                args,
            } => {
                let mut args = args.clone();
                if let Some((name, value)) = loop_value {
                    for arg in args.values_mut() {
                        if arg.as_str().and_then(|a| a.strip_prefix('$')) == Some(name) {
                            *arg = value.clone();
                        }
                    }
                }
                Ready::Command {
                    device: device.clone(),
                    plan: devices[device].driver.plan(command, &args)?,
                    args,
                }
            }
            Self::Measure {
                device,
                quantity,
                channel,
            } => {
                let (measure, query) = devices[device].driver.measure_query(quantity, *channel)?;
                Ready::Measure {
                    device: device.clone(),
                    query,
                    quantity: measure.quantity.clone(),
                    unit: measure.unit.clone(),
                    channel: *channel,
                }
            }
        })
    }
}

impl Ready {
    fn reads(&self) -> bool {
        match self {
            Self::Command { plan, .. } => plan.operation == Operation::Get,
            Self::Measure { .. } => true,
            Self::Wait(_) => false,
        }
    }

    /// The least time it takes.
    fn takes(&self) -> Duration {
        match self {
            Self::Command { plan, .. } => plan.settle,
            Self::Measure { .. } => Duration::ZERO,
            Self::Wait(time) => *time,
        }
    }
}

/// Say which step an error is about, keeping what kind of error it is.
fn at(error: Error, place: &str) -> Error {
    let text = |why: String| format!("{place}: {why}; nothing was sent");
    match error {
        Error::PolicyDenied(why) => Error::PolicyDenied(text(why)),
        Error::NotFound(why) => Error::NotFound(text(why)),
        Error::Unsupported(why) => Error::Unsupported(text(why)),
        other => Error::Unsupported(text(other.to_string())),
    }
}

/// A reading as a table shows it, and its unit.
fn cell(value: Value) -> (Value, String) {
    match value {
        Value::Object(fields) if fields.contains_key("unit") => {
            let unit = fields["unit"].as_str().unwrap_or_default().to_string();
            if fields.get("overload") == Some(&Value::Bool(true)) {
                return (json!("overload"), unit);
            }
            (fields.get("value").cloned().unwrap_or(Value::Null), unit)
        }
        other => (other, String::new()),
    }
}

impl Sequence {
    fn passes(&self) -> Vec<Option<(&str, &Value)>> {
        let once: Vec<Option<(&str, &Value)>> = match &self.vary {
            Some((name, values)) => values.iter().map(|v| Some((name.as_str(), v))).collect(),
            None => vec![None],
        };
        let repeat = self.repeat.max(1);
        once.iter()
            .copied()
            .cycle()
            .take(once.len().saturating_mul(repeat))
            .collect()
    }

    fn check_size(&self) -> Result<()> {
        let bad = |why: String| Err(Error::Unsupported(why));
        if self.steps.is_empty() {
            return bad("a sequence needs at least one entry in `steps`".into());
        }
        let values = self.vary.as_ref().map_or(1, |(_, values)| values.len());
        if values == 0 {
            return bad("the loop has no values".into());
        }
        let total = values
            .saturating_mul(self.repeat.max(1))
            .saturating_mul(self.steps.len())
            .saturating_add(self.first.len() + self.finally.len());
        if total > MAX_STEPS {
            return bad(format!(
                "this sequence has {total} steps and {MAX_STEPS} is the most; use fewer values or passes"
            ));
        }
        Ok(())
    }

    /// The names of the columns, without units.
    fn columns(&self, pass: &[Ready], several_devices: bool) -> Vec<String> {
        let mut columns: Vec<String> = Vec::new();
        if let Some((name, _)) = &self.vary {
            columns.push(name.clone());
        }
        if self.every.is_some() || self.vary.is_none() {
            columns.push("time (s)".into());
        }
        for ready in pass.iter().filter(|r| r.reads()) {
            let (device, mut name) = match ready {
                Ready::Command { device, plan, .. } => (device, plan.command.clone()),
                Ready::Measure {
                    device,
                    quantity,
                    channel,
                    ..
                } => (
                    device,
                    channel.map_or(quantity.clone(), |c| format!("{quantity} ch{c}")),
                ),
                Ready::Wait(_) => continue,
            };
            if several_devices {
                name = format!("{device} {name}");
            }
            let same = columns
                .iter()
                .filter(|c| **c == name || c.starts_with(&format!("{name} #")))
                .count();
            columns.push(if same == 0 {
                name
            } else {
                format!("{name} #{}", same + 1)
            });
        }
        columns
    }
}

impl SessionManager {
    /// Run a sequence. An `Err` means that nothing was sent; once something was,
    /// what went wrong is in [`Table::stopped`]. `cancelled` is asked between
    /// steps and during waits, and never interrupts a command.
    pub async fn sequence(
        &self,
        sequence: &Sequence,
        confirmer: Option<&dyn Confirmer>,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Result<Table> {
        sequence.check_size()?;
        let parts = [&sequence.first, &sequence.steps, &sequence.finally];
        let mut devices = Devices::new();
        for alias in parts.iter().flat_map(|p| p.iter()).filter_map(Step::device) {
            if !devices.contains_key(alias) {
                devices.insert(alias.to_string(), self.session(alias).await?);
            }
        }
        let Some(alias) = sequence.steps.iter().find_map(Step::device).map(str::to_string) else {
            return Err(Error::Unsupported(
                "a sequence needs a command or a measurement in `steps`".into(),
            ));
        };
        let passes = sequence.passes();
        let request = json!({ "passes": passes.len(), "steps": sequence.steps.iter().map(Step::name).collect::<Vec<_>>() });
        let summary = |t: &Table| match &t.stopped {
            Some(why) => format!("{} rows, then stopped: {why}", t.rows.len()),
            None => format!("{} rows", t.rows.len()),
        };
        let work = async {
            let once = |steps: &[Step], part: &str| -> Result<Vec<Ready>> {
                steps
                    .iter()
                    .enumerate()
                    .map(|(i, step)| {
                        let place = format!("`{part}` step {} ({})", i + 1, step.name());
                        let ready = step.prepare(&devices, None).map_err(|e| at(e, &place))?;
                        if ready.reads() {
                            return Err(at(
                                Error::Unsupported(
                                    "only `steps` can read, since only they fill the table".into(),
                                ),
                                &place,
                            ));
                        }
                        Ok(ready)
                    })
                    .collect()
            };
            let first = once(&sequence.first, "first")?;
            let finally = once(&sequence.finally, "finally")?;
            let mut table = Vec::with_capacity(passes.len());
            for value in &passes {
                let pass = sequence.steps.iter().enumerate().map(|(i, step)| {
                    step.prepare(&devices, *value).map_err(|e| {
                        let with = value.map_or(String::new(), |(name, v)| format!(" with {name} = {v}"));
                        at(e, &format!("step {} ({}){with}", i + 1, step.name()))
                    })
                });
                table.push(pass.collect::<Result<Vec<Ready>>>()?);
            }
            let least: Duration = first.iter().chain(table.iter().flatten()).map(Ready::takes).sum();
            let least = least.max(sequence.every.unwrap_or_default() * (passes.len() as u32 - 1));
            if least > MAX_TIME {
                return Err(Error::Unsupported(format!(
                    "this sequence would wait for {} s and may take {} s; split it up. Nothing was sent",
                    least.as_secs(),
                    MAX_TIME.as_secs()
                )));
            }
            let all = first.iter().chain(table.iter().flatten()).chain(&finally);
            permit(&devices, all, confirmer).await?;
            Ok(self
                .run(sequence, &devices, &first, &passes, &table, &finally, cancelled)
                .await)
        };
        self.observe(&alias, "sequence", request, summary, work).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        &self,
        sequence: &Sequence,
        devices: &Devices,
        first: &[Ready],
        passes: &[Option<(&str, &Value)>],
        table: &[Vec<Ready>],
        finally: &[Ready],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> Table {
        let started = Instant::now();
        let mut out = Table {
            columns: sequence.columns(&table[0], devices.len() > 1),
            rows: Vec::with_capacity(passes.len()),
            seconds: 0.0,
            stopped: None,
            finally_failed: Vec::new(),
        };
        let pause = |time: Duration| async move {
            let until = Instant::now() + time;
            while !cancelled() {
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                tokio::time::sleep(left.min(TICK)).await;
            }
        };
        let halt = || {
            if cancelled() {
                Some("cancelled".to_string())
            } else if started.elapsed() > MAX_TIME {
                Some(format!("it took longer than {} s", MAX_TIME.as_secs()))
            } else {
                None
            }
        };
        let work = async {
            for (index, ready) in first.iter().enumerate() {
                if let Some(why) = halt() {
                    return Err(why);
                }
                match ready {
                    Ready::Wait(time) => pause(*time).await,
                    ready => {
                        self.step(devices, ready)
                            .await
                            .map_err(|e| format!("`first` step {}: {e}", index + 1))?;
                    }
                }
            }
            let looping = Instant::now();
            let mut units: Vec<Option<String>> = Vec::new();
            for (index, (value, pass)) in passes.iter().zip(table).enumerate() {
                if let Some(every) = sequence.every {
                    pause((every * index as u32).saturating_sub(looping.elapsed())).await;
                }
                let mut row = Vec::with_capacity(out.columns.len());
                if let Some((_, value)) = value {
                    row.push((*value).clone());
                }
                if sequence.every.is_some() || value.is_none() {
                    row.push(json!((looping.elapsed().as_secs_f64() * 1000.0).round() / 1000.0));
                }
                let before = row.len();
                units.resize(out.columns.len(), None);
                let mut failed = None;
                for (step, ready) in pass.iter().enumerate() {
                    if let Some(why) = halt() {
                        failed = Some(why);
                        break;
                    }
                    if let Ready::Wait(time) = ready {
                        pause(*time).await;
                        continue;
                    }
                    match self.step(devices, ready).await {
                        Err(e) => {
                            failed = Some(format!("pass {}, step {}: {e}", index + 1, step + 1));
                            break;
                        }
                        Ok(None) => {}
                        Ok(Some((value, unit))) => {
                            let column = row.len();
                            // The unit goes into the heading once; a reading in another says so itself.
                            let known = units[column].get_or_insert_with(|| {
                                if !unit.is_empty() {
                                    out.columns[column] += &format!(" ({unit})");
                                }
                                unit.clone()
                            });
                            row.push(if *known == unit || value.is_string() {
                                value
                            } else {
                                json!(format!("{value} {unit}"))
                            });
                        }
                    }
                }
                if failed.is_none() || row.len() > before {
                    out.rows.push(row);
                }
                if let Some(why) = failed {
                    return Err(why);
                }
            }
            Ok(())
        };
        let ended = work.await;
        out.stopped = ended.err();
        for (index, ready) in finally.iter().enumerate() {
            match ready {
                // Not cut short: it may be there for the instrument's sake.
                Ready::Wait(time) => tokio::time::sleep(*time).await,
                ready => {
                    if let Err(e) = self.step(devices, ready).await {
                        out.finally_failed.push(format!("step {}: {e}", index + 1));
                    }
                }
            }
        }
        out.seconds = (started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        out
    }

    /// Send one step to the session it was checked for, whatever its alias names now.
    async fn step(&self, devices: &Devices, ready: &Ready) -> Result<Option<(Value, String)>> {
        match ready {
            Ready::Wait(_) => Ok(None),
            Ready::Command { device, plan, args } => {
                let held = &devices[device];
                let work = async {
                    let (plan, args) = (plan.clone(), args.clone());
                    self.request_on(held, |reply| Request::Invoke { plan, args, reply })
                        .await
                };
                if plan.operation == Operation::Get {
                    let text = work.await?.unwrap_or_default();
                    return Ok(Some(cell(held.driver.parse_response(&plan.command, &text)?)));
                }
                // What changes an instrument is in the event feed one by one; readings are not,
                // or a long sequence would push everything else out of it.
                let request = json!({ "command": plan.command, "args": args });
                let summary = |_: &Option<String>| format!("sent {}", plan.message);
                self.observe(&held.info.alias, "invoke", request, summary, work)
                    .await
                    .map(|_| None)
            }
            Ready::Measure {
                device,
                query,
                quantity,
                unit,
                channel,
            } => {
                let held = &devices[device];
                let (query, quantity, unit, channel) =
                    (query.clone(), quantity.clone(), unit.clone(), *channel);
                let reading: Reading = self
                    .request_on(held, |reply| Request::Measure {
                        query,
                        quantity,
                        unit,
                        channel,
                        reply,
                    })
                    .await?;
                let value = if reading.overload {
                    json!("overload")
                } else {
                    json!(reading.value)
                };
                Ok(Some((value, reading.unit)))
            }
        }
    }
}

/// Check every command against its device's policy, and ask once for each device
/// about all that needs the user's approval.
async fn permit<'a>(
    devices: &Devices,
    steps: impl Iterator<Item = &'a Ready>,
    confirmer: Option<&dyn Confirmer>,
) -> Result<()> {
    let mut seen = BTreeSet::new();
    let mut questions: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for ready in steps {
        let Ready::Command { device, plan, .. } = ready else {
            continue;
        };
        match devices[device].policy.check(plan) {
            Ok(Decision::Allow) => {}
            Ok(Decision::Confirm(_)) => {
                if seen.insert((device.as_str(), plan.message.as_str())) {
                    questions.entry(device).or_default().push(&plan.message);
                }
            }
            Err(e) => return Err(at(e, &format!("{:?}", plan.message))),
        }
    }
    for (device, messages) in questions {
        if messages.len() > MAX_QUESTIONS {
            return Err(Error::PolicyDenied(format!(
                "this sequence has {} different commands for the user to approve on {device:?} and \
                 {MAX_QUESTIONS} is the most; use fewer values. Nothing was sent",
                messages.len()
            )));
        }
        let question = format!(
            "A sequence can energize or switch hardware. It will send, some of them more than once: {}",
            messages.join("; ")
        );
        settle_decision(Decision::Confirm(question), confirmer, &devices[device].info).await?;
    }
    Ok(())
}

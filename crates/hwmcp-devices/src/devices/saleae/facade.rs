//! Saleae logic analyzers, through the automation server of Saleae's own
//! Logic 2 software on this computer (gRPC on port 10430). Nothing here talks
//! to the USB device: Logic 2 does, and hands captures over as files.
//!
//! Like the other adapters this is a text façade: [`Command`] is its dialect,
//! and only the driver descriptor speaks it. Channels are numbered from 0, as
//! printed on the devices. On a Logic MSO, digital channel `4 * port + n` is
//! input `n` of the probe on instrument port `port`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use super::export::{self, Data};
use super::grpc::Grpc;
use super::proto::{
    self, capture_mode, device_configuration, export_channels, mso_channel, mso_instrument, mso_trigger,
    setting, DeviceType,
};
use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};

/// The longest capture made in one command, and the longest wait for a trigger.
const MAX_SECONDS: f64 = 60.0;
/// What Logic 2 may take on top of the capture itself: arming, stopping, saving.
const OVERHEAD: Duration = Duration::from_secs(30);
/// Exports and decoding work through the whole capture.
const EXPORT_PATIENCE: Duration = Duration::from_secs(120);
/// The most transitions, points or decoded rows in one answer.
const MAX_ITEMS: usize = 2000;
const PROBE_INPUTS: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Edge {
    Rising,
    Falling,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Trigger {
    Edge(Edge),
    /// A pulse between `min` and `max` seconds long.
    Pulse {
        high: bool,
        min: f64,
        max: f64,
    },
    /// A scope channel crossing `volts` (Logic MSO).
    Level {
        edge: Edge,
        volts: f64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Triggered {
    pub trigger: Trigger,
    pub channel: u32,
    pub before: f64,
    pub after: f64,
    pub wait: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decode {
    I2c {
        sda: u32,
        scl: u32,
    },
    Spi {
        clock: u32,
        mosi: Option<u32>,
        miso: Option<u32>,
        enable: Option<u32>,
        mode: u32,
        bits: u32,
    },
    Serial {
        channel: u32,
        baud: u32,
        bits: u32,
        parity: char,
        inverted: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScopeInput {
    pub range: f64,
    pub offset: f64,
    pub probe: f64,
    pub ac: bool,
}

impl Default for ScopeInput {
    fn default() -> Self {
        Self {
            range: 10.0,
            offset: 0.0,
            probe: 10.0,
            ac: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Serial,
    Version,
    Status,
    Devices,
    Digital(Option<String>),
    Analog(Option<String>),
    DigitalRate(Option<u32>),
    AnalogRate(Option<u32>),
    Threshold(Option<f64>),
    Buffer(Option<u32>),
    Glitch(u32, f64),
    Scope(u32, ScopeInput),
    Timed(f64),
    Triggered(Triggered),
    Start,
    Stop,
    Discard,
    EdgeStats(u32),
    EdgeList {
        channel: u32,
        from: u64,
        count: usize,
    },
    WaveStats(u32),
    WaveData {
        channel: u32,
        start: f64,
        stop: f64,
        points: usize,
    },
    Decode {
        what: Decode,
        from: u64,
        count: usize,
    },
    Watch(Option<u32>),
    Window(Option<f64>),
    Frequency,
    Duty,
    Voltage,
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let text = text.trim();
        let (head, rest) = text.split_once(' ').unwrap_or((text, ""));
        let rest = rest.trim();
        // A quoted argument is one list of channels, commas included.
        let args: Vec<&str> = if rest.starts_with('"') {
            vec![rest]
        } else {
            rest.split(',').map(str::trim).filter(|a| !a.is_empty()).collect()
        };
        let bad = || format!("{text:?} is not a command of the Saleae adapter");
        let int = |i: usize| args[i].parse::<u32>().map_err(|_| bad());
        let real = |i: usize| {
            args[i]
                .parse::<f64>()
                .ok()
                .filter(|v| v.is_finite())
                .ok_or_else(bad)
        };
        let optional = |i: usize| {
            if args[i] == "-1" {
                Ok(None)
            } else {
                int(i).map(Some)
            }
        };
        let count = |i: usize| match int(i)? as usize {
            n if (1..=MAX_ITEMS).contains(&n) => Ok(n),
            _ => Err(format!("one answer holds 1 to {MAX_ITEMS} items")),
        };
        let list = |i: usize| args[i].trim_matches('"').to_string();
        let edge = |i: usize| match args[i] {
            "RISING" => Ok(Edge::Rising),
            "FALLING" => Ok(Edge::Falling),
            _ => Err(bad()),
        };
        let triggered = |trigger, first: usize| -> std::result::Result<Self, String> {
            let t = Triggered {
                trigger,
                channel: int(1)?,
                before: real(first)?,
                after: real(first + 1)?,
                wait: real(first + 2)?,
            };
            if t.before < 0.0
                || t.after <= 0.0
                || t.wait <= 0.0
                || t.after > MAX_SECONDS
                || t.wait > MAX_SECONDS
            {
                return Err(format!(
                    "trigger times must be positive and at most {MAX_SECONDS} s"
                ));
            }
            Ok(Self::Triggered(t))
        };
        Ok(match (head, args.len()) {
            ("MODEL?", 0) => Self::Model,
            ("SN?", 0) => Self::Serial,
            ("VERS?", 0) => Self::Version,
            ("STATUS?", 0) => Self::Status,
            ("DEVICES?", 0) => Self::Devices,
            ("DIG?", 0) => Self::Digital(None),
            ("DIG", 1) => Self::Digital(Some(list(0))),
            ("ANA?", 0) => Self::Analog(None),
            ("ANA", 1) => Self::Analog(Some(list(0))),
            ("RATE:DIG?", 0) => Self::DigitalRate(None),
            ("RATE:DIG", 1) => Self::DigitalRate(Some(int(0)?)),
            ("RATE:ANA?", 0) => Self::AnalogRate(None),
            ("RATE:ANA", 1) => Self::AnalogRate(Some(int(0)?)),
            ("THR?", 0) => Self::Threshold(None),
            ("THR", 1) => Self::Threshold(Some(real(0)?)),
            ("BUF?", 0) => Self::Buffer(None),
            ("BUF", 1) => Self::Buffer(Some(int(0)?)),
            ("GLIT", 2) => Self::Glitch(int(0)?, real(1)?),
            ("SCOP", 5) => Self::Scope(
                int(0)?,
                ScopeInput {
                    range: real(1)?,
                    offset: real(2)?,
                    probe: real(3)?,
                    ac: match args[4] {
                        "AC" => true,
                        "DC" => false,
                        _ => return Err(bad()),
                    },
                },
            ),
            ("CAP:TIME?", 1) => match real(0)? {
                s if s > 0.0 && s <= MAX_SECONDS => Self::Timed(s),
                _ => {
                    return Err(format!(
                        "a timed capture takes up to {MAX_SECONDS} s; use capture.start for longer"
                    ))
                }
            },
            ("CAP:EDGE?", 5) => triggered(Trigger::Edge(edge(0)?), 2)?,
            ("CAP:PULS?", 7) => {
                let (min, max) = (real(2)?, real(3)?);
                if !(0.0 <= min && min < max) {
                    return Err("a pulse trigger needs 0 <= min < max".into());
                }
                let high = match args[0] {
                    "HIGH" => true,
                    "LOW" => false,
                    _ => return Err(bad()),
                };
                triggered(Trigger::Pulse { high, min, max }, 4)?
            }
            ("CAP:LEV?", 6) => triggered(
                Trigger::Level {
                    edge: edge(0)?,
                    volts: real(2)?,
                },
                3,
            )?,
            ("CAP:START", 0) => Self::Start,
            ("CAP:STOP?", 0) => Self::Stop,
            ("CAP:DISC", 0) => Self::Discard,
            ("EDGE:STAT?", 1) => Self::EdgeStats(int(0)?),
            ("EDGE:LIST?", 3) => Self::EdgeList {
                channel: int(0)?,
                from: int(1)?.into(),
                count: count(2)?,
            },
            ("WAVE:STAT?", 1) => Self::WaveStats(int(0)?),
            ("WAVE:DATA?", 4) => Self::WaveData {
                channel: int(0)?,
                start: real(1)?,
                stop: real(2)?,
                points: count(3)?,
            },
            ("DEC:I2C?", 4) => Self::Decode {
                what: Decode::I2c {
                    sda: int(0)?,
                    scl: int(1)?,
                },
                from: int(2)?.into(),
                count: count(3)?,
            },
            ("DEC:SPI?", 8) => Self::Decode {
                what: Decode::Spi {
                    clock: int(0)?,
                    mosi: optional(1)?,
                    miso: optional(2)?,
                    enable: optional(3)?,
                    mode: int(4).ok().filter(|m| *m < 4).ok_or_else(bad)?,
                    bits: int(5).ok().filter(|b| (1..=64).contains(b)).ok_or_else(bad)?,
                },
                from: int(6)?.into(),
                count: count(7)?,
            },
            ("DEC:SER?", 7) => Self::Decode {
                what: Decode::Serial {
                    channel: int(0)?,
                    baud: int(1)?,
                    bits: int(2).ok().filter(|b| (1..=64).contains(b)).ok_or_else(bad)?,
                    parity: match args[3] {
                        "NONE" => 'N',
                        "EVEN" => 'E',
                        "ODD" => 'O',
                        _ => return Err(bad()),
                    },
                    inverted: match args[4] {
                        "1" | "ON" => true,
                        "0" | "OFF" => false,
                        _ => return Err(bad()),
                    },
                },
                from: int(5)?.into(),
                count: count(6)?,
            },
            ("WATCH?", 0) => Self::Watch(None),
            ("WATCH", 1) => Self::Watch(Some(int(0)?)),
            ("WIND?", 0) => Self::Window(None),
            ("WIND", 1) => match real(0)? {
                s if (0.001..=5.0).contains(&s) => Self::Window(Some(s)),
                _ => return Err("the measuring window is 1 ms to 5 s".into()),
            },
            ("MEAS:FREQ?", 0) => Self::Frequency,
            ("MEAS:DUTY?", 0) => Self::Duty,
            ("MEAS:VOLT?", 0) => Self::Voltage,
            _ => return Err(bad()),
        })
    }
}

/// Whether a descriptor may send `command`.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// What differs between the models.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Model {
    name: &'static str,
    digital: u32,
    analog: u32,
    /// Has a selectable logic threshold.
    pro: bool,
    mso: bool,
}

fn model(kind: DeviceType) -> Result<Model> {
    let m = |name, digital, analog, pro, mso| {
        Ok(Model {
            name,
            digital,
            analog,
            pro,
            mso,
        })
    };
    let too_old = |name: &str| {
        Err(Error::Unsupported(format!(
            "Saleae's automation API does not support the {name}; it covers Logic 8, Logic Pro 8, \
             Logic Pro 16 and Logic MSO"
        )))
    };
    match kind {
        DeviceType::Logic8 => m("Logic 8", 8, 8, false, false),
        DeviceType::LogicPro8 => m("Logic Pro 8", 8, 8, true, false),
        DeviceType::LogicPro16 => m("Logic Pro 16", 16, 16, true, false),
        DeviceType::LogicMso => m("Logic MSO", 20, 4, false, true),
        DeviceType::Logic => too_old("original Logic"),
        DeviceType::Logic4 => too_old("Logic 4"),
        DeviceType::Logic16 => too_old("original Logic 16"),
        DeviceType::Unspecified => Err(Error::Unsupported(
            "Logic 2 lists a device of a type this adapter does not know".into(),
        )),
    }
}

fn describe(device: &proto::Device) -> String {
    let name = model(device.device_type()).map_or("unsupported model", |m| m.name);
    let demo = if device.is_simulation {
        ", simulated by Logic 2"
    } else {
        ""
    };
    format!("{} ({name}{demo})", device.device_id)
}

/// The device to use: the one with `id`, or else the only real one.
fn choose(devices: Vec<proto::Device>, id: Option<&str>) -> Result<proto::Device> {
    let list = |devices: &[proto::Device]| devices.iter().map(describe).collect::<Vec<_>>().join(", ");
    if let Some(id) = id {
        let known = list(&devices);
        return devices
            .into_iter()
            .find(|d| d.device_id.eq_ignore_ascii_case(id))
            .ok_or_else(|| Error::NotFound(format!("Logic 2 has no device {id}; it lists: {known}")));
    }
    let (demo, mut real): (Vec<_>, Vec<_>) = devices.into_iter().partition(|d| d.is_simulation);
    match real.len() {
        1 => Ok(real.remove(0)),
        0 => Err(Error::NotFound(format!(
            "Logic 2 is running but has no analyzer connected{}",
            if demo.is_empty() {
                String::new()
            } else {
                format!(
                    "; to try its simulated ones, name one in the address: {}",
                    list(&demo)
                )
            }
        ))),
        _ => Err(Error::Unsupported(format!(
            "several analyzers are connected; name one, as in saleae://{}: {}",
            real[0].device_id,
            list(&real)
        ))),
    }
}

/// `"0-3, 6"` as channel numbers; empty for none.
fn channel_list(text: &str, count: u32, what: &str) -> Result<BTreeSet<u32>> {
    let bad = || {
        Error::Unsupported(format!(
            "{text:?} is not a list of {what} channels: write \"0-3,6\", with numbers from 0 to {}, or \
             \"none\"",
            count.saturating_sub(1)
        ))
    };
    if text.trim().is_empty() || text.trim().eq_ignore_ascii_case("none") {
        return Ok(BTreeSet::new());
    }
    let mut channels = BTreeSet::new();
    for part in text.split(',') {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let number = |t: &str| {
            t.trim()
                .parse::<u32>()
                .ok()
                .filter(|n| *n < count)
                .ok_or_else(bad)
        };
        let (first, last) = (number(first)?, number(last)?);
        if first > last {
            return Err(bad());
        }
        channels.extend(first..=last);
    }
    Ok(channels)
}

fn join(channels: &BTreeSet<u32>) -> String {
    if channels.is_empty() {
        return "none".into();
    }
    channels.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

/// A directory only this user can enter, for the files Logic 2 hands over. Removed when dropped.
struct Handover(PathBuf);

impl Handover {
    fn new() -> Result<Self> {
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!(
            "hardware-mcp-saleae-{}-{nanos:x}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        #[allow(unused_mut)]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        // Fails if anything has that name already, a planted link included.
        builder
            .create(&path)
            .map_err(|e| Error::Transport(format!("cannot create {}: {e}", path.display())))?;
        Ok(Self(path))
    }

    fn text(&self) -> Result<String> {
        path_text(&self.0)
    }

    /// The one file Logic 2 put here. Its name depends on the channel's, so it is not guessed.
    fn only_file(&self) -> Result<PathBuf> {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&self.0)
            .map_err(|e| Error::Transport(format!("cannot read {}: {e}", self.0.display())))?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|t| t.is_file()))
            .map(|entry| entry.path())
            .collect();
        match files.len() {
            1 => Ok(files.remove(0)),
            n => Err(Error::Protocol(format!(
                "Logic 2 exported {n} files where one was expected; it must run on this computer, as this user"
            ))),
        }
    }
}

impl Drop for Handover {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn path_text(path: &Path) -> Result<String> {
    path.to_str()
        .map(String::from)
        .ok_or_else(|| Error::Transport(format!("{} is not a plain path", path.display())))
}

async fn off_worker<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Transport(format!("reading the export failed: {e}")))?
}

#[derive(Debug, Clone)]
struct Setup {
    digital: BTreeSet<u32>,
    analog: BTreeSet<u32>,
    digital_rate: u32,
    analog_rate: u32,
    threshold: f64,
    buffer_mb: u32,
    glitch: BTreeMap<u32, f64>,
    scope: BTreeMap<u32, ScopeInput>,
}

struct Capture {
    id: u64,
    running: bool,
    digital: BTreeSet<u32>,
    analog: BTreeSet<u32>,
    /// The channel read last, so that paging through it exports once.
    cached: Option<(bool, u32, std::sync::Arc<Data>)>,
}

pub struct Facade {
    grpc: Grpc,
    patience: Duration,
    model: Model,
    device: proto::Device,
    version: String,
    setup: Setup,
    watch: u32,
    window: f64,
    capture: Option<Capture>,
    responses: VecDeque<String>,
}

impl Facade {
    /// Greet the automation server and pick a device.
    pub async fn connect(stream: BoxStream, id: Option<&str>, patience: Duration) -> Result<Self> {
        let mut grpc = Grpc::connect(stream, patience).await?;
        let info: proto::GetAppInfoReply = grpc.call("GetAppInfo", &proto::Empty {}, patience).await?;
        let info = info
            .app_info
            .ok_or_else(|| Error::Protocol("Logic 2 did not say which version it is".into()))?;
        let api = info.api_version.unwrap_or_default();
        if api.major != proto::MAJOR {
            return Err(Error::Unsupported(format!(
                "Logic 2 speaks version {}.{} of its automation API and this adapter {}.x",
                api.major,
                api.minor,
                proto::MAJOR
            )));
        }
        let request = proto::GetDevicesRequest {
            include_simulation_devices: true,
        };
        let devices: proto::GetDevicesReply = grpc.call("GetDevices", &request, patience).await?;
        let device = choose(devices.devices, id)?;
        let model = model(device.device_type())?;
        if model.mso && api.minor < proto::MSO_MINOR {
            return Err(Error::Unsupported(
                "this version of Saleae's software is too old for the Logic MSO".into(),
            ));
        }
        let probes: BTreeSet<u32> = device
            .mso_device_info
            .iter()
            .flat_map(|m| &m.connected_instruments)
            .flat_map(|i| {
                (0..PROBE_INPUTS).map(|n| i.port_index.saturating_mul(PROBE_INPUTS).saturating_add(n))
            })
            .filter(|n| *n < model.digital)
            .collect();
        let digital = if model.mso {
            probes
        } else {
            (0..model.digital.min(8)).collect()
        };
        let analog = if digital.is_empty() {
            [0].into()
        } else {
            BTreeSet::new()
        };
        Ok(Self {
            grpc,
            patience,
            model,
            version: hwmcp_core::short_device_text(&info.application_version, 40),
            device,
            setup: Setup {
                digital,
                analog,
                digital_rate: 10_000_000,
                analog_rate: if model.mso { 2_500_000 } else { 125_000 },
                threshold: if model.mso { 1.65 } else { 3.3 },
                buffer_mb: 0,
                glitch: BTreeMap::new(),
                scope: BTreeMap::new(),
            },
            watch: 0,
            window: 0.1,
            capture: None,
            responses: VecDeque::new(),
        })
    }

    fn differential(&self, port: u32) -> bool {
        self.device
            .mso_device_info
            .iter()
            .flat_map(|m| &m.connected_instruments)
            .any(|i| i.port_index == port && i.instrument_type == 2)
    }

    fn check_channel(&self, channel: u32, analog: bool) -> Result<()> {
        let (count, what) = if analog {
            (self.model.analog, "analog")
        } else {
            (self.model.digital, "digital")
        };
        if channel < count {
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "the {} has {what} channels 0 to {}, not {channel}",
            self.model.name,
            count - 1
        )))
    }

    fn device_configuration(
        &self,
        digital: &BTreeSet<u32>,
        analog: &BTreeSet<u32>,
    ) -> device_configuration::Device {
        let s = &self.setup;
        let glitch = |channel: &u32| s.glitch.get(channel).copied().unwrap_or(0.0);
        if !self.model.mso {
            return device_configuration::Device::Logic(proto::LogicDeviceConfiguration {
                logic_channels: Some(proto::LogicChannels {
                    digital_channels: digital.iter().copied().collect(),
                    analog_channels: analog.iter().copied().collect(),
                }),
                digital_sample_rate: if digital.is_empty() { 0 } else { s.digital_rate },
                analog_sample_rate: if analog.is_empty() { 0 } else { s.analog_rate },
                digital_threshold_volts: if self.model.pro && !digital.is_empty() {
                    s.threshold
                } else {
                    0.0
                },
                glitch_filters: digital
                    .iter()
                    .filter(|c| glitch(c) > 0.0)
                    .map(|&c| proto::GlitchFilterEntry {
                        channel_index: c,
                        pulse_width_seconds: glitch(&c),
                    })
                    .collect(),
            });
        }
        let oscilloscope = (!analog.is_empty()).then(|| proto::MsoOscilloscope {
            analog_channels: analog
                .iter()
                .map(|&index| {
                    let input = s.scope.get(&index).copied().unwrap_or_default();
                    proto::MsoAnalogChannel {
                        index,
                        voltage_range: input.range,
                        voltage_offset: input.offset,
                        probe_attenuation: input.probe,
                        coupling: if input.ac { 2 } else { 1 },
                        bandwidth_limit: 1,
                    }
                })
                .collect(),
            derived_digital_channels: Vec::new(),
            analog_sample_rate: s.analog_rate,
        });
        let ports: BTreeSet<u32> = digital.iter().map(|c| c / PROBE_INPUTS).collect();
        let instruments = ports
            .into_iter()
            .map(|port| {
                let inputs = digital.iter().filter(|c| *c / PROBE_INPUTS == port);
                let configuration = if self.differential(port) {
                    let channel = |c: &u32| proto::MsoDifferentialChannel {
                        index: c % PROBE_INPUTS,
                        invert: false,
                        minimum_pulse_width_seconds: glitch(c),
                        threshold: 1,
                        hysteresis: 1,
                    };
                    let channels = inputs.map(channel).collect();
                    mso_instrument::Configuration::Differential(proto::MsoDifferential { channels })
                } else {
                    let channel = |c: &u32| proto::MsoSingleEndedChannel {
                        index: c % PROBE_INPUTS,
                        invert: false,
                        minimum_pulse_width_seconds: glitch(c),
                    };
                    mso_instrument::Configuration::SingleEnded(proto::MsoSingleEnded {
                        threshold_voltage: s.threshold,
                        channels: inputs.map(channel).collect(),
                    })
                };
                proto::MsoInstrument {
                    port_index: port,
                    configuration: Some(configuration),
                }
            })
            .collect();
        device_configuration::Device::Mso(proto::MsoDeviceConfiguration {
            oscilloscope,
            instruments,
        })
    }

    fn mso_channel(&self, channel: u32, analog: bool) -> proto::MsoChannel {
        proto::MsoChannel {
            channel: Some(if analog {
                mso_channel::Channel::Scope(proto::ScopeChannel {
                    index: channel,
                    r#type: proto::SCOPE_ANALOG,
                })
            } else {
                mso_channel::Channel::Instrument(proto::DigitalInstrumentChannel {
                    port_index: channel / PROBE_INPUTS,
                    index: channel % PROBE_INPUTS,
                })
            }),
        }
    }

    fn trigger_mode(&self, t: &Triggered) -> Result<capture_mode::Mode> {
        let analog = matches!(t.trigger, Trigger::Level { .. });
        self.check_channel(t.channel, analog)?;
        let enabled = if analog {
            &self.setup.analog
        } else {
            &self.setup.digital
        };
        if !enabled.contains(&t.channel) {
            return Err(Error::Unsupported(format!(
                "channel {} is not recorded, so it cannot trigger; add it to the {} channels first",
                t.channel,
                if analog { "analog" } else { "digital" }
            )));
        }
        let (kind, min, max) = match t.trigger {
            Trigger::Edge(Edge::Rising) => (1, 0.0, 0.0),
            Trigger::Edge(Edge::Falling) => (2, 0.0, 0.0),
            Trigger::Pulse { high, min, max } => (if high { 3 } else { 4 }, min, max),
            Trigger::Level { .. } => (0, 0.0, 0.0),
        };
        if !self.model.mso {
            if analog {
                return Err(Error::Unsupported(
                    "only the Logic MSO triggers on an analog level".into(),
                ));
            }
            return Ok(capture_mode::Mode::Digital(proto::DigitalTriggerCaptureMode {
                trigger_type: kind,
                after_trigger_seconds: t.after,
                trim_data_seconds: t.before,
                trigger_channel_index: t.channel,
                min_pulse_width_seconds: min,
                max_pulse_width_seconds: max,
                linked_channels: Vec::new(),
            }));
        }
        let trigger = match t.trigger {
            Trigger::Level { edge, volts } => mso_trigger::Trigger::Analog(proto::MsoAnalogTrigger {
                trigger_channel: Some(proto::ScopeChannel {
                    index: t.channel,
                    r#type: proto::SCOPE_ANALOG,
                }),
                threshold_voltage: volts,
                hysteresis_voltage: 0.0,
                edge: Some(proto::MsoAnalogEdge {
                    edge_type: if edge == Edge::Rising { 1 } else { 2 },
                }),
            }),
            _ => mso_trigger::Trigger::Digital(proto::MsoDigitalTrigger {
                trigger_type: kind,
                trigger_channel: Some(self.mso_channel(t.channel, false)),
                min_pulse_width_seconds: min,
                max_pulse_width_seconds: max,
            }),
        };
        Ok(capture_mode::Mode::Mso(proto::MsoTriggerCaptureMode {
            pre_trigger_seconds: t.before,
            post_trigger_seconds: t.after,
            trigger: Some(trigger),
        }))
    }

    async fn start(
        &mut self,
        digital: BTreeSet<u32>,
        analog: BTreeSet<u32>,
        mode: capture_mode::Mode,
    ) -> Result<Capture> {
        if self.capture.as_ref().is_some_and(|c| c.running) {
            return Err(Error::Unsupported(
                "a capture is running; end it with capture.stop first".into(),
            ));
        }
        if digital.is_empty() && analog.is_empty() {
            return Err(Error::Unsupported(
                "no channel is recorded; choose digital or analog channels".into(),
            ));
        }
        let request = proto::StartCaptureRequest {
            device_id: self.device.device_id.clone(),
            device_configuration: Some(self.device_configuration(&digital, &analog)),
            capture_configuration: Some(proto::CaptureConfiguration {
                buffer_size_megabytes: self.setup.buffer_mb,
                mode: Some(mode),
            }),
        };
        let reply: proto::StartCaptureReply = self
            .grpc
            .call("StartCapture", &request, self.patience.max(OVERHEAD))
            .await?;
        let id = reply
            .capture_info
            .ok_or_else(|| Error::Protocol("Logic 2 started a capture without naming it".into()))?
            .capture_id;
        Ok(Capture {
            id,
            running: true,
            digital,
            analog,
            cached: None,
        })
    }

    async fn on_capture(&mut self, method: &str, capture_id: u64, patience: Duration) -> Result<()> {
        let request = proto::CaptureRequest { capture_id };
        let _: proto::Empty = self.grpc.call(method, &request, patience).await?;
        Ok(())
    }

    /// Wait for a capture to end by itself. One that does not is stopped and closed.
    async fn finish(&mut self, capture: &mut Capture, limit: Duration, late: &str) -> Result<()> {
        let result = self.on_capture("WaitCapture", capture.id, limit).await;
        if result.is_ok() {
            capture.running = false;
            return Ok(());
        }
        let stopped = self.on_capture("StopCapture", capture.id, OVERHEAD).await;
        let closed = self.on_capture("CloseCapture", capture.id, OVERHEAD).await;
        match result {
            Err(Error::Timeout(_)) if stopped.is_ok() || closed.is_ok() => {
                Err(Error::Unsupported(late.into()))
            }
            other => other,
        }
    }

    /// Keep `capture` as the one that is read, and let go of the one before.
    async fn keep(&mut self, capture: Capture) {
        if let Some(old) = self.capture.replace(capture) {
            let _ = self.on_capture("CloseCapture", old.id, OVERHEAD).await;
        }
    }

    async fn record(&mut self, mode: capture_mode::Mode, limit: Duration, late: &str) -> Result<String> {
        let (digital, analog) = (self.setup.digital.clone(), self.setup.analog.clone());
        let mut capture = self.start(digital, analog, mode).await?;
        self.finish(&mut capture, limit, late).await?;
        self.keep(capture).await;
        Ok(self.capture_summary().to_string())
    }

    fn capture_summary(&self) -> Value {
        self.capture.as_ref().map_or(Value::Null, |c| {
            json!({
                "running": c.running,
                "digital_channels": c.digital,
                "analog_channels": c.analog,
            })
        })
    }

    async fn export(&mut self, capture_id: u64, channel: u32, analog: bool) -> Result<Data> {
        let directory = Handover::new()?;
        let channels = if self.model.mso {
            let channels = vec![self.mso_channel(channel, analog)];
            export_channels::Channels::Mso(proto::MsoChannels { channels })
        } else {
            let (digital_channels, analog_channels) = if analog {
                (vec![], vec![channel])
            } else {
                (vec![channel], vec![])
            };
            export_channels::Channels::Logic(proto::LogicChannels {
                digital_channels,
                analog_channels,
            })
        };
        let request = proto::ExportRawDataBinaryRequest {
            capture_id,
            directory: directory.text()?,
            analog_downsample_ratio: 1,
            channels: Some(channels),
        };
        let _: proto::Empty = self
            .grpc
            .call("ExportRawDataBinary", &request, EXPORT_PATIENCE)
            .await?;
        let data = off_worker(move || {
            let file = std::fs::File::open(directory.only_file()?)
                .map_err(|e| Error::Transport(format!("cannot open the file Logic 2 exported: {e}")))?;
            export::read_binary(std::io::BufReader::with_capacity(1 << 20, file))
        })
        .await?;
        if matches!(data, Data::Analog(_)) != analog {
            return Err(Error::Protocol(
                "Logic 2 exported the other kind of data than asked for".into(),
            ));
        }
        Ok(data)
    }

    /// The finished capture, checked for `channels`.
    fn recorded(&self, channels: &[u32], analog: bool) -> Result<&Capture> {
        let capture = match &self.capture {
            None => {
                return Err(Error::Unsupported(
                    "there is no capture yet; make one with capture.timed".into(),
                ))
            }
            Some(c) if c.running => {
                return Err(Error::Unsupported(
                    "the capture is still running; end it with capture.stop".into(),
                ))
            }
            Some(c) => c,
        };
        let have = if analog { &capture.analog } else { &capture.digital };
        if let Some(missing) = channels.iter().find(|c| !have.contains(c)) {
            let what = if analog { "analog" } else { "digital" };
            return Err(Error::Unsupported(format!(
                "{what} channel {missing} is not in the capture, which has {what} channels: {}",
                join(have)
            )));
        }
        Ok(capture)
    }

    async fn data(&mut self, channel: u32, analog: bool) -> Result<std::sync::Arc<Data>> {
        let capture = self.recorded(&[channel], analog)?;
        if let Some((a, c, data)) = &capture.cached {
            if (*a, *c) == (analog, channel) {
                return Ok(data.clone());
            }
        }
        let id = capture.id;
        let data = std::sync::Arc::new(self.export(id, channel, analog).await?);
        if let Some(capture) = &mut self.capture {
            capture.cached = Some((analog, channel, data.clone()));
        }
        Ok(data)
    }

    /// A short capture of the watched channel alone, closed again; the kept capture is untouched.
    async fn glance(&mut self, analog: bool) -> Result<Data> {
        self.check_channel(self.watch, analog)?;
        let only: BTreeSet<u32> = [self.watch].into();
        let (digital, analogs) = if analog {
            (BTreeSet::new(), only)
        } else {
            (only, BTreeSet::new())
        };
        let mode = capture_mode::Mode::Timed(proto::TimedCaptureMode {
            duration_seconds: self.window,
            trim_data_seconds: 0.0,
        });
        let mut capture = self.start(digital, analogs, mode).await?;
        let limit = Duration::from_secs_f64(self.window) + OVERHEAD;
        self.finish(&mut capture, limit, "the measurement did not finish in time")
            .await?;
        let data = self.export(capture.id, self.watch, analog).await;
        let closed = self.on_capture("CloseCapture", capture.id, OVERHEAD).await;
        let data = data?;
        closed?;
        Ok(data)
    }

    async fn glance_edges(&mut self) -> Result<export::Edges> {
        match self.glance(false).await? {
            Data::Digital(chunks) => Ok(export::edges(&chunks)),
            Data::Analog(_) => unreachable!("export checks the kind"),
        }
    }

    fn no_period(&self) -> Error {
        Error::Unsupported(format!(
            "channel {} had no full period in {} s; the signal is still or slower than the measuring window",
            self.watch, self.window
        ))
    }

    async fn decode(&mut self, what: &Decode, from: u64, count: usize) -> Result<String> {
        let mut channels = match what {
            Decode::I2c { sda, scl } => vec![*sda, *scl],
            Decode::Spi {
                clock,
                mosi,
                miso,
                enable,
                ..
            } => {
                if mosi.is_none() && miso.is_none() {
                    return Err(Error::Unsupported("SPI needs mosi, miso or both".into()));
                }
                [Some(*clock), *mosi, *miso, *enable]
                    .into_iter()
                    .flatten()
                    .collect()
            }
            Decode::Serial { channel, .. } => vec![*channel],
        };
        let capture_id = self.recorded(&channels, false)?.id;
        channels.sort_unstable();
        if channels.windows(2).any(|c| c[0] == c[1]) {
            return Err(Error::Unsupported("each signal needs its own channel".into()));
        }
        let (analyzer_name, settings) = self.analyzer(what);
        let request = proto::AddAnalyzerRequest {
            capture_id,
            analyzer_name: analyzer_name.into(),
            analyzer_label: "hardware-mcp".into(),
            settings,
        };
        let analyzer: proto::AddAnalyzerReply =
            self.grpc.call("AddAnalyzer", &request, EXPORT_PATIENCE).await?;
        let analyzer_id = analyzer.analyzer_id;
        let table = self.table(capture_id, analyzer_id, from, count).await;
        let request = proto::RemoveAnalyzerRequest {
            capture_id,
            analyzer_id,
        };
        let removed: Result<proto::Empty> = self.grpc.call("RemoveAnalyzer", &request, OVERHEAD).await;
        let table = table?;
        removed?;
        Ok(json!({
            "columns": table.columns,
            "rows": table.rows,
            "from": from,
            "total_rows": table.total,
        })
        .to_string())
    }

    async fn table(
        &mut self,
        capture_id: u64,
        analyzer_id: u64,
        from: u64,
        count: usize,
    ) -> Result<export::Table> {
        let directory = Handover::new()?;
        let request = proto::ExportDataTableCsvRequest {
            capture_id,
            filepath: path_text(&directory.0.join("table.csv"))?,
            analyzers: vec![proto::DataTableAnalyzer {
                analyzer_id,
                radix_type: proto::RADIX_HEXADECIMAL,
            }],
        };
        let _: proto::Empty = self
            .grpc
            .call("ExportDataTableCsv", &request, EXPORT_PATIENCE)
            .await?;
        off_worker(move || {
            let gone = |e| Error::Transport(format!("cannot open the table Logic 2 exported: {e}"));
            let file = std::fs::File::open(directory.only_file()?).map_err(gone)?;
            if file.metadata().map_err(gone)?.len() > export::MAX_TABLE_BYTES {
                return Err(Error::Unsupported(
                    "the decoded table is too large; capture for a shorter time".into(),
                ));
            }
            export::read_table(std::io::BufReader::with_capacity(1 << 20, file), from, count)
        })
        .await
    }

    /// The analyzer and its settings, by the names Logic 2 shows. What is left out keeps its default.
    fn analyzer(&self, what: &Decode) -> (&'static str, BTreeMap<String, proto::AnalyzerSettingValue>) {
        let channel = |c: u32| {
            if self.model.mso {
                setting::Value::Channel(self.mso_channel(c, false))
            } else {
                setting::Value::Int(c.into())
            }
        };
        let text = |t: &str| setting::Value::Text(t.into());
        let mut settings: Vec<(&str, setting::Value)> = Vec::new();
        let name = match what {
            Decode::I2c { sda, scl } => {
                settings.extend([("SDA", channel(*sda)), ("SCL", channel(*scl))]);
                "I2C"
            }
            Decode::Spi {
                clock,
                mosi,
                miso,
                enable,
                mode,
                bits,
            } => {
                settings.push(("Clock", channel(*clock)));
                for (title, c) in [("MOSI", mosi), ("MISO", miso), ("Enable", enable)] {
                    settings.extend(c.map(|c| (title, channel(c))));
                }
                if mode & 2 != 0 {
                    settings.push(("Clock State", text("Clock is High when inactive (CPOL = 1)")));
                }
                if mode & 1 != 0 {
                    settings.push((
                        "Clock Phase",
                        text("Data is Valid on Clock Trailing Edge (CPHA = 1)"),
                    ));
                }
                if *bits != 8 {
                    settings.push(("Bits per Transfer", text(&format!("{bits} Bits per Transfer"))));
                }
                "SPI"
            }
            Decode::Serial {
                channel: input,
                baud,
                bits,
                parity,
                inverted,
            } => {
                settings.push(("Input Channel", channel(*input)));
                settings.push(("Bit Rate (Bits/s)", setting::Value::Int((*baud).into())));
                if *bits != 8 {
                    let plural = if *bits == 1 { "Bit" } else { "Bits" };
                    settings.push(("Bits per Frame", text(&format!("{bits} {plural} per Transfer"))));
                }
                match parity {
                    'E' => settings.push(("Parity Bit", text("Even Parity Bit"))),
                    'O' => settings.push(("Parity Bit", text("Odd Parity Bit"))),
                    _ => {}
                }
                if *inverted {
                    settings.push(("Signal inversion", text("Inverted")));
                }
                "Async Serial"
            }
        };
        let settings = settings
            .into_iter()
            .map(|(title, value)| {
                (
                    title.to_string(),
                    proto::AnalyzerSettingValue { value: Some(value) },
                )
            })
            .collect();
        (name, settings)
    }

    fn status(&self) -> String {
        let s = &self.setup;
        let mut status = json!({
            "model": self.model.name,
            "device_id": self.device.device_id,
            "simulated_by_logic2": self.device.is_simulation,
            "software": self.version,
            "digital_channels": s.digital,
            "analog_channels": s.analog,
            "analog_sample_rate": s.analog_rate,
            "watched_channel": self.watch,
            "measuring_window_s": self.window,
            "capture": self.capture_summary(),
        });
        if self.model.pro || self.model.mso {
            status["threshold_v"] = json!(s.threshold);
        }
        if let Some(info) = &self.device.mso_device_info {
            status["probe_ports"] = info
                .connected_instruments
                .iter()
                .map(|i| json!({ "port": i.port_index, "differential": i.instrument_type == 2 }))
                .collect();
        } else {
            status["digital_sample_rate"] = json!(s.digital_rate);
        }
        status.to_string()
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        let done = Ok(None);
        let answer = |text: String| Ok(Some(text));
        match command {
            Command::Model => answer(self.model.name.into()),
            Command::Serial => answer(self.device.device_id.clone()),
            Command::Version => answer(self.version.clone()),
            Command::Status => answer(self.status()),
            Command::Devices => {
                let request = proto::GetDevicesRequest {
                    include_simulation_devices: false,
                };
                let reply: proto::GetDevicesReply =
                    self.grpc.call("GetDevices", &request, self.patience).await?;
                answer(json!(reply.devices.iter().map(describe).collect::<Vec<_>>()).to_string())
            }
            Command::Digital(None) => answer(join(&self.setup.digital)),
            Command::Digital(Some(list)) => {
                self.setup.digital = channel_list(&list, self.model.digital, "digital")?;
                done
            }
            Command::Analog(None) => answer(join(&self.setup.analog)),
            Command::Analog(Some(list)) => {
                self.setup.analog = channel_list(&list, self.model.analog, "analog")?;
                done
            }
            Command::DigitalRate(None) => answer(self.setup.digital_rate.to_string()),
            Command::DigitalRate(Some(rate)) => {
                self.setup.digital_rate = rate;
                done
            }
            Command::AnalogRate(None) => answer(self.setup.analog_rate.to_string()),
            Command::AnalogRate(Some(rate)) => {
                self.setup.analog_rate = rate;
                done
            }
            Command::Threshold(None) if self.model.pro || self.model.mso => {
                answer(self.setup.threshold.to_string())
            }
            Command::Threshold(Some(volts)) if self.model.mso => {
                self.setup.threshold = volts;
                done
            }
            Command::Threshold(Some(volts)) if self.model.pro => {
                if ![1.2, 1.8, 3.3].contains(&volts) {
                    return Err(Error::Unsupported("the threshold is 1.2, 1.8 or 3.3 V".into()));
                }
                self.setup.threshold = volts;
                done
            }
            Command::Threshold(_) => Err(Error::Unsupported(format!(
                "the {} has a fixed logic threshold",
                self.model.name
            ))),
            Command::Buffer(None) => answer(self.setup.buffer_mb.to_string()),
            Command::Buffer(Some(megabytes)) => {
                self.setup.buffer_mb = megabytes;
                done
            }
            Command::Glitch(channel, width) => {
                self.check_channel(channel, false)?;
                self.setup.glitch.insert(channel, width);
                done
            }
            Command::Scope(..) if !self.model.mso => Err(Error::Unsupported(format!(
                "the inputs of the {} have a fixed range",
                self.model.name
            ))),
            Command::Scope(channel, input) => {
                self.check_channel(channel, true)?;
                self.setup.scope.insert(channel, input);
                done
            }
            Command::Timed(seconds) => {
                let mode = capture_mode::Mode::Timed(proto::TimedCaptureMode {
                    duration_seconds: seconds,
                    trim_data_seconds: 0.0,
                });
                let limit = Duration::from_secs_f64(seconds) + OVERHEAD;
                self.record(mode, limit, "the capture did not finish in time")
                    .await
                    .map(Some)
            }
            Command::Triggered(t) => {
                let mode = self.trigger_mode(&t)?;
                let limit = Duration::from_secs_f64(t.wait + t.after);
                let late = format!(
                    "the trigger on channel {} did not come within {} s; the capture was given up",
                    t.channel, t.wait
                );
                self.record(mode, limit, &late).await.map(Some)
            }
            Command::Start => {
                let mode = capture_mode::Mode::Manual(proto::ManualCaptureMode {
                    trim_data_seconds: 0.0,
                });
                let (digital, analog) = (self.setup.digital.clone(), self.setup.analog.clone());
                let capture = self.start(digital, analog, mode).await?;
                self.keep(capture).await;
                done
            }
            Command::Stop => {
                let Some(id) = self.capture.as_ref().filter(|c| c.running).map(|c| c.id) else {
                    return Err(Error::Unsupported("no capture is running".into()));
                };
                self.on_capture("StopCapture", id, OVERHEAD).await?;
                if let Some(capture) = &mut self.capture {
                    capture.running = false;
                }
                answer(self.capture_summary().to_string())
            }
            Command::Discard => {
                self.let_go().await?;
                done
            }
            Command::EdgeStats(channel) => {
                let data = self.data(channel, false).await?;
                let Data::Digital(chunks) = &*data else {
                    unreachable!("export checks the kind")
                };
                let e = export::edges(chunks);
                answer(
                    json!({
                        "channel": channel,
                        "starts_high": chunks.first().map(|c| c.starts_high),
                        "rising_edges": e.rising,
                        "falling_edges": e.falling,
                        "frequency_hz": e.frequency,
                        "duty_percent": e.duty,
                        "shortest_high_s": e.shortest_high,
                        "shortest_low_s": e.shortest_low,
                        "recorded_s": e.recorded,
                        "gaps": chunks.len().saturating_sub(1),
                    })
                    .to_string(),
                )
            }
            Command::EdgeList { channel, from, count } => {
                let data = self.data(channel, false).await?;
                let Data::Digital(chunks) = &*data else {
                    unreachable!("export checks the kind")
                };
                let total: usize = chunks.iter().map(|c| c.edges.len()).sum();
                let edges: Vec<Value> = chunks
                    .iter()
                    .flat_map(|c| {
                        // The level after transition i, counted from the start of its chunk.
                        c.edges
                            .iter()
                            .enumerate()
                            .map(|(i, t)| (*t, c.starts_high == (i % 2 == 1)))
                    })
                    .skip(from as usize)
                    .take(count)
                    .map(|(t, high)| json!([t, u8::from(high)]))
                    .collect();
                answer(
                    json!({ "channel": channel, "total_edges": total, "from": from, "time_s_and_level": edges })
                        .to_string(),
                )
            }
            Command::WaveStats(channel) => {
                let data = self.data(channel, true).await?;
                let Data::Analog(waves) = &*data else {
                    unreachable!("export checks the kind")
                };
                let s = volts(waves.iter().flat_map(|w| &w.volts))?;
                answer(
                    json!({
                        "channel": channel,
                        "samples": s.count,
                        "mean_v": s.mean,
                        "rms_v": s.rms,
                        "min_v": s.min,
                        "max_v": s.max,
                        "sample_interval_s": waves.first().map(|w| w.step),
                    })
                    .to_string(),
                )
            }
            Command::WaveData {
                channel,
                start,
                stop,
                points,
            } => {
                let data = self.data(channel, true).await?;
                let Data::Analog(waves) = &*data else {
                    unreachable!("export checks the kind")
                };
                let samples = || {
                    waves
                        .iter()
                        .flat_map(|w| {
                            w.volts
                                .iter()
                                .enumerate()
                                .map(|(i, v)| (w.begin + i as f64 * w.step, *v))
                        })
                        .filter(|(t, _)| (start..=stop).contains(t))
                };
                let total = samples().count();
                // Every nth sample, so that at most `points` remain.
                let every = total.div_ceil(points).max(1);
                let picked: Vec<Value> = samples().step_by(every).map(|(t, v)| json!([t, v])).collect();
                answer(
                    json!({
                        "channel": channel,
                        "samples_in_range": total,
                        "every_nth": every,
                        "time_s_and_volts": picked,
                    })
                    .to_string(),
                )
            }
            Command::Decode { what, from, count } => self.decode(&what, from, count).await.map(Some),
            Command::Watch(None) => answer(self.watch.to_string()),
            Command::Watch(Some(channel)) => {
                self.check_channel(channel, false)
                    .or_else(|_| self.check_channel(channel, true))?;
                self.watch = channel;
                done
            }
            Command::Window(None) => answer(self.window.to_string()),
            Command::Window(Some(seconds)) => {
                self.window = seconds;
                done
            }
            Command::Frequency => {
                let edges = self.glance_edges().await?;
                answer(edges.frequency.ok_or_else(|| self.no_period())?.to_string())
            }
            Command::Duty => {
                let edges = self.glance_edges().await?;
                answer(edges.duty.ok_or_else(|| self.no_period())?.to_string())
            }
            Command::Voltage => match self.glance(true).await? {
                Data::Analog(waves) => answer(volts(waves.iter().flat_map(|w| &w.volts))?.mean.to_string()),
                Data::Digital(_) => unreachable!("export checks the kind"),
            },
        }
    }

    /// Stop and close the kept capture, if there is one.
    async fn let_go(&mut self) -> Result<()> {
        let Some(capture) = self.capture.take() else {
            return Ok(());
        };
        let stopped = match capture.running {
            true => self.on_capture("StopCapture", capture.id, OVERHEAD).await,
            false => Ok(()),
        };
        self.on_capture("CloseCapture", capture.id, OVERHEAD).await?;
        stopped
    }
}

struct Volts {
    count: usize,
    mean: f64,
    rms: f64,
    min: f32,
    max: f32,
}

fn volts<'a>(samples: impl Iterator<Item = &'a f32>) -> Result<Volts> {
    let (mut count, mut sum, mut squares) = (0usize, 0.0f64, 0.0f64);
    let (mut min, mut max) = (f32::INFINITY, f32::NEG_INFINITY);
    for &v in samples {
        count += 1;
        sum += f64::from(v);
        squares += f64::from(v) * f64::from(v);
        (min, max) = (min.min(v), max.max(v));
    }
    if count == 0 || !sum.is_finite() {
        return Err(Error::Protocol(
            "the capture has no readable samples on this channel".into(),
        ));
    }
    let n = count as f64;
    Ok(Volts {
        count,
        mean: sum / n,
        rms: (squares / n).sqrt(),
        min,
        max,
    })
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // Refusals are returned at once and in full, so the queue is always empty.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            self.responses.push_back("0,\"No error\"".into());
            return Ok(());
        }
        // An answer nobody read belongs to a request that was given up.
        self.responses.clear();
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        if let Some(answer) = self.run(command).await? {
            self.responses.push_back(answer);
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        self.responses
            .pop_front()
            .map(String::into_bytes)
            .ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("no Saleae block access".into()))
    }

    async fn shut_down(&mut self) -> Result<()> {
        self.let_go().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, kind: DeviceType, is_simulation: bool) -> proto::Device {
        proto::Device {
            device_id: id.into(),
            device_type: kind as i32,
            is_simulation,
            mso_device_info: None,
        }
    }

    #[test]
    fn the_only_real_analyzer_is_chosen_or_the_named_one() {
        let pro = device("ABC1", DeviceType::LogicPro16, false);
        let demo = device("F4241", DeviceType::LogicPro16, true);
        let other = device("DEF2", DeviceType::Logic8, false);
        assert_eq!(choose(vec![demo.clone(), pro.clone()], None).unwrap(), pro);
        assert_eq!(
            choose(vec![demo.clone(), pro.clone()], Some("f4241")).unwrap(),
            demo
        );
        let none = choose(vec![demo.clone()], None).unwrap_err().to_string();
        assert!(
            none.contains("no analyzer") && none.contains("F4241 (Logic Pro 16, simulated"),
            "{none}"
        );
        let many = choose(vec![pro.clone(), other], None).unwrap_err().to_string();
        assert!(many.contains("ABC1") && many.contains("DEF2 (Logic 8)"), "{many}");
        assert!(choose(vec![pro], Some("X"))
            .unwrap_err()
            .to_string()
            .contains("ABC1"));
    }

    #[test]
    fn every_model_is_known_and_the_unsupported_ones_say_so() {
        for (kind, digital, analog) in [
            (DeviceType::Logic8, 8, 8),
            (DeviceType::LogicPro8, 8, 8),
            (DeviceType::LogicPro16, 16, 16),
            (DeviceType::LogicMso, 20, 4),
        ] {
            let m = model(kind).unwrap();
            assert_eq!((m.digital, m.analog), (digital, analog), "{}", m.name);
        }
        for kind in [DeviceType::Logic, DeviceType::Logic4, DeviceType::Logic16] {
            assert!(model(kind)
                .unwrap_err()
                .to_string()
                .contains("automation API does not support"));
        }
    }

    #[test]
    fn channel_lists_are_read_strictly() {
        let list = |t: &str| channel_list(t, 8, "digital").map(|c| join(&c));
        assert_eq!(list("0-2, 5").unwrap(), "0,1,2,5");
        assert_eq!(list("none").unwrap(), "none");
        assert_eq!(list("").unwrap(), "none");
        for bad in ["8", "3-1", "a", "1,,2", "0-99999999999", "-1"] {
            assert!(list(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        for good in [
            "STATUS?",
            "DIG \"0-3,5\"",
            "CAP:TIME? 0.5",
            "CAP:EDGE? RISING,0,0.001,0.01,5",
            "CAP:PULS? LOW,1,0,0.001,0.001,0.01,5",
            "CAP:LEV? FALLING,1,1.5,0.001,0.01,5",
            "SCOP 0,10,0,10,AC",
            "DEC:SPI? 0,1,-1,3,2,8,0,100",
            "DEC:SER? 0,9600,8,EVEN,0,0,100",
        ] {
            assert!(allowed(good), "{good}: {:?}", Command::parse(good));
        }
        for bad in [
            "",
            "*RST",
            "DIG",
            "CAP:TIME? 0",
            "CAP:TIME? 61",
            "CAP:TIME? NaN",
            "CAP:EDGE? RISING,0,0.001,0.01,100",
            "CAP:EDGE? BOTH,0,0,0.01,5",
            "CAP:PULS? LOW,1,0.002,0.001,0,0.01,5",
            "DEC:SPI? 0,1,-1,3,4,8,0,100",
            "DEC:I2C? 0,1,0,100000",
            "EDGE:LIST? 0,0,0",
            "WIND 10",
        ] {
            assert!(!allowed(bad), "{bad}");
        }
    }

    #[test]
    fn handover_directories_are_private_and_removed() {
        let directory = Handover::new().unwrap();
        let path = directory.0.clone();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(directory.only_file().is_err());
        std::fs::write(path.join("a.bin"), "x").unwrap();
        assert_eq!(directory.only_file().unwrap(), path.join("a.bin"));
        std::fs::write(path.join("b.bin"), "x").unwrap();
        assert!(directory.only_file().is_err());
        drop(directory);
        assert!(!path.exists());
    }
}

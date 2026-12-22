//! Bus Pirate 5 BPIO2 adapter: status, supply, pins, I2C transfers with any
//! device, and ranging with a VL53L0X sensor as a ready-made example. The facade
//! builds every request itself from a closed set of commands. Caller bytes go
//! only into the data of an I2C write, after a checked 7-bit address.
use std::collections::VecDeque;
use std::ops::RangeInclusive;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bpio2::{
    ConfigurationRequest, ConfigurationRequestArgs, DataRequest, DataRequestArgs, ModeConfiguration,
    ModeConfigurationArgs, RequestPacket, RequestPacketArgs, RequestPacketContents, ResponsePacket,
    StatusRequest,
};
use flatbuffers::{FlatBufferBuilder, UnionWIPOffset, WIPOffset};
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BlockingPort, BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

mod vl53l0x;
use vl53l0x as tof;

// Local cap for an encoded response, including the zero delimiter. Firmware
// 2deb6a4 caps packets at 640 bytes before COBS framing.
const LIMIT: usize = 1024;

/// Supply range in mV and current limit range in mA. The firmware takes a limit
/// of 0 as "no limit", which the adapter never sends.
pub const PSU_MV_RANGE: RangeInclusive<u32> = 800..=5000;
pub const PSU_MA_RANGE: RangeInclusive<u32> = 1..=500;
/// What `PSU:3V3` requests: 3.3 V, limited to 50 mA.
pub const PSU_MV: u32 = 3300;
pub const PSU_MA: u16 = 50;
/// I2C clock range in kHz.
pub const I2C_KHZ: RangeInclusive<u32> = 10..=1000;
/// 7-bit addresses a scan visits and a transfer may target; reserved ones are excluded.
pub const I2C_ADDRESSES: RangeInclusive<u8> = 0x08..=0x77;
/// Most bytes one transfer reads, the firmware's limit.
pub const MAX_READ: u16 = 512;
/// Most bytes one transfer writes: the firmware's limit less the address byte.
pub const MAX_WRITE: usize = 511;
/// Highest IO pin.
pub const LAST_PIN: u8 = 7;

/// IO0 and IO1, which carry SDA and SCL in I2C mode.
const I2C_PINS: u64 = 0b11;
const NOT_I2C: &str = "the Bus Pirate is not in I2C mode; call i2c.begin first";
/// Lowest level, in mV, an idle I2C line can have when the supply is off or very low.
const LINE_FLOOR_MV: u64 = 200;
/// Status polls before a VL53L0X step is given up, about 5 ms apart.
const POLLS: usize = 100;

/// Everything the facade accepts. Anything else is refused before a byte is sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Model,
    Firmware,
    Device,
    Protocol,
    Pins,
    Power,
    /// Measured voltage and current at VOUT, and whether the supply is on.
    SupplyVolts,
    SupplyAmps,
    SupplyOn,
    /// Measured voltage of one pin.
    PinVolts {
        pin: u8,
    },
    PowerEnable,
    PowerSet {
        mv: u32,
        ma: u16,
    },
    PowerOff,
    Pullups(bool),
    PinOutput {
        pin: u8,
        high: bool,
    },
    PinInput {
        pin: u8,
    },
    I2cBegin {
        khz: u32,
    },
    Safe,
    Scan,
    Read {
        address: u8,
        register: u8,
        count: u16,
    },
    Write {
        address: u8,
        data: Vec<u8>,
    },
    Transfer {
        address: u8,
        data: Vec<u8>,
        count: u16,
    },
    Receive {
        address: u8,
        count: u16,
    },
    RangingStart,
    RangingDistance,
    RangingStop,
}

impl Command {
    /// Parse one facade message; `Err` explains why it is not one.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let number = |s: &str, range: RangeInclusive<u32>, what: &str| {
            let n: u32 = s
                .parse()
                .ok()
                .filter(|_| s.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| format!("{what} {s:?} is not a decimal number"))?;
            if range.contains(&n) {
                Ok(n)
            } else {
                Err(format!(
                    "{what} {n} is outside {} to {}",
                    range.start(),
                    range.end()
                ))
            }
        };
        let addresses = u32::from(*I2C_ADDRESSES.start())..=u32::from(*I2C_ADDRESSES.end());
        let address = |s: &str| number(s, addresses.clone(), "address").map(|n| n as u8);
        let count = |s: &str| number(s, 1..=u32::from(MAX_READ), "count").map(|n| n as u16);
        let pin = |s: &str| number(s, 0..=u32::from(LAST_PIN), "pin").map(|n| n as u8);
        let words: Vec<&str> = text.split_whitespace().collect();
        Ok(match words.as_slice() {
            ["MODEL?"] => Self::Model,
            ["FW?"] => Self::Firmware,
            ["DEVICE?"] => Self::Device,
            ["PROTOCOL?"] => Self::Protocol,
            ["PINS?"] => Self::Pins,
            ["POWER?"] => Self::Power,
            ["PSU:VOLT?"] => Self::SupplyVolts,
            ["PSU:CURR?"] => Self::SupplyAmps,
            ["PSU:STAT?"] => Self::SupplyOn,
            ["PIN:VOLT?", n] => Self::PinVolts { pin: pin(n)? },
            ["PSU:3V3"] => Self::PowerEnable,
            ["PSU:SET", volts, amps] => Self::PowerSet {
                mv: thousandths(volts, PSU_MV_RANGE, "voltage in mV")?,
                ma: thousandths(amps, PSU_MA_RANGE, "current limit in mA")? as u16,
            },
            ["PSU:OFF"] => Self::PowerOff,
            ["PIN:OUT", n, level @ ("ON" | "OFF")] => Self::PinOutput {
                pin: pin(n)?,
                high: *level == "ON",
            },
            ["PIN:IN", n] => Self::PinInput { pin: pin(n)? },
            ["PULLUP", "ON"] => Self::Pullups(true),
            ["PULLUP", "OFF"] => Self::Pullups(false),
            ["SAFE"] => Self::Safe,
            ["I2C:BEGIN", khz] => Self::I2cBegin {
                khz: number(khz, I2C_KHZ, "speed")?,
            },
            ["I2C:SCAN?"] => Self::Scan,
            ["TOF:START"] => Self::RangingStart,
            ["TOF:DISTANCE?"] => Self::RangingDistance,
            ["TOF:STOP"] => Self::RangingStop,
            ["I2C:READ?", a, register, n] => Self::Read {
                address: address(a)?,
                register: number(register, 0..=255, "register")? as u8,
                count: count(n)?,
            },
            ["I2C:WRITE", a, data] => Self::Write {
                address: address(a)?,
                data: hex_bytes(data)?,
            },
            ["I2C:TRANSFER?", a, data, n] => Self::Transfer {
                address: address(a)?,
                data: hex_bytes(data)?,
                count: count(n)?,
            },
            ["I2C:RECEIVE?", a, n] => Self::Receive {
                address: address(a)?,
                count: count(n)?,
            },
            _ => return Err(format!("{text:?} is not a Bus Pirate 5 facade command")),
        })
    }
}

/// A value in volts or amps as whole thousandths within `range`.
fn thousandths(s: &str, range: RangeInclusive<u32>, what: &str) -> std::result::Result<u32, String> {
    let n = s
        .parse::<f64>()
        .ok()
        .filter(|_| s.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
        .map(|n| (n * 1000.0).round())
        .ok_or_else(|| format!("{what}: {s:?} is not a decimal number"))?;
    if (f64::from(*range.start())..=f64::from(*range.end())).contains(&n) {
        Ok(n as u32)
    } else {
        Err(format!(
            "{what} {n} is outside {} to {}",
            range.start(),
            range.end()
        ))
    }
}

fn hex_bytes(s: &str) -> std::result::Result<Vec<u8>, String> {
    if s.is_empty() || !s.len().is_multiple_of(2) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{s:?} is not a string of hex bytes"));
    }
    if s.len() / 2 > MAX_WRITE {
        return Err(format!("{} bytes to write, at most {MAX_WRITE}", s.len() / 2));
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string()))
        .collect()
}

/// True for a message the facade accepts.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// The configuration changes the adapter can make. No other field of a
/// ConfigurationRequest is ever set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    PowerOn {
        mv: u32,
        ma: u16,
    },
    PowerOff,
    Pullups(bool),
    /// The level a pin drives once it is an output.
    PinLevel {
        pin: u8,
        high: bool,
    },
    PinDirection {
        pin: u8,
        output: bool,
    },
    I2c {
        hz: u32,
    },
    Safe,
}

fn frame(
    b: &mut FlatBufferBuilder,
    contents_type: RequestPacketContents,
    contents: WIPOffset<UnionWIPOffset>,
) -> Vec<u8> {
    let packet = RequestPacket::create(
        b,
        &RequestPacketArgs {
            version_major: 2,
            minimum_version_minor: 0,
            contents_type,
            contents: Some(contents),
        },
    );
    b.finish(packet, None);
    let mut frame = cobs::encode_vec(b.finished_data());
    frame.push(0);
    frame
}

fn status_request() -> Vec<u8> {
    let mut b = FlatBufferBuilder::new();
    // An absent query vector selects all status groups on firmware 2deb6a4.
    let status = StatusRequest::create(&mut b, &Default::default());
    frame(
        &mut b,
        RequestPacketContents::StatusRequest,
        status.as_union_value(),
    )
}

fn configuration_request(change: Change) -> Vec<u8> {
    let mut b = FlatBufferBuilder::new();
    let mode = match change {
        Change::I2c { .. } => Some(b.create_string("I2C")),
        Change::Safe => Some(b.create_string("HiZ")),
        _ => None,
    };
    // Firmware refuses a mode change without a mode configuration.
    let mode_configuration = match change {
        Change::I2c { hz } => Some(ModeConfiguration::create(
            &mut b,
            &ModeConfigurationArgs {
                speed: hz,
                clock_stretch: false,
                ..Default::default()
            },
        )),
        Change::Safe => Some(ModeConfiguration::create(&mut b, &Default::default())),
        _ => None,
    };
    let mut args = ConfigurationRequestArgs {
        mode,
        mode_configuration,
        ..Default::default()
    };
    match change {
        Change::PowerOn { mv, ma } => {
            args.psu_enable = true;
            args.psu_set_mv = mv;
            args.psu_set_ma = ma;
        }
        Change::PowerOff => args.psu_disable = true,
        Change::PinLevel { pin, high } => {
            args.io_value_mask = 1 << pin;
            args.io_value = u8::from(high) << pin;
        }
        Change::PinDirection { pin, output } => {
            args.io_direction_mask = 1 << pin;
            args.io_direction = u8::from(output) << pin;
        }
        Change::Pullups(true) => args.pullup_enable = true,
        Change::Pullups(false) => args.pullup_disable = true,
        Change::I2c { .. } => {}
        Change::Safe => {
            args.psu_disable = true;
            args.pullup_disable = true;
            // Every pin an input.
            args.io_direction_mask = 0xFF;
        }
    }
    let request = ConfigurationRequest::create(&mut b, &args);
    frame(
        &mut b,
        RequestPacketContents::ConfigurationRequest,
        request.as_union_value(),
    )
}

fn data_request(write: &[u8], bytes_read: u16, start: bool, stop: bool) -> Vec<u8> {
    let mut b = FlatBufferBuilder::new();
    let data_write = (!write.is_empty()).then(|| b.create_vector(write));
    let request = DataRequest::create(
        &mut b,
        &DataRequestArgs {
            start_main: start,
            data_write,
            bytes_read,
            stop_main: stop,
            ..Default::default()
        },
    );
    frame(
        &mut b,
        RequestPacketContents::DataRequest,
        request.as_union_value(),
    )
}

fn packet(bytes: &[u8]) -> Result<ResponsePacket<'_>> {
    flatbuffers::root::<ResponsePacket>(bytes)
        .map_err(|e| Error::Protocol(format!("invalid BPIO2 packet: {e}")))
}

fn decode_status(bytes: &[u8]) -> Result<Value> {
    let packet = packet(bytes)?;
    if let Some(error) = packet.error() {
        return Err(Error::Protocol(format!("BPIO2: {error}")));
    }
    // Reject all data (including async packets) and configuration responses.
    let s = packet
        .contents_as_status_response()
        .ok_or_else(|| Error::Protocol(format!("expected status, received {:?}", packet.contents_type())))?;
    if let Some(error) = s.error() {
        return Err(Error::Protocol(format!("BPIO2 status: {error}")));
    }
    if s.version_flatbuffers_major() != 2 || s.version_hardware_major() != 5 {
        return Err(Error::Unsupported(format!(
            "expected Bus Pirate 5 / BPIO2, got hardware {} / protocol {}.{}",
            s.version_hardware_major(),
            s.version_flatbuffers_major(),
            s.version_flatbuffers_minor()
        )));
    }
    Ok(json!({
        "protocol": format!("2.{}", s.version_flatbuffers_minor()),
        "model": format!("Bus Pirate 5 REV{}", s.version_hardware_minor()),
        "firmware": s.version_firmware_git_hash(),
        "build_date": s.version_firmware_date(),
        "mode": s.mode_current(),
        "pins": {
            "labels": s.mode_pin_labels().map(|v| v.iter().collect::<Vec<_>>()),
            "direction_mask": s.io_direction(),
            "value_mask": s.io_value(),
            "pullups": s.pullup_enabled(),
            "adc_mv": s.adc_mv().map(|v| v.iter().collect::<Vec<_>>())
        },
        "power": {
            "enabled": s.psu_enabled(),
            "set_mv": s.psu_set_mv(),
            "set_ma": s.psu_set_ma(),
            "measured_mv": s.psu_measured_mv(),
            "measured_ma": s.psu_measured_ma(),
            "error": s.psu_current_error()
        }
    }))
}

/// What the device itself refused, in a well-formed reply. The link stays usable.
type Refusal<T> = std::result::Result<T, String>;

fn decode_configuration(bytes: &[u8]) -> Result<Refusal<()>> {
    let packet = packet(bytes)?;
    if let Some(error) = packet.error() {
        return Ok(Err(error.to_string()));
    }
    let reply = packet.contents_as_configuration_response().ok_or_else(|| {
        Error::Protocol(format!(
            "expected a configuration reply, received {:?}",
            packet.contents_type()
        ))
    })?;
    Ok(reply.error().map_or(Ok(()), |e| Err(e.to_string())))
}

fn decode_data(bytes: &[u8], expected: usize) -> Result<Refusal<Vec<u8>>> {
    let packet = packet(bytes)?;
    if let Some(error) = packet.error() {
        return Ok(Err(error.to_string()));
    }
    let reply = packet.contents_as_data_response().ok_or_else(|| {
        Error::Protocol(format!(
            "expected a data reply, received {:?}",
            packet.contents_type()
        ))
    })?;
    if let Some(error) = reply.error() {
        return Ok(Err(error.to_string()));
    }
    let data = reply.data_read().map(|v| v.bytes().to_vec()).unwrap_or_default();
    if data.len() != expected {
        return Err(Error::Protocol(format!(
            "BPIO2 returned {} data bytes, expected {expected}",
            data.len()
        )));
    }
    Ok(Ok(data))
}

fn transport(e: std::io::Error) -> Error {
    Error::Transport(e.to_string())
}

/// The decoded reply once its delimiter is among the last `new` bytes received.
fn complete(received: &[u8], new: usize) -> Result<Option<Vec<u8>>> {
    let seen = received.len() - new;
    let Some(end) = received[seen..].iter().position(|&b| b == 0) else {
        return Ok(None);
    };
    if end + 1 != new {
        return Err(Error::Protocol("unsolicited bytes after BPIO2 reply".into()));
    }
    cobs::decode_vec(&received[..seen + end])
        .map(Some)
        .map_err(|_| Error::Protocol("invalid BPIO2 COBS frame".into()))
}

/// Send one request and return the COBS-decoded reply.
async fn exchange(stream: &mut BoxStream, request: &[u8]) -> Result<Vec<u8>> {
    let mut frame = [0u8; LIMIT];
    // No transaction IDs. Never consume queued bytes as a new answer.
    if let Ok(result) = timeout(Duration::from_millis(2), stream.read(&mut frame)).await {
        result.map_err(transport)?;
        return Err(Error::Protocol("BPIO2 disconnected or unsolicited input".into()));
    }
    stream.write_all(request).await.map_err(transport)?;
    let mut used = 0;
    while used < LIMIT {
        let n = stream.read(&mut frame[used..]).await.map_err(transport)?;
        if n == 0 {
            return Err(Error::Transport("BPIO2 disconnected".into()));
        }
        used += n;
        if let Some(reply) = complete(&frame[..used], n)? {
            return Ok(reply);
        }
    }
    Err(Error::Protocol("oversized BPIO2 frame".into()))
}

/// `exchange` over a blocking port, within `patience` for the whole exchange.
fn exchange_blocking(port: &mut dyn BlockingPort, request: &[u8], patience: Duration) -> Result<Vec<u8>> {
    let expired = || Error::Timeout(patience.as_millis() as u64);
    let failed = |e: std::io::Error| match e.kind() {
        std::io::ErrorKind::TimedOut => expired(),
        _ => transport(e),
    };
    let deadline = Instant::now() + patience;
    // No transaction IDs. Never consume queued bytes as a new answer.
    if port.queued().map_err(transport)? > 0 {
        return Err(Error::Protocol("unsolicited BPIO2 input".into()));
    }
    let mut rest = request;
    while !rest.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(expired());
        }
        port.set_patience(left).map_err(transport)?;
        match port.write(rest).map_err(failed)? {
            0 => return Err(Error::Transport("BPIO2 disconnected".into())),
            n => rest = &rest[n..],
        }
    }
    let mut frame = [0u8; LIMIT];
    let mut used = 0;
    while used < LIMIT {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(expired());
        }
        port.set_patience(left).map_err(transport)?;
        let n = port.read(&mut frame[used..]).map_err(failed)?;
        if n == 0 {
            return Err(Error::Transport("BPIO2 disconnected".into()));
        }
        used += n;
        if let Some(reply) = complete(&frame[..used], n)? {
            return Ok(reply);
        }
    }
    Err(Error::Protocol("oversized BPIO2 frame".into()))
}

/// How the board is reached.
pub enum Link {
    Stream(BoxStream),
    Port(Box<dyn BlockingPort>),
}

impl From<BoxStream> for Link {
    fn from(stream: BoxStream) -> Self {
        Self::Stream(stream)
    }
}

impl From<Box<dyn BlockingPort>> for Link {
    fn from(port: Box<dyn BlockingPort>) -> Self {
        Self::Port(port)
    }
}

impl Link {
    /// Takes the link and returns it only after a complete reply.
    async fn exchange(self, request: Vec<u8>, patience: Duration) -> Result<(Self, Vec<u8>)> {
        match self {
            Self::Stream(mut stream) => {
                let bytes = timeout(patience, exchange(&mut stream, &request))
                    .await
                    .map_err(|_| Error::Timeout(patience.as_millis() as u64))??;
                Ok((Self::Stream(stream), bytes))
            }
            // If the caller is cancelled, the task still ends within `patience`
            // and closes the port.
            Self::Port(mut port) => tokio::task::spawn_blocking(move || {
                let bytes = exchange_blocking(port.as_mut(), &request, patience)?;
                Ok((Self::Port(port), bytes))
            })
            .await
            .map_err(|e| Error::Transport(format!("BPIO2 port task failed: {e}")))?,
        }
    }
}

pub struct Facade {
    link: Option<Link>,
    patience: Duration,
    identity: Value,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
    /// This session changed the board and has not returned it to its safe state.
    changed: bool,
}

impl Facade {
    pub async fn connect(link: impl Into<Link>, patience: Duration) -> Result<Self> {
        let mut f = Self {
            link: Some(link.into()),
            patience,
            identity: Value::Null,
            responses: VecDeque::new(),
            errors: VecDeque::new(),
            changed: false,
        };
        f.identity = f.status().await?;
        Ok(f)
    }

    /// One request and its reply. Drop the link on cancellation, timeout or
    /// malformed input: a late reply cannot be told apart from the next answer.
    async fn transact<T>(&mut self, request: Vec<u8>, decode: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
        let link = self
            .link
            .take()
            .ok_or_else(|| Error::Transport("reconnect BPIO2 after a failed exchange".into()))?;
        let (link, bytes) = link.exchange(request, self.patience).await?;
        let value = decode(&bytes)?;
        self.link = Some(link);
        Ok(value)
    }

    async fn status(&mut self) -> Result<Value> {
        self.transact(status_request(), decode_status).await
    }

    fn refuse(&mut self, code: i32, why: String) {
        self.errors.push_back((code, why));
    }

    /// False if the board refused the change.
    async fn configure(&mut self, change: Change) -> Result<bool> {
        // Before sending: a change whose reply is lost may have been made.
        self.changed = true;
        if let Err(why) = self
            .transact(configuration_request(change), decode_configuration)
            .await?
        {
            self.refuse(
                -200,
                format!("Execution error; Bus Pirate refused the change: {why}"),
            );
            return Ok(false);
        }
        if change == Change::Safe {
            self.changed = false;
        }
        Ok(true)
    }

    async fn data(&mut self, write: &[u8], read: u16, start: bool, stop: bool) -> Result<Refusal<Vec<u8>>> {
        self.transact(data_request(write, read, start, stop), move |b| {
            decode_data(b, read as usize)
        })
        .await
    }

    /// Firmware 2deb6a4 returns early on a NACK without a STOP, so send one.
    async fn release(&mut self) -> Result<Refusal<Vec<u8>>> {
        self.data(&[], 0, false, true).await
    }

    /// Whether the bus can be used: I2C mode, and both lines idle high. A line that
    /// stays low reads as an acknowledgement and as zeros, so without this check a
    /// bus with nothing powered on it seems to have a device at every address.
    async fn bus_is_ready(&mut self) -> Result<bool> {
        let mut status = self.status().await?;
        if !is_mode(&status, "I2C") {
            self.refuse(-221, format!("Settings conflict; {NOT_I2C}"));
            return Ok(false);
        }
        if low_lines(&status).is_some() {
            // The lines may still be rising after the supply or the pull-ups came on.
            tokio::time::sleep(Duration::from_millis(20)).await;
            status = self.status().await?;
        }
        if let Some(why) = low_lines(&status) {
            self.refuse(-240, format!("Hardware error; {why}"));
            return Ok(false);
        }
        Ok(true)
    }

    /// A reading the status gives in thousandths, as volts or amps.
    async fn reading(&mut self, group: &str, name: &str) -> Result<Option<String>> {
        let status = self.status().await?;
        Ok(status[group][name].as_u64().map(units))
    }

    /// Whether the current mode leaves the pin alone. Refuses the command if not.
    async fn pin_is_free(&mut self, pin: u8) -> Result<bool> {
        let status = self.status().await?;
        let free = is_mode(&status, "HiZ") || (is_mode(&status, "I2C") && I2C_PINS >> pin & 1 == 0);
        if !free {
            self.refuse(
                -221,
                format!(
                    "Settings conflict; IO{pin} belongs to the current mode, {}",
                    status["mode"].as_str().unwrap_or("which is unknown")
                ),
            );
        }
        Ok(free)
    }

    async fn run(&mut self, command: Command) -> Result<Option<String>> {
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Ok(match command {
            Command::Model => Some(text(&self.identity["model"])),
            Command::Firmware => Some(
                self.identity["firmware"]
                    .as_str()
                    .unwrap_or("unavailable")
                    .to_owned(),
            ),
            Command::Device => Some(self.status().await?.to_string()),
            Command::Protocol => Some(self.status().await?["protocol"].to_string()),
            Command::Pins => Some(self.status().await?["pins"].to_string()),
            Command::Power => Some(self.status().await?["power"].to_string()),
            Command::SupplyVolts => self.reading("power", "measured_mv").await?,
            Command::SupplyAmps => self.reading("power", "measured_ma").await?,
            Command::SupplyOn => {
                let on = self.status().await?["power"]["enabled"] == true;
                Some(if on { "ON" } else { "OFF" }.to_owned())
            }
            Command::PinVolts { pin } => {
                let mv = self.status().await?["pins"]["adc_mv"][usize::from(pin)].as_u64();
                Some(units(mv.ok_or_else(|| {
                    Error::Protocol(format!("the status has no reading for IO{pin}"))
                })?))
            }
            Command::PowerEnable => {
                self.configure(Change::PowerOn {
                    mv: PSU_MV,
                    ma: PSU_MA,
                })
                .await?;
                None
            }
            Command::PowerSet { mv, ma } => {
                self.configure(Change::PowerOn { mv, ma }).await?;
                None
            }
            Command::PowerOff => {
                self.configure(Change::PowerOff).await?;
                None
            }
            Command::PinOutput { pin, high } => {
                // The level first, so the pin never drives the wrong one.
                if self.pin_is_free(pin).await? && self.configure(Change::PinLevel { pin, high }).await? {
                    self.configure(Change::PinDirection { pin, output: true }).await?;
                }
                None
            }
            Command::PinInput { pin } => {
                if self.pin_is_free(pin).await? {
                    self.configure(Change::PinDirection { pin, output: false })
                        .await?;
                }
                None
            }
            Command::Pullups(on) => {
                self.configure(Change::Pullups(on)).await?;
                None
            }
            Command::I2cBegin { khz } => {
                let status = self.status().await?;
                let outputs = status["pins"]["direction_mask"].as_u64().unwrap_or(0);
                if is_mode(&status, "HiZ") && outputs & I2C_PINS != 0 {
                    self.refuse(
                        -221,
                        "Settings conflict; IO0 or IO1 is an output; make both inputs with pins.input first"
                            .into(),
                    );
                } else {
                    self.configure(Change::I2c { hz: khz * 1000 }).await?;
                }
                None
            }
            Command::Safe => {
                self.configure(Change::Safe).await?;
                None
            }
            Command::Scan => self.scan().await?,
            Command::Read {
                address,
                register,
                count,
            } => self.transfer(address, &[register], count).await?.map(|data| {
                json!({"address": address, "register": register, "hex": hex(&data), "data": data}).to_string()
            }),
            Command::Write { address, data } => {
                self.transfer(address, &data, 0).await?;
                None
            }
            Command::Transfer { address, data, count } => {
                self.transfer(address, &data, count).await?.map(|read| {
                    json!({"address": address, "written": hex(&data), "hex": hex(&read), "data": read})
                        .to_string()
                })
            }
            Command::Receive { address, count } => self
                .transfer(address, &[], count)
                .await?
                .map(|data| json!({"address": address, "hex": hex(&data), "data": data}).to_string()),
            Command::RangingStart | Command::RangingDistance | Command::RangingStop => {
                self.sensor(command).await?
            }
        })
    }

    async fn scan(&mut self) -> Result<Option<String>> {
        if !self.bus_is_ready().await? {
            return Ok(None);
        }
        let mut found = Vec::new();
        for address in I2C_ADDRESSES {
            // START, the write address alone, STOP: no data byte reaches a device.
            if self.data(&[address << 1], 0, true, true).await?.is_ok() {
                found.push(address);
            } else if let Err(why) = self.release().await? {
                self.refuse(
                    -240,
                    format!("Hardware error; I2C bus not released after 0x{address:02X}: {why}"),
                );
                return Ok(None);
            }
        }
        Ok(Some(json!(found).to_string()))
    }

    /// START, the write address and `write`; then, if `count` is not 0, a repeated
    /// START, the read address and `count` bytes; STOP. With nothing to write the
    /// read address comes first. `None` if the device refused.
    async fn transfer(&mut self, address: u8, write: &[u8], count: u16) -> Result<Option<Vec<u8>>> {
        if !self.bus_is_ready().await? {
            return Ok(None);
        }
        let mut bytes = vec![address << 1];
        bytes.extend_from_slice(write);
        match self.data(&bytes, count, true, true).await? {
            Ok(data) => Ok(Some(data)),
            Err(why) => {
                let released = self.release().await?;
                let partial = if write.len() > 1 || (count == 0 && !write.is_empty()) {
                    "; some bytes may have been written"
                } else {
                    ""
                };
                let note = if released.is_ok() {
                    ""
                } else {
                    "; the bus was not released"
                };
                self.refuse(
                    -240,
                    format!(
                        "Hardware error; transfer with I2C address 0x{address:02X} failed: {why}{partial}{note}"
                    ),
                );
                Ok(None)
            }
        }
    }

    /// Run one VL53L0X step. A refused transfer aborts the step, releases the
    /// bus and is reported like an instrument error; the link stays open.
    async fn sensor(&mut self, command: Command) -> Result<Option<String>> {
        if !self.bus_is_ready().await? {
            return Ok(None);
        }
        let outcome = match command {
            Command::RangingStart => self.ranging_start().await,
            Command::RangingDistance => self.ranging_distance().await,
            _ => self.ranging_stop().await,
        };
        match outcome {
            Ok(answer) => Ok(answer),
            Err(Step::Link(e)) => Err(e),
            Err(Step::Refused(why)) => {
                let _ = self.release().await?;
                self.refuse(-240, format!("Hardware error; VL53L0X at 0x29: {why}"));
                Ok(None)
            }
        }
    }

    async fn tof_write(&mut self, register: u8, values: &[u8]) -> Steps<()> {
        let mut write = vec![tof::ADDRESS << 1, register];
        write.extend_from_slice(values);
        self.data(&write, 0, true, true)
            .await?
            .map(|_| ())
            .map_err(|why| Step::Refused(format!("write to 0x{register:02X}: {why}")))
    }

    async fn tof_writes(&mut self, pairs: &[(u8, u8)]) -> Steps<()> {
        for &(register, value) in pairs {
            self.tof_write(register, &[value]).await?;
        }
        Ok(())
    }

    async fn tof_read(&mut self, register: u8, count: u16) -> Steps<Vec<u8>> {
        self.data(&[tof::ADDRESS << 1, register], count, true, true)
            .await?
            .map_err(|why| Step::Refused(format!("read of 0x{register:02X}: {why}")))
    }

    async fn tof_reg(&mut self, register: u8) -> Steps<u8> {
        Ok(self.tof_read(register, 1).await?[0])
    }

    async fn tof_wait(&mut self, register: u8, done: fn(u8) -> bool, what: &str) -> Steps<u8> {
        for _ in 0..POLLS {
            let value = self.tof_reg(register).await?;
            if done(value) {
                return Ok(value);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Err(Step::Refused(format!("timed out waiting for {what}")))
    }

    /// Reference SPAD count and type, from the sensor's non-volatile memory.
    async fn tof_spad_info(&mut self) -> Steps<(u8, bool)> {
        self.tof_writes(&[(0x80, 0x01), (0xFF, 0x01), (0x00, 0x00), (0xFF, 0x06)])
            .await?;
        let v = self.tof_reg(0x83).await?;
        self.tof_write(0x83, &[v | 0x04]).await?;
        self.tof_writes(&[
            (0xFF, 0x07),
            (0x81, 0x01),
            (0x80, 0x01),
            (0x94, 0x6B),
            (0x83, 0x00),
        ])
        .await?;
        self.tof_wait(0x83, |v| v != 0, "the SPAD information").await?;
        self.tof_write(0x83, &[0x01]).await?;
        let info = self.tof_reg(0x92).await?;
        self.tof_writes(&[(0x81, 0x00), (0xFF, 0x06)]).await?;
        let v = self.tof_reg(0x83).await?;
        self.tof_write(0x83, &[v & !0x04]).await?;
        self.tof_writes(&[(0xFF, 0x01), (0x00, 0x01), (0xFF, 0x00), (0x80, 0x00)])
            .await?;
        Ok((info & 0x7F, info & 0x80 != 0))
    }

    async fn tof_calibrate(&mut self, vhv: u8) -> Steps<()> {
        self.tof_write(tof::SYSRANGE_START, &[0x01 | vhv]).await?;
        self.tof_wait(
            tof::RESULT_INTERRUPT_STATUS,
            |v| v & 0x07 != 0,
            "a reference calibration",
        )
        .await?;
        self.tof_writes(&[(tof::SYSTEM_INTERRUPT_CLEAR, 0x01), (tof::SYSRANGE_START, 0x00)])
            .await
    }

    async fn ranging_start(&mut self) -> Steps<Option<String>> {
        // Read only, before the first write: another device may share the address.
        let id = self.tof_read(tof::IDENTIFICATION, 2).await?;
        if id != tof::ID {
            return Err(Step::Refused(format!(
                "the device is not a VL53L0X (ID {}, expected {}); nothing was written to it",
                hex(&id),
                hex(&tof::ID)
            )));
        }
        // Data init: 2.8 V I/O, standard I2C mode, and the stop variable.
        let pad = self.tof_reg(tof::PAD_SCL_SDA_EXTSUP_HV).await?;
        self.tof_write(tof::PAD_SCL_SDA_EXTSUP_HV, &[pad | 0x01]).await?;
        self.tof_writes(&[(0x88, 0x00), (0x80, 0x01), (0xFF, 0x01), (0x00, 0x00)])
            .await?;
        let stop = self.tof_reg(tof::STOP_VARIABLE).await?;
        self.tof_writes(&[(0x00, 0x01), (0xFF, 0x00), (0x80, 0x00)])
            .await?;
        // Disable the MSRC and pre-range signal rate checks; final range limit 0.25 MCPS.
        let msrc = self.tof_reg(tof::MSRC_CONFIG_CONTROL).await?;
        self.tof_write(tof::MSRC_CONFIG_CONTROL, &[msrc | 0x12]).await?;
        self.tof_write(tof::FINAL_RANGE_MIN_COUNT_RATE_RTN_LIMIT, &[0x00, 0x20])
            .await?;
        self.tof_write(tof::SYSTEM_SEQUENCE_CONFIG, &[0xFF]).await?;
        // Static init: reference SPADs, then the default tuning.
        let (count, aperture) = self.tof_spad_info().await?;
        let mut map = [0u8; 6];
        map.copy_from_slice(&self.tof_read(tof::SPAD_ENABLES_REF_0, 6).await?);
        self.tof_writes(&[
            (0xFF, 0x01),
            (tof::DYNAMIC_SPAD_REF_EN_START_OFFSET, 0x00),
            (tof::DYNAMIC_SPAD_NUM_REQUESTED_REF_SPAD, 0x2C),
            (0xFF, 0x00),
            (tof::REF_EN_START_SELECT, 0xB4),
        ])
        .await?;
        tof::select_reference_spads(&mut map, count, aperture);
        self.tof_write(tof::SPAD_ENABLES_REF_0, &map).await?;
        self.tof_writes(tof::TUNING).await?;
        // New-sample interrupt, active low, cleared.
        self.tof_write(tof::SYSTEM_INTERRUPT_CONFIG_GPIO, &[0x04]).await?;
        let gpio = self.tof_reg(tof::GPIO_HV_MUX_ACTIVE_HIGH).await?;
        self.tof_write(tof::GPIO_HV_MUX_ACTIVE_HIGH, &[gpio & !0x10])
            .await?;
        self.tof_write(tof::SYSTEM_INTERRUPT_CLEAR, &[0x01]).await?;
        // Reference calibration (VHV, then phase), then the usual sequence steps.
        self.tof_write(tof::SYSTEM_SEQUENCE_CONFIG, &[0x01]).await?;
        self.tof_calibrate(0x40).await?;
        self.tof_write(tof::SYSTEM_SEQUENCE_CONFIG, &[0x02]).await?;
        self.tof_calibrate(0x00).await?;
        self.tof_write(tof::SYSTEM_SEQUENCE_CONFIG, &[0xE8]).await?;
        // Continuous back-to-back ranging.
        self.tof_writes(&[
            (0x80, 0x01),
            (0xFF, 0x01),
            (0x00, 0x00),
            (tof::STOP_VARIABLE, stop),
        ])
        .await?;
        self.tof_writes(&[
            (0x00, 0x01),
            (0xFF, 0x00),
            (0x80, 0x00),
            (tof::SYSRANGE_START, 0x02),
        ])
        .await?;
        Ok(None)
    }

    async fn ranging_distance(&mut self) -> Steps<Option<String>> {
        self.tof_wait(
            tof::RESULT_INTERRUPT_STATUS,
            |v| v & 0x07 != 0,
            "a sample; call ranging.start",
        )
        .await?;
        let result = self.tof_read(tof::RESULT_RANGE_STATUS, 12).await?;
        self.tof_write(tof::SYSTEM_INTERRUPT_CLEAR, &[0x01]).await?;
        let status = result[0] >> 3 & 0x0F;
        let mm = u16::from_be_bytes([result[10], result[11]]);
        Ok(Some(
            json!({"distance_mm": mm, "range_status": status, "valid": status == tof::RANGE_VALID})
                .to_string(),
        ))
    }

    async fn ranging_stop(&mut self) -> Steps<Option<String>> {
        self.tof_writes(&[
            (tof::SYSRANGE_START, 0x01),
            (0xFF, 0x01),
            (0x00, 0x00),
            (tof::STOP_VARIABLE, 0x00),
            (0x00, 0x01),
            (0xFF, 0x00),
        ])
        .await?;
        Ok(None)
    }
}

fn is_mode(status: &Value, mode: &str) -> bool {
    status["mode"]
        .as_str()
        .is_some_and(|m| m.eq_ignore_ascii_case(mode))
}

/// Thousandths as a decimal number: 3395 is `3.395`.
fn units(thousandths: u64) -> String {
    format!("{}.{:03}", thousandths / 1000, thousandths % 1000)
}

/// Why the I2C lines cannot be used, if SDA or SCL is low while the bus is idle.
/// `None` also when the board reports no pin voltages.
fn low_lines(status: &Value) -> Option<String> {
    let mv = |pin: usize| status["pins"]["adc_mv"][pin].as_u64();
    let (sda, scl) = (mv(0)?, mv(1)?);
    let power = &status["power"];
    let vout = power["measured_mv"].as_u64().unwrap_or(0);
    // An I2C input is low below 30 % of its supply.
    let limit = (vout * 3 / 10).max(LINE_FLOOR_MV);
    if sda >= limit && scl >= limit {
        return None;
    }
    let advice = if power["enabled"] == true {
        "check the target's power, wiring and pull-ups (pullups.set), or switch the supply off and on"
    } else {
        "the supply is off: switch it on with power.set, or power the target"
    };
    Some(format!(
        "I2C lines low: SDA {sda} mV, SCL {scl} mV, VOUT {vout} mV; {advice}"
    ))
}

fn hex(data: &[u8]) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect()
}

/// Why a VL53L0X step stopped: a broken link, or a transfer the device refused.
enum Step {
    Link(Error),
    Refused(String),
}

impl From<Error> for Step {
    fn from(e: Error) -> Self {
        Self::Link(e)
    }
}

type Steps<T> = std::result::Result<T, Step>;

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // Refusals are queued like an instrument's error queue, for the SCPI client to collect.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            let reply = match self.errors.pop_front() {
                Some((code, why)) => format!("{code},\"{}\"", why.replace('"', "'")),
                None => "0,\"No error\"".into(),
            };
            self.responses.push_back(reply);
            return Ok(());
        }
        if !self.responses.is_empty() {
            return Err(Error::Unsupported("expected one BPIO2 query at a time".into()));
        }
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
        Err(Error::Unsupported("no BPIO2 block access".into()))
    }

    /// Return the board to its safe state if this session changed it. A session
    /// that only read leaves the board as it found it.
    async fn shut_down(&mut self) -> Result<()> {
        if !self.changed {
            return Ok(());
        }
        let why = match self
            .transact(configuration_request(Change::Safe), decode_configuration)
            .await
        {
            Ok(Ok(())) => {
                self.changed = false;
                return Ok(());
            }
            Ok(Err(why)) => why,
            Err(e) => e.to_string(),
        };
        Err(Error::Transport(format!(
            "the Bus Pirate could not be returned to its safe state ({why}); its supply may still be on. \
             Reconnect and run system.safe_state, or unplug the board"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bpio2::{
        ConfigurationResponse, ConfigurationResponseArgs, DataResponse, DataResponseArgs, ResponsePacketArgs,
        ResponsePacketContents, StatusResponse, StatusResponseArgs,
    };
    use tokio::io::{duplex, DuplexStream};

    const QUICK: Duration = Duration::from_secs(1);

    fn finish(
        b: &mut FlatBufferBuilder,
        kind: ResponsePacketContents,
        body: WIPOffset<UnionWIPOffset>,
    ) -> Vec<u8> {
        let p = ResponsePacket::create(
            b,
            &ResponsePacketArgs {
                contents_type: kind,
                contents: Some(body),
                error: None,
            },
        );
        b.finish(p, None);
        let mut frame = cobs::encode_vec(b.finished_data());
        frame.push(0);
        frame
    }

    fn status_reply(mode: &str) -> Vec<u8> {
        board_reply(mode, false, 0, None)
    }

    /// A status with the supply and, if given, the voltages of the pins.
    fn board_reply(mode: &str, on: bool, vout: u32, pins: Option<[u32; 8]>) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let mode = b.create_string(mode);
        let adc_mv = pins.map(|mv| b.create_vector(&mv));
        let s = StatusResponse::create(
            &mut b,
            &StatusResponseArgs {
                version_flatbuffers_major: 2,
                version_hardware_major: 5,
                mode_current: Some(mode),
                psu_enabled: on,
                psu_measured_mv: vout,
                psu_measured_ma: 2,
                adc_mv,
                ..Default::default()
            },
        );
        finish(&mut b, ResponsePacketContents::StatusResponse, s.as_union_value())
    }

    fn reply(case: &str) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let err = b.create_string("rejected");
        let (kind, body) = if case == "data" {
            (
                ResponsePacketContents::DataResponse,
                DataResponse::create(&mut b, &Default::default()).as_union_value(),
            )
        } else {
            let s = StatusResponse::create(
                &mut b,
                &StatusResponseArgs {
                    version_flatbuffers_major: if case == "version" { 3 } else { 2 },
                    version_hardware_major: if case == "hardware" { 6 } else { 5 },
                    error: (case == "status").then_some(err),
                    psu_measured_mv: 3210,
                    io_value: 42,
                    ..Default::default()
                },
            );
            (ResponsePacketContents::StatusResponse, s.as_union_value())
        };
        let p = ResponsePacket::create(
            &mut b,
            &ResponsePacketArgs {
                contents_type: kind,
                contents: Some(body),
                error: (case == "packet").then_some(err),
            },
        );
        b.finish(p, None);
        let mut frame = cobs::encode_vec(b.finished_data());
        frame.push(0);
        frame
    }

    fn config_reply(error: Option<&str>) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let error = error.map(|e| b.create_string(e));
        let c = ConfigurationResponse::create(&mut b, &ConfigurationResponseArgs { error });
        finish(
            &mut b,
            ResponsePacketContents::ConfigurationResponse,
            c.as_union_value(),
        )
    }

    fn data_reply(data: &[u8], error: Option<&str>) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let error = error.map(|e| b.create_string(e));
        let data_read = (!data.is_empty()).then(|| b.create_vector(data));
        let d = DataResponse::create(&mut b, &DataResponseArgs { error, data_read });
        finish(&mut b, ResponsePacketContents::DataResponse, d.as_union_value())
    }

    async fn next_request(peer: &mut DuplexStream) -> Vec<u8> {
        let mut frame = Vec::new();
        loop {
            let byte = peer.read_u8().await.unwrap();
            if byte == 0 {
                break;
            }
            frame.push(byte);
        }
        cobs::decode_vec(&frame).unwrap()
    }

    async fn expect_status(peer: &mut DuplexStream) {
        let bytes = next_request(peer).await;
        let p = flatbuffers::root::<RequestPacket>(&bytes).unwrap();
        assert_eq!((p.version_major(), p.minimum_version_minor()), (2, 0));
        assert!(p.contents_as_status_request().unwrap().query().is_none());
    }

    /// Every configuration the facade can emit touches only the allowed fields.
    fn assert_safe_configuration(bytes: &[u8]) -> String {
        let p = flatbuffers::root::<RequestPacket>(bytes).unwrap();
        let c = p.contents_as_configuration_request().unwrap();
        assert!(!c.hardware_bootloader() && !c.hardware_reset() && !c.hardware_selftest());
        // One pin at a time, except that the safe state makes every pin an input.
        if c.mode() == Some("HiZ") {
            assert_eq!((c.io_direction_mask(), c.io_direction()), (0xFF, 0));
        } else {
            assert!(c.io_direction_mask().count_ones() <= 1);
        }
        assert!(c.io_value_mask().count_ones() <= 1);
        assert_eq!(c.io_direction() & !c.io_direction_mask(), 0);
        assert_eq!(c.io_value() & !c.io_value_mask(), 0);
        assert!(c.led_color().is_none() && !c.led_resume() && c.print_string().is_none());
        assert!(!c.mode_bitorder_msb() && !c.mode_bitorder_lsb());
        if c.psu_enable() {
            assert!(PSU_MV_RANGE.contains(&c.psu_set_mv()));
            assert!(PSU_MA_RANGE.contains(&u32::from(c.psu_set_ma())));
        }
        match c.mode() {
            Some("I2C") => {
                let m = c.mode_configuration().unwrap();
                assert!(I2C_KHZ.contains(&(m.speed() / 1000)) && !m.clock_stretch());
            }
            Some("HiZ") => assert!(c.mode_configuration().is_some()),
            None => assert!(c.mode_configuration().is_none()),
            Some(other) => panic!("unexpected mode {other}"),
        }
        format!(
            "{:?} psu+{} psu-{} pull+{} pull-{}",
            c.mode(),
            c.psu_enable(),
            c.psu_disable(),
            c.pullup_enable(),
            c.pullup_disable()
        )
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(
            Command::parse("I2C:BEGIN 100"),
            Ok(Command::I2cBegin { khz: 100 })
        );
        assert_eq!(Command::parse("TOF:DISTANCE?"), Ok(Command::RangingDistance));
        assert_eq!(
            Command::parse("I2C:READ? 41 192 1"),
            Ok(Command::Read {
                address: 41,
                register: 192,
                count: 1
            })
        );
        assert_eq!(
            Command::parse("PSU:SET 1.8 0.3"),
            Ok(Command::PowerSet { mv: 1800, ma: 300 })
        );
        assert_eq!(
            Command::parse("PIN:OUT 7 ON"),
            Ok(Command::PinOutput { pin: 7, high: true })
        );
        assert_eq!(
            Command::parse("I2C:WRITE 41 00fF"),
            Ok(Command::Write {
                address: 41,
                data: vec![0, 0xFF]
            })
        );
        assert!(Command::parse(&format!("I2C:WRITE 41 {}", "00".repeat(MAX_WRITE))).is_ok());
        assert!(Command::parse(&format!("I2C:WRITE 41 {}", "00".repeat(MAX_WRITE + 1))).is_err());
        for bad in [
            "PSU:SET 0.7 0.05",
            "PSU:SET 5.1 0.05",
            "PSU:SET 3.3 0",
            "PSU:SET 3.3 0.501",
            "PSU:SET 3.3",
            "PSU:SET NaN 0.05",
            "PSU:SET -3.3 0.05",
            "PSU:SET 33e-1 0.05",
            "PIN:OUT 8 ON",
            "PIN:OUT 0 1",
            "PIN:OUT 0",
            "PIN:IN 8",
            "I2C:WRITE 41",
            "I2C:WRITE 41 0",
            "I2C:WRITE 41 0G",
            "I2C:WRITE 7 00",
            "I2C:TRANSFER? 41 00 0",
            "I2C:TRANSFER? 41 00 513",
            "I2C:RECEIVE? 41 0",
            "I2C:BEGIN 1001",
            "I2C:BEGIN 9",
            "I2C:BEGIN +50",
            "I2C:READ? 7 0 1",
            "I2C:READ? 120 0 1",
            "I2C:READ? 41 256 1",
            "I2C:READ? 41 0 0",
            "I2C:READ? 41 0 513",
            "I2C:READ? 0x29 0 1",
            "I2C:WRITE 41 0 1",
            "PSU:5V",
            "PSU:3V3 5000",
            "PULLUP",
            "SAFE;*RST",
            "i2c:scan?",
            "TOF:START 1",
            "TOF:WRITE 0 2",
            "TOF:DISTANCE",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn configuration_requests_touch_only_allowed_fields() {
        let cases = [
            (
                Change::PowerOn { mv: 5000, ma: 500 },
                "None psu+true psu-false pull+false pull-false",
            ),
            (
                Change::Pullups(true),
                "None psu+false psu-false pull+true pull-false",
            ),
            (
                Change::Pullups(false),
                "None psu+false psu-false pull+false pull-true",
            ),
            (
                Change::I2c { hz: 100_000 },
                "Some(\"I2C\") psu+false psu-false pull+false pull-false",
            ),
            (
                Change::Safe,
                "Some(\"HiZ\") psu+false psu-true pull+false pull-true",
            ),
        ];
        for (change, expected) in cases {
            let frame = configuration_request(change);
            let bytes = cobs::decode_vec(&frame[..frame.len() - 1]).unwrap();
            assert_eq!(assert_safe_configuration(&bytes), expected);
        }
        for (change, expected) in [
            (Change::PinLevel { pin: 3, high: true }, (0, 0, 8, 8)),
            (Change::PinLevel { pin: 3, high: false }, (0, 0, 8, 0)),
            (Change::PinDirection { pin: 7, output: true }, (128, 128, 0, 0)),
            (
                Change::PinDirection {
                    pin: 7,
                    output: false,
                },
                (128, 0, 0, 0),
            ),
        ] {
            let frame = configuration_request(change);
            let bytes = cobs::decode_vec(&frame[..frame.len() - 1]).unwrap();
            assert_safe_configuration(&bytes);
            assert_eq!(pin_fields(&bytes), expected);
        }
    }

    /// Direction mask and value, then level mask and value.
    fn pin_fields(bytes: &[u8]) -> (u8, u8, u8, u8) {
        let p = flatbuffers::root::<RequestPacket>(bytes).unwrap();
        let c = p.contents_as_configuration_request().unwrap();
        (
            c.io_direction_mask(),
            c.io_direction(),
            c.io_value_mask(),
            c.io_value(),
        )
    }

    #[tokio::test]
    async fn a_pin_gets_its_level_before_it_becomes_an_output() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            for _ in 0..2 {
                expect_status(&mut peer).await;
                peer.write_all(&status_reply("HiZ")).await.unwrap();
            }
            for expected in [(0, 0, 4, 4), (4, 4, 0, 0)] {
                assert_eq!(pin_fields(&next_request(&mut peer).await), expected);
                peer.write_all(&config_reply(None)).await.unwrap();
            }
            // In I2C mode IO1 is taken: only the mode is read.
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("I2C")).await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.write_message(b"PIN:OUT 2 ON").await.unwrap();
        assert_eq!(errors(&mut f).await, "0,\"No error\"");
        f.write_message(b"PIN:OUT 1 ON").await.unwrap();
        assert!(errors(&mut f).await.contains("IO1"));
        drop(f);
        device.await.unwrap();
    }

    #[tokio::test]
    async fn shutting_down_makes_a_changed_board_safe_and_leaves_an_unchanged_one_alone() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("HiZ")).await.unwrap();
            // The first shut_down sends nothing; next comes the supply.
            assert!(assert_safe_configuration(&next_request(&mut peer).await).contains("psu+true"));
            peer.write_all(&config_reply(None)).await.unwrap();
            for error in [Some("busy"), None] {
                assert_eq!(
                    assert_safe_configuration(&next_request(&mut peer).await),
                    "Some(\"HiZ\") psu+false psu-true pull+false pull-true"
                );
                peer.write_all(&config_reply(error)).await.unwrap();
            }
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.shut_down().await.unwrap();
        f.write_message(b"PSU:SET 5 0.1").await.unwrap();
        let refused = f.shut_down().await.unwrap_err().to_string();
        assert!(refused.contains("may still be on"), "{refused}");
        f.shut_down().await.unwrap();
        f.shut_down().await.unwrap();
        drop(f);
        device.await.unwrap();
        // With the link gone, the supply cannot be switched off, and that is said.
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("HiZ")).await.unwrap();
            next_request(&mut peer).await;
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        assert!(f.write_message(b"PSU:3V3").await.is_err());
        assert!(f.shut_down().await.is_err());
        device.await.unwrap();
    }

    #[test]
    fn data_requests_stay_within_scan_and_read_shapes() {
        for (write, read, start, stop) in [
            (vec![0x29 << 1], 0, true, true),
            (vec![0x29 << 1, 0xC0], 32, true, true),
            (vec![], 0, false, true),
        ] {
            let frame = data_request(&write, read, start, stop);
            let bytes = cobs::decode_vec(&frame[..frame.len() - 1]).unwrap();
            let p = flatbuffers::root::<RequestPacket>(&bytes).unwrap();
            let d = p.contents_as_data_request().unwrap();
            assert_eq!(
                d.data_write().map(|v| v.bytes().to_vec()).unwrap_or_default(),
                write
            );
            assert_eq!(
                (
                    d.bytes_read(),
                    d.start_main(),
                    d.stop_main(),
                    d.start_alt(),
                    d.stop_alt()
                ),
                (read, start, stop, false, false)
            );
        }
    }

    #[tokio::test]
    async fn fragmented_status_only_even_after_denied_writes() {
        let (host, mut peer) = duplex(7);
        let device = tokio::spawn(async move {
            for _ in 0..2 {
                expect_status(&mut peer).await;
                peer.write_all(&reply("ok")).await.unwrap();
            }
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        for bad in [
            "CONFIG",
            "DATA?",
            "DEVICE?;*RST",
            "POWER? 1",
            "raw",
            "*RST",
            "I2C:WRITE 41 0",
            "I2C:WRITE 7 00",
        ] {
            assert!(f.write_message(bad.as_bytes()).await.is_err());
        }
        f.write_message(b"DEVICE?").await.unwrap();
        let v: Value = serde_json::from_slice(&f.read_message(QUICK).await.unwrap()).unwrap();
        assert_eq!(v["power"]["measured_mv"], 3210);
        assert_eq!(v["pins"]["value_mask"], 42);
        drop(f);
        device.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_invalid_and_coalesced_replies() {
        let valid = reply("ok");
        for bad in [
            vec![8, 1, 0],
            vec![1, 0],
            vec![1; LIMIT],
            [valid.clone(), valid].concat(),
            reply("version"),
            reply("hardware"),
            reply("data"),
            reply("status"),
            reply("packet"),
        ] {
            let (host, mut peer) = duplex(LIMIT * 2);
            let device = tokio::spawn(async move {
                expect_status(&mut peer).await;
                peer.write_all(&bad).await.unwrap();
            });
            let err = Facade::connect(Box::new(host) as BoxStream, QUICK)
                .await
                .err()
                .unwrap();
            assert!(matches!(err, Error::Protocol(_) | Error::Unsupported(_)), "{err}");
            device.await.unwrap();
        }
    }

    /// Hands out one chunk per read. An empty queue is an expired read.
    #[derive(Default)]
    struct ScriptedPort {
        queued: usize,
        /// Bytes taken per write; unset, all of them.
        takes: Option<usize>,
        chunks: VecDeque<Vec<u8>>,
        written: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    }

    impl std::io::Read for ScriptedPort {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let chunk = self.chunks.pop_front().ok_or(std::io::ErrorKind::TimedOut)?;
            buffer[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    impl std::io::Write for ScriptedPort {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let n = self.takes.unwrap_or(bytes.len()).min(bytes.len());
            self.written.lock().unwrap().extend_from_slice(&bytes[..n]);
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl BlockingPort for ScriptedPort {
        fn queued(&mut self) -> std::io::Result<usize> {
            Ok(self.queued)
        }
        fn set_patience(&mut self, patience: Duration) -> std::io::Result<()> {
            assert!(!patience.is_zero());
            Ok(())
        }
    }

    fn scripted(chunks: &[&[u8]]) -> ScriptedPort {
        ScriptedPort {
            chunks: chunks.iter().map(|c| c.to_vec()).collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn a_blocking_port_reads_a_split_reply_and_fails_closed() {
        let ok = reply("ok");
        let (head, tail) = ok.split_at(7);
        let port = scripted(&[head, tail]);
        let written = port.written.clone();
        let mut f = Facade::connect(Box::new(port) as Box<dyn BlockingPort>, QUICK)
            .await
            .unwrap();
        assert_eq!(*written.lock().unwrap(), status_request());
        // No second reply: the read expires and the link is gone.
        assert!(matches!(f.status().await, Err(Error::Timeout(_))));
        assert!(matches!(f.status().await, Err(Error::Transport(_))));

        // A reply followed by more bytes is refused.
        let mut long = ok.clone();
        long.push(1);
        // So is an empty read, which means the board is gone.
        for port in [scripted(&[&long]), scripted(&[head, &[]])] {
            let link = Box::new(port) as Box<dyn BlockingPort>;
            assert!(Facade::connect(link, QUICK).await.is_err());
        }
    }

    #[tokio::test]
    async fn a_blocking_port_that_takes_a_request_in_parts_gets_all_of_it() {
        let mut port = scripted(&[&reply("ok")]);
        port.takes = Some(3);
        let written = port.written.clone();
        let link = Box::new(port) as Box<dyn BlockingPort>;
        assert!(Facade::connect(link, QUICK).await.is_ok());
        assert_eq!(*written.lock().unwrap(), status_request());
        let mut port = scripted(&[&reply("ok")]);
        port.takes = Some(0);
        let link = Box::new(port) as Box<dyn BlockingPort>;
        assert!(Facade::connect(link, QUICK).await.is_err());
    }

    #[tokio::test]
    async fn a_blocking_port_with_queued_bytes_is_refused_before_writing() {
        let mut port = scripted(&[&reply("ok")]);
        port.queued = 1;
        let written = port.written.clone();
        let link = Box::new(port) as Box<dyn BlockingPort>;
        assert!(matches!(
            Facade::connect(link, QUICK).await,
            Err(Error::Protocol(_))
        ));
        assert!(written.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unsolicited_and_disconnected_endpoints_fail_closed() {
        let (host, mut peer) = duplex(512);
        peer.write_all(&reply("ok")).await.unwrap();
        assert!(Facade::connect(Box::new(host) as BoxStream, QUICK).await.is_err());
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
        });
        assert!(matches!(
            Facade::connect(Box::new(host) as BoxStream, QUICK).await,
            Err(Error::Transport(_))
        ));
        device.await.unwrap();
    }

    #[tokio::test]
    async fn late_reply_cannot_reach_the_next_query() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&reply("ok")).await.unwrap();
            expect_status(&mut peer).await;
            peer
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.patience = Duration::from_millis(100);
        assert!(matches!(f.write_message(b"PINS?").await, Err(Error::Timeout(_))));
        let mut peer = device.await.unwrap();
        assert!(peer.write_all(&reply("ok")).await.is_err());
        assert!(matches!(
            f.write_message(b"POWER?").await,
            Err(Error::Transport(_))
        ));
    }

    async fn errors(f: &mut Facade) -> String {
        f.write_message(b"SYST:ERR?").await.unwrap();
        String::from_utf8(f.read_message(QUICK).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn refusals_are_queued_and_keep_the_link() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("HiZ")).await.unwrap();
            let request = next_request(&mut peer).await;
            assert_safe_configuration(&request);
            peer.write_all(&config_reply(Some("PSU Voltage out of range")))
                .await
                .unwrap();
            // A scan outside I2C mode checks the mode and stops there.
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("HiZ")).await.unwrap();
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("HiZ")).await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.write_message(b"PSU:3V3").await.unwrap();
        assert!(errors(&mut f).await.starts_with("-200,"));
        assert_eq!(errors(&mut f).await, "0,\"No error\"");
        f.write_message(b"I2C:SCAN?").await.unwrap();
        assert!(matches!(f.read_message(QUICK).await, Err(Error::Timeout(_))));
        assert!(errors(&mut f).await.contains("i2c.begin"));
        f.write_message(b"DEVICE?").await.unwrap();
        assert!(f.read_message(QUICK).await.is_ok());
        drop(f);
        device.await.unwrap();
    }

    #[tokio::test]
    async fn ranging_writes_nothing_to_a_device_that_is_not_the_sensor() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            for _ in 0..2 {
                expect_status(&mut peer).await;
                peer.write_all(&status_reply("I2C")).await.unwrap();
            }
            let read = next_request(&mut peer).await;
            let p = flatbuffers::root::<RequestPacket>(&read).unwrap();
            let d = p.contents_as_data_request().unwrap();
            assert_eq!(d.data_write().unwrap().bytes(), &[0x52, 0xC0]);
            peer.write_all(&data_reply(&[0xEE, 0x00], None)).await.unwrap();
            // Only the bare STOP follows.
            let stop = next_request(&mut peer).await;
            let p = flatbuffers::root::<RequestPacket>(&stop).unwrap();
            assert!(p.contents_as_data_request().unwrap().data_write().is_none());
            peer.write_all(&data_reply(&[], None)).await.unwrap();
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.write_message(b"TOF:START").await.unwrap();
        assert!(errors(&mut f).await.contains("not a VL53L0X"));
        drop(f);
        device.await.unwrap();
    }

    #[tokio::test]
    async fn a_bus_held_low_is_refused_before_any_traffic() {
        // SDA, SCL, supply on, VOUT, and what the error must say; "" when the bus may be used.
        let cases = [
            (46, 64, true, 3395, "pullups.set"),
            (46, 3350, true, 3395, "SDA 46 mV"),
            (3350, 900, true, 3395, "SCL 900 mV"),
            (40, 43, false, 41, "the supply is off"),
            (3350, 3348, true, 3395, ""),
            (780, 790, true, 800, ""),
            // Pull-ups fed by the target itself.
            (3300, 3300, false, 41, ""),
        ];
        for (sda, scl, on, vout, says) in cases {
            for command in ["I2C:SCAN?", "I2C:WRITE 41 00", "I2C:READ? 41 0 1", "TOF:START"] {
                let (host, mut peer) = duplex(512);
                let status = board_reply("I2C", on, vout, Some([sda, scl, 0, 0, 0, 0, 0, 0]));
                let device = tokio::spawn(async move {
                    // Connect and the check; a low line is looked at twice.
                    for _ in 0..if says.is_empty() { 2 } else { 3 } {
                        expect_status(&mut peer).await;
                        peer.write_all(&status).await.unwrap();
                    }
                    peer.read(&mut [0]).await.unwrap()
                });
                let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
                if says.is_empty() {
                    // The test's board hangs up on the first transfer.
                    let _ = f.write_message(command.as_bytes()).await;
                    assert!(device.await.unwrap() > 0, "{command}: nothing was sent");
                    continue;
                }
                f.write_message(command.as_bytes()).await.unwrap();
                let error = errors(&mut f).await;
                assert!(error.starts_with("-240,") && error.contains(says), "{error}");
                // Longer messages are cut short on their way to the client.
                assert!(error.len() < 200, "{} characters: {error}", error.len());
                drop(f);
                assert_eq!(device.await.unwrap(), 0, "{command}: bus traffic");
            }
        }
    }

    #[tokio::test]
    async fn a_line_that_is_still_rising_is_given_time() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            for mv in [40, 40, 3350] {
                expect_status(&mut peer).await;
                let status = board_reply("I2C", true, 3395, Some([mv; 8]));
                peer.write_all(&status).await.unwrap();
            }
            next_request(&mut peer).await;
            peer.write_all(&data_reply(&[0xAA], None)).await.unwrap();
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.write_message(b"I2C:RECEIVE? 41 1").await.unwrap();
        assert!(f.read_message(QUICK).await.is_ok());
        device.await.unwrap();
    }

    #[tokio::test]
    async fn single_readings_are_plain_numbers_in_base_units() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            for _ in 0..6 {
                expect_status(&mut peer).await;
                let status = board_reply("HiZ", true, 3395, Some([46, 0, 3391, 0, 0, 0, 0, 5109]));
                peer.write_all(&status).await.unwrap();
            }
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        for (query, answer) in [
            ("PSU:VOLT?", "3.395"),
            ("PSU:CURR?", "0.002"),
            ("PSU:STAT?", "ON"),
            ("PIN:VOLT? 0", "0.046"),
            ("PIN:VOLT? 7", "5.109"),
        ] {
            f.write_message(query.as_bytes()).await.unwrap();
            assert_eq!(f.read_message(QUICK).await.unwrap(), answer.as_bytes(), "{query}");
        }
        assert!(Command::parse("PIN:VOLT? 8").is_err());
        device.await.unwrap();
    }

    #[tokio::test]
    async fn a_nack_is_followed_by_a_stop_and_a_short_reply_drops_the_link() {
        let (host, mut peer) = duplex(512);
        let device = tokio::spawn(async move {
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("I2C")).await.unwrap();
            // Read with a NACK, then the STOP-only release.
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("I2C")).await.unwrap();
            let read = next_request(&mut peer).await;
            let p = flatbuffers::root::<RequestPacket>(&read).unwrap();
            let d = p.contents_as_data_request().unwrap();
            assert_eq!(d.data_write().unwrap().bytes(), &[0x52, 0xC0]);
            assert_eq!(d.bytes_read(), 2);
            peer.write_all(&data_reply(&[], Some("Protocol request failed")))
                .await
                .unwrap();
            let stop = next_request(&mut peer).await;
            let p = flatbuffers::root::<RequestPacket>(&stop).unwrap();
            let d = p.contents_as_data_request().unwrap();
            assert!(d.data_write().is_none() && !d.start_main() && d.stop_main() && d.bytes_read() == 0);
            peer.write_all(&data_reply(&[], None)).await.unwrap();
            // A reply one byte short is not trusted.
            expect_status(&mut peer).await;
            peer.write_all(&status_reply("I2C")).await.unwrap();
            next_request(&mut peer).await;
            peer.write_all(&data_reply(&[0xEE], None)).await.unwrap();
            peer
        });
        let mut f = Facade::connect(Box::new(host) as BoxStream, QUICK).await.unwrap();
        f.write_message(b"I2C:READ? 41 192 2").await.unwrap();
        assert!(f.read_message(QUICK).await.is_err());
        let error = errors(&mut f).await;
        assert!(error.starts_with("-240,") && error.contains("0x29"), "{error}");
        assert!(matches!(
            f.write_message(b"I2C:READ? 41 192 2").await,
            Err(Error::Protocol(_))
        ));
        let _peer = device.await.unwrap();
        assert!(matches!(
            f.write_message(b"DEVICE?").await,
            Err(Error::Transport(_))
        ));
    }
}

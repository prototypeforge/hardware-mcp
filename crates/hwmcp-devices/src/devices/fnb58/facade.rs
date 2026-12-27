//! FNIRSI FNB58 USB tester: its HID protocol, and a façade that lets it be read
//! with text messages like every other instrument.
//!
//! Reports are 64 bytes: `AA`, a type, the payload, and a CRC-8 (polynomial
//! 0x39, initial value 0x42, not reflected) of every byte but the first and
//! the last, in the last. The host sends `AA 81` and `AA 82` twice to start;
//! the meter then sends reports of type `04`, each with four samples taken
//! 10 ms apart, and keeps doing so while the host sends `AA 83` at least about
//! every 1.5 s. One sample is 15 bytes: voltage and current as little-endian
//! 32-bit numbers in 10 µV and 10 µA, D+ and D− as 16-bit numbers in mV, one
//! byte of unknown meaning, and the temperature as a 16-bit number in 0.1 °C.
//! The meter does not count energy or charge over USB: the façade adds them up
//! from the samples, 10 ms each, from connecting or from the last `ACC:RES`.
//!
//! Written from baryluk's `fnirsi-usb-power-data-logger` (MIT) and checked
//! against one FNB58. Nothing is known over USB that changes the meter's
//! settings or triggers a fast-charge protocol, so there is none here.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `SN?` | model name, and the USB serial number |
//! | `STATUS?` | the latest readings, the counters and the link statistics, as JSON |
//! | `MEAS:VOLT?`, `MEAS:CURR?`, `MEAS:POW?` | voltage, current and power, mean of the latest four samples (40 ms) |
//! | `MEAS:DP?`, `MEAS:DN?` | D+ and D− voltages |
//! | `MEAS:TEMP?` | the meter's temperature |
//! | `MEAS:CHAR?`, `MEAS:ENER?`, `MEAS:TIME?` | charge (Ah) and energy (Wh) counted, and for how long (s) |
//! | `ACC:RES` | start counting charge and energy again from zero |
//! | `TRACE? <s>` | the last `s` seconds of samples at 100 per second, up to 10 s, as JSON |
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::{BoxStream, Transport};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Its USB id.
pub const VENDOR: u16 = 0x2e3c;
pub const PRODUCT: u16 = 0x5558;
/// Bytes in one report, either way.
pub const REPORT: usize = 64;
/// Samples per second.
pub const RATE: f64 = 100.0;
/// Samples in one report of readings.
pub const PER_REPORT: usize = 4;
/// The most a trace holds: 10 s.
pub const HISTORY: usize = 1000;

const HEADER: u8 = 0xAA;
pub const INIT: u8 = 0x81;
pub const START: u8 = 0x82;
pub const REFRESH: u8 = 0x83;
pub const READINGS: u8 = 0x04;
/// Sent once after `INIT`; what it holds is not known.
pub const INFO: u8 = 0x03;

/// How often the meter is told to keep sending. It stops about 1.5 s after the last time.
const REFRESH_EVERY: Duration = Duration::from_millis(1000);
/// Readings older than this mean the meter stopped sending.
const STALE: Duration = Duration::from_millis(1500);

/// CRC-8, polynomial 0x39, initial value 0x42, not reflected, no final XOR.
pub fn crc8(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0x42, |mut crc, &b| {
        crc ^= b;
        for _ in 0..8 {
            crc = if crc & 0x80 != 0 {
                (crc << 1) ^ 0x39
            } else {
                crc << 1
            };
        }
        crc
    })
}

/// A report with `kind` and `payload`, padded with zeros and checked.
pub fn report(kind: u8, payload: &[u8]) -> [u8; REPORT] {
    let mut r = [0u8; REPORT];
    r[0] = HEADER;
    r[1] = kind;
    r[2..2 + payload.len()].copy_from_slice(payload);
    r[REPORT - 1] = crc8(&r[1..REPORT - 1]);
    r
}

/// One sample, in volts, amperes and degrees Celsius.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    pub volts: f64,
    pub amps: f64,
    pub dplus: f64,
    pub dminus: f64,
    pub celsius: f64,
}

impl Sample {
    fn parse(b: &[u8]) -> Self {
        let i32_at = |at: usize| i32::from_le_bytes(b[at..at + 4].try_into().unwrap());
        let u16_at = |at: usize| u16::from_le_bytes([b[at], b[at + 1]]);
        Self {
            volts: f64::from(i32_at(0)) / 100_000.0,
            amps: f64::from(i32_at(4)) / 100_000.0,
            dplus: f64::from(u16_at(8)) / 1000.0,
            dminus: f64::from(u16_at(10)) / 1000.0,
            celsius: f64::from(u16_at(13)) / 10.0,
        }
    }

    /// The 15 bytes the meter sends for this sample.
    pub fn encode(&self) -> [u8; 15] {
        let mut b = [0u8; 15];
        b[0..4].copy_from_slice(&((self.volts * 100_000.0).round() as i32).to_le_bytes());
        b[4..8].copy_from_slice(&((self.amps * 100_000.0).round() as i32).to_le_bytes());
        b[8..10].copy_from_slice(&((self.dplus * 1000.0).round() as u16).to_le_bytes());
        b[10..12].copy_from_slice(&((self.dminus * 1000.0).round() as u16).to_le_bytes());
        b[12] = 1;
        b[13..15].copy_from_slice(&((self.celsius * 10.0).round() as u16).to_le_bytes());
        b
    }
}

/// A report of four samples, as the meter sends it.
pub fn readings(samples: &[Sample; PER_REPORT]) -> [u8; REPORT] {
    let mut payload = [0u8; 60];
    for (i, s) in samples.iter().enumerate() {
        payload[15 * i..15 * (i + 1)].copy_from_slice(&s.encode());
    }
    report(READINGS, &payload)
}

/// What one report holds.
#[derive(Debug, PartialEq)]
pub enum Report {
    Readings([Sample; PER_REPORT]),
    Other { kind: u8, bytes: Vec<u8> },
}

/// Read one report. A wrong header or checksum is an error.
pub fn parse(r: &[u8]) -> Result<Report> {
    if r.len() != REPORT || r[0] != HEADER {
        return Err(Error::Protocol("FNB58 report does not start with AA".into()));
    }
    if crc8(&r[1..REPORT - 1]) != r[REPORT - 1] {
        return Err(Error::Protocol("FNB58 report checksum does not match".into()));
    }
    Ok(match r[1] {
        READINGS => Report::Readings(std::array::from_fn(|i| Sample::parse(&r[2 + 15 * i..]))),
        kind => Report::Other {
            kind,
            bytes: r.to_vec(),
        },
    })
}

/// What the façade understands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Model,
    Serial,
    Status,
    Volts,
    Amps,
    Watts,
    DPlus,
    DMinus,
    Temperature,
    Charge,
    Energy,
    Counted,
    Reset,
    /// The last this many samples.
    Trace(usize),
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let text = text.trim();
        let (head, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let rest = rest.trim();
        let command = match head.to_ascii_uppercase().as_str() {
            "TRACE?" => {
                let seconds: f64 = rest
                    .trim_end_matches('s')
                    .parse()
                    .map_err(|_| format!("TRACE? needs a number of seconds, not {rest:?}"))?;
                let max = HISTORY as f64 / RATE;
                if !(seconds > 0.0 && seconds <= max) {
                    return Err(format!("a trace is up to {max} s long, not {seconds} s"));
                }
                return Ok(Self::Trace(((seconds * RATE).round() as usize).clamp(1, HISTORY)));
            }
            "MODEL?" => Self::Model,
            "SN?" => Self::Serial,
            "STATUS?" => Self::Status,
            "MEAS:VOLT?" => Self::Volts,
            "MEAS:CURR?" => Self::Amps,
            "MEAS:POW?" => Self::Watts,
            "MEAS:DP?" => Self::DPlus,
            "MEAS:DN?" => Self::DMinus,
            "MEAS:TEMP?" => Self::Temperature,
            "MEAS:CHAR?" => Self::Charge,
            "MEAS:ENER?" => Self::Energy,
            "MEAS:TIME?" => Self::Counted,
            "ACC:RES" => Self::Reset,
            _ => return Err(format!("{text:?} is not in the FNB58 facade dialect")),
        };
        if !rest.is_empty() {
            return Err(format!("{head} takes no argument"));
        }
        Ok(command)
    }
}

/// Whether `command` is in the façade's dialect, for the driver lint.
pub fn allowed(command: &str) -> bool {
    Command::parse(command).is_ok()
}

/// What the reading task keeps.
#[derive(Default)]
struct Meter {
    latest: Option<[Sample; PER_REPORT]>,
    received: Option<Instant>,
    history: VecDeque<Sample>,
    samples: u64,
    bad_reports: u64,
    charge_as: f64,
    energy_ws: f64,
    counted: u64,
    failure: Option<String>,
}

impl Meter {
    fn take(&mut self, samples: [Sample; PER_REPORT]) {
        for s in samples {
            if self.history.len() == HISTORY {
                self.history.pop_front();
            }
            self.history.push_back(s);
            self.charge_as += s.amps / RATE;
            self.energy_ws += s.volts * s.amps / RATE;
        }
        self.samples += PER_REPORT as u64;
        self.counted += PER_REPORT as u64;
        self.latest = Some(samples);
        self.received = Some(Instant::now());
    }
}

fn number(value: f64) -> Value {
    serde_json::Number::from_f64((value * 1e9).round() / 1e9)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

fn text(value: f64) -> String {
    number(value).to_string()
}

/// Read reports and tell the meter to keep sending, until the link fails.
async fn run(mut stream: BoxStream, meter: Arc<Mutex<Meter>>) {
    let mut buffer = Vec::with_capacity(4 * REPORT);
    let mut chunk = [0u8; 4 * REPORT];
    let mut refresh = tokio::time::interval(REFRESH_EVERY);
    refresh.tick().await;
    let failure = loop {
        tokio::select! {
            read = stream.read(&mut chunk) => match read {
                Ok(0) => break "the FNB58 link closed".to_string(),
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    let mut meter = meter.lock().unwrap();
                    while buffer.len() >= REPORT {
                        // Out of step: skip to the next header.
                        if buffer[0] != HEADER {
                            let skip = buffer.iter().position(|&b| b == HEADER).unwrap_or(buffer.len());
                            buffer.drain(..skip);
                            meter.bad_reports += 1;
                            continue;
                        }
                        match parse(&buffer[..REPORT]) {
                            Ok(Report::Readings(samples)) => meter.take(samples),
                            Ok(Report::Other { .. }) => {}
                            Err(_) => meter.bad_reports += 1,
                        }
                        buffer.drain(..REPORT);
                    }
                }
                Err(e) => break format!("reading the FNB58 failed: {e}"),
            },
            _ = refresh.tick() => {
                if let Err(e) = stream.write_all(&report(REFRESH, &[])).await {
                    break format!("writing to the FNB58 failed: {e}");
                }
            }
        }
    };
    meter.lock().unwrap().failure = Some(failure);
}

pub struct Facade {
    meter: Arc<Mutex<Meter>>,
    task: JoinHandle<()>,
    serial: String,
    responses: VecDeque<String>,
    errors: VecDeque<(i32, String)>,
}

impl Facade {
    /// Start the meter's readings and wait for the first ones.
    pub async fn connect(mut stream: BoxStream, serial: Option<String>, patience: Duration) -> Result<Self> {
        let sent = async {
            for kind in [INIT, START, START] {
                stream.write_all(&report(kind, &[])).await?;
            }
            stream.flush().await
        };
        tokio::time::timeout(patience, sent)
            .await
            .map_err(|_| Error::Timeout(patience.as_millis() as u64))?
            .map_err(|e| Error::Transport(format!("cannot start the FNB58: {e}")))?;
        let meter = Arc::new(Mutex::new(Meter::default()));
        let task = tokio::spawn(run(stream, meter.clone()));
        let f = Self {
            meter,
            task,
            serial: serial.unwrap_or_default(),
            responses: VecDeque::new(),
            errors: VecDeque::new(),
        };
        let deadline = Instant::now() + patience;
        loop {
            {
                let meter = f.meter.lock().unwrap();
                if meter.latest.is_some() {
                    break;
                }
                if let Some(why) = &meter.failure {
                    return Err(Error::Transport(why.clone()));
                }
            }
            if Instant::now() >= deadline {
                return Err(Error::Timeout(patience.as_millis() as u64));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(f)
    }

    /// The latest four samples, or why there are none.
    fn latest(meter: &Meter) -> Result<[Sample; PER_REPORT]> {
        if let Some(why) = &meter.failure {
            return Err(Error::Transport(format!("{why}; reconnect the FNB58")));
        }
        match (meter.latest, meter.received) {
            (Some(samples), Some(at)) if at.elapsed() < STALE => Ok(samples),
            _ => Err(Error::Timeout(STALE.as_millis() as u64)),
        }
    }

    fn run(&mut self, command: Command) -> Result<Option<String>> {
        let mut meter = self.meter.lock().unwrap();
        let mean = |samples: &[Sample; PER_REPORT], f: fn(&Sample) -> f64| {
            samples.iter().map(f).sum::<f64>() / PER_REPORT as f64
        };
        Ok(Some(match command {
            Command::Model => "FNB58".into(),
            Command::Serial => self.serial.clone(),
            Command::Reset => {
                meter.charge_as = 0.0;
                meter.energy_ws = 0.0;
                meter.counted = 0;
                return Ok(None);
            }
            Command::Charge => text(meter.charge_as / 3600.0),
            Command::Energy => text(meter.energy_ws / 3600.0),
            Command::Counted => text(meter.counted as f64 / RATE),
            Command::Trace(count) => {
                Self::latest(&meter)?;
                let skip = meter.history.len().saturating_sub(count);
                let column = |f: fn(&Sample) -> f64| -> Vec<Value> {
                    meter.history.iter().skip(skip).map(|s| number(f(s))).collect()
                };
                json!({
                    "rate_hz": RATE,
                    "volts": column(|s| s.volts),
                    "amps": column(|s| s.amps),
                    "dplus_v": column(|s| s.dplus),
                    "dminus_v": column(|s| s.dminus),
                })
                .to_string()
            }
            Command::Status => {
                let s = Self::latest(&meter)?;
                json!({
                    "volts": number(mean(&s, |s| s.volts)),
                    "amps": number(mean(&s, |s| s.amps)),
                    "watts": number(mean(&s, |s| s.volts * s.amps)),
                    "dplus_v": number(s[PER_REPORT - 1].dplus),
                    "dminus_v": number(s[PER_REPORT - 1].dminus),
                    "temperature_c": number(s[PER_REPORT - 1].celsius),
                    "charge_ah": number(meter.charge_as / 3600.0),
                    "energy_wh": number(meter.energy_ws / 3600.0),
                    "counted_s": number(meter.counted as f64 / RATE),
                    "samples": meter.samples,
                    "bad_reports": meter.bad_reports,
                })
                .to_string()
            }
            reading => {
                let s = Self::latest(&meter)?;
                let last = s[PER_REPORT - 1];
                text(match reading {
                    Command::Volts => mean(&s, |s| s.volts),
                    Command::Amps => mean(&s, |s| s.amps),
                    Command::Watts => mean(&s, |s| s.volts * s.amps),
                    Command::DPlus => last.dplus,
                    Command::DMinus => last.dminus,
                    _ => last.celsius,
                })
            }
        }))
    }
}

impl Drop for Facade {
    /// Stop reading; the meter stops sending by itself about 1.5 s later.
    fn drop(&mut self) {
        self.task.abort();
    }
}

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
            return Err(Error::Unsupported("expected one FNB58 query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        if let Some(answer) = self.run(command)? {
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
        Err(Error::Unsupported("no FNB58 block access".into()))
    }

    async fn shut_down(&mut self) -> Result<()> {
        self.task.abort();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    const QUICK: Duration = Duration::from_millis(500);

    fn sample(volts: f64, amps: f64) -> Sample {
        Sample {
            volts,
            amps,
            dplus: 2.698,
            dminus: 2.686,
            celsius: 28.6,
        }
    }

    async fn request(peer: &mut DuplexStream) -> [u8; REPORT] {
        let mut r = [0u8; REPORT];
        peer.read_exact(&mut r).await.unwrap();
        r
    }

    /// Answer the start like the meter does, and send `reports` of readings.
    async fn meter(peer: &mut DuplexStream, reports: &[[Sample; PER_REPORT]]) {
        for kind in [INIT, START, START] {
            assert_eq!(request(peer).await, report(kind, &[]));
        }
        peer.write_all(&report(INFO, &[2, 0, 0, 0, 0x3a])).await.unwrap();
        for r in reports {
            peer.write_all(&readings(r)).await.unwrap();
        }
    }

    #[test]
    fn commands_carry_the_published_checksums() {
        // The logger sends these bytes verbatim.
        assert_eq!(report(INIT, &[])[63], 0x8E);
        assert_eq!(report(START, &[])[63], 0x96);
        assert_eq!(report(REFRESH, &[])[63], 0x9E);
        // The check value of this CRC-8 for "123456789".
        assert_eq!(crc8(b"123456789"), 0x4B);
    }

    #[test]
    fn a_report_from_the_meter_is_read() {
        // Bytes of one sample from a real FNB58: 5.08218 V, 0 A, D+ 2.698 V, D- 2.686 V, 28.6 °C.
        let one = sample(5.08218, 0.0);
        let r = readings(&[one; PER_REPORT]);
        assert_eq!(&r[2..17], &one.encode());
        assert_eq!(parse(&r).unwrap(), Report::Readings([one; PER_REPORT]));
        let mut broken = r;
        broken[5] ^= 1;
        assert!(parse(&broken).is_err());
        // A real type 03 report, sent once after the start.
        let info = hex("aa03020000003a0076002fa501000e000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000b7");
        assert!(matches!(parse(&info).unwrap(), Report::Other { kind: INFO, .. }));
        // A negative current is read as one, not as 42 949 A.
        let back = sample(5.0, -0.25);
        assert_eq!(parse(&readings(&[back; 4])).unwrap(), Report::Readings([back; 4]));
    }

    fn hex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_only_the_facade_dialect() {
        assert_eq!(Command::parse("MEAS:VOLT?"), Ok(Command::Volts));
        assert_eq!(Command::parse("TRACE? 0.5"), Ok(Command::Trace(50)));
        assert_eq!(Command::parse("TRACE? 10s"), Ok(Command::Trace(1000)));
        assert!(Command::parse("TRACE? 11").is_err());
        assert!(Command::parse("TRACE? 0").is_err());
        assert!(Command::parse("MEAS:VOLT? 1").is_err());
        assert!(Command::parse("*RST").is_err());
        assert!(allowed("ACC:RES") && !allowed("ACC:RES 1"));
    }

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes()).await.unwrap();
        String::from_utf8(f.read_message(QUICK).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn readings_are_averaged_counted_and_traced() {
        let (host, mut peer) = duplex(64 * REPORT);
        let reports = [
            [
                sample(5.0, 1.0),
                sample(5.0, 1.0),
                sample(5.0, 1.0),
                sample(5.0, 1.0),
            ],
            [
                sample(5.0, 1.0),
                sample(5.2, 2.0),
                sample(5.2, 2.0),
                sample(5.2, 2.0),
            ],
        ];
        let supply = tokio::spawn(async move {
            meter(&mut peer, &reports).await;
            peer
        });
        let mut f = Facade::connect(Box::new(host), Some("0C9D".into()), QUICK)
            .await
            .unwrap();
        let _peer = supply.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ask(&mut f, "MODEL?").await, "FNB58");
        assert_eq!(ask(&mut f, "SN?").await, "0C9D");
        assert_eq!(ask(&mut f, "MEAS:VOLT?").await, "5.15");
        assert_eq!(ask(&mut f, "MEAS:CURR?").await, "1.75");
        assert_eq!(ask(&mut f, "MEAS:TEMP?").await, "28.6");
        // 5 samples of 1 A and 3 of 2 A, 10 ms each: 0.11 As.
        let status: Value = serde_json::from_str(&ask(&mut f, "STATUS?").await).unwrap();
        assert_eq!(status["samples"], 8);
        assert!((status["charge_ah"].as_f64().unwrap() * 3600.0 - 0.11).abs() < 1e-5);
        assert_eq!(ask(&mut f, "MEAS:TIME?").await, "0.08");
        let trace: Value = serde_json::from_str(&ask(&mut f, "TRACE? 0.03").await).unwrap();
        assert_eq!(trace["amps"], json!([2.0, 2.0, 2.0]));
        f.write_message(b"ACC:RES").await.unwrap();
        assert_eq!(ask(&mut f, "MEAS:ENER?").await, "0.0");
        assert_eq!(ask(&mut f, "SYST:ERR?").await, "0,\"No error\"");
    }

    #[tokio::test]
    async fn bad_reports_are_skipped_and_counted() {
        let (host, mut peer) = duplex(64 * REPORT);
        let supply = tokio::spawn(async move {
            meter(&mut peer, &[]).await;
            let mut bad = readings(&[sample(9.0, 9.0); 4]);
            bad[10] ^= 0xFF;
            peer.write_all(&bad).await.unwrap();
            // Out of step by three bytes.
            peer.write_all(&[1, 2, 3]).await.unwrap();
            peer.write_all(&readings(&[sample(5.0, 0.5); 4])).await.unwrap();
            peer
        });
        let mut f = Facade::connect(Box::new(host), None, QUICK).await.unwrap();
        let _peer = supply.await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(ask(&mut f, "MEAS:VOLT?").await, "5.0");
        let status: Value = serde_json::from_str(&ask(&mut f, "STATUS?").await).unwrap();
        assert_eq!(
            (status["samples"].as_u64(), status["bad_reports"].as_u64()),
            (Some(4), Some(2))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_meter_is_kept_sending_and_silence_is_reported() {
        let (host, mut peer) = duplex(64 * REPORT);
        let supply = tokio::spawn(async move {
            meter(&mut peer, &[[sample(5.0, 0.0); 4]]).await;
            // The host tells it to keep sending once a second.
            for _ in 0..2 {
                assert_eq!(request(&mut peer).await, report(REFRESH, &[]));
            }
            peer
        });
        let mut f = Facade::connect(Box::new(host), None, QUICK).await.unwrap();
        let peer = supply.await.unwrap();
        // Nothing has come for over 1.5 s.
        f.write_message(b"MEAS:VOLT?").await.unwrap_err();
        drop(peer);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let lost = f.write_message(b"MEAS:VOLT?").await.unwrap_err();
        assert!(
            matches!(&lost, Error::Transport(why) if why.contains("reconnect")),
            "{lost:?}"
        );
    }

    #[tokio::test]
    async fn a_meter_that_sends_nothing_is_not_connected() {
        let (host, mut peer) = duplex(64 * REPORT);
        let _quiet = tokio::spawn(async move {
            let mut sink = [0u8; 3 * REPORT];
            peer.read_exact(&mut sink).await.unwrap();
            peer
        });
        let failed = Facade::connect(Box::new(host), None, Duration::from_millis(100)).await;
        assert!(matches!(failed, Err(Error::Timeout(100))), "{:?}", failed.err());
    }
}

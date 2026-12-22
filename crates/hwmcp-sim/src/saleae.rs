//! A simulated Logic 2 automation server with one analyzer: gRPC over an
//! in-memory stream, captures handed over as files like the real one.
//!
//! Digital channels 0 to 7 carry square waves of 1 kHz, 2 kHz, ... 8 kHz, high
//! for a quarter of the period; the others stay low. Every analog channel is a
//! 50 Hz sine of 1 V amplitude around 1.65 V. Captures end at once, whatever
//! their length. Any decoder finds the same three frames.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use hwmcp_protocol::saleae::grpc::{frame, unframe};
use hwmcp_protocol::saleae::proto::{
    self, capture_mode::Mode, device_configuration::Device as Configuration, export_channels::Channels,
    mso_channel::Channel, mso_trigger::Trigger, setting, DeviceType,
};
use hwmcp_transport::BoxStream;
use prost::Message;

pub const DEVICE_ID: &str = "5A1EAE";
/// How long a capture that was started and stopped by hand is.
pub const MANUAL_SECONDS: f64 = 0.5;
const RATES: [u32; 6] = [1_000, 125_000, 1_000_000, 2_500_000, 10_000_000, 25_000_000];

struct Capture {
    seconds: f64,
    digital: BTreeSet<u32>,
    analog: BTreeSet<u32>,
    analog_rate: u32,
    never_ends: bool,
    analyzers: BTreeSet<u64>,
}

/// What the server was asked, for tests.
#[derive(Default)]
pub struct Log {
    pub started: Vec<proto::StartCaptureRequest>,
    pub analyzers: Vec<proto::AddAnalyzerRequest>,
    /// Captures not closed yet.
    pub open: BTreeSet<u64>,
}

pub struct Server {
    kind: DeviceType,
    next: u64,
    captures: BTreeMap<u64, Capture>,
    log: Arc<Mutex<Log>>,
}

type Answer = Result<Vec<u8>, (u32, String)>;

fn refuse<T>(code: u32, why: impl Into<String>) -> Result<T, (u32, String)> {
    // gRPC status ABORTED, with Saleae's error code in the message.
    Err((10, format!("{code}: {}", why.into())))
}

fn invalid<T>(why: impl Into<String>) -> Result<T, (u32, String)> {
    refuse(10, why)
}

fn mso_index(channel: &proto::MsoChannel) -> Option<(bool, u32)> {
    match channel.channel.as_ref()? {
        Channel::Scope(c) => Some((c.r#type == proto::SCOPE_ANALOG, c.index)),
        Channel::Instrument(c) => Some((false, c.port_index * 4 + c.index)),
    }
}

impl Server {
    fn devices(&self) -> Vec<proto::Device> {
        let probe = |port_index| proto::InstrumentInfo {
            port_index,
            instrument_type: 1,
        };
        vec![proto::Device {
            device_id: DEVICE_ID.into(),
            device_type: self.kind as i32,
            is_simulation: false,
            mso_device_info: (self.kind == DeviceType::LogicMso).then(|| proto::MsoDeviceInfo {
                connected_instruments: vec![probe(0), probe(1)],
                calibration_temperature_reached: true,
                ..Default::default()
            }),
        }]
    }

    fn answer(&mut self, method: &str, body: Bytes) -> Answer {
        fn read<M: Message + Default>(body: Bytes) -> Result<M, (u32, String)> {
            M::decode(body).map_err(|e| (13, e.to_string()))
        }
        let empty = || Ok(proto::Empty {}.encode_to_vec());
        match method {
            "GetAppInfo" => Ok(proto::GetAppInfoReply {
                app_info: Some(proto::AppInfo {
                    api_version: Some(proto::Version {
                        major: 1,
                        minor: 4,
                        patch: 0,
                    }),
                    application_version: "2.4.51".into(),
                    launch_pid: 1,
                }),
            }
            .encode_to_vec()),
            "GetDevices" => Ok(proto::GetDevicesReply {
                devices: self.devices(),
            }
            .encode_to_vec()),
            "StartCapture" => self.start(read(body)?),
            "WaitCapture" => {
                let request: proto::CaptureRequest = read(body)?;
                self.capture(request.capture_id)?;
                empty()
            }
            "StopCapture" => {
                let request: proto::CaptureRequest = read(body)?;
                self.capture(request.capture_id)?.never_ends = false;
                empty()
            }
            "CloseCapture" => {
                let request: proto::CaptureRequest = read(body)?;
                self.capture(request.capture_id)?;
                self.captures.remove(&request.capture_id);
                self.log.lock().unwrap().open.remove(&request.capture_id);
                empty()
            }
            "ExportRawDataBinary" => self.export(read(body)?),
            "AddAnalyzer" => {
                let request: proto::AddAnalyzerRequest = read(body)?;
                self.next += 1;
                let id = self.next;
                let capture = self.capture(request.capture_id)?;
                for (title, value) in &request.settings {
                    let channel = match value.value.as_ref() {
                        Some(setting::Value::Int(c)) if !title.starts_with("Bit") => *c as u32,
                        Some(setting::Value::Channel(c)) => mso_index(c).map_or(u32::MAX, |c| c.1),
                        _ => continue,
                    };
                    if !capture.digital.contains(&channel) {
                        return invalid(format!("{title}: channel {channel} was not recorded"));
                    }
                }
                capture.analyzers.insert(id);
                self.log.lock().unwrap().analyzers.push(request);
                Ok(proto::AddAnalyzerReply { analyzer_id: id }.encode_to_vec())
            }
            "RemoveAnalyzer" => {
                let request: proto::RemoveAnalyzerRequest = read(body)?;
                if !self
                    .capture(request.capture_id)?
                    .analyzers
                    .remove(&request.analyzer_id)
                {
                    return invalid("no such analyzer");
                }
                empty()
            }
            "ExportDataTableCsv" => {
                let request: proto::ExportDataTableCsvRequest = read(body)?;
                let capture = self.capture(request.capture_id)?;
                if !request
                    .analyzers
                    .iter()
                    .all(|a| capture.analyzers.contains(&a.analyzer_id))
                {
                    return invalid("no such analyzer");
                }
                let table = "name,type,start_time,duration,data\n\
                             \"hardware-mcp\",\"address\",0.001,0.00002,0x48\n\
                             \"hardware-mcp\",\"data\",0.00103,0.00002,0x19\n\
                             \"hardware-mcp\",\"stop\",0.00106,0.000001,\n";
                std::fs::write(&request.filepath, table).or_else(|e| refuse(21, e.to_string()))?;
                empty()
            }
            other => Err((12, format!("unknown method {other}"))),
        }
    }

    fn capture(&mut self, id: u64) -> Result<&mut Capture, (u32, String)> {
        match self.captures.get_mut(&id) {
            Some(capture) => Ok(capture),
            None => invalid(format!("no capture {id}")),
        }
    }

    fn start(&mut self, request: proto::StartCaptureRequest) -> Answer {
        if request.device_id != DEVICE_ID {
            return refuse(50, "no such device");
        }
        let (digital, analog, digital_rate, analog_rate) = match &request.device_configuration {
            Some(Configuration::Logic(c)) if self.kind != DeviceType::LogicMso => {
                let channels = c.logic_channels.clone().unwrap_or_default();
                (
                    channels.digital_channels,
                    channels.analog_channels,
                    c.digital_sample_rate,
                    c.analog_sample_rate,
                )
            }
            Some(Configuration::Mso(c)) if self.kind == DeviceType::LogicMso => {
                let mut digital = Vec::new();
                for instrument in &c.instruments {
                    let Some(proto::mso_instrument::Configuration::SingleEnded(probe)) =
                        &instrument.configuration
                    else {
                        return invalid("the probe is single-ended");
                    };
                    digital.extend(probe.channels.iter().map(|c| instrument.port_index * 4 + c.index));
                }
                let scope = c.oscilloscope.clone().unwrap_or_default();
                let analog = scope.analog_channels.iter().map(|c| c.index).collect();
                (digital, analog, RATES[0], scope.analog_sample_rate)
            }
            _ => return invalid("the configuration is for another kind of device"),
        };
        for (channels, rate) in [(&digital, digital_rate), (&analog, analog_rate)] {
            if !channels.is_empty() && !RATES.contains(&rate) {
                return invalid(format!(
                    "sample rate {rate} is not supported.\nSupported: {RATES:?}"
                ));
            }
        }
        // Channels from 8 on never move, so a trigger there never comes.
        let (seconds, never_ends) = match request
            .capture_configuration
            .as_ref()
            .and_then(|c| c.mode.as_ref())
        {
            Some(Mode::Manual(_)) => (MANUAL_SECONDS, false),
            Some(Mode::Timed(t)) => (t.duration_seconds, false),
            Some(Mode::Digital(t)) => (
                t.after_trigger_seconds + t.trim_data_seconds,
                t.trigger_channel_index > 7,
            ),
            Some(Mode::Mso(t)) => {
                let quiet = match &t.trigger {
                    Some(Trigger::Digital(d)) => d
                        .trigger_channel
                        .as_ref()
                        .and_then(mso_index)
                        .is_none_or(|c| c.1 > 7),
                    Some(Trigger::Analog(a)) => !(0.65..=2.65).contains(&a.threshold_voltage),
                    None => return invalid("no trigger"),
                };
                (t.pre_trigger_seconds + t.post_trigger_seconds, quiet)
            }
            None => return invalid("no capture mode"),
        };
        self.next += 1;
        self.captures.insert(
            self.next,
            Capture {
                seconds,
                digital: digital.into_iter().collect(),
                analog: analog.into_iter().collect(),
                analog_rate,
                never_ends,
                analyzers: BTreeSet::new(),
            },
        );
        let mut log = self.log.lock().unwrap();
        log.started.push(request);
        log.open.insert(self.next);
        let capture_info = Some(proto::CaptureInfo {
            capture_id: self.next,
        });
        Ok(proto::StartCaptureReply { capture_info }.encode_to_vec())
    }

    fn export(&mut self, request: proto::ExportRawDataBinaryRequest) -> Answer {
        let mso = self.kind == DeviceType::LogicMso;
        let channels: Vec<(bool, u32)> = match &request.channels {
            Some(Channels::Logic(c)) if !mso => {
                let digital = c.digital_channels.iter().map(|c| (false, *c));
                digital
                    .chain(c.analog_channels.iter().map(|c| (true, *c)))
                    .collect()
            }
            Some(Channels::Mso(c)) if mso => c.channels.iter().filter_map(mso_index).collect(),
            _ => return invalid("the channels are for another kind of device"),
        };
        let capture = self.capture(request.capture_id)?;
        for (analog, channel) in channels {
            let have = if analog { &capture.analog } else { &capture.digital };
            if !have.contains(&channel) {
                return invalid(format!("channel {channel} was not recorded"));
            }
            // The newer devices export format version 1, the others version 0.
            let data = if analog {
                analog_file(capture.seconds, capture.analog_rate, mso)
            } else {
                digital_file(channel, capture.seconds, mso)
            };
            let kind = if analog { "analog" } else { "digital" };
            let path = std::path::Path::new(&request.directory).join(format!("{kind}_{channel}.bin"));
            std::fs::write(path, data).or_else(|e| refuse(21, e.to_string()))?;
        }
        Ok(proto::Empty {}.encode_to_vec())
    }
}

fn file_header(newer: bool, kind: u32) -> Vec<u8> {
    let mut data = b"<SALEAE>".to_vec();
    data.extend(u32::from(newer).to_le_bytes());
    data.extend(kind.to_le_bytes());
    if newer {
        data.extend(1u64.to_le_bytes());
    }
    data
}

fn digital_file(channel: u32, seconds: f64, newer: bool) -> Vec<u8> {
    let period = 1e-3 / f64::from(channel + 1);
    let periods = if channel > 7 {
        0
    } else {
        ((seconds / period) as u64).min(1_000_000)
    };
    let mut data = file_header(newer, 0);
    data.extend(0u32.to_le_bytes());
    if newer {
        data.extend(1e9f64.to_le_bytes());
    }
    data.extend(0f64.to_le_bytes());
    data.extend(seconds.to_le_bytes());
    data.extend((periods * 2).to_le_bytes());
    for n in 0..periods {
        let start = n as f64 * period;
        data.extend((start + period * 0.5).to_le_bytes());
        data.extend((start + period * 0.75).to_le_bytes());
    }
    data
}

fn analog_file(seconds: f64, rate: u32, newer: bool) -> Vec<u8> {
    let count = ((seconds * f64::from(rate)) as u64).min(4_000_000);
    let mut data = file_header(newer, 1);
    data.extend(0f64.to_le_bytes());
    if newer {
        data.extend(0f64.to_le_bytes());
        data.extend(f64::from(rate).to_le_bytes());
    } else {
        data.extend(u64::from(rate).to_le_bytes());
    }
    data.extend(1u64.to_le_bytes());
    data.extend(count.to_le_bytes());
    for n in 0..count {
        let t = n as f64 / f64::from(rate);
        let volts = 1.65 + (t * 50.0 * std::f64::consts::TAU).sin();
        data.extend((volts as f32).to_le_bytes());
    }
    data
}

/// Percent-encoding, as gRPC wants it for messages in a header.
fn encoded(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b' '..=b'~' if b != b'%' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn serve(stream: tokio::io::DuplexStream, server: Server) {
    let Ok(mut connection) = h2::server::handshake(stream).await else {
        return;
    };
    let server = Arc::new(Mutex::new(server));
    while let Some(Ok((request, mut respond))) = connection.accept().await {
        let server = server.clone();
        tokio::spawn(async move {
            let method = request
                .uri()
                .path()
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            let mut incoming = request.into_body();
            let mut body = Vec::new();
            while let Some(Ok(chunk)) = incoming.data().await {
                let _ = incoming.flow_control().release_capacity(chunk.len());
                body.extend_from_slice(&chunk);
            }
            let message = unframe(body.into(), &method).unwrap_or_default();
            let waits_forever = method == "WaitCapture" && {
                let request = proto::CaptureRequest::decode(message.clone()).unwrap_or_default();
                let server = server.lock().unwrap();
                server
                    .captures
                    .get(&request.capture_id)
                    .is_some_and(|c| c.never_ends)
            };
            if waits_forever {
                // Until the caller cancels.
                let _ = std::future::poll_fn(|cx| respond.poll_reset(cx)).await;
                return;
            }
            let answer = server.lock().unwrap().answer(&method, message);
            let head = http::Response::builder().header("content-type", "application/grpc");
            match answer {
                Ok(message) => {
                    let Ok(mut out) = respond.send_response(head.body(()).unwrap(), false) else {
                        return;
                    };
                    let _ = out.send_data(frame(&message), false);
                    let mut trailers = http::HeaderMap::new();
                    trailers.insert("grpc-status", "0".parse().unwrap());
                    let _ = out.send_trailers(trailers);
                }
                // An error comes without a body, everything in the first headers.
                Err((status, why)) => {
                    let head = head
                        .header("grpc-status", status)
                        .header("grpc-message", encoded(&why));
                    let _ = respond.send_response(head.body(()).unwrap(), true);
                }
            }
        });
    }
}

/// A server with one `kind` of analyzer, and what it is asked.
pub fn connect_logged(kind: DeviceType) -> (BoxStream, Arc<Mutex<Log>>) {
    let (host, peer) = tokio::io::duplex(64 * 1024);
    let log = Arc::new(Mutex::new(Log::default()));
    let server = Server {
        kind,
        next: 0,
        captures: BTreeMap::new(),
        log: log.clone(),
    };
    tokio::spawn(serve(peer, server));
    (Box::new(host), log)
}

/// The simulated analyzer named `model`: `logic8`, `logicpro8`, `logicpro16` or `logicmso`.
pub fn connect(model: &str) -> Option<BoxStream> {
    let kind = match model {
        "logic8" => DeviceType::Logic8,
        "logicpro8" => DeviceType::LogicPro8,
        "logicpro16" => DeviceType::LogicPro16,
        "logicmso" => DeviceType::LogicMso,
        _ => return None,
    };
    Some(connect_logged(kind).0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmcp_protocol::saleae::Facade;
    use hwmcp_transport::Transport;
    use std::time::Duration;

    const QUICK: Duration = Duration::from_secs(2);

    async fn facade(kind: DeviceType) -> (Facade, Arc<Mutex<Log>>) {
        let (stream, log) = connect_logged(kind);
        (Facade::connect(stream, None, QUICK).await.unwrap(), log)
    }

    async fn ask(f: &mut Facade, message: &str) -> String {
        f.write_message(message.as_bytes())
            .await
            .unwrap_or_else(|e| panic!("{message}: {e}"));
        String::from_utf8(f.read_message(QUICK).await.unwrap()).unwrap()
    }

    #[tokio::test]
    async fn no_capture_is_left_open() {
        let (mut f, log) = facade(DeviceType::LogicPro16).await;
        let open = || log.lock().unwrap().open.len();
        ask(&mut f, "CAP:TIME? 0.01").await;
        ask(&mut f, "CAP:TIME? 0.01").await;
        assert_eq!(open(), 1, "a new capture replaces the old one");
        ask(&mut f, "MEAS:FREQ?").await;
        assert_eq!(open(), 1, "a measurement closes its own");
        // Channel 9 never moves: no frequency, and no trigger.
        for refused in ["WATCH 9;MEAS:FREQ?", "DIG \"9\";CAP:EDGE? RISING,9,0,0.01,0.02"] {
            let (first, second) = refused.split_once(';').unwrap();
            f.write_message(first.as_bytes()).await.unwrap();
            assert!(f.write_message(second.as_bytes()).await.is_err());
            assert_eq!(open(), 1, "{refused}");
        }
        f.write_message(b"CAP:START").await.unwrap();
        assert_eq!(open(), 1);
        f.shut_down().await.unwrap();
        assert_eq!(open(), 0);
    }

    #[tokio::test]
    async fn settings_reach_the_server_as_it_names_them() {
        let (mut f, log) = facade(DeviceType::LogicPro8).await;
        for set in ["THR 1.2", "GLIT 2,0.000001", "ANA \"3\"", "RATE:DIG 25000000"] {
            f.write_message(set.as_bytes()).await.unwrap();
        }
        ask(&mut f, "CAP:PULS? LOW,1,0.001,0.002,0.003,0.004,1").await;
        ask(&mut f, "DEC:SPI? 0,1,-1,3,1,16,0,10").await;
        ask(&mut f, "DEC:SER? 2,115200,7,EVEN,ON,0,10").await;
        let log = log.lock().unwrap();
        let Some(Configuration::Logic(c)) = &log.started[0].device_configuration else {
            panic!("not a Logic configuration");
        };
        assert_eq!(
            (c.digital_threshold_volts, c.digital_sample_rate),
            (1.2, 25_000_000)
        );
        assert_eq!(c.logic_channels.as_ref().unwrap().analog_channels, [3]);
        assert_eq!(
            (
                c.glitch_filters[0].channel_index,
                c.glitch_filters[0].pulse_width_seconds
            ),
            (2, 1e-6)
        );
        let Some(Mode::Digital(t)) = &log.started[0].capture_configuration.as_ref().unwrap().mode else {
            panic!("not a trigger");
        };
        assert_eq!((t.trigger_type, t.trigger_channel_index), (4, 1));
        assert_eq!(
            (t.min_pulse_width_seconds, t.max_pulse_width_seconds),
            (0.001, 0.002)
        );
        assert_eq!((t.trim_data_seconds, t.after_trigger_seconds), (0.003, 0.004));

        let text = |n: usize, title: &str| match &log.analyzers[n].settings[title].value {
            Some(setting::Value::Text(t)) => t.clone(),
            Some(setting::Value::Int(i)) => i.to_string(),
            other => panic!("{other:?}"),
        };
        let spi: Vec<&str> = log.analyzers[0].settings.keys().map(String::as_str).collect();
        // MISO is not connected and the clock idles low, its default: neither is sent.
        assert_eq!(
            spi,
            ["Bits per Transfer", "Clock", "Clock Phase", "Enable", "MOSI"]
        );
        assert_eq!(
            text(0, "Clock Phase"),
            "Data is Valid on Clock Trailing Edge (CPHA = 1)"
        );
        assert_eq!(text(0, "Bits per Transfer"), "16 Bits per Transfer");
        assert_eq!(text(1, "Bit Rate (Bits/s)"), "115200");
        assert_eq!(text(1, "Parity Bit"), "Even Parity Bit");
        assert_eq!(text(1, "Signal inversion"), "Inverted");
    }

    #[tokio::test]
    async fn mso_probe_inputs_are_numbered_by_port() {
        let (mut f, log) = facade(DeviceType::LogicMso).await;
        // Probes on ports 0 and 1: their eight inputs are recorded unless told otherwise.
        assert_eq!(ask(&mut f, "DIG?").await, "0,1,2,3,4,5,6,7");
        f.write_message(b"ANA \"2\"").await.unwrap();
        f.write_message(b"SCOP 2,5,1,1,AC").await.unwrap();
        ask(&mut f, "CAP:EDGE? FALLING,6,0,0.01,1").await;
        ask(&mut f, "CAP:LEV? RISING,2,1.5,0,0.01,1").await;
        let log = log.lock().unwrap();
        let mode = |n: usize| match &log.started[n].capture_configuration.as_ref().unwrap().mode {
            Some(Mode::Mso(m)) => m.trigger.clone().unwrap(),
            other => panic!("{other:?}"),
        };
        let Trigger::Digital(edge) = mode(0) else {
            panic!("not digital")
        };
        let channel = proto::DigitalInstrumentChannel {
            port_index: 1,
            index: 2,
        };
        assert_eq!(
            edge.trigger_channel.unwrap().channel,
            Some(Channel::Instrument(channel))
        );
        assert_eq!(edge.trigger_type, 2);
        let Trigger::Analog(level) = mode(1) else {
            panic!("not analog")
        };
        assert_eq!(
            (level.threshold_voltage, level.trigger_channel.unwrap().index),
            (1.5, 2)
        );
        let Some(Configuration::Mso(c)) = &log.started[1].device_configuration else {
            panic!("not an MSO configuration");
        };
        let input = &c.oscilloscope.as_ref().unwrap().analog_channels[0];
        assert_eq!(
            (input.index, input.voltage_range, input.voltage_offset),
            (2, 5.0, 1.0)
        );
        assert_eq!((input.probe_attenuation, input.coupling), (1.0, 2));
    }
}

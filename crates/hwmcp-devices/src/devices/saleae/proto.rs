//! The messages of Saleae's Logic 2 Automation API that this adapter uses,
//! written out from the published `saleae.proto`, version 1.4.0. Field numbers
//! are the protocol; names follow the original.

use std::collections::BTreeMap;

use prost::{Enumeration, Message, Oneof};

/// The API's major version, and the first minor version that knows the Logic MSO as used here.
pub const MAJOR: u32 = 1;
pub const MSO_MINOR: u32 = 4;

#[derive(Clone, PartialEq, Message)]
pub struct Empty {}

#[derive(Clone, PartialEq, Message)]
pub struct Version {
    #[prost(uint32, tag = "1")]
    pub major: u32,
    #[prost(uint32, tag = "2")]
    pub minor: u32,
    #[prost(uint32, tag = "3")]
    pub patch: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct AppInfo {
    #[prost(message, optional, tag = "1")]
    pub api_version: Option<Version>,
    #[prost(string, tag = "2")]
    pub application_version: String,
    #[prost(uint64, tag = "3")]
    pub launch_pid: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetAppInfoReply {
    #[prost(message, optional, tag = "1")]
    pub app_info: Option<AppInfo>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Enumeration)]
#[repr(i32)]
pub enum DeviceType {
    Unspecified = 0,
    Logic = 1,
    Logic4 = 2,
    Logic8 = 3,
    Logic16 = 4,
    LogicPro8 = 5,
    LogicPro16 = 6,
    LogicMso = 7,
}

#[derive(Clone, PartialEq, Message)]
pub struct InstrumentInfo {
    #[prost(uint32, tag = "1")]
    pub port_index: u32,
    /// 1: single-ended digital, 2: differential digital.
    #[prost(int32, tag = "2")]
    pub instrument_type: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct UserCalibration {
    #[prost(bool, tag = "1")]
    pub user_calibration: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDeviceInfo {
    #[prost(message, repeated, tag = "1")]
    pub connected_instruments: Vec<InstrumentInfo>,
    #[prost(double, optional, tag = "2")]
    pub temperature_celsius: Option<f64>,
    #[prost(bool, tag = "3")]
    pub calibration_temperature_reached: bool,
    #[prost(message, optional, tag = "4")]
    pub user_calibration: Option<UserCalibration>,
}

#[derive(Clone, PartialEq, Message)]
pub struct Device {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(enumeration = "DeviceType", tag = "2")]
    pub device_type: i32,
    #[prost(bool, tag = "3")]
    pub is_simulation: bool,
    /// Alone in the `device_info` oneof.
    #[prost(message, optional, tag = "4")]
    pub mso_device_info: Option<MsoDeviceInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetDevicesRequest {
    #[prost(bool, tag = "1")]
    pub include_simulation_devices: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct GetDevicesReply {
    #[prost(message, repeated, tag = "1")]
    pub devices: Vec<Device>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogicChannels {
    #[prost(uint32, repeated, tag = "1")]
    pub digital_channels: Vec<u32>,
    #[prost(uint32, repeated, tag = "2")]
    pub analog_channels: Vec<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ScopeChannel {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    /// [`SCOPE_ANALOG`] or [`SCOPE_DIGITAL`].
    #[prost(int32, tag = "2")]
    pub r#type: i32,
}
pub const SCOPE_ANALOG: i32 = 1;
pub const SCOPE_DIGITAL: i32 = 2;

#[derive(Clone, PartialEq, Message)]
pub struct DigitalInstrumentChannel {
    #[prost(uint32, tag = "1")]
    pub port_index: u32,
    #[prost(uint32, tag = "2")]
    pub index: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoChannel {
    #[prost(oneof = "mso_channel::Channel", tags = "1, 2")]
    pub channel: Option<mso_channel::Channel>,
}
pub mod mso_channel {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Channel {
        #[prost(message, tag = "1")]
        Scope(super::ScopeChannel),
        #[prost(message, tag = "2")]
        Instrument(super::DigitalInstrumentChannel),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoChannels {
    #[prost(message, repeated, tag = "1")]
    pub channels: Vec<MsoChannel>,
}

#[derive(Clone, PartialEq, Message)]
pub struct GlitchFilterEntry {
    #[prost(uint32, tag = "1")]
    pub channel_index: u32,
    #[prost(double, tag = "2")]
    pub pulse_width_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct LogicDeviceConfiguration {
    #[prost(message, optional, tag = "1")]
    pub logic_channels: Option<LogicChannels>,
    #[prost(uint32, tag = "2")]
    pub digital_sample_rate: u32,
    #[prost(uint32, tag = "3")]
    pub analog_sample_rate: u32,
    #[prost(double, tag = "4")]
    pub digital_threshold_volts: f64,
    #[prost(message, repeated, tag = "5")]
    pub glitch_filters: Vec<GlitchFilterEntry>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoAnalogChannel {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    #[prost(double, tag = "2")]
    pub voltage_range: f64,
    #[prost(double, tag = "3")]
    pub voltage_offset: f64,
    #[prost(double, tag = "4")]
    pub probe_attenuation: f64,
    /// 1: DC, 2: AC.
    #[prost(int32, tag = "5")]
    pub coupling: i32,
    /// 1: full, 2: limited.
    #[prost(int32, tag = "6")]
    pub bandwidth_limit: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDerivedDigitalChannel {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    #[prost(double, tag = "2")]
    pub threshold_high_voltage: f64,
    #[prost(double, tag = "3")]
    pub threshold_low_voltage: f64,
    #[prost(bool, tag = "4")]
    pub invert: bool,
    #[prost(double, tag = "5")]
    pub minimum_pulse_width_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoOscilloscope {
    #[prost(message, repeated, tag = "1")]
    pub analog_channels: Vec<MsoAnalogChannel>,
    #[prost(message, repeated, tag = "2")]
    pub derived_digital_channels: Vec<MsoDerivedDigitalChannel>,
    #[prost(uint32, tag = "3")]
    pub analog_sample_rate: u32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoSingleEndedChannel {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    #[prost(bool, tag = "2")]
    pub invert: bool,
    #[prost(double, tag = "3")]
    pub minimum_pulse_width_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoSingleEnded {
    #[prost(double, tag = "1")]
    pub threshold_voltage: f64,
    #[prost(message, repeated, tag = "2")]
    pub channels: Vec<MsoSingleEndedChannel>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDifferentialChannel {
    #[prost(uint32, tag = "1")]
    pub index: u32,
    #[prost(bool, tag = "2")]
    pub invert: bool,
    #[prost(double, tag = "3")]
    pub minimum_pulse_width_seconds: f64,
    /// 1: 0 mV, 2: 700 mV.
    #[prost(int32, tag = "4")]
    pub threshold: i32,
    /// 1: 200 mV, 2: 500 mV.
    #[prost(int32, tag = "5")]
    pub hysteresis: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDifferential {
    #[prost(message, repeated, tag = "1")]
    pub channels: Vec<MsoDifferentialChannel>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoInstrument {
    #[prost(uint32, tag = "1")]
    pub port_index: u32,
    #[prost(oneof = "mso_instrument::Configuration", tags = "2, 3")]
    pub configuration: Option<mso_instrument::Configuration>,
}
pub mod mso_instrument {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Configuration {
        #[prost(message, tag = "2")]
        SingleEnded(super::MsoSingleEnded),
        #[prost(message, tag = "3")]
        Differential(super::MsoDifferential),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDeviceConfiguration {
    #[prost(message, optional, tag = "1")]
    pub oscilloscope: Option<MsoOscilloscope>,
    #[prost(message, repeated, tag = "2")]
    pub instruments: Vec<MsoInstrument>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ManualCaptureMode {
    #[prost(double, tag = "1")]
    pub trim_data_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct TimedCaptureMode {
    #[prost(double, tag = "1")]
    pub duration_seconds: f64,
    #[prost(double, tag = "2")]
    pub trim_data_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct LinkedChannel {
    #[prost(uint32, tag = "1")]
    pub channel_index: u32,
    /// 1: low, 2: high.
    #[prost(int32, tag = "2")]
    pub state: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct DigitalTriggerCaptureMode {
    /// 1: rising, 2: falling, 3: pulse high, 4: pulse low.
    #[prost(int32, tag = "1")]
    pub trigger_type: i32,
    #[prost(double, tag = "2")]
    pub after_trigger_seconds: f64,
    #[prost(double, tag = "3")]
    pub trim_data_seconds: f64,
    #[prost(uint32, tag = "4")]
    pub trigger_channel_index: u32,
    #[prost(double, tag = "5")]
    pub min_pulse_width_seconds: f64,
    #[prost(double, tag = "6")]
    pub max_pulse_width_seconds: f64,
    #[prost(message, repeated, tag = "7")]
    pub linked_channels: Vec<LinkedChannel>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoDigitalTrigger {
    #[prost(int32, tag = "1")]
    pub trigger_type: i32,
    #[prost(message, optional, tag = "2")]
    pub trigger_channel: Option<MsoChannel>,
    #[prost(double, tag = "3")]
    pub min_pulse_width_seconds: f64,
    #[prost(double, tag = "4")]
    pub max_pulse_width_seconds: f64,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoAnalogEdge {
    /// 1: rising, 2: falling, 3: either.
    #[prost(int32, tag = "1")]
    pub edge_type: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoAnalogTrigger {
    #[prost(message, optional, tag = "1")]
    pub trigger_channel: Option<ScopeChannel>,
    #[prost(double, tag = "2")]
    pub threshold_voltage: f64,
    #[prost(double, tag = "3")]
    pub hysteresis_voltage: f64,
    /// The `trigger` oneof also offers a pulse trigger (tag 5), not used here.
    #[prost(message, optional, tag = "4")]
    pub edge: Option<MsoAnalogEdge>,
}

#[derive(Clone, PartialEq, Message)]
pub struct MsoTriggerCaptureMode {
    #[prost(double, tag = "1")]
    pub pre_trigger_seconds: f64,
    #[prost(double, tag = "2")]
    pub post_trigger_seconds: f64,
    #[prost(oneof = "mso_trigger::Trigger", tags = "3, 4")]
    pub trigger: Option<mso_trigger::Trigger>,
}
pub mod mso_trigger {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Trigger {
        #[prost(message, tag = "3")]
        Digital(super::MsoDigitalTrigger),
        #[prost(message, tag = "4")]
        Analog(super::MsoAnalogTrigger),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct CaptureConfiguration {
    #[prost(uint32, tag = "1")]
    pub buffer_size_megabytes: u32,
    #[prost(oneof = "capture_mode::Mode", tags = "2, 3, 4, 5")]
    pub mode: Option<capture_mode::Mode>,
}
pub mod capture_mode {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Mode {
        #[prost(message, tag = "2")]
        Manual(super::ManualCaptureMode),
        #[prost(message, tag = "3")]
        Timed(super::TimedCaptureMode),
        #[prost(message, tag = "4")]
        Digital(super::DigitalTriggerCaptureMode),
        #[prost(message, tag = "5")]
        Mso(super::MsoTriggerCaptureMode),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct StartCaptureRequest {
    #[prost(string, tag = "1")]
    pub device_id: String,
    #[prost(message, optional, tag = "3")]
    pub capture_configuration: Option<CaptureConfiguration>,
    #[prost(oneof = "device_configuration::Device", tags = "2, 4")]
    pub device_configuration: Option<device_configuration::Device>,
}
pub mod device_configuration {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Device {
        #[prost(message, tag = "2")]
        Logic(super::LogicDeviceConfiguration),
        #[prost(message, tag = "4")]
        Mso(super::MsoDeviceConfiguration),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct CaptureInfo {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct StartCaptureReply {
    #[prost(message, optional, tag = "1")]
    pub capture_info: Option<CaptureInfo>,
}

/// `StopCapture`, `WaitCapture` and `CloseCapture` all take just the capture.
#[derive(Clone, PartialEq, Message)]
pub struct CaptureRequest {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct ExportRawDataBinaryRequest {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
    #[prost(string, tag = "2")]
    pub directory: String,
    #[prost(uint64, tag = "4")]
    pub analog_downsample_ratio: u64,
    #[prost(oneof = "export_channels::Channels", tags = "3, 5")]
    pub channels: Option<export_channels::Channels>,
}
pub mod export_channels {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Channels {
        #[prost(message, tag = "3")]
        Logic(super::LogicChannels),
        #[prost(message, tag = "5")]
        Mso(super::MsoChannels),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct AnalyzerSettingValue {
    #[prost(oneof = "setting::Value", tags = "1, 2, 3, 4, 5")]
    pub value: Option<setting::Value>,
}
pub mod setting {
    #[derive(Clone, PartialEq, super::Oneof)]
    pub enum Value {
        #[prost(string, tag = "1")]
        Text(String),
        #[prost(int64, tag = "2")]
        Int(i64),
        #[prost(bool, tag = "3")]
        Bool(bool),
        #[prost(double, tag = "4")]
        Number(f64),
        #[prost(message, tag = "5")]
        Channel(super::MsoChannel),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct AddAnalyzerRequest {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
    #[prost(string, tag = "2")]
    pub analyzer_name: String,
    #[prost(string, tag = "3")]
    pub analyzer_label: String,
    #[prost(btree_map = "string, message", tag = "4")]
    pub settings: BTreeMap<String, AnalyzerSettingValue>,
}

#[derive(Clone, PartialEq, Message)]
pub struct AddAnalyzerReply {
    #[prost(uint64, tag = "1")]
    pub analyzer_id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct RemoveAnalyzerRequest {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
    #[prost(uint64, tag = "2")]
    pub analyzer_id: u64,
}

#[derive(Clone, PartialEq, Message)]
pub struct DataTableAnalyzer {
    #[prost(uint64, tag = "1")]
    pub analyzer_id: u64,
    /// 3: hexadecimal.
    #[prost(int32, tag = "2")]
    pub radix_type: i32,
}
pub const RADIX_HEXADECIMAL: i32 = 3;

#[derive(Clone, PartialEq, Message)]
pub struct ExportDataTableCsvRequest {
    #[prost(uint64, tag = "1")]
    pub capture_id: u64,
    #[prost(string, tag = "2")]
    pub filepath: String,
    #[prost(message, repeated, tag = "3")]
    pub analyzers: Vec<DataTableAnalyzer>,
}

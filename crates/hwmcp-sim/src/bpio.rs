//! Synthetic Bus Pirate 5 with a VL53L0X time-of-flight sensor at 0x29 on its I2C
//! pins. Accepts only the requests the adapter is allowed to build and hangs up on
//! anything else, so a test that sends more fails. The sensor keeps a register
//! file, answers the start-up sequence and reports a fixed distance while ranging.
use bpio2::{
    ConfigurationRequest, ConfigurationResponse, ConfigurationResponseArgs, DataRequest, DataResponse,
    DataResponseArgs, RequestPacket, ResponsePacket, ResponsePacketArgs, ResponsePacketContents,
    StatusResponse, StatusResponseArgs,
};
use flatbuffers::{FlatBufferBuilder, UnionWIPOffset, WIPOffset};
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 7-bit address of the simulated sensor.
pub const SENSOR: u8 = 0x29;

/// Distance the simulated sensor reports, in millimetres.
pub const DISTANCE_MM: u16 = 123;

/// A VL53L0X register file, reset whenever the supply is switched.
#[derive(Debug)]
struct Sensor {
    registers: [u8; 256],
    continuous: bool,
}

impl Default for Sensor {
    fn default() -> Self {
        let mut registers = [0u8; 256];
        registers[0xC0] = 0xEE; // model ID
        registers[0xC1] = 0xAA; // module type
        registers[0xC2] = 0x10; // revision ID
        registers[0x91] = 0x3C; // stop variable
        registers[0x92] = 0x86; // 6 reference SPADs, aperture type
        registers[0x84] = 0x11;
        registers[0xB0..0xB6].fill(0xFF);
        Self {
            registers,
            continuous: false,
        }
    }
}

impl Sensor {
    fn sample(&mut self) {
        self.registers[0x13] = 0x04; // new sample ready
        self.registers[0x14] = 11 << 3; // range valid
        self.registers[0x1E..0x20].copy_from_slice(&DISTANCE_MM.to_be_bytes());
    }

    fn write(&mut self, register: u8, value: u8) {
        match (register, value) {
            // Non-volatile memory is ready as soon as it is asked for.
            (0x83, 0x00) => self.registers[0x83] = 0x10,
            (0x00, v) => {
                self.registers[0x00] = v;
                self.continuous = v & 0x02 != 0;
                if v & 0x03 != 0 {
                    self.sample();
                }
            }
            (0x0B, v) if v & 0x01 != 0 => {
                self.registers[0x13] = 0;
                if self.continuous {
                    self.sample();
                }
            }
            (r, v) => self.registers[r as usize] = v,
        }
    }
}

#[derive(Debug, Default)]
struct Board {
    i2c: bool,
    psu: bool,
    pullups: bool,
    sensor: Sensor,
}

pub fn connect() -> BoxStream {
    let (host, mut peer) = tokio::io::duplex(1024);
    tokio::spawn(async move {
        let mut board = Board::default();
        let mut frame = Vec::new();
        while let Ok(byte) = peer.read_u8().await {
            if byte != 0 {
                if frame.len() >= 1024 {
                    return;
                }
                frame.push(byte);
                continue;
            }
            let Ok(bytes) = cobs::decode_vec(&frame) else {
                return;
            };
            frame.clear();
            let Some(reply) = board.answer(&bytes) else {
                return;
            };
            if peer.write_all(&reply).await.is_err() {
                return;
            }
        }
    });
    Box::new(host)
}

impl Board {
    fn answer(&mut self, bytes: &[u8]) -> Option<Vec<u8>> {
        let packet = flatbuffers::root::<RequestPacket>(bytes).ok()?;
        if packet.version_major() != 2 || packet.minimum_version_minor() != 0 {
            return None;
        }
        if packet.contents_as_status_request().is_some() {
            return Some(self.status());
        }
        if let Some(request) = packet.contents_as_configuration_request() {
            return self.configure(request);
        }
        if let Some(request) = packet.contents_as_data_request() {
            return self.transfer(request);
        }
        None
    }

    fn status(&self) -> Vec<u8> {
        let mut b = FlatBufferBuilder::new();
        let hash = b.create_string("SIMULATED");
        let mode = b.create_string(if self.i2c { "I2C" } else { "HiZ" });
        let adc = b.create_vector(&[if self.psu { 3300u32 } else { 0 }; 8]);
        let status = StatusResponse::create(
            &mut b,
            &StatusResponseArgs {
                version_flatbuffers_major: 2,
                version_hardware_major: 5,
                version_hardware_minor: 10,
                version_firmware_git_hash: Some(hash),
                mode_current: Some(mode),
                adc_mv: Some(adc),
                psu_enabled: self.psu,
                psu_set_mv: if self.psu { 3300 } else { 0 },
                psu_set_ma: if self.psu { 50 } else { 0 },
                psu_measured_mv: if self.psu { 3300 } else { 0 },
                psu_measured_ma: if self.psu { 5 } else { 0 },
                pullup_enabled: self.pullups,
                ..Default::default()
            },
        );
        finish(
            &mut b,
            ResponsePacketContents::StatusResponse,
            status.as_union_value(),
        )
    }

    fn configure(&mut self, c: ConfigurationRequest) -> Option<Vec<u8>> {
        // Fields the adapter must never set.
        if c.hardware_bootloader()
            || c.hardware_reset()
            || c.hardware_selftest()
            || c.io_direction_mask() != 0
            || c.io_value_mask() != 0
            || c.led_color().is_some()
            || c.led_resume()
            || c.print_string().is_some()
            || c.mode_bitorder_msb()
            || c.mode_bitorder_lsb()
        {
            return None;
        }
        let mut error = None;
        match c.mode() {
            Some(_) if c.mode_configuration().is_none() => error = Some("Mode configuration not present"),
            Some(mode) if mode.eq_ignore_ascii_case("I2C") => self.i2c = true,
            Some(mode) if mode.eq_ignore_ascii_case("HiZ") => self.i2c = false,
            Some(_) => error = Some("Invalid mode name"),
            None => {}
        }
        if error.is_none() {
            if c.psu_disable() {
                self.psu = false;
                self.sensor = Sensor::default();
            }
            if c.psu_enable() {
                if !(800..=5000).contains(&c.psu_set_mv()) {
                    error = Some("PSU Voltage out of range (800-5000 mV)");
                } else if !(1..=500).contains(&c.psu_set_ma()) {
                    error = Some("PSU Current out of range (1-500 mA)");
                } else {
                    if !self.psu {
                        self.sensor = Sensor::default();
                    }
                    self.psu = true;
                }
            }
        }
        if error.is_none() {
            if c.pullup_disable() {
                self.pullups = false;
            }
            if c.pullup_enable() {
                self.pullups = true;
            }
        }
        let mut b = FlatBufferBuilder::new();
        let error = error.map(|e| b.create_string(e));
        let reply = ConfigurationResponse::create(&mut b, &ConfigurationResponseArgs { error });
        Some(finish(
            &mut b,
            ResponsePacketContents::ConfigurationResponse,
            reply.as_union_value(),
        ))
    }

    /// Follows firmware 2deb6a4's I2C handler, which reports any NACK as one error.
    fn transfer(&mut self, d: DataRequest) -> Option<Vec<u8>> {
        let write = d.data_write().map(|v| v.bytes().to_vec()).unwrap_or_default();
        // An address probe, a register read, a write to the sensor and a bare STOP
        // are expected; data for any other address ends the session.
        if d.start_alt() || d.stop_alt() || write.len() > 8 || d.bytes_read() > 32 {
            return None;
        }
        if write.len() > 2 && write[0] >> 1 != SENSOR {
            return None;
        }
        let present = |byte: u8| self.psu && byte >> 1 == SENSOR;
        let result = if !self.i2c {
            Err("Protocol request failed")
        } else if write.is_empty() {
            Ok(Vec::new())
        } else if !d.start_main() || !d.stop_main() || !present(write[0]) {
            Err("Protocol request failed")
        } else if d.bytes_read() == 0 {
            if let Some((&register, values)) = write[1..].split_first() {
                for (i, &value) in values.iter().enumerate() {
                    self.sensor.write(register.wrapping_add(i as u8), value);
                }
            }
            Ok(Vec::new())
        } else {
            let start = write.get(1).copied().unwrap_or(0);
            Ok((0..d.bytes_read())
                .map(|i| self.sensor.registers[start.wrapping_add(i as u8) as usize])
                .collect())
        };
        let mut b = FlatBufferBuilder::new();
        let (error, data) = match result {
            Ok(data) => (None, data),
            Err(e) => (Some(b.create_string(e)), Vec::new()),
        };
        let data_read = (!data.is_empty()).then(|| b.create_vector(&data));
        let reply = DataResponse::create(&mut b, &DataResponseArgs { error, data_read });
        Some(finish(
            &mut b,
            ResponsePacketContents::DataResponse,
            reply.as_union_value(),
        ))
    }
}

fn finish(
    b: &mut FlatBufferBuilder,
    kind: ResponsePacketContents,
    body: WIPOffset<UnionWIPOffset>,
) -> Vec<u8> {
    let packet = ResponsePacket::create(
        b,
        &ResponsePacketArgs {
            contents_type: kind,
            contents: Some(body),
            ..Default::default()
        },
    );
    b.finish(packet, None);
    let mut frame = cobs::encode_vec(b.finished_data());
    frame.push(0);
    frame
}

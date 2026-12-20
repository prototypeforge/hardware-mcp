//! A simulated bench power supply that speaks Modbus RTU, with a resistive
//! load on its terminals. It exists so that the Modbus stack, and drivers
//! written in the register dialect, can be exercised without hardware.

use hwmcp_protocol::modbus::crc16;
use hwmcp_transport::BoxStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

/// The unit address the simulated supply answers to.
pub const UNIT: u8 = 1;
const MODEL: u16 = 4242;
const SERIAL: u32 = 1001;
const LOAD_OHMS: f64 = 10.0;

const ILLEGAL_FUNCTION: u8 = 1;
const ILLEGAL_ADDRESS: u8 = 2;
const ILLEGAL_VALUE: u8 = 3;

/// Register values are fixed point: volts x100, amperes x1000, watts x100.
struct Supply {
    voltage_set: u16,
    current_set: u16,
    output: bool,
    over_voltage: u16,
    over_current: u16,
    /// 0 none, 1 over-voltage, 2 over-current.
    tripped: u16,
}

impl Supply {
    fn new() -> Self {
        Self {
            voltage_set: 500,
            current_set: 1000,
            output: false,
            over_voltage: 3300,
            over_current: 5500,
            tripped: 0,
        }
    }

    /// Output voltage, current and whether the current limit is active.
    fn operating_point(&self) -> (f64, f64, bool) {
        if !self.output {
            return (0.0, 0.0, false);
        }
        let voltage = f64::from(self.voltage_set) / 100.0;
        let limit = f64::from(self.current_set) / 1000.0;
        if voltage / LOAD_OHMS > limit {
            (limit * LOAD_OHMS, limit, true)
        } else {
            (voltage, voltage / LOAD_OHMS, false)
        }
    }

    /// Switch the output off if a protection level is exceeded.
    fn protect(&mut self) {
        let (voltage, current, _) = self.operating_point();
        if voltage > f64::from(self.over_voltage) / 100.0 {
            (self.output, self.tripped) = (false, 1);
        } else if current > f64::from(self.over_current) / 1000.0 {
            (self.output, self.tripped) = (false, 2);
        }
    }

    fn read(&self, address: u16) -> Option<u16> {
        let (voltage, current, limiting) = self.operating_point();
        let power = (voltage * current * 100.0).round() as u32;
        Some(match address {
            0 => MODEL,
            1 => (SERIAL >> 16) as u16,
            2 => SERIAL as u16,
            3 => 10,
            8 => self.voltage_set,
            9 => self.current_set,
            10 => (voltage * 100.0).round() as u16,
            11 => (current * 1000.0).round() as u16,
            12 => (power >> 16) as u16,
            13 => power as u16,
            14 => 3600,
            16 => self.tripped,
            17 => u16::from(limiting),
            18 => u16::from(self.output),
            82 => self.over_voltage,
            83 => self.over_current,
            _ => return None,
        })
    }

    fn write(&mut self, address: u16, value: u16) -> Result<(), u8> {
        let (slot, max): (&mut u16, u16) = match address {
            8 => (&mut self.voltage_set, 3000),
            9 => (&mut self.current_set, 5000),
            82 => (&mut self.over_voltage, 3300),
            83 => (&mut self.over_current, 5500),
            18 => {
                if value > 1 {
                    return Err(ILLEGAL_VALUE);
                }
                self.output = value == 1;
                if self.output {
                    self.tripped = 0;
                }
                self.protect();
                return Ok(());
            }
            _ => return Err(ILLEGAL_ADDRESS),
        };
        if value > max {
            return Err(ILLEGAL_VALUE);
        }
        *slot = value;
        self.protect();
        Ok(())
    }

    /// Answer one request PDU with a response PDU.
    fn handle(&mut self, pdu: &[u8]) -> Vec<u8> {
        let word = |at: usize| u16::from_be_bytes([pdu[at], pdu[at + 1]]);
        let refuse = |code: u8| vec![pdu[0] | 0x80, code];
        match pdu[0] {
            0x03 => {
                let (address, count) = (word(1), word(3));
                let mut response = vec![0x03, (count * 2) as u8];
                for offset in 0..count {
                    match self.read(address.wrapping_add(offset)) {
                        Some(value) => response.extend_from_slice(&value.to_be_bytes()),
                        None => return refuse(ILLEGAL_ADDRESS),
                    }
                }
                response
            }
            0x06 => match self.write(word(1), word(3)) {
                Ok(()) => pdu.to_vec(),
                Err(code) => refuse(code),
            },
            0x10 => {
                let (address, count) = (word(1), word(3));
                for offset in 0..count {
                    let value = word(6 + 2 * usize::from(offset));
                    if let Err(code) = self.write(address.wrapping_add(offset), value) {
                        return refuse(code);
                    }
                }
                pdu[..5].to_vec()
            }
            _ => refuse(ILLEGAL_FUNCTION),
        }
    }
}

async fn serve(mut stream: DuplexStream) -> std::io::Result<()> {
    let mut supply = Supply::new();
    loop {
        let mut frame = vec![0u8; 2];
        stream.read_exact(&mut frame).await?;
        // The length of the rest depends on the function code.
        let rest = match frame[1] {
            0x10 => {
                let mut head = [0u8; 5];
                stream.read_exact(&mut head).await?;
                frame.extend_from_slice(&head);
                usize::from(head[4])
            }
            _ => 4,
        };
        let start = frame.len();
        frame.resize(start + rest + 2, 0);
        stream.read_exact(&mut frame[start..]).await?;
        let (body, crc) = frame.split_at(frame.len() - 2);
        // A real slave ignores frames that are damaged or meant for another unit.
        if crc16(body).to_le_bytes() != crc || body[0] != UNIT {
            continue;
        }
        let mut response = vec![UNIT];
        response.extend(supply.handle(&body[1..]));
        let crc = crc16(&response).to_le_bytes();
        response.extend_from_slice(&crc);
        stream.write_all(&response).await?;
    }
}

/// Serve simulated supplies as Modbus TCP, one fresh supply per connection.
pub async fn serve_tcp(listener: tokio::net::TcpListener) -> std::io::Result<()> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            let mut supply = Supply::new();
            loop {
                let mut header = [0u8; 7];
                if stream.read_exact(&mut header).await.is_err() {
                    break;
                }
                let length = usize::from(u16::from_be_bytes([header[4], header[5]]));
                let mut pdu = vec![0u8; length.saturating_sub(1)];
                if pdu.is_empty() || stream.read_exact(&mut pdu).await.is_err() {
                    break;
                }
                if header[6] != UNIT {
                    continue;
                }
                let response = supply.handle(&pdu);
                let mut frame = header[..4].to_vec();
                frame.extend_from_slice(&(response.len() as u16 + 1).to_be_bytes());
                frame.push(UNIT);
                frame.extend(response);
                if stream.write_all(&frame).await.is_err() {
                    break;
                }
            }
        });
    }
}

/// Start a simulated supply and return the serial line to it.
/// Must be called from within a tokio runtime; the supply stops when the line is dropped.
pub fn connect() -> BoxStream {
    let (ours, theirs) = tokio::io::duplex(1024);
    tokio::spawn(async move {
        let _ = serve(theirs).await;
    });
    Box::new(ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_load_decides_between_constant_voltage_and_constant_current() {
        let mut supply = Supply::new();
        assert_eq!(supply.operating_point(), (0.0, 0.0, false), "output off");
        supply.write(18, 1).unwrap();
        // 5 V into 10 ohm is 0.5 A, below the 1 A limit.
        assert_eq!(supply.operating_point(), (5.0, 0.5, false));
        assert_eq!(
            (supply.read(10), supply.read(11), supply.read(13)),
            (Some(500), Some(500), Some(250))
        );
        supply.write(8, 2000).unwrap();
        // 20 V would need 2 A: the limit holds 1 A, so 10 V.
        assert_eq!(supply.operating_point(), (10.0, 1.0, true));
        assert_eq!(supply.read(17), Some(1));
    }

    #[test]
    fn protection_switches_the_output_off_until_it_is_switched_on_again() {
        let mut supply = Supply::new();
        supply.write(82, 400).unwrap();
        supply.write(18, 1).unwrap();
        assert_eq!(
            (supply.read(18), supply.read(16)),
            (Some(0), Some(1)),
            "5 V exceeds 4 V"
        );
        supply.write(8, 300).unwrap();
        supply.write(18, 1).unwrap();
        assert_eq!((supply.read(18), supply.read(16)), (Some(1), Some(0)));
        supply.write(83, 100).unwrap();
        assert_eq!(
            (supply.read(18), supply.read(16)),
            (Some(0), Some(2)),
            "0.3 A exceeds 0.1 A"
        );
    }

    #[test]
    fn bad_requests_get_the_right_exception() {
        let mut supply = Supply::new();
        assert_eq!(supply.write(8, 3001), Err(ILLEGAL_VALUE));
        assert_eq!(
            supply.write(10, 1),
            Err(ILLEGAL_ADDRESS),
            "measurements are read-only"
        );
        assert_eq!(supply.handle(&[0x03, 0, 4, 0, 1]), [0x83, ILLEGAL_ADDRESS]);
        assert_eq!(supply.handle(&[0x04, 0, 0, 0, 1]), [0x84, ILLEGAL_FUNCTION]);
        assert_eq!(supply.handle(&[0x03, 0, 1, 0, 2]), [0x03, 4, 0, 0, 0x03, 0xE9]);
    }
}

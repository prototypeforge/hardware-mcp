//! A simulated Ubertooth One: the USB vendor requests of the real firmware
//! that a receive-only host needs, and its spectrum scan.
//!
//! Like the real firmware it scans continuously from the low to the high
//! frequency, hands readings out sixteen to a packet so that passes do not
//! line up with packets, finishes the pass it is in when told to stop, and
//! forgets its settings when it goes idle. Now and then a one-byte keep-alive
//! comes out between packets. A request the real device would refuse, and any
//! request outside the receive-only set, is refused.
//!
//! The air it "hears": a noise floor, a Wi-Fi network on channel 6 that is
//! always there, and a Bluetooth advertiser on 2402, 2426 and 2480 MHz that is
//! heard on every third pass only, so peak and average differ there.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_protocol::ubertooth as wire;
use hwmcp_transport::VendorUsb;

/// What the board id request reports. Real devices report 0 to 2; this is "S" for simulator.
pub const BOARD_ID: u8 = 0x53;
pub const FIRMWARE: &str = "sim-2020-12-R1";
pub const COMPILE_INFO: &str = "ubertooth sim-2020-12-R1 (hardware-mcp) simulated";
/// `bcdDevice`: API version 1.07.
pub const RELEASE: u16 = 0x0107;
pub const SERIAL: [u8; 16] = [
    0x53, 0x49, 0x4d, 0x00, 0x00, 0x00, 0x00, 0x01, 0xde, 0xad, 0xbe, 0xef, 0x00, 0x00, 0x00, 0x2a,
];
pub const PART_NUMBER: u32 = 0x2500_1118;
pub const AMPLIFIER_LEVEL: u8 = 7;
/// Where the firmware parks the radio when idle, in megahertz.
pub const IDLE_CHANNEL: u16 = 2441;
/// Raw reading of the noise floor: -95 dBm.
pub const NOISE: i8 = -41;
/// Centre of the Wi-Fi network, in megahertz, and its raw level (-58 dBm).
pub const WIFI: (u16, i8) = (2437, -4);
/// The Bluetooth advertising frequencies and the raw level heard there (-70 dBm).
pub const ADVERTISING: ([u16; 3], i8) = ([2402, 2426, 2480], -16);
/// The advertiser is heard on passes whose number divides by this.
pub const ADVERTISER_EVERY: u32 = 3;
/// A keep-alive replaces every this-many-th transfer.
const KEEP_ALIVE_EVERY: u32 = 7;

/// The raw signal strength the simulated radio reads at a frequency on a given pass.
pub fn reading(mhz: u16, pass: u32) -> i8 {
    // A little frequency-dependent ripple, the same on every pass.
    let ripple = (u32::from(mhz) * 7 % 3) as i8;
    let mut raw = NOISE + ripple;
    let offset = (i32::from(mhz) - i32::from(WIFI.0)).abs();
    if offset <= 10 {
        raw = raw.max(WIFI.1 - (offset / 4) as i8);
    }
    if pass.is_multiple_of(ADVERTISER_EVERY) && ADVERTISING.0.contains(&mhz) {
        raw = raw.max(ADVERTISING.1);
    }
    raw
}

struct Scan {
    low: u16,
    high: u16,
    next: u16,
    pass: u32,
    /// Readings measured but not yet filling a packet.
    pending: Vec<(u16, i8)>,
    /// Set by a stop request: the pass in progress is finished, then the radio idles.
    stopping: bool,
}

struct Device {
    scan: Option<Scan>,
    channel: u16,
    modulation: u8,
    leds: [bool; 3],
    high_gain: bool,
    squelch: i8,
    transfers: u32,
    log: Arc<Mutex<Vec<u8>>>,
}

impl Device {
    fn idle(&mut self) {
        // The firmware's idle routine resets all of this.
        self.scan = None;
        self.channel = IDLE_CHANNEL;
        self.leds = [false; 3];
        self.high_gain = false;
    }

    fn packet(&mut self) -> Option<Vec<u8>> {
        let scan = self.scan.as_mut()?;
        while scan.pending.len() < wire::BINS_PER_PACKET {
            if scan.stopping && scan.next == scan.low {
                // The pass is over; what does not fill a packet is never sent.
                self.idle();
                return None;
            }
            scan.pending.push((scan.next, reading(scan.next, scan.pass)));
            if scan.next == scan.high {
                scan.next = scan.low;
                scan.pass += 1;
            } else {
                scan.next += 1;
            }
        }
        let mut packet = vec![0u8; wire::PACKET_BYTES];
        packet[0] = wire::PKT_SPECAN;
        for (i, (mhz, raw)) in scan.pending.drain(..wire::BINS_PER_PACKET).enumerate() {
            let at = wire::PACKET_DATA + 3 * i;
            packet[at..at + 2].copy_from_slice(&mhz.to_be_bytes());
            packet[at + 2] = raw as u8;
        }
        Some(packet)
    }

    fn seen(&self, request: u8) {
        self.log.lock().unwrap().push(request);
    }
}

fn refused(request: u8) -> Error {
    Error::Protocol(format!("the device refused request {request}"))
}

fn prefixed(prefix: &[u8], text: &str) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.push(text.len() as u8);
    out.extend_from_slice(text.as_bytes());
    out
}

#[async_trait]
impl VendorUsb for Device {
    async fn control_in(
        &mut self,
        request: u8,
        _value: u16,
        _index: u16,
        length: u16,
        _timeout: Duration,
    ) -> Result<Vec<u8>> {
        self.seen(request);
        let mut data = match request {
            wire::REQ_PING => Vec::new(),
            wire::REQ_GET_USRLED => vec![u8::from(self.leds[0])],
            wire::REQ_GET_RXLED => vec![u8::from(self.leds[1] || self.scan.is_some())],
            wire::REQ_GET_TXLED => vec![u8::from(self.leds[2])],
            wire::REQ_GET_1V8 => vec![1],
            wire::REQ_GET_CHANNEL => self.channel.to_le_bytes().to_vec(),
            wire::REQ_GET_SERIAL => [&[0u8][..], &SERIAL].concat(),
            wire::REQ_GET_PARTNUM => [&[0u8][..], &PART_NUMBER.to_le_bytes()].concat(),
            // The firmware switches the amplifier pin on for a scan.
            wire::REQ_GET_PAEN => vec![u8::from(self.scan.is_some())],
            wire::REQ_GET_HGM => vec![u8::from(self.high_gain)],
            wire::REQ_GET_MOD => vec![self.modulation],
            wire::REQ_GET_PALEVEL => vec![AMPLIFIER_LEVEL],
            wire::REQ_GET_REV_NUM => prefixed(&[0, 0], FIRMWARE),
            wire::REQ_GET_BOARD_ID => vec![BOARD_ID],
            wire::REQ_GET_SQUELCH => vec![self.squelch as u8],
            wire::REQ_GET_COMPILE_INFO => prefixed(&[], COMPILE_INFO),
            other => return Err(refused(other)),
        };
        data.truncate(usize::from(length));
        Ok(data)
    }

    async fn control_out(&mut self, request: u8, value: u16, index: u16, _timeout: Duration) -> Result<()> {
        self.seen(request);
        match request {
            wire::REQ_SET_USRLED => self.leds[0] = value != 0,
            wire::REQ_SET_RXLED => self.leds[1] = value != 0,
            wire::REQ_SET_TXLED => self.leds[2] = value != 0,
            wire::REQ_SET_CHANNEL => {
                // Out-of-range values are clamped, not refused.
                self.channel = value.clamp(*wire::CHANNEL_MHZ.start() as u16, *wire::CHANNEL_MHZ.end() as u16)
            }
            wire::REQ_SET_HGM => self.high_gain = value != 0,
            wire::REQ_SET_MOD => {
                if usize::from(value) >= wire::MODULATIONS.len() {
                    return Err(refused(request));
                }
                self.modulation = value as u8;
            }
            wire::REQ_SET_SQUELCH => self.squelch = value as u8 as i8,
            wire::REQ_STOP => match self.scan.as_mut() {
                Some(scan) => scan.stopping = true,
                None => self.idle(),
            },
            wire::REQ_SPECAN => {
                let inside = |mhz: u16| wire::SPECAN_MHZ.contains(&u32::from(mhz));
                if !inside(value) || !inside(index) || value > index {
                    return Err(refused(request));
                }
                self.scan = Some(Scan {
                    low: value,
                    high: index,
                    next: value,
                    pass: 0,
                    pending: Vec::new(),
                    stopping: false,
                });
            }
            other => return Err(refused(other)),
        }
        Ok(())
    }

    async fn bulk_in(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        if self.scan.is_some() {
            self.transfers += 1;
            if self.transfers.is_multiple_of(KEEP_ALIVE_EVERY) {
                return Ok(vec![3]);
            }
        }
        self.packet().ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    fn release(&self) -> u16 {
        RELEASE
    }
}

/// A simulated Ubertooth, and the list of every request number it is sent.
pub fn connect_logged() -> (Box<dyn VendorUsb>, Arc<Mutex<Vec<u8>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let device = Device {
        scan: None,
        channel: IDLE_CHANNEL,
        modulation: 0,
        leds: [false; 3],
        high_gain: false,
        squelch: 0,
        transfers: 0,
        log: log.clone(),
    };
    (Box::new(device), log)
}

/// A simulated Ubertooth on USB.
pub fn connect() -> Box<dyn VendorUsb> {
    connect_logged().0
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_millis(10);

    fn frequencies(packet: &[u8]) -> Vec<u16> {
        wire::specan_bins(packet)
            .unwrap()
            .into_iter()
            .map(|(mhz, _)| mhz)
            .collect()
    }

    #[tokio::test]
    async fn a_scan_wraps_across_packets_and_finishes_its_pass_when_stopped() {
        let mut device = connect();
        assert!(matches!(device.bulk_in(T).await, Err(Error::Timeout(_))));
        device.control_out(wire::REQ_SPECAN, 2400, 2409, T).await.unwrap();
        let first = frequencies(&device.bulk_in(T).await.unwrap());
        assert_eq!(
            first[..10],
            [2400, 2401, 2402, 2403, 2404, 2405, 2406, 2407, 2408, 2409]
        );
        assert_eq!(first[10..], [2400, 2401, 2402, 2403, 2404, 2405]);
        device.control_out(wire::REQ_STOP, 0, 0, T).await.unwrap();
        // Four readings finish the pass; they do not fill a packet, so nothing more comes.
        assert!(matches!(device.bulk_in(T).await, Err(Error::Timeout(_))));
        assert_eq!(
            device.control_in(wire::REQ_GET_PAEN, 0, 0, 1, T).await.unwrap(),
            [0]
        );
    }

    #[tokio::test]
    async fn going_idle_forgets_settings_as_the_firmware_does() {
        let mut device = connect();
        device
            .control_out(wire::REQ_SET_CHANNEL, 2402, 0, T)
            .await
            .unwrap();
        device.control_out(wire::REQ_SET_USRLED, 1, 0, T).await.unwrap();
        device
            .control_out(wire::REQ_SET_SQUELCH, 0xEC, 0, T)
            .await
            .unwrap();
        assert_eq!(
            device
                .control_in(wire::REQ_GET_CHANNEL, 0, 0, 2, T)
                .await
                .unwrap(),
            2402u16.to_le_bytes()
        );
        device.control_out(wire::REQ_STOP, 0, 0, T).await.unwrap();
        assert_eq!(
            device
                .control_in(wire::REQ_GET_CHANNEL, 0, 0, 2, T)
                .await
                .unwrap(),
            IDLE_CHANNEL.to_le_bytes()
        );
        assert_eq!(
            device.control_in(wire::REQ_GET_USRLED, 0, 0, 1, T).await.unwrap(),
            [0]
        );
        // Squelch is not part of the idle reset.
        assert_eq!(
            device
                .control_in(wire::REQ_GET_SQUELCH, 0, 0, 1, T)
                .await
                .unwrap(),
            [0xEC]
        );
    }

    #[tokio::test]
    async fn what_the_real_device_refuses_is_refused() {
        let mut device = connect();
        for (low, high) in [(2048, 2480), (2400, 3073), (2480, 2400)] {
            assert!(matches!(
                device.control_out(wire::REQ_SPECAN, low, high, T).await,
                Err(Error::Protocol(_))
            ));
        }
        // Transmit test, range test, repeater, jamming: not part of the simulator at all.
        for request in [20u8, 30, 31, 59] {
            assert!(matches!(
                device.control_out(request, 0, 0, T).await,
                Err(Error::Protocol(_))
            ));
        }
    }

    #[test]
    fn the_air_has_a_floor_a_network_and_an_intermittent_advertiser() {
        assert!(reading(2460, 0) <= NOISE + 2);
        assert_eq!(reading(WIFI.0, 1), WIFI.1);
        assert_eq!(reading(2402, 0), ADVERTISING.1);
        assert!(reading(2402, 1) < ADVERTISING.1);
    }
}

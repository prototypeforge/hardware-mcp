//! The meter on Windows, through the Bluetooth stack Windows itself has. It does
//! not have to be paired.

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};
use windows::core::{Ref, GUID};
use windows::Devices::Bluetooth::Advertisement::{
    BluetoothLEAdvertisementReceivedEventArgs, BluetoothLEAdvertisementWatcher,
    BluetoothLEAdvertisementWatcherStatus, BluetoothLEScanningMode,
};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristic, GattClientCharacteristicConfigurationDescriptorValue as Notifications,
    GattCommunicationStatus, GattDeviceService, GattValueChangedEventArgs, GattWriteOption,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothLEDevice};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, DataWriter, IBuffer};

use super::link::{alike, Arrival, Key, Link, Press, FRAME};

/// How long to listen for a meter. It advertises several times a second.
const SCAN: Duration = Duration::from_secs(8);
/// After the first one is heard: long enough to hear a second one.
const LINGER: Duration = Duration::from_millis(1500);
/// It refuses connections for a moment after the previous one ended.
const ATTEMPTS: u32 = 3;

/// The full form of a 16-bit Bluetooth id.
const fn short(id: u16) -> GUID {
    GUID::from_u128(((id as u128) << 96) | 0x0000_0000_0000_1000_8000_0080_5f9b_34fb)
}
const SERVICE: GUID = short(0xFFF0);
const IDENTITY: GUID = short(0xFFF2);
const KEYS: GUID = short(0xFFF3);
const READINGS: GUID = short(0xFFF4);

fn failed(what: &str, error: windows::core::Error) -> Error {
    Error::Transport(format!(
        "{what}: {} ({:#010x})",
        error.message(),
        error.code().0 as u32
    ))
}

fn silent(what: &str) -> Error {
    Error::Transport(format!(
        "{what}: the meter does not answer; is its Bluetooth on, and is it near and not connected to a phone?"
    ))
}

fn written(address: u64) -> String {
    let bytes = address.to_be_bytes();
    let pairs: Vec<String> = bytes[2..].iter().map(|b| format!("{b:02X}")).collect();
    pairs.join(":")
}

fn bytes(buffer: &IBuffer) -> windows::core::Result<Vec<u8>> {
    let mut data = vec![0; buffer.Length()? as usize];
    DataReader::FromBuffer(buffer)?.ReadBytes(&mut data)?;
    Ok(data)
}

/// The meters that can be heard, by address, with the names they give themselves.
fn listen(wanted: Option<&str>) -> Result<BTreeMap<u64, String>> {
    type Heard = Arc<(Mutex<BTreeMap<u64, String>>, Condvar)>;
    let trouble = |e| failed("cannot search for Bluetooth devices", e);
    let heard = Heard::default();
    let watcher = BluetoothLEAdvertisementWatcher::new().map_err(trouble)?;
    let sink = heard.clone();
    let handler = TypedEventHandler::new(
        move |_, event: Ref<'_, BluetoothLEAdvertisementReceivedEventArgs>| {
            let event = event.ok()?;
            let advertisement = event.Advertisement()?;
            let (mut services, address) = (
                advertisement.ServiceUuids()?.into_iter(),
                event.BluetoothAddress()?,
            );
            let (known, changed) = &*sink;
            let mut known = known.lock().unwrap();
            if services.any(|id| id == SERVICE) || known.contains_key(&address) {
                let name = advertisement.LocalName()?.to_string_lossy();
                let entry = known.entry(address).or_default();
                // The name can come in a message of its own.
                if !name.is_empty() {
                    *entry = name;
                }
                changed.notify_all();
            }
            Ok(())
        },
    );
    watcher
        .SetScanningMode(BluetoothLEScanningMode::Active)
        .and_then(|()| watcher.Received(&handler))
        .and_then(|_| watcher.Start())
        .map_err(trouble)?;
    let (known, changed) = &*heard;
    let mut end = Instant::now() + SCAN;
    let mut found = known.lock().unwrap();
    let mut lingering = false;
    loop {
        if watcher.Status() == Ok(BluetoothLEAdvertisementWatcherStatus::Aborted) {
            return Err(Error::Transport(
                "cannot search for Bluetooth devices; is Bluetooth switched on in Windows?".into(),
            ));
        }
        match wanted {
            Some(wanted) if found.keys().any(|&a| written(a) == wanted) => break,
            None if !lingering && !found.is_empty() => {
                lingering = true;
                end = Instant::now() + LINGER;
            }
            _ => {}
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        found = changed
            .wait_timeout(found, left.min(Duration::from_millis(250)))
            .unwrap()
            .0;
    }
    let found = found.clone();
    let _ = watcher.Stop();
    Ok(found)
}

#[derive(Default)]
struct Arrivals {
    count: u64,
    latest: Option<[u8; FRAME]>,
    /// When it last began to measure something else, if that was seen.
    changed: Option<Instant>,
}

type Mailbox = Arc<(Mutex<Arrivals>, Condvar)>;

pub struct WindowsLink {
    name: String,
    address: u64,
    device: BluetoothLEDevice,
    service: GattDeviceService,
    identity: GattCharacteristic,
    keys: GattCharacteristic,
    readings: GattCharacteristic,
    mailbox: Mailbox,
}

impl WindowsLink {
    /// Connect to the meter with the Bluetooth address `wanted`, or the only one that can be heard.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        let mut found = listen(wanted)?;
        if let Some(wanted) = wanted {
            found.retain(|&address, _| written(address) == wanted);
        }
        if found.len() > 1 {
            let list: Vec<String> = found
                .iter()
                .map(|(&a, n)| format!("{} ({n})", written(a)))
                .collect();
            return Err(Error::Transport(format!(
                "{} meters can be heard; pick one by its address: {}",
                found.len(),
                list.join(", ")
            )));
        }
        let (address, name) = found.pop_first().ok_or_else(|| {
            Error::Transport(
                "no HANMATEK CO601 can be heard; switch its Bluetooth on by holding the MENU/BLE key, \
                 and close the app on the phone, since it takes one connection at a time"
                    .into(),
            )
        })?;
        let mut attempt = 1;
        loop {
            match Self::connect(address, &name) {
                Err(_) if attempt < ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_secs(1));
                }
                done => return done,
            }
        }
    }

    fn connect(address: u64, name: &str) -> Result<Self> {
        let trouble = |e| failed("cannot connect to the CO601", e);
        let device = BluetoothLEDevice::FromBluetoothAddressAsync(address)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        // Until the link is complete, whatever fails has to let go of the meter.
        let close = |e: Error| {
            let _ = device.Close();
            e
        };
        let service = Self::service(&device).map_err(close)?;
        let give_up = |e: Error| {
            let _ = service.Close();
            close(e)
        };
        let find = |id| Self::characteristic(&service, id);
        let (identity, keys, readings) =
            (|| Ok((find(IDENTITY)?, find(KEYS)?, find(READINGS)?)))().map_err(give_up)?;
        let link = Self {
            name: name.into(),
            address,
            device: device.clone(),
            service: service.clone(),
            identity,
            keys,
            readings,
            mailbox: Mailbox::default(),
        };
        // From here on dropping the link lets go of the meter.
        link.subscribe()?;
        Ok(link)
    }

    fn service(device: &BluetoothLEDevice) -> Result<GattDeviceService> {
        let trouble = |e| failed("cannot connect to the CO601", e);
        let answer = device
            .GetGattServicesForUuidWithCacheModeAsync(SERVICE, BluetoothCacheMode::Uncached)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        if answer.Status().map_err(trouble)? != GattCommunicationStatus::Success {
            return Err(silent("cannot connect to the CO601"));
        }
        let services = answer.Services().map_err(trouble)?;
        services
            .into_iter()
            .next()
            .ok_or_else(|| Error::Protocol("the meter does not have the Bluetooth service of a CO601".into()))
    }

    fn characteristic(service: &GattDeviceService, id: GUID) -> Result<GattCharacteristic> {
        let trouble = |e| failed("cannot ask the CO601 what it offers", e);
        let answer = service
            .GetCharacteristicsForUuidWithCacheModeAsync(id, BluetoothCacheMode::Uncached)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        if answer.Status().map_err(trouble)? != GattCommunicationStatus::Success {
            return Err(silent("cannot ask the CO601 what it offers"));
        }
        let found = answer.Characteristics().map_err(trouble)?;
        found.into_iter().next().ok_or_else(|| {
            Error::Protocol(format!(
                "the meter lacks the Bluetooth characteristic {:04x}",
                id.data1
            ))
        })
    }

    fn subscribe(&self) -> Result<()> {
        let trouble = |e| failed("cannot ask the CO601 for its readings", e);
        let mailbox = self.mailbox.clone();
        let handler = TypedEventHandler::new(move |_, event: Ref<'_, GattValueChangedEventArgs>| {
            let data = bytes(&event.ok()?.CharacteristicValue()?)?;
            // One frame each; if there are more, the last whole one is the newest.
            if let Some(&frame) = data.as_chunks::<FRAME>().0.last() {
                let (arrivals, changed) = &*mailbox;
                let mut arrivals = arrivals.lock().unwrap();
                arrivals.count += 1;
                if arrivals.latest.is_some_and(|before| !alike(&before, &frame)) {
                    arrivals.changed = Some(Instant::now());
                }
                arrivals.latest = Some(frame);
                changed.notify_all();
            }
            Ok(())
        });
        self.readings.ValueChanged(&handler).map_err(trouble)?;
        let status = self
            .readings
            .WriteClientCharacteristicConfigurationDescriptorAsync(Notifications::Notify)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        if status != GattCommunicationStatus::Success {
            return Err(silent("cannot ask the CO601 for its readings"));
        }
        Ok(())
    }

    fn connected(&self) -> bool {
        self.device.ConnectionStatus() == Ok(BluetoothConnectionStatus::Connected)
    }
}

impl Drop for WindowsLink {
    fn drop(&mut self) {
        if self.connected() {
            let _ = self
                .readings
                .WriteClientCharacteristicConfigurationDescriptorAsync(Notifications::None)
                .and_then(|wait| wait.join());
        }
        let _ = self.service.Close();
        let _ = self.device.Close();
    }
}

impl Link for WindowsLink {
    fn name(&mut self) -> String {
        self.name.clone()
    }

    fn address(&mut self) -> String {
        written(self.address)
    }

    fn identity(&mut self) -> Result<Vec<u8>> {
        let trouble = |e| failed("cannot read what the meter is", e);
        let answer = self
            .identity
            .ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        if answer.Status().map_err(trouble)? != GattCommunicationStatus::Success {
            return Err(silent("cannot read what the meter is"));
        }
        answer.Value().and_then(|value| bytes(&value)).map_err(trouble)
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Arrival>> {
        let deadline = Instant::now() + patience;
        let (arrivals, changed) = &*self.mailbox;
        let mut arrivals = arrivals.lock().unwrap();
        let seen = arrivals.count;
        while arrivals.count == seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            arrivals = changed.wait_timeout(arrivals, left).unwrap().0;
        }
        let steady = arrivals.changed.map_or(Duration::MAX, |at| at.elapsed());
        Ok(arrivals.latest.map(|frame| Arrival { frame, steady }))
    }

    fn press(&mut self, key: Key, how: Press) -> Result<()> {
        let trouble = |e| failed("cannot press a key of the CO601", e);
        let buffer = DataWriter::new()
            .and_then(|writer| {
                writer.WriteBytes(&[key as u8, how as u8])?;
                writer.DetachBuffer()
            })
            .map_err(trouble)?;
        let status = self
            .keys
            .WriteValueWithOptionAsync(&buffer, GattWriteOption::WriteWithResponse)
            .and_then(|wait| wait.join())
            .map_err(trouble)?;
        if status != GattCommunicationStatus::Success {
            return Err(silent("cannot press a key of the CO601"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_and_ids_are_written_as_usual() {
        assert_eq!(written(0xA1B2_C3D4_E5F6), "A1:B2:C3:D4:E5:F6");
        assert_eq!(SERVICE, GUID::from_u128(0x0000fff0_0000_1000_8000_00805f9b34fb));
    }

    /// With a meter near and its Bluetooth on. Presses no key.
    #[test]
    #[ignore = "needs a CO601"]
    fn what_a_real_meter_sends() {
        let start = Instant::now();
        let mut link = WindowsLink::open(None).unwrap();
        println!("connected after {:?}: {:?}", start.elapsed(), link.name());
        println!("identity {:02X?}", link.identity().unwrap());
        for _ in 0..15 {
            println!("{:02X?}", link.frame(Duration::from_secs(2)).unwrap());
        }
    }
}

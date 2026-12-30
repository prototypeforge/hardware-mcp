//! The meter on Linux, through BlueZ, the Bluetooth service nearly every distribution
//! has. It is asked over D-Bus and needs no special rights. The meter does not have
//! to be paired.

use std::collections::HashMap;
use std::io::Read;
use std::net::Shutdown;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};
use zbus::blocking::fdo::ObjectManagerProxy;
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedValue, Value};

use super::link::{pick, Arrival, Heard, Key, Link, Mailbox, Press, ATTEMPTS, LINGER, SCAN};

const BLUEZ: &str = "org.bluez";
const ADAPTER: &str = "org.bluez.Adapter1";
const DEVICE: &str = "org.bluez.Device1";
const CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
/// How long the meter may take to say what it offers.
const DISCOVERY: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(200);

/// The full form of a 16-bit Bluetooth id.
fn long(id: u16) -> String {
    format!("0000{id:04x}-0000-1000-8000-00805f9b34fb")
}
const SERVICE: u16 = 0xFFF0;
const IDENTITY: u16 = 0xFFF2;
const KEYS: u16 = 0xFFF3;
const READINGS: u16 = 0xFFF4;

type Properties = HashMap<String, OwnedValue>;

fn failed(what: &'static str) -> impl Fn(zbus::Error) -> Error {
    move |error| Error::Transport(format!("{what}: {error}"))
}

fn text(properties: &Properties, name: &str) -> Option<String> {
    let value: &str = properties.get(name)?.downcast_ref().ok()?;
    Some(value.into())
}

fn truth(properties: &Properties, name: &str) -> bool {
    properties
        .get(name)
        .is_some_and(|value| matches!(value.downcast_ref::<bool>(), Ok(true)))
}

fn lists(properties: &Properties, name: &str, wanted: &str) -> bool {
    let list = properties.get(name).and_then(|value| value.try_clone().ok());
    list.and_then(|value| Vec::<String>::try_from(value).ok())
        .is_some_and(|list| list.iter().any(|item| item.eq_ignore_ascii_case(wanted)))
}

/// What BlueZ knows: adapters, devices and what they offer.
struct Bluez(Connection);

impl Bluez {
    fn proxy(&self, path: &str, interface: &'static str) -> zbus::Result<Proxy<'static>> {
        Proxy::new(&self.0, BLUEZ, path.to_owned(), interface)
    }

    /// The objects that have `interface`, with its properties, in a fixed order.
    fn objects(&self, interface: &str) -> zbus::Result<Vec<(String, Properties)>> {
        let known = ObjectManagerProxy::new(&self.0, BLUEZ, "/")?.get_managed_objects()?;
        let mut found: Vec<(String, Properties)> = known
            .into_iter()
            .filter_map(|(path, interfaces)| {
                let wanted = interfaces
                    .into_iter()
                    .find(|(name, _)| name.as_str() == interface);
                Some((path.to_string(), wanted?.1))
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(found)
    }

    fn adapter(&self) -> Result<String> {
        let adapters = self.objects(ADAPTER).map_err(|e| {
            Error::Transport(format!(
                "cannot ask BlueZ for Bluetooth; is the service `bluetooth` running? {e}"
            ))
        })?;
        if adapters.is_empty() {
            return Err(Error::Transport("this computer has no Bluetooth adapter".into()));
        }
        let on = adapters
            .into_iter()
            .find(|(_, properties)| truth(properties, "Powered"));
        on.map(|(path, _)| path).ok_or_else(|| {
            Error::Transport("Bluetooth is switched off; `bluetoothctl power on` switches it on".into())
        })
    }

    /// The meters that can be heard.
    fn listen(&self, wanted: Option<&str>) -> Result<Vec<Heard<String>>> {
        let trouble = failed("cannot search for Bluetooth devices");
        let path = self.adapter()?;
        let adapter = self.proxy(&path, ADAPTER).map_err(&trouble)?;
        let filter = HashMap::from([
            ("UUIDs", Value::from(vec![long(SERVICE)])),
            ("Transport", Value::from("le")),
        ]);
        adapter
            .call::<_, _, ()>("SetDiscoveryFilter", &(filter,))
            .and_then(|()| adapter.call::<_, _, ()>("StartDiscovery", &()))
            .map_err(&trouble)?;
        let found = self.wait_for_meters(&format!("{path}/"), wanted);
        let _ = adapter.call::<_, _, ()>("StopDiscovery", &());
        found.map_err(trouble)
    }

    fn wait_for_meters(&self, below: &str, wanted: Option<&str>) -> zbus::Result<Vec<Heard<String>>> {
        let mut end = Instant::now() + SCAN;
        let mut lingering = false;
        loop {
            let found: Vec<Heard<String>> = self
                .objects(DEVICE)?
                .into_iter()
                // It remembers devices that are gone; one it hears now has a signal strength.
                .filter(|(path, p)| {
                    path.starts_with(below) && p.contains_key("RSSI") && lists(p, "UUIDs", &long(SERVICE))
                })
                .filter_map(|(path, p)| {
                    Some(Heard {
                        address: text(&p, "Address")?,
                        name: text(&p, "Name").unwrap_or_default(),
                        place: path,
                    })
                })
                .collect();
            if wanted.is_some_and(|wanted| found.iter().any(|h| h.address == wanted)) {
                return Ok(found);
            }
            if wanted.is_none() && !lingering && !found.is_empty() {
                lingering = true;
                end = Instant::now() + LINGER;
            }
            if Instant::now() >= end {
                return Ok(found);
            }
            std::thread::sleep(POLL);
        }
    }

    /// The path of a characteristic of a connected meter.
    fn characteristic(&self, device: &str, id: u16) -> Result<Proxy<'static>> {
        let trouble = failed("cannot ask the CO601 what it offers");
        let (below, id) = (format!("{device}/"), long(id));
        let known = self.objects(CHARACTERISTIC).map_err(&trouble)?;
        let found = known.into_iter().find(|(path, properties)| {
            path.starts_with(&below)
                && text(properties, "UUID").is_some_and(|uuid| uuid.eq_ignore_ascii_case(&id))
        });
        let (path, _) = found
            .ok_or_else(|| Error::Protocol(format!("the meter lacks the Bluetooth characteristic {id}")))?;
        self.proxy(&path, CHARACTERISTIC).map_err(trouble)
    }
}

/// A connection to the meter, which ends when this is dropped.
struct Connected(Proxy<'static>);

impl Drop for Connected {
    fn drop(&mut self) {
        let _ = self.0.call::<_, _, ()>("Disconnect", &());
    }
}

pub struct LinuxLink {
    name: String,
    address: String,
    identity: Proxy<'static>,
    keys: Proxy<'static>,
    /// Where BlueZ writes the readings; closing it ends them.
    readings: UnixStream,
    mailbox: Mailbox,
    _connected: Connected,
}

impl LinuxLink {
    /// Connect to the meter with the Bluetooth address `wanted`, or the only one that can be heard.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        let bus = Connection::system().map_err(failed("cannot reach D-Bus, which Bluetooth needs"))?;
        Self::open_on(bus, wanted)
    }

    fn open_on(bus: Connection, wanted: Option<&str>) -> Result<Self> {
        let bluez = Bluez(bus);
        let meter = pick(bluez.listen(wanted)?, wanted)?;
        let mut attempt = 1;
        loop {
            match Self::connect(&bluez, &meter) {
                Err(_) if attempt < ATTEMPTS => {
                    attempt += 1;
                    std::thread::sleep(Duration::from_secs(1));
                }
                done => return done,
            }
        }
    }

    fn connect(bluez: &Bluez, meter: &Heard<String>) -> Result<Self> {
        let trouble = failed("cannot connect to the CO601");
        let device = Connected(bluez.proxy(&meter.place, DEVICE).map_err(&trouble)?);
        device.0.call::<_, _, ()>("Connect", &()).map_err(&trouble)?;
        let end = Instant::now() + DISCOVERY;
        // Asked afresh each time: a proxy would keep the first answer.
        while !bluez
            .objects(DEVICE)
            .map_err(&trouble)?
            .iter()
            .any(|(path, p)| *path == meter.place && truth(p, "ServicesResolved"))
        {
            if Instant::now() >= end {
                return Err(Error::Transport(
                    "cannot connect to the CO601: it does not say what it offers".into(),
                ));
            }
            std::thread::sleep(POLL);
        }
        let find = |id| bluez.characteristic(&meter.place, id);
        let (identity, keys, notifier) = (find(IDENTITY)?, find(KEYS)?, find(READINGS)?);
        let mailbox = Mailbox::default();
        Ok(Self {
            name: meter.name.clone(),
            address: meter.address.clone(),
            identity,
            keys,
            readings: Self::subscribe(&notifier, mailbox.clone())?,
            mailbox,
            _connected: device,
        })
    }

    fn subscribe(notifier: &Proxy<'static>, mailbox: Mailbox) -> Result<UnixStream> {
        let nothing = HashMap::<&str, Value<'_>>::new();
        let (socket, _size): (zbus::zvariant::OwnedFd, u16) = notifier
            .call("AcquireNotify", &(nothing,))
            .map_err(failed("cannot ask the CO601 for its readings"))?;
        let trouble = |e: std::io::Error| Error::Transport(format!("cannot read the CO601: {e}"));
        let readings = UnixStream::from(OwnedFd::from(socket));
        readings.set_nonblocking(false).map_err(trouble)?;
        let mut incoming = readings.try_clone().map_err(trouble)?;
        std::thread::Builder::new()
            .name("hanmatek-co601-readings".into())
            .spawn(move || {
                // Each read gives one notification. It ends with the connection.
                let mut data = [0; 512];
                loop {
                    match incoming.read(&mut data) {
                        Ok(0) => break,
                        Ok(length) => mailbox.receive(&data[..length]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            })
            .map_err(trouble)?;
        Ok(readings)
    }
}

impl Drop for LinuxLink {
    fn drop(&mut self) {
        let _ = self.readings.shutdown(Shutdown::Both);
    }
}

impl Link for LinuxLink {
    fn name(&mut self) -> String {
        self.name.clone()
    }

    fn address(&mut self) -> String {
        self.address.clone()
    }

    fn identity(&mut self) -> Result<Vec<u8>> {
        let nothing = HashMap::<&str, Value<'_>>::new();
        self.identity
            .call("ReadValue", &(nothing,))
            .map_err(failed("cannot read what the meter is"))
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Arrival>> {
        Ok(self.mailbox.next(patience))
    }

    fn press(&mut self, key: Key, how: Press) -> Result<()> {
        let answered = HashMap::from([("type", Value::from("request"))]);
        self.keys
            .call("WriteValue", &(vec![key as u8, how as u8], answered))
            .map_err(failed("cannot press a key of the CO601"))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixDatagram;
    use std::sync::{Arc, LazyLock, Mutex};

    use zbus::blocking::connection::Builder;
    use zbus::fdo;

    use super::*;

    type Options = HashMap<String, OwnedValue>;

    /// What was asked of the simulated BlueZ.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<String>>>);

    impl Log {
        fn add(&self, line: impl Into<String>) {
            self.0.lock().unwrap().push(line.into());
        }
    }

    struct Adapter(Log, bool);

    #[zbus::interface(name = "org.bluez.Adapter1")]
    impl Adapter {
        fn set_discovery_filter(&self, filter: Options) {
            assert!(lists(&filter, "UUIDs", &long(SERVICE)));
        }
        fn start_discovery(&self) {
            self.0.add("start");
        }
        fn stop_discovery(&self) {
            self.0.add("stop");
        }
        #[zbus(property)]
        fn powered(&self) -> bool {
            self.1
        }
    }

    struct Device {
        log: Log,
        address: &'static str,
        service: u16,
        refusals: u32,
        connected: bool,
    }

    #[zbus::interface(name = "org.bluez.Device1")]
    impl Device {
        fn connect(&mut self) -> fdo::Result<()> {
            self.log.add("connect");
            if self.refusals > 0 {
                self.refusals -= 1;
                return Err(fdo::Error::Failed("le-connection-abort-by-local".into()));
            }
            self.connected = true;
            Ok(())
        }
        fn disconnect(&mut self) {
            self.log.add("disconnect");
            self.connected = false;
        }
        #[zbus(property)]
        fn address(&self) -> &str {
            self.address
        }
        #[zbus(property)]
        fn name(&self) -> &str {
            "BDM"
        }
        #[zbus(property, name = "RSSI")]
        fn rssi(&self) -> i16 {
            -60
        }
        #[zbus(property, name = "UUIDs")]
        fn uuids(&self) -> Vec<String> {
            vec![long(self.service)]
        }
        #[zbus(property)]
        fn services_resolved(&self) -> bool {
            self.connected
        }
    }

    struct Characteristic(Log, u16);

    #[zbus::interface(name = "org.bluez.GattCharacteristic1")]
    impl Characteristic {
        fn read_value(&self, _options: Options) -> Vec<u8> {
            assert_eq!(self.1, IDENTITY);
            vec![61, 0, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        }
        fn write_value(&self, value: Vec<u8>, options: Options) {
            assert_eq!(text(&options, "type").as_deref(), Some("request"));
            self.0.add(format!("write {:04x} {value:?}", self.1));
        }
        fn acquire_notify(&self, _options: Options) -> (zbus::zvariant::OwnedFd, u16) {
            assert_eq!(self.1, READINGS);
            let (here, there) = UnixDatagram::pair().unwrap();
            let log = self.0.clone();
            std::thread::spawn(move || {
                let mut n = 0u8;
                // Until the other side closes it.
                while here
                    .send(&[0xA2, 0, 0xF0, n, 0, 0x80, 0, 0, 0, 0, 0, 0, 4, 0, 0])
                    .is_ok()
                {
                    n = n.wrapping_add(1);
                    std::thread::sleep(Duration::from_millis(20));
                }
                log.add("notifications end");
            });
            (OwnedFd::from(there).into(), 23)
        }
        #[zbus(property, name = "UUID")]
        fn uuid(&self) -> String {
            long(self.1)
        }
    }

    /// Looks after the sockets of the simulated bus.
    static RUNTIME: LazyLock<tokio::runtime::Runtime> =
        LazyLock::new(|| tokio::runtime::Runtime::new().unwrap());

    const FIRST: &str = "A1:B2:C3:D4:E5:F6";
    const SECOND: &str = "A1:B2:C3:D4:E5:F7";

    /// A BlueZ with the devices given as address, service and refused connections. The
    /// first connection is where the meters are, the second has to stay open.
    fn bluez(powered: bool, devices: &[(&'static str, u16, u32)]) -> (Connection, Connection, Log) {
        let log = Log::default();
        let _inside = RUNTIME.enter();
        let (here, there) = tokio::net::UnixStream::pair().unwrap();
        let guid = zbus::Guid::generate();
        let mut server = Builder::unix_stream(there)
            .server(guid)
            .unwrap()
            .p2p()
            .serve_at("/", fdo::ObjectManager)
            .unwrap()
            .serve_at("/org/bluez/hci0", Adapter(log.clone(), powered))
            .unwrap();
        for &(address, service, refusals) in devices {
            let path = format!("/org/bluez/hci0/dev_{}", address.replace(':', "_"));
            let device = Device {
                log: log.clone(),
                address,
                service,
                refusals,
                connected: false,
            };
            server = server.serve_at(path.clone(), device).unwrap();
            for id in [IDENTITY, KEYS, READINGS] {
                let path = format!("{path}/service0010/char{id:04x}");
                server = server.serve_at(path, Characteristic(log.clone(), id)).unwrap();
            }
        }
        let server = std::thread::spawn(move || server.build().unwrap());
        let client = Builder::unix_stream(here).p2p().build().unwrap();
        (client, server.join().unwrap(), log)
    }

    #[test]
    fn a_meter_is_found_read_pressed_and_let_go() {
        // Its first attempt is refused, as right after a disconnect.
        let (bus, _server, log) = bluez(true, &[(FIRST, SERVICE, 1), (SECOND, 0x180F, 0)]);
        let mut link = LinuxLink::open_on(bus, None).unwrap();
        assert_eq!((link.name().as_str(), link.address().as_str()), ("BDM", FIRST));
        assert_eq!(link.identity().unwrap()[..5], [61, 0, 1, 1, 1]);
        let first = link.frame(Duration::from_secs(2)).unwrap().unwrap();
        let next = link.frame(Duration::from_secs(2)).unwrap().unwrap();
        assert!(first.frame[3] != next.frame[3] && next.frame[0] == 0xA2);
        link.press(Key::Range, Press::Long).unwrap();
        drop(link);
        let end = Instant::now() + Duration::from_secs(5);
        while !log.0.lock().unwrap().iter().any(|l| l == "notifications end") {
            assert!(Instant::now() < end, "the readings go on");
            std::thread::sleep(Duration::from_millis(10));
        }
        let asked = log
            .0
            .lock()
            .unwrap()
            .join(", ")
            .replace(", notifications end", "");
        assert_eq!(
            asked,
            "start, stop, connect, disconnect, connect, write fff3 [2, 0], disconnect"
        );
    }

    #[test]
    fn one_of_several_has_to_be_named() {
        let meters = [(FIRST, SERVICE, 0), (SECOND, SERVICE, 0)];
        let (bus, _server, _log) = bluez(true, &meters);
        let why = LinuxLink::open_on(bus, None).err().unwrap().to_string();
        assert!(why.contains(FIRST) && why.contains(SECOND), "{why}");
        let (bus, _server, _log) = bluez(true, &meters);
        assert_eq!(LinuxLink::open_on(bus, Some(SECOND)).unwrap().address(), SECOND);
    }

    #[test]
    fn bluetooth_that_is_off_is_named() {
        let (bus, _server, log) = bluez(false, &[]);
        let why = LinuxLink::open_on(bus, None).err().unwrap().to_string();
        assert!(why.contains("switched off"), "{why}");
        assert!(log.0.lock().unwrap().is_empty());
    }

    /// With a meter near and its Bluetooth on. Presses no key.
    #[test]
    #[ignore = "needs a CO601"]
    fn what_a_real_meter_sends() {
        let start = Instant::now();
        let mut link = LinuxLink::open(None).unwrap();
        println!("connected after {:?}: {:?}", start.elapsed(), link.name());
        println!("identity {:02X?}", link.identity().unwrap());
        for _ in 0..15 {
            println!("{:02X?}", link.frame(Duration::from_secs(2)).unwrap());
        }
    }
}

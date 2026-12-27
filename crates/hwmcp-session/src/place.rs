//! Where an address leads, as opposed to how it is spelled.
//!
//! `tcp://localhost:5025`, `tcp://127.1:5025` and `tcp://127.0.0.1` are one
//! endpoint; `/dev/serial/by-id/...` and `/dev/ttyACM0` can be one port. Policy
//! rules and the one-controller-per-instrument check compare places, so a
//! client cannot get a second connection or a different policy by respelling.

use std::collections::BTreeSet;
use std::net::{IpAddr, ToSocketAddrs};

use hwmcp_devices::parse_address;
use hwmcp_transport::{Address, DeviceAddress, DevicePlace};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    /// A network endpoint: every IP the host resolves to, and the port.
    Net {
        ips: BTreeSet<IpAddr>,
        host: String,
        port: u16,
    },
    /// A serial device node, with links and `.`/`..` resolved. The baud rate
    /// and the protocol spoken over it do not make it another port.
    Port(String),
    /// Anything else, in its canonical text.
    Other(String),
}

impl Place {
    /// Work out where `address` leads. Resolves host names, so it may block
    /// for as long as a DNS lookup takes; call it off the async workers.
    pub(crate) fn of(address: &Address) -> Self {
        match address {
            Address::Tcp { host, port }
            | Address::Hislip { host, port, .. }
            | Address::Vxi11 { host, port, .. }
            | Address::ModbusTcp { host, port, .. } => {
                let ips = (host.as_str(), *port)
                    .to_socket_addrs()
                    .map(|found| found.map(|a| a.ip()).collect())
                    .unwrap_or_default();
                Self::Net {
                    ips,
                    host: host.to_ascii_lowercase(),
                    port: *port,
                }
            }
            Address::Serial { path, .. }
            | Address::Modbus { path, .. }
            | Address::Shell { path, .. }
            | Address::Device(DeviceAddress {
                place: DevicePlace::Serial(path),
                ..
            }) => Self::Port(port_name(path)),
            other => Self::Other(other.to_string()),
        }
    }

    /// The place a piece of text names; text that is not an address is only itself.
    pub(crate) fn of_text(text: &str) -> Self {
        match parse_address(text) {
            Ok(address) => Self::of(&address),
            Err(_) => Self::Other(text.trim().to_string()),
        }
    }

    /// Whether both lead to the same endpoint.
    pub(crate) fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Net { ips, host, port },
                Self::Net {
                    ips: other_ips,
                    host: other_host,
                    port: other_port,
                },
            ) => port == other_port && (host == other_host || !ips.is_disjoint(other_ips)),
            _ => self == other,
        }
    }
}

pub(crate) fn port_name(path: &str) -> String {
    match std::fs::canonicalize(path) {
        Ok(real) => real.to_string_lossy().into_owned(),
        // Not a file on this system (a Windows COM port, or not plugged in): compare the name.
        Err(_) if path.contains('/') => path.to_string(),
        Err(_) => path.to_ascii_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(text: &str) -> Place {
        Place::of_text(text)
    }

    #[test]
    fn spellings_of_one_network_endpoint_are_one_place() {
        let canonical = place("tcp://127.0.0.1:5025");
        for other in [
            "tcp://127.0.0.1",
            "tcp://localhost:5025",
            "tcp://LOCALHOST:5025",
            "TCP://127.0.0.1:5025/",
        ] {
            assert!(canonical.same(&place(other)), "{other}");
        }
        assert!(!canonical.same(&place("tcp://127.0.0.1:5026")));
        assert!(!canonical.same(&place("tcp://127.0.0.2:5025")));
        assert!(!canonical.same(&place("sim://dmm")));
    }

    #[test]
    fn a_host_that_does_not_resolve_is_compared_by_name() {
        let a = place("tcp://no-such-host.invalid:5025");
        assert!(a.same(&place("tcp://NO-SUCH-HOST.invalid")));
        assert!(!a.same(&place("tcp://other-host.invalid:5025")));
    }

    #[cfg(unix)]
    #[test]
    fn a_serial_port_is_one_place_whatever_the_baud_path_spelling_or_protocol() {
        let dir = std::env::temp_dir().join(format!("hwmcp-place-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let node = dir.join("ttyFAKE0");
        std::fs::write(&node, b"").unwrap();
        let link = dir.join("by-id-link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&node, &link).unwrap();
        // Addresses only name nodes under /dev; build these directly to use a scratch file.
        let serial = |path: String, baud| Place::of(&Address::Serial { path, baud });
        let node = node.display().to_string();
        let canonical = serial(node.clone(), 9600);
        let others = [
            Place::of(&Address::Device(DeviceAddress {
                scheme: "device",
                rest: "anything".into(),
                place: DevicePlace::Serial(node.clone()),
            })),
            serial(node.clone(), 115200),
            serial(format!("{}//ttyFAKE0", dir.display()), 9600),
            serial(link.display().to_string(), 9600),
            Place::of(&Address::Shell {
                path: node.clone(),
                baud: 9600,
            }),
            Place::of(&Address::Modbus {
                path: node.clone(),
                baud: 9600,
                unit: 3,
            }),
        ];
        for other in others {
            assert!(canonical.same(&other), "{other:?}");
        }
        assert!(!canonical.same(&place("serial:///dev/ttyOTHER0")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn simulators_and_usb_devices_are_compared_by_canonical_address() {
        assert!(place("sim://dmm").same(&place("sim://dmm/")));
        assert!(!place("sim://dmm").same(&place("sim://psu")));
        assert!(place("not an address").same(&place(" not an address ")));
    }
}

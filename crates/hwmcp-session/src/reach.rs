//! Which addresses `connect` may lead to.
//!
//! The address comes from the model, and the model reads text it should not
//! trust. Left alone, `connect` would open a connection from this computer to
//! any host and port, or open any serial device. So network hosts and serial
//! ports must be known: allowed by the operator, saved on the bench, found by
//! discovery, or (for serial ports) a USB adapter plugged in right now.
//! Simulators, USB instruments and plugins are local and always reachable.

use std::net::IpAddr;
use std::sync::Mutex;

use hwmcp_core::{Error, Result};
use hwmcp_transport::Address;

use crate::place::port_name;

#[derive(Debug, Default)]
pub(crate) struct Reach {
    any: bool,
    hosts: Vec<String>,
    networks: Vec<(IpAddr, u8)>,
    ports: Vec<String>,
    /// Hosts and ports that became known while running.
    trusted: Mutex<(Vec<String>, Vec<String>)>,
}

/// A host as it is compared: an IP address in its one canonical spelling, or
/// a lower-case name. Other spellings of an IP address (`127.1`, a decimal
/// number) stay names, so they match nothing by accident.
fn host_key(host: &str) -> String {
    let bare = host.trim().trim_start_matches('[').trim_end_matches(']');
    match bare.parse::<IpAddr>() {
        Ok(ip) => ip.to_string(),
        Err(_) => bare.trim_end_matches('.').to_ascii_lowercase(),
    }
}

fn is_port(entry: &str) -> bool {
    entry.starts_with('/')
        || entry.to_ascii_uppercase().starts_with("COM") && entry[3..].parse::<u16>().is_ok()
}

fn within(ip: IpAddr, (network, bits): (IpAddr, u8)) -> bool {
    let masked = |address: IpAddr| match address {
        IpAddr::V4(v4) => Some((u128::from(u32::from(v4)), 32)),
        IpAddr::V6(v6) => Some((u128::from(v6), 128)),
    };
    match (masked(ip), masked(network)) {
        (Some((a, width)), Some((b, other))) if width == other => {
            let shift = u32::from(width) - u32::from(bits.min(width));
            shift >= 128 || a >> shift == b >> shift
        }
        _ => false,
    }
}

impl Reach {
    /// Read the operator's list: host names, IP addresses, networks such as
    /// `192.168.1.0/24`, serial ports, or `any`.
    pub(crate) fn new(entries: &[String]) -> Result<Self> {
        let mut reach = Self::default();
        for entry in entries.iter().map(|e| e.trim()) {
            let bad = |why: &str| Error::Unsupported(format!("connect target {entry:?}: {why}"));
            if entry.eq_ignore_ascii_case("any") {
                reach.any = true;
            } else if is_port(entry) {
                reach.ports.push(entry.to_string());
            } else if let Some((network, bits)) = entry.split_once('/') {
                let network: IpAddr = network
                    .parse()
                    .map_err(|_| bad("the network is not an IP address"))?;
                let width = if network.is_ipv4() { 32 } else { 128 };
                let bits: u8 = bits
                    .parse()
                    .ok()
                    .filter(|b| *b <= width)
                    .ok_or_else(|| bad("the prefix length is out of range"))?;
                reach.networks.push((network, bits));
            } else if entry.is_empty() || entry.contains("://") || entry.contains(char::is_whitespace) {
                return Err(bad(
                    "expected a host name, an IP address, a network such as 192.168.1.0/24, \
                     a serial port, or \"any\"",
                ));
            } else {
                reach.hosts.push(host_key(entry));
            }
        }
        Ok(reach)
    }

    /// Make the host or serial port of `address` connectable from now on.
    pub(crate) fn trust(&self, address: &Address) {
        let mut trusted = self.trusted.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(host) = address.host() {
            let host = host_key(host);
            if !trusted.0.contains(&host) {
                trusted.0.push(host);
            }
        } else if let Some(port) = address.port_path() {
            let port = port_name(port);
            if !trusted.1.contains(&port) {
                trusted.1.push(port);
            }
        }
    }

    /// Refuse an address that leads somewhere nobody vouched for. Reads the
    /// file system and the list of serial ports, so call it off the async workers.
    pub(crate) fn permits(&self, address: &Address) -> Result<()> {
        if self.any {
            return Ok(());
        }
        let trusted = self.trusted.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let (what, allow) = if let Some(host) = address.host() {
            let host = host_key(host);
            let listed = self.hosts.contains(&host)
                || trusted.0.contains(&host)
                || host
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| self.networks.iter().any(|network| within(ip, *network)));
            if listed {
                return Ok(());
            }
            ("host", host)
        } else if let Some(port) = address.port_path() {
            let real = port_name(port);
            let listed = trusted.1.contains(&real)
                || self.ports.iter().any(|p| port_name(p) == real)
                || hwmcp_transport::usb_serial_ports()
                    .iter()
                    .any(|p| port_name(p) == real);
            if listed {
                return Ok(());
            }
            ("serial port", port.to_string())
        } else {
            return Ok(());
        };
        Err(Error::PolicyDenied(format!(
            "{address} is not a known instrument address. connect only reaches instruments that \
             discover found, that are saved under a name, or whose {what} the operator allowed. \
             The operator can allow this one by starting the server with --allow-connect {allow}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmcp_devices::parse_address;

    fn reach(entries: &[&str]) -> Reach {
        Reach::new(&entries.iter().map(|e| e.to_string()).collect::<Vec<_>>()).unwrap()
    }

    fn permits(reach: &Reach, address: &str) -> bool {
        reach.permits(&parse_address(address).unwrap()).is_ok()
    }

    #[test]
    fn local_instruments_are_always_reachable() {
        let nothing = reach(&[]);
        for address in [
            "sim://dmm",
            "usbtmc://1ab1:04ce",
            "plugin://bridge",
            "ubertooth://",
        ] {
            assert!(permits(&nothing, address), "{address}");
        }
    }

    #[test]
    fn hosts_must_be_known() {
        let nothing = reach(&[]);
        for address in [
            "tcp://127.0.0.1:22",
            "tcp://localhost:6379",
            "hislip://169.254.169.254",
            "vxi11://10.0.0.7",
            "modbus-tcp://printer.lan",
            "tcp://[::1]:5025",
        ] {
            let refused = nothing.permits(&parse_address(address).unwrap()).unwrap_err();
            assert!(
                matches!(&refused, Error::PolicyDenied(why) if why.contains("--allow-connect")),
                "{refused}"
            );
        }
    }

    #[test]
    fn the_operator_allows_hosts_networks_or_everything() {
        let some = reach(&["Scope.Lab.", "192.168.1.0/24", "10.1.2.3", "fd00::/8"]);
        for address in [
            "tcp://scope.lab:5025",
            "hislip://SCOPE.LAB",
            "tcp://192.168.1.50",
            "vxi11://192.168.1.255",
            "tcp://10.1.2.3:9",
            "tcp://[fd00::12]:5025",
        ] {
            assert!(permits(&some, address), "{address}");
        }
        for address in [
            "tcp://192.168.2.1",
            "tcp://10.1.2.4",
            "tcp://scope.lab.evil.example",
            "tcp://[fe80::1]:5025",
        ] {
            assert!(!permits(&some, address), "{address}");
        }
        assert!(permits(&reach(&["any"]), "tcp://example.com:80"));
        assert!(permits(&reach(&["0.0.0.0/0"]), "tcp://8.8.8.8"));
        assert!(!permits(&reach(&["0.0.0.0/0"]), "tcp://[::1]"));
    }

    #[test]
    fn other_spellings_of_an_allowed_ip_do_not_slip_through_or_in() {
        // The resolver reads these as 127.0.0.1; they are compared as names.
        let loopback = reach(&["10.0.0.0/8"]);
        for address in [
            "tcp://127.1",
            "tcp://2130706433",
            "tcp://0x7f.0.0.1",
            "tcp://10.0.0.1.evil.example",
        ] {
            assert!(!permits(&loopback, address), "{address}");
        }
    }

    #[test]
    fn what_was_discovered_or_saved_becomes_reachable_on_any_port() {
        let nothing = reach(&[]);
        nothing.trust(&parse_address("tcp://192.168.1.77:5025").unwrap());
        assert!(permits(&nothing, "hislip://192.168.1.77"));
        assert!(!permits(&nothing, "tcp://192.168.1.78:5025"));
        nothing.trust(&parse_address("serial:///dev/ttyS9").unwrap());
        assert!(permits(&nothing, "modbus:///dev/ttyS9?unit=2"));
    }

    #[test]
    fn serial_ports_must_be_known() {
        let some = reach(&["/dev/ttyS1", "com7"]);
        assert!(permits(&some, "serial:///dev/ttyS1?baud=9600"));
        assert!(permits(&some, "shell://COM7"));
        assert!(!permits(&some, "serial:///dev/ttyS2"));
        assert!(!permits(&some, "serial:///dev/console"));
        assert!(!permits(&some, "serial://COM8"));
    }

    #[test]
    fn a_bad_list_is_refused() {
        for entry in [
            "10.0.0.0/33",
            "host/24",
            "tcp://10.0.0.1",
            "",
            "two words",
            "::1/129",
        ] {
            assert!(Reach::new(&[entry.to_string()]).is_err(), "{entry:?}");
        }
    }
}

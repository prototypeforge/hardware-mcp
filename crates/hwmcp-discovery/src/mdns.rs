//! A minimal DNS-SD browser over multicast DNS, enough to find LXI instruments.
//!
//! It sends one-shot queries (RFC 6762 section 5.1) from an ephemeral port, so
//! responders answer directly by unicast and no multicast group membership or
//! port 5353 is needed.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use tokio::net::UdpSocket;

/// Where multicast DNS queries go.
pub const MDNS_GROUP: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(224, 0, 0, 251)), 5353);

/// The DNS-SD service types LXI instruments announce.
pub const SERVICE_TYPES: &[&str] = &[
    "_scpi-raw._tcp.local",
    "_hislip._tcp.local",
    "_vxi-11._tcp.local",
    "_lxi._tcp.local",
];

const TYPE_A: u16 = 1;
const TYPE_PTR: u16 = 12;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;
/// "Unicast response wanted" bit in the question class.
const QU: u16 = 0x8000;

/// One announced service instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// For example `_scpi-raw._tcp.local`.
    pub service_type: String,
    /// The instance label, usually the instrument's model and serial number.
    pub instance: String,
    pub host: String,
    pub port: Option<u16>,
    pub addresses: Vec<IpAddr>,
    pub txt: BTreeMap<String, String>,
}

/// Build one query packet with a PTR question per service type.
pub fn encode_query(id: u16, service_types: &[&str]) -> Vec<u8> {
    let mut packet = Vec::new();
    packet.extend_from_slice(&id.to_be_bytes());
    packet.extend_from_slice(&[0, 0]); // standard query
    packet.extend_from_slice(&(service_types.len() as u16).to_be_bytes());
    packet.extend_from_slice(&[0; 6]); // no answer, authority or additional records
    for name in service_types {
        encode_name(name, &mut packet);
        packet.extend_from_slice(&TYPE_PTR.to_be_bytes());
        packet.extend_from_slice(&(CLASS_IN | QU).to_be_bytes());
    }
    packet
}

pub(crate) fn encode_name(name: &str, out: &mut Vec<u8>) {
    for label in name.trim_end_matches('.').split('.') {
        let label = &label.as_bytes()[..label.len().min(63)];
        out.push(label.len() as u8);
        out.extend_from_slice(label);
    }
    out.push(0);
}

/// Read a possibly compressed name starting at `at`. Returns the labels and
/// the offset just past the name in the record it started in.
fn read_name(packet: &[u8], mut at: usize) -> Option<(Vec<String>, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    // Each jump must go backwards, which bounds the loop on hostile input.
    let mut jumps = 0;
    loop {
        let length = *packet.get(at)? as usize;
        match length {
            0 => return Some((labels, end.unwrap_or(at + 1))),
            1..=63 => {
                let label = packet.get(at + 1..at + 1 + length)?;
                labels.push(String::from_utf8_lossy(label).into_owned());
                at += 1 + length;
            }
            _ if length & 0xC0 == 0xC0 => {
                let target = ((length & 0x3F) << 8) | *packet.get(at + 1)? as usize;
                end.get_or_insert(at + 2);
                jumps += 1;
                if target >= at || jumps > 32 {
                    return None;
                }
                at = target;
            }
            _ => return None,
        }
    }
}

#[derive(Debug)]
enum Data {
    Pointer(Vec<String>),
    Server { port: u16, target: String },
    Text(BTreeMap<String, String>),
    Address(IpAddr),
}

/// The resource records of one response; malformed input gives `None`.
fn parse_records(packet: &[u8]) -> Option<Vec<(String, Data)>> {
    let word = |at: usize| Some(u16::from_be_bytes([*packet.get(at)?, *packet.get(at + 1)?]));
    let is_response = packet.get(2)? & 0x80 != 0;
    if !is_response {
        return None;
    }
    let questions = word(4)?;
    let records = word(6)? as usize + word(8)? as usize + word(10)? as usize;
    let mut at = 12;
    for _ in 0..questions {
        at = read_name(packet, at)?.1 + 4;
    }
    let mut parsed = Vec::new();
    for _ in 0..records {
        let (name, after) = read_name(packet, at)?;
        let kind = word(after)?;
        let length = word(after + 8)? as usize;
        let start = after + 10;
        let data = packet.get(start..start + length)?;
        at = start + length;
        let data = match kind {
            TYPE_PTR => Data::Pointer(read_name(packet, start)?.0),
            TYPE_SRV if length >= 7 => Data::Server {
                port: word(start + 4)?,
                target: read_name(packet, start + 6)?.0.join("."),
            },
            TYPE_TXT => {
                let mut text = BTreeMap::new();
                let mut rest = data;
                while let Some((&n, tail)) = rest.split_first() {
                    let entry = tail.get(..n as usize)?;
                    rest = &tail[n as usize..];
                    let entry = String::from_utf8_lossy(entry);
                    if let Some((key, value)) = entry.split_once('=') {
                        text.insert(key.to_string(), value.to_string());
                    }
                }
                Data::Text(text)
            }
            TYPE_A if length == 4 => {
                Data::Address(IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3])))
            }
            TYPE_AAAA if length == 16 => {
                let octets: [u8; 16] = data.try_into().ok()?;
                Data::Address(IpAddr::V6(Ipv6Addr::from(octets)))
            }
            _ => continue,
        };
        parsed.push((name.join(".").to_ascii_lowercase(), data));
    }
    Some(parsed)
}

/// Turn one response packet into the services it announces. `sender` stands in
/// for the address when the responder did not include one.
pub fn parse_response(packet: &[u8], sender: IpAddr) -> Vec<Service> {
    let Some(records) = parse_records(packet) else {
        return Vec::new();
    };
    let mut services = Vec::new();
    for (service_type, data) in &records {
        let Data::Pointer(instance_labels) = data else {
            continue;
        };
        if !SERVICE_TYPES.contains(&service_type.as_str()) {
            continue;
        }
        let full = instance_labels.join(".").to_ascii_lowercase();
        let of_instance = records.iter().filter(|(name, _)| *name == full);
        let server = of_instance.clone().find_map(|(_, d)| match d {
            Data::Server { port, target } => Some((*port, target.clone())),
            _ => None,
        });
        let txt = of_instance
            .filter_map(|(_, d)| match d {
                Data::Text(text) => Some(text.clone()),
                _ => None,
            })
            .next()
            .unwrap_or_default();
        let host = server.as_ref().map(|(_, target)| target.clone());
        let mut addresses: Vec<IpAddr> = records
            .iter()
            .filter(|(name, _)| host.as_ref().is_some_and(|h| h.eq_ignore_ascii_case(name)))
            .filter_map(|(_, d)| match d {
                Data::Address(address) => Some(*address),
                _ => None,
            })
            .collect();
        // Prefer IPv4: link-local IPv6 addresses need a scope to be usable.
        addresses.sort_by_key(|a| !a.is_ipv4());
        if addresses.is_empty() {
            addresses.push(sender);
        }
        services.push(Service {
            service_type: service_type.clone(),
            instance: instance_labels.first().cloned().unwrap_or_default(),
            host: host.unwrap_or_default(),
            port: server.map(|(port, _)| port),
            addresses,
            txt,
        });
    }
    services
}

/// Ask `target` (normally [`MDNS_GROUP`]) which instruments are out there and
/// collect answers until `wait` has passed.
pub async fn browse(target: SocketAddr, wait: Duration) -> std::io::Result<Vec<Service>> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    socket.send_to(&encode_query(0, SERVICE_TYPES), target).await?;
    let mut services: Vec<Service> = Vec::new();
    let mut buffer = vec![0u8; 9000];
    let deadline = tokio::time::Instant::now() + wait;
    while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buffer)).await {
        let (length, sender) = received?;
        for service in parse_response(&buffer[..length], sender.ip()) {
            if !services.contains(&service) {
                services.push(service);
            }
        }
    }
    services.sort_by(|a, b| (&a.instance, &a.service_type).cmp(&(&b.instance, &b.service_type)));
    Ok(services)
}

/// Builds response packets. Used by tests here and by the fake responder in
/// the integration tests.
#[doc(hidden)]
pub mod testing {
    use super::*;

    pub enum Record<'a> {
        Ptr(&'a str, &'a str),
        Srv(&'a str, u16, &'a str),
        Txt(&'a str, &'a [&'a str]),
        A(&'a str, [u8; 4]),
    }

    pub fn response(records: &[Record]) -> Vec<u8> {
        let mut packet = vec![0, 0, 0x84, 0, 0, 0];
        packet.extend_from_slice(&(records.len() as u16).to_be_bytes());
        packet.extend_from_slice(&[0; 4]);
        for record in records {
            let (name, kind, data) = match record {
                Record::Ptr(name, target) => {
                    let mut data = Vec::new();
                    encode_name(target, &mut data);
                    (name, TYPE_PTR, data)
                }
                Record::Srv(name, port, target) => {
                    let mut data = vec![0, 0, 0, 0];
                    data.extend_from_slice(&port.to_be_bytes());
                    encode_name(target, &mut data);
                    (name, TYPE_SRV, data)
                }
                Record::Txt(name, entries) => {
                    let mut data = Vec::new();
                    for entry in *entries {
                        data.push(entry.len() as u8);
                        data.extend_from_slice(entry.as_bytes());
                    }
                    (name, TYPE_TXT, data)
                }
                Record::A(name, octets) => (name, TYPE_A, octets.to_vec()),
            };
            encode_name(name, &mut packet);
            packet.extend_from_slice(&kind.to_be_bytes());
            packet.extend_from_slice(&CLASS_IN.to_be_bytes());
            packet.extend_from_slice(&120u32.to_be_bytes());
            packet.extend_from_slice(&(data.len() as u16).to_be_bytes());
            packet.extend_from_slice(&data);
        }
        packet
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{response, Record};
    use super::*;

    const SENDER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77));

    #[test]
    fn query_asks_for_every_service_type_with_unicast_replies() {
        let query = encode_query(7, &["_scpi-raw._tcp.local", "_lxi._tcp.local"]);
        assert_eq!(&query[..6], [0, 7, 0, 0, 0, 2]);
        let first = b"\x09_scpi-raw\x04_tcp\x05local\x00\x00\x0c\x80\x01";
        assert_eq!(&query[12..12 + first.len()], first);
        assert!(query.ends_with(b"\x04_lxi\x04_tcp\x05local\x00\x00\x0c\x80\x01"));
    }

    #[test]
    fn a_full_announcement_becomes_a_service() {
        let packet = response(&[
            Record::Ptr(
                "_scpi-raw._tcp.local",
                "Rigol DS1054Z #DS1ZA1._scpi-raw._tcp.local",
            ),
            Record::Srv(
                "Rigol DS1054Z #DS1ZA1._scpi-raw._tcp.local",
                5555,
                "rigol-ds1za1.local",
            ),
            Record::Txt(
                "Rigol DS1054Z #DS1ZA1._scpi-raw._tcp.local",
                &[
                    "txtvers=1",
                    "Manufacturer=RIGOL TECHNOLOGIES",
                    "Model=DS1054Z",
                    "flag",
                ],
            ),
            Record::A("rigol-ds1za1.local", [192, 168, 1, 50]),
        ]);
        let services = parse_response(&packet, SENDER);
        assert_eq!(services.len(), 1);
        let s = &services[0];
        assert_eq!(s.service_type, "_scpi-raw._tcp.local");
        assert_eq!(s.instance, "Rigol DS1054Z #DS1ZA1");
        assert_eq!(s.host, "rigol-ds1za1.local");
        assert_eq!(s.port, Some(5555));
        assert_eq!(s.addresses, [IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50))]);
        assert_eq!(s.txt["Model"], "DS1054Z");
        assert_eq!(s.txt.len(), 3, "entries without '=' are dropped");
    }

    #[test]
    fn a_bare_pointer_falls_back_to_the_sender_address() {
        let packet = response(&[Record::Ptr("_hislip._tcp.local", "Scope._hislip._tcp.local")]);
        let services = parse_response(&packet, SENDER);
        assert_eq!(services[0].addresses, [SENDER]);
        assert_eq!(services[0].port, None);
        // Services nobody asked about are ignored.
        let other = response(&[Record::Ptr("_ipp._tcp.local", "Printer._ipp._tcp.local")]);
        assert!(parse_response(&other, SENDER).is_empty());
    }

    #[test]
    fn compressed_names_are_followed() {
        // One PTR record whose target ends in a pointer back to the record's own name at offset 12.
        let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        encode_name("_vxi-11._tcp.local", &mut packet);
        packet.extend_from_slice(&[0, 12, 0, 1, 0, 0, 0, 120]);
        let target = b"\x03DMM\xC0\x0C";
        packet.extend_from_slice(&(target.len() as u16).to_be_bytes());
        packet.extend_from_slice(target);
        let services = parse_response(&packet, SENDER);
        assert_eq!(services.len(), 1);
        assert_eq!(services[0].instance, "DMM");
        assert_eq!(services[0].service_type, "_vxi-11._tcp.local");
    }

    #[test]
    fn hostile_packets_are_ignored_not_trusted() {
        let good = response(&[
            Record::Ptr("_lxi._tcp.local", "X._lxi._tcp.local"),
            Record::Srv("X._lxi._tcp.local", 80, "x.local"),
            Record::A("x.local", [10, 0, 0, 1]),
        ]);
        // Every truncation must be handled without panicking.
        for cut in 0..good.len() {
            let _ = parse_response(&good[..cut], SENDER);
        }
        // A query (not a response) says nothing.
        assert!(parse_response(&encode_query(0, SERVICE_TYPES), SENDER).is_empty());
        // A compression pointer to itself must not loop forever.
        let mut looping = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        looping.extend_from_slice(&[0xC0, 12, 0, 12, 0, 1, 0, 0, 0, 0, 0, 0]);
        assert!(parse_response(&looping, SENDER).is_empty());
        // Compression pointers may only point backwards. This record's name points forward
        // into its own data, which would otherwise read as a service announcing itself.
        let mut forward = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 0];
        forward.extend_from_slice(&[0xC0, 24, 0, 12, 0, 1, 0, 0, 0, 120]);
        let mut target = Vec::new();
        encode_name("_lxi._tcp.local", &mut target);
        forward.extend_from_slice(&(target.len() as u16).to_be_bytes());
        assert_eq!(forward.len(), 24);
        forward.extend_from_slice(&target);
        assert!(parse_response(&forward, SENDER).is_empty());
        // A record claiming more data than the packet holds.
        let mut lying = good.clone();
        let last = lying.len() - 5;
        lying[last] = 0xFF;
        let _ = parse_response(&lying, SENDER);
        assert!(parse_response(&[0xFF; 64], SENDER).is_empty());
    }
}

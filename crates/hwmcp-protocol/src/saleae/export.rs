//! The files Logic 2 exports: raw channel data (binary format versions 0 and
//! 1, as Saleae documents them) and decoded protocol tables (CSV).

use std::io::{BufRead, Read};

use hwmcp_core::{Error, Result};

/// The most transitions or samples of one channel that are read.
pub const MAX_TRANSITIONS: u64 = 10_000_000;
pub const MAX_SAMPLES: u64 = 20_000_000;
/// The largest table of decoded frames that is read.
pub const MAX_TABLE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_COLUMNS: usize = 64;
const MAX_FIELD_BYTES: usize = 64 * 1024;

/// An uninterrupted recording of a digital channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    pub starts_high: bool,
    pub begin: f64,
    pub end: f64,
    /// When the level changed, in seconds, oldest first.
    pub edges: Vec<f64>,
}

/// An uninterrupted recording of an analog channel.
#[derive(Debug, Clone, PartialEq)]
pub struct Wave {
    pub begin: f64,
    /// Seconds between samples.
    pub step: f64,
    pub volts: Vec<f32>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Digital(Vec<Chunk>),
    Analog(Vec<Wave>),
}

struct Reader<R>(R);

impl<R: Read> Reader<R> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        let mut bytes = [0; N];
        self.0.read_exact(&mut bytes).map_err(short)?;
        Ok(bytes)
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take()?))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take()?))
    }
    fn f64(&mut self) -> Result<f64> {
        let value = f64::from_le_bytes(self.take()?);
        value
            .is_finite()
            .then_some(value)
            .ok_or_else(|| bad("a number is not finite"))
    }
    /// `count` items of `N` bytes. Memory grows with what is really there, not with what the
    /// header claims.
    fn list<const N: usize, T>(&mut self, count: u64, item: impl Fn([u8; N]) -> T) -> Result<Vec<T>> {
        let mut items = Vec::new();
        for _ in 0..count {
            items.push(item(self.take()?));
        }
        Ok(items)
    }
}

fn short(e: std::io::Error) -> Error {
    bad(&format!("it ends early ({e})"))
}

fn bad(why: &str) -> Error {
    Error::Protocol(format!("cannot read the file Logic 2 exported: {why}"))
}

/// Count `more` items against `limit` for the whole file.
fn within(total: &mut u64, more: u64, limit: u64, what: &str) -> Result<()> {
    *total = total.saturating_add(more);
    if *total > limit {
        return Err(Error::Unsupported(format!(
            "the channel has more than {limit} {what} in this capture; capture for a shorter time or \
             at a lower sample rate"
        )));
    }
    Ok(())
}

/// Read one exported channel.
pub fn read_binary(file: impl Read) -> Result<Data> {
    let mut r = Reader(file);
    if &r.take::<8>()? != b"<SALEAE>" {
        return Err(bad("it does not start with <SALEAE>"));
    }
    let (version, kind) = (r.u32()?, r.u32()?);
    if version > 1 {
        return Err(bad(&format!(
            "format version {version} is newer than this adapter knows"
        )));
    }
    let mut total = 0;
    let parts = if version == 0 { 1 } else { r.u64()? };
    match kind {
        0 => {
            let mut chunks = Vec::new();
            for _ in 0..parts {
                let starts_high = r.u32()? != 0;
                if version == 1 {
                    let _sample_rate = r.f64()?;
                }
                let (begin, end, count) = (r.f64()?, r.f64()?, r.u64()?);
                // A chunk without transitions still takes memory.
                within(
                    &mut total,
                    count.saturating_add(1),
                    MAX_TRANSITIONS,
                    "transitions",
                )?;
                let edges = r.list(count, f64::from_le_bytes)?;
                if edges.iter().any(|t| !t.is_finite()) || edges.windows(2).any(|t| t[0] > t[1]) {
                    return Err(bad("its transitions are not in order"));
                }
                chunks.push(Chunk {
                    starts_high,
                    begin,
                    end,
                    edges,
                });
            }
            Ok(Data::Digital(chunks))
        }
        1 => {
            let mut waves = Vec::new();
            for _ in 0..parts {
                let begin = r.f64()?;
                let rate = if version == 0 {
                    r.u64()? as f64
                } else {
                    let _trigger_time = r.f64()?;
                    r.f64()?
                };
                let (downsample, count) = (r.u64()?, r.u64()?);
                if rate <= 0.0 || downsample == 0 {
                    return Err(bad("its sample rate is not positive"));
                }
                within(&mut total, count.saturating_add(1), MAX_SAMPLES, "samples")?;
                let volts = r.list(count, f32::from_le_bytes)?;
                waves.push(Wave {
                    begin,
                    step: downsample as f64 / rate,
                    volts,
                });
            }
            Ok(Data::Analog(waves))
        }
        other => Err(bad(&format!("data type {other} is unknown"))),
    }
}

/// Rows of a table: the columns, the rows asked for, and how many there are in all.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub total: u64,
}

/// Read a CSV table, keeping `count` rows from row `from`.
pub fn read_table(mut file: impl BufRead, from: u64, count: usize) -> Result<Table> {
    let mut table = Table::default();
    let mut header = true;
    while let Some(row) = csv_row(&mut file)? {
        if header {
            table.columns = row;
            header = false;
            continue;
        }
        if table.total >= from && table.rows.len() < count {
            table.rows.push(row);
        }
        table.total += 1;
    }
    if header {
        return Err(bad("the table is empty"));
    }
    Ok(table)
}

/// One row; fields may be quoted, with `""` for a quote and line breaks inside.
fn csv_row(file: &mut impl BufRead) -> Result<Option<Vec<String>>> {
    let (mut row, mut field) = (Vec::new(), Vec::new());
    let (mut quoted, mut after_quote, mut any) = (false, false, false);
    let text = |field: &mut Vec<u8>| String::from_utf8_lossy(&std::mem::take(field)).into_owned();
    loop {
        let available = file.fill_buf().map_err(short)?;
        if available.is_empty() {
            if quoted && !after_quote {
                return Err(bad("a quoted field does not end"));
            }
            if !any {
                return Ok(None);
            }
            row.push(text(&mut field));
            return Ok(Some(row));
        }
        let b = available[0];
        file.consume(1);
        any = true;
        if after_quote {
            after_quote = false;
            if b == b'"' {
                field.push(b);
                continue;
            }
            quoted = false;
        }
        match b {
            b'"' if quoted => after_quote = true,
            _ if quoted => field.push(b),
            b'"' if field.is_empty() => quoted = true,
            b',' => row.push(text(&mut field)),
            b'\r' => {}
            b'\n' => {
                row.push(text(&mut field));
                return Ok(Some(row));
            }
            _ => field.push(b),
        }
        if row.len() > MAX_COLUMNS || field.len() > MAX_FIELD_BYTES {
            return Err(bad("a row of the table is too long"));
        }
    }
}

/// What a digital channel did, from its transitions.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Edges {
    pub rising: u64,
    pub falling: u64,
    /// From whole periods only: none without two rising edges in one chunk.
    pub frequency: Option<f64>,
    pub duty: Option<f64>,
    pub shortest_high: Option<f64>,
    pub shortest_low: Option<f64>,
    /// Seconds recorded, gaps left out.
    pub recorded: f64,
}

pub fn edges(chunks: &[Chunk]) -> Edges {
    let mut out = Edges::default();
    let (mut periods, mut time, mut high_time) = (0u64, 0.0, 0.0);
    let shortest = |slot: &mut Option<f64>, width: f64| {
        *slot = Some(slot.map_or(width, |s| s.min(width)));
    };
    for chunk in chunks {
        out.recorded += (chunk.end - chunk.begin).max(0.0);
        let mut high = chunk.starts_high;
        let mut last_edge = None;
        let mut last_rise: Option<f64> = None;
        let mut last_fall = 0.0;
        for &t in &chunk.edges {
            // Only pulses with both edges recorded have a known width.
            if let Some(last) = last_edge {
                let slot = if high {
                    &mut out.shortest_high
                } else {
                    &mut out.shortest_low
                };
                shortest(slot, t - last);
            }
            last_edge = Some(t);
            high = !high;
            if high {
                out.rising += 1;
                if let Some(rise) = last_rise {
                    periods += 1;
                    time += t - rise;
                    high_time += last_fall - rise;
                }
                last_rise = Some(t);
            } else {
                out.falling += 1;
                last_fall = t;
            }
        }
    }
    if periods > 0 && time > 0.0 {
        out.frequency = Some(periods as f64 / time);
        out.duty = Some(100.0 * high_time / time);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(version: u32, kind: u32) -> Vec<u8> {
        [&b"<SALEAE>"[..], &version.to_le_bytes(), &kind.to_le_bytes()].concat()
    }
    fn doubles(values: &[f64]) -> Vec<u8> {
        values.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn reads_both_versions_of_digital_data() {
        let mut v0 = header(0, 0);
        v0.extend(1u32.to_le_bytes());
        v0.extend(doubles(&[0.0, 1.0]));
        v0.extend(2u64.to_le_bytes());
        v0.extend(doubles(&[0.25, 0.5]));
        let chunk = Chunk {
            starts_high: true,
            begin: 0.0,
            end: 1.0,
            edges: vec![0.25, 0.5],
        };
        assert_eq!(read_binary(&v0[..]).unwrap(), Data::Digital(vec![chunk.clone()]));

        let mut v1 = header(1, 0);
        v1.extend(2u64.to_le_bytes());
        for _ in 0..2 {
            v1.extend(1u32.to_le_bytes());
            v1.extend(doubles(&[1e6, 0.0, 1.0]));
            v1.extend(2u64.to_le_bytes());
            v1.extend(doubles(&[0.25, 0.5]));
        }
        assert_eq!(
            read_binary(&v1[..]).unwrap(),
            Data::Digital(vec![chunk.clone(), chunk])
        );

        // Cut anywhere, it is an error, never a shorter recording.
        for data in [&v0, &v1] {
            for end in 0..data.len() {
                assert!(read_binary(&data[..end]).is_err(), "{end}");
            }
        }
    }

    #[test]
    fn reads_both_versions_of_analog_data() {
        let samples: Vec<u8> = [0.5f32, 3.25].iter().flat_map(|v| v.to_le_bytes()).collect();
        let wave = Wave {
            begin: 0.5,
            step: 0.02,
            volts: vec![0.5, 3.25],
        };
        let mut v0 = header(0, 1);
        v0.extend(doubles(&[0.5]));
        for n in [100u64, 2, 2] {
            v0.extend(n.to_le_bytes());
        }
        v0.extend(&samples);
        assert_eq!(read_binary(&v0[..]).unwrap(), Data::Analog(vec![wave.clone()]));

        let mut v1 = header(1, 1);
        v1.extend(1u64.to_le_bytes());
        v1.extend(doubles(&[0.5, 0.6, 100.0]));
        v1.extend([2u64, 2].iter().flat_map(|n| n.to_le_bytes()));
        v1.extend(&samples);
        assert_eq!(read_binary(&v1[..]).unwrap(), Data::Analog(vec![wave]));
    }

    #[test]
    fn refuses_what_it_cannot_trust() {
        let refused = |data: Vec<u8>| read_binary(&data[..]).unwrap_err().to_string();
        assert!(refused(b"<SALEAX>".to_vec()).contains("<SALEAE>"));
        assert!(refused(header(2, 0)).contains("version 2"));
        assert!(refused(header(0, 7)).contains("type 7"));
        // A claimed length is not believed, and does not reserve memory.
        let claims = |count: u64| {
            let mut data = header(0, 0);
            data.extend(0u32.to_le_bytes());
            data.extend(doubles(&[0.0, 1.0]));
            data.extend(count.to_le_bytes());
            data
        };
        assert!(refused(claims(u64::MAX)).contains("shorter time"));
        assert!(refused(claims(MAX_TRANSITIONS - 1)).contains("ends early"));
        let mut backwards = claims(2);
        backwards.extend(doubles(&[0.5, 0.25]));
        assert!(refused(backwards).contains("in order"));
        let mut no_rate = header(0, 1);
        no_rate.extend(doubles(&[0.0]));
        no_rate.extend([0u64, 1, 0].iter().flat_map(|n| n.to_le_bytes()));
        assert!(refused(no_rate).contains("rate"));
    }

    #[test]
    fn tables_are_read_with_quotes_and_paged() {
        let csv = "name,\"start \"\"t\"\"\",data\r\nI2C,0.1,\"a,\nb\"\nI2C,0.2,\nI2C,0.3,0x05";
        let table = read_table(csv.as_bytes(), 0, 10).unwrap();
        assert_eq!(table.columns, ["name", "start \"t\"", "data"]);
        assert_eq!(table.rows[0], ["I2C", "0.1", "a,\nb"]);
        assert_eq!(table.rows[1], ["I2C", "0.2", ""]);
        assert_eq!(table.rows[2], ["I2C", "0.3", "0x05"]);
        let page = read_table(csv.as_bytes(), 1, 1).unwrap();
        assert_eq!(
            (page.rows.len(), page.total, page.rows[0][1].as_str()),
            (1, 3, "0.2")
        );
        assert!(read_table(&b""[..], 0, 1).is_err());
        assert!(read_table(&b"a\n\"open"[..], 0, 1).is_err());
        assert!(read_table(&vec![b','; 1000][..], 0, 1).is_err());
    }

    #[test]
    fn edges_count_whole_periods_and_never_across_a_gap() {
        // 1 ms period, 25 % high, starting low.
        let chunk = |begin: f64| Chunk {
            starts_high: false,
            begin,
            end: begin + 0.0031,
            edges: (0..3)
                .flat_map(|n| [begin + n as f64 * 1e-3, begin + n as f64 * 1e-3 + 0.25e-3])
                .collect(),
        };
        let e = edges(&[chunk(0.0), chunk(5.0)]);
        assert_eq!((e.rising, e.falling), (6, 6));
        assert!((e.frequency.unwrap() - 1000.0).abs() < 1e-6, "{e:?}");
        assert!((e.duty.unwrap() - 25.0).abs() < 1e-6);
        assert!((e.shortest_high.unwrap() - 0.25e-3).abs() < 1e-9);
        assert!((e.shortest_low.unwrap() - 0.75e-3).abs() < 1e-9);
        assert!((e.recorded - 0.0062).abs() < 1e-9);
        let still = Chunk {
            starts_high: true,
            begin: 0.0,
            end: 1.0,
            edges: vec![],
        };
        assert_eq!(
            edges(&[still]),
            Edges {
                recorded: 1.0,
                ..Edges::default()
            }
        );
    }
}

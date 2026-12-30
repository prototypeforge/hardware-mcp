//! What the façade needs from the meter's radio link, whether it is real or simulated.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use hwmcp_core::{Error, Result};

/// Length of a measurement frame.
pub const FRAME: usize = 15;

/// The keys that can be pressed over Bluetooth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Select = 1,
    Range = 2,
    Hold = 3,
}

/// How long a key is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Press {
    Short = 1,
    Long = 0,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
    pub frame: [u8; FRAME],
    /// How long the meter has been measuring the same thing in the same range. Right
    /// after a change it sends wrong values.
    pub steady: Duration,
}

/// Whether two frames measure the same thing in the same range and state.
pub fn alike(a: &[u8; FRAME], b: &[u8; FRAME]) -> bool {
    a[..3] == b[..3] && a[12..] == b[12..]
}

/// One meter, used from one thread. Calls block.
pub trait Link {
    /// The name it advertises.
    fn name(&mut self) -> String;
    /// Its Bluetooth address.
    fn address(&mut self) -> String;
    /// The 16 bytes that say what it is.
    fn identity(&mut self) -> Result<Vec<u8>>;
    /// The next frame to arrive from now on; `None` when none came in time.
    fn frame(&mut self, patience: Duration) -> Result<Option<Arrival>>;
    fn press(&mut self, key: Key, how: Press) -> Result<()>;
}

/// How long to listen for a meter. It advertises several times a second.
pub const SCAN: Duration = Duration::from_secs(8);
/// After the first one is heard: long enough to hear a second one.
pub const LINGER: Duration = Duration::from_millis(1500);
/// It refuses connections for a moment after the previous one ended.
pub const ATTEMPTS: u32 = 3;

/// A meter that can be heard, and where the system keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Heard<P> {
    pub address: String,
    pub name: String,
    pub place: P,
}

/// The one with the address `wanted`, or the only one.
pub fn pick<P>(mut found: Vec<Heard<P>>, wanted: Option<&str>) -> Result<Heard<P>> {
    if let Some(wanted) = wanted {
        found.retain(|meter| meter.address == wanted);
    }
    if found.len() > 1 {
        let list: Vec<String> = found
            .iter()
            .map(|meter| format!("{} ({})", meter.address, meter.name))
            .collect();
        return Err(Error::Transport(format!(
            "{} meters can be heard; pick one by its address: {}",
            found.len(),
            list.join(", ")
        )));
    }
    found.pop().ok_or_else(|| {
        Error::Transport(
            "no HANMATEK CO601 can be heard; switch its Bluetooth on by holding the MENU/BLE key, \
             and close the app on the phone, since it takes one connection at a time"
                .into(),
        )
    })
}

#[derive(Default)]
struct Arrivals {
    count: u64,
    latest: Option<[u8; FRAME]>,
    /// When it last began to measure something else, if that was seen.
    changed: Option<Instant>,
}

/// Where the system leaves the frames, and the meter's thread takes the newest.
#[derive(Clone, Default)]
pub struct Mailbox(Arc<(Mutex<Arrivals>, Condvar)>);

impl Mailbox {
    /// Take what one notification brought.
    pub fn receive(&self, data: &[u8]) {
        // One frame each; if there are more, the last whole one is the newest.
        if let Some(&frame) = data.as_chunks::<FRAME>().0.last() {
            let (arrivals, news) = &*self.0;
            let mut arrivals = arrivals.lock().unwrap();
            arrivals.count += 1;
            if arrivals.latest.is_some_and(|before| !alike(&before, &frame)) {
                arrivals.changed = Some(Instant::now());
            }
            arrivals.latest = Some(frame);
            news.notify_all();
        }
    }

    /// The next frame to arrive from now on.
    pub fn next(&self, patience: Duration) -> Option<Arrival> {
        let deadline = Instant::now() + patience;
        let (arrivals, news) = &*self.0;
        let mut arrivals = arrivals.lock().unwrap();
        let seen = arrivals.count;
        while arrivals.count == seen {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            arrivals = news.wait_timeout(arrivals, left).unwrap().0;
        }
        let steady = arrivals.changed.map_or(Duration::MAX, |at| at.elapsed());
        arrivals.latest.map(|frame| Arrival { frame, steady })
    }
}

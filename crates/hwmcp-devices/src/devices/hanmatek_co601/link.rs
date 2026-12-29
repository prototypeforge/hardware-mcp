//! What the façade needs from the meter's radio link, whether it is real or simulated.

use std::time::Duration;

use hwmcp_core::Result;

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

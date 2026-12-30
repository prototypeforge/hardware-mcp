//! What the façade needs from a capture stick, whether it is real or simulated.

use std::time::Duration;

use hwmcp_core::Result;

/// A standard video control, the kind every program on the computer can set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Brightness,
    Contrast,
    Hue,
    Saturation,
}

impl Control {
    pub const ALL: [(Control, &'static str); 4] = [
        (Control::Brightness, "BRIGHTNESS"),
        (Control::Contrast, "CONTRAST"),
        (Control::Hue, "HUE"),
        (Control::Saturation, "SATURATION"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(c, _)| *c == self)
            .map_or("", |(_, name)| name)
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(c, _)| *c)
    }
}

/// Where a control stands and what it takes, as the stick reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub value: i32,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// One way the stick can send its video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Format {
    /// The four letters of the encoding: `MJPG` is the one pictures are taken from.
    pub encoding: String,
    pub size: Size,
    pub rate: u32,
}

/// The encoding of pictures.
pub const JPEG: &str = "MJPG";

/// One stick, used from one thread. Calls block.
pub trait Hardware {
    /// The name it gives itself.
    fn name(&mut self) -> String;
    /// The USB device release number.
    fn firmware(&mut self) -> String;
    /// Its USB serial number, or nothing.
    fn serial(&mut self) -> String;
    /// Every way it can send its video.
    fn formats(&mut self) -> Result<Vec<Format>>;

    /// `None` when the stick does not have the control.
    fn get(&mut self, control: Control) -> Result<Option<Setting>>;
    fn set(&mut self, control: Control, value: i32) -> Result<()>;

    /// Start the video as JPEG. Other programs cannot use it meanwhile.
    fn start(&mut self, size: Size) -> Result<()>;
    /// Stop the video. Does nothing when it is not running.
    fn stop(&mut self);
    /// The size of the running video.
    fn running(&self) -> Option<Size>;
    /// The next JPEG to arrive from now on; `None` when none came in time.
    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>>;
}

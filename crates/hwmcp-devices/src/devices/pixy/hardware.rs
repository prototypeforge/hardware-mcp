//! What the façade needs from a camera, whether it is real or simulated.

use std::time::Duration;

use hwmcp_core::Result;

/// Length of every report either way.
pub const REPORT: usize = 32;
/// The id every report starts with.
pub const REPORT_ID: u8 = 0x09;

/// A standard camera control, the kind every program on the computer can set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Pan,
    Tilt,
    Zoom,
    Focus,
    Exposure,
    Brightness,
    Contrast,
    Hue,
    Saturation,
    Sharpness,
    Gamma,
    WhiteBalance,
    BacklightCompensation,
    Gain,
}

impl Control {
    pub const ALL: [(Control, &'static str); 14] = [
        (Control::Pan, "PAN"),
        (Control::Tilt, "TILT"),
        (Control::Zoom, "ZOOM"),
        (Control::Focus, "FOCUS"),
        (Control::Exposure, "EXPOSURE"),
        (Control::Brightness, "BRIGHTNESS"),
        (Control::Contrast, "CONTRAST"),
        (Control::Hue, "HUE"),
        (Control::Saturation, "SATURATION"),
        (Control::Sharpness, "SHARPNESS"),
        (Control::Gamma, "GAMMA"),
        (Control::WhiteBalance, "WHITEBALANCE"),
        (Control::BacklightCompensation, "BACKLIGHT"),
        (Control::Gain, "GAIN"),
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

/// Where a control stands and what it takes, as the camera reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    pub value: i32,
    /// The camera chooses the value itself.
    pub auto: bool,
    pub min: i32,
    pub max: i32,
    pub step: i32,
    pub default: i32,
    /// The camera can choose the value itself.
    pub can_auto: bool,
}

/// A picture size the camera sends as JPEG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

/// One camera, used from one thread. Calls block.
pub trait Hardware {
    /// The firmware version, as the USB device release number.
    fn firmware(&mut self) -> String;
    /// Its USB serial number, or nothing.
    fn serial(&mut self) -> String;

    /// The picture sizes it sends as JPEG, without repeats.
    fn sizes(&mut self) -> Result<Vec<Size>>;

    /// `None` when the camera does not have the control.
    fn get(&mut self, control: Control) -> Result<Option<Setting>>;
    fn set(&mut self, control: Control, value: i32, auto: bool) -> Result<()>;

    /// Start the video. Its light goes on, and other programs cannot use the camera.
    fn start(&mut self, size: Size) -> Result<()>;
    /// Stop the video. Does nothing when it is not running.
    fn stop(&mut self);
    /// The size of the running video.
    fn running(&self) -> Option<Size>;
    /// The next JPEG to arrive from now on; `None` when none came in time.
    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>>;

    /// Send a report, id first. Shorter ones are filled up with zeros.
    fn send(&mut self, report: &[u8]) -> Result<()>;
    /// The next report the camera sent, id first; `None` when none came in time.
    fn receive(&mut self, patience: Duration) -> Result<Option<Vec<u8>>>;
}

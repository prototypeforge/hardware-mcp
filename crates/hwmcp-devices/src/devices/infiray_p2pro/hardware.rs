//! What the façade needs from a camera, whether it is real or simulated.

use std::time::Duration;

use hwmcp_core::Result;

/// The sensor.
pub const WIDTH: usize = 256;
pub const HEIGHT: usize = 192;

/// A frame is a picture of the sensor's size, two bytes a pixel, with the temperatures
/// below it, two bytes a pixel as well.
pub const FRAME_BYTES: usize = WIDTH * HEIGHT * 2 * 2;

/// One camera, used from one thread. Calls block.
pub trait Hardware {
    /// The name it gives itself.
    fn name(&mut self) -> String;
    /// The USB device release number.
    fn firmware(&mut self) -> String;
    /// Its USB serial number, or nothing.
    fn serial(&mut self) -> String;

    fn start(&mut self) -> Result<()>;
    fn stop(&mut self);
    fn running(&self) -> bool;
    /// The next frame as the camera sent it, or `None` when none came in time.
    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>>;
}

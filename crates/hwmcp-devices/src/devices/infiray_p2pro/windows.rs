//! The camera on Windows: its video through the shared [`VideoDevice`], on the
//! driver Windows itself installs. Nothing has to be installed.

use std::time::Duration;

use hwmcp_core::{Error, Result};
use hwmcp_transport::video::{self, VideoDevice};

use super::hardware::{Hardware, HEIGHT, WIDTH};
use super::{PRODUCT, VENDOR};

const MODEL: video::Model = video::Model {
    vendor: VENDOR,
    product: PRODUCT,
    name: "InfiRay P2 Pro",
    kind: "thermal camera",
};

/// Whether this is the format that holds the temperatures below the picture.
fn is_thermal(format: &video::Format) -> bool {
    format.encoding == "YUY2" && (format.width, format.height) == (WIDTH as u32, 2 * HEIGHT as u32)
}

pub struct WindowsCamera(VideoDevice);

impl WindowsCamera {
    /// Open the camera with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        VideoDevice::open(MODEL, wanted).map(Self)
    }
}

impl Hardware for WindowsCamera {
    fn name(&mut self) -> String {
        self.0.name()
    }

    fn firmware(&mut self) -> String {
        self.0.release()
    }

    fn serial(&mut self) -> String {
        self.0.serial()
    }

    fn start(&mut self) -> Result<()> {
        match self.0.start(|format| is_thermal(format).then_some(0)) {
            // Other cameras have the same USB ids.
            Err(Error::Unsupported(_)) => Err(Error::Unsupported(
                "this camera does not send temperatures the way an InfiRay P2 Pro does".into(),
            )),
            outcome => outcome,
        }
    }

    fn stop(&mut self) {
        self.0.stop();
    }

    fn running(&self) -> bool {
        self.0.running().is_some()
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        self.0.frame(patience)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// With a camera plugged in: frames in the file that `P2PRO_FRAMES` names.
    #[test]
    #[ignore = "needs a camera"]
    fn frames_of_a_real_camera() {
        let mut camera = WindowsCamera::open(None).unwrap();
        println!("{:?} {:?}", camera.name(), camera.firmware());
        let begun = Instant::now();
        camera.start().unwrap();
        let mut all = Vec::new();
        for at in 0..500 {
            let frame = camera.frame(Duration::from_secs(10)).unwrap().unwrap();
            if at % 100 == 0 {
                println!("{at} {:?} {}", begun.elapsed(), frame.len());
            }
            all.extend(frame);
        }
        if let Ok(path) = std::env::var("P2PRO_FRAMES") {
            std::fs::write(path, all).unwrap();
        }
    }
}

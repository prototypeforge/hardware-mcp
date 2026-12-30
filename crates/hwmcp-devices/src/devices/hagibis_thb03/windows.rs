//! The stick on Windows: video and controls through the shared [`VideoDevice`], on the
//! driver Windows itself installs. Nothing has to be installed.

use std::time::Duration;

use hwmcp_core::Result;
use hwmcp_transport::video::{self, VideoDevice};

use super::hardware::{Control, Format, Hardware, Setting, Size, JPEG};
use super::{PRODUCT, VENDOR};

const MODEL: video::Model = video::Model {
    vendor: VENDOR,
    product: PRODUCT,
    name: "HAGiBiS THB03",
    kind: "capture stick",
};

fn size(format: &video::Format) -> Size {
    Size {
        width: format.width,
        height: format.height,
    }
}

/// The number of a control in `VideoProcAmpProperty`.
fn property(control: Control) -> video::Control {
    video::Control::Picture(match control {
        Control::Brightness => 0,
        Control::Contrast => 1,
        Control::Hue => 2,
        Control::Saturation => 3,
    })
}

pub struct WindowsStick(VideoDevice);

impl WindowsStick {
    /// Open the stick with `wanted` as its USB serial number, or the only one plugged in.
    /// The video stays off.
    pub fn open(wanted: Option<&str>) -> Result<Self> {
        VideoDevice::open(MODEL, wanted).map(Self)
    }
}

impl Hardware for WindowsStick {
    fn name(&mut self) -> String {
        self.0.name()
    }

    fn firmware(&mut self) -> String {
        self.0.release()
    }

    fn serial(&mut self) -> String {
        self.0.serial()
    }

    fn formats(&mut self) -> Result<Vec<Format>> {
        let formats = self.0.formats()?.into_iter();
        Ok(formats
            .map(|f| Format {
                size: size(&f),
                encoding: f.encoding,
                rate: f.rate,
            })
            .collect())
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        let setting = self.0.get(property(control), control.name())?;
        Ok(setting.map(|s| Setting {
            value: s.value,
            min: s.min,
            max: s.max,
            step: s.step,
            default: s.default,
        }))
    }

    fn set(&mut self, control: Control, value: i32) -> Result<()> {
        self.0.set(property(control), control.name(), value, false)
    }

    fn start(&mut self, wanted: Size) -> Result<()> {
        // 30 frames a second are plenty for pictures.
        self.0
            .start(|f| (f.encoding == JPEG && size(f) == wanted).then(|| f.rate.abs_diff(30)))
    }

    fn stop(&mut self) {
        self.0.stop();
    }

    fn running(&self) -> Option<Size> {
        self.0.running().map(size)
    }

    fn frame(&mut self, patience: Duration) -> Result<Option<Vec<u8>>> {
        self.0.frame(patience)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// With a stick plugged in: what it offers. Changes nothing and leaves the video off.
    #[test]
    #[ignore = "needs a capture stick"]
    fn what_a_real_stick_offers() {
        let mut stick = WindowsStick::open(None).unwrap();
        println!("{:?} {:?}", stick.name(), stick.firmware());
        for format in stick.formats().unwrap() {
            println!("{} {} {}", format.encoding, format.size, format.rate);
        }
        for (control, name) in Control::ALL {
            println!("{name} {:?}", stick.get(control).unwrap());
        }
    }
}

//! A simulated capture stick, with the formats and controls of a real one.

use std::time::Duration;

use hwmcp_core::Result;

use super::hardware::{Control, Format, Hardware, Setting, Size};

/// What it sees on its input: a test card.
const CARD: &[u8] = include_bytes!("sim.jpg");

pub struct Simulated {
    running: Option<Size>,
    values: [i32; 4],
}

impl Default for Simulated {
    fn default() -> Self {
        Self {
            running: None,
            values: [ABOUT.default; 4],
        }
    }
}

/// The four are alike.
const ABOUT: Setting = Setting {
    value: 50,
    min: 0,
    max: 100,
    step: 1,
    default: 50,
};

const SIZES: [(u32, u32); 11] = [
    (1920, 1080),
    (2560, 1440),
    (1360, 768),
    (1280, 1024),
    (1280, 960),
    (1280, 720),
    (1024, 768),
    (800, 600),
    (720, 576),
    (720, 480),
    (640, 480),
];

fn at(control: Control) -> usize {
    Control::ALL.iter().position(|(c, _)| *c == control).unwrap_or(0)
}

impl Hardware for Simulated {
    fn name(&mut self) -> String {
        "Hagibis".into()
    }

    fn firmware(&mut self) -> String {
        "31.00".into()
    }

    fn serial(&mut self) -> String {
        "SIM0001".into()
    }

    fn formats(&mut self) -> Result<Vec<Format>> {
        let mut formats = Vec::new();
        for encoding in ["YUY2", "NV12", "MJPG"] {
            for (width, height) in SIZES {
                for rate in [60, 50, 30, 20, 10] {
                    if (width, rate) != (2560, 60) && (width, rate) != (2560, 50) {
                        formats.push(Format {
                            encoding: encoding.into(),
                            size: Size { width, height },
                            rate,
                        });
                    }
                }
            }
        }
        Ok(formats)
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        let value = self.values[at(control)];
        Ok(Some(Setting { value, ..ABOUT }))
    }

    fn set(&mut self, control: Control, value: i32) -> Result<()> {
        assert!((ABOUT.min..=ABOUT.max).contains(&value));
        self.values[at(control)] = value;
        Ok(())
    }

    fn start(&mut self, size: Size) -> Result<()> {
        self.running = Some(size);
        Ok(())
    }

    fn stop(&mut self) {
        self.running = None;
    }

    fn running(&self) -> Option<Size> {
        self.running
    }

    fn frame(&mut self, _patience: Duration) -> Result<Option<Vec<u8>>> {
        Ok(self.running.map(|_| CARD.to_vec()))
    }
}

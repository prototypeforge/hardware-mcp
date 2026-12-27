//! A simulated camera that looks at a circuit board with one hot part.

use std::time::Duration;

use hwmcp_core::Result;

use super::hardware::{Hardware, FRAME_BYTES, HEIGHT, WIDTH};

/// The hot part and its temperature.
pub const HOT: (usize, usize, f64) = (180, 60, 71.5);
const ROOM: f64 = 23.0;

#[derive(Default)]
pub struct Simulated {
    running: bool,
}

/// In °C: a cool background, a warmer board, and a part from which the heat spreads.
fn temperature(x: usize, y: usize) -> f64 {
    let board = (40..216).contains(&x) && (24..168).contains(&y);
    let away = (x as f64 - HOT.0 as f64).hypot(y as f64 - HOT.1 as f64);
    // One pixel in the background is the coldest.
    let least = if (x, y) == (10, 180) { -1.0 } else { 0.0 };
    match board {
        true => 30.0 + (HOT.2 - 30.0) * (-(away / 18.0).powi(2)).exp(),
        false => ROOM + least,
    }
}

impl Hardware for Simulated {
    fn name(&mut self) -> String {
        "USB Camera".into()
    }

    fn firmware(&mut self) -> String {
        "11.01".into()
    }

    fn serial(&mut self) -> String {
        "SIM0001".into()
    }

    fn start(&mut self) -> Result<()> {
        self.running = true;
        Ok(())
    }

    fn stop(&mut self) {
        self.running = false;
    }

    fn running(&self) -> bool {
        self.running
    }

    fn frame(&mut self, _patience: Duration) -> Result<Option<Vec<u8>>> {
        if !self.running {
            return Ok(None);
        }
        // Nobody uses the camera's own grey picture, so it stays plain.
        let mut frame = vec![0x80; FRAME_BYTES / 2];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let raw = ((temperature(x, y) + 273.15) * 64.0).round() as u16;
                frame.extend(raw.to_le_bytes());
            }
        }
        Ok(Some(frame))
    }
}

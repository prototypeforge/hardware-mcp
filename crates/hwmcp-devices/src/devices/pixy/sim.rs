//! A simulated EMEET PIXY. It takes the same reports as the camera and has its
//! habits: the first report after opening is lost, tracking is ignored while
//! nobody watches the video or in privacy mode, a changed mode shows only at the
//! second look, and reports nobody asked for arrive in between.
//!
//! Its first preset is in use. Its picture is a test card that says it is simulated.
use std::collections::VecDeque;
use std::time::Duration;

use hwmcp_core::{Error, Result};

use super::hardware::{Control, Hardware, Setting, Size, REPORT, REPORT_ID};

const CARD: &[u8] = include_bytes!("sim.jpg");
/// Where the camera folds away in privacy mode.
const FOLDED: f32 = -90.0;

struct Knob {
    control: Control,
    setting: Setting,
}

pub struct Simulated {
    /// Reports waiting to be read.
    out: VecDeque<Vec<u8>>,
    lost_first: bool,
    running: Option<Size>,
    knobs: Vec<Knob>,
    mode: u8,
    /// What the next question about the mode still answers.
    old_mode: Option<u8>,
    privacy_after: [u8; 4],
    orientation: [(u8, u8); 3],
    gestures: u8,
    audio: u8,
    staged: [u8; 5],
    subject: [u8; 5],
    framing: [u8; 21],
    speeds: [[u8; 4]; 2],
    presets: [Option<(f32, f32)>; 3],
}

fn knob(control: Control, min: i32, max: i32, default: i32, can_auto: bool) -> Knob {
    Knob {
        control,
        setting: Setting {
            value: default,
            auto: can_auto,
            min,
            max,
            step: 1,
            default,
            can_auto,
        },
    }
}

impl Default for Simulated {
    fn default() -> Self {
        // As one camera with firmware 20.04 reports them.
        let mut knobs = vec![
            knob(Control::Pan, -150, 150, 0, false),
            knob(Control::Tilt, -90, 90, 0, false),
            knob(Control::Zoom, 100, 150, 100, false),
            knob(Control::Focus, 0, 1023, 192, true),
            knob(Control::Exposure, -13, -1, -5, true),
            knob(Control::WhiteBalance, 2300, 7500, 5000, true),
            knob(Control::BacklightCompensation, 1, 2, 1, false),
            knob(Control::Gain, 0, 100, 0, false),
        ];
        for control in [
            Control::Brightness,
            Control::Contrast,
            Control::Hue,
            Control::Saturation,
            Control::Sharpness,
            Control::Gamma,
        ] {
            knobs.push(knob(control, 0, 255, 128, false));
        }
        Self {
            out: VecDeque::new(),
            lost_first: false,
            running: None,
            knobs,
            mode: 0,
            old_mode: None,
            privacy_after: [0; 4],
            orientation: [(1, 0), (2, 0), (4, 0)],
            gestures: 1,
            audio: 2,
            staged: [0; 5],
            subject: [0; 5],
            framing: [0; 21],
            speeds: [60f32.to_le_bytes(); 2],
            presets: [Some((30.0, -10.0)), None, None],
        }
    }
}

impl Simulated {
    fn place(&self, axis: u8) -> f32 {
        if axis == 2 && self.mode == 2 {
            return FOLDED;
        }
        let control = if axis == 1 { Control::Pan } else { Control::Tilt };
        let knob = self.knobs.iter().find(|k| k.control == control);
        knob.map_or(0.0, |k| k.setting.value as f32)
    }

    fn reply(&mut self, head: [u8; 3], data: &[u8]) {
        let mut report = vec![REPORT_ID, head[0], head[1], head[2]];
        report.extend([0, data.len() as u8, 0, data.len() as u8]);
        report.extend_from_slice(data);
        report.resize(REPORT, 0);
        self.out.push_back(report);
    }

    fn set_mode(&mut self, wanted: u8) {
        let ignored = match wanted {
            0 => false,
            1 => self.running.is_none() || self.mode == 2,
            2 => false,
            _ => true,
        };
        if !ignored && wanted != self.mode {
            self.old_mode = Some(self.shown_mode());
            self.mode = wanted;
        }
    }

    fn shown_mode(&self) -> u8 {
        if self.mode != 2 && self.running.is_none() {
            3
        } else {
            self.mode
        }
    }

    fn handle(&mut self, head: [u8; 3], data: &[u8]) {
        let axis = |data: &[u8]| data.first().copied().filter(|a| (1..=2).contains(a));
        let slot = |data: &[u8]| data.first().copied().filter(|s| (1..=3).contains(s));
        match head {
            [1, 1, 0] if data.len() == 1 => self.set_mode(data[0]),
            [1, 1, 1] => {
                let mode = self.old_mode.take().unwrap_or(self.shown_mode());
                self.reply(head, &[mode]);
            }
            [2, 1, 0] if data.len() == 4 => self.privacy_after.copy_from_slice(data),
            [2, 1, 1] => self.reply(head, &self.privacy_after.clone()),
            [3, 1, 1] => {
                if let Some(axis) = axis(data) {
                    let target = self.place(axis);
                    let actual = target + 0.1;
                    let answer = [&[axis][..], &target.to_le_bytes(), &actual.to_le_bytes()].concat();
                    self.reply([0x63, 1, 1], &answer);
                }
            }
            [3, 1, 2] if data.len() == 5 => {
                if let Some(axis) = axis(data) {
                    self.speeds[usize::from(axis) - 1].copy_from_slice(&data[1..]);
                }
            }
            [3, 1, 3] => {
                if let Some(axis) = axis(data) {
                    let speed = self.speeds[usize::from(axis) - 1];
                    let answer = [&[axis][..], &speed, &[0; 4]].concat();
                    self.reply([0x63, 1, 3], &answer);
                }
            }
            [3, 1, 0x15] if data.len() == 2 => {
                if let Some(slot) = slot(data) {
                    let place = (self.place(1), self.place(2));
                    self.presets[usize::from(slot) - 1] = (data[1] == 1).then_some(place);
                }
            }
            [3, 1, 0x16] => {
                if let Some(slot) = slot(data) {
                    let kept = self.presets[usize::from(slot) - 1];
                    let (pan, tilt) = kept.unwrap_or_default();
                    let head_of = [slot, u8::from(kept.is_some())];
                    let answer = [&head_of[..], &pan.to_le_bytes(), &tilt.to_le_bytes(), &[0; 4]].concat();
                    self.reply(head, &answer);
                }
            }
            [4, 0, 1] if data.len() == 5 => self.staged.copy_from_slice(data),
            [4, 0, 2] => self.reply(head, &self.subject.clone()),
            [4, 0, 3] if data == self.staged => self.subject = self.staged,
            [4, 0, 8] if data.len() == 2 => {
                for (which, on) in &mut self.orientation {
                    if *which == data[0] {
                        *on = data[1];
                    }
                }
            }
            [4, 0, 7] if data.len() == 1 => {
                if let Some((which, on)) = self.orientation.iter().copied().find(|(w, _)| *w == data[0]) {
                    self.reply(head, &[which, on]);
                }
            }
            [4, 1, 0] if data.len() == 21 && data[0] < 3 => self.framing.copy_from_slice(data),
            [4, 1, 1] => self.reply(head, &self.framing.clone()),
            [4, 2, 0] if data.len() == 2 && data[0] == 2 => self.gestures = data[1],
            [4, 2, 1] if data == [2] => self.reply(head, &[2, self.gestures]),
            [5, 0, 3] if data.len() == 1 => self.audio = data[0],
            [5, 0, 4] => self.reply(head, &[self.audio]),
            // Reports that reset or update the camera must never be sent, not even to try.
            other => panic!("the simulated PIXY was sent {other:02X?} {data:02X?}"),
        }
    }
}

impl Hardware for Simulated {
    fn firmware(&mut self) -> String {
        "20.04".into()
    }

    fn serial(&mut self) -> String {
        "SIM0001".into()
    }

    fn sizes(&mut self) -> Result<Vec<Size>> {
        let sizes = [
            (640, 360),
            (640, 480),
            (800, 600),
            (960, 720),
            (1024, 576),
            (1280, 720),
            (1280, 960),
            (1920, 1080),
            (2560, 1440),
            (3840, 2160),
        ];
        Ok(sizes.map(|(width, height)| Size { width, height }).to_vec())
    }

    fn get(&mut self, control: Control) -> Result<Option<Setting>> {
        let knob = self.knobs.iter().find(|k| k.control == control);
        Ok(knob.map(|k| k.setting))
    }

    fn set(&mut self, control: Control, value: i32, auto: bool) -> Result<()> {
        assert!(
            self.mode != 2 || !matches!(control, Control::Pan | Control::Tilt | Control::Zoom),
            "moved in privacy mode"
        );
        let knob = self
            .knobs
            .iter_mut()
            .find(|k| k.control == control)
            .ok_or_else(|| Error::Transport("no such control".into()))?;
        let range = knob.setting.min..=knob.setting.max;
        assert!(range.contains(&value) && (!auto || knob.setting.can_auto));
        knob.setting.value = value;
        knob.setting.auto = auto;
        Ok(())
    }

    fn start(&mut self, size: Size) -> Result<()> {
        assert!(self.mode != 2, "the video was started in privacy mode");
        self.running = Some(size);
        Ok(())
    }

    fn stop(&mut self) {
        self.running = None;
        // It always wakes up standing still.
        if self.mode == 1 {
            self.mode = 0;
        }
    }

    fn running(&self) -> Option<Size> {
        self.running
    }

    fn frame(&mut self, _patience: Duration) -> Result<Option<Vec<u8>>> {
        Ok(self.running.map(|_| CARD.to_vec()))
    }

    fn send(&mut self, report: &[u8]) -> Result<()> {
        assert!(report.len() >= 4 && report.len() <= REPORT && report[0] == REPORT_ID);
        if !std::mem::replace(&mut self.lost_first, true) {
            return Ok(());
        }
        let head = [report[1], report[2], report[3]];
        let data = match report.get(4..8) {
            None => &[][..],
            Some([0, a, 0, b]) if a == b && report.len() == 8 + usize::from(*a) => &report[8..],
            Some(other) => panic!("a report with the length {other:?}"),
        };
        // The camera says by itself when its mode changes.
        self.out
            .push_back([&[REPORT_ID, 2, 0, 2, 0, 1, 0, 1, 0][..], &[0; REPORT - 9]].concat());
        self.handle(head, data);
        Ok(())
    }

    fn receive(&mut self, _patience: Duration) -> Result<Option<Vec<u8>>> {
        Ok(self.out.pop_front())
    }
}

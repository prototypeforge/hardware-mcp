//! The camera's own protocol, and how it is used: what has to happen before a
//! picture is worth taking, and how a setting is known to have been taken.
//!
//! Besides the standard camera controls the PIXY takes 32-byte HID reports:
//! `09 GROUP A B 00 LEN 00 LEN DATA`, where the length is given twice. A question
//! without data is only the first four bytes. Answers repeat `GROUP A B`; those
//! about the motors come with 0x60 added to the group. Reports nobody asked for
//! arrive too, and the first report after a pause can be lost, so everything is
//! read back and repeated if needed.
//!
//! Written from the protocol notes of three MIT-licensed projects (osszoi's
//! `omarchy-pixy-webcam`, Lars Artmann's `emeet-pixyd` and aronpc's
//! `pixy-control`), which disagree in places, and checked against one camera with
//! firmware 20.04. Reports that reset, pair or update the camera are known and
//! never sent.

use std::time::{Duration, Instant};

use hwmcp_core::Error;
use serde_json::{json, Value};

use super::hardware::{Control, Hardware, Size, REPORT, REPORT_ID};

/// Why something was not done.
#[derive(Debug)]
pub enum Fault {
    /// The camera is fine and this is refused: goes to the error queue.
    Refused(i32, String),
    Broken(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Self::Broken(e)
    }
}

pub type Done<T> = std::result::Result<T, Fault>;

fn refused<T>(why: impl Into<String>) -> Done<T> {
    Err(Fault::Refused(-221, format!("Settings conflict; {}", why.into())))
}

fn out_of_range<T>(why: impl Into<String>) -> Done<T> {
    Err(Fault::Refused(-222, format!("Data out of range; {}", why.into())))
}

/// How long the camera needs.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// From switching the video on until exposure and focus have settled.
    pub start: Duration,
    /// The same after moving or changing the picture.
    pub settle: Duration,
    /// Between two looks at whether something has happened.
    pub look: Duration,
}

pub const REAL: Pace = Pace {
    start: Duration::from_millis(2500),
    settle: Duration::from_millis(1000),
    look: Duration::from_millis(100),
};
pub const SIMULATED: Pace = Pace {
    start: Duration::ZERO,
    settle: Duration::ZERO,
    look: Duration::from_millis(1),
};

/// How long an answer may take.
const ANSWER: Duration = Duration::from_millis(500);
/// How long a frame may take: the camera sends 30 a second once it runs.
const FRAME: Duration = Duration::from_secs(5);
/// Longest wait for the motors. At a low speed they go on after it.
const TRAVEL: Duration = Duration::from_secs(10);
/// The motors swing a little around where they stop.
const NEAR: f32 = 1.5;

/// Lowest tilt offered. The camera takes down to -90, but below about -52 it only
/// folds into its base, where it covers the lens.
pub const LOWEST_TILT: i32 = -52;
pub const SPEEDS: std::ops::RangeInclusive<i32> = 5..=240;
/// Longest time until the camera closes by itself, in seconds.
pub const LONGEST_AUTO_PRIVACY: u32 = 3600;
pub const DEFAULT_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

/// Three bytes that say what a report is about.
type Head = [u8; 3];
const GET_MODE: Head = [0x01, 0x01, 0x01];
const SET_MODE: Head = [0x01, 0x01, 0x00];
const GET_AUTO_PRIVACY: Head = [0x02, 0x01, 0x01];
const SET_AUTO_PRIVACY: Head = [0x02, 0x01, 0x00];
const GET_POSITION: Head = [0x03, 0x01, 0x01];
const SET_SPEED: Head = [0x03, 0x01, 0x02];
const GET_SPEED: Head = [0x03, 0x01, 0x03];
const SET_PRESET: Head = [0x03, 0x01, 0x15];
const GET_PRESET: Head = [0x03, 0x01, 0x16];
const STAGE_TARGET: Head = [0x04, 0x00, 0x01];
const GET_TARGET: Head = [0x04, 0x00, 0x02];
const COMMIT_TARGET: Head = [0x04, 0x00, 0x03];
const GET_ORIENTATION: Head = [0x04, 0x00, 0x07];
const SET_ORIENTATION: Head = [0x04, 0x00, 0x08];
const SET_FRAMING: Head = [0x04, 0x01, 0x00];
const GET_FRAMING: Head = [0x04, 0x01, 0x01];
const SET_GESTURE: Head = [0x04, 0x02, 0x00];
const GET_GESTURE: Head = [0x04, 0x02, 0x01];
const SET_AUDIO: Head = [0x05, 0x00, 0x03];
const GET_AUDIO: Head = [0x05, 0x00, 0x04];

/// Build a report. `data` fits: the longest is 21 bytes.
pub fn report(head: Head, data: &[u8]) -> Vec<u8> {
    let mut report = vec![REPORT_ID, head[0], head[1], head[2]];
    if !data.is_empty() {
        let length = data.len() as u8;
        report.extend([0, length, 0, length]);
        report.extend_from_slice(data);
    }
    debug_assert!(report.len() <= REPORT);
    report
}

/// The data of `report` if it answers a question about `head`.
pub fn answer(report: &[u8], head: Head) -> Option<&[u8]> {
    let ours = report.len() >= 8
        && report[0] == REPORT_ID
        && report[1] & 0x1F == head[0]
        && report[2..4] == head[1..];
    let length = usize::from(*report.get(7)?);
    ours.then(|| report.get(8..8 + length)).flatten()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Someone watches the video and the camera stands still.
    Standard = 0,
    Tracking = 1,
    Privacy = 2,
    /// Nobody watches the video.
    Standby = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    Pan = 1,
    Tilt = 2,
}

impl Axis {
    fn control(self) -> Control {
        match self {
            Axis::Pan => Control::Pan,
            Axis::Tilt => Control::Tilt,
        }
    }
}

/// Settings that are only on or off, all kept by the camera.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Mirror,
    Flip,
    AutoRotate,
    Gestures,
}

impl Switch {
    /// How it is read and written, and its number there.
    fn reports(self) -> (Head, Head, u8) {
        match self {
            Switch::Mirror => (GET_ORIENTATION, SET_ORIENTATION, 1),
            Switch::Flip => (GET_ORIENTATION, SET_ORIENTATION, 2),
            Switch::AutoRotate => (GET_ORIENTATION, SET_ORIENTATION, 4),
            Switch::Gestures => (GET_GESTURE, SET_GESTURE, 2),
        }
    }
}

/// What focus and exposure go by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subject {
    /// 0 the centre, 1 faces, 2 the point.
    pub kind: u8,
    /// From the top left corner, 0 to 127.
    pub x: u8,
    pub y: u8,
}

/// A place the camera remembers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Preset {
    pub saved: bool,
    pub pan: f32,
    pub tilt: f32,
}

fn float(bytes: &[u8]) -> f32 {
    f32::from_le_bytes(bytes.try_into().expect("four bytes"))
}

fn tenths(value: f32) -> Value {
    json!((f64::from(value) * 10.0).round() / 10.0 + 0.0)
}

/// One camera and what this session has done with it.
pub struct Camera {
    hardware: Box<dyn Hardware>,
    pace: Pace,
    size: Size,
    /// When exposure and focus will have settled.
    ready: Instant,
    /// The video runs only because tracking needs it.
    lent: bool,
}

impl Camera {
    pub fn new(hardware: Box<dyn Hardware>, pace: Pace) -> Self {
        Self {
            hardware,
            pace,
            size: DEFAULT_SIZE,
            ready: Instant::now(),
            lent: false,
        }
    }

    pub fn firmware(&mut self) -> String {
        self.hardware.firmware()
    }

    pub fn serial(&mut self) -> String {
        self.hardware.serial()
    }

    // ---- Reports ----

    fn send(&mut self, head: Head, data: &[u8]) -> Done<()> {
        Ok(self.hardware.send(&report(head, data))?)
    }

    /// Ask for `head`, and return the data of the answer: at least `least` bytes that begin with `data`.
    fn ask(&mut self, head: Head, data: &[u8], least: usize) -> Done<Vec<u8>> {
        for _ in 0..4 {
            // Bounded, should the camera never fall silent.
            for _ in 0..64 {
                if self.hardware.receive(Duration::ZERO)?.is_none() {
                    break;
                }
            }
            self.send(head, data)?;
            let deadline = Instant::now() + ANSWER;
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                let Some(report) = self.hardware.receive(left)? else {
                    break;
                };
                if let Some(answer) = answer(&report, head) {
                    if answer.len() >= least && answer.starts_with(data) {
                        return Ok(answer.to_vec());
                    }
                }
                if left.is_zero() {
                    break;
                }
            }
        }
        Err(Error::Timeout(4 * ANSWER.as_millis() as u64).into())
    }

    /// Send `reports` and ask until the answer satisfies `taken`. The camera shows
    /// some changes only after a moment, and loses a report now and then.
    fn apply(
        &mut self,
        what: &str,
        reports: &[(Head, Vec<u8>)],
        question: (Head, &[u8], usize),
        taken: impl Fn(&[u8]) -> bool,
    ) -> Done<()> {
        for _ in 0..3 {
            for (head, data) in reports {
                self.send(*head, data)?;
                std::thread::sleep(self.pace.look / 4);
            }
            for _ in 0..5 {
                let (head, data, least) = question;
                if taken(&self.ask(head, data, least)?) {
                    return Ok(());
                }
                std::thread::sleep(self.pace.look);
            }
        }
        Err(Fault::Refused(
            -200,
            format!("Execution error; the camera did not take {what}"),
        ))
    }

    // ---- Mode ----

    pub fn mode(&mut self) -> Done<Mode> {
        match self.ask(GET_MODE, &[], 1)?[0] {
            0 => Ok(Mode::Standard),
            1 => Ok(Mode::Tracking),
            2 => Ok(Mode::Privacy),
            3 => Ok(Mode::Standby),
            other => Err(Error::Protocol(format!("the PIXY reports an unknown mode {other}")).into()),
        }
    }

    fn set_mode(&mut self, what: &str, mode: Mode, taken: fn(u8) -> bool) -> Done<()> {
        let write = [(SET_MODE, vec![mode as u8])];
        self.apply(what, &write, (GET_MODE, &[], 1), |a| taken(a[0]))
    }

    /// Nothing that shows or moves works in privacy mode, and none of it may end it.
    fn not_private(&mut self) -> Done<Mode> {
        match self.mode()? {
            Mode::Privacy => refused("the camera is in privacy mode; end it with privacy.end first"),
            mode => Ok(mode),
        }
    }

    pub fn begin_privacy(&mut self) -> Done<()> {
        self.set_mode("the privacy mode", Mode::Privacy, |m| m == Mode::Privacy as u8)?;
        self.lent = false;
        self.hardware.stop();
        Ok(())
    }

    pub fn end_privacy(&mut self) -> Done<()> {
        if self.mode()? == Mode::Privacy {
            self.set_mode("the end of the privacy mode", Mode::Standard, |m| {
                m != Mode::Privacy as u8
            })?;
            for axis in [Axis::Pan, Axis::Tilt] {
                self.arrive(axis)?;
            }
        }
        Ok(())
    }

    pub fn track(&mut self, on: bool) -> Done<()> {
        let mode = self.not_private()?;
        if on {
            // The camera ignores this while nobody watches the video.
            if self.hardware.running().is_none() {
                self.start()?;
                self.lent = true;
            }
            self.set_mode("tracking", Mode::Tracking, |m| m == Mode::Tracking as u8)?;
        } else {
            if mode == Mode::Tracking {
                self.set_mode("the end of tracking", Mode::Standard, |m| {
                    m != Mode::Tracking as u8
                })?;
            }
            if std::mem::take(&mut self.lent) {
                self.hardware.stop();
            }
        }
        Ok(())
    }

    pub fn auto_privacy(&mut self) -> Done<u32> {
        let data = self.ask(GET_AUTO_PRIVACY, &[], 4)?;
        Ok(u32::from_le_bytes(data[..4].try_into().expect("four bytes")))
    }

    pub fn set_auto_privacy(&mut self, seconds: u32) -> Done<()> {
        let data = seconds.to_le_bytes();
        let write = [(SET_AUTO_PRIVACY, data.to_vec())];
        self.apply("that time", &write, (GET_AUTO_PRIVACY, &[], 4), |a| {
            a[..4] == data
        })
    }

    // ---- Video ----

    pub fn running(&self) -> Option<Size> {
        self.hardware.running()
    }

    fn start(&mut self) -> Done<()> {
        self.hardware.start(self.size)?;
        self.ready = Instant::now() + self.pace.start;
        // The first frame shows that it really runs.
        let first = self.hardware.frame(FRAME);
        if matches!(first, Ok(Some(_))) {
            return Ok(());
        }
        self.hardware.stop();
        first?;
        Err(Error::Timeout(FRAME.as_millis() as u64).into())
    }

    pub fn video(&mut self, on: bool) -> Done<()> {
        if on {
            self.not_private()?;
            self.lent = false;
            if self.running().is_none() {
                self.start()?;
            }
        } else {
            self.lent = false;
            self.hardware.stop();
        }
        Ok(())
    }

    pub fn size(&self) -> Size {
        self.size
    }

    pub fn set_size(&mut self, size: Size) -> Done<()> {
        let sizes = self.hardware.sizes()?;
        if !sizes.contains(&size) {
            let sizes: Vec<String> = sizes.iter().map(|s| s.to_string()).collect();
            return out_of_range(format!("the camera sends {}", sizes.join(", ")));
        }
        self.size = size;
        if self.running().is_some_and(|now| now != size) {
            // Tracking ends with the video, so it is switched on again.
            let tracking = self.mode()? == Mode::Tracking;
            let lent = self.lent;
            self.hardware.stop();
            self.start()?;
            if tracking {
                self.track(true)?;
            }
            self.lent = lent;
        }
        Ok(())
    }

    fn unsettle(&mut self) {
        self.ready = self.ready.max(Instant::now() + self.pace.settle);
    }

    /// Take a picture. The video runs for as long as that takes, unless it is on anyway.
    pub fn picture(&mut self) -> Done<Vec<u8>> {
        self.not_private()?;
        let running = self.running().is_some();
        if !running {
            self.start()?;
        }
        let picture = self.settled_frame();
        if !running {
            self.hardware.stop();
        }
        let picture = picture?;
        // Without Huffman tables, as some cameras send it, few programs could open it.
        if !(picture.starts_with(&[0xFF, 0xD8]) && picture.windows(2).any(|w| w == [0xFF, 0xC4])) {
            return Err(Error::Protocol("the camera sent something that is not a whole JPEG".into()).into());
        }
        Ok(picture)
    }

    fn settled_frame(&mut self) -> Done<Vec<u8>> {
        let left = self.ready.saturating_duration_since(Instant::now());
        std::thread::sleep(left);
        self.hardware
            .frame(FRAME)?
            .ok_or_else(|| Error::Timeout(FRAME.as_millis() as u64).into())
    }

    // ---- Aim ----

    /// Where a motor is told to be, and where it is, in degrees.
    pub fn position(&mut self, axis: Axis) -> Done<(f32, f32)> {
        let data = self.ask(GET_POSITION, &[axis as u8], 9)?;
        Ok((float(&data[1..5]), float(&data[5..9])))
    }

    /// Wait until a motor is where it is told to be, or for [`TRAVEL`].
    fn arrive(&mut self, axis: Axis) -> Done<()> {
        let deadline = Instant::now() + TRAVEL;
        loop {
            let (target, actual) = self.position(axis)?;
            if (target - actual).abs() <= NEAR || Instant::now() >= deadline {
                self.unsettle();
                return Ok(());
            }
            std::thread::sleep(self.pace.look);
        }
    }

    /// Turn to `wanted`, both motors at once.
    fn turn(&mut self, wanted: &[(Axis, i32)]) -> Done<()> {
        if self.not_private()? == Mode::Tracking {
            return refused("the camera is following someone; switch tracking off first");
        }
        for (axis, degrees) in wanted {
            self.hardware.set(axis.control(), *degrees, false)?;
        }
        for (axis, degrees) in wanted {
            // The motor shows its new target after a moment.
            let mut target = f32::NAN;
            for _ in 0..10 {
                target = self.position(*axis)?.0;
                if (target - *degrees as f32).abs() < 0.5 {
                    break;
                }
                std::thread::sleep(self.pace.look);
            }
            if (target - *degrees as f32).abs() >= 0.5 {
                return Err(Fault::Refused(
                    -200,
                    format!(
                        "Execution error; the camera did not take {degrees} degrees, it goes to {target:.1}"
                    ),
                ));
            }
            self.arrive(*axis)?;
        }
        Ok(())
    }

    pub fn home(&mut self) -> Done<()> {
        self.turn(&[(Axis::Pan, 0), (Axis::Tilt, 0)])?;
        self.set(Control::Zoom, 100)
    }

    pub fn speed(&mut self, axis: Axis) -> Done<f32> {
        Ok(float(&self.ask(GET_SPEED, &[axis as u8], 5)?[1..5]))
    }

    pub fn set_speed(&mut self, axis: Axis, speed: i32) -> Done<()> {
        let speed = (speed as f32).to_le_bytes();
        let write = [(SET_SPEED, [&[axis as u8], &speed[..]].concat())];
        self.apply("that speed", &write, (GET_SPEED, &[axis as u8], 5), |a| {
            a[1..5] == speed
        })
    }

    pub fn preset(&mut self, slot: u8) -> Done<Preset> {
        let data = self.ask(GET_PRESET, &[slot], 14)?;
        Ok(Preset {
            saved: data[1] == 1,
            pan: float(&data[2..6]),
            tilt: float(&data[6..10]),
        })
    }

    pub fn keep_preset(&mut self, slot: u8, keep: bool) -> Done<()> {
        if keep {
            self.not_private()?;
        }
        let write = [(SET_PRESET, vec![slot, u8::from(keep)])];
        self.apply("the preset", &write, (GET_PRESET, &[slot], 14), |a| {
            (a[1] == 1) == keep
        })
    }

    /// Turn to a preset. The camera's own report for this does nothing, so the
    /// place is read and gone to.
    pub fn go_to_preset(&mut self, slot: u8) -> Done<()> {
        let preset = self.preset(slot)?;
        if !preset.saved {
            return refused(format!("preset {slot} is empty"));
        }
        let tilt = (preset.tilt.round() as i32).max(LOWEST_TILT);
        self.turn(&[(Axis::Pan, preset.pan.round() as i32), (Axis::Tilt, tilt)])
    }

    // ---- Picture and sound ----

    fn control(&mut self, control: Control) -> Done<super::hardware::Setting> {
        self.hardware.get(control)?.ok_or_else(|| {
            Error::Unsupported(format!("this camera has no {} control", control.name())).into()
        })
    }

    pub fn get(&mut self, control: Control) -> Done<i32> {
        Ok(match control {
            // What the standard control says is only what it was last told.
            Control::Pan => self.position(Axis::Pan)?.0.round() as i32,
            Control::Tilt => self.position(Axis::Tilt)?.0.round() as i32,
            _ => self.control(control)?.value,
        })
    }

    pub fn set(&mut self, control: Control, value: i32) -> Done<()> {
        let about = self.control(control)?;
        let least = if control == Control::Tilt {
            LOWEST_TILT
        } else {
            about.min
        };
        if !(least..=about.max).contains(&value) {
            return out_of_range(format!("{} takes {least} to {}", control.name(), about.max));
        }
        match control {
            Control::Pan => return self.turn(&[(Axis::Pan, value)]),
            Control::Tilt => return self.turn(&[(Axis::Tilt, value)]),
            Control::Zoom => {
                self.not_private()?;
            }
            _ => {}
        }
        self.write_control(control, value, false)
    }

    fn write_control(&mut self, control: Control, value: i32, auto: bool) -> Done<()> {
        self.hardware.set(control, value, auto)?;
        self.unsettle();
        let now = self.control(control)?;
        if now.auto == auto && (auto || now.value == value) {
            return Ok(());
        }
        let shown = if now.auto {
            "automatic".into()
        } else {
            now.value.to_string()
        };
        Err(Fault::Refused(
            -200,
            format!(
                "Execution error; the camera did not take that {}, it shows {shown}",
                control.name()
            ),
        ))
    }

    pub fn automatic(&mut self, control: Control) -> Done<bool> {
        Ok(self.control(control)?.auto)
    }

    /// Let the camera choose, or keep what it has chosen.
    pub fn set_automatic(&mut self, control: Control, auto: bool) -> Done<()> {
        let value = self.control(control)?.value;
        self.write_control(control, value, auto)
    }

    /// Everything about the picture back to what the camera calls its default.
    pub fn reset_picture(&mut self) -> Done<()> {
        for (control, _) in Control::ALL {
            if matches!(control, Control::Pan | Control::Tilt | Control::Zoom) {
                continue;
            }
            if let Some(about) = self.hardware.get(control)? {
                self.write_control(control, about.default, about.can_auto)?;
            }
        }
        Ok(())
    }

    pub fn switch(&mut self, switch: Switch) -> Done<bool> {
        let (get, _, which) = switch.reports();
        Ok(self.ask(get, &[which], 2)?[1] == 1)
    }

    pub fn set_switch(&mut self, switch: Switch, on: bool) -> Done<()> {
        let (get, set, which) = switch.reports();
        let write = [(set, vec![which, u8::from(on)])];
        self.apply("that", &write, (get, &[which], 2), |a| a[1] == u8::from(on))
    }

    pub fn subject(&mut self) -> Done<Subject> {
        let data = self.ask(GET_TARGET, &[], 3)?;
        Ok(Subject {
            kind: data[0],
            x: data[1],
            y: data[2],
        })
    }

    pub fn set_subject(&mut self, subject: Subject) -> Done<()> {
        let data = vec![subject.kind, subject.x, subject.y, 0x7F, 0x7F];
        let write = [(STAGE_TARGET, data.clone()), (COMMIT_TARGET, data.clone())];
        self.apply("that", &write, (GET_TARGET, &[], 3), |a| {
            a[0] == subject.kind && (subject.kind != 2 || a[1..3] == data[1..3])
        })?;
        self.unsettle();
        Ok(())
    }

    /// What tracking keeps in the picture: 0 the camera chooses, 1 the face, 2 the upper body.
    pub fn framing(&mut self) -> Done<u8> {
        Ok(self.ask(GET_FRAMING, &[], 1)?[0])
    }

    pub fn set_framing(&mut self, framing: u8) -> Done<()> {
        let mut data = vec![0u8; 21];
        data[0] = framing;
        self.apply("that", &[(SET_FRAMING, data)], (GET_FRAMING, &[], 1), |a| {
            a[0] == framing
        })
    }

    /// How the microphones are processed: 1 noise cancelling, 2 live, 3 original.
    pub fn audio(&mut self) -> Done<u8> {
        Ok(self.ask(GET_AUDIO, &[], 1)?[0])
    }

    pub fn set_audio(&mut self, audio: u8) -> Done<()> {
        let write = [(SET_AUDIO, vec![audio])];
        self.apply("that", &write, (GET_AUDIO, &[], 1), |a| a[0] == audio)
    }

    // ---- Overviews ----

    pub fn where_it_looks(&mut self) -> Done<Value> {
        let (pan, tilt) = (self.position(Axis::Pan)?, self.position(Axis::Tilt)?);
        let axis =
            |(target, actual): (f32, f32)| json!({ "target": tenths(target), "actual": tenths(actual) });
        Ok(json!({ "pan": axis(pan), "tilt": axis(tilt), "zoom": self.get(Control::Zoom)? }))
    }

    pub fn ranges(&mut self) -> Done<Value> {
        let mut all = serde_json::Map::new();
        for (control, name) in Control::ALL {
            if let Some(s) = self.hardware.get(control)? {
                let least = if control == Control::Tilt {
                    LOWEST_TILT
                } else {
                    s.min
                };
                let about = json!({
                    "value": s.value, "min": least, "max": s.max, "default": s.default,
                    "automatic": s.can_auto.then_some(s.auto),
                });
                all.insert(name.to_ascii_lowercase(), about);
            }
        }
        Ok(Value::Object(all))
    }
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_are_the_ones_the_camera_took() {
        assert_eq!(report(GET_MODE, &[]), [0x09, 0x01, 0x01, 0x01]);
        assert_eq!(
            report(SET_MODE, &[2]),
            [0x09, 0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x02]
        );
        assert_eq!(
            report(SET_AUTO_PRIVACY, &300u32.to_le_bytes()),
            [0x09, 0x02, 0x01, 0x00, 0x00, 0x04, 0x00, 0x04, 0x2C, 0x01, 0x00, 0x00]
        );
        assert_eq!(report(SET_FRAMING, &[0; 21]).len(), 29);
    }

    #[test]
    fn answers_are_matched_to_their_question() {
        // Captured: where the pan motor is. The group comes back with 0x60 added.
        let mut captured = vec![0x09, 0x63, 0x01, 0x01, 0x00, 0x09, 0x00, 0x09];
        captured.extend([0x01, 0x21, 0x36, 0x03, 0xC0, 0xB5, 0xE1, 0x02, 0xC0]);
        captured.resize(REPORT, 0);
        let data = answer(&captured, GET_POSITION).unwrap();
        assert_eq!(data.len(), 9);
        assert!((float(&data[1..5]) + 2.05).abs() < 0.01 && (float(&data[5..9]) + 2.045).abs() < 0.01);
        assert_eq!(answer(&captured, GET_SPEED), None);
        assert_eq!(answer(&captured[..12], GET_POSITION), None, "cut short");
        assert_eq!(answer(&[0x09, 0x01], GET_MODE), None);
        assert_eq!(answer(&[], GET_MODE), None);
        // A length beyond the report.
        assert_eq!(answer(&[0x09, 1, 1, 1, 0, 0xFF, 0, 0xFF, 0], GET_MODE), None);
    }
}

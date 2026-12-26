//! The façade that lets an EMEET PIXY be used with text messages like every
//! other instrument. [`camera`](super::camera) says what it sends.
//!
//! The camera's calls block, and Windows ties them to one thread, so it lives on
//! a thread of its own that runs one request after the other.
//!
//! The façade's dialect; a setting `X` is written `X <value>` and read `X?`:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?`, `SERIAL?` | who it is |
//! | `STATUS?`, `RANGES?` | everything at once, and what the controls take, as JSON |
//! | `SNAP?` | a picture, as a block |
//! | `SIZE 1920X1080`, `VIDEO ON\|OFF` | size of a picture; keep the video on |
//! | `PAN`, `TILT`, `ZOOM`, `HOME` | aim in degrees, zoom in percent, all back to the middle |
//! | `SPEED:PAN`, `SPEED:TILT` | speed of the motors, in degrees a second |
//! | `PRESET? <n>`, `PRESET:SAVE\|ERASE\|GO <n>` | the three places it remembers |
//! | `MODE?` | `STANDARD`, `TRACKING`, `PRIVACY` or `STANDBY` |
//! | `TRACK ON\|OFF`, `FRAMING AUTO\|FACE\|UPPER_BODY` | follow a person |
//! | `PRIVACY:BEGIN`, `PRIVACY:END`, `PRIVACY:AFTER <s>` | close and open the lens; close it by itself |
//! | `FOCUS`, `EXPOSURE`, `WHITEBALANCE`, each with `:AUTO` | by hand or automatic |
//! | `BRIGHTNESS`, `CONTRAST`, `HUE`, `SATURATION`, `SHARPNESS`, `GAMMA`, `GAIN`, `BACKLIGHT` | the picture |
//! | `PICTURE:RESET` | all of these back to their defaults |
//! | `SUBJECT CENTRE\|FACE\|POINT`, `SUBJECT:POINT <x>,<y>` | what focus and exposure go by, in percent |
//! | `MIRROR`, `FLIP`, `AUTOROTATE`, `GESTURES` | on or off |
//! | `AUDIO NOISE_CANCEL\|LIVE\|ORIGINAL` | how the microphones are processed |
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::Duration;

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::Transport;
use serde_json::json;
use tokio::sync::oneshot;

use super::camera::{
    Axis, Camera, Done, Fault, Mode, Pace, Subject, Switch, LONGEST_AUTO_PRIVACY, LOWEST_TILT, SPEEDS,
};
use super::hardware::{Control, Hardware, Size};

const FRAMINGS: [&str; 3] = ["AUTO", "FACE", "UPPER_BODY"];
const SUBJECTS: [&str; 3] = ["CENTRE", "FACE", "POINT"];
/// The camera numbers these from 1.
const AUDIOS: [&str; 3] = ["NOISE_CANCEL", "LIVE", "ORIGINAL"];
const SWITCHES: [(Switch, &str); 4] = [
    (Switch::Mirror, "MIRROR"),
    (Switch::Flip, "FLIP"),
    (Switch::AutoRotate, "AUTOROTATE"),
    (Switch::Gestures, "GESTURES"),
];
const PRESETS: std::ops::RangeInclusive<u8> = 1..=3;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Firmware,
    Serial,
    Status,
    Ranges,
    Picture,
    Size,
    SetSize(Size),
    Video,
    SetVideo(bool),
    Get(Control),
    Set(Control, i32),
    Automatic(Control),
    SetAutomatic(Control, bool),
    ResetPicture,
    Home,
    Speed(Axis),
    SetSpeed(Axis, i32),
    Preset(u8),
    KeepPreset(u8, bool),
    GoToPreset(u8),
    Mode,
    Track,
    SetTrack(bool),
    Framing,
    SetFraming(u8),
    BeginPrivacy,
    EndPrivacy,
    PrivacyAfter,
    SetPrivacyAfter(u32),
    Subject,
    SetSubject(u8),
    SetPoint(u8, u8),
    Switch(Switch),
    SetSwitch(Switch, bool),
    Audio,
    SetAudio(u8),
}

fn flag(text: &str) -> Option<bool> {
    match text {
        "ON" => Some(true),
        "OFF" => Some(false),
        _ => None,
    }
}

fn index(names: &[&str], text: &str) -> Option<u8> {
    names.iter().position(|n| *n == text).map(|at| at as u8)
}

fn within<T: std::str::FromStr + PartialOrd>(text: &str, range: std::ops::RangeInclusive<T>) -> Option<T> {
    text.parse().ok().filter(|value| range.contains(value))
}

fn size(text: &str) -> Option<Size> {
    let (width, height) = text.split_once('X')?;
    Some(Size {
        width: within(width, 1..=10_000)?,
        height: within(height, 1..=10_000)?,
    })
}

fn automatic(name: &str) -> Option<Control> {
    match name.strip_suffix(":AUTO")? {
        "FOCUS" => Some(Control::Focus),
        "EXPOSURE" => Some(Control::Exposure),
        "WHITEBALANCE" => Some(Control::WhiteBalance),
        _ => None,
    }
}

fn switch(name: &str) -> Option<Switch> {
    SWITCHES.iter().find(|(_, n)| *n == name).map(|(s, _)| *s)
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let mut words = text.split(' ');
        let (name, value) = (words.next().unwrap_or_default(), words.next());
        let command = match (words.next(), name.strip_suffix('?'), value) {
            (None, Some(name), None) => Self::question(name),
            (None, Some("PRESET"), Some(slot)) => within(slot, PRESETS).map(Self::Preset),
            (None, None, None) => Self::action(name),
            (None, None, Some(value)) => Self::setting(name, value),
            _ => None,
        };
        command.ok_or_else(|| format!("{text:?} is not in the PIXY facade dialect"))
    }

    fn question(name: &str) -> Option<Self> {
        Some(match name {
            "MODEL" => Self::Model,
            "FW" => Self::Firmware,
            "SERIAL" => Self::Serial,
            "STATUS" => Self::Status,
            "RANGES" => Self::Ranges,
            "SNAP" => Self::Picture,
            "SIZE" => Self::Size,
            "VIDEO" => Self::Video,
            "SPEED:PAN" => Self::Speed(Axis::Pan),
            "SPEED:TILT" => Self::Speed(Axis::Tilt),
            "MODE" => Self::Mode,
            "TRACK" => Self::Track,
            "FRAMING" => Self::Framing,
            "PRIVACY:AFTER" => Self::PrivacyAfter,
            "SUBJECT" => Self::Subject,
            "AUDIO" => Self::Audio,
            _ => match (automatic(name), switch(name)) {
                (Some(control), _) => Self::Automatic(control),
                (_, Some(switch)) => Self::Switch(switch),
                _ => Self::Get(Control::named(name)?),
            },
        })
    }

    fn action(name: &str) -> Option<Self> {
        Some(match name {
            "HOME" => Self::Home,
            "PICTURE:RESET" => Self::ResetPicture,
            "PRIVACY:BEGIN" => Self::BeginPrivacy,
            "PRIVACY:END" => Self::EndPrivacy,
            _ => return None,
        })
    }

    fn setting(name: &str, value: &str) -> Option<Self> {
        Some(match name {
            "SIZE" => Self::SetSize(size(value)?),
            "VIDEO" => Self::SetVideo(flag(value)?),
            "SPEED:PAN" => Self::SetSpeed(Axis::Pan, within(value, SPEEDS)?),
            "SPEED:TILT" => Self::SetSpeed(Axis::Tilt, within(value, SPEEDS)?),
            "PRESET:SAVE" => Self::KeepPreset(within(value, PRESETS)?, true),
            "PRESET:ERASE" => Self::KeepPreset(within(value, PRESETS)?, false),
            "PRESET:GO" => Self::GoToPreset(within(value, PRESETS)?),
            "TRACK" => Self::SetTrack(flag(value)?),
            "FRAMING" => Self::SetFraming(index(&FRAMINGS, value)?),
            "PRIVACY:AFTER" => Self::SetPrivacyAfter(within(value, 0..=LONGEST_AUTO_PRIVACY)?),
            "SUBJECT" => Self::SetSubject(index(&SUBJECTS, value)?),
            "SUBJECT:POINT" => {
                let (x, y) = value.split_once(',')?;
                Self::SetPoint(within(x, 0..=100)?, within(y, 0..=100)?)
            }
            "AUDIO" => Self::SetAudio(index(&AUDIOS, value)? + 1),
            // Rough limits, for the lint; the camera's own are checked before a value is sent.
            "PAN" => Self::Set(Control::Pan, within(value, -150..=150)?),
            "TILT" => Self::Set(Control::Tilt, within(value, LOWEST_TILT..=90)?),
            _ => match (automatic(name), switch(name)) {
                (Some(control), _) => Self::SetAutomatic(control, flag(value)?),
                (_, Some(switch)) => Self::SetSwitch(switch, flag(value)?),
                _ => Self::Set(Control::named(name)?, within(value, -10_000..=10_000)?),
            },
        })
    }
}

fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.into()
}

/// The name of a number the camera reported.
fn named(names: &[&str], at: u8) -> Done<String> {
    names
        .get(usize::from(at))
        .map(|n| n.to_string())
        .ok_or_else(|| Error::Protocol(format!("the PIXY reports an unknown setting {at}")).into())
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Standard => "STANDARD",
        Mode::Tracking => "TRACKING",
        Mode::Privacy => "PRIVACY",
        Mode::Standby => "STANDBY",
    }
}

fn video_name(camera: &Camera) -> String {
    camera.running().map_or("OFF".into(), |size| size.to_string())
}

fn status(camera: &mut Camera) -> Done<String> {
    let subject = camera.subject()?;
    let audio = camera.audio()?;
    let framing = camera.framing()?;
    let mut switches = serde_json::Map::new();
    for (switch, name) in SWITCHES {
        switches.insert(name.to_ascii_lowercase(), json!(camera.switch(switch)?));
    }
    Ok(json!({
        "mode": mode_name(camera.mode()?).to_ascii_lowercase(),
        "video": video_name(camera).to_ascii_lowercase(),
        "picture_size": camera.size().to_string(),
        "aim": camera.where_it_looks()?,
        "speed": { "pan": camera.speed(Axis::Pan)?, "tilt": camera.speed(Axis::Tilt)? },
        "framing": named(&FRAMINGS, framing)?.to_ascii_lowercase(),
        "privacy_after_s": camera.auto_privacy()?,
        "subject": named(&SUBJECTS, subject.kind)?.to_ascii_lowercase(),
        "audio": named(&AUDIOS, audio.wrapping_sub(1))?.to_ascii_lowercase(),
        "switches": switches,
    })
    .to_string())
}

/// What a request gives back.
#[derive(Debug, PartialEq)]
enum Reply {
    Nothing,
    Text(String),
    Block(Vec<u8>),
}

fn run(camera: &mut Camera, command: Command) -> Done<Reply> {
    let text = match command {
        Command::Model => "PIXY".into(),
        Command::Firmware => camera.firmware(),
        Command::Serial => camera.serial(),
        Command::Status => status(camera)?,
        Command::Ranges => camera.ranges()?.to_string(),
        Command::Picture => return Ok(Reply::Block(camera.picture()?)),
        Command::Size => camera.size().to_string().to_uppercase(),
        Command::Video => on_off(camera.running().is_some()),
        Command::Get(control) => camera.get(control)?.to_string(),
        Command::Automatic(control) => on_off(camera.automatic(control)?),
        Command::Speed(axis) => (camera.speed(axis)?.round() as i32).to_string(),
        Command::Preset(slot) => {
            let p = camera.preset(slot)?;
            let place = |v: f32| p.saved.then_some((f64::from(v) * 10.0).round() / 10.0);
            json!({ "saved": p.saved, "pan": place(p.pan), "tilt": place(p.tilt) }).to_string()
        }
        Command::Mode => mode_name(camera.mode()?).into(),
        Command::Track => on_off(camera.mode()? == Mode::Tracking),
        Command::Framing => named(&FRAMINGS, camera.framing()?)?,
        Command::PrivacyAfter => camera.auto_privacy()?.to_string(),
        Command::Subject => named(&SUBJECTS, camera.subject()?.kind)?,
        Command::Switch(switch) => on_off(camera.switch(switch)?),
        Command::Audio => named(&AUDIOS, camera.audio()?.wrapping_sub(1))?,
        set => {
            match set {
                Command::SetSize(size) => camera.set_size(size),
                Command::SetVideo(on) => camera.video(on),
                Command::Set(control, value) => camera.set(control, value),
                Command::SetAutomatic(control, auto) => camera.set_automatic(control, auto),
                Command::ResetPicture => camera.reset_picture(),
                Command::Home => camera.home(),
                Command::SetSpeed(axis, speed) => camera.set_speed(axis, speed),
                Command::KeepPreset(slot, keep) => camera.keep_preset(slot, keep),
                Command::GoToPreset(slot) => camera.go_to_preset(slot),
                Command::SetTrack(on) => camera.track(on),
                Command::SetFraming(framing) => camera.set_framing(framing),
                Command::BeginPrivacy => camera.begin_privacy(),
                Command::EndPrivacy => camera.end_privacy(),
                Command::SetPrivacyAfter(seconds) => camera.set_auto_privacy(seconds),
                Command::SetSubject(kind) => {
                    let last = camera.subject()?;
                    camera.set_subject(Subject { kind, ..last })
                }
                Command::SetPoint(x, y) => {
                    let scale = |percent: u8| (u16::from(percent) * 127 / 100) as u8;
                    camera.set_subject(Subject {
                        kind: 2,
                        x: scale(x),
                        y: scale(y),
                    })
                }
                Command::SetSwitch(switch, on) => camera.set_switch(switch, on),
                Command::SetAudio(audio) => camera.set_audio(audio),
                question => unreachable!("{question:?} is answered above"),
            }?;
            return Ok(Reply::Nothing);
        }
    };
    Ok(Reply::Text(text))
}

type Job = Box<dyn FnOnce(&mut Camera) + Send>;

pub struct Facade {
    /// Ends the camera's thread, and with it the video, when it is dropped.
    jobs: Option<mpsc::Sender<Job>>,
    ended: Option<oneshot::Receiver<()>>,
    reply: Option<Reply>,
    errors: VecDeque<(i32, String)>,
}

fn gone<E>(_: E) -> Error {
    Error::Transport("the PIXY's connection has ended; reconnect it".into())
}

impl Facade {
    /// Open the camera on a thread of its own. The video stays off.
    pub async fn connect(
        open: impl FnOnce() -> Result<Box<dyn Hardware>> + Send + 'static,
        pace: Pace,
    ) -> Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (opened, result) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        std::thread::Builder::new()
            .name("pixy".into())
            .spawn(move || {
                match open() {
                    Ok(hardware) => {
                        let mut camera = Camera::new(hardware, pace);
                        if opened.send(Ok(())).is_ok() {
                            for job in queue {
                                job(&mut camera);
                            }
                        }
                    }
                    Err(e) => {
                        let _ = opened.send(Err(e));
                    }
                }
                let _ = end.send(());
            })
            .map_err(|e| Error::Transport(format!("cannot start a thread for the PIXY: {e}")))?;
        result.await.map_err(gone)??;
        let facade = Self {
            jobs: Some(jobs),
            ended: Some(ended),
            reply: None,
            errors: VecDeque::new(),
        };
        // A camera that does not answer its own protocol is no use.
        facade
            .on_camera(|camera| camera.mode())
            .await?
            .map_err(|fault| match fault {
                Fault::Refused(_, why) => Error::Protocol(why),
                Fault::Broken(e) => e,
            })?;
        Ok(facade)
    }

    async fn on_camera<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Camera) -> T + Send + 'static,
    ) -> Result<T> {
        let (done, result) = oneshot::channel();
        let job: Job = Box::new(move |camera| {
            let _ = done.send(work(camera));
        });
        let jobs = self.jobs.as_ref().ok_or_else(|| gone(()))?;
        jobs.send(job).map_err(gone)?;
        result.await.map_err(gone)
    }
}

#[async_trait]
impl Transport for Facade {
    async fn write_message(&mut self, message: &[u8]) -> Result<()> {
        let text = std::str::from_utf8(message).unwrap_or_default().trim();
        // Refusals are queued like an instrument's error queue, for the SCPI client to collect.
        if !text.contains(char::is_whitespace) && hwmcp_protocol::scpi::header_matches("SYSTem:ERRor?", text)
        {
            let reply = match self.errors.pop_front() {
                Some((code, why)) => format!("{code},\"{}\"", why.replace('"', "'")),
                None => "0,\"No error\"".into(),
            };
            self.reply = Some(Reply::Text(reply));
            return Ok(());
        }
        if self.reply.is_some() {
            return Err(Error::Unsupported("expected one PIXY query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.on_camera(move |camera| run(camera, command)).await? {
            Ok(Reply::Nothing) => {}
            Ok(reply) => self.reply = Some(reply),
            Err(Fault::Refused(code, why)) => self.errors.push_back((code, why)),
            Err(Fault::Broken(e)) => return Err(e),
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        match self.reply.take() {
            Some(Reply::Text(text)) => Ok(text.into_bytes()),
            Some(_) => Err(Error::Unsupported("the answer is a picture, not text".into())),
            None => Err(Error::Timeout(timeout.as_millis() as u64)),
        }
    }

    async fn read_block(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        match self.reply.take() {
            Some(Reply::Block(block)) => Ok(block),
            Some(_) => Err(Error::Unsupported("the answer is text, not a picture".into())),
            None => Err(Error::Timeout(timeout.as_millis() as u64)),
        }
    }

    /// Switch the video off and let go of the camera. It stays where it looks, in the mode it is in.
    async fn shut_down(&mut self) -> Result<()> {
        self.jobs = None;
        match self.ended.take() {
            Some(ended) => ended.await.map_err(gone),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_only_its_dialect() {
        for (text, command) in [
            ("SNAP?", Command::Picture),
            ("PAN -150", Command::Set(Control::Pan, -150)),
            ("TILT?", Command::Get(Control::Tilt)),
            ("FOCUS:AUTO ON", Command::SetAutomatic(Control::Focus, true)),
            ("WHITEBALANCE 5000", Command::Set(Control::WhiteBalance, 5000)),
            ("PRESET? 3", Command::Preset(3)),
            ("PRESET:GO 1", Command::GoToPreset(1)),
            ("SUBJECT:POINT 25,75", Command::SetPoint(25, 75)),
            ("AUDIO LIVE", Command::SetAudio(2)),
            ("PRIVACY:END", Command::EndPrivacy),
            (
                "SIZE 3840X2160",
                Command::SetSize(Size {
                    width: 3840,
                    height: 2160,
                }),
            ),
        ] {
            assert_eq!(Command::parse(text), Ok(command), "{text}");
        }
        for bad in [
            "",
            " ",
            "BOGUS",
            "PAN",
            "PAN 151",
            "PAN 1.5",
            "TILT -53",
            "PAN? 1",
            "PAN 1 2",
            "PRESET?",
            "PRESET? 0",
            "PRESET:GO 4",
            "SPEED:PAN 0",
            "SUBJECT:POINT 101,0",
            "PRIVACY:AFTER 3601",
            "BRIGHTNESS:AUTO ON",
            "HOME?",
            "SNAP",
            "snap?",
            "TRACK 1",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_camera_that_does_not_open_says_why() {
        let open = || Err(Error::Transport("no EMEET PIXY is plugged in".into()));
        let failed = Facade::connect(open, super::super::camera::SIMULATED).await;
        assert!(failed.err().unwrap().to_string().contains("plugged in"));
    }
}

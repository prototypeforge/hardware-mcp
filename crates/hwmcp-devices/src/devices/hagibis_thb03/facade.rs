//! The façade that lets a capture stick be used with text messages like every
//! other instrument.
//!
//! The stick's calls block, and Windows ties them to one thread, so it lives on a
//! thread of its own that runs one request after the other.
//!
//! The façade's dialect:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `NAME?`, `FW?`, `SERIAL?` | who it is |
//! | `STATUS?`, `FORMATS?`, `RANGES?` | video and settings, every video format, and what the controls take, as JSON |
//! | `SNAP?` | a picture, as a block |
//! | `SIZE 1920X1080`, `SIZE?` | size of a picture |
//! | `VIDEO ON\|OFF`, `VIDEO?` | keep the video on |
//! | `BRIGHTNESS`, `CONTRAST`, `HUE`, `SATURATION` | `<value>` or `?` |
//! | `PICTURE:RESET` | these four back to their defaults |

use std::collections::{BTreeMap, VecDeque};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::Transport;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::hardware::{Control, Hardware, Setting, Size, JPEG};

/// Why something was not done.
#[derive(Debug)]
enum Fault {
    /// The stick is fine and this is refused: goes to the error queue.
    Refused(i32, String),
    Broken(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Self::Broken(e)
    }
}

type Done<T> = std::result::Result<T, Fault>;

fn out_of_range<T>(why: String) -> Done<T> {
    Err(Fault::Refused(-222, format!("Data out of range; {why}")))
}

/// How long after switching the video on, or changing the picture, a frame shows the input as it is now.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub start: Duration,
    pub settle: Duration,
}

pub const REAL: Pace = Pace {
    start: Duration::from_millis(1500),
    settle: Duration::from_millis(300),
};
pub const SIMULATED: Pace = Pace {
    start: Duration::ZERO,
    settle: Duration::ZERO,
};

/// How long a frame may take.
const FRAME: Duration = Duration::from_secs(5);
pub const DEFAULT_SIZE: Size = Size {
    width: 1920,
    height: 1080,
};

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Name,
    Firmware,
    Serial,
    Status,
    Formats,
    Ranges,
    Picture,
    Size,
    SetSize(Size),
    Video,
    SetVideo(bool),
    Get(Control),
    Set(Control, i32),
    ResetPicture,
}

fn size(text: &str) -> Option<Size> {
    let side = |text: &str| text.parse().ok().filter(|v| (1..=10_000).contains(v));
    let (width, height) = text.split_once('X')?;
    Some(Size {
        width: side(width)?,
        height: side(height)?,
    })
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let command = match (text.split_once(' '), text.strip_suffix('?')) {
            (Some((name, value)), _) => Self::setting(name, value),
            (None, Some(name)) => Self::question(name),
            (None, None) => (text == "PICTURE:RESET").then_some(Self::ResetPicture),
        };
        command.ok_or_else(|| format!("{text:?} is not in the HAGiBiS THB03 facade dialect"))
    }

    fn question(name: &str) -> Option<Self> {
        Some(match name {
            "MODEL" => Self::Model,
            "NAME" => Self::Name,
            "FW" => Self::Firmware,
            "SERIAL" => Self::Serial,
            "STATUS" => Self::Status,
            "FORMATS" => Self::Formats,
            "RANGES" => Self::Ranges,
            "SNAP" => Self::Picture,
            "SIZE" => Self::Size,
            "VIDEO" => Self::Video,
            _ => Self::Get(Control::named(name)?),
        })
    }

    fn setting(name: &str, value: &str) -> Option<Self> {
        Some(match (name, value) {
            ("SIZE", _) => Self::SetSize(size(value)?),
            ("VIDEO", "ON") => Self::SetVideo(true),
            ("VIDEO", "OFF") => Self::SetVideo(false),
            // Rough limits, for the lint; the stick's own are checked before a value is sent.
            _ => Self::Set(
                Control::named(name)?,
                value.parse().ok().filter(|v| (0..=10_000).contains(v))?,
            ),
        })
    }
}

/// What a request gives back.
#[derive(Debug, PartialEq)]
enum Reply {
    Nothing,
    Text(String),
    Block(Vec<u8>),
}

struct Stick {
    hardware: Box<dyn Hardware>,
    pace: Pace,
    size: Size,
    /// When a frame is good enough for a picture.
    ready: Instant,
}

impl Stick {
    fn new(hardware: Box<dyn Hardware>, pace: Pace) -> Self {
        Self {
            hardware,
            pace,
            size: DEFAULT_SIZE,
            ready: Instant::now(),
        }
    }

    fn start(&mut self) -> Result<()> {
        self.hardware.start(self.size)?;
        self.ready = Instant::now() + self.pace.start;
        Ok(())
    }

    fn set_video(&mut self, on: bool) -> Result<()> {
        match (on, self.hardware.running().is_some()) {
            (true, false) => self.start(),
            (false, true) => {
                self.hardware.stop();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn set_size(&mut self, size: Size) -> Done<()> {
        let mut sizes: Vec<Size> = self
            .hardware
            .formats()?
            .iter()
            .filter(|f| f.encoding == JPEG)
            .map(|f| f.size)
            .collect();
        sizes.sort();
        sizes.dedup();
        if !sizes.contains(&size) {
            let sizes: Vec<String> = sizes.iter().map(Size::to_string).collect();
            return out_of_range(format!("the stick sends {}", sizes.join(", ")));
        }
        self.size = size;
        if self.hardware.running().is_some_and(|now| now != size) {
            self.hardware.stop();
            self.start()?;
        }
        Ok(())
    }

    fn picture(&mut self) -> Done<Vec<u8>> {
        let lent = self.hardware.running().is_none();
        if lent {
            self.start()?;
        }
        let picture = self.settled_frame();
        if lent {
            self.hardware.stop();
        }
        let picture = picture?;
        // Without Huffman tables, as some devices send it, few programs could open it.
        if !(picture.starts_with(&[0xFF, 0xD8]) && picture.windows(2).any(|w| w == [0xFF, 0xC4])) {
            return Err(Error::Protocol("the stick sent something that is not a whole JPEG".into()).into());
        }
        Ok(picture)
    }

    fn settled_frame(&mut self) -> Result<Vec<u8>> {
        // Frames are taken in the meantime, so that a video that has stopped shows at once.
        loop {
            let frame = self
                .hardware
                .frame(FRAME)?
                .ok_or(Error::Timeout(FRAME.as_millis() as u64))?;
            if Instant::now() >= self.ready {
                return Ok(frame);
            }
        }
    }

    fn control(&mut self, control: Control) -> Done<Setting> {
        self.hardware.get(control)?.ok_or_else(|| {
            Fault::Refused(
                -241,
                format!("Hardware missing; the stick has no {}", control.name()),
            )
        })
    }

    fn set(&mut self, control: Control, value: i32) -> Done<()> {
        let s = self.control(control)?;
        if !(s.min..=s.max).contains(&value) || (value - s.min) % s.step.max(1) != 0 {
            return out_of_range(format!(
                "{} takes {} to {} in steps of {}",
                control.name(),
                s.min,
                s.max,
                s.step
            ));
        }
        self.hardware.set(control, value)?;
        self.ready = self.ready.max(Instant::now() + self.pace.settle);
        let now = self.control(control)?.value;
        if now != value {
            return Err(Error::Protocol(format!(
                "{} was set to {value} and reads back {now}",
                control.name()
            ))
            .into());
        }
        Ok(())
    }

    fn settings(&mut self, describe: impl Fn(Setting) -> Value) -> Result<Value> {
        let mut all = serde_json::Map::new();
        for (control, name) in Control::ALL {
            if let Some(setting) = self.hardware.get(control)? {
                all.insert(name.to_ascii_lowercase(), describe(setting));
            }
        }
        Ok(Value::Object(all))
    }

    fn video(&self) -> String {
        self.hardware
            .running()
            .map_or("off".into(), |size| size.to_string())
    }

    fn run(&mut self, command: Command) -> Done<Reply> {
        let text = match command {
            Command::Model => "THB03".into(),
            Command::Name => self.hardware.name(),
            Command::Firmware => self.hardware.firmware(),
            Command::Serial => self.hardware.serial(),
            Command::Status => json!({
                "name": self.hardware.name(),
                "video": self.video(),
                "picture_size": self.size.to_string(),
                "picture": self.settings(|s| json!(s.value))?,
            })
            .to_string(),
            Command::Formats => {
                let mut all: BTreeMap<String, BTreeMap<Size, Vec<u32>>> = BTreeMap::new();
                for format in self.hardware.formats()? {
                    let sizes = all.entry(format.encoding).or_default();
                    sizes.entry(format.size).or_default().push(format.rate);
                }
                let mut described = serde_json::Map::new();
                for (encoding, sizes) in all {
                    let sizes: Vec<Value> = sizes
                        .into_iter()
                        .map(|(size, rates)| json!({ "size": size.to_string(), "frames_per_second": rates }))
                        .collect();
                    described.insert(encoding, json!(sizes));
                }
                Value::Object(described).to_string()
            }
            Command::Ranges => self
                .settings(|s| {
                    json!({
                        "value": s.value, "min": s.min, "max": s.max, "step": s.step, "default": s.default,
                    })
                })?
                .to_string(),
            Command::Picture => return Ok(Reply::Block(self.picture()?)),
            Command::Size => self.size.to_string().to_uppercase(),
            Command::Video => if self.hardware.running().is_some() {
                "ON"
            } else {
                "OFF"
            }
            .into(),
            Command::Get(control) => self.control(control)?.value.to_string(),
            Command::SetSize(size) => {
                self.set_size(size)?;
                return Ok(Reply::Nothing);
            }
            Command::SetVideo(on) => {
                self.set_video(on)?;
                return Ok(Reply::Nothing);
            }
            Command::Set(control, value) => {
                self.set(control, value)?;
                return Ok(Reply::Nothing);
            }
            Command::ResetPicture => {
                for (control, _) in Control::ALL {
                    if let Some(setting) = self.hardware.get(control)? {
                        self.set(control, setting.default)?;
                    }
                }
                return Ok(Reply::Nothing);
            }
        };
        Ok(Reply::Text(text))
    }
}

type Job = (Command, oneshot::Sender<Done<Reply>>);

pub struct Facade {
    /// Ends the stick's thread, and with it the video, when it is dropped.
    jobs: Option<mpsc::Sender<Job>>,
    ended: Option<oneshot::Receiver<()>>,
    reply: Option<Reply>,
    errors: VecDeque<(i32, String)>,
}

fn gone<E>(_: E) -> Error {
    Error::Transport("the connection to the capture stick has ended; reconnect it".into())
}

impl Facade {
    /// Open the stick on a thread of its own. The video stays off.
    pub async fn connect(
        open: impl FnOnce() -> Result<Box<dyn Hardware>> + Send + 'static,
        pace: Pace,
    ) -> Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (opened, result) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        std::thread::Builder::new()
            .name("hagibis-thb03".into())
            .spawn(move || {
                match open() {
                    Ok(hardware) => {
                        let mut stick = Stick::new(hardware, pace);
                        if opened.send(Ok(())).is_ok() {
                            for (command, done) in queue {
                                let _ = done.send(stick.run(command));
                            }
                        }
                    }
                    Err(e) => {
                        let _ = opened.send(Err(e));
                    }
                }
                let _ = end.send(());
            })
            .map_err(|e| Error::Transport(format!("cannot start a thread for the capture stick: {e}")))?;
        result.await.map_err(gone)??;
        Ok(Self {
            jobs: Some(jobs),
            ended: Some(ended),
            reply: None,
            errors: VecDeque::new(),
        })
    }

    async fn run(&self, command: Command) -> Result<Done<Reply>> {
        let (done, result) = oneshot::channel();
        let jobs = self.jobs.as_ref().ok_or_else(|| gone(()))?;
        jobs.send((command, done)).map_err(gone)?;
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
            return Err(Error::Unsupported(
                "expected one HAGiBiS THB03 query at a time".into(),
            ));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await? {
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

    /// Switch the video off and let go of the stick. The picture settings stay.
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
            ("SIZE 1920X1080", Command::SetSize(DEFAULT_SIZE)),
            ("VIDEO OFF", Command::SetVideo(false)),
            ("HUE?", Command::Get(Control::Hue)),
            ("CONTRAST 5", Command::Set(Control::Contrast, 5)),
            ("PICTURE:RESET", Command::ResetPicture),
        ] {
            assert_eq!(Command::parse(text), Ok(command), "{text}");
        }
        for bad in [
            "",
            " ",
            "?",
            "BOGUS",
            "SNAP",
            "snap?",
            "SNAP? 1",
            "VIDEO",
            "VIDEO 1",
            "SIZE 0X5",
            "SIZE 5",
            "HUE",
            "HUE 1 2",
            "HUE 1.5",
            "HUE -1",
            "HUE 10001",
            "PICTURE:RESET?",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_stick_that_does_not_open_says_why() {
        let open = || Err(Error::Transport("no HAGiBiS THB03 is plugged in".into()));
        let failed = Facade::connect(open, SIMULATED).await;
        assert!(failed.err().unwrap().to_string().contains("plugged in"));
    }
}

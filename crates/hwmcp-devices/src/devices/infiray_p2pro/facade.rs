//! The façade that lets a thermal camera be used with text messages like every
//! other instrument.
//!
//! The camera's calls block, and Windows ties them to one thread, so it lives on a
//! thread of its own that runs one request after the other.
//!
//! The façade's dialect; temperatures are in °C, and `x` and `y` count pixels from the top left corner:
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `NAME?`, `FW?`, `SERIAL?` | who it is |
//! | `STATUS?` | video and look of the pictures, as JSON |
//! | `MEAS:CENTER?`, `MEAS:MAX?`, `MEAS:MIN?`, `MEAS:MEAN?` | one temperature |
//! | `SUMMARY?` | all of these from one frame, and where the hottest and coldest points are, as JSON |
//! | `SPOT? <x> <y>` | the temperature there, a mean of 3 by 3 pixels |
//! | `AREA? <x> <y> <width> <height>` | like `SUMMARY?`, of a rectangle |
//! | `MAP? 32X24` | mean temperatures of a grid over the picture, as JSON |
//! | `SNAP?` | a picture in false colours, as a block |
//! | `PALETTE <name>`, `PALETTE?` | its colours |
//! | `RANGE <low> <high>`, `RANGE:AUTO`, `RANGE?` | the temperatures at their ends |
//! | `MARKS ON\|OFF`, `MARKS?` | crosses on the hottest and coldest points |
//! | `VIDEO ON\|OFF`, `VIDEO?` | keep the video on |

use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::Transport;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::hardware::{Hardware, HEIGHT, WIDTH};
use super::picture::{draw, Look, Palette};
use super::thermal::{Area, Point, Summary, Thermal};

/// How long after switching the video on a frame is used.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    pub start: Duration,
}

pub const REAL: Pace = Pace {
    start: Duration::from_millis(1000),
};
pub const SIMULATED: Pace = Pace {
    start: Duration::ZERO,
};

/// How long a frame may take.
const FRAME: Duration = Duration::from_secs(5);

const CENTER: Point = Point {
    x: WIDTH / 2,
    y: HEIGHT / 2,
};

/// What the ends of the colours may be set to; wider than the camera measures.
const COLDEST: f64 = -50.0;
const HOTTEST: f64 = 1000.0;
/// The least distance between them.
const LEAST_RANGE: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Center,
    Max,
    Min,
    Mean,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Name,
    Firmware,
    Serial,
    Status,
    Measure(Reading),
    Summary,
    Spot(Point),
    /// Left, top, width and height; whether they fit is checked when it runs.
    Area([usize; 4]),
    Map(usize, usize),
    Picture,
    Palette,
    SetPalette(Palette),
    Range,
    SetRange(Option<(f64, f64)>),
    Marks,
    SetMarks(bool),
    Video,
    SetVideo(bool),
}

/// Exactly `N` numbers with single spaces between them.
fn numbers<T: std::str::FromStr, const N: usize>(text: &str) -> Option<[T; N]> {
    let all: Option<Vec<T>> = text.split(' ').map(|word| word.parse().ok()).collect();
    all?.try_into().ok()
}

fn switch(text: &str) -> Option<bool> {
    match text {
        "ON" => Some(true),
        "OFF" => Some(false),
        _ => None,
    }
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let command = match text.split_once(' ') {
            Some((name, given)) => Self::with(name, given),
            None => Self::plain(text),
        };
        command.ok_or_else(|| format!("{text:?} is not in the InfiRay P2 Pro facade dialect"))
    }

    fn plain(text: &str) -> Option<Self> {
        Some(match text {
            "MODEL?" => Self::Model,
            "NAME?" => Self::Name,
            "FW?" => Self::Firmware,
            "SERIAL?" => Self::Serial,
            "STATUS?" => Self::Status,
            "MEAS:CENTER?" => Self::Measure(Reading::Center),
            "MEAS:MAX?" => Self::Measure(Reading::Max),
            "MEAS:MIN?" => Self::Measure(Reading::Min),
            "MEAS:MEAN?" => Self::Measure(Reading::Mean),
            "SUMMARY?" => Self::Summary,
            "SNAP?" => Self::Picture,
            "PALETTE?" => Self::Palette,
            "RANGE?" => Self::Range,
            "RANGE:AUTO" => Self::SetRange(None),
            "MARKS?" => Self::Marks,
            "VIDEO?" => Self::Video,
            _ => return None,
        })
    }

    fn with(name: &str, given: &str) -> Option<Self> {
        Some(match name {
            "SPOT?" => {
                let [x, y] = numbers(given)?;
                Self::Spot(Area::new(x, y, 1, 1)?.at)
            }
            "AREA?" => {
                let [x, y, width, height] = numbers(given)?;
                let valid = Area::new(x, y, 1, 1).is_some() && Area::new(0, 0, width, height).is_some();
                valid.then_some(Self::Area([x, y, width, height]))?
            }
            "MAP?" => match given {
                "16X12" => Self::Map(16, 12),
                "32X24" => Self::Map(32, 24),
                "64X48" => Self::Map(64, 48),
                _ => return None,
            },
            "PALETTE" => Self::SetPalette(Palette::named(given)?),
            "RANGE" => {
                let [low, high] = numbers::<f64, 2>(given)?;
                let valid = |t| (COLDEST..=HOTTEST).contains(t);
                (valid(&low) && valid(&high)).then_some(Self::SetRange(Some((low, high))))?
            }
            "MARKS" => Self::SetMarks(switch(given)?),
            "VIDEO" => Self::SetVideo(switch(given)?),
            _ => return None,
        })
    }
}

/// Why something was not done.
#[derive(Debug)]
enum Fault {
    /// The camera is fine and this is refused: goes to the error queue.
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

/// What a request gives back.
#[derive(Debug, PartialEq)]
enum Reply {
    Nothing,
    Text(String),
    Block(Vec<u8>),
}

/// A temperature with the digits it deserves: the camera counts in sixteenths of a degree.
fn rounded(t: f64) -> Value {
    json!((t * 100.0).round() / 100.0)
}

fn described(summary: &Summary) -> Value {
    json!({
        "max": rounded(summary.max),
        "max_at": { "x": summary.hottest.x, "y": summary.hottest.y },
        "min": rounded(summary.min),
        "min_at": { "x": summary.coldest.x, "y": summary.coldest.y },
        "mean": rounded(summary.mean),
        "unit": "C",
    })
}

fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.into()
}

struct Camera {
    hardware: Box<dyn Hardware>,
    pace: Pace,
    look: Look,
    /// When a frame is good enough to be used.
    ready: Instant,
}

impl Camera {
    fn new(hardware: Box<dyn Hardware>, pace: Pace) -> Self {
        Self {
            hardware,
            pace,
            look: Look {
                palette: Palette::Iron,
                range: None,
                marks: true,
            },
            ready: Instant::now(),
        }
    }

    fn start(&mut self) -> Result<()> {
        self.hardware.start()?;
        self.ready = Instant::now() + self.pace.start;
        Ok(())
    }

    fn set_video(&mut self, on: bool) -> Result<()> {
        match (on, self.hardware.running()) {
            (true, false) => self.start()?,
            (false, true) => self.hardware.stop(),
            _ => {}
        }
        Ok(())
    }

    /// What the camera sees now.
    fn look(&mut self) -> Result<Thermal> {
        let lent = !self.hardware.running();
        if lent {
            self.start()?;
        }
        let thermal = self.settled();
        if lent {
            self.hardware.stop();
        }
        thermal
    }

    fn settled(&mut self) -> Result<Thermal> {
        let missing = || Error::Timeout(FRAME.as_millis() as u64);
        let deadline = self.ready.max(Instant::now()) + FRAME;
        // Frames are taken in the meantime, so that a video that has stopped shows at once.
        loop {
            let frame = self.hardware.frame(FRAME)?.ok_or_else(missing)?;
            let thermal = Thermal::of(&frame)?;
            let now = Instant::now();
            match thermal {
                Some(thermal) if now >= self.ready => return Ok(thermal),
                _ if now >= deadline => return Err(missing()),
                _ => {}
            }
        }
    }

    fn summary(&mut self, area: Area) -> Result<String> {
        let thermal = self.look()?;
        let mut all = described(&thermal.summary(area));
        if area == Area::ALL {
            all["center"] = rounded(thermal.summary(Area::around(CENTER)).mean);
        }
        Ok(all.to_string())
    }

    fn range(&self) -> String {
        match self.look.range {
            Some((low, high)) => format!("{low} {high}"),
            None => "AUTO".into(),
        }
    }

    fn run(&mut self, command: Command) -> Done<Reply> {
        let text = match command {
            Command::Model => "P2 Pro".into(),
            Command::Name => self.hardware.name(),
            Command::Firmware => self.hardware.firmware(),
            Command::Serial => self.hardware.serial(),
            Command::Status => json!({
                "name": self.hardware.name(),
                "video": self.hardware.running(),
                "width": WIDTH,
                "height": HEIGHT,
                "palette": self.look.palette.name(),
                "range": self.look.range.map_or(json!("AUTO"), |(low, high)| json!([low, high])),
                "marks": self.look.marks,
            })
            .to_string(),
            Command::Measure(reading) => {
                let thermal = self.look()?;
                let t = match reading {
                    Reading::Center => thermal.summary(Area::around(CENTER)).mean,
                    Reading::Max => thermal.summary(Area::ALL).max,
                    Reading::Min => thermal.summary(Area::ALL).min,
                    Reading::Mean => thermal.summary(Area::ALL).mean,
                };
                format!("{t:.2}")
            }
            Command::Summary => self.summary(Area::ALL)?,
            Command::Area([x, y, width, height]) => match Area::new(x, y, width, height) {
                Some(area) => self.summary(area)?,
                None => {
                    return out_of_range(format!("the area ends outside the {WIDTH} by {HEIGHT} pixels"));
                }
            },
            Command::Spot(point) => format!("{:.2}", self.look()?.summary(Area::around(point)).mean),
            Command::Map(columns, rows) => {
                let tenth = |t: &f64| json!((t * 10.0).round() / 10.0);
                let grid = self.look()?.grid(columns, rows);
                let rows: Vec<Vec<Value>> = grid.iter().map(|row| row.iter().map(tenth).collect()).collect();
                json!({ "unit": "C", "pixels_per_cell": WIDTH / columns, "rows": rows }).to_string()
            }
            Command::Picture => {
                let thermal = self.look()?;
                return Ok(Reply::Block(draw(&thermal, self.look)));
            }
            Command::Palette => self.look.palette.name().into(),
            Command::Range => self.range(),
            Command::Marks => on_off(self.look.marks),
            Command::Video => on_off(self.hardware.running()),
            Command::SetPalette(palette) => {
                self.look.palette = palette;
                return Ok(Reply::Nothing);
            }
            Command::SetRange(range) => {
                if range.is_some_and(|(low, high)| high - low < LEAST_RANGE) {
                    return out_of_range(format!("high has to be at least {LEAST_RANGE} above low"));
                }
                self.look.range = range;
                return Ok(Reply::Nothing);
            }
            Command::SetMarks(on) => {
                self.look.marks = on;
                return Ok(Reply::Nothing);
            }
            Command::SetVideo(on) => {
                self.set_video(on)?;
                return Ok(Reply::Nothing);
            }
        };
        Ok(Reply::Text(text))
    }
}

type Job = (Command, oneshot::Sender<Done<Reply>>);

pub struct Facade {
    /// Ends the camera's thread, and with it the video, when it is dropped.
    jobs: Option<mpsc::Sender<Job>>,
    ended: Option<oneshot::Receiver<()>>,
    reply: Option<Reply>,
    errors: VecDeque<(i32, String)>,
}

fn gone<E>(_: E) -> Error {
    Error::Transport("the connection to the thermal camera has ended; reconnect it".into())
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
            .name("infiray-p2pro".into())
            .spawn(move || {
                match open() {
                    Ok(hardware) => {
                        let mut camera = Camera::new(hardware, pace);
                        if opened.send(Ok(())).is_ok() {
                            for (command, done) in queue {
                                let _ = done.send(camera.run(command));
                            }
                        }
                    }
                    Err(e) => {
                        let _ = opened.send(Err(e));
                    }
                }
                let _ = end.send(());
            })
            .map_err(|e| Error::Transport(format!("cannot start a thread for the thermal camera: {e}")))?;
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
                "expected one InfiRay P2 Pro query at a time".into(),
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

    /// Switch the video off and let go of the camera.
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
            ("SPOT? 255 191", Command::Spot(Point { x: 255, y: 191 })),
            ("AREA? 0 0 256 192", Command::Area([0, 0, 256, 192])),
            ("MAP? 32X24", Command::Map(32, 24)),
            ("RANGE -10 45.5", Command::SetRange(Some((-10.0, 45.5)))),
            ("RANGE:AUTO", Command::SetRange(None)),
            ("PALETTE WHITE_HOT", Command::SetPalette(Palette::WhiteHot)),
            ("VIDEO OFF", Command::SetVideo(false)),
        ] {
            assert_eq!(Command::parse(text), Ok(command), "{text}");
        }
        for bad in [
            "",
            " ",
            "?",
            "SNAP",
            "snap?",
            "SNAP? 1",
            "SPOT?",
            "SPOT? 1",
            "SPOT? 256 0",
            "SPOT? 0 192",
            "SPOT? 1 2 3",
            "SPOT? -1 0",
            "AREA? 0 0 0 1",
            "AREA? 0 0 257 1",
            "MAP? 256X192",
            "RANGE 1",
            "RANGE NAN 5",
            "RANGE 0 1001",
            "PALETTE",
            "PALETTE BLUE",
            "VIDEO 1",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_camera_that_does_not_open_says_why() {
        let open = || Err(Error::Transport("no InfiRay P2 Pro is plugged in".into()));
        let failed = Facade::connect(open, SIMULATED).await;
        assert!(failed.err().unwrap().to_string().contains("plugged in"));
    }

    /// Sends what it is told to, one frame after the other.
    struct Scripted(VecDeque<Vec<u8>>, bool);

    impl Hardware for Scripted {
        fn name(&mut self) -> String {
            String::new()
        }
        fn firmware(&mut self) -> String {
            String::new()
        }
        fn serial(&mut self) -> String {
            String::new()
        }
        fn start(&mut self) -> Result<()> {
            self.1 = true;
            Ok(())
        }
        fn stop(&mut self) {
            self.1 = false;
        }
        fn running(&self) -> bool {
            self.1
        }
        fn frame(&mut self, _patience: Duration) -> Result<Option<Vec<u8>>> {
            Ok(self.0.pop_front())
        }
    }

    #[test]
    fn waits_for_temperatures_and_switches_off_even_when_none_come() {
        use super::super::hardware::FRAME_BYTES;
        use super::super::thermal::tests::frame;
        let empty = vec![0; FRAME_BYTES];
        let frames = [empty.clone(), frame(|_, _| 19_008), empty];
        let mut camera = Camera::new(Box::new(Scripted(frames.into(), false)), SIMULATED);
        let reading = camera.run(Command::Measure(Reading::Center)).unwrap();
        assert_eq!(reading, Reply::Text("23.85".into()));
        assert!(!camera.hardware.running());
        let failed = camera.run(Command::Summary);
        assert!(matches!(failed, Err(Fault::Broken(Error::Timeout(_)))));
        assert!(!camera.hardware.running());
    }
}

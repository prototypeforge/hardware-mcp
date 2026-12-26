//! The façade that lets the meter be used with text messages like every other
//! instrument. It lives on a thread of its own, because its calls block.
//!
//! | Message | Meaning |
//! |---|---|
//! | `MODEL?`, `FW?`, `NAME?`, `ADDRESS?` | who it is; the name and address on Bluetooth |
//! | `STATUS?` | both displays and the state, as JSON |
//! | `MEAS:VOLTAGE_DC?` and so on | a fresh reading, if the meter is set to it |
//! | `FUNCTION?`, `FUNCTION <name>` | what it measures; press Select until it measures that |
//! | `RANGE:AUTO?`, `RANGE:AUTO ON\|OFF`, `RANGE:NEXT` | whether the meter chooses the range; the next one by hand |
//! | `HOLD?`, `HOLD ON\|OFF` | whether the display is frozen |

use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hwmcp_core::{Error, Result};
use hwmcp_transport::Transport;
use tokio::sync::oneshot;

use super::link::{Arrival, Key, Link, Press};
use super::meter::{decode, Function, Outcome, State, SERIES};

/// Why something was not done.
#[derive(Debug)]
enum Fault {
    /// The meter is fine and this is refused: goes to the error queue.
    Refused(i32, String),
    Broken(Error),
}

impl From<Error> for Fault {
    fn from(e: Error) -> Self {
        Self::Broken(e)
    }
}

type Done<T> = std::result::Result<T, Fault>;

fn refused<T>(why: impl Into<String>) -> Done<T> {
    Err(Fault::Refused(-221, format!("Settings conflict; {}", why.into())))
}

/// Frames come five times a second.
const FRAME: Duration = Duration::from_secs(3);
/// How long the effect of a key may take to show.
const EFFECT: Duration = Duration::from_millis(2500);
/// After a change of function or range the values were wrong for up to 1.4 s.
const STEADY: Duration = Duration::from_secs(2);
/// Longest wait for that. A value at the limit of two ranges can go back and forth.
const RESTLESS: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Model,
    Firmware,
    Name,
    Address,
    Status,
    Measure(Function),
    Function,
    SetFunction(Function),
    AutomaticRange,
    SetAutomaticRange(bool),
    NextRange,
    Hold,
    SetHold(bool),
}

impl Command {
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let command = match text {
            "MODEL?" => Some(Self::Model),
            "FW?" => Some(Self::Firmware),
            "NAME?" => Some(Self::Name),
            "ADDRESS?" => Some(Self::Address),
            "STATUS?" => Some(Self::Status),
            "FUNCTION?" => Some(Self::Function),
            "RANGE:AUTO?" => Some(Self::AutomaticRange),
            "RANGE:AUTO ON" => Some(Self::SetAutomaticRange(true)),
            "RANGE:AUTO OFF" => Some(Self::SetAutomaticRange(false)),
            "RANGE:NEXT" => Some(Self::NextRange),
            "HOLD?" => Some(Self::Hold),
            "HOLD ON" => Some(Self::SetHold(true)),
            "HOLD OFF" => Some(Self::SetHold(false)),
            _ => {
                let measure = text.strip_prefix("MEAS:").and_then(|t| t.strip_suffix('?'));
                let set = text.strip_prefix("FUNCTION ");
                measure
                    .and_then(Function::named)
                    .map(Self::Measure)
                    .or_else(|| set.and_then(Function::named).map(Self::SetFunction))
            }
        };
        command.ok_or_else(|| format!("{text:?} is not in the HANMATEK CO601 facade dialect"))
    }
}

fn on_off(on: bool) -> String {
    if on { "ON" } else { "OFF" }.into()
}

fn called(state: &State) -> &'static str {
    match &state.main {
        _ if state.oscilloscope => "OSCILLOSCOPE",
        Some(reading) => reading.function.name(),
        None => "UNKNOWN",
    }
}

struct Meter {
    link: Box<dyn Link>,
    firmware: String,
}

impl Meter {
    fn new(mut link: Box<dyn Link>) -> Result<Self> {
        let identity = link.identity()?;
        let &[series, _, a, b, c, ..] = identity.as_slice() else {
            return Err(Error::Protocol("the meter does not say what it is".into()));
        };
        if series != SERIES {
            return Err(Error::Protocol(format!(
                "this is a meter of series {series}, not a HANMATEK CO601 (series {SERIES})"
            )));
        }
        let firmware = format!("{a}.{b}.{c}");
        Ok(Self { link, firmware })
    }

    fn arrival(&mut self) -> Result<Arrival> {
        self.link.frame(FRAME)?.ok_or_else(|| {
            Error::Transport(
                "the meter has stopped sending; it may be off, out of reach, or have its Bluetooth off. \
                 Disconnect it and connect it again"
                    .into(),
            )
        })
    }

    /// What the meter says now. The values can still be wrong.
    fn state(&mut self) -> Result<State> {
        Ok(decode(&self.arrival()?.frame))
    }

    /// What it says once its values can be trusted, and whether it came to that.
    fn settled(&mut self) -> Result<(State, bool)> {
        let end = Instant::now() + RESTLESS;
        loop {
            let arrival = self.arrival()?;
            let settled = arrival.steady >= STEADY;
            if settled || Instant::now() >= end {
                return Ok((decode(&arrival.frame), settled));
            }
        }
    }

    /// The state in which keys do something.
    fn as_meter(&mut self) -> Done<State> {
        let state = self.state()?;
        Self::is_meter(state)
    }

    fn is_meter(state: State) -> Done<State> {
        if state.oscilloscope {
            return refused("the meter is in its oscilloscope mode, which sends no readings and takes no keys; switch it back on the meter");
        }
        Ok(state)
    }

    /// Press a key and wait until its effect shows.
    fn press(&mut self, key: Key, how: Press, shows: impl Fn(&State) -> bool) -> Done<Option<State>> {
        self.link.press(key, how)?;
        let end = Instant::now() + EFFECT;
        while Instant::now() < end {
            let state = self.state()?;
            if shows(&state) {
                return Ok(Some(state));
            }
        }
        Ok(None)
    }

    fn measure(&mut self, function: Function) -> Done<String> {
        let (state, settled) = self.settled()?;
        let state = Self::is_meter(state)?;
        if state.hold {
            return refused("the display is frozen; switch hold.enabled off for a fresh reading");
        }
        if !settled {
            return refused("the meter keeps changing its range; choose one with range.next");
        }
        if state.relative {
            return refused("the meter shows the difference to a reference; read status.all, or end the relative mode on the meter");
        }
        match state.reading(function).map(|reading| reading.outcome) {
            Some(Outcome::Number(value)) => Ok(format!("{value:e}")),
            // What instruments send for a value out of range.
            Some(Outcome::Overload) => Ok("9.9E37".into()),
            Some(Outcome::Unclear(status)) => refused(format!("the meter gives no number (status {status})")),
            None => refused(format!(
                "the meter is set to {}, not to {}; use function.select, or its Tab key",
                called(&state).to_ascii_lowercase(),
                function.name().to_ascii_lowercase()
            )),
        }
    }

    fn select(&mut self, wanted: Function) -> Done<()> {
        let mut state = self.as_meter()?;
        if state.hold {
            return refused("the display is frozen; switch hold.enabled off first");
        }
        let mut passed: Vec<String> = Vec::new();
        // Around once: the range can change by itself, so only the function tells.
        while !passed.contains(&called(&state).to_ascii_lowercase()) {
            if state.main.as_ref().is_some_and(|r| r.function == wanted) {
                return Ok(());
            }
            let before = called(&state);
            passed.push(before.to_ascii_lowercase());
            let Some(next) = self.press(Key::Select, Press::Short, |s| called(s) != before)? else {
                return refused("the meter did not react to its Select key");
            };
            state = next;
        }
        refused(format!(
            "{} is not among the functions Select goes through now ({}); choose the group with the Tab key on the meter",
            wanted.name().to_ascii_lowercase(),
            passed.join(", ")
        ))
    }

    /// Hold also takes the keys for the range, and hides who chooses it.
    fn before_range(&mut self) -> Done<State> {
        let state = self.as_meter()?;
        if state.hold {
            return refused("the display is frozen; switch hold.enabled off first");
        }
        Ok(state)
    }

    fn set_automatic_range(&mut self, on: bool) -> Done<()> {
        if self.before_range()?.automatic_range == on {
            return Ok(());
        }
        let how = if on { Press::Long } else { Press::Short };
        match self.press(Key::Range, how, |s| s.automatic_range == on)? {
            Some(_) => Ok(()),
            None => refused("nothing changed; this function may have a single range"),
        }
    }

    fn next_range(&mut self) -> Done<()> {
        let before = self.before_range()?;
        let changed = self.press(Key::Range, Press::Short, |s| {
            s.gear != before.gear || s.automatic_range != before.automatic_range
        })?;
        match changed {
            Some(_) => Ok(()),
            None => refused("nothing changed; this function may have a single range"),
        }
    }

    fn set_hold(&mut self, on: bool) -> Done<()> {
        if self.as_meter()?.hold == on {
            return Ok(());
        }
        if on {
            // Right after a change it would freeze a wrong value.
            self.settled()?;
        }
        match self.press(Key::Hold, Press::Short, |s| s.hold == on)? {
            Some(_) => Ok(()),
            None => refused("the meter did not react to its Hold key"),
        }
    }

    /// The answer, or nothing for a command that has none.
    fn run(&mut self, command: Command) -> Done<Option<String>> {
        Ok(Some(match command {
            Command::Model => "CO601".into(),
            Command::Firmware => self.firmware.clone(),
            Command::Name => self.link.name(),
            Command::Address => self.link.address(),
            Command::Status => {
                let (state, settled) = self.settled()?;
                let mut all = state.describe();
                all["settled"] = settled.into();
                all.to_string()
            }
            Command::Measure(function) => self.measure(function)?,
            Command::Function => called(&self.state()?).into(),
            Command::AutomaticRange => on_off(self.before_range()?.automatic_range),
            Command::Hold => on_off(self.as_meter()?.hold),
            Command::SetFunction(function) => {
                self.select(function)?;
                return Ok(None);
            }
            Command::SetAutomaticRange(on) => {
                self.set_automatic_range(on)?;
                return Ok(None);
            }
            Command::NextRange => {
                self.next_range()?;
                return Ok(None);
            }
            Command::SetHold(on) => {
                self.set_hold(on)?;
                return Ok(None);
            }
        }))
    }
}

type Job = (Command, oneshot::Sender<Done<Option<String>>>);

pub struct Facade {
    /// Ends the meter's thread, and with it the connection, when it is dropped.
    jobs: Option<mpsc::Sender<Job>>,
    ended: Option<oneshot::Receiver<()>>,
    reply: Option<String>,
    errors: VecDeque<(i32, String)>,
}

fn gone<E>(_: E) -> Error {
    Error::Transport("the connection to the CO601 has ended; reconnect it".into())
}

impl Facade {
    pub async fn connect(open: impl FnOnce() -> Result<Box<dyn Link>> + Send + 'static) -> Result<Self> {
        let (jobs, queue) = mpsc::channel::<Job>();
        let (opened, result) = oneshot::channel();
        let (end, ended) = oneshot::channel();
        std::thread::Builder::new()
            .name("hanmatek-co601".into())
            .spawn(move || {
                match open().and_then(Meter::new) {
                    Ok(mut meter) => {
                        if opened.send(Ok(())).is_ok() {
                            for (command, done) in queue {
                                let _ = done.send(meter.run(command));
                            }
                        }
                    }
                    Err(e) => {
                        let _ = opened.send(Err(e));
                    }
                }
                let _ = end.send(());
            })
            .map_err(|e| Error::Transport(format!("cannot start a thread for the CO601: {e}")))?;
        result.await.map_err(gone)??;
        Ok(Self {
            jobs: Some(jobs),
            ended: Some(ended),
            reply: None,
            errors: VecDeque::new(),
        })
    }

    async fn run(&self, command: Command) -> Result<Done<Option<String>>> {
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
            self.reply = Some(match self.errors.pop_front() {
                Some((code, why)) => format!("{code},\"{}\"", why.replace('"', "'")),
                None => "0,\"No error\"".into(),
            });
            return Ok(());
        }
        if self.reply.is_some() {
            return Err(Error::Unsupported("expected one CO601 query at a time".into()));
        }
        let command = Command::parse(text).map_err(Error::Unsupported)?;
        match self.run(command).await? {
            Ok(reply) => self.reply = reply,
            Err(Fault::Refused(code, why)) => self.errors.push_back((code, why)),
            Err(Fault::Broken(e)) => return Err(e),
        }
        Ok(())
    }

    async fn read_message(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let reply = self.reply.take().map(String::into_bytes);
        reply.ok_or(Error::Timeout(timeout.as_millis() as u64))
    }

    async fn read_block(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
        Err(Error::Unsupported("the CO601 sends no blocks".into()))
    }

    /// Let go of the meter. It stays as it is set.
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
            ("MEAS:CURRENT_AC?", Command::Measure(Function::AcCurrent)),
            ("FUNCTION DIODE", Command::SetFunction(Function::Diode)),
            ("HOLD OFF", Command::SetHold(false)),
        ] {
            assert_eq!(Command::parse(text), Ok(command), "{text}");
        }
        for bad in [
            "",
            "MEAS:?",
            "MEAS:DIODE",
            "FUNCTION",
            "FUNCTION X",
            "HOLD",
            "hold?",
            "RANGE:NEXT 1",
        ] {
            assert!(Command::parse(bad).is_err(), "{bad:?}");
        }
    }

    /// Two functions, and a range that changes with every frame.
    #[derive(Default)]
    struct Restless {
        frames: u32,
        presses: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl Link for Restless {
        fn name(&mut self) -> String {
            String::new()
        }
        fn address(&mut self) -> String {
            String::new()
        }
        fn identity(&mut self) -> Result<Vec<u8>> {
            Ok(vec![SERIES, 0, 1, 1, 1])
        }
        fn frame(&mut self, _patience: Duration) -> Result<Option<Arrival>> {
            self.frames += 1;
            let function = self.presses.load(std::sync::atomic::Ordering::Relaxed) % 2;
            let mut frame = [0; super::super::link::FRAME];
            frame[..2].copy_from_slice(&((function << 6 | 4 << 3 | (self.frames % 4)) as u16).to_le_bytes());
            let steady = Duration::MAX;
            Ok(Some(Arrival { frame, steady }))
        }
        fn press(&mut self, _key: Key, _how: Press) -> Result<()> {
            self.presses.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        }
    }

    #[test]
    fn looks_for_a_function_only_once_around() {
        let link = Restless::default();
        let presses = link.presses.clone();
        let mut meter = Meter::new(Box::new(link)).unwrap();
        let Err(Fault::Refused(_, why)) = meter.select(Function::Diode) else {
            panic!("there is no diode test")
        };
        assert!(why.contains("(voltage_dc, voltage_ac)"), "{why}");
        // Back where it began.
        assert_eq!(presses.load(std::sync::atomic::Ordering::Relaxed), 2);
        assert!(meter.select(Function::AcVoltage).is_ok());
    }
}

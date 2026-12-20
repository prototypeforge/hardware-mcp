//! What happened on the bench, for frontends that watch rather than ask:
//! devices coming and going, and every operation with its outcome.
//!
//! Events are kept in a short history so a view that opens late still has
//! something to show, and broadcast to whoever is subscribed.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::DeviceInfo;

/// How many past events are kept for late subscribers.
pub const HISTORY: usize = 200;
/// Longest outcome text kept in an event; replies can be megabytes.
const SUMMARY_LIMIT: usize = 240;

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    /// Counts up from 1 without gaps, so a subscriber can tell what it missed.
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub time_ms: u64,
    /// Alias of the device the event is about.
    pub device: String,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EventKind {
    Connected {
        info: Box<DeviceInfo>,
    },
    Disconnected,
    Operation {
        /// `measure`, `invoke`, `capture`, `screenshot`, `sweep`, `raw` or `restore`.
        op: &'static str,
        /// What was asked, e.g. `{"quantity": "voltage_dc"}`.
        request: Value,
        ok: bool,
        /// The policy refused it; nothing was sent to the instrument.
        denied: bool,
        /// The result in a few words, or the error message.
        summary: String,
        duration_ms: u64,
    },
}

pub(crate) struct Bus {
    history: Mutex<(u64, VecDeque<Event>)>,
    live: broadcast::Sender<Event>,
}

impl Default for Bus {
    fn default() -> Self {
        Self {
            history: Mutex::default(),
            live: broadcast::channel(HISTORY).0,
        }
    }
}

impl Bus {
    pub(crate) fn publish(&self, device: &str, kind: EventKind) {
        let mut history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        history.0 += 1;
        let event = Event {
            seq: history.0,
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            device: device.to_string(),
            kind,
        };
        if history.1.len() == HISTORY {
            history.1.pop_front();
        }
        history.1.push_back(event.clone());
        // Sent while the history is locked, so `subscribe` sees each event exactly once.
        let _ = self.live.send(event);
    }

    /// The recent history, and a receiver for everything after it.
    pub(crate) fn subscribe(&self) -> (Vec<Event>, broadcast::Receiver<Event>) {
        let history = self.history.lock().unwrap_or_else(|e| e.into_inner());
        (history.1.iter().cloned().collect(), self.live.subscribe())
    }
}

/// Shorten an outcome for display, on a character boundary.
pub(crate) fn shorten(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(SUMMARY_LIMIT) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_is_bounded_and_numbered_without_gaps() {
        let bus = Bus::default();
        for _ in 0..HISTORY + 5 {
            bus.publish("dmm", EventKind::Disconnected);
        }
        let (history, _) = bus.subscribe();
        assert_eq!(history.len(), HISTORY);
        assert_eq!(history[0].seq, 6);
        assert_eq!(history.last().unwrap().seq, HISTORY as u64 + 5);
    }

    #[tokio::test]
    async fn a_subscriber_gets_each_event_once_across_history_and_live() {
        let bus = Bus::default();
        bus.publish("a", EventKind::Disconnected);
        let (history, mut live) = bus.subscribe();
        bus.publish("b", EventKind::Disconnected);
        assert_eq!(history.iter().map(|e| e.seq).collect::<Vec<_>>(), [1]);
        let next = live.recv().await.unwrap();
        assert_eq!((next.seq, next.device.as_str()), (2, "b"));
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn long_outcomes_are_shortened_on_a_character_boundary() {
        assert_eq!(shorten("  3.3 V \n"), "3.3 V");
        let long = "é".repeat(1000);
        let short = shorten(&long);
        assert_eq!(short.chars().count(), SUMMARY_LIMIT + 1);
        assert!(short.ends_with('…'));
    }

    #[test]
    fn events_serialize_flat_with_a_kind_tag() {
        let event = Event {
            seq: 1,
            time_ms: 2,
            device: "dmm".into(),
            kind: EventKind::Operation {
                op: "measure",
                request: serde_json::json!({"quantity": "voltage_dc"}),
                ok: true,
                denied: false,
                summary: "3.3 V".into(),
                duration_ms: 4,
            },
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["kind"], "operation");
        assert_eq!(json["op"], "measure");
        assert_eq!(json["device"], "dmm");
    }
}

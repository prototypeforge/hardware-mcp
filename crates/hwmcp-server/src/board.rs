//! The virtual bench: a canvas in the browser where the operator places the
//! values connected instruments offer, and watches them.
//!
//! | Path                 | What                                                      |
//! |----------------------|-----------------------------------------------------------|
//! | `/bench`             | the page                                                  |
//! | `/api/bench/values`  | what each connected device offers                         |
//! | `/api/bench/read`    | one value, read from the instrument                       |
//! | `/api/bench/layout`  | the saved canvas: `GET` reads it, `PUT` replaces it       |
//!
//! Only values a driver marks `dashboard` can be read here: its maintainer has
//! said they are safe to read again and again. Nothing here can set anything.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use hwmcp_core::Error;
use hwmcp_session::{SessionManager, Watched};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The file the canvas is saved in, next to the saved devices.
const LAYOUT_FILE: &str = "virtual-bench.json";
/// The largest canvas that is saved.
const MAX_TILES: usize = 200;
pub const MAX_LAYOUT_BYTES: usize = 256 * 1024;
/// However many pages ask, one value is read from its instrument at most this often.
const SHORTEST_PERIOD: Duration = Duration::from_millis(200);
/// How many distinct values are remembered between reads.
const REMEMBERED: usize = 1024;
/// The rates a tile can be read at.
const PERIODS_MS: [u32; 5] = [500, 1000, 2000, 5000, 10000];
/// The canvas is a grid this many cells wide.
const COLUMNS: u32 = 24;
const MAX_ROW: u32 = 500;
/// The shortest and the longest time a tile's chart shows, in seconds.
const SPAN_S: (u32, u32) = (10, 3600);

type Key = (String, String, Option<u32>);
type Latest = Arc<tokio::sync::Mutex<Option<(Instant, Watched)>>>;

pub struct Board {
    manager: Arc<SessionManager>,
    dir: PathBuf,
    latest: Mutex<HashMap<Key, Latest>>,
    /// One save at a time.
    saving: tokio::sync::Mutex<()>,
}

/// One value placed on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    /// The device's name on the bench (its alias).
    pub device: String,
    /// The value's id, as `/api/bench/values` lists it.
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<u32>,
    /// The operator's own name for the tile; empty shows the value's name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub title: String,
    /// Position and size in grid cells.
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    #[serde(default = "default_period")]
    pub period_ms: u32,
    /// How many seconds the chart shows; absent leaves it to the page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_s: Option<u32>,
    /// The ends of the chart's value axis, in the value's unit; absent fits the readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub low: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub high: Option<f64>,
}

fn default_period() -> u32 {
    1000
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    #[serde(default)]
    pub tiles: Vec<Tile>,
}

impl Layout {
    /// The layout as it is stored: within the canvas, with text that fits.
    fn checked(mut self) -> Result<Self, String> {
        if self.tiles.len() > MAX_TILES {
            return Err(format!("a bench holds at most {MAX_TILES} values"));
        }
        for tile in &mut self.tiles {
            let plain = |text: &str, limit: usize| {
                text.chars().count() <= limit && !text.chars().any(char::is_control)
            };
            if tile.device.is_empty() || !plain(&tile.device, 64) {
                return Err("a tile names its device in at most 64 characters".into());
            }
            if tile.value.is_empty() || !plain(&tile.value, 128) {
                return Err("a tile names its value in at most 128 characters".into());
            }
            if !plain(&tile.title, 80) {
                return Err("a tile's title is at most 80 characters".into());
            }
            if !PERIODS_MS.contains(&tile.period_ms) {
                return Err(format!("a tile is read every {PERIODS_MS:?} ms"));
            }
            match (tile.low, tile.high) {
                (None, None) => {}
                (Some(low), Some(high)) if low < high && (high - low).is_finite() => {}
                _ => return Err("a tile's value axis runs from low to a greater high".into()),
            }
            tile.span_s = tile.span_s.map(|s| s.clamp(SPAN_S.0, SPAN_S.1));
            tile.w = tile.w.clamp(2, COLUMNS);
            tile.h = tile.h.clamp(2, 12);
            tile.x = tile.x.min(COLUMNS - tile.w);
            tile.y = tile.y.min(MAX_ROW);
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
pub struct ReadQuery {
    device: String,
    value: String,
    channel: Option<u32>,
}

impl Board {
    pub fn new(manager: Arc<SessionManager>, dir: PathBuf) -> Self {
        Self {
            manager,
            dir,
            latest: Mutex::new(HashMap::new()),
            saving: tokio::sync::Mutex::new(()),
        }
    }

    /// What each connected device offers, devices without dashboard values included,
    /// so the page can say why a device has nothing to place.
    async fn values(&self) -> Value {
        let mut devices = Vec::new();
        for device in self.manager.devices().await {
            let Ok(values) = self.manager.dashboard(&device.alias).await else {
                continue;
            };
            devices.push(json!({
                "alias": device.alias,
                "name": format!("{} {}", device.identity.manufacturer, device.identity.model).trim(),
                "driver": device.driver,
                "values": values,
            }));
        }
        json!({ "devices": devices, "periods_ms": PERIODS_MS, "columns": COLUMNS })
    }

    /// Read one value, or hand out the reading just taken for another viewer.
    async fn read(&self, query: &ReadQuery) -> hwmcp_core::Result<(Watched, Duration)> {
        let key = (query.device.clone(), query.value.clone(), query.channel);
        let slot = {
            let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
            if latest.len() >= REMEMBERED && !latest.contains_key(&key) {
                latest.clear();
            }
            Arc::clone(latest.entry(key).or_default())
        };
        // Viewers of the same value wait for one read instead of each starting their own.
        let mut slot = slot.lock().await;
        if let Some((at, watched)) = slot.as_ref() {
            if at.elapsed() < SHORTEST_PERIOD {
                return Ok((watched.clone(), at.elapsed()));
            }
        }
        match self
            .manager
            .watch(&query.device, &query.value, query.channel)
            .await
        {
            Ok(watched) => {
                *slot = Some((Instant::now(), watched.clone()));
                Ok((watched, Duration::ZERO))
            }
            Err(e) => {
                *slot = None;
                Err(e)
            }
        }
    }

    fn load(&self) -> Layout {
        // A missing, oversized or damaged file is an empty bench, not an error page.
        match crate::store::read_plain(&self.dir, LAYOUT_FILE, MAX_LAYOUT_BYTES as u64) {
            Ok(Ok(bytes)) => serde_json::from_slice::<Layout>(&bytes)
                .ok()
                .and_then(|layout| layout.checked().ok())
                .unwrap_or_default(),
            _ => Layout::default(),
        }
    }

    async fn save(&self, layout: Layout) -> Result<Layout, (StatusCode, String)> {
        let layout = layout
            .checked()
            .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
        let text = serde_json::to_vec_pretty(&layout).expect("a layout is plain data");
        let _one = self.saving.lock().await;
        crate::store::write_private(&self.dir, LAYOUT_FILE, &text).map_err(|e| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("cannot save the bench in {}: {e}", self.dir.display()),
            )
        })?;
        Ok(layout)
    }
}

fn refused(status: StatusCode, why: impl std::fmt::Display) -> Response {
    (status, Json(json!({ "error": why.to_string() }))).into_response()
}

pub async fn values(State(board): State<Arc<Board>>) -> Json<Value> {
    Json(board.values().await)
}

pub async fn read(State(board): State<Arc<Board>>, Query(query): Query<ReadQuery>) -> Response {
    match board.read(&query).await {
        Ok((watched, age)) => Json(json!({
            "value": watched.value,
            "unit": watched.unit,
            "overload": watched.overload,
            "age_ms": age.as_millis() as u64,
        }))
        .into_response(),
        // The page keeps a tile whose device is away, and shows it as such.
        Err(e @ Error::NotFound(_)) => refused(StatusCode::NOT_FOUND, e),
        Err(e @ Error::Unsupported(_)) => refused(StatusCode::UNPROCESSABLE_ENTITY, e),
        Err(e @ Error::PolicyDenied(_)) => refused(StatusCode::FORBIDDEN, e),
        Err(e @ Error::Timeout(_)) => refused(StatusCode::GATEWAY_TIMEOUT, e),
        Err(e) => refused(StatusCode::BAD_GATEWAY, e),
    }
}

pub async fn layout(State(board): State<Arc<Board>>) -> Json<Layout> {
    Json(board.load())
}

pub async fn save(State(board): State<Arc<Board>>, Json(layout): Json<Layout>) -> Response {
    match board.save(layout).await {
        Ok(saved) => Json(saved).into_response(),
        Err((status, why)) => refused(status, why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile() -> Tile {
        Tile {
            device: "psu".into(),
            value: "measure:voltage_dc".into(),
            channel: None,
            title: String::new(),
            x: 0,
            y: 0,
            w: 4,
            h: 3,
            period_ms: 1000,
            span_s: None,
            low: None,
            high: None,
        }
    }

    #[test]
    fn the_axes_of_a_chart_are_kept_and_checked() {
        let with = |span_s, low, high| {
            let tile = Tile {
                span_s,
                low,
                high,
                ..tile()
            };
            Layout { tiles: vec![tile] }.checked()
        };
        let kept = with(Some(900), Some(-0.5), Some(5.0)).unwrap();
        let t = &kept.tiles[0];
        assert_eq!((t.span_s, t.low, t.high), (Some(900), Some(-0.5), Some(5.0)));
        assert_eq!(with(Some(1), None, None).unwrap().tiles[0].span_s, Some(10));
        assert_eq!(
            with(Some(u32::MAX), None, None).unwrap().tiles[0].span_s,
            Some(3600)
        );
        for (low, high) in [
            (Some(1.0), None),
            (None, Some(1.0)),
            (Some(1.0), Some(1.0)),
            (Some(2.0), Some(1.0)),
            (Some(f64::NAN), Some(1.0)),
            (Some(f64::MIN), Some(f64::MAX)),
        ] {
            assert!(with(None, low, high).is_err(), "{low:?} {high:?}");
        }
        // A layout saved before charts had axes reads as before and is written as before.
        let stored = serde_json::to_string(&with(None, None, None).unwrap()).unwrap();
        assert!(!stored.contains("span_s") && !stored.contains("low"), "{stored}");
    }

    #[test]
    fn a_layout_is_kept_within_the_canvas() {
        let far = Tile {
            x: 900,
            y: 9000,
            w: 99,
            h: 0,
            ..tile()
        };
        let kept = Layout { tiles: vec![far] }.checked().unwrap();
        let t = &kept.tiles[0];
        assert_eq!((t.w, t.h), (COLUMNS, 2));
        assert_eq!((t.x, t.y), (0, MAX_ROW));
    }

    #[test]
    fn a_layout_with_text_that_does_not_fit_is_refused() {
        let cases = [
            Tile {
                device: String::new(),
                ..tile()
            },
            Tile {
                device: "d".repeat(65),
                ..tile()
            },
            Tile {
                value: "v\n".into(),
                ..tile()
            },
            Tile {
                title: "t".repeat(81),
                ..tile()
            },
            Tile {
                period_ms: 1,
                ..tile()
            },
        ];
        for bad in cases {
            assert!(
                Layout {
                    tiles: vec![bad.clone()]
                }
                .checked()
                .is_err(),
                "{bad:?}"
            );
        }
        assert!(Layout {
            tiles: vec![tile(); MAX_TILES + 1]
        }
        .checked()
        .is_err());
        assert!(Layout {
            tiles: vec![tile(); MAX_TILES]
        }
        .checked()
        .is_ok());
    }

    #[test]
    fn unknown_fields_of_a_saved_layout_are_dropped() {
        let given = r#"{"tiles":[{"device":"psu","value":"measure:power","x":1,"y":2,"w":4,"h":3,"extra":"<script>"}],"more":1}"#;
        let layout: Layout = serde_json::from_str(given).unwrap();
        let stored = serde_json::to_string(&layout.checked().unwrap()).unwrap();
        assert!(!stored.contains("extra") && !stored.contains("more"), "{stored}");
        assert!(stored.contains(r#""period_ms":1000"#), "{stored}");
    }
}

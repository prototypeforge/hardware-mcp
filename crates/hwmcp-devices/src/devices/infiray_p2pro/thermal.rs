//! Temperatures out of a frame.

use hwmcp_core::{Error, Result};

use super::hardware::{FRAME_BYTES, HEIGHT, WIDTH};

/// A point of the picture, from its top left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Point {
    pub x: usize,
    pub y: usize,
}

/// A rectangle inside the picture, at least one pixel large.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub at: Point,
    pub width: usize,
    pub height: usize,
}

impl Area {
    pub const ALL: Area = Area {
        at: Point { x: 0, y: 0 },
        width: WIDTH,
        height: HEIGHT,
    };

    pub fn new(x: usize, y: usize, width: usize, height: usize) -> Option<Self> {
        let fits = |start: usize, length: usize, all| length > 0 && start < all && length <= all - start;
        (fits(x, width, WIDTH) && fits(y, height, HEIGHT)).then_some(Self {
            at: Point { x, y },
            width,
            height,
        })
    }

    /// The pixel and those next to it. A single one is noisier.
    pub fn around(point: Point) -> Self {
        let (left, top) = (point.x.saturating_sub(1), point.y.saturating_sub(1));
        Self {
            at: Point { x: left, y: top },
            width: (point.x + 2).min(WIDTH) - left,
            height: (point.y + 2).min(HEIGHT) - top,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Summary {
    pub min: f64,
    pub coldest: Point,
    pub max: f64,
    pub hottest: Point,
    pub mean: f64,
}

/// What every pixel saw, in sixty-fourths of a kelvin.
pub struct Thermal(Vec<u16>);

fn celsius(raw: f64) -> f64 {
    raw / 64.0 - 273.15
}

impl Thermal {
    /// `None` while the camera sends no temperatures yet.
    pub fn of(frame: &[u8]) -> Result<Option<Self>> {
        if frame.len() != FRAME_BYTES {
            return Err(Error::Protocol(format!(
                "a frame of {} bytes instead of {FRAME_BYTES}",
                frame.len()
            )));
        }
        let (words, _) = frame[FRAME_BYTES / 2..].as_chunks::<2>();
        let raw: Vec<u16> = words.iter().map(|w| u16::from_le_bytes(*w)).collect();
        Ok((!raw.contains(&0)).then_some(Self(raw)))
    }

    /// In °C.
    pub fn at(&self, point: Point) -> f64 {
        celsius(self.0[point.y * WIDTH + point.x].into())
    }

    pub fn summary(&self, area: Area) -> Summary {
        let (mut coldest, mut hottest, mut sum) = (area.at, area.at, 0.0);
        let raw = |p: Point| self.0[p.y * WIDTH + p.x];
        for y in area.at.y..area.at.y + area.height {
            for x in area.at.x..area.at.x + area.width {
                let here = Point { x, y };
                if raw(here) < raw(coldest) {
                    coldest = here;
                }
                if raw(here) > raw(hottest) {
                    hottest = here;
                }
                sum += f64::from(raw(here));
            }
        }
        Summary {
            min: self.at(coldest),
            coldest,
            max: self.at(hottest),
            hottest,
            mean: celsius(sum / (area.width * area.height) as f64),
        }
    }

    /// Mean temperatures of a grid laid over the picture, row by row. The sides have to divide the picture's.
    pub fn grid(&self, columns: usize, rows: usize) -> Vec<Vec<f64>> {
        let (width, height) = (WIDTH / columns, HEIGHT / rows);
        let cell = |x, y| {
            self.summary(Area {
                at: Point {
                    x: x * width,
                    y: y * height,
                },
                width,
                height,
            })
            .mean
        };
        (0..rows)
            .map(|y| (0..columns).map(|x| cell(x, y)).collect())
            .collect()
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A frame whose temperatures are `raw(x, y)`.
    pub fn frame(raw: impl Fn(usize, usize) -> u16) -> Vec<u8> {
        let mut frame = vec![0x80; FRAME_BYTES / 2];
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                frame.extend(raw(x, y).to_le_bytes());
            }
        }
        frame
    }

    #[test]
    fn reads_the_lower_half_as_sixty_fourths_of_a_kelvin() {
        // 19008 is a word a real camera sent, of a ceiling.
        let thermal = Thermal::of(&frame(|x, y| match (x, y) {
            (255, 0) => 20_000,
            (0, 191) => 18_000,
            _ => 19_008,
        }))
        .unwrap()
        .unwrap();
        assert!((thermal.at(Point { x: 5, y: 5 }) - 23.85).abs() < 1e-9);
        let all = thermal.summary(Area::ALL);
        assert_eq!(all.hottest, Point { x: 255, y: 0 });
        assert_eq!(all.coldest, Point { x: 0, y: 191 });
        assert!((all.max - 39.35).abs() < 1e-9 && (all.min - 8.1).abs() < 1e-9);
        let part = thermal.summary(Area::new(10, 10, 20, 20).unwrap());
        assert!((part.mean - 23.85).abs() < 1e-9 && part.min == part.max);
    }

    #[test]
    fn a_grid_is_rows_of_means() {
        let thermal = Thermal::of(&frame(|x, y| 19_000 + if x < 16 && y < 16 { 640 } else { 0 }))
            .unwrap()
            .unwrap();
        let grid = thermal.grid(16, 12);
        assert_eq!((grid.len(), grid[0].len()), (12, 16));
        assert!((grid[0][0] - grid[0][1] - 10.0).abs() < 1e-9);
        assert_eq!(grid[1][0], grid[11][15]);
    }

    #[test]
    fn frames_without_temperatures() {
        assert!(Thermal::of(&[0; 100]).is_err());
        assert!(Thermal::of(&[0; FRAME_BYTES]).unwrap().is_none());
    }

    #[test]
    fn areas_stay_inside() {
        assert!(Area::new(0, 0, 256, 192).is_some());
        for (x, y, w, h) in [(0, 0, 0, 1), (256, 0, 1, 1), (1, 0, 256, 1), (0, 191, 1, 2)] {
            assert!(Area::new(x, y, w, h).is_none());
        }
        assert_eq!(
            Area::around(Point { x: 0, y: 191 }),
            Area::new(0, 190, 2, 2).unwrap()
        );
        assert_eq!(Area::around(Point { x: 9, y: 9 }), Area::new(8, 8, 3, 3).unwrap());
    }
}

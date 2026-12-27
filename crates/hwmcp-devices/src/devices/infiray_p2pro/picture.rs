//! A picture of the temperatures: false colours, a scale beside them, and marks on the
//! hottest and the coldest point.

use super::hardware::{HEIGHT, WIDTH};
use super::thermal::{Area, Point, Thermal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Palette {
    Iron,
    Rainbow,
    WhiteHot,
    BlackHot,
}

impl Palette {
    pub const ALL: [(Palette, &'static str); 4] = [
        (Palette::Iron, "IRON"),
        (Palette::Rainbow, "RAINBOW"),
        (Palette::WhiteHot, "WHITE_HOT"),
        (Palette::BlackHot, "BLACK_HOT"),
    ];

    pub fn name(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(p, _)| *p == self)
            .map_or("", |(_, name)| name)
    }

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.iter().find(|(_, n)| *n == name).map(|(p, _)| *p)
    }

    /// Colours at even distances, from cold to hot.
    fn stops(self) -> &'static [[u8; 3]] {
        match self {
            Self::Iron => &[
                [0, 0, 20],
                [70, 0, 130],
                [180, 20, 130],
                [235, 90, 30],
                [255, 180, 20],
                [255, 255, 220],
            ],
            Self::Rainbow => &[
                [0, 0, 130],
                [0, 90, 255],
                [0, 210, 210],
                [40, 200, 40],
                [250, 230, 0],
                [230, 20, 0],
            ],
            Self::WhiteHot => &[[0, 0, 0], [255, 255, 255]],
            Self::BlackHot => &[[255, 255, 255], [0, 0, 0]],
        }
    }

    /// `part` from 0 for cold to 1 for hot.
    fn colour(self, part: f64) -> [u8; 3] {
        let stops = self.stops();
        let place = part * (stops.len() - 1) as f64;
        let low = (place as usize).min(stops.len() - 2);
        let share = place - low as f64;
        std::array::from_fn(|i| {
            let (from, to) = (f64::from(stops[low][i]), f64::from(stops[low + 1][i]));
            (from + (to - from) * share).round() as u8
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Look {
    pub palette: Palette,
    /// The temperatures at the ends of the colours; without it, those of the picture.
    pub range: Option<(f64, f64)>,
    pub marks: bool,
}

/// Colours 0 to 253 are temperatures.
const COLOURS: usize = 254;
const BLACK: u8 = 254;
const WHITE: u8 = 255;

/// Pixels of the picture for one of the sensor.
const ZOOM: usize = 3;
/// Beside the temperatures: the scale and its figures.
const SIDE: usize = 112;
/// Smaller differences are mostly noise; colours do not spread further than this.
const LEAST_SPAN: f64 = 1.0;

struct Canvas {
    width: usize,
    height: usize,
    pixels: Vec<u8>,
}

impl Canvas {
    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: u8) {
        for row in y..(y + height).min(self.height) {
            let start = row * self.width;
            self.pixels[start + x.min(self.width)..start + (x + width).min(self.width)].fill(colour);
        }
    }

    fn text(&mut self, x: usize, y: usize, text: &str) {
        const DOT: usize = 2;
        for (at, letter) in text.chars().enumerate() {
            for (row, bits) in glyph(letter).iter().enumerate() {
                for column in (0..5).filter(|c| bits & (0x10 >> c) != 0) {
                    let left = x + (at * 6 + column) * DOT;
                    self.fill(left, y + row * DOT, DOT, DOT, WHITE);
                }
            }
        }
    }

    /// A white mark with a black edge around a pixel of the sensor: an upright cross or a slanted one.
    fn mark(&mut self, point: Point, upright: bool) {
        let (x, y) = (
            (point.x * ZOOM + ZOOM / 2) as isize,
            (point.y * ZOOM + ZOOM / 2) as isize,
        );
        for (around, colour) in [(1, BLACK), (0, WHITE)] {
            // The middle stays free, to show the pixel itself.
            for step in (-10..=10).filter(|s: &isize| s.abs() > 3) {
                let ends = if upright {
                    [(step, 0), (0, step)]
                } else {
                    [(step, step), (step, -step)]
                };
                for (dx, dy) in ends {
                    for (ox, oy) in (-around..=around).flat_map(|a| (-around..=around).map(move |b| (a, b))) {
                        let place = (usize::try_from(x + dx + ox), usize::try_from(y + dy + oy));
                        if let (Ok(px), Ok(py)) = place {
                            if px < WIDTH * ZOOM && py < self.height {
                                self.pixels[py * self.width + px] = colour;
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The letters a temperature needs, five dots wide.
fn glyph(letter: char) -> [u8; 7] {
    match letter {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '-' => [0, 0, 0, 0x1F, 0, 0, 0],
        '.' => [0, 0, 0, 0, 0, 0x0C, 0x0C],
        'C' => [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
        _ => [0; 7],
    }
}

/// A PNG of 880 by 576 pixels.
pub fn draw(thermal: &Thermal, look: Look) -> Vec<u8> {
    let all = thermal.summary(Area::ALL);
    let (low, high) = look.range.unwrap_or_else(|| {
        let short = (LEAST_SPAN - (all.max - all.min)).max(0.0) / 2.0;
        (all.min - short, all.max + short)
    });
    let shade = |t: f64| (((t - low) / (high - low)).clamp(0.0, 1.0) * (COLOURS - 1) as f64).round() as u8;
    let (width, height) = (WIDTH * ZOOM + SIDE, HEIGHT * ZOOM);
    let mut canvas = Canvas {
        width,
        height,
        pixels: vec![BLACK; width * height],
    };

    // Between the middles of the sensor's pixels, temperatures are interpolated.
    let place = |at: usize, count: usize| {
        let at = ((at as f64 + 0.5) / ZOOM as f64 - 0.5).clamp(0.0, (count - 1) as f64);
        let first = (at as usize).min(count - 2);
        (first, at - first as f64)
    };
    for y in 0..height {
        let (top, down) = place(y, HEIGHT);
        for x in 0..WIDTH * ZOOM {
            let (left, right) = place(x, WIDTH);
            let row = |y| {
                thermal.at(Point { x: left, y }) * (1.0 - right)
                    + thermal.at(Point { x: left + 1, y }) * right
            };
            canvas.pixels[y * width + x] = shade(row(top) * (1.0 - down) + row(top + 1) * down);
        }
    }
    if look.marks {
        canvas.mark(all.coldest, false);
        canvas.mark(all.hottest, true);
    }

    let (left, top, tall) = (WIDTH * ZOOM + 8, 28, height - 56);
    for row in 0..tall {
        let part = 1.0 - row as f64 / (tall - 1) as f64;
        canvas.fill(
            left,
            top + row,
            16,
            1,
            (part * (COLOURS - 1) as f64).round() as u8,
        );
    }
    for quarter in 0..=4 {
        let part = f64::from(quarter) / 4.0;
        let y = top + ((1.0 - part) * (tall - 1) as f64) as usize;
        canvas.text(left + 22, y - 7, &format!("{:.1}C", low + (high - low) * part));
    }

    let mut colours: Vec<u8> = (0..COLOURS)
        .flat_map(|at| look.palette.colour(at as f64 / (COLOURS - 1) as f64))
        .collect();
    colours.extend([0, 0, 0, 255, 255, 255]);
    png(&canvas, &colours)
}

fn crc(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn chunk(file: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    file.extend((data.len() as u32).to_be_bytes());
    let start = file.len();
    file.extend(kind);
    file.extend(data);
    let sum = crc(&file[start..]);
    file.extend(sum.to_be_bytes());
}

/// One byte a pixel, not compressed: about half a megabyte.
fn png(canvas: &Canvas, colours: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity((canvas.width + 1) * canvas.height);
    for row in canvas.pixels.chunks(canvas.width) {
        raw.push(0); // no filter
        raw.extend(row);
    }
    // A zlib stream of stored blocks.
    let mut packed = vec![0x78, 0x01];
    let mut blocks = raw.chunks(0xFFFF).peekable();
    while let Some(block) = blocks.next() {
        packed.push(u8::from(blocks.peek().is_none()));
        packed.extend((block.len() as u16).to_le_bytes());
        packed.extend((!(block.len() as u16)).to_le_bytes());
        packed.extend(block);
    }
    let (a, b) = raw.iter().fold((1u32, 0u32), |(a, b), byte| {
        let a = (a + u32::from(*byte)) % 65_521;
        (a, (b + a) % 65_521)
    });
    packed.extend(((b << 16) | a).to_be_bytes());

    let mut header = Vec::new();
    header.extend((canvas.width as u32).to_be_bytes());
    header.extend((canvas.height as u32).to_be_bytes());
    header.extend([8, 3, 0, 0, 0]); // eight bits a pixel, which are numbers of colours
    let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
    chunk(&mut file, b"IHDR", &header);
    chunk(&mut file, b"PLTE", colours);
    chunk(&mut file, b"IDAT", &packed);
    chunk(&mut file, b"IEND", &[]);
    file
}

#[cfg(test)]
mod tests {
    use super::super::thermal::tests::frame;
    use super::*;

    #[test]
    fn colours_run_from_cold_to_hot() {
        assert_eq!(Palette::WhiteHot.colour(0.0), [0, 0, 0]);
        assert_eq!(Palette::WhiteHot.colour(0.5), [128, 128, 128]);
        assert_eq!(Palette::BlackHot.colour(1.0), [0, 0, 0]);
        assert_eq!(Palette::Iron.colour(1.0), [255, 255, 220]);
        for (palette, name) in Palette::ALL {
            assert_eq!(Palette::named(name), Some(palette));
            assert_eq!(palette.name(), name);
        }
    }

    #[test]
    fn a_picture_is_a_png_that_the_model_can_be_shown() {
        let look = |range| Look {
            palette: Palette::Iron,
            range,
            marks: true,
        };
        // Hot in one corner and cold in the opposite one, where the marks do not fit whole.
        let corners = frame(|x, y| (19_000 + x * 4 - y * 4) as u16);
        let flat = frame(|_, _| 19_000);
        for (frame, range) in [(&corners, None), (&corners, Some((-20.0, 550.0))), (&flat, None)] {
            let picture = draw(&Thermal::of(frame).unwrap().unwrap(), look(range));
            assert!(picture.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert_eq!(&picture[16..24], &[0, 0, 3, 0x70, 0, 0, 2, 0x40]);
            assert!(picture.len() < 700_000, "{}", picture.len());
        }
    }
}

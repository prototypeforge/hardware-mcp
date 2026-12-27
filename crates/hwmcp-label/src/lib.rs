//! Draws a label as a 1-bit image: lines of text, and a QR code if wanted.
//!
//! A label is drawn the way it is read, `length` dots wide and `height` dots
//! high, where the height is what the print head covers. [`Bitmap::head_rows`]
//! turns it into what a printer takes: one row of dots across the head after
//! another, from the edge that leaves the printer first, which [`Leading`] names.
//!
//! Nothing here knows a printer. `docs/adr/0004-printing-labels.md` says why
//! drawing is a part of the core.

use std::sync::OnceLock;

use fontdue::{Font, FontSettings};
use hwmcp_core::{Error, Result};

mod png;

/// DejaVu Sans Bold; its license is next to the file.
static FONT_FILE: &[u8] = include_bytes!("../fonts/DejaVuSans-Bold.ttf");

/// Dots left blank at every edge: printers do not reach the rim of a label.
pub const MARGIN: usize = 4;
/// Smaller text than this is not readable at 203 dpi.
pub const SMALLEST_TEXT: usize = 12;
/// The longest text and QR content a label takes, in bytes.
pub const MAX_TEXT: usize = 500;

fn font() -> &'static Font {
    static FONT: OnceLock<Font> = OnceLock::new();
    FONT.get_or_init(|| {
        Font::from_bytes(FONT_FILE, FontSettings::default())
            .expect("the font built into the program is valid")
    })
}

/// What goes on a label.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Label {
    /// Lines of text, separated by `\n`. They are drawn as large as fits.
    pub text: String,
    /// What a QR code at the left of the label says, such as a link or an inventory number.
    pub qr: Option<String>,
}

/// The edge of the label, as it is read, that leaves the printer first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Leading {
    /// The left edge. Across the head, the first dot is the bottom of the label.
    #[default]
    Left,
    /// The right edge. Across the head, the first dot is the top of the label.
    Right,
}

impl Leading {
    /// Where the dot `across` the head of the `row`th row is on a label of `width` by `height`.
    fn place(self, row: usize, across: usize, width: usize, height: usize) -> (usize, usize) {
        match self {
            Self::Left => (row, height - 1 - across),
            Self::Right => (width - 1 - row, across),
        }
    }
}

/// A black and white image. `true` is black.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bitmap {
    width: usize,
    height: usize,
    dots: Vec<bool>,
}

impl Bitmap {
    pub fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            dots: vec![false; width * height],
        }
    }

    pub fn width(&self) -> usize {
        self.width
    }

    pub fn height(&self) -> usize {
        self.height
    }

    /// Whether the dot is black. Outside the image nothing is.
    pub fn get(&self, x: usize, y: usize) -> bool {
        x < self.width && y < self.height && self.dots[y * self.width + x]
    }

    fn set(&mut self, x: usize, y: usize) {
        if x < self.width && y < self.height {
            self.dots[y * self.width + x] = true;
        }
    }

    /// How many dots are black.
    pub fn black(&self) -> usize {
        self.dots.iter().filter(|d| **d).count()
    }

    /// The image as a printer takes it: one row of `height` dots across the head
    /// for each column of the label, starting at the `leading` edge, packed eight
    /// to a byte with the most significant bit first. Stacked downwards, the rows
    /// show the label turned a quarter: to the right for [`Leading::Left`], to the
    /// left for [`Leading::Right`].
    pub fn head_rows(&self, leading: Leading) -> Vec<u8> {
        let bytes = self.height.div_ceil(8);
        let mut rows = vec![0u8; bytes * self.width];
        for row in 0..self.width {
            for across in 0..self.height {
                let (x, y) = leading.place(row, across, self.width, self.height);
                if self.get(x, y) {
                    rows[row * bytes + across / 8] |= 0x80 >> (across % 8);
                }
            }
        }
        rows
    }

    /// The reverse of [`head_rows`](Self::head_rows), for a simulated printer and for tests.
    pub fn from_head_rows(rows: &[u8], height: usize, leading: Leading) -> Result<Self> {
        let bytes = height.div_ceil(8);
        if height == 0 || rows.is_empty() || !rows.len().is_multiple_of(bytes) {
            return Err(Error::Protocol(format!(
                "{} bytes are not rows of {height} dots",
                rows.len()
            )));
        }
        let mut image = Self::new(rows.len() / bytes, height);
        for row in 0..image.width {
            for across in 0..height {
                if rows[row * bytes + across / 8] & (0x80 >> (across % 8)) != 0 {
                    let (x, y) = leading.place(row, across, image.width, height);
                    image.set(x, y);
                }
            }
        }
        Ok(image)
    }

    /// A PNG file of the image, each dot `scale` pixels wide, with a white border.
    pub fn png(&self, scale: usize) -> Vec<u8> {
        let scale = scale.max(1);
        let border = 2 * scale;
        let (width, height) = (self.width * scale + 2 * border, self.height * scale + 2 * border);
        let white = |x: usize, y: usize| {
            let inside = x >= border && y >= border;
            !(inside && self.get((x - border) / scale, (y - border) / scale))
        };
        png::encode(width, height, white)
    }
}

/// Draw `label` on `length` by `height` dots.
pub fn render(label: &Label, length: usize, height: usize) -> Result<Bitmap> {
    let refuse = |why: String| Err(Error::Unsupported(why));
    if length < 4 * MARGIN || height < 4 * MARGIN {
        return refuse(format!(
            "a label of {length} by {height} dots is too small to print on"
        ));
    }
    let lines: Vec<&str> = label
        .text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let code = label.qr.as_deref().map(str::trim).filter(|q| !q.is_empty());
    if lines.is_empty() && code.is_none() {
        return refuse("a label needs text or a QR code".into());
    }
    if label.text.len() > MAX_TEXT || code.is_some_and(|c| c.len() > MAX_TEXT) {
        return refuse(format!("a label takes at most {MAX_TEXT} bytes of text"));
    }
    if let Some(strange) = lines
        .iter()
        .flat_map(|l| l.chars())
        .find(|c| !font().has_glyph(*c))
    {
        return refuse(format!(
            "the built-in font has no character {strange:?} (U+{:04X}); Latin, Greek and Cyrillic letters, digits and common signs work",
            strange as u32
        ));
    }

    let mut image = Bitmap::new(length, height);
    let mut left = MARGIN;
    if let Some(content) = code {
        left = draw_code(&mut image, content, lines.is_empty())? + MARGIN;
    }
    if !lines.is_empty() {
        let (room_x, room_y) = (length.saturating_sub(left + MARGIN), height - 2 * MARGIN);
        let Some(size) = (SMALLEST_TEXT..=room_y)
            .rev()
            .find(|size| fits(&lines, *size as f32, room_x, room_y))
        else {
            let longest = lines.iter().max_by_key(|l| l.chars().count()).unwrap_or(&"");
            return refuse(format!(
                "the text does not fit on {} by {} mm at a readable size: shorten {longest:?}, use more lines, or leave out the QR code",
                length / 8,
                height / 8
            ));
        };
        draw_text(&mut image, &lines, size as f32, left, room_x);
    }
    Ok(image)
}

fn line_height(size: f32) -> f32 {
    font()
        .horizontal_line_metrics(size)
        .map_or(size, |m| m.ascent - m.descent)
}

fn line_width(line: &str, size: f32) -> f32 {
    line.chars().map(|c| font().metrics(c, size).advance_width).sum()
}

fn fits(lines: &[&str], size: f32, room_x: usize, room_y: usize) -> bool {
    let widest = lines.iter().map(|l| line_width(l, size)).fold(0.0, f32::max);
    widest <= room_x as f32 && line_height(size) * lines.len() as f32 <= room_y as f32
}

fn draw_text(image: &mut Bitmap, lines: &[&str], size: f32, left: usize, room_x: usize) {
    let height = line_height(size);
    let ascent = font()
        .horizontal_line_metrics(size)
        .map_or(size * 0.8, |m| m.ascent);
    let top = (image.height as f32 - height * lines.len() as f32) / 2.0;
    for (n, line) in lines.iter().enumerate() {
        let baseline = (top + height * n as f32 + ascent).round() as i64;
        let mut pen = left as f32 + (room_x as f32 - line_width(line, size)) / 2.0;
        for character in line.chars() {
            let (metrics, coverage) = font().rasterize(character, size);
            let x0 = pen.round() as i64 + i64::from(metrics.xmin);
            let y0 = baseline - i64::from(metrics.ymin) - metrics.height as i64;
            for (i, _) in coverage.iter().enumerate().filter(|(_, c)| **c >= 128) {
                let (x, y) = (x0 + (i % metrics.width) as i64, y0 + (i / metrics.width) as i64);
                if x >= 0 && y >= 0 {
                    image.set(x as usize, y as usize);
                }
            }
            pen += metrics.advance_width;
        }
    }
}

/// Draw the QR code at the left, or in the middle of a label without text.
/// Returns where it ends.
fn draw_code(image: &mut Bitmap, content: &str, alone: bool) -> Result<usize> {
    let code = qrcode::QrCode::with_error_correction_level(content, qrcode::EcLevel::M)
        .map_err(|e| Error::Unsupported(format!("that does not fit in a QR code: {e}")))?;
    let modules = code.width();
    let room = image.height.min(image.width) - 2 * MARGIN;
    // Scanners need two dots a module at least, and a quiet zone, which the margin is.
    let dots = room / modules;
    if dots < 2 {
        return Err(Error::Unsupported(format!(
            "a QR code for {} characters needs {modules} modules, too many for {} mm; shorten what it says",
            content.len(),
            image.height / 8
        )));
    }
    let side = dots * modules;
    let left = if alone { (image.width - side) / 2 } else { MARGIN };
    let top = (image.height - side) / 2;
    let dark = code.to_colors();
    for (i, _) in dark
        .iter()
        .enumerate()
        .filter(|(_, c)| **c == qrcode::Color::Dark)
    {
        let (mx, my) = (i % modules, i / modules);
        for dy in 0..dots {
            for dx in 0..dots {
                image.set(left + mx * dots + dx, top + my * dots + dy);
            }
        }
    }
    Ok(left + side)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(text: &str) -> Label {
        Label {
            text: text.into(),
            qr: None,
        }
    }

    /// The columns and rows that have a black dot.
    fn extent(image: &Bitmap) -> (usize, usize, usize, usize) {
        let xs: Vec<usize> = (0..image.width())
            .filter(|x| (0..image.height()).any(|y| image.get(*x, y)))
            .collect();
        let ys: Vec<usize> = (0..image.height())
            .filter(|y| (0..image.width()).any(|x| image.get(x, *y)))
            .collect();
        (xs[0], *xs.last().unwrap(), ys[0], *ys.last().unwrap())
    }

    #[test]
    fn text_is_as_large_as_fits_and_stays_inside_the_margin() {
        let short = render(&text("5V"), 240, 96).unwrap();
        let long = render(&text("Lab bench supply"), 240, 96).unwrap();
        for image in [&short, &long] {
            let (left, right, top, bottom) = extent(image);
            assert!(left >= MARGIN && right < 240 - MARGIN, "{left}..{right}");
            assert!(top >= MARGIN && bottom < 96 - MARGIN, "{top}..{bottom}");
        }
        let tall = |image: &Bitmap| extent(image).3 - extent(image).2;
        assert!(tall(&short) > 2 * tall(&long), "short text is drawn larger");
        // The long line uses the length there is.
        let (left, right, ..) = extent(&long);
        assert!(right - left > 200, "{left}..{right}");
    }

    #[test]
    fn lines_are_stacked_and_centred() {
        let image = render(&text("RACK 3\nPort 12"), 240, 96).unwrap();
        let (left, right, top, bottom) = extent(&image);
        assert!((left as i64 - (239 - right) as i64).abs() <= 3, "{left}..{right}");
        assert!((top as i64 - (95 - bottom) as i64).abs() <= 12, "{top}..{bottom}");
        // Between the two lines there is a row without ink.
        let blank = (top..bottom).any(|y| (0..240).all(|x| !image.get(x, y)));
        assert!(blank);
        // Letters beyond ASCII are in the font.
        render(&text("Zasilacz główny 5 V ±2 %, 10 kΩ, 25 °C"), 400, 96).unwrap();
    }

    #[test]
    fn what_cannot_be_printed_is_refused_with_the_reason() {
        let why = |label: &Label, length| render(label, length, 96).unwrap_err().to_string();
        assert!(why(&text(""), 240).contains("needs text"));
        assert!(why(&text(" \n "), 240).contains("needs text"));
        let long = why(
            &text("a label text that is much too long for thirty millimetres"),
            240,
        );
        assert!(
            long.contains("does not fit") && long.contains("30 by 12 mm"),
            "{long}"
        );
        assert!(why(&text("ok \u{6F22}"), 240).contains("U+6F22"));
        assert!(why(&text(&"x".repeat(MAX_TEXT + 1)), 240).contains("at most"));
        assert!(why(&text("x"), 8).contains("too small"));
        let label = Label {
            text: String::new(),
            qr: Some("https://example.com/".repeat(12)),
        };
        assert!(why(&label, 240).contains("too many"), "{}", why(&label, 240));
    }

    #[test]
    fn a_qr_code_is_square_at_the_left_and_the_text_keeps_clear_of_it() {
        let both = Label {
            text: "PSU-07".into(),
            qr: Some("https://example.com/i/7".into()),
        };
        let image = render(&both, 240, 96).unwrap();
        let alone = render(
            &Label {
                text: String::new(),
                qr: both.qr.clone(),
            },
            240,
            96,
        )
        .unwrap();
        let (left, right, top, bottom) = extent(&alone);
        assert_eq!(right - left, bottom - top, "square");
        assert!(
            (left as i64 - (239 - right) as i64).abs() <= 1,
            "centred when alone"
        );
        let side = right - left + 1;
        // With text, the code is at the left and a blank column separates the two.
        assert!(
            image.get(MARGIN, top) && image.get(MARGIN + side - 1, top),
            "finder pattern corner"
        );
        assert!((0..96).all(|y| !image.get(MARGIN + side, y)));
        assert!(extent(&image).1 > MARGIN + side + 40, "the text is to the right");
        // Three finder patterns: seven dark modules in a row at top left.
        let dots = side / 25;
        assert_eq!(side % 25, 0, "a version 2 code has 25 modules");
        assert!((0..7 * dots).all(|i| alone.get(left + i, top)));
        assert!(!alone.get(left + 7 * dots, top));
    }

    #[test]
    fn head_rows_start_at_the_leading_edge_and_at_the_bottom() {
        let mut image = Bitmap::new(3, 10);
        image.set(0, 9); // bottom of the leading edge
        image.set(2, 0); // top of the trailing edge
        let rows = image.head_rows(Leading::Left);
        assert_eq!(rows, [0x80, 0x00, 0x00, 0x00, 0x00, 0x40]);
        assert_eq!(Bitmap::from_head_rows(&rows, 10, Leading::Left).unwrap(), image);
        // From the right, the trailing edge comes first and the top of the label is the first dot.
        let turned = image.head_rows(Leading::Right);
        assert_eq!(turned, [0x80, 0x00, 0x00, 0x00, 0x00, 0x40]);
        image.set(2, 1);
        assert_eq!(
            image.head_rows(Leading::Right),
            [0xC0, 0x00, 0x00, 0x00, 0x00, 0x40]
        );
        assert!(Bitmap::from_head_rows(&rows[..5], 10, Leading::Left).is_err());
        assert!(Bitmap::from_head_rows(&[], 10, Leading::Left).is_err());
        let label = render(&text("ABC"), 240, 96).unwrap();
        for leading in [Leading::Left, Leading::Right] {
            let rows = label.head_rows(leading);
            assert_eq!(rows.len(), 240 * 12);
            assert_eq!(Bitmap::from_head_rows(&rows, 96, leading).unwrap(), label);
        }
        assert_ne!(label.head_rows(Leading::Left), label.head_rows(Leading::Right));
    }

    #[test]
    fn the_preview_is_a_png_of_the_right_size() {
        let label = render(&text("ABC"), 240, 96).unwrap();
        let file = label.png(3);
        assert_eq!(&file[..8], b"\x89PNG\r\n\x1a\n");
        let field = |at: usize| u32::from_be_bytes(file[at..at + 4].try_into().unwrap());
        assert_eq!((field(16), field(20)), (240 * 3 + 12, 96 * 3 + 12));
        assert_eq!(&file[file.len() - 8..file.len() - 4], b"IEND");
        assert!(file.len() < 50_000, "{}", file.len());
    }
}

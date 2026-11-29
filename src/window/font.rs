//! The window's font: a BDF bitmap font read by feet itself or, when that cannot be read, a monospace font of the
//! system drawn by lazyUI. Either way a glyph is one byte of coverage for each dot of its cells.

use std::collections::HashMap;
use std::io::Read;
use std::path::Path;

use lazyui::canvas::{Canvas, Caps, Colors, Style};
use lazyui::gui::raster::{Pixels, Raster};

/// The largest font file read, and the largest cell a font may have.
const MAX_FILE: u64 = 16 << 20;
const MAX_SIDE: i64 = 64;
/// The size of the fallback font in pixels, about that of the usual 6 by 13.
const FALLBACK_PX: f32 = 13.0;

pub struct Font {
    width: u32,
    height: u32,
    /// By character and by the number of cells it takes. A BDF font fills this when it is read, the fallback as
    /// characters are asked for.
    glyphs: HashMap<(char, u32), Box<[u8]>>,
    fallback: Option<Box<Raster>>,
}

/// The numbers after the first word of a line.
fn numbers<const N: usize>(words: std::str::SplitWhitespace) -> Option<[i64; N]> {
    let mut out = [0; N];
    let mut words = words;
    for value in &mut out {
        // Bounded, so that sums of them cannot overflow.
        *value = words.next()?.parse::<i32>().ok()?.into();
    }
    Some(out)
}

impl Font {
    pub fn from_bdf(data: &[u8]) -> Result<Font, String> {
        // The format is ASCII; its comments need not be.
        let text = String::from_utf8_lossy(data);
        let mut lines = text.lines();
        let (mut width, mut height, mut ascent) = (0, 0, 0);
        let mut glyphs = HashMap::new();
        let (mut code, mut bbx) = (None, None);
        while let Some(line) = lines.next() {
            let mut words = line.split_whitespace();
            match words.next() {
                Some("FONTBOUNDINGBOX") => {
                    let [w, h, _, y] = numbers(words).ok_or("a bad FONTBOUNDINGBOX line")?;
                    if !(1..=MAX_SIDE).contains(&w) || !(1..=MAX_SIDE).contains(&h) {
                        return Err(format!("a cell of {w} by {h} dots is not a font for a terminal"));
                    }
                    (width, height, ascent) = (w, h, h + y);
                }
                Some("ENCODING") => {
                    code = numbers::<1>(words).and_then(|[n]| char::from_u32(u32::try_from(n).ok()?));
                    bbx = None;
                }
                Some("BBX") => bbx = numbers::<4>(words),
                Some("BITMAP") if width > 0 => {
                    let (Some(ch), Some([w, h, x, y])) = (code.take(), bbx.take()) else { continue };
                    let mut dots = vec![0; (width * height) as usize].into_boxed_slice();
                    // The dots are placed from the glyph's origin on the baseline; what lies outside the cell is
                    // left out.
                    let top = ascent - (y + h);
                    for row in 0..h.clamp(0, MAX_SIDE) {
                        let Some(hex) = lines.next().map(str::trim) else { break };
                        if hex == "ENDCHAR" {
                            break;
                        }
                        for column in 0..w.clamp(0, MAX_SIDE) {
                            let digit = hex.as_bytes().get(column as usize / 4);
                            let set = digit
                                .and_then(|&d| char::from(d).to_digit(16))
                                .is_some_and(|d| d & (8 >> (column % 4)) != 0);
                            let (cx, cy) = (x + column, top + row);
                            if set && (0..width).contains(&cx) && (0..height).contains(&cy) {
                                dots[(cy * width + cx) as usize] = 255;
                            }
                        }
                    }
                    glyphs.insert((ch, 1), dots);
                }
                _ => {}
            }
        }
        if width == 0 || glyphs.is_empty() {
            return Err("not a BDF font with glyphs".into());
        }
        Ok(Font { width: width as u32, height: height as u32, glyphs, fallback: None })
    }

    fn read(path: &Path) -> Result<Font, String> {
        let mut data = Vec::new();
        std::fs::File::open(path)
            .and_then(|file| file.take(MAX_FILE).read_to_end(&mut data))
            .map_err(|e| e.to_string())?;
        Font::from_bdf(&data)
    }

    /// The BDF font at `path`, or the fallback and what to tell the user about it.
    pub fn load(path: &Path) -> (Font, Option<String>) {
        let error = match Font::read(path) {
            Ok(font) => return (font, None),
            Err(error) => error,
        };
        let wanted = format!("font {}: {error}", path.display());
        match Raster::system(FALLBACK_PX, None) {
            Ok(mut raster) => {
                raster.default_fg = [255; 3];
                raster.default_bg = [0; 3];
                let (width, height) = (raster.cw.min(64) as u32, raster.ch.min(64) as u32);
                let font = Font { width, height, glyphs: HashMap::new(), fallback: Some(Box::new(raster)) };
                (font, Some(format!("{wanted}; using a monospace font of the system")))
            }
            // With no font at all the window still shows where the text is.
            Err(second) => {
                let mut glyphs = HashMap::new();
                let block = (0..6 * 13).map(|i| u8::from((6..72).contains(&i) && i % 6 < 5) * 255).collect();
                glyphs.insert(('\u{fffd}', 1), block);
                let font = Font { width: 6, height: 13, glyphs, fallback: None };
                (font, Some(format!("{wanted}; {second}; text is shown as blocks")))
            }
        }
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// The coverage of a character over `columns` cells (1 or 2): `columns * width` bytes for each of `height` rows.
    pub fn glyph(&mut self, ch: char, columns: u32) -> &[u8] {
        let columns = columns.clamp(1, 2);
        if !self.glyphs.contains_key(&(ch, columns)) {
            let dots = match &mut self.fallback {
                Some(raster) => drawn(raster, ch, columns, self.width, self.height),
                // A BDF font has one width. A wide place shows its glyph, or the replacement, in the first cell.
                None => {
                    let narrow = self.glyphs.get(&(ch, 1)).or_else(|| self.glyphs.get(&('\u{fffd}', 1)));
                    let mut dots = vec![0; (columns * self.width * self.height) as usize].into_boxed_slice();
                    if let Some(narrow) = narrow {
                        let rows = dots.chunks_mut((columns * self.width) as usize);
                        for (to, from) in rows.zip(narrow.chunks(self.width as usize)) {
                            to[..from.len()].copy_from_slice(from);
                        }
                    }
                    dots
                }
            };
            self.glyphs.insert((ch, columns), dots);
        }
        &self.glyphs[&(ch, columns)]
    }
}

/// A glyph of the fallback font, painted white on black.
fn drawn(raster: &mut Raster, ch: char, columns: u32, width: u32, height: u32) -> Box<[u8]> {
    let mut canvas = Canvas::new(columns as i32, 1, Caps { unicode: true, colors: Colors::True });
    canvas.put(0, 0, ch, Style::DEFAULT);
    let (w, h) = ((columns * width) as usize, height as usize);
    let mut pixels = Pixels::new(w, h, [0; 3]);
    raster.paint(&mut pixels, None, &canvas);
    pixels.rgba.iter().step_by(4).copied().collect()
}

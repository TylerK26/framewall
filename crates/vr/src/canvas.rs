//! Software drawing for the menu, keyboard and notices: filled rectangles
//! and 8x8 bitmap text, into premultiplied RGBA pixels (one u32 per pixel,
//! bytes R, G, B, A in memory), uploaded to an OpenXR quad layer.

use font8x8::legacy::BASIC_LEGACY;

#[derive(Clone)]
pub struct Canvas {
    pub width: i32,
    pub height: i32,
    pub px: Vec<u32>,
}

/// Premultiplied RGBA from straight colour and alpha (0..1).
pub fn rgba(r: f32, g: f32, b: f32, a: f32) -> u32 {
    let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    c(r * a) | (c(g * a) << 8) | (c(b * a) << 16) | (c(a) << 24)
}

/// An opaque colour from 8-bit channels.
pub const fn rgb8(r: u8, g: u8, b: u8) -> u32 {
    r as u32 | (g as u32) << 8 | (b as u32) << 16 | 0xff00_0000
}

/// A grey with a hint of blue, like the old SDL menus' text.
pub const fn grey(c: u8) -> u32 {
    let b = if c > 247 { 255 } else { c + 8 };
    rgb8(c, c, b)
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Canvas {
        Canvas {
            width,
            height,
            px: vec![0; (width * height) as usize],
        }
    }

    pub fn clear(&mut self, c: u32) {
        self.px.fill(c);
    }

    pub fn fill(&mut self, x: i32, y: i32, w: i32, h: i32, c: u32) {
        let (x0, y0) = (x.max(0), y.max(0));
        let (x1, y1) = ((x + w).min(self.width), (y + h).min(self.height));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        for row in y0..y1 {
            let base = (row * self.width) as usize;
            self.px[base + x0 as usize..base + x1 as usize].fill(c);
        }
    }

    /// Text in the 8x8 font at an integer `scale`, from (x, y) at the top left.
    pub fn text(&mut self, s: &str, x: i32, y: i32, scale: i32, c: u32) {
        let mut cx = x;
        for ch in s.chars() {
            let glyph = BASIC_LEGACY
                .get(ch as usize)
                .copied()
                .unwrap_or(BASIC_LEGACY[b'?' as usize]);
            for (gy, bits) in glyph.iter().enumerate() {
                for gx in 0..8 {
                    if bits & (1 << gx) != 0 {
                        self.fill(cx + gx * scale, y + gy as i32 * scale, scale, scale, c);
                    }
                }
            }
            cx += 8 * scale;
        }
    }

    /// Text centred horizontally in [x, x + w).
    pub fn text_centred(&mut self, s: &str, x: i32, w: i32, y: i32, scale: i32, c: u32) {
        let tw = text_width(s, scale);
        self.text(s, x + (w - tw) / 2, y, scale, c);
    }
}

pub fn text_width(s: &str, scale: i32) -> i32 {
    s.chars().count() as i32 * 8 * scale
}

/// Splits `s` into lines at most `max_w` pixels wide at `scale`, between
/// words (a word longer than a line is cut).
pub fn wrap(s: &str, scale: i32, max_w: i32) -> Vec<String> {
    let max = (max_w / (8 * scale)).max(1) as usize;
    let mut lines = Vec::new();
    let mut line = String::new();
    for word in s.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        let len = line.chars().count();
        if len > 0 && len + 1 + word.len() > max {
            lines.push(std::mem::take(&mut line));
        }
        while word.len() > max {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            lines.push(word.drain(..max).collect());
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(word);
    }
    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fills_and_text() {
        let mut c = Canvas::new(40, 20);
        c.fill(-5, -5, 10, 10, 7);
        assert_eq!(c.px[0], 7);
        assert_eq!(c.px[5], 0);
        c.text("A", 10, 0, 2, 9);
        assert!(c.px.iter().filter(|&&p| p == 9).count() > 20);
        assert_eq!(text_width("abc", 3), 72);
        // 5 characters a line.
        assert_eq!(
            wrap("Starting the wall on a PC", 1, 40),
            ["Start", "ing", "the", "wall", "on a", "PC"]
        );
        assert_eq!(wrap("one two three", 1, 80), ["one two", "three"]);
        assert_eq!(wrap("short", 2, 1000), ["short"]);
        assert_eq!(wrap("", 2, 100), [""]);
        assert_eq!(rgba(1.0, 0.0, 0.0, 0.5) & 0xff, 128);
        assert_eq!(rgb8(1, 2, 3), 0xff030201);
    }
}

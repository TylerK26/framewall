//! The mouse pointer's shapes, as Desktop Duplication reports them, turned
//! into two images the GPU can draw over the wall: one alpha blended, and one
//! whose white pixels invert what's under them (the "XOR" parts of
//! monochrome and masked-colour pointers, like the text cursor).

/// DXGI_OUTDUPL_POINTER_SHAPE_TYPE_*.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShapeKind {
    /// 1 bpp AND mask over 1 bpp XOR mask (height is twice the pointer's).
    Monochrome,
    /// BGRA, alpha blended.
    Color,
    /// BGRA; alpha 0: the colour replaces the screen, alpha 0xFF: it's XORed.
    MaskedColor,
}

impl ShapeKind {
    pub fn from_dxgi(t: u32) -> Option<ShapeKind> {
        match t {
            1 => Some(ShapeKind::Monochrome),
            2 => Some(ShapeKind::Color),
            4 => Some(ShapeKind::MaskedColor),
            _ => None,
        }
    }
}

/// BGRA pixels as u32 (0xAARRGGBB, little-endian = B, G, R, A in memory).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorImages {
    pub width: u32,
    pub height: u32,
    /// Drawn with alpha blending.
    pub alpha: Vec<u32>,
    /// White where the screen is inverted, 0 elsewhere; None if nothing is.
    pub invert: Option<Vec<u32>>,
}

const OPAQUE_BLACK: u32 = 0xFF00_0000;
const OPAQUE_WHITE: u32 = 0xFFFF_FFFF;
const INVERT: u32 = 0xFFFF_FFFF;

fn pixel32(data: &[u8], pitch: usize, x: usize, y: usize) -> u32 {
    let o = y * pitch + x * 4;
    data.get(o..o + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .unwrap_or(0)
}

fn bit(data: &[u8], pitch: usize, x: usize, y: usize) -> bool {
    data.get(y * pitch + x / 8)
        .is_some_and(|b| b & (0x80 >> (x % 8)) != 0)
}

/// Converts a pointer shape. `height` is DXGI's (for monochrome shapes,
/// twice the pointer's). None for an empty or unknown shape.
pub fn convert(
    kind: ShapeKind,
    width: u32,
    height: u32,
    pitch: u32,
    data: &[u8],
) -> Option<CursorImages> {
    let (w, pitch) = (width as usize, pitch as usize);
    let h = match kind {
        ShapeKind::Monochrome => height as usize / 2,
        _ => height as usize,
    };
    if w == 0 || h == 0 {
        return None;
    }
    let mut alpha = vec![0u32; w * h];
    let mut invert = vec![0u32; w * h];
    let mut any_invert = false;
    for y in 0..h {
        for x in 0..w {
            let i = y * w + x;
            match kind {
                ShapeKind::Monochrome => {
                    let and = bit(data, pitch, x, y);
                    let xor = bit(data, pitch, x, y + h);
                    match (and, xor) {
                        (false, false) => alpha[i] = OPAQUE_BLACK,
                        (false, true) => alpha[i] = OPAQUE_WHITE,
                        (true, false) => {}
                        (true, true) => {
                            invert[i] = INVERT;
                            any_invert = true;
                        }
                    }
                }
                ShapeKind::Color => alpha[i] = pixel32(data, pitch, x, y),
                ShapeKind::MaskedColor => {
                    let p = pixel32(data, pitch, x, y);
                    if p >> 24 == 0 {
                        alpha[i] = 0xFF00_0000 | (p & 0x00FF_FFFF);
                    } else if p & 0x00FF_FFFF != 0 {
                        // XOR with a colour: drawn as inverting (what the
                        // text cursor and friends use, with white).
                        invert[i] = INVERT;
                        any_invert = true;
                    }
                }
            }
        }
    }
    Some(CursorImages {
        width: w as u32,
        height: h as u32,
        alpha,
        invert: any_invert.then_some(invert),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monochrome() {
        // 8x2 pointer: pitch 1, AND rows then XOR rows.
        // AND: 0b1100_0000, 0b0000_1111; XOR: 0b1000_0000, 0b0000_0101
        let data = [0b1100_0000, 0b0000_1111, 0b1000_0000, 0b0000_0101];
        let c = convert(ShapeKind::Monochrome, 8, 4, 1, &data).unwrap();
        assert_eq!((c.width, c.height), (8, 2));
        let inv = c.invert.as_ref().unwrap();
        // (0,0): and 1, xor 1 -> invert
        assert_eq!((c.alpha[0], inv[0]), (0, INVERT));
        // (1,0): and 1, xor 0 -> transparent
        assert_eq!((c.alpha[1], inv[1]), (0, 0));
        // (2,0): and 0, xor 0 -> black
        assert_eq!(c.alpha[2], OPAQUE_BLACK);
        // (5,1): and 1, xor 1 -> invert; (4,1): and 1, xor 0 -> transparent
        assert_eq!(inv[8 + 5], INVERT);
        assert_eq!((c.alpha[8 + 4], inv[8 + 4]), (0, 0));
        // (0,1): and 0, xor 0 -> black; nothing white here
        assert_eq!(c.alpha[8], OPAQUE_BLACK);
    }

    #[test]
    fn monochrome_white() {
        let data = [0x00, 0x80]; // 8x1: AND all 0, XOR first pixel 1
        let c = convert(ShapeKind::Monochrome, 8, 2, 1, &data).unwrap();
        assert_eq!(c.alpha[0], OPAQUE_WHITE);
        assert_eq!(c.alpha[1], OPAQUE_BLACK);
        assert!(c.invert.is_none());
    }

    #[test]
    fn color_and_masked() {
        let mut data = Vec::new();
        for p in [0x8011_2233u32, 0x0044_5566, 0xFF00_0000, 0xFFFF_FFFF] {
            data.extend_from_slice(&p.to_le_bytes());
        }
        let c = convert(ShapeKind::Color, 2, 2, 8, &data).unwrap();
        assert_eq!(
            c.alpha,
            vec![0x8011_2233, 0x0044_5566, 0xFF00_0000, 0xFFFF_FFFF]
        );
        assert!(c.invert.is_none());

        let m = convert(ShapeKind::MaskedColor, 2, 2, 8, &data).unwrap();
        // alpha 0x80 counts as "XOR" with a colour: inverted
        assert_eq!(m.alpha[0], 0);
        assert_eq!(m.alpha[1], 0xFF44_5566);
        // XOR with black: nothing
        assert_eq!(m.alpha[2], 0);
        let inv = m.invert.unwrap();
        assert_eq!((inv[0], inv[2], inv[3]), (INVERT, 0, INVERT));
    }

    #[test]
    fn empty_and_unknown() {
        assert!(convert(ShapeKind::Color, 0, 0, 0, &[]).is_none());
        assert_eq!(ShapeKind::from_dxgi(3), None);
        // Short data doesn't panic.
        let c = convert(ShapeKind::Color, 4, 4, 16, &[1, 2, 3]).unwrap();
        assert_eq!(c.alpha.len(), 16);
    }
}

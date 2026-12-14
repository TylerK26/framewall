//! Annex B access units: every keyframe goes out with its parameter sets
//! (VPS/SPS/PPS), so the headset can start decoding at any keyframe.

/// The NAL units' payloads (after their start codes).
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // Back over the start code and a 4-byte start code's extra zero.
            let mut e = s - 3;
            while e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |(s, e)| &data[s..e.max(s)])
}

fn nal_type(nal: &[u8], hevc: bool) -> Option<u8> {
    let h = *nal.first()?;
    Some(if hevc { (h >> 1) & 0x3F } else { h & 0x1F })
}

fn is_parameter_set(t: u8, hevc: bool) -> bool {
    if hevc {
        (32..=34).contains(&t)
    } else {
        t == 7 || t == 8
    }
}

/// True if the access unit has an SPS (and so, from these encoders, the rest
/// of its parameter sets).
pub fn has_parameter_sets(data: &[u8], hevc: bool) -> bool {
    let sps = if hevc { 33 } else { 7 };
    nal_units(data).any(|n| nal_type(n, hevc) == Some(sps))
}

/// The access unit's parameter sets, each with a 4-byte start code.
pub fn parameter_sets(data: &[u8], hevc: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for n in nal_units(data) {
        if nal_type(n, hevc).is_some_and(|t| is_parameter_set(t, hevc)) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(n);
        }
    }
    out
}

/// Keeps the latest parameter sets and puts them in front of keyframes that
/// come without.
#[derive(Default)]
pub struct ParamSets {
    cached: Vec<u8>,
}

impl ParamSets {
    /// Also takes them from the encoder's extradata (global headers).
    pub fn seed(&mut self, extradata: &[u8], hevc: bool) {
        let p = parameter_sets(extradata, hevc);
        if !p.is_empty() {
            self.cached = p;
        }
    }

    pub fn fix(&mut self, au: Vec<u8>, keyframe: bool, hevc: bool) -> Vec<u8> {
        if !keyframe {
            return au;
        }
        if has_parameter_sets(&au, hevc) {
            self.cached = parameter_sets(&au, hevc);
            return au;
        }
        if self.cached.is_empty() {
            return au;
        }
        let mut out = Vec::with_capacity(self.cached.len() + au.len());
        out.extend_from_slice(&self.cached);
        out.extend_from_slice(&au);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // HEVC NAL headers: type << 1.
    const VPS: u8 = 32 << 1;
    const SPS: u8 = 33 << 1;
    const PPS: u8 = 34 << 1;
    const IDR: u8 = 19 << 1;

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        let mut v = Vec::new();
        for (i, n) in nals.iter().enumerate() {
            v.extend_from_slice(if i % 2 == 0 {
                &[0, 0, 0, 1][..]
            } else {
                &[0, 0, 1][..]
            });
            v.extend_from_slice(n);
        }
        v
    }

    #[test]
    fn splits_nals() {
        let a = au(&[&[VPS, 1, 0, 2], &[SPS, 7], &[PPS, 8, 0], &[IDR, 9, 9]]);
        let n: Vec<&[u8]> = nal_units(&a).collect();
        assert_eq!(
            n,
            vec![
                &[VPS, 1, 0, 2][..],
                &[SPS, 7][..],
                &[PPS, 8][..],
                &[IDR, 9, 9][..]
            ]
        );
        assert!(has_parameter_sets(&a, true));
        assert_eq!(
            parameter_sets(&a, true),
            vec![0, 0, 0, 1, VPS, 1, 0, 2, 0, 0, 0, 1, SPS, 7, 0, 0, 0, 1, PPS, 8]
        );
    }

    #[test]
    fn prepends_on_keyframes() {
        let mut p = ParamSets::default();
        let first = au(&[&[VPS, 1], &[SPS, 2], &[PPS, 3], &[IDR, 4]]);
        assert_eq!(p.fix(first.clone(), true, true), first);
        let bare = au(&[&[IDR, 5]]);
        let fixed = p.fix(bare.clone(), true, true);
        assert!(has_parameter_sets(&fixed, true));
        assert!(fixed.ends_with(&bare));
        // Not a keyframe: unchanged.
        let p_frame = au(&[&[1 << 1, 6]]);
        assert_eq!(p.fix(p_frame.clone(), false, true), p_frame);
    }

    #[test]
    fn h264_and_extradata() {
        let mut p = ParamSets::default();
        p.seed(&au(&[&[0x67, 1], &[0x68, 2]]), false);
        let idr = au(&[&[0x65, 3]]);
        let fixed = p.fix(idr.clone(), true, false);
        assert!(has_parameter_sets(&fixed, false));
        assert!(!has_parameter_sets(&idr, false));
        assert!(fixed.ends_with(&idr));
    }
}

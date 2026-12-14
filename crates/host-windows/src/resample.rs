//! The PC's sound as WASAPI's mix format gives it (usually 32-bit float,
//! 2 or more channels, 44.1 or 48 kHz) to what the headset plays: 48 kHz,
//! stereo, 16-bit. Channels beyond stereo are mixed down; other rates are
//! resampled linearly.

/// The sample type of the mix format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    /// 24-bit packed in 3 bytes.
    I24,
    /// 32-bit integer (24 valid bits or 32: both read as 32).
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::F32 | SampleFormat::I32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MixFormat {
    pub rate: u32,
    pub channels: u16,
    pub format: SampleFormat,
    /// Bytes per frame (all channels).
    pub block_align: u16,
    /// WAVEFORMATEXTENSIBLE's dwChannelMask (0: unknown).
    pub channel_mask: u32,
}

const OUT_RATE: u32 = 48_000;
const S: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// (left, right) weight of each speaker position bit (SPEAKER_*).
fn speaker_weights(bit: u32) -> (f32, f32) {
    match bit {
        0x1 => (1.0, 0.0),   // front left
        0x2 => (0.0, 1.0),   // front right
        0x4 => (S, S),       // front centre
        0x8 => (0.0, 0.0),   // LFE
        0x10 => (S, 0.0),    // back left
        0x20 => (0.0, S),    // back right
        0x40 => (S, 0.0),    // front left of centre
        0x80 => (0.0, S),    // front right of centre
        0x100 => (0.5, 0.5), // back centre
        0x200 => (S, 0.0),   // side left
        0x400 => (0.0, S),   // side right
        _ => (0.0, 0.0),
    }
}

/// Per input channel: its (left, right) weights.
fn channel_weights(channels: u16, mask: u32) -> Vec<(f32, f32)> {
    let n = channels as usize;
    if n == 1 {
        return vec![(1.0, 1.0)];
    }
    let bits: Vec<u32> = (0..32)
        .map(|b| 1u32 << b)
        .filter(|b| mask & b != 0)
        .collect();
    if bits.len() == n {
        return bits.into_iter().map(speaker_weights).collect();
    }
    // Unknown layout: the first two are left and right.
    (0..n)
        .map(|i| match i {
            0 => (1.0, 0.0),
            1 => (0.0, 1.0),
            _ => (0.0, 0.0),
        })
        .collect()
}

pub struct Converter {
    fmt: MixFormat,
    weights: Vec<(f32, f32)>,
    /// Input frames per output frame.
    step: f64,
    /// Where the next output frame is, in input frames from the start of the
    /// next buffer (-1..0: between the previous buffer's last frame and it).
    t: f64,
    prev: (f32, f32),
    frame: Vec<(f32, f32)>,
    out: Vec<i16>,
}

impl Converter {
    pub fn new(fmt: MixFormat) -> Converter {
        Converter {
            weights: channel_weights(fmt.channels, fmt.channel_mask),
            step: fmt.rate as f64 / OUT_RATE as f64,
            t: 0.0,
            prev: (0.0, 0.0),
            frame: Vec::new(),
            out: Vec::new(),
            fmt,
        }
    }

    /// Bytes per input frame.
    pub fn block_align(&self) -> usize {
        self.fmt.block_align as usize
    }

    fn sample(&self, b: &[u8]) -> f32 {
        match self.fmt.format {
            SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            SampleFormat::I16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
            SampleFormat::I24 => {
                (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0
            }
            SampleFormat::I32 => {
                i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0
            }
        }
    }

    /// Converts `frames` frames of `data` (None: that many frames of
    /// silence). Returns 48 kHz stereo s16, interleaved.
    pub fn push(&mut self, data: Option<&[u8]>, frames: usize) -> &[i16] {
        self.frame.clear();
        let align = self.fmt.block_align as usize;
        let ss = self.fmt.format.bytes();
        for f in 0..frames {
            let lr = match data {
                Some(d) if (f + 1) * align <= d.len() => {
                    let fb = &d[f * align..(f + 1) * align];
                    let (mut l, mut r) = (0.0, 0.0);
                    for (c, (wl, wr)) in self.weights.iter().enumerate() {
                        if (c + 1) * ss > fb.len() {
                            break;
                        }
                        if *wl == 0.0 && *wr == 0.0 {
                            continue;
                        }
                        let s = self.sample(&fb[c * ss..(c + 1) * ss]);
                        l += s * wl;
                        r += s * wr;
                    }
                    (l, r)
                }
                _ => (0.0, 0.0),
            };
            self.frame.push(lr);
        }
        self.out.clear();
        let to_i16 = |v: f32| (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        if self.fmt.rate == OUT_RATE {
            for &(l, r) in &self.frame {
                self.out.push(to_i16(l));
                self.out.push(to_i16(r));
            }
            return &self.out;
        }
        let n = self.frame.len() as f64;
        let at = |i: isize, frame: &[(f32, f32)], prev: (f32, f32)| {
            if i < 0 {
                prev
            } else {
                frame[i as usize]
            }
        };
        while (self.t.floor() as isize + 1) < self.frame.len() as isize {
            let i = self.t.floor() as isize;
            let frac = (self.t - i as f64) as f32;
            let a = at(i, &self.frame, self.prev);
            let b = at(i + 1, &self.frame, self.prev);
            self.out.push(to_i16(a.0 + (b.0 - a.0) * frac));
            self.out.push(to_i16(a.1 + (b.1 - a.1) * frac));
            self.t += self.step;
        }
        if let Some(&last) = self.frame.last() {
            self.prev = last;
            self.t -= n;
        }
        &self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f32_stereo(rate: u32) -> MixFormat {
        MixFormat {
            rate,
            channels: 2,
            format: SampleFormat::F32,
            block_align: 8,
            channel_mask: 0x3,
        }
    }

    fn bytes_f32(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|x| x.to_le_bytes()).collect()
    }

    #[test]
    fn passthrough_48k() {
        let mut c = Converter::new(f32_stereo(48_000));
        let d = bytes_f32(&[0.5, -0.5, 1.5, -2.0]);
        assert_eq!(c.push(Some(&d), 2), &[16384, -16384, 32767, -32767]);
        assert_eq!(c.push(None, 3), &[0; 6]);
    }

    #[test]
    fn formats() {
        let i16f = MixFormat {
            rate: 48_000,
            channels: 1,
            format: SampleFormat::I16,
            block_align: 2,
            channel_mask: 0,
        };
        let mut c = Converter::new(i16f);
        let d: Vec<u8> = [1000i16, -32768]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        assert_eq!(c.push(Some(&d), 2), &[1000, 1000, -32767, -32767]);

        let i24 = MixFormat {
            rate: 48_000,
            channels: 2,
            format: SampleFormat::I24,
            block_align: 6,
            channel_mask: 3,
        };
        let mut c = Converter::new(i24);
        // 0x400000 = 0.5, 0xC00000 = -0.5
        let d = [0x00, 0x00, 0x40, 0x00, 0x00, 0xC0];
        assert_eq!(c.push(Some(&d), 1), &[16384, -16384]);

        let i32f = MixFormat {
            rate: 48_000,
            channels: 2,
            format: SampleFormat::I32,
            block_align: 8,
            channel_mask: 3,
        };
        let mut c = Converter::new(i32f);
        let d: Vec<u8> = [0x4000_0000i32, i32::MIN]
            .iter()
            .flat_map(|x| x.to_le_bytes())
            .collect();
        assert_eq!(c.push(Some(&d), 1), &[16384, -32767]);
    }

    #[test]
    fn downmix_5_1() {
        // FL FR FC LFE BL BR
        let fmt = MixFormat {
            rate: 48_000,
            channels: 6,
            format: SampleFormat::F32,
            block_align: 24,
            channel_mask: 0x3F,
        };
        let mut c = Converter::new(fmt);
        let d = bytes_f32(&[0.1, 0.2, 0.4, 0.9, 0.0, 0.3]);
        let out = c.push(Some(&d), 1).to_vec();
        let l = 0.1 + 0.4 * S;
        let r = 0.2 + 0.4 * S + 0.3 * S;
        assert_eq!(
            out,
            vec![(l * 32767.0).round() as i16, (r * 32767.0).round() as i16]
        );
        // Unknown mask: first two channels.
        let fmt = MixFormat {
            channel_mask: 0,
            ..fmt
        };
        let mut c = Converter::new(fmt);
        assert_eq!(
            c.push(Some(&d), 1),
            &[
                (0.1f32 * 32767.0).round() as i16,
                (0.2f32 * 32767.0).round() as i16
            ]
        );
    }

    #[test]
    fn resample_44100() {
        let mut c = Converter::new(f32_stereo(44_100));
        // A ramp in chunks of 441 frames: 1 s in, ~48000 frames out, and the
        // ramp stays smooth across chunks.
        let mut out = Vec::new();
        let mut k = 0usize;
        for _ in 0..100 {
            let v: Vec<f32> = (0..441)
                .flat_map(|_| {
                    let x = (k % 44_100) as f32 / 44_100.0 * 0.5;
                    k += 1;
                    [x, -x]
                })
                .collect();
            out.extend_from_slice(c.push(Some(&bytes_f32(&v)), 441));
        }
        let frames = out.len() / 2;
        assert!((47_990..=48_000).contains(&frames), "{frames}");
        for w in out.chunks(2).collect::<Vec<_>>().windows(2) {
            let d = (w[1][0] as i32 - w[0][0] as i32).abs();
            assert!(d <= 2, "jump {d}");
            assert_eq!(w[0][0], -w[0][1]);
        }
    }

    #[test]
    fn resample_96k_halves() {
        let mut c = Converter::new(f32_stereo(96_000));
        let v: Vec<f32> = (0..960).flat_map(|i| [i as f32 / 960.0, 0.0]).collect();
        let n = c.push(Some(&bytes_f32(&v)), 960).len() / 2;
        assert_eq!(n, 480);
    }
}

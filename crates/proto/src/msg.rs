//! Control messages, sent over the encrypted [`crate::channel::Channel`].
//!
//! A session:
//!
//! ```text
//! headset                                   host
//!   Hello ------------------------------------>
//!   <------------------------------------ Welcome   (paired? presets)
//!   [pairing, if either side doesn't trust the other: see crate::pair]
//!   Start ------------------------------------>      (preset, foveation, bitrate)
//!   <------------------------------------ Started   (wall, stream; media flows over UDP)
//!   Input / Fovea / RequestIdr / Ping -------->
//!   <------------------------ Rumble / Pong / Stopped
//!   Stop ------------------------------------->      (or the connection closes)
//! ```

use serde::{Deserialize, Serialize};

use crate::fovea::{FoveaParams, FoveaPlan};
use crate::input::InputEvent;
use crate::wall::{Preset, WallDesc};

/// Headset to host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello(Hello),
    /// Pairing, first message: SPAKE2 (see crate::pair).
    PairStart { spake: Vec<u8> },
    /// Pairing, last message: proof that we derived the same key.
    PairConfirm { mac: [u8; 32] },
    Start(StartRequest),
    Input(InputEvent),
    /// Where the fovea should be now (wall pixels): sent on change and every
    /// 100 ms while foveated.
    Fovea { cx: i32, cy: i32 },
    /// Frames were lost: send a keyframe.
    RequestIdr,
    /// For the round-trip time; answered with Pong.
    Ping { t_us: u64 },
    /// Every few seconds while streaming.
    Stats(ClientStats),
    /// End the stream. `keep_wall`: leave the virtual monitors up for a
    /// later session (else the host removes them and restores the screens).
    Stop { keep_wall: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// Shown on the PC (pairing, status).
    pub name: String,
    /// Whether the headset trusts this host's key (pinned from pairing).
    pub trusts_host: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StartRequest {
    /// The preset to stream; None or unknown: the one at `display_hz`.
    pub preset: Option<Preset>,
    /// The headset's refresh rate.
    pub display_hz: f32,
    /// Foveated streaming, if wanted.
    pub foveation: Option<FoveaParams>,
    /// Video bitrate; None: the host's choice for the stream size.
    pub bitrate_kbps: Option<u32>,
    pub audio: bool,
    /// The largest UDP payload the headset wants (bytes).
    pub max_datagram: u16,
    /// The UDP port the headset receives media on (the host learns its
    /// address from the headset's UDP hello too).
    pub media_port: u16,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ClientStats {
    pub frames_received: u64,
    pub frames_lost: u64,
    pub frames_decoded: u64,
    pub frames_shown: u64,
    pub fec_recovered: u64,
}

/// Host to headset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostMsg {
    Welcome(Welcome),
    /// Pairing: no PIN entered on the PC yet; the host keeps the request
    /// open (until `framewall pair PIN` or a timeout).
    PairWaiting,
    /// Pairing: the host's SPAKE2 message (a PIN was entered).
    PairSpake { spake: Vec<u8> },
    /// Pairing done: `mac` proves the host has the same key; Err: why not.
    PairResult(Result<[u8; 32], String>),
    Started(Started),
    /// The PC's rumble for the gamepad, 0..65535 per motor (low frequency =
    /// left controller, high = right).
    Rumble { low: u16, high: u16 },
    Pong { t_us: u64 },
    /// The host ended the stream (or refused to start one).
    Stopped { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u32,
    /// "<PC name> wall".
    pub host_name: String,
    /// Whether the host trusts this headset's key (paired before).
    pub paired: bool,
    pub presets: Vec<Preset>,
    /// A wall left running (Stop with keep_wall), which Start resumes.
    pub running: Option<Preset>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Started {
    pub preset: Preset,
    pub wall: WallDesc,
    pub video: VideoDesc,
    pub audio: Option<AudioDesc>,
    /// The host's UDP media port.
    pub media_port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    Hevc,
    H264,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VideoDesc {
    pub codec: Codec,
    /// The picture size (the wall's, or the foveated plan's).
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    /// Foveated: each frame's header says where its fovea is.
    pub fovea: Option<FoveaPlan>,
    /// What the encoder is ("hevc_vaapi on Intel Arc", ...), for the menu.
    pub encoder: String,
}

/// 16-bit little-endian interleaved PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDesc {
    pub rate: u32,
    pub channels: u16,
    /// Samples per channel in each packet.
    pub frame_samples: u16,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let m = ClientMsg::Start(StartRequest {
            preset: Some("2 1920x1080 144".parse().unwrap()),
            display_hz: 144.0,
            foveation: Some(FoveaParams::default()),
            bitrate_kbps: None,
            audio: true,
            max_datagram: 1400,
            media_port: 0,
        });
        let b = postcard::to_allocvec(&m).unwrap();
        assert_eq!(postcard::from_bytes::<ClientMsg>(&b).unwrap(), m);
        let h = HostMsg::PairResult(Err("wrong PIN".into()));
        let b = postcard::to_allocvec(&h).unwrap();
        assert_eq!(postcard::from_bytes::<HostMsg>(&b).unwrap(), h);
    }
}

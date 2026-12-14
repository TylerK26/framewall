//! The PC's sound: a PipeWire capture stream of the default output's
//! monitor (stream.capture.sink), 48 kHz stereo S16LE. It follows the
//! default output when that changes (the session manager moves it).

use framewall_host_api::{AudioSink, Result, Running, AUDIO_CHANNELS, AUDIO_RATE};
use pipewire as pw;
use pw::{properties::properties, spa};

use crate::pw::{pod_bytes, PwThread};

struct Capture {
    _thread: PwThread,
}

pub fn start(sink: AudioSink) -> Result<Box<dyn Running>> {
    let thread = PwThread::spawn("framewall-audio")?;
    let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<(), String>>();
    thread.run(move |ctx| {
        let r = (|| -> std::result::Result<(), pw::Error> {
            let props = properties! {
                *pw::keys::MEDIA_TYPE => "Audio",
                *pw::keys::MEDIA_CATEGORY => "Capture",
                *pw::keys::MEDIA_ROLE => "Music",
                *pw::keys::STREAM_CAPTURE_SINK => "true",
                *pw::keys::NODE_NAME => "framewall",
                *pw::keys::NODE_DESCRIPTION => "framewall (sound to the headset)",
                *pw::keys::APP_NAME => "framewall",
                *pw::keys::NODE_LATENCY => "480/48000",
            };
            let stream = pw::stream::StreamRc::new(ctx.core.clone(), "framewall-audio", props)?;
            struct Data {
                sink: AudioSink,
                samples: Vec<i16>,
            }
            let listener = stream
                .add_local_listener_with_user_data(Data { sink, samples: Vec::new() })
                .process(|stream, data| {
                    let Some(mut buffer) = stream.dequeue_buffer() else { return };
                    let datas = buffer.datas_mut();
                    let Some(d) = datas.first_mut() else { return };
                    let (offset, size) = (d.chunk().offset() as usize, d.chunk().size() as usize);
                    let Some(bytes) = d.data() else { return };
                    let end = (offset + size).min(bytes.len());
                    let bytes = &bytes[offset.min(end)..end];
                    data.samples.clear();
                    data.samples.extend(bytes.as_chunks::<2>().0.iter().map(|b| i16::from_le_bytes([b[0], b[1]])));
                    // whole frames only
                    let n = data.samples.len() / AUDIO_CHANNELS as usize * AUDIO_CHANNELS as usize;
                    if n > 0 {
                        (data.sink)(&data.samples[..n]);
                    }
                })
                .state_changed(|_, _, old, new| log::debug!("audio stream: {old:?} -> {new:?}"))
                .register()?;
            let mut info = spa::param::audio::AudioInfoRaw::new();
            info.set_format(spa::param::audio::AudioFormat::S16LE);
            info.set_rate(AUDIO_RATE);
            info.set_channels(AUDIO_CHANNELS as u32);
            let mut pos = [0u32; spa::param::audio::MAX_CHANNELS];
            pos[0] = libspa_sys_pos::FL;
            pos[1] = libspa_sys_pos::FR;
            info.set_position(pos);
            let bytes = pod_bytes(pw::spa::pod::Object {
                type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
                id: spa::param::ParamType::EnumFormat.as_raw(),
                properties: info.into(),
            });
            let mut params = [spa::pod::Pod::from_bytes(&bytes).unwrap()];
            stream.connect(
                spa::utils::Direction::Input,
                None,
                pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                &mut params,
            )?;
            ctx.keep.borrow_mut().push(Box::new((stream, listener)));
            Ok(())
        })();
        let _ = tx.send(r.map_err(|e| e.to_string()));
    })?;
    match rx.recv() {
        Ok(Ok(())) => Ok(Box::new(Capture { _thread: thread })),
        Ok(Err(e)) => Err(framewall_host_api::user_error(format!("can't capture the PC's sound: {e}"))),
        Err(_) => Err(framewall_host_api::user_error("the PipeWire thread stopped")),
    }
}

/// SPA channel positions (spa/param/audio/raw.h).
mod libspa_sys_pos {
    pub const FL: u32 = 3;
    pub const FR: u32 = 4;
}

#[cfg(test)]
mod tests {
    /// Listens to the default output for a second: `cargo test -- --ignored live_audio`.
    #[test]
    #[ignore]
    fn live_audio() {
        use std::sync::{Arc, Mutex};
        let got = Arc::new(Mutex::new((0usize, 0usize)));
        let g = got.clone();
        let cap = super::start(Box::new(move |s: &[i16]| {
            let mut g = g.lock().unwrap();
            g.0 += 1;
            g.1 += s.len();
        }))
        .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        drop(cap);
        let (calls, samples) = *got.lock().unwrap();
        eprintln!("{calls} callbacks, {samples} samples ({} frames/s)", samples / 2);
        assert!(calls > 0 && samples % 2 == 0);
    }
}

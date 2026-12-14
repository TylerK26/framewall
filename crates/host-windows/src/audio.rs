//! The PC's sound: WASAPI loopback of the default output, converted to
//! 48 kHz stereo s16 ([`crate::resample`]). Follows the default output when
//! it changes. While nothing plays, Windows' loopback delivers nothing:
//! silence is sent instead, so the headset's playback keeps its timing.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use framewall_host_api::{AudioSink, Running};
use log::{info, warn};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::*;

use crate::resample::{Converter, MixFormat, SampleFormat};

struct Capture {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub fn start(sink: AudioSink) -> Result<Box<dyn Running>> {
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let thread = std::thread::Builder::new()
        .name("audio".into())
        .spawn(move || run(sink, s))?;
    Ok(Box::new(Capture {
        stop,
        thread: Some(thread),
    }))
}

fn run(mut sink: AudioSink, stop: Arc<AtomicBool>) {
    if let Err(e) = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok() {
        warn!("audio: COM: {e}");
        return;
    }
    let mut said = String::new();
    while !stop.load(Ordering::Relaxed) {
        match Loopback::open() {
            Ok(mut lb) => {
                said.clear();
                if let Err(e) = lb.run(&mut sink, &stop) {
                    warn!("audio: {e}; reopening");
                }
            }
            Err(e) => {
                let msg = e.to_string();
                if msg != said {
                    warn!("audio: {msg}");
                    said = msg;
                }
                // Silence while there's no output device.
                for _ in 0..10 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    sink(&[0i16; 960]);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }
    unsafe { CoUninitialize() };
}

struct Loopback {
    enumerator: IMMDeviceEnumerator,
    device_id: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    conv: Converter,
}

fn default_device(e: &IMMDeviceEnumerator) -> Result<(IMMDevice, String)> {
    let dev = unsafe { e.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| anyhow::anyhow!("no default sound output: {}", e.message()))?;
    let id = unsafe {
        let p = dev.GetId()?;
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    };
    Ok((dev, id))
}

fn mix_format(f: &WAVEFORMATEX) -> Result<MixFormat> {
    let tag = f.wFormatTag as u32;
    let (float, mask) = if tag == WAVE_FORMAT_EXTENSIBLE {
        let x = unsafe { &*(f as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE) };
        let sub = x.SubFormat;
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            (true, x.dwChannelMask)
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            (false, x.dwChannelMask)
        } else {
            bail!("the sound output's format isn't PCM or float");
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT {
        (true, 0)
    } else if tag == WAVE_FORMAT_PCM {
        (false, 0)
    } else {
        bail!("the sound output's format ({tag:#x}) isn't PCM or float");
    };
    let format = match (float, f.wBitsPerSample) {
        (true, 32) => SampleFormat::F32,
        (false, 16) => SampleFormat::I16,
        (false, 24) => SampleFormat::I24,
        (false, 32) => SampleFormat::I32,
        (_, b) => bail!("the sound output's {b}-bit samples aren't supported"),
    };
    Ok(MixFormat {
        rate: f.nSamplesPerSec,
        channels: f.nChannels,
        format,
        block_align: f.nBlockAlign,
        channel_mask: mask,
    })
}

impl Loopback {
    fn open() -> Result<Loopback> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let (dev, device_id) = default_device(&enumerator)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let pf = client.GetMixFormat()?;
            let fmt = mix_format(&*pf);
            // 100 ms of buffer (in 100 ns units): plenty at a 5 ms poll.
            let init = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                1_000_000,
                0,
                pf,
                None,
            );
            CoTaskMemFree(Some(pf as *const _));
            let fmt = fmt?;
            init?;
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            info!(
                "audio: loopback of the default output ({} Hz, {} channels, {:?})",
                fmt.rate, fmt.channels, fmt.format
            );
            Ok(Loopback {
                enumerator,
                device_id,
                client,
                capture,
                conv: Converter::new(fmt),
            })
        }
    }

    fn run(&mut self, sink: &mut AudioSink, stop: &AtomicBool) -> Result<()> {
        let mut last_data = Instant::now();
        let mut silence_until = Instant::now();
        let mut last_check = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
            let mut got = false;
            loop {
                let n = unsafe { self.capture.GetNextPacketSize()? };
                if n == 0 {
                    break;
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                unsafe {
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?
                };
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let bytes = frames as usize * self.conv_block();
                let pcm = if silent {
                    self.conv.push(None, frames as usize)
                } else {
                    let d = unsafe { std::slice::from_raw_parts(data, bytes) };
                    self.conv.push(Some(d), frames as usize)
                };
                if !pcm.is_empty() {
                    sink(pcm);
                }
                unsafe { self.capture.ReleaseBuffer(frames)? };
                got = true;
            }
            let now = Instant::now();
            if got {
                last_data = now;
                silence_until = now;
            } else if now - last_data > Duration::from_millis(20) {
                // Nothing playing: silence, in 10 ms pieces, at real time.
                while silence_until + Duration::from_millis(10) <= now {
                    sink(&[0i16; 960]);
                    silence_until += Duration::from_millis(10);
                }
            }
            if now - last_check > Duration::from_secs(2) {
                last_check = now;
                if let Ok((_, id)) = default_device(&self.enumerator) {
                    if id != self.device_id {
                        info!("audio: the default output changed");
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn conv_block(&self) -> usize {
        self.conv.block_align()
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

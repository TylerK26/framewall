//! Desktop Duplication of every display in the wall, on one GPU, copied into
//! one picture (the canvas) as frames arrive; the mouse pointer is drawn over
//! a copy of it ([`Capture::picture`]).
//!
//! Displays on another GPU, and rotated ones, stay black.

use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use framewall_host_api::Rect;
use log::{info, warn};
use windows::core::Interface;
use windows::Win32::Foundation::E_ACCESSDENIED;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use super::gpu::{self, Gpu};
use crate::cursor::{self, ShapeKind};
use crate::layout::{Luid, OutputInfo};

/// The capture has to be set up again (a display changed size, ...).
#[derive(Debug)]
pub struct Reinit(pub String);

struct Part {
    name: String,
    /// Desktop coordinates.
    rect: Rect,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    retry_at: Instant,
    pointer_visible: bool,
    pointer: (i32, i32),
    pointer_time: i64,
}

struct CursorImage {
    alpha: ID3D11ShaderResourceView,
    invert: Option<ID3D11ShaderResourceView>,
    w: u32,
    h: u32,
}

pub struct Capture {
    region: Rect,
    parts: Vec<Part>,
    canvas: ID3D11Texture2D,
    canvas_srv: ID3D11ShaderResourceView,
    composed: ID3D11Texture2D,
    composed_rtv: ID3D11RenderTargetView,
    composed_srv: ID3D11ShaderResourceView,
    cursor: Option<CursorImage>,
    wait_index: usize,
    /// QPC time of the newest frame or pointer update taken.
    pub qpc: i64,
}

fn duplicate(
    output: &IDXGIOutput1,
    device: &ID3D11Device,
) -> windows::core::Result<IDXGIOutputDuplication> {
    if let Ok(o5) = output.cast::<IDXGIOutput5>() {
        if let Ok(d) = unsafe { o5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) } {
            return Ok(d);
        }
    }
    unsafe { output.DuplicateOutput(device) }
}

/// A QPC time as an Instant.
pub fn qpc_instant(qpc: i64) -> Instant {
    let now = Instant::now();
    if qpc == 0 {
        return now;
    }
    let (mut c, mut f) = (0i64, 0i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut c);
        let _ = QueryPerformanceFrequency(&mut f);
    }
    if f <= 0 || c < qpc {
        return now;
    }
    now.checked_sub(Duration::from_secs_f64((c - qpc) as f64 / f as f64))
        .unwrap_or(now)
}

impl Capture {
    /// Captures `region` from `outputs` on the GPU `luid` (`adapter`).
    pub fn new(
        gpu: &Gpu,
        adapter: &IDXGIAdapter1,
        luid: Luid,
        region: Rect,
        outputs: &[OutputInfo],
    ) -> Result<Capture> {
        let mut parts = Vec::new();
        for o in outputs
            .iter()
            .filter(|o| o.rect.intersect(&region).is_some())
        {
            if o.adapter != luid {
                warn!(
                    "{} is on another GPU ({}): it stays black",
                    o.name, o.adapter_description
                );
                continue;
            }
            if o.rotated {
                warn!(
                    "{} is rotated, which capture doesn't support: it stays black",
                    o.name
                );
                continue;
            }
            let Some(output) = crate::win::dxgi::output_by_name(adapter, &o.name) else {
                warn!("{} disappeared: it stays black", o.name);
                continue;
            };
            let dup = match duplicate(&output, &gpu.device) {
                Ok(d) => Some(d),
                Err(e) => {
                    warn!("can't capture {} yet: {}", o.name, e.message());
                    None
                }
            };
            info!(
                "capturing {} {}x{}+{}+{}",
                o.name, o.rect.w, o.rect.h, o.rect.x, o.rect.y
            );
            parts.push(Part {
                name: o.name.clone(),
                rect: o.rect,
                output,
                dup,
                retry_at: Instant::now() + Duration::from_secs(1),
                pointer_visible: false,
                pointer: (0, 0),
                pointer_time: 0,
            });
        }
        if parts.is_empty() {
            return Err(anyhow!(
                "no display to capture in the wall ({}x{}+{}+{})",
                region.w,
                region.h,
                region.x,
                region.y
            ));
        }
        let (w, h) = (region.w as u32, region.h as u32);
        let bind = D3D11_BIND_FLAG(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0);
        let canvas = gpu::texture(&gpu.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, bind, None)?;
        let composed = gpu::texture(&gpu.device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, bind, None)?;
        // Gaps and displays that can't be captured stay black.
        let canvas_rtv = gpu::rtv(&gpu.device, &canvas)?;
        unsafe {
            gpu.ctx
                .ClearRenderTargetView(&canvas_rtv, &[0.0, 0.0, 0.0, 1.0])
        };
        Ok(Capture {
            region,
            parts,
            canvas_srv: gpu::srv(&gpu.device, &canvas)?,
            canvas,
            composed_rtv: gpu::rtv(&gpu.device, &composed)?,
            composed_srv: gpu::srv(&gpu.device, &composed)?,
            composed,
            cursor: None,
            wait_index: 0,
            qpc: 0,
        })
    }

    fn set_cursor(
        &mut self,
        gpu: &Gpu,
        info: &DXGI_OUTDUPL_POINTER_SHAPE_INFO,
        data: &[u8],
    ) -> Result<()> {
        let Some(kind) = ShapeKind::from_dxgi(info.Type) else {
            self.cursor = None;
            return Ok(());
        };
        let Some(img) = cursor::convert(kind, info.Width, info.Height, info.Pitch, data) else {
            self.cursor = None;
            return Ok(());
        };
        let upload = |px: &[u32]| -> Result<ID3D11ShaderResourceView> {
            let bytes: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
            let t = gpu::texture(
                &gpu.device,
                img.width,
                img.height,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                D3D11_BIND_SHADER_RESOURCE,
                Some((&bytes, img.width * 4)),
            )?;
            gpu::srv(&gpu.device, &t)
        };
        self.cursor = Some(CursorImage {
            alpha: upload(&img.alpha)?,
            invert: img.invert.as_deref().map(upload).transpose()?,
            w: img.width,
            h: img.height,
        });
        Ok(())
    }

    /// Takes one display's next frame (if any, within `timeout_ms`) into the
    /// canvas, and its pointer updates. Returns (frame updated, pointer
    /// updated).
    fn acquire(
        &mut self,
        gpu: &Gpu,
        i: usize,
        timeout_ms: u32,
    ) -> std::result::Result<(bool, bool), Reinit> {
        let now = Instant::now();
        let part = &mut self.parts[i];
        let Some(dup) = part.dup.clone() else {
            if now >= part.retry_at {
                match duplicate(&part.output, &gpu.device) {
                    Ok(d) => {
                        info!("capturing {} again", part.name);
                        part.dup = Some(d);
                    }
                    Err(e) => {
                        // E_ACCESSDENIED: the secure desktop (UAC, lock screen).
                        if e.code() != E_ACCESSDENIED {
                            log::debug!("{}: {}", part.name, e.message());
                        }
                        part.retry_at = now + Duration::from_millis(500);
                    }
                }
            }
            return Ok((false, false));
        };
        let mut fi = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res: Option<IDXGIResource> = None;
        if let Err(e) = unsafe { dup.AcquireNextFrame(timeout_ms, &mut fi, &mut res) } {
            if e.code() == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok((false, false));
            }
            part.dup = None;
            part.retry_at = now;
            if e.code() == DXGI_ERROR_ACCESS_LOST {
                // A mode change, a full-screen program, the secure desktop...
                if let Ok(d) = unsafe { part.output.GetDesc() } {
                    let r = d.DesktopCoordinates;
                    let rect = Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top);
                    if rect != part.rect || !d.AttachedToDesktop.as_bool() {
                        return Err(Reinit(format!("{} changed", part.name)));
                    }
                }
            } else {
                warn!("{}: {}", part.name, e.message());
                part.retry_at = now + Duration::from_secs(1);
            }
            return Ok((false, false));
        }
        let result = self.take_frame(gpu, i, &dup, &fi, res);
        unsafe {
            let _ = dup.ReleaseFrame();
        }
        result
    }

    fn take_frame(
        &mut self,
        gpu: &Gpu,
        i: usize,
        dup: &IDXGIOutputDuplication,
        fi: &DXGI_OUTDUPL_FRAME_INFO,
        res: Option<IDXGIResource>,
    ) -> std::result::Result<(bool, bool), Reinit> {
        let mut mouse = false;
        let mut frame = false;
        self.qpc = self.qpc.max(fi.LastPresentTime).max(fi.LastMouseUpdateTime);
        if fi.PointerShapeBufferSize > 0 {
            let mut buf = vec![0u8; fi.PointerShapeBufferSize as usize];
            let mut need = 0u32;
            let mut si = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
            match unsafe {
                dup.GetFramePointerShape(
                    buf.len() as u32,
                    buf.as_mut_ptr() as *mut _,
                    &mut need,
                    &mut si,
                )
            } {
                Ok(()) => {
                    if let Err(e) = self.set_cursor(gpu, &si, &buf) {
                        warn!("pointer shape: {e}");
                    }
                    mouse = true;
                }
                Err(e) => warn!("pointer shape: {}", e.message()),
            }
        }
        let part = &mut self.parts[i];
        if fi.LastMouseUpdateTime != 0 {
            part.pointer_visible = fi.PointerPosition.Visible.as_bool();
            part.pointer = (fi.PointerPosition.Position.x, fi.PointerPosition.Position.y);
            part.pointer_time = fi.LastMouseUpdateTime;
            mouse = true;
        }
        if fi.LastPresentTime != 0 {
            if let Some(tex) = res.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                let mut d = D3D11_TEXTURE2D_DESC::default();
                unsafe { tex.GetDesc(&mut d) };
                if d.Width as i32 != part.rect.w || d.Height as i32 != part.rect.h {
                    return Err(Reinit(format!("{} changed size", part.name)));
                }
                if d.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                    return Err(Reinit(format!(
                        "{} changed format ({})",
                        part.name, d.Format.0
                    )));
                }
                if let Some(ix) = part.rect.intersect(&self.region) {
                    let b = D3D11_BOX {
                        left: (ix.x - part.rect.x) as u32,
                        top: (ix.y - part.rect.y) as u32,
                        front: 0,
                        right: (ix.right() - part.rect.x) as u32,
                        bottom: (ix.bottom() - part.rect.y) as u32,
                        back: 1,
                    };
                    unsafe {
                        gpu.ctx.CopySubresourceRegion(
                            &self.canvas,
                            0,
                            (ix.x - self.region.x) as u32,
                            (ix.y - self.region.y) as u32,
                            0,
                            &tex,
                            0,
                            Some(&b),
                        )
                    };
                }
                frame = true;
            }
        }
        Ok((frame, mouse))
    }

    /// Whatever changed since the last call; if nothing did, waits up to
    /// `timeout` (a short slice per display at a time, so a change on any of
    /// them is seen quickly). Returns true if the picture changed.
    pub fn poll(&mut self, gpu: &Gpu, timeout: Duration) -> std::result::Result<bool, Reinit> {
        let mut changed = false;
        for i in 0..self.parts.len() {
            let (f, m) = self.acquire(gpu, i, 0)?;
            changed |= f || m;
        }
        let deadline = Instant::now() + timeout;
        while !changed {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let slice = if self.parts.len() == 1 {
                left
            } else {
                left.min(Duration::from_millis(2))
            };
            let i = self.wait_index % self.parts.len();
            self.wait_index += 1;
            let ms = slice.as_millis().clamp(1, u32::MAX as u128) as u32;
            let (f, m) = self.acquire(gpu, i, ms)?;
            if f || m {
                changed = true;
                // Take the others' changes into the same picture.
                for j in (0..self.parts.len()).filter(|&j| j != i) {
                    self.acquire(gpu, j, 0)?;
                }
            }
        }
        Ok(changed)
    }

    /// The picture to encode: the canvas, with the pointer on a copy of it.
    pub fn picture(&self, gpu: &Gpu) -> &ID3D11ShaderResourceView {
        let owner = self
            .parts
            .iter()
            .filter(|p| p.pointer_visible)
            .max_by_key(|p| p.pointer_time);
        let (Some(p), Some(c)) = (owner, &self.cursor) else {
            return &self.canvas_srv;
        };
        let x = p.rect.x + p.pointer.0 - self.region.x;
        let y = p.rect.y + p.pointer.1 - self.region.y;
        if x >= self.region.w || y >= self.region.h || x + c.w as i32 <= 0 || y + c.h as i32 <= 0 {
            return &self.canvas_srv;
        }
        unsafe { gpu.ctx.CopyResource(&self.composed, &self.canvas) };
        gpu.draw_cursor(&self.composed_rtv, &c.alpha, false, (x, y, c.w, c.h));
        if let Some(inv) = &c.invert {
            gpu.draw_cursor(&self.composed_rtv, inv, true, (x, y, c.w, c.h));
        }
        &self.composed_srv
    }
}

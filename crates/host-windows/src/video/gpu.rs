//! The D3D11 device on the capture GPU, and the passes that run on it:
//! drawing the mouse pointer over the wall, and the wall to NV12 (with the
//! foveation warp) into the encoder's frames.

use anyhow::{anyhow, Context, Result};
use windows::core::{Interface, PCSTR};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIAdapter1;

use crate::warp::WarpParams;

const SHADERS: &str = include_str!("shaders.hlsl");

/// The views of one NV12 texture (an encoder frame) to render into.
struct Nv12Target {
    texture: ID3D11Texture2D,
    index: u32,
    y: ID3D11RenderTargetView,
    uv: ID3D11RenderTargetView,
}

pub struct Gpu {
    pub device: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps_y: ID3D11PixelShader,
    ps_uv: ID3D11PixelShader,
    ps_cursor: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    warp: ID3D11Buffer,
    blend_alpha: ID3D11BlendState,
    blend_invert: ID3D11BlendState,
    targets: Vec<Nv12Target>,
}

fn compile(entry: &str, target: &str) -> Result<Vec<u8>> {
    let entry_c = std::ffi::CString::new(entry).unwrap();
    let target_c = std::ffi::CString::new(target).unwrap();
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    let r = unsafe {
        D3DCompile(
            SHADERS.as_ptr() as *const _,
            SHADERS.len(),
            PCSTR(c"framewall.hlsl".as_ptr() as *const u8),
            None,
            None::<&ID3DInclude>,
            PCSTR(entry_c.as_ptr() as *const u8),
            PCSTR(target_c.as_ptr() as *const u8),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    let blob_bytes = |b: &ID3DBlob| unsafe {
        std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec()
    };
    if let Err(e) = r {
        let msg = errors
            .as_ref()
            .map(|b| String::from_utf8_lossy(&blob_bytes(b)).into_owned())
            .unwrap_or_default();
        return Err(anyhow!("compiling shader {entry}: {} {msg}", e.message()));
    }
    Ok(blob_bytes(code.as_ref().ok_or_else(|| {
        anyhow!("compiling shader {entry}: no code")
    })?))
}

fn blend(src: D3D11_BLEND, dst: D3D11_BLEND) -> D3D11_BLEND_DESC {
    let mut d = D3D11_BLEND_DESC::default();
    d.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: src,
        DestBlend: dst,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ZERO,
        DestBlendAlpha: D3D11_BLEND_ONE,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    d
}

pub fn texture(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
    init: Option<(&[u8], u32)>,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if init.is_some() {
            D3D11_USAGE_IMMUTABLE
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: bind.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = init.map(|(d, pitch)| D3D11_SUBRESOURCE_DATA {
        pSysMem: d.as_ptr() as *const _,
        SysMemPitch: pitch,
        SysMemSlicePitch: 0,
    });
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, data.as_ref().map(|d| d as *const _), Some(&mut t))? };
    t.ok_or_else(|| anyhow!("CreateTexture2D returned nothing"))
}

pub fn srv(device: &ID3D11Device, t: &ID3D11Texture2D) -> Result<ID3D11ShaderResourceView> {
    let mut v = None;
    unsafe { device.CreateShaderResourceView(t, None, Some(&mut v))? };
    v.ok_or_else(|| anyhow!("CreateShaderResourceView returned nothing"))
}

pub fn rtv(device: &ID3D11Device, t: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
    let mut v = None;
    unsafe { device.CreateRenderTargetView(t, None, Some(&mut v))? };
    v.ok_or_else(|| anyhow!("CreateRenderTargetView returned nothing"))
}

/// A plane of an NV12 texture (array slice `index`) as a render target.
fn plane_rtv(
    device: &ID3D11Device,
    t: &ID3D11Texture2D,
    format: DXGI_FORMAT,
    index: u32,
) -> Result<ID3D11RenderTargetView> {
    let mut td = D3D11_TEXTURE2D_DESC::default();
    unsafe { t.GetDesc(&mut td) };
    let mut d = D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ..Default::default()
    };
    if td.ArraySize > 1 {
        d.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
        d.Anonymous.Texture2DArray = D3D11_TEX2D_ARRAY_RTV {
            MipSlice: 0,
            FirstArraySlice: index,
            ArraySize: 1,
        };
    } else {
        d.ViewDimension = D3D11_RTV_DIMENSION_TEXTURE2D;
        d.Anonymous.Texture2D = D3D11_TEX2D_RTV { MipSlice: 0 };
    }
    let mut v = None;
    unsafe { device.CreateRenderTargetView(t, Some(&d), Some(&mut v))? };
    v.ok_or_else(|| anyhow!("CreateRenderTargetView returned nothing"))
}

fn viewport(x: f32, y: f32, w: f32, h: f32) -> D3D11_VIEWPORT {
    D3D11_VIEWPORT {
        TopLeftX: x,
        TopLeftY: y,
        Width: w,
        Height: h,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }
}

impl Gpu {
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Gpu> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let create = |flags: D3D11_CREATE_DEVICE_FLAG| {
            let mut device = None;
            let mut ctx = None;
            unsafe {
                D3D11CreateDevice(
                    adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut ctx),
                )
            }
            .map(|()| (device, ctx))
        };
        // Video support (for Quick Sync's surfaces) if the driver has it.
        let (device, ctx) =
            create(D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
                .or_else(|_| create(D3D11_CREATE_DEVICE_BGRA_SUPPORT))
                .context("creating the D3D11 device")?;
        let device: ID3D11Device = device.ok_or_else(|| anyhow!("no D3D11 device"))?;
        let ctx: ID3D11DeviceContext = ctx.ok_or_else(|| anyhow!("no D3D11 context"))?;
        // FFmpeg's encoders use the device too.
        if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let vs_code = compile("main_vs", "vs_5_0")?;
        let mut vs = None;
        unsafe { device.CreateVertexShader(&vs_code, None, Some(&mut vs))? };
        let ps = |entry: &str| -> Result<ID3D11PixelShader> {
            let code = compile(entry, "ps_5_0")?;
            let mut p = None;
            unsafe { device.CreatePixelShader(&code, None, Some(&mut p))? };
            p.ok_or_else(|| anyhow!("no pixel shader {entry}"))
        };
        let (ps_y, ps_uv, ps_cursor) = (ps("y_ps")?, ps("uv_ps")?, ps("cursor_ps")?);

        let sd = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler = None;
        unsafe { device.CreateSamplerState(&sd, Some(&mut sampler))? };

        let bd = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<WarpParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut warp = None;
        unsafe { device.CreateBuffer(&bd, None, Some(&mut warp))? };

        let mut blend_alpha = None;
        let mut blend_invert = None;
        unsafe {
            device.CreateBlendState(
                &blend(D3D11_BLEND_SRC_ALPHA, D3D11_BLEND_INV_SRC_ALPHA),
                Some(&mut blend_alpha),
            )?;
            // out = src * (1 - dst) + dst * (1 - src): white inverts, black keeps.
            device.CreateBlendState(
                &blend(D3D11_BLEND_INV_DEST_COLOR, D3D11_BLEND_INV_SRC_COLOR),
                Some(&mut blend_invert),
            )?;
        }
        let some = |what: &str| anyhow!("D3D11 returned no {what}");
        Ok(Gpu {
            vs: vs.ok_or_else(|| some("vertex shader"))?,
            ps_y,
            ps_uv,
            ps_cursor,
            sampler: sampler.ok_or_else(|| some("sampler"))?,
            warp: warp.ok_or_else(|| some("buffer"))?,
            blend_alpha: blend_alpha.ok_or_else(|| some("blend state"))?,
            blend_invert: blend_invert.ok_or_else(|| some("blend state"))?,
            device,
            ctx,
            targets: Vec::new(),
        })
    }

    fn unbind(&self) {
        unsafe {
            self.ctx.OMSetRenderTargets(Some(&[None]), None);
            self.ctx.PSSetShaderResources(0, Some(&[None]));
            self.ctx.OMSetBlendState(None, None, 0xFFFF_FFFF);
        }
    }

    /// Draws a pointer image at (x, y) of `target`: alpha blended, or
    /// inverting what's under its white pixels.
    /// `rect`: x, y, width, height.
    pub fn draw_cursor(
        &self,
        target: &ID3D11RenderTargetView,
        image: &ID3D11ShaderResourceView,
        invert: bool,
        rect: (i32, i32, u32, u32),
    ) {
        let (x, y, w, h) = rect;
        unsafe {
            let c = &self.ctx;
            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetShader(&self.ps_cursor, None);
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.PSSetShaderResources(0, Some(&[Some(image.clone())]));
            c.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
            c.OMSetBlendState(
                if invert {
                    &self.blend_invert
                } else {
                    &self.blend_alpha
                },
                None,
                0xFFFF_FFFF,
            );
            c.RSSetViewports(Some(&[viewport(x as f32, y as f32, w as f32, h as f32)]));
            c.Draw(3, 0);
        }
        self.unbind();
    }

    fn nv12_target(&mut self, texture: &ID3D11Texture2D, index: u32) -> Result<usize> {
        if let Some(i) = self
            .targets
            .iter()
            .position(|t| t.texture == *texture && t.index == index)
        {
            return Ok(i);
        }
        if self.targets.len() >= 32 {
            // The encoder's pool changed: forget the old frames.
            self.targets.clear();
        }
        self.targets.push(Nv12Target {
            y: plane_rtv(&self.device, texture, DXGI_FORMAT_R8_UNORM, index)?,
            uv: plane_rtv(&self.device, texture, DXGI_FORMAT_R8G8_UNORM, index)?,
            texture: texture.clone(),
            index,
        });
        Ok(self.targets.len() - 1)
    }

    /// The wall (`source`) to NV12 in `texture` (array slice `index`),
    /// `w` x `h`, warped with `warp`.
    pub fn convert(
        &mut self,
        source: &ID3D11ShaderResourceView,
        texture: &ID3D11Texture2D,
        index: u32,
        w: u32,
        h: u32,
        warp: &WarpParams,
    ) -> Result<()> {
        let t = self.nv12_target(texture, index)?;
        let (y, uv) = (self.targets[t].y.clone(), self.targets[t].uv.clone());
        self.convert_planes(source, &y, &uv, w, h, warp)
    }

    /// The same into two render targets: Y (`w` x `h`, one channel) and UV
    /// (half size, two channels).
    pub fn convert_planes(
        &self,
        source: &ID3D11ShaderResourceView,
        y: &ID3D11RenderTargetView,
        uv: &ID3D11RenderTargetView,
        w: u32,
        h: u32,
        warp: &WarpParams,
    ) -> Result<()> {
        unsafe {
            let c = &self.ctx;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            c.Map(&self.warp, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))?;
            std::ptr::copy_nonoverlapping(
                warp as *const WarpParams as *const u8,
                m.pData as *mut u8,
                std::mem::size_of::<WarpParams>(),
            );
            c.Unmap(&self.warp, 0);

            c.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            c.VSSetShader(&self.vs, None);
            c.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            c.PSSetConstantBuffers(0, Some(&[Some(self.warp.clone())]));
            c.PSSetShaderResources(0, Some(&[Some(source.clone())]));
            c.OMSetBlendState(None, None, 0xFFFF_FFFF);

            c.OMSetRenderTargets(Some(&[Some(y.clone())]), None);
            c.RSSetViewports(Some(&[viewport(0.0, 0.0, w as f32, h as f32)]));
            c.PSSetShader(&self.ps_y, None);
            c.Draw(3, 0);

            c.OMSetRenderTargets(Some(&[Some(uv.clone())]), None);
            c.RSSetViewports(Some(&[viewport(0.0, 0.0, (w / 2) as f32, (h / 2) as f32)]));
            c.PSSetShader(&self.ps_uv, None);
            c.Draw(3, 0);
        }
        self.unbind();
        unsafe { self.ctx.Flush() };
        Ok(())
    }
}

//! The compute pass: captured screens -> (warped) wall -> NV12 in a linear
//! buffer, then (VA-API) copied into the encoder's surface.

use std::sync::Arc;

use anyhow::{bail, Context, Result};
use ash::vk;

use crate::gpu::{color_range, Buffer, BufferKind, Gpu, Image};

const SHADER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/compose.comp.spv"));
pub const MAX_SOURCES: usize = 8;
const SOURCE_SIZE: usize = 48; // std140: vec4, vec4, ivec4

/// One captured picture and where it goes.
pub struct Source<'a> {
    pub image: &'a Image,
    /// In the wall: x, y, w, h (wall pixels).
    pub rect: [f32; 4],
    /// The part of the texture: u0, v0, u1, v1.
    pub uv: [f32; 4],
    /// False: drawn black (e.g. a rotated output).
    pub shown: bool,
    pub flip: bool,
}

/// How the wall maps onto the picture.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Warp {
    /// The wall's size.
    pub wall: (i32, i32),
    /// Per axis: a, f, dl, foveated (0: plain scaling).
    pub ax: [i32; 4],
    pub ay: [i32; 4],
}

impl Warp {
    pub fn plain(wall_w: i32, wall_h: i32) -> Warp {
        Warp { wall: (wall_w, wall_h), ..Default::default() }
    }

    pub fn fovea(plan: &framewall_host_api::proto::fovea::FoveaPlan, c: (i32, i32)) -> Warp {
        let x = plan.axis_x(c.0);
        let y = plan.axis_y(c.1);
        Warp { wall: (plan.wall_w, plan.wall_h), ax: [x.a, x.f, x.dl, 1], ay: [y.a, y.f, y.dl, 1] }
    }
}

/// The two planes of an encoder surface (VA-API), as images to copy into.
#[derive(Clone, Copy)]
pub struct PlaneTargets {
    pub y: vk::Image,
    pub uv: vk::Image,
}

pub struct Composer {
    gpu: Arc<Gpu>,
    dsl: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    ubo: Buffer,
    pub out: Buffer,
    pub kind: BufferKind,
    dummy: Image,
    /// The picture (even).
    pub width: u32,
    pub height: u32,
    /// Bytes per row of both planes, and where the chroma plane starts.
    pub pitch: u32,
    pub uv_offset: u32,
}

impl Composer {
    pub fn new(gpu: &Arc<Gpu>, width: u32, height: u32, kind: BufferKind) -> Result<Composer> {
        let width = (width + 1) & !1;
        let height = (height + 1) & !1;
        let pitch = (width + 63) & !63;
        let uv_offset = pitch * height;
        let size = uv_offset as u64 * 3 / 2;
        let d = &gpu.device;
        let mut usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC;
        if kind == BufferKind::Export {
            usage |= vk::BufferUsageFlags::TRANSFER_DST;
        }
        let out = gpu.buffer(size, usage, kind)?;
        let ubo = gpu.buffer((MAX_SOURCES * SOURCE_SIZE) as u64, vk::BufferUsageFlags::UNIFORM_BUFFER, BufferKind::Host)?;
        let dummy = gpu.host_image(vk::Format::B8G8R8A8_UNORM, 1, 1)?;
        unsafe { std::ptr::write_bytes(dummy.mapped.add(dummy.offset as usize), 0, 4) };

        let bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .descriptor_count(MAX_SOURCES as u32)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
            vk::DescriptorSetLayoutBinding::default()
                .binding(2)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::COMPUTE),
        ];
        unsafe {
            let dsl = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)?;
            let ranges = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::COMPUTE).size(64)];
            let dsls = [dsl];
            let layout = d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default().set_layouts(&dsls).push_constant_ranges(&ranges),
                None,
            )?;
            let code: Vec<u32> = SHADER.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
            let module = d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None)?;
            let stage = vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::COMPUTE)
                .module(module)
                .name(c"main");
            let pipeline = d
                .create_compute_pipelines(
                    vk::PipelineCache::null(),
                    &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)],
                    None,
                )
                .map_err(|(_, e)| e)
                .context("creating the compose pipeline")?[0];
            d.destroy_shader_module(module, None);
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: MAX_SOURCES as u32 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
            ];
            let pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)?;
            let set = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&dsls))?[0];
            let sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::LINEAR)
                    .min_filter(vk::Filter::LINEAR)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            )?;
            let cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(gpu.qfi)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default().command_pool(cmd_pool).command_buffer_count(1),
            )?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let ubo_info = [vk::DescriptorBufferInfo { buffer: ubo.buffer, offset: 0, range: vk::WHOLE_SIZE }];
            let out_info = [vk::DescriptorBufferInfo { buffer: out.buffer, offset: 0, range: vk::WHOLE_SIZE }];
            d.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(1)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .buffer_info(&ubo_info),
                    vk::WriteDescriptorSet::default()
                        .dst_set(set)
                        .dst_binding(2)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .buffer_info(&out_info),
                ],
                &[],
            );
            Ok(Composer {
                gpu: gpu.clone(),
                dsl,
                layout,
                pipeline,
                pool,
                set,
                sampler,
                cmd_pool,
                cmd,
                fence,
                ubo,
                out,
                kind,
                dummy,
                width,
                height,
                pitch,
                uv_offset,
            })
        }
    }

    /// Draws the picture (and waits for the GPU to finish it). With
    /// `targets`, also copies it into an encoder surface's planes.
    pub fn compose(&mut self, sources: &[Source], warp: &Warp, targets: Option<PlaneTargets>) -> Result<()> {
        if sources.len() > MAX_SOURCES {
            bail!("more than {MAX_SOURCES} screens to capture");
        }
        let d = &self.gpu.device;
        // Uniforms
        let mut ubo = [0u8; MAX_SOURCES * SOURCE_SIZE];
        for (i, s) in sources.iter().enumerate() {
            let o = i * SOURCE_SIZE;
            for (k, v) in s.rect.iter().chain(s.uv.iter()).enumerate() {
                ubo[o + k * 4..o + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            ubo[o + 32..o + 36].copy_from_slice(&(s.shown as i32).to_le_bytes());
            ubo[o + 36..o + 40].copy_from_slice(&(s.flip as i32).to_le_bytes());
        }
        unsafe { std::ptr::copy_nonoverlapping(ubo.as_ptr(), self.ubo.mapped, ubo.len()) };
        self.ubo.flush()?;
        let infos: Vec<vk::DescriptorImageInfo> = (0..MAX_SOURCES)
            .map(|i| vk::DescriptorImageInfo {
                sampler: self.sampler,
                image_view: sources.get(i).map(|s| s.image.view).unwrap_or(self.dummy.view),
                image_layout: vk::ImageLayout::GENERAL,
            })
            .collect();
        unsafe {
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default()
                    .dst_set(self.set)
                    .dst_binding(0)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(&infos)],
                &[],
            );
        }
        let mut pc = [0i32; 16];
        pc[0] = warp.wall.0;
        pc[1] = warp.wall.1;
        pc[2] = self.width as i32;
        pc[3] = self.height as i32;
        pc[4..8].copy_from_slice(&warp.ax);
        pc[8..12].copy_from_slice(&warp.ay);
        pc[12] = sources.len() as i32;
        pc[13] = self.pitch as i32;
        pc[14] = self.uv_offset as i32;
        let pc_bytes: Vec<u8> = pc.iter().flat_map(|v| v.to_le_bytes()).collect();

        let cmd = self.cmd;
        let foreign = self.gpu.foreign;
        let qfi = self.gpu.qfi;
        unsafe {
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;

            // Take the pictures from their producers (and the dummy).
            let mut acquire: Vec<vk::ImageMemoryBarrier> = Vec::new();
            for s in sources {
                let shared = s.image.fd.is_some();
                acquire.push(
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        .old_layout(s.image.old_layout())
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(if shared && s.image.ready.get() { foreign } else { vk::QUEUE_FAMILY_IGNORED })
                        .dst_queue_family_index(if shared && s.image.ready.get() { qfi } else { vk::QUEUE_FAMILY_IGNORED })
                        .image(s.image.image)
                        .subresource_range(color_range()),
                );
            }
            if !self.dummy.ready.get() {
                acquire.push(
                    vk::ImageMemoryBarrier::default()
                        .dst_access_mask(vk::AccessFlags::SHADER_READ)
                        .old_layout(self.dummy.old_layout())
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(self.dummy.image)
                        .subresource_range(color_range()),
                );
            }
            let out_acquire = [vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::empty())
                .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                .src_queue_family_index(if self.kind == BufferKind::Export { vk::QUEUE_FAMILY_EXTERNAL } else { vk::QUEUE_FAMILY_IGNORED })
                .dst_queue_family_index(if self.kind == BufferKind::Export { qfi } else { vk::QUEUE_FAMILY_IGNORED })
                .buffer(self.out.buffer)
                .size(vk::WHOLE_SIZE)];
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &out_acquire,
                &acquire,
            );

            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::COMPUTE, self.pipeline);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::COMPUTE, self.layout, 0, &[self.set], &[]);
            d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::COMPUTE, 0, &pc_bytes);
            let gx = self.width.div_ceil(4).div_ceil(8);
            let gy = self.height.div_ceil(2).div_ceil(8);
            d.cmd_dispatch(cmd, gx, gy, 1);

            // The picture: to the encoder's surface, the CPU or CUDA.
            let (dst_stage, dst_access) = match (targets.is_some(), self.kind) {
                (true, _) => (vk::PipelineStageFlags::TRANSFER, vk::AccessFlags::TRANSFER_READ),
                (false, BufferKind::Host) => (vk::PipelineStageFlags::HOST, vk::AccessFlags::HOST_READ),
                _ => (vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::AccessFlags::empty()),
            };
            let export = self.kind == BufferKind::Export && targets.is_none();
            let out_release = [vk::BufferMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .dst_access_mask(dst_access)
                .src_queue_family_index(if export { qfi } else { vk::QUEUE_FAMILY_IGNORED })
                .dst_queue_family_index(if export { vk::QUEUE_FAMILY_EXTERNAL } else { vk::QUEUE_FAMILY_IGNORED })
                .buffer(self.out.buffer)
                .size(vk::WHOLE_SIZE)];
            // Give the pictures back.
            let release: Vec<vk::ImageMemoryBarrier> = sources
                .iter()
                .filter(|s| s.image.fd.is_some())
                .map(|s| {
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::SHADER_READ)
                        .old_layout(vk::ImageLayout::GENERAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(qfi)
                        .dst_queue_family_index(foreign)
                        .image(s.image.image)
                        .subresource_range(color_range())
                })
                .collect();
            d.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COMPUTE_SHADER,
                dst_stage | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &out_release,
                &release,
            );

            if let Some(t) = targets {
                let to_dst = |image| {
                    vk::ImageMemoryBarrier::default()
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::UNDEFINED)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(image)
                        .subresource_range(color_range())
                };
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_dst(t.y), to_dst(t.uv)],
                );
                let sub = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
                d.cmd_copy_buffer_to_image(
                    cmd,
                    self.out.buffer,
                    t.y,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::BufferImageCopy::default()
                        .buffer_offset(0)
                        .buffer_row_length(self.pitch)
                        .buffer_image_height(self.height)
                        .image_subresource(sub)
                        .image_extent(vk::Extent3D { width: self.width, height: self.height, depth: 1 })],
                );
                d.cmd_copy_buffer_to_image(
                    cmd,
                    self.out.buffer,
                    t.uv,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[vk::BufferImageCopy::default()
                        .buffer_offset(self.uv_offset as u64)
                        .buffer_row_length(self.pitch / 2)
                        .buffer_image_height(self.height / 2)
                        .image_subresource(sub)
                        .image_extent(vk::Extent3D { width: self.width / 2, height: self.height / 2, depth: 1 })],
                );
                let to_foreign = |image| {
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_queue_family_index(qfi)
                        .dst_queue_family_index(foreign)
                        .image(image)
                        .subresource_range(color_range())
                };
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[to_foreign(t.y), to_foreign(t.uv)],
                );
            }
            d.end_command_buffer(cmd)?;
            let cmds = [cmd];
            d.queue_submit(self.gpu.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence)?;
            let waited = d.wait_for_fences(&[self.fence], true, 2_000_000_000);
            d.reset_fences(&[self.fence])?;
            waited.context("waiting for the GPU")?;
        }
        for s in sources {
            s.image.ready.set(true);
        }
        self.out.invalidate()?;
        self.dummy.ready.set(true);
        Ok(())
    }

    /// Host buffers: the picture (luma rows, then interleaved chroma rows,
    /// `pitch` bytes apart).
    pub fn pixels(&self) -> Option<&[u8]> {
        if self.out.mapped.is_null() {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(self.out.mapped, self.out.size as usize) })
    }
}

impl Drop for Composer {
    fn drop(&mut self) {
        let d = &self.gpu.device;
        unsafe {
            let _ = d.device_wait_idle();
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.dsl, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drm;

    fn gpu() -> Option<Arc<Gpu>> {
        let node = drm::boot_vga_render_node()?;
        match Gpu::new(&node) {
            Ok(g) => Some(g),
            Err(e) => {
                eprintln!("no GPU to test on: {e:#}");
                None
            }
        }
    }

    fn solid(gpu: &Arc<Gpu>, w: u32, h: u32, bgra: [u8; 4]) -> Image {
        let img = gpu.host_image(ash::vk::Format::B8G8R8A8_UNORM, w, h).unwrap();
        for y in 0..h as usize {
            for x in 0..w as usize {
                let o = img.offset as usize + y * img.pitch as usize + x * 4;
                unsafe { std::ptr::copy_nonoverlapping(bgra.as_ptr(), img.mapped.add(o), 4) };
            }
        }
        img
    }

    fn src(image: &Image, rect: [f32; 4]) -> Source<'_> {
        Source { image, rect, uv: [0.0, 0.0, 1.0, 1.0], shown: true, flip: false }
    }

    /// (Y, U, V) at a picture pixel.
    fn yuv(c: &Composer, x: u32, y: u32) -> (u8, u8, u8) {
        let p = c.pixels().unwrap();
        let uv = (c.uv_offset + (y / 2) * c.pitch + x / 2 * 2) as usize;
        (p[(y * c.pitch + x) as usize], p[uv], p[uv + 1])
    }

    #[test]
    fn places_screens_and_converts() {
        let Some(gpu) = gpu() else { return };
        let red = solid(&gpu, 64, 32, [0, 0, 255, 255]);
        let blue = solid(&gpu, 128, 64, [255, 0, 0, 255]); // scale 2: drawn at 64x32
        let white = solid(&gpu, 64, 32, [255, 255, 255, 255]);
        let mut c = Composer::new(&gpu, 256, 32, BufferKind::Host).unwrap();
        let mut hidden = src(&white, [192.0, 0.0, 64.0, 32.0]);
        hidden.shown = false;
        let sources = [src(&red, [0.0, 0.0, 64.0, 32.0]), src(&blue, [64.0, 0.0, 64.0, 32.0]), hidden];
        c.compose(&sources, &Warp::plain(256, 32), None).unwrap();
        // BT.709 limited range
        assert_eq!(yuv(&c, 10, 10), (63, 102, 240)); // red
        assert_eq!(yuv(&c, 100, 10), (32, 240, 118)); // blue
        assert_eq!(yuv(&c, 150, 10), (16, 128, 128)); // nothing there: black
        assert_eq!(yuv(&c, 200, 10), (16, 128, 128)); // not shown: black
        // Again, now that the images have been through a frame.
        c.compose(&sources[..1], &Warp::plain(256, 32), None).unwrap();
        assert_eq!(yuv(&c, 10, 10), (63, 102, 240));
        assert_eq!(yuv(&c, 100, 10), (16, 128, 128));
    }

    #[test]
    fn warps_around_the_fovea() {
        use framewall_host_api::proto::fovea::{FoveaParams, FoveaPlan};
        let Some(gpu) = gpu() else { return };
        // Left half white, right half black; the fovea on the left edge
        // keeps it 1:1, so the boundary lands where the warp puts x = 512.
        let white = solid(&gpu, 512, 128, [255, 255, 255, 255]);
        let plan = FoveaPlan::make(1024, 128, FoveaParams { scale: 0.5, fovea: 0.5 }).unwrap();
        let mut c = Composer::new(&gpu, plan.w as u32, plan.h as u32, BufferKind::Host).unwrap();
        let warp = Warp::fovea(&plan, (0, 64));
        c.compose(&[src(&white, [0.0, 0.0, 512.0, 128.0])], &warp, None).unwrap();
        let ax = plan.axis_x(0);
        let edge = ax.to_dest(512.0) as u32;
        assert_eq!(yuv(&c, 0, 10).0, 235);
        assert_eq!(yuv(&c, edge - 2, 10).0, 235);
        assert_eq!(yuv(&c, edge + 2, 10).0, 16);
        // 1:1 in the fovea: its first pixels are source pixels 0..f.
        assert_eq!((ax.a, ax.dl), (0, 0));
    }
}

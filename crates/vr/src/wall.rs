//! The wall on screen: decoded NV12 frames -> one sRGB "wall" swapchain
//! image (a single GPU pass: the decoder's dma-buf is sampled as YCbCr) ->
//! one OpenXR cylinder layer per panel, each showing its rectangle of the
//! wall. SteamVR composites the cylinders itself (good filtering, placed at
//! display time, so head motion stays smooth whatever the stream does).
//!
//! Behind them, a static projection layer: the dark void, or, with
//! passthrough, fully transparent (alpha 0, ALPHA_BLEND), so SteamVR shows
//! the room through it.
//!
//! Frames are converted on the renderer's own thread as soon as they are
//! decoded; the frame loop only adds the layers.

use std::io::Cursor;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;
use framewall_proto::fovea::FoveaPlan;
use framewall_proto::wall::Rect;
use openxr as xr;

use crate::fwlog;
use crate::layout::PanelPose;
use crate::math::Pose;
use crate::video::{Decoded, DecodedBuffers, Decoder};
use crate::xr::{Gpu, Layers, Swapchain, Xr};

static WALL_VERT: &[u8] = include_bytes!("../shaders/wall.vert.spv");
static WALL_FRAG: &[u8] = include_bytes!("../shaders/wall.frag.spv");

/// The void: very dark blue-grey (linear), so the panels' edges still read.
const VOID_COLOUR: [f32; 3] = [0.010, 0.011, 0.016];
const VOID_SIZE: i32 = 64;
const NV12: vk::Format = vk::Format::G8_B8R8_2PLANE_420_UNORM;
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Wall pixel -> decoder texture coordinate, for wall.frag.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Push {
    pub ax: [f32; 4],
    pub ay: [f32; 4],
    pub dl: [f32; 2],
    pub inv_tex: [f32; 2],
    pub maxd: [f32; 2],
}

/// The sizes `push_for` needs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Geometry {
    /// The wall (the swapchain).
    pub wall_w: i32,
    pub wall_h: i32,
    /// The stream's picture (from Started).
    pub pic_w: i32,
    pub pic_h: i32,
    /// The decoder's buffers: visible size and allocated rows.
    pub buf_w: i32,
    pub buf_h: i32,
    pub alloc_h: i32,
}

/// The shader's constants for one frame. Foveated frames carry their fovea
/// (FrameMeta.fovea); without one, the picture is the whole wall scaled.
pub fn push_for(g: &Geometry, plan: Option<&FoveaPlan>, fovea: Option<(i32, i32)>) -> Push {
    // The decoder may pad (HEVC rounds up to 8/16/32 rows): the picture is at
    // the top left of the buffer.
    let pw = g.pic_w.min(g.buf_w).max(1) as f32;
    let ph = g.pic_h.min(g.buf_h).max(1) as f32;
    let mut p = Push {
        ax: [g.wall_w as f32, pw, 0.0, 0.0],
        ay: [g.wall_h as f32, ph, 0.0, 0.0],
        dl: [0.0, 0.0],
        inv_tex: [1.0 / g.buf_w.max(1) as f32, 1.0 / g.alloc_h.max(1) as f32],
        maxd: [pw - 0.5, ph - 0.5],
    };
    if let (Some(plan), Some((cx, cy))) = (plan, fovea) {
        if g.buf_w >= plan.w && g.buf_h >= plan.h {
            let (x, y) = (plan.axis_x(cx), plan.axis_y(cy));
            p.ax = [x.s as f32, x.d as f32, x.a as f32, x.f as f32];
            p.ay = [y.s as f32, y.d as f32, y.a as f32, y.f as f32];
            p.dl = [x.dl as f32, y.dl as f32];
            p.maxd = [plan.w as f32 - 0.5, plan.h as f32 - 0.5];
        }
    }
    p
}

/// Frames converted since the last take: count, GPU time (sum, max),
/// decoded -> on the wall and received -> on the wall (sums), in ms.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub frames: u64,
    pub gpu_sum: f64,
    pub gpu_max: f64,
    pub latency_sum: f64,
    pub network_sum: f64,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    has_frame: AtomicBool,
    foveated: AtomicBool,
    stats: Mutex<Stats>,
}

pub struct Wall {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    converter: Option<Box<Converter>>,
    wall_sc: openxr::sys::Swapchain,
    void: [Swapchain; 2],
    clear: [Swapchain; 2],
}

struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    set: vk::DescriptorSet,
}

/// What the renderer's thread owns.
struct Converter {
    gpu: Arc<Gpu>,
    running: Arc<AtomicBool>,
    shared: Arc<Shared>,
    wall: Swapchain,
    geo: Geometry,
    plan: Option<FoveaPlan>,
    ycbcr: vk::SamplerYcbcrConversion,
    sampler: vk::Sampler,
    dsl: vk::DescriptorSetLayout,
    pool: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    pass: vk::RenderPass,
    pipe: vk::Pipeline,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    queries: vk::QueryPool,
    views: Vec<vk::ImageView>,
    fbs: Vec<vk::Framebuffer>,
    generation: u64,
    imports: Vec<Imported>,
    initialized: Vec<bool>,
    fovea_was: Option<bool>,
}

impl Wall {
    /// A `width` x `height` wall for a `pic_w` x `pic_h` stream (smaller
    /// when foveated, per `plan`).
    pub fn new(
        xr: &Xr,
        width: i32,
        height: i32,
        pic: (i32, i32),
        plan: Option<FoveaPlan>,
    ) -> Result<Wall> {
        let wall = xr.make_swapchain(
            width,
            height,
            xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
            false,
        )?;
        let wall_sc = wall.raw();
        let shared = Arc::new(Shared::default());
        let geo = Geometry {
            wall_w: width,
            wall_h: height,
            pic_w: pic.0,
            pic_h: pic.1,
            ..Default::default()
        };
        let conv = Converter::new(xr, wall, geo, plan, shared.clone())?;
        let void = [
            xr.solid_image(VOID_SIZE, VOID_COLOUR, 1.0)?,
            xr.solid_image(VOID_SIZE, VOID_COLOUR, 1.0)?,
        ];
        let clear = [
            xr.solid_image(VOID_SIZE, [0.0; 3], 0.0)?,
            xr.solid_image(VOID_SIZE, [0.0; 3], 0.0)?,
        ];
        Ok(Wall {
            shared,
            thread: None,
            converter: Some(Box::new(conv)),
            wall_sc,
            void,
            clear,
        })
    }

    /// Starts converting `decoder`'s frames as they come; stop() before the
    /// decoder stops.
    pub fn start(&mut self, decoder: Arc<Decoder>) {
        let Some(mut conv) = self.converter.take() else {
            return;
        };
        self.shared.stop.store(false, Relaxed);
        self.thread = Some(
            std::thread::Builder::new()
                .name("wall".into())
                .spawn(move || {
                    conv.run(&decoder);
                    drop(conv);
                })
                .expect("spawning the wall thread"),
        );
    }

    pub fn stop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.converter = None;
    }

    /// Whether the frames on the wall are foveated (the host is doing it).
    pub fn foveated(&self) -> bool {
        self.shared.foveated.load(Relaxed)
    }

    pub fn take_stats(&self) -> Stats {
        std::mem::take(&mut *self.shared.stats.lock().unwrap())
    }

    /// The background: the void, or transparent for passthrough.
    pub fn background(
        &self,
        layers: &mut Layers,
        space: &xr::Space,
        views: &[xr::View],
        passthrough: bool,
    ) {
        if views.len() < 2 {
            return;
        }
        let imgs = if passthrough { &self.clear } else { &self.void };
        layers.projection(space, views, [&imgs[0], &imgs[1]], passthrough);
    }

    /// One cylinder per panel: `cylinders` from math::cylinder_poses,
    /// `regions` the panels' rectangles in the wall. Nothing until the first
    /// frame is on the wall.
    pub fn panels(
        &self,
        layers: &mut Layers,
        space: &xr::Space,
        poses: &[PanelPose],
        cylinders: &[Pose],
        regions: &[Rect],
        radius: f32,
    ) {
        if !self.shared.has_frame.load(Relaxed) {
            return;
        }
        for ((p, c), r) in poses.iter().zip(cylinders).zip(regions) {
            layers.cylinder(
                space,
                self.wall_sc,
                (r.x, r.y, r.w, r.h),
                c,
                radius,
                p.width_m / radius,
                p.width_m / p.height_m,
            );
        }
    }
}

impl Drop for Wall {
    fn drop(&mut self) {
        self.stop();
    }
}

fn vkr<T>(r: ash::prelude::VkResult<T>, what: &str) -> Result<T> {
    r.map_err(|e| anyhow!("{what} failed ({e})"))
}

impl Converter {
    fn new(
        xr: &Xr,
        wall: Swapchain,
        geo: Geometry,
        plan: Option<FoveaPlan>,
        shared: Arc<Shared>,
    ) -> Result<Converter> {
        let gpu = xr.gpu.clone();
        let d = &gpu.device;
        // SAFETY: plain Vulkan object creation on our device; everything is
        // destroyed in Drop (null handles are skipped there).
        unsafe {
            let cmd_pool = vkr(
                d.create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(gpu.queue_family),
                    None,
                ),
                "command pool",
            )?;
            let mut c = Converter {
                gpu: gpu.clone(),
                running: xr.running.clone(),
                shared,
                wall,
                geo,
                plan,
                ycbcr: vk::SamplerYcbcrConversion::null(),
                sampler: vk::Sampler::null(),
                dsl: vk::DescriptorSetLayout::null(),
                pool: vk::DescriptorPool::null(),
                layout: vk::PipelineLayout::null(),
                pass: vk::RenderPass::null(),
                pipe: vk::Pipeline::null(),
                cmd_pool,
                cmd: vk::CommandBuffer::null(),
                fence: vk::Fence::null(),
                queries: vk::QueryPool::null(),
                views: Vec::new(),
                fbs: Vec::new(),
                generation: 0,
                imports: Vec::new(),
                initialized: Vec::new(),
                fovea_was: None,
            };
            c.cmd = vkr(
                d.allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(cmd_pool)
                        .level(vk::CommandBufferLevel::PRIMARY)
                        .command_buffer_count(1),
                ),
                "command buffer",
            )?[0];
            c.fence = vkr(
                d.create_fence(&vk::FenceCreateInfo::default(), None),
                "fence",
            )?;
            c.queries = vkr(
                d.create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2),
                    None,
                ),
                "query pool",
            )?;
            c.make_conversion()?;
            c.make_pipeline(xr.color_format)?;
            Ok(c)
        }
    }

    unsafe fn make_conversion(&mut self) -> Result<()> {
        let g = self.gpu.clone();
        let d = &g.device;
        // What the GPU can do with linear NV12: filter chroma linearly, use
        // co-sited chroma (HEVC's default: left-aligned horizontally).
        let mut feats = vk::FormatFeatureFlags::empty();
        {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
            {
                let mut fp = vk::FormatProperties2::default().push_next(&mut list);
                g.instance
                    .get_physical_device_format_properties2(g.phys, NV12, &mut fp);
            }
            let n = list.drm_format_modifier_count as usize;
            let mut mods = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut mods);
            {
                let mut fp = vk::FormatProperties2::default().push_next(&mut list);
                g.instance
                    .get_physical_device_format_properties2(g.phys, NV12, &mut fp);
            }
            for m in &mods {
                if m.drm_format_modifier == DRM_FORMAT_MOD_LINEAR {
                    feats = m.drm_format_modifier_tiling_features;
                }
            }
        }
        if !feats.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE) {
            bail!("the GPU can't sample linear NV12 images");
        }
        let linear =
            feats.contains(vk::FormatFeatureFlags::SAMPLED_IMAGE_YCBCR_CONVERSION_LINEAR_FILTER);
        let cosited = feats.contains(vk::FormatFeatureFlags::COSITED_CHROMA_SAMPLES);
        let filter = if linear {
            vk::Filter::LINEAR
        } else {
            vk::Filter::NEAREST
        };
        self.ycbcr = vkr(
            d.create_sampler_ycbcr_conversion(
                &vk::SamplerYcbcrConversionCreateInfo::default()
                    .format(NV12)
                    .ycbcr_model(vk::SamplerYcbcrModelConversion::YCBCR_709)
                    .ycbcr_range(vk::SamplerYcbcrRange::ITU_NARROW)
                    .x_chroma_offset(if cosited {
                        vk::ChromaLocation::COSITED_EVEN
                    } else {
                        vk::ChromaLocation::MIDPOINT
                    })
                    .y_chroma_offset(vk::ChromaLocation::MIDPOINT)
                    .chroma_filter(filter),
                None,
            ),
            "YCbCr conversion",
        )?;
        let mut yinfo = vk::SamplerYcbcrConversionInfo::default().conversion(self.ycbcr);
        self.sampler = vkr(
            d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .push_next(&mut yinfo)
                    .mag_filter(filter)
                    .min_filter(filter)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE),
                None,
            ),
            "sampler",
        )?;
        let samplers = [self.sampler];
        let binding = [vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT)
            .immutable_samplers(&samplers)];
        self.dsl = vkr(
            d.create_descriptor_set_layout(
                &vk::DescriptorSetLayoutCreateInfo::default().bindings(&binding),
                None,
            ),
            "descriptor set layout",
        )?;
        // A YCbCr image can take several descriptors: be generous.
        let sizes = [vk::DescriptorPoolSize {
            ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER,
            descriptor_count: 32 * 3,
        }];
        self.pool = vkr(
            d.create_descriptor_pool(
                &vk::DescriptorPoolCreateInfo::default()
                    .flags(vk::DescriptorPoolCreateFlags::FREE_DESCRIPTOR_SET)
                    .max_sets(32)
                    .pool_sizes(&sizes),
                None,
            ),
            "descriptor pool",
        )?;
        fwlog!(
            "wall: NV12 sampling with {} chroma filtering, {} chroma",
            if linear { "linear" } else { "nearest" },
            if cosited { "co-sited" } else { "centred" }
        );
        Ok(())
    }

    unsafe fn make_pipeline(&mut self, color_format: u32) -> Result<()> {
        let g = self.gpu.clone();
        let d = &g.device;
        let format = vk::Format::from_raw(color_format as i32);
        let at = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::DONT_CARE) // every pixel is written
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)]; // how OpenXR wants it back
        let refs = [vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        }];
        let sp = [vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(&refs)];
        self.pass = vkr(
            d.create_render_pass(
                &vk::RenderPassCreateInfo::default()
                    .attachments(&at)
                    .subpasses(&sp),
                None,
            ),
            "render pass",
        )?;
        let (w, h) = (self.geo.wall_w as u32, self.geo.wall_h as u32);
        for &img in &self.wall.images {
            let v = vkr(
                d.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(img)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(color_range()),
                    None,
                ),
                "wall image view",
            )?;
            self.views.push(v);
            let atts = [v];
            let f = vkr(
                d.create_framebuffer(
                    &vk::FramebufferCreateInfo::default()
                        .render_pass(self.pass)
                        .attachments(&atts)
                        .width(w)
                        .height(h)
                        .layers(1),
                    None,
                ),
                "wall framebuffer",
            )?;
            self.fbs.push(f);
        }
        let pcr = [vk::PushConstantRange {
            stage_flags: vk::ShaderStageFlags::FRAGMENT,
            offset: 0,
            size: std::mem::size_of::<Push>() as u32,
        }];
        let dsls = [self.dsl];
        self.layout = vkr(
            d.create_pipeline_layout(
                &vk::PipelineLayoutCreateInfo::default()
                    .set_layouts(&dsls)
                    .push_constant_ranges(&pcr),
                None,
            ),
            "pipeline layout",
        )?;
        let module = |bytes: &[u8]| -> Result<vk::ShaderModule> {
            let code = ash::util::read_spv(&mut Cursor::new(bytes)).context("SPIR-V")?;
            vkr(
                d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&code), None),
                "shader module",
            )
        };
        let vs = module(WALL_VERT)?;
        let fs = module(WALL_FRAG)?;
        let main = c"main";
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs)
                .name(main),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs)
                .name(main),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = [vk::Viewport {
            x: 0.0,
            y: 0.0,
            width: w as f32,
            height: h as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }];
        let sc = [vk::Rect2D {
            offset: vk::Offset2D { x: 0, y: 0 },
            extent: vk::Extent2D {
                width: w,
                height: h,
            },
        }];
        let vps = vk::PipelineViewportStateCreateInfo::default()
            .viewports(&vp)
            .scissors(&sc);
        let rs = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let cba = [vk::PipelineColorBlendAttachmentState::default()
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cba);
        let gpi = [vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vps)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .color_blend_state(&cbs)
            .layout(self.layout)
            .render_pass(self.pass)];
        let r = d.create_graphics_pipelines(vk::PipelineCache::null(), &gpi, None);
        d.destroy_shader_module(vs, None);
        d.destroy_shader_module(fs, None);
        self.pipe = r.map_err(|(_, e)| anyhow!("wall pipeline failed ({e})"))?[0];
        Ok(())
    }

    /// Imports the decoder's buffers (their fds become Vulkan's).
    unsafe fn import(&mut self, b: DecodedBuffers) -> Result<()> {
        let g = self.gpu.clone();
        let d = &g.device;
        self.geo.buf_w = b.width;
        self.geo.buf_h = b.height;
        self.geo.alloc_h = b.alloc_height;
        let count = b.fds.len();
        for owned in b.fds {
            let size = libc::lseek(owned.as_raw_fd(), 0, libc::SEEK_END);
            let fd = owned.into_raw_fd();
            let planes = [
                vk::SubresourceLayout {
                    offset: 0,
                    size: 0,
                    row_pitch: b.stride as u64,
                    array_pitch: 0,
                    depth_pitch: 0,
                },
                vk::SubresourceLayout {
                    offset: b.uv_offset as u64,
                    size: 0,
                    row_pitch: b.stride as u64,
                    array_pitch: 0,
                    depth_pitch: 0,
                },
            ];
            let mut modi = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(DRM_FORMAT_MOD_LINEAR)
                .plane_layouts(&planes);
            let mut ext = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let ici = vk::ImageCreateInfo::default()
                .push_next(&mut ext)
                .push_next(&mut modi)
                .image_type(vk::ImageType::TYPE_2D)
                .format(NV12)
                .extent(vk::Extent3D {
                    width: b.width as u32,
                    height: b.alloc_height as u32,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .initial_layout(vk::ImageLayout::UNDEFINED);
            let image = match d.create_image(&ici, None) {
                Ok(i) => i,
                Err(e) => {
                    libc::close(fd);
                    bail!("decoder image ({e})");
                }
            };
            let mut im = Imported {
                image,
                memory: vk::DeviceMemory::null(),
                view: vk::ImageView::null(),
                set: vk::DescriptorSet::null(),
            };
            let mut fdp = vk::MemoryFdPropertiesKHR::default();
            let _ = g.fd_ext.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd,
                &mut fdp,
            );
            let mr = d.get_image_memory_requirements(image);
            let bits = if fdp.memory_type_bits != 0 {
                mr.memory_type_bits & fdp.memory_type_bits
            } else {
                mr.memory_type_bits
            };
            let mut imp = vk::ImportMemoryFdInfoKHR::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
                .fd(fd);
            let mut ded = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let mai = vk::MemoryAllocateInfo::default()
                .push_next(&mut ded)
                .push_next(&mut imp)
                .allocation_size(if size > 0 { size as u64 } else { mr.size })
                .memory_type_index(g.memory_type(
                    if bits != 0 { bits } else { mr.memory_type_bits },
                    vk::MemoryPropertyFlags::empty(),
                ));
            match d.allocate_memory(&mai, None) {
                Ok(m) => im.memory = m,
                Err(e) => {
                    libc::close(fd);
                    self.imports.push(im);
                    bail!("decoder memory import ({e})");
                }
            }
            self.imports.push(im);
            let im = self.imports.last_mut().unwrap();
            vkr(
                d.bind_image_memory(im.image, im.memory, 0),
                "bind decoder image",
            )?;
            let mut yinfo = vk::SamplerYcbcrConversionInfo::default().conversion(self.ycbcr);
            im.view = vkr(
                d.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .push_next(&mut yinfo)
                        .image(im.image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(NV12)
                        .subresource_range(color_range()),
                    None,
                ),
                "decoder image view",
            )?;
            let dsls = [self.dsl];
            im.set = vkr(
                d.allocate_descriptor_sets(
                    &vk::DescriptorSetAllocateInfo::default()
                        .descriptor_pool(self.pool)
                        .set_layouts(&dsls),
                ),
                "descriptor set",
            )?[0];
            let ii = [vk::DescriptorImageInfo {
                sampler: vk::Sampler::null(),
                image_view: im.view,
                image_layout: vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL,
            }];
            let w = [vk::WriteDescriptorSet::default()
                .dst_set(im.set)
                .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                .image_info(&ii)];
            d.update_descriptor_sets(&w, &[]);
        }
        self.initialized = vec![false; self.imports.len()];
        fwlog!(
            "wall: imported {count} decoder buffers ({}x{}, stride {})",
            b.width,
            b.height,
            b.stride
        );
        Ok(())
    }

    unsafe fn drop_imports(&mut self) {
        let d = &self.gpu.device;
        for im in self.imports.drain(..) {
            if im.set != vk::DescriptorSet::null() {
                let _ = d.free_descriptor_sets(self.pool, &[im.set]);
            }
            if im.view != vk::ImageView::null() {
                d.destroy_image_view(im.view, None);
            }
            d.destroy_image(im.image, None);
            if im.memory != vk::DeviceMemory::null() {
                d.free_memory(im.memory, None);
            }
        }
        self.initialized.clear();
    }

    fn run(&mut self, decoder: &Decoder) {
        while !self.shared.stop.load(Relaxed) {
            if let Some(nb) = decoder.buffers_if_changed(self.generation) {
                // SAFETY: the queue is idle before the old images go.
                unsafe {
                    {
                        let _q = self.gpu.queue_mu.lock().unwrap();
                        let _ = self.gpu.device.queue_wait_idle(self.gpu.queue);
                    }
                    self.drop_imports();
                    self.generation = nb.generation;
                    if nb.generation != 0 {
                        if let Err(e) = self.import(nb) {
                            fwlog!("wall: {e:#}");
                            self.drop_imports();
                        }
                    }
                }
            }
            let Some(f) = decoder.wait_take(Duration::from_millis(20)) else {
                continue;
            };
            // Nothing on screen (headset off, app hidden): just recycle it.
            if !self.running.load(Relaxed)
                || f.generation != self.generation
                || f.index as usize >= self.imports.len()
            {
                decoder.give_back(&f);
                continue;
            }
            // SAFETY: valid objects; the buffer is ours until given back.
            unsafe { self.convert(decoder, &f) };
        }
    }

    unsafe fn convert(&mut self, decoder: &Decoder, f: &Decoded) {
        let g = self.gpu.clone();
        let d = &g.device;
        let acquired = {
            let _q = g.queue_mu.lock().unwrap();
            self.wall.sc.acquire_image()
        };
        let Ok(wi) = acquired else {
            decoder.give_back(f);
            return;
        };
        if self.wall.sc.wait_image(xr::Duration::INFINITE).is_err() {
            decoder.give_back(f);
            return;
        }
        let idx = f.index as usize;
        let cmd = self.cmd;
        let _ = d.begin_command_buffer(
            cmd,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        );
        d.cmd_reset_query_pool(cmd, self.queries, 0, 2);
        d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, self.queries, 0);
        // The decoder wrote this buffer: take it over from the "foreign" owner.
        let b = vk::ImageMemoryBarrier::default()
            .old_layout(if self.initialized[idx] {
                vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL
            } else {
                vk::ImageLayout::UNDEFINED
            })
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .dst_access_mask(vk::AccessFlags::SHADER_READ)
            .src_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT)
            .dst_queue_family_index(g.queue_family)
            .image(self.imports[idx].image)
            .subresource_range(color_range());
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[b],
        );
        self.initialized[idx] = true;
        let (w, h) = (self.geo.wall_w as u32, self.geo.wall_h as u32);
        d.cmd_begin_render_pass(
            cmd,
            &vk::RenderPassBeginInfo::default()
                .render_pass(self.pass)
                .framebuffer(self.fbs[wi as usize])
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: w,
                        height: h,
                    },
                }),
            vk::SubpassContents::INLINE,
        );
        d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipe);
        d.cmd_bind_descriptor_sets(
            cmd,
            vk::PipelineBindPoint::GRAPHICS,
            self.layout,
            0,
            &[self.imports[idx].set],
            &[],
        );
        let pc = self.push(f.fovea);
        let bytes = std::slice::from_raw_parts(
            &pc as *const Push as *const u8,
            std::mem::size_of::<Push>(),
        );
        d.cmd_push_constants(cmd, self.layout, vk::ShaderStageFlags::FRAGMENT, 0, bytes);
        d.cmd_draw(cmd, 3, 1, 0, 0);
        d.cmd_end_render_pass(cmd);
        // Give it back to the decoder.
        let b2 = b
            .src_access_mask(vk::AccessFlags::SHADER_READ)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .src_queue_family_index(g.queue_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_FOREIGN_EXT);
        d.cmd_pipeline_barrier(
            cmd,
            vk::PipelineStageFlags::FRAGMENT_SHADER,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            vk::DependencyFlags::empty(),
            &[],
            &[],
            &[b2],
        );
        d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.queries, 1);
        let _ = d.end_command_buffer(cmd);
        let cmds = [cmd];
        let r = {
            let _q = g.queue_mu.lock().unwrap();
            d.queue_submit(
                g.queue,
                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                self.fence,
            )
        };
        let mut gpu_ms = 0.0;
        if r.is_ok() {
            let _ = d.wait_for_fences(&[self.fence], true, u64::MAX);
            let _ = d.reset_fences(&[self.fence]);
            let mut ts = [0u64; 2];
            if d.get_query_pool_results(self.queries, 0, &mut ts, vk::QueryResultFlags::TYPE_64)
                .is_ok()
            {
                gpu_ms = ts[1].wrapping_sub(ts[0]) as f64 * g.timestamp_period as f64 / 1e6;
            }
        } else if let Err(e) = r {
            fwlog!("wall: submit failed ({e})");
        }
        decoder.give_back(f);
        {
            let _q = g.queue_mu.lock().unwrap();
            let _ = self.wall.sc.release_image();
        }
        if r.is_err() {
            return;
        }
        self.shared.has_frame.store(true, Relaxed);
        decoder.stats.shown.fetch_add(1, Relaxed);
        let now = Instant::now();
        let mut s = self.shared.stats.lock().unwrap();
        s.frames += 1;
        s.gpu_sum += gpu_ms;
        s.gpu_max = s.gpu_max.max(gpu_ms);
        s.latency_sum += now.duration_since(f.decoded_at).as_secs_f64() * 1e3;
        s.network_sum += now.duration_since(f.received).as_secs_f64() * 1e3;
    }

    fn push(&mut self, fovea: Option<(i32, i32)>) -> Push {
        if let Some(plan) = &self.plan {
            let on = fovea.is_some();
            if self.fovea_was != Some(on) {
                self.fovea_was = Some(on);
                match fovea {
                    Some((x, y)) => fwlog!(
                        "wall: foveated frames from the host (fovea at {x},{y}, {}x{} picture)",
                        plan.w,
                        plan.h
                    ),
                    None => fwlog!("wall: unwarped frames from the host"),
                }
            }
            self.shared.foveated.store(on, Relaxed);
        }
        push_for(&self.geo, self.plan.as_ref(), fovea)
    }
}

fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default()
        .aspect_mask(vk::ImageAspectFlags::COLOR)
        .level_count(1)
        .layer_count(1)
}

impl Drop for Converter {
    fn drop(&mut self) {
        let g = self.gpu.clone();
        let d = &g.device;
        // SAFETY: the device is idle before anything goes; null handles are
        // ignored by Vulkan's destroy calls.
        unsafe {
            {
                let _q = g.queue_mu.lock().unwrap();
                let _ = d.queue_wait_idle(g.queue);
            }
            self.drop_imports();
            for &f in &self.fbs {
                d.destroy_framebuffer(f, None);
            }
            for &v in &self.views {
                d.destroy_image_view(v, None);
            }
            d.destroy_query_pool(self.queries, None);
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
            d.destroy_pipeline(self.pipe, None);
            d.destroy_render_pass(self.pass, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_descriptor_set_layout(self.dsl, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_sampler_ycbcr_conversion(self.ycbcr, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use framewall_proto::fovea::FoveaParams;

    #[test]
    fn plain_scale_ignores_decoder_padding() {
        let g = Geometry {
            wall_w: 3840,
            wall_h: 1080,
            pic_w: 3840,
            pic_h: 1080,
            buf_w: 3840,
            buf_h: 1088,
            alloc_h: 1088,
        };
        let p = push_for(&g, None, None);
        assert_eq!(p.ax, [3840.0, 3840.0, 0.0, 0.0]);
        assert_eq!(p.ay, [1080.0, 1080.0, 0.0, 0.0]);
        assert_eq!(p.maxd, [3839.5, 1079.5]);
        assert!((p.inv_tex[1] - 1.0 / 1088.0).abs() < 1e-9);
    }

    #[test]
    fn foveated_frames_use_their_fovea() {
        let plan = FoveaPlan::make(5760, 1080, FoveaParams::default()).unwrap();
        let g = Geometry {
            wall_w: 5760,
            wall_h: 1080,
            pic_w: plan.w,
            pic_h: plan.h,
            buf_w: plan.w,
            buf_h: plan.h,
            alloc_h: plan.h,
        };
        let p = push_for(&g, Some(&plan), Some((3000, 500)));
        let x = plan.axis_x(3000);
        assert_eq!(p.ax, [x.s as f32, x.d as f32, x.a as f32, x.f as f32]);
        assert_eq!(p.dl[0], x.dl as f32);
        // No fovea in the frame: the whole wall, scaled.
        let q = push_for(&g, Some(&plan), None);
        assert_eq!(q.ax, [5760.0, plan.w as f32, 0.0, 0.0]);
    }

    #[test]
    fn push_layout_matches_the_shader() {
        assert_eq!(std::mem::size_of::<Push>(), 4 * (4 + 4 + 2 + 2 + 2));
    }
}

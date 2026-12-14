//! Vulkan on the compositor's GPU: DMA-BUF images (made for the compositor
//! to fill, or imported from it, PipeWire or VA-API) and buffers.

use std::cell::Cell;
use std::ffi::CStr;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use ash::vk;

use crate::drm::{self, Vendor};

pub struct Gpu {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub pdev: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue: vk::Queue,
    pub qfi: u32,
    pub mem_fd: ash::khr::external_memory_fd::Device,
    pub drm_mod: ash::ext::image_drm_format_modifier::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    /// The queue family other users of shared memory are "in".
    pub foreign: u32,
    pub node: PathBuf,
    pub vendor: Vendor,
    pub name: String,
    pub uuid: [u8; 16],
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

fn has_ext(exts: &[vk::ExtensionProperties], name: &CStr) -> bool {
    exts.iter().any(|e| e.extension_name_as_c_str().ok() == Some(name))
}

impl Gpu {
    /// Vulkan on the GPU behind this render node.
    pub fn new(node: &Path) -> Result<Arc<Gpu>> {
        let want = drm::rdev(node).ok_or_else(|| anyhow!("{} isn't a device", node.display()))?;
        let entry = unsafe { ash::Entry::load() }.context("loading Vulkan (libvulkan.so.1): install your GPU's Vulkan driver")?;
        let app = vk::ApplicationInfo::default()
            .application_name(c"framewall")
            .engine_name(c"framewall")
            .api_version(vk::API_VERSION_1_2);
        let instance = unsafe { entry.create_instance(&vk::InstanceCreateInfo::default().application_info(&app), None) }
            .context("creating a Vulkan instance")?;
        let result = Self::open(entry.clone(), instance.clone(), node, want);
        if result.is_err() {
            unsafe { instance.destroy_instance(None) };
        }
        result.map(Arc::new)
    }

    fn open(entry: ash::Entry, instance: ash::Instance, node: &Path, want: (u32, u32)) -> Result<Gpu> {
        let mut seen = Vec::new();
        for pdev in unsafe { instance.enumerate_physical_devices()? } {
            let exts = unsafe { instance.enumerate_device_extension_properties(pdev)? };
            let mut drm_props = vk::PhysicalDeviceDrmPropertiesEXT::default();
            let mut id = vk::PhysicalDeviceIDProperties::default();
            let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
            if has_ext(&exts, ash::ext::physical_device_drm::NAME) {
                props = props.push_next(&mut drm_props);
            }
            unsafe { instance.get_physical_device_properties2(pdev, &mut props) };
            let p = props.properties;
            let name = p.device_name_as_c_str().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let uuid = id.device_uuid;
            let found = drm_props.has_render != 0
                && (drm_props.render_major as u32, drm_props.render_minor as u32) == want;
            seen.push(format!("{name} ({}:{})", drm_props.render_major, drm_props.render_minor));
            if !found {
                continue;
            }
            if p.api_version < vk::API_VERSION_1_2 {
                bail!("{name}'s Vulkan driver is too old (needs Vulkan 1.2)");
            }
            let required = [
                ash::khr::external_memory_fd::NAME,
                ash::ext::external_memory_dma_buf::NAME,
                ash::ext::image_drm_format_modifier::NAME,
            ];
            for r in required {
                if !has_ext(&exts, r) {
                    bail!("{name}'s Vulkan driver lacks {}", r.to_string_lossy());
                }
            }
            let mut enable: Vec<*const i8> = required.iter().map(|n| n.as_ptr()).collect();
            let foreign = if has_ext(&exts, ash::ext::queue_family_foreign::NAME) {
                enable.push(ash::ext::queue_family_foreign::NAME.as_ptr());
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            };
            let families = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            let qfi = families
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::COMPUTE))
                .ok_or_else(|| anyhow!("{name} has no compute queue"))? as u32;
            let prio = [1.0f32];
            let qinfo = [vk::DeviceQueueCreateInfo::default().queue_family_index(qfi).queue_priorities(&prio)];
            let info = vk::DeviceCreateInfo::default().queue_create_infos(&qinfo).enabled_extension_names(&enable);
            let device = unsafe { instance.create_device(pdev, &info, None) }.context("creating the Vulkan device")?;
            let queue = unsafe { device.get_device_queue(qfi, 0) };
            let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };
            return Ok(Gpu {
                mem_fd: ash::khr::external_memory_fd::Device::new(&instance, &device),
                drm_mod: ash::ext::image_drm_format_modifier::Device::new(&instance, &device),
                _entry: entry,
                instance,
                pdev,
                device,
                queue,
                qfi,
                mem_props,
                foreign,
                node: node.to_path_buf(),
                vendor: drm::vendor(node),
                name,
                uuid,
            });
        }
        bail!(
            "no Vulkan device for {} ({}:{}); Vulkan sees: {}",
            node.display(),
            want.0,
            want.1,
            if seen.is_empty() { "nothing".to_string() } else { seen.join(", ") }
        )
    }

    pub fn memory_type(&self, bits: u32, flags: vk::MemoryPropertyFlags) -> Option<u32> {
        (0..self.mem_props.memory_type_count).find(|&i| {
            bits & (1 << i) != 0 && self.mem_props.memory_types[i as usize].property_flags.contains(flags)
        })
    }

    /// Single-plane DRM modifiers this GPU can use for `format` with
    /// `usage`, as DMA-BUFs it makes (`export`) or takes in.
    pub fn modifiers(&self, format: vk::Format, usage: vk::ImageUsageFlags, export: bool) -> Vec<u64> {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut fp = vk::FormatProperties2::default().push_next(&mut list);
        unsafe { self.instance.get_physical_device_format_properties2(self.pdev, format, &mut fp) };
        let n = list.drm_format_modifier_count as usize;
        let mut props = vec![vk::DrmFormatModifierPropertiesEXT::default(); n];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default().drm_format_modifier_properties(&mut props);
        let mut fp = vk::FormatProperties2::default().push_next(&mut list);
        unsafe { self.instance.get_physical_device_format_properties2(self.pdev, format, &mut fp) };
        let mut need = vk::FormatFeatureFlags::empty();
        if usage.contains(vk::ImageUsageFlags::SAMPLED) {
            need |= vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
        }
        if usage.contains(vk::ImageUsageFlags::TRANSFER_DST) {
            need |= vk::FormatFeatureFlags::TRANSFER_DST;
        }
        props
            .iter()
            .filter(|p| p.drm_format_modifier_plane_count == 1 && p.drm_format_modifier_tiling_features.contains(need))
            .map(|p| p.drm_format_modifier)
            .filter(|&m| self.modifier_usable(format, usage, m, export))
            .collect()
    }

    fn modifier_usable(&self, format: vk::Format, usage: vk::ImageUsageFlags, modifier: u64, export: bool) -> bool {
        let mut drm = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut ext = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(usage)
            .push_next(&mut drm)
            .push_next(&mut ext);
        let mut ext_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut ext_props);
        if unsafe { self.instance.get_physical_device_image_format_properties2(self.pdev, &info, &mut props) }.is_err() {
            return false;
        }
        let f = ext_props.external_memory_properties.external_memory_features;
        f.contains(if export { vk::ExternalMemoryFeatureFlags::EXPORTABLE } else { vk::ExternalMemoryFeatureFlags::IMPORTABLE })
    }

    /// A DMA-BUF image for someone else (the compositor) to draw into,
    /// with one of `modifiers` (the driver picks).
    pub fn export_image(self: &Arc<Self>, fourcc: u32, width: u32, height: u32, modifiers: &[u64]) -> Result<Image> {
        let format = drm::vk_format(fourcc).ok_or_else(|| anyhow!("unsupported format {}", drm::fourcc_name(fourcc)))?;
        let usage = vk::ImageUsageFlags::SAMPLED;
        let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
        let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = image_info(format, width, height, usage, vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .push_next(&mut list)
            .push_next(&mut ext);
        let d = &self.device;
        let image = unsafe { d.create_image(&info, None) }.context("creating a DMA-BUF image")?;
        let mut img = Image::bare(self, image, format, width, height);
        let req = unsafe { d.get_image_memory_requirements(image) };
        let ty = self
            .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
            .or_else(|| self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty()))
            .ok_or_else(|| anyhow!("no memory type for a DMA-BUF image"))?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(ty)
            .push_next(&mut dedicated)
            .push_next(&mut export);
        img.memory = unsafe { d.allocate_memory(&alloc, None) }.context("allocating a DMA-BUF image")?;
        unsafe { d.bind_image_memory(image, img.memory, 0)? };
        let mut mp = vk::ImageDrmFormatModifierPropertiesEXT::default();
        unsafe { self.drm_mod.get_image_drm_format_modifier_properties(image, &mut mp)? };
        img.modifier = mp.drm_format_modifier;
        let layout = unsafe {
            d.get_image_subresource_layout(
                image,
                vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::MEMORY_PLANE_0_EXT),
            )
        };
        img.offset = layout.offset as u32;
        img.pitch = layout.row_pitch as u32;
        let fd = unsafe {
            self.mem_fd.get_memory_fd(
                &vk::MemoryGetFdInfoKHR::default()
                    .memory(img.memory)
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
            )?
        };
        img.fd = Some(unsafe { OwnedFd::from_raw_fd(fd) });
        img.view = self.view(image, format)?;
        Ok(img)
    }

    /// Imports one plane of a DMA-BUF as an image. `fd` is duplicated (the
    /// caller keeps its own).
    #[allow(clippy::too_many_arguments)]
    pub fn import_image(
        self: &Arc<Self>,
        format: vk::Format,
        width: u32,
        height: u32,
        fd: BorrowedFd<'_>,
        offset: u32,
        pitch: u32,
        modifier: u64,
        usage: vk::ImageUsageFlags,
    ) -> Result<Image> {
        let planes = [vk::SubresourceLayout { offset: offset as u64, size: 0, row_pitch: pitch as u64, array_pitch: 0, depth_pitch: 0 }];
        let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(modifier)
            .plane_layouts(&planes);
        let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = image_info(format, width, height, usage, vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .push_next(&mut explicit)
            .push_next(&mut ext);
        let d = &self.device;
        let image = unsafe { d.create_image(&info, None) }
            .with_context(|| format!("importing a {width}x{height} {format:?} DMA-BUF (modifier {modifier:#x})"))?;
        let mut img = Image::bare(self, image, format, width, height);
        img.modifier = modifier;
        img.offset = offset;
        img.pitch = pitch;
        let req = unsafe { d.get_image_memory_requirements(image) };
        let mut fdp = vk::MemoryFdPropertiesKHR::default();
        unsafe {
            self.mem_fd
                .get_memory_fd_properties(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT, fd.as_raw_fd(), &mut fdp)?
        };
        let ty = self
            .memory_type(req.memory_type_bits & fdp.memory_type_bits, vk::MemoryPropertyFlags::empty())
            .ok_or_else(|| anyhow!("no memory type to import the DMA-BUF into"))?;
        let dup = fd.try_clone_to_owned()?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let raw = dup.into_raw_fd();
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw);
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(ty)
            .push_next(&mut dedicated)
            .push_next(&mut import);
        match unsafe { d.allocate_memory(&alloc, None) } {
            Ok(m) => img.memory = m,
            Err(e) => {
                drop(unsafe { OwnedFd::from_raw_fd(raw) });
                return Err(e).context("importing DMA-BUF memory");
            }
        }
        unsafe { d.bind_image_memory(image, img.memory, 0)? };
        img.fd = Some(fd.try_clone_to_owned()?);
        if usage.contains(vk::ImageUsageFlags::SAMPLED) {
            img.view = self.view(image, format)?;
        }
        Ok(img)
    }

    /// A linear image in memory the CPU writes (shared-memory frames).
    pub fn host_image(self: &Arc<Self>, format: vk::Format, width: u32, height: u32) -> Result<Image> {
        let info = image_info(format, width, height, vk::ImageUsageFlags::SAMPLED, vk::ImageTiling::LINEAR)
            .initial_layout(vk::ImageLayout::PREINITIALIZED);
        let d = &self.device;
        let image = unsafe { d.create_image(&info, None)? };
        let mut img = Image::bare(self, image, format, width, height);
        let req = unsafe { d.get_image_memory_requirements(image) };
        let ty = self
            .memory_type(
                req.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or_else(|| anyhow!("no host-visible memory for a linear image"))?;
        img.memory = unsafe {
            d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)?
        };
        unsafe { d.bind_image_memory(image, img.memory, 0)? };
        let layout = unsafe {
            d.get_image_subresource_layout(image, vk::ImageSubresource::default().aspect_mask(vk::ImageAspectFlags::COLOR))
        };
        img.offset = layout.offset as u32;
        img.pitch = layout.row_pitch as u32;
        img.mapped = unsafe { d.map_memory(img.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? } as *mut u8;
        img.view = self.view(image, format)?;
        img.preinitialized = true;
        Ok(img)
    }

    fn view(&self, image: vk::Image, format: vk::Format) -> Result<vk::ImageView> {
        let info = vk::ImageViewCreateInfo::default()
            .image(image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(format)
            .subresource_range(color_range());
        Ok(unsafe { self.device.create_image_view(&info, None)? })
    }

    /// A buffer: in device memory, mapped for the CPU, or exported (opaque
    /// fd, for CUDA).
    pub fn buffer(self: &Arc<Self>, size: u64, usage: vk::BufferUsageFlags, kind: BufferKind) -> Result<Buffer> {
        let d = &self.device;
        let mut ext = vk::ExternalMemoryBufferCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut info = vk::BufferCreateInfo::default().size(size).usage(usage).sharing_mode(vk::SharingMode::EXCLUSIVE);
        if kind == BufferKind::Export {
            info = info.push_next(&mut ext);
        }
        let buffer = unsafe { d.create_buffer(&info, None)? };
        let mut b = Buffer {
            gpu: self.clone(),
            buffer,
            memory: vk::DeviceMemory::null(),
            size,
            mapped: std::ptr::null_mut(),
            fd: None,
            alloc_size: 0,
            coherent: true,
        };
        let req = unsafe { d.get_buffer_memory_requirements(buffer) };
        let ty = match kind {
            // Cached: the CPU reads it (uncached reads are ~20x slower).
            BufferKind::Host => self
                .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED)
                .or_else(|| {
                    self.memory_type(
                        req.memory_type_bits,
                        vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                    )
                }),
            BufferKind::Device | BufferKind::Export => self
                .memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
                .or_else(|| self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::empty())),
        }
        .ok_or_else(|| anyhow!("no memory type for a {kind:?} buffer"))?;
        let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().buffer(buffer);
        let mut alloc = vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty);
        if kind == BufferKind::Export {
            alloc = alloc.push_next(&mut export).push_next(&mut dedicated);
        }
        b.memory = unsafe { d.allocate_memory(&alloc, None) }.context("allocating a buffer")?;
        b.coherent = self.mem_props.memory_types[ty as usize].property_flags.contains(vk::MemoryPropertyFlags::HOST_COHERENT);
        b.alloc_size = req.size;
        unsafe { d.bind_buffer_memory(buffer, b.memory, 0)? };
        if kind == BufferKind::Host {
            b.mapped = unsafe { d.map_memory(b.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())? } as *mut u8;
        }
        if kind == BufferKind::Export {
            let fd = unsafe {
                self.mem_fd.get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(b.memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD),
                )?
            };
            b.fd = Some(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        Ok(b)
    }
}

fn image_info<'a>(
    format: vk::Format,
    width: u32,
    height: u32,
    usage: vk::ImageUsageFlags,
    tiling: vk::ImageTiling,
) -> vk::ImageCreateInfo<'a> {
    vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(tiling)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
}

pub fn color_range() -> vk::ImageSubresourceRange {
    vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)
}

/// An image and its memory (and view, when it's sampled).
pub struct Image {
    gpu: Arc<Gpu>,
    pub image: vk::Image,
    pub memory: vk::DeviceMemory,
    pub view: vk::ImageView,
    pub format: vk::Format,
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    pub offset: u32,
    pub pitch: u32,
    /// The DMA-BUF (made or imported), to hand out or wait on.
    pub fd: Option<OwnedFd>,
    /// Host images: the CPU's view of the pixels.
    pub mapped: *mut u8,
    preinitialized: bool,
    /// Has been through a barrier (its layout is GENERAL).
    pub(crate) ready: Cell<bool>,
}

impl Image {
    fn bare(gpu: &Arc<Gpu>, image: vk::Image, format: vk::Format, width: u32, height: u32) -> Image {
        Image {
            gpu: gpu.clone(),
            image,
            memory: vk::DeviceMemory::null(),
            view: vk::ImageView::null(),
            format,
            width,
            height,
            modifier: drm::MOD_INVALID,
            offset: 0,
            pitch: 0,
            fd: None,
            mapped: std::ptr::null_mut(),
            preinitialized: false,
            ready: Cell::new(false),
        }
    }

    /// The layout it's in now (for a barrier).
    pub(crate) fn old_layout(&self) -> vk::ImageLayout {
        if self.ready.get() {
            vk::ImageLayout::GENERAL
        } else if self.preinitialized {
            vk::ImageLayout::PREINITIALIZED
        } else {
            vk::ImageLayout::UNDEFINED
        }
    }

    pub fn dmabuf(&self) -> Option<BorrowedFd<'_>> {
        self.fd.as_ref().map(|f| f.as_fd())
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let d = &self.gpu.device;
        unsafe {
            if self.view != vk::ImageView::null() {
                d.destroy_image_view(self.view, None);
            }
            d.destroy_image(self.image, None);
            if self.memory != vk::DeviceMemory::null() {
                d.free_memory(self.memory, None);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BufferKind {
    Device,
    Host,
    Export,
}

pub struct Buffer {
    gpu: Arc<Gpu>,
    pub buffer: vk::Buffer,
    pub memory: vk::DeviceMemory,
    pub size: u64,
    pub alloc_size: u64,
    pub mapped: *mut u8,
    pub fd: Option<OwnedFd>,
    /// Host buffers: the CPU sees the GPU's writes without an invalidate.
    pub coherent: bool,
}

impl Buffer {
    /// Makes the GPU's writes visible to the CPU (non-coherent memory).
    pub fn invalidate(&self) -> Result<()> {
        if !self.coherent && !self.mapped.is_null() {
            let range = vk::MappedMemoryRange::default().memory(self.memory).offset(0).size(vk::WHOLE_SIZE);
            unsafe { self.gpu.device.invalidate_mapped_memory_ranges(&[range])? };
        }
        Ok(())
    }

    /// Makes the CPU's writes visible to the GPU (non-coherent memory).
    pub fn flush(&self) -> Result<()> {
        if !self.coherent && !self.mapped.is_null() {
            let range = vk::MappedMemoryRange::default().memory(self.memory).offset(0).size(vk::WHOLE_SIZE);
            unsafe { self.gpu.device.flush_mapped_memory_ranges(&[range])? };
        }
        Ok(())
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        let d = &self.gpu.device;
        unsafe {
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}

//! The OpenXR session on Vulkan.
//!
//! One Vulkan device, created through OpenXR (XR_KHR_vulkan_enable2) with what
//! the wall renderer needs: dma-buf import of the decoder's NV12 frames and
//! YCbCr sampling. A LOCAL reference space (seated, recentred by us).
//!
//! Nothing is linked at build time: the OpenXR loader (or, without one, the
//! active runtime itself) and Vulkan are loaded when the app starts.

use std::ffi::{c_char, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use ash::vk::{self, Handle};
use openxr as xr;
use openxr::sys;

use crate::fwlog;
use crate::math::{Pose, Quat, V3};

pub fn to_pose(p: &xr::Posef) -> Pose {
    Pose {
        orientation: Quat {
            x: p.orientation.x,
            y: p.orientation.y,
            z: p.orientation.z,
            w: p.orientation.w,
        },
        position: V3 {
            x: p.position.x,
            y: p.position.y,
            z: p.position.z,
        },
    }
}

pub fn from_pose(p: &Pose) -> xr::Posef {
    xr::Posef {
        orientation: xr::Quaternionf {
            x: p.orientation.x,
            y: p.orientation.y,
            z: p.orientation.z,
            w: p.orientation.w,
        },
        position: xr::Vector3f {
            x: p.position.x,
            y: p.position.y,
            z: p.position.z,
        },
    }
}

/// The Vulkan side, shared with the renderer thread.
pub struct Gpu {
    /// Keeps the Vulkan loader loaded.
    #[allow(dead_code)]
    pub entry: ash::Entry,
    pub instance: ash::Instance,
    pub phys: vk::PhysicalDevice,
    pub device: ash::Device,
    pub queue_family: u32,
    pub queue: vk::Queue,
    /// The queue is shared with the runtime, which may use it in
    /// xrBeginFrame/xrEndFrame and the swapchain calls: hold this around
    /// those and around our own submits (frames convert on their own thread).
    pub queue_mu: Mutex<()>,
    /// ns per timestamp tick.
    pub timestamp_period: f32,
    pub fd_ext: ash::khr::external_memory_fd::Device,
}

impl Gpu {
    pub fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags) -> u32 {
        // SAFETY: a valid physical device.
        let mp = unsafe {
            self.instance
                .get_physical_device_memory_properties(self.phys)
        };
        (0..mp.memory_type_count)
            .find(|&i| {
                bits & (1 << i) != 0 && mp.memory_types[i as usize].property_flags.contains(want)
            })
            .or_else(|| (0..mp.memory_type_count).find(|&i| bits & (1 << i) != 0))
            .unwrap_or(0)
    }
}

/// A swapchain and its images.
pub struct Swapchain {
    pub sc: xr::Swapchain<xr::Vulkan>,
    pub width: i32,
    pub height: i32,
    pub images: Vec<vk::Image>,
}

impl Swapchain {
    pub fn raw(&self) -> sys::Swapchain {
        self.sc.as_raw()
    }
}

pub struct Xr {
    _entry: xr::Entry,
    pub instance: xr::Instance,
    #[allow(dead_code)]
    pub system: xr::SystemId,
    pub session: xr::Session<xr::Vulkan>,
    waiter: xr::FrameWaiter,
    _stream: xr::FrameStream<xr::Vulkan>,
    local: xr::Space,
    recentred: Option<xr::Space>,
    pub view: xr::Space,
    pub gpu: Arc<Gpu>,
    pub color_format: u32,
    pub frame_controller: bool,
    pub eye_gaze: bool,
    alpha_blend: bool,
    have_refresh: bool,
    state: xr::SessionState,
    /// Frames should be submitted (shared with the renderer).
    pub running: Arc<AtomicBool>,
    exiting: bool,
    pub max_layers: u32,
}

/// Loads the OpenXR loader: next to the binary, then the system's; without
/// one, the active runtime directly.
fn load_entry() -> Result<xr::Entry> {
    let mut tried = Vec::new();
    let beside = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join("libopenxr_loader.so.1")));
    for path in beside
        .into_iter()
        .chain([PathBuf::from("libopenxr_loader.so.1")])
    {
        if path.is_absolute() && !path.exists() {
            continue;
        }
        // SAFETY: an OpenXR loader conforms to the spec.
        match unsafe { xr::Entry::load_from(&path, &()) } {
            Ok(e) => {
                fwlog!("xr: OpenXR loader {}", path.display());
                return Ok(e);
            }
            Err(e) => tried.push(format!("{}: {e}", path.display())),
        }
    }
    runtime_entry().map_err(|e| anyhow!("no OpenXR loader ({}) and {e}", tried.join("; ")))
}

/// The library_path out of an active_runtime.json (a tiny JSON reader: the
/// file is small and simple).
fn library_path(json: &str) -> Option<String> {
    let i = json.find("\"library_path\"")? + "\"library_path\"".len();
    let rest = json[i..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start()
        .strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
            '\\' => out.push(match chars.next()? {
                '/' => '/',
                '\\' => '\\',
                '"' => '"',
                c => c,
            }),
            c => out.push(c),
        }
    }
    None
}

fn runtime_json() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("XR_RUNTIME_JSON") {
        return Some(PathBuf::from(p));
    }
    // The loader's search order: XDG_CONFIG_HOME, XDG_CONFIG_DIRS, /etc,
    // then XDG_DATA_DIRS (SteamOS has it in /usr/share).
    let mut dirs = vec![crate::settings::config_dir()];
    let list = |var: &str, default: &str| -> Vec<PathBuf> {
        let v = std::env::var(var)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.into());
        v.split(':')
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .collect()
    };
    dirs.extend(list("XDG_CONFIG_DIRS", "/etc/xdg"));
    dirs.push(PathBuf::from("/etc"));
    dirs.extend(list("XDG_DATA_DIRS", "/usr/local/share:/usr/share"));
    dirs.into_iter()
        .map(|d| d.join("openxr/1/active_runtime.json"))
        .find(|p| p.exists())
}

/// Loads the active runtime itself and negotiates with it as the loader would.
fn runtime_entry() -> Result<xr::Entry> {
    let json_path =
        runtime_json().ok_or_else(|| anyhow!("no active OpenXR runtime (is SteamVR running?)"))?;
    let json = std::fs::read_to_string(&json_path)?;
    let lib =
        library_path(&json).ok_or_else(|| anyhow!("{}: no library_path", json_path.display()))?;
    // A relative path is relative to the JSON file's real place (it's
    // usually a symlink into the SteamVR install).
    let lib_path = if Path::new(&lib).is_absolute() {
        PathBuf::from(&lib)
    } else {
        let real = std::fs::canonicalize(&json_path).unwrap_or_else(|_| json_path.clone());
        real.parent().unwrap_or(Path::new("/")).join(&lib)
    };
    // SAFETY: loading the runtime the system says is active.
    let library = unsafe { libloading::Library::new(&lib_path) }
        .with_context(|| format!("loading {}", lib_path.display()))?;
    type Negotiate = unsafe extern "system" fn(
        *const sys::NegotiateLoaderInfo,
        *mut sys::NegotiateRuntimeRequest,
    ) -> sys::Result;
    // SAFETY: the runtime's negotiation entry point, with its C signature.
    let negotiate: Negotiate =
        unsafe { *library.get::<Negotiate>(b"xrNegotiateLoaderRuntimeInterface\0")? };
    let info = sys::NegotiateLoaderInfo {
        struct_type: sys::NegotiateLoaderInfo::TYPE,
        struct_version: sys::NegotiateLoaderInfo::VERSION,
        struct_size: std::mem::size_of::<sys::NegotiateLoaderInfo>(),
        min_interface_version: 1,
        max_interface_version: sys::CURRENT_LOADER_RUNTIME_VERSION as u32,
        min_api_version: xr::Version::new(1, 0, 0),
        max_api_version: xr::Version::new(1, 0x3ff, 0xfff),
    };
    let mut req = sys::NegotiateRuntimeRequest {
        struct_type: sys::NegotiateRuntimeRequest::TYPE,
        struct_version: sys::NegotiateRuntimeRequest::VERSION,
        struct_size: std::mem::size_of::<sys::NegotiateRuntimeRequest>(),
        runtime_interface_version: 0,
        runtime_api_version: xr::Version::new(0, 0, 0),
        get_instance_proc_addr: None,
    };
    // SAFETY: valid structs for the call.
    let r = unsafe { negotiate(&info, &mut req) };
    let gipa = req
        .get_instance_proc_addr
        .filter(|_| r == sys::Result::SUCCESS);
    let Some(gipa) = gipa else {
        bail!(
            "the OpenXR runtime {} refused to negotiate ({r:?})",
            lib_path.display()
        )
    };
    std::mem::forget(library); // the runtime stays loaded for the app's life
    fwlog!(
        "xr: no OpenXR loader; using the runtime {} directly",
        lib_path.display()
    );
    // SAFETY: a conforming runtime's xrGetInstanceProcAddr.
    Ok(unsafe { xr::Entry::from_get_instance_proc_addr(gipa, &()) }?)
}

fn check_vk(
    what: &str,
    r: std::result::Result<std::result::Result<*const c_void, i32>, xr::sys::Result>,
) -> Result<*const c_void> {
    match r {
        Ok(Ok(h)) => Ok(h),
        Ok(Err(vr)) => bail!("{what}: Vulkan error {vr}"),
        Err(e) => bail!("{what}: {e}"),
    }
}

/// sRGB encoding of a linear value, as a byte.
fn srgb8(l: f32) -> u8 {
    let s = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (s.clamp(0.0, 1.0) * 255.0 + 0.5) as u8
}

impl Xr {
    /// Creates the instance, Vulkan device and session.
    pub fn new() -> Result<Xr> {
        let entry = load_entry()?;
        let avail = entry
            .enumerate_extensions()
            .context("no OpenXR runtime (is SteamVR running?)")?;
        if !avail.khr_vulkan_enable2 || !avail.khr_composition_layer_cylinder {
            bail!("the OpenXR runtime lacks Vulkan or cylinder layer support");
        }
        let frame_name = b"XR_VALVE_frame_controller_interaction".to_vec();
        let frame_controller = avail
            .other
            .iter()
            .any(|e| e.as_slice() == frame_name.as_slice());
        let mut exts = xr::ExtensionSet::default();
        exts.khr_vulkan_enable2 = true;
        exts.khr_composition_layer_cylinder = true;
        exts.fb_display_refresh_rate = avail.fb_display_refresh_rate;
        // Where the eyes look, for foveated streaming.
        exts.ext_eye_gaze_interaction = avail.ext_eye_gaze_interaction;
        // The Steam Frame controller's own interaction profile.
        if frame_controller {
            exts.other.push(frame_name);
        }
        let instance = entry
            .create_instance(
                &xr::ApplicationInfo {
                    application_name: "framewall",
                    application_version: 1,
                    engine_name: "framewall",
                    engine_version: 1,
                    api_version: xr::Version::new(1, 0, 0),
                },
                &exts,
                &[],
                &(),
            )
            .context("OpenXR instance (is SteamVR running?)")?;
        let system = instance
            .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
            .context("no headset")?;
        let mut eye_gaze = avail.ext_eye_gaze_interaction;
        if eye_gaze {
            let mut eg = sys::SystemEyeGazeInteractionPropertiesEXT {
                ty: sys::SystemEyeGazeInteractionPropertiesEXT::TYPE,
                next: std::ptr::null_mut(),
                supports_eye_gaze_interaction: false.into(),
            };
            // SAFETY: a zeroed SystemProperties with our struct chained.
            let ok = unsafe {
                let mut sp: sys::SystemProperties = std::mem::zeroed();
                sp.ty = sys::SystemProperties::TYPE;
                sp.next = &mut eg as *mut _ as *mut c_void;
                (instance.fp().get_system_properties)(instance.as_raw(), system, &mut sp)
                    == sys::Result::SUCCESS
            };
            eye_gaze = ok && eg.supports_eye_gaze_interaction.into();
            fwlog!(
                "xr: eye tracking {}",
                if eye_gaze {
                    "available"
                } else {
                    "offered but not supported by this headset"
                }
            );
        }
        let max_layers = instance
            .system_properties(system)
            .map(|p| p.graphics_properties.max_layer_count)
            .unwrap_or(16);
        let alpha_blend = instance
            .enumerate_environment_blend_modes(system, xr::ViewConfigurationType::PRIMARY_STEREO)
            .map(|m| m.contains(&xr::EnvironmentBlendMode::ALPHA_BLEND))
            .unwrap_or(false);

        // ---- Vulkan, through the runtime ----
        let _req = instance
            .graphics_requirements::<xr::Vulkan>(system)
            .context("Vulkan requirements")?;
        // SAFETY: loading the system's Vulkan loader.
        let vk_entry = unsafe { ash::Entry::load() }.context("no Vulkan (libvulkan.so.1)")?;
        // SAFETY: the same function, as OpenXR's type.
        let gipa = unsafe {
            std::mem::transmute::<
                vk::PFN_vkGetInstanceProcAddr,
                xr::sys::platform::VkGetInstanceProcAddr,
            >(vk_entry.static_fn().get_instance_proc_addr)
        };
        let app = vk::ApplicationInfo::default()
            .application_name(c"framewall")
            .api_version(vk::API_VERSION_1_2);
        let ici = vk::InstanceCreateInfo::default().application_info(&app);
        // SAFETY: valid create info; the runtime adds what it needs.
        let raw_inst = check_vk("Vulkan instance", unsafe {
            instance.create_vulkan_instance(system, gipa, &ici as *const _ as *const _)
        })?;
        // SAFETY: the instance just created.
        let vk_instance = unsafe {
            ash::Instance::load(
                vk_entry.static_fn(),
                vk::Instance::from_raw(raw_inst as u64),
            )
        };
        // SAFETY: as the spec says, after create_vulkan_instance.
        let phys_raw = unsafe { instance.vulkan_graphics_device(system, raw_inst) }
            .context("Vulkan device")?;
        let phys = vk::PhysicalDevice::from_raw(phys_raw as u64);
        // SAFETY: valid handles from here on.
        let props = unsafe { vk_instance.get_physical_device_properties(phys) };
        // SAFETY: a NUL-terminated name.
        let dev_name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        fwlog!("xr: Vulkan on {dev_name}");
        let queue_family = unsafe { vk_instance.get_physical_device_queue_family_properties(phys) }
            .iter()
            .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            .unwrap_or(0) as u32;
        // Importing the decoder's dma-bufs (linear NV12) and sampling them as YCbCr.
        let dev_exts = [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
        ];
        let have = unsafe { vk_instance.enumerate_device_extension_properties(phys) }?;
        for e in dev_exts {
            if !have
                .iter()
                .any(|h| h.extension_name_as_c_str().is_ok_and(|n| n == e))
            {
                bail!("the GPU lacks {}", e.to_string_lossy());
            }
        }
        let ext_ptrs: Vec<*const c_char> = dev_exts.iter().map(|e| e.as_ptr()).collect();
        let prio = [1.0f32];
        let qci = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(queue_family)
            .queue_priorities(&prio)];
        let mut f11 = vk::PhysicalDeviceVulkan11Features::default().sampler_ycbcr_conversion(true);
        let dci = vk::DeviceCreateInfo::default()
            .queue_create_infos(&qci)
            .enabled_extension_names(&ext_ptrs)
            .push_next(&mut f11);
        // SAFETY: valid create info.
        let raw_dev = check_vk("Vulkan device", unsafe {
            instance.create_vulkan_device(system, gipa, phys_raw, &dci as *const _ as *const _)
        })?;
        let device = unsafe {
            ash::Device::load(vk_instance.fp_v1_0(), vk::Device::from_raw(raw_dev as u64))
        };
        let queue = unsafe { device.get_device_queue(queue_family, 0) };
        let fd_ext = ash::khr::external_memory_fd::Device::new(&vk_instance, &device);
        let gpu = Arc::new(Gpu {
            entry: vk_entry,
            instance: vk_instance,
            phys,
            device,
            queue_family,
            queue,
            queue_mu: Mutex::new(()),
            timestamp_period: props.limits.timestamp_period,
            fd_ext,
        });

        // ---- session ----
        // SAFETY: the Vulkan objects created through this instance.
        let (session, waiter, stream) = unsafe {
            instance.create_session::<xr::Vulkan>(
                system,
                &xr::vulkan::SessionCreateInfo {
                    instance: raw_inst,
                    physical_device: phys_raw,
                    device: raw_dev,
                    queue_family_index: queue_family,
                    queue_index: 0,
                },
            )
        }
        .context("OpenXR session")?;
        let local =
            session.create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)?;
        let view =
            session.create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)?;
        let formats = session.enumerate_swapchain_formats()?;
        let srgb = vk::Format::R8G8B8A8_SRGB.as_raw() as u32;
        if !formats.contains(&srgb) {
            bail!("no sRGB RGBA swapchain format");
        }
        fwlog!(
            "xr: session ready; passthrough {}, up to {max_layers} layers",
            if alpha_blend {
                "available"
            } else {
                "not available"
            }
        );
        Ok(Xr {
            _entry: entry,
            have_refresh: avail.fb_display_refresh_rate,
            instance,
            system,
            session,
            waiter,
            _stream: stream,
            local,
            recentred: None,
            view,
            gpu,
            color_format: srgb,
            frame_controller,
            eye_gaze,
            alpha_blend,
            state: xr::SessionState::UNKNOWN,
            running: Arc::new(AtomicBool::new(false)),
            exiting: false,
            max_layers,
        })
    }

    /// Where everything is placed: LOCAL, or recentred from it.
    pub fn space(&self) -> &xr::Space {
        self.recentred.as_ref().unwrap_or(&self.local)
    }

    pub fn running(&self) -> bool {
        self.running.load(Relaxed)
    }

    pub fn focused(&self) -> bool {
        self.state == xr::SessionState::FOCUSED
    }

    pub fn passthrough_supported(&self) -> bool {
        self.alpha_blend
    }

    /// Pumps OpenXR events. False once the session has ended for good (exit
    /// requested, SteamVR quitting): then stop.
    pub fn poll(&mut self) -> bool {
        let mut buf = xr::EventDataBuffer::new();
        while let Ok(Some(ev)) = self.instance.poll_event(&mut buf) {
            match ev {
                xr::Event::SessionStateChanged(e) => {
                    self.state = e.state();
                    match self.state {
                        xr::SessionState::READY => {
                            let _g = self.gpu.queue_mu.lock().unwrap();
                            match self
                                .session
                                .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
                            {
                                Ok(_) => self.running.store(true, Relaxed),
                                Err(e) => fwlog!("xr: xrBeginSession: {e}"),
                            }
                        }
                        xr::SessionState::STOPPING => {
                            let _g = self.gpu.queue_mu.lock().unwrap();
                            let _ = self.session.end();
                            self.running.store(false, Relaxed);
                        }
                        xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                            self.running.store(false, Relaxed);
                            self.exiting = true;
                        }
                        _ => {}
                    }
                }
                xr::Event::InstanceLossPending(_) => {
                    self.running.store(false, Relaxed);
                    self.exiting = true;
                }
                _ => {}
            }
        }
        !self.exiting
    }

    pub fn request_exit(&mut self) {
        if self.running() {
            let _ = self.session.request_exit();
        } else {
            self.exiting = true;
        }
    }

    pub fn wait_frame(&mut self) -> Result<xr::FrameState> {
        Ok(self.waiter.wait()?)
    }

    /// Begins the frame and ends it with these layers (the queue lock held).
    pub fn submit(
        &self,
        display_time: xr::Time,
        passthrough: bool,
        layers: &mut Layers,
    ) -> Result<()> {
        let headers = layers.headers();
        let blend = if passthrough {
            xr::EnvironmentBlendMode::ALPHA_BLEND
        } else {
            xr::EnvironmentBlendMode::OPAQUE
        };
        let _g = self.gpu.queue_mu.lock().unwrap();
        let fp = self.instance.fp();
        // SAFETY: valid structs; the layers live until the call returns.
        unsafe {
            let bi = sys::FrameBeginInfo {
                ty: sys::FrameBeginInfo::TYPE,
                next: std::ptr::null(),
            };
            let r = (fp.begin_frame)(self.session.as_raw(), &bi);
            if r.into_raw() < 0 {
                bail!("xrBeginFrame: {r:?}");
            }
            let fe = sys::FrameEndInfo {
                ty: sys::FrameEndInfo::TYPE,
                next: std::ptr::null(),
                display_time,
                environment_blend_mode: blend,
                layer_count: headers.len() as u32,
                layers: headers.as_ptr(),
            };
            let r = (fp.end_frame)(self.session.as_raw(), &fe);
            if r.into_raw() < 0 {
                bail!("xrEndFrame: {r:?}");
            }
        }
        Ok(())
    }

    /// Display refresh rate (Hz), 0 if unknown.
    pub fn refresh_rate(&self) -> f32 {
        if !self.have_refresh {
            return 0.0;
        }
        let mut hz = 0.0f32;
        if let Some(f) = self.instance.exts().fb_display_refresh_rate.as_ref() {
            // SAFETY: the extension is enabled.
            unsafe { (f.get_display_refresh_rate)(self.session.as_raw(), &mut hz) };
        }
        hz
    }

    /// The rates the headset offers, for the log.
    pub fn refresh_rates(&self) -> String {
        if !self.have_refresh {
            return String::new();
        }
        self.session
            .enumerate_display_refresh_rates()
            .map(|r| {
                r.iter()
                    .map(|x| format!("{}", x.round() as i32))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    }

    /// Asks for a rate (only what SteamVR's settings allow for this app is accepted).
    pub fn request_refresh_rate(&self, hz: f32) {
        if !self.have_refresh {
            return;
        }
        if let Err(e) = self.session.request_display_refresh_rate(hz) {
            fwlog!("xr: can't switch the headset to {hz:.0} Hz ({e}); set it in SteamVR's video settings for this app");
        }
    }

    /// The display's real rate, from the first frames' display period (the
    /// Frame reports its default rate before frames start, then switches to
    /// SteamVR's setting). Submits empty frames for up to `max`.
    pub fn measure_refresh_rate(&mut self, max: Duration) -> f32 {
        let end = Instant::now() + max;
        let mut last = 0i64;
        let mut same = 0;
        while Instant::now() < end && self.poll() {
            if !self.running() {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let Ok(fs) = self.wait_frame() else { break };
            let _ = self.submit(fs.predicted_display_time, false, &mut Layers::default());
            let period = fs.predicted_display_period.as_nanos();
            // Settled: the same period for 30 frames in a row.
            if period > 0 && period == last {
                same += 1;
                if same >= 30 {
                    break;
                }
            } else {
                same = 0;
            }
            last = period;
        }
        if last > 0 {
            (1e9 / last as f64) as f32
        } else {
            0.0
        }
    }

    pub fn make_swapchain(
        &self,
        w: i32,
        h: i32,
        usage: xr::SwapchainUsageFlags,
        static_image: bool,
    ) -> Result<Swapchain> {
        let sc = self
            .session
            .create_swapchain(&xr::SwapchainCreateInfo {
                create_flags: if static_image {
                    xr::SwapchainCreateFlags::STATIC_IMAGE
                } else {
                    xr::SwapchainCreateFlags::EMPTY
                },
                usage_flags: usage,
                format: self.color_format,
                sample_count: 1,
                width: w as u32,
                height: h as u32,
                face_count: 1,
                array_size: 1,
                mip_count: 1,
            })
            .with_context(|| format!("swapchain {w}x{h}"))?;
        let images = sc
            .enumerate_images()?
            .into_iter()
            .map(vk::Image::from_raw)
            .collect();
        Ok(Swapchain {
            sc,
            width: w,
            height: h,
            images,
        })
    }

    /// Copies RGBA8 pixels (sRGB, premultiplied alpha) into the swapchain's
    /// next image and releases it.
    pub fn upload_image(&self, s: &mut Swapchain, rgba: &[u32]) -> Result<()> {
        let g = &self.gpu;
        let d = &g.device;
        let bytes = (s.width * s.height * 4) as u64;
        if (rgba.len() * 4) as u64 != bytes {
            bail!("image size mismatch");
        }
        // SAFETY: plain Vulkan object management on our device.
        unsafe {
            let buf = d.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(bytes)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                None,
            )?;
            let mr = d.get_buffer_memory_requirements(buf);
            let want =
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let mem = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(mr.size)
                    .memory_type_index(g.memory_type(mr.memory_type_bits, want)),
                None,
            )?;
            d.bind_buffer_memory(buf, mem, 0)?;
            let p = d.map_memory(mem, 0, bytes, vk::MemoryMapFlags::empty())?;
            std::ptr::copy_nonoverlapping(rgba.as_ptr() as *const u8, p as *mut u8, bytes as usize);
            d.unmap_memory(mem);
            let pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(g.queue_family),
                None,
            )?;
            let cmd = d.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )?[0];
            let result;
            {
                let _lk = g.queue_mu.lock().unwrap();
                match s.sc.acquire_image() {
                    Ok(idx) => {
                        s.sc.wait_image(xr::Duration::INFINITE)
                            .map_err(|e| anyhow!("wait: {e}"))?;
                        let image = s.images[idx as usize];
                        let range = vk::ImageSubresourceRange::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .level_count(1)
                            .layer_count(1);
                        d.begin_command_buffer(
                            cmd,
                            &vk::CommandBufferBeginInfo::default()
                                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                        )?;
                        let b = vk::ImageMemoryBarrier::default()
                            .old_layout(vk::ImageLayout::UNDEFINED)
                            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                            .image(image)
                            .subresource_range(range);
                        d.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TOP_OF_PIPE,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &[b],
                        );
                        let copy = vk::BufferImageCopy::default()
                            .image_subresource(
                                vk::ImageSubresourceLayers::default()
                                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                                    .layer_count(1),
                            )
                            .image_extent(vk::Extent3D {
                                width: s.width as u32,
                                height: s.height as u32,
                                depth: 1,
                            });
                        d.cmd_copy_buffer_to_image(
                            cmd,
                            buf,
                            image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            &[copy],
                        );
                        let b2 = b
                            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                            .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL) // how OpenXR wants it back
                            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                            .dst_access_mask(vk::AccessFlags::empty());
                        d.cmd_pipeline_barrier(
                            cmd,
                            vk::PipelineStageFlags::TRANSFER,
                            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                            vk::DependencyFlags::empty(),
                            &[],
                            &[],
                            &[b2],
                        );
                        d.end_command_buffer(cmd)?;
                        let cmds = [cmd];
                        result = d
                            .queue_submit(
                                g.queue,
                                &[vk::SubmitInfo::default().command_buffers(&cmds)],
                                vk::Fence::null(),
                            )
                            .map_err(|e| anyhow!("upload: {e}"));
                        let _ = d.queue_wait_idle(g.queue);
                        let _ = s.sc.release_image();
                    }
                    Err(e) => result = Err(anyhow!("acquire: {e}")),
                }
            }
            d.destroy_command_pool(pool, None);
            d.destroy_buffer(buf, None);
            d.free_memory(mem, None);
            result
        }
    }

    /// A static single-colour image (the void behind the panels).
    pub fn solid_image(&self, size: i32, linear_rgb: [f32; 3], alpha: f32) -> Result<Swapchain> {
        let mut s = self.make_swapchain(
            size,
            size,
            xr::SwapchainUsageFlags::TRANSFER_DST
                | xr::SwapchainUsageFlags::SAMPLED
                | xr::SwapchainUsageFlags::COLOR_ATTACHMENT,
            true,
        )?;
        let c = if alpha <= 0.0 {
            0
        } else {
            let [r, g, b] = linear_rgb.map(srgb8);
            r as u32 | (g as u32) << 8 | (b as u32) << 16 | ((alpha * 255.0) as u32) << 24
        };
        self.upload_image(&mut s, &vec![c; (size * size) as usize])?;
        Ok(s)
    }

    /// Moves the space so its origin is the head now, facing where it looks
    /// (turned about the vertical axis only).
    pub fn recenter(&mut self, t: xr::Time) {
        let Some(head) = self.locate(&self.view, &self.local, t) else {
            return;
        };
        let yaw = head.orientation.heading();
        let pose = Pose {
            orientation: Quat::yaw(yaw),
            position: head.position,
        };
        if let Ok(s) = self
            .session
            .create_reference_space(xr::ReferenceSpaceType::LOCAL, from_pose(&pose))
        {
            self.recentred = Some(s);
            fwlog!("xr: recentred");
        }
    }

    /// Where `space` is in `base` at `t`; None unless both position and orientation are tracked.
    pub fn locate(&self, space: &xr::Space, base: &xr::Space, t: xr::Time) -> Option<Pose> {
        let loc = space.locate(base, t).ok()?;
        let ok = xr::SpaceLocationFlags::POSITION_VALID | xr::SpaceLocationFlags::ORIENTATION_VALID;
        loc.location_flags.contains(ok).then(|| to_pose(&loc.pose))
    }

    /// The head (between the eyes) in the placement space.
    pub fn head(&self, t: xr::Time) -> Option<Pose> {
        self.locate(&self.view, self.space(), t)
    }

    /// The eyes' views, for the projection layer.
    pub fn views(&self, t: xr::Time) -> Option<Vec<xr::View>> {
        let (_, views) = self
            .session
            .locate_views(xr::ViewConfigurationType::PRIMARY_STEREO, t, self.space())
            .ok()?;
        (views.len() == 2).then_some(views)
    }
}

impl Drop for Xr {
    fn drop(&mut self) {
        // SAFETY: waiting for the device to finish before it goes away.
        unsafe {
            let _ = self.gpu.device.device_wait_idle();
        }
    }
}

/// One frame's composition layers, in order.
#[derive(Default)]
pub struct Layers {
    // Boxed: the headers point into the layers (and a projection layer into
    // its own views), so they must not move.
    #[allow(clippy::vec_box)]
    items: Vec<Box<Layer>>,
}

enum Layer {
    Projection(
        sys::CompositionLayerProjection,
        [sys::CompositionLayerProjectionView; 2],
    ),
    Quad(sys::CompositionLayerQuad),
    Cylinder(sys::CompositionLayerCylinderKHR),
}

fn sub_image(sc: sys::Swapchain, x: i32, y: i32, w: i32, h: i32) -> sys::SwapchainSubImage {
    sys::SwapchainSubImage {
        swapchain: sc,
        image_rect: sys::Rect2Di {
            offset: sys::Offset2Di { x, y },
            extent: sys::Extent2Di {
                width: w,
                height: h,
            },
        },
        image_array_index: 0,
    }
}

impl Layers {
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// The background projection layer: `image` per eye, with source alpha
    /// blending for passthrough.
    pub fn projection(
        &mut self,
        space: &xr::Space,
        views: &[xr::View],
        images: [&Swapchain; 2],
        alpha: bool,
    ) {
        let pv = |e: usize| sys::CompositionLayerProjectionView {
            ty: sys::CompositionLayerProjectionView::TYPE,
            next: std::ptr::null(),
            pose: views[e].pose,
            fov: views[e].fov,
            sub_image: sub_image(images[e].raw(), 0, 0, images[e].width, images[e].height),
        };
        let layer = sys::CompositionLayerProjection {
            ty: sys::CompositionLayerProjection::TYPE,
            next: std::ptr::null(),
            layer_flags: if alpha {
                xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
            } else {
                xr::CompositionLayerFlags::EMPTY
            },
            space: space.as_raw(),
            view_count: 2,
            views: std::ptr::null(),
        };
        self.items
            .push(Box::new(Layer::Projection(layer, [pv(0), pv(1)])));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn quad(
        &mut self,
        space: &xr::Space,
        sc: sys::Swapchain,
        rect: (i32, i32, i32, i32),
        pose: &Pose,
        size: (f32, f32),
        alpha: bool,
    ) {
        self.items
            .push(Box::new(Layer::Quad(sys::CompositionLayerQuad {
                ty: sys::CompositionLayerQuad::TYPE,
                next: std::ptr::null(),
                layer_flags: if alpha {
                    xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
                } else {
                    xr::CompositionLayerFlags::EMPTY
                },
                space: space.as_raw(),
                eye_visibility: xr::EyeVisibility::BOTH,
                sub_image: sub_image(sc, rect.0, rect.1, rect.2, rect.3),
                pose: from_pose(pose),
                size: sys::Extent2Df {
                    width: size.0,
                    height: size.1,
                },
            })));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn cylinder(
        &mut self,
        space: &xr::Space,
        sc: sys::Swapchain,
        rect: (i32, i32, i32, i32),
        pose: &Pose,
        radius: f32,
        angle: f32,
        aspect: f32,
    ) {
        self.items.push(Box::new(Layer::Cylinder(
            sys::CompositionLayerCylinderKHR {
                ty: sys::CompositionLayerCylinderKHR::TYPE,
                next: std::ptr::null(),
                layer_flags: xr::CompositionLayerFlags::EMPTY,
                space: space.as_raw(),
                eye_visibility: xr::EyeVisibility::BOTH,
                sub_image: sub_image(sc, rect.0, rect.1, rect.2, rect.3),
                pose: from_pose(pose),
                radius,
                central_angle: angle,
                aspect_ratio: aspect,
            },
        )));
    }

    /// The layer pointers for xrEndFrame (valid while `self` is untouched).
    fn headers(&mut self) -> Vec<*const sys::CompositionLayerBaseHeader> {
        self.items
            .iter_mut()
            .map(|l| match &mut **l {
                Layer::Projection(p, views) => {
                    p.views = views.as_ptr();
                    p as *const _ as *const sys::CompositionLayerBaseHeader
                }
                Layer::Quad(q) => q as *const _ as *const sys::CompositionLayerBaseHeader,
                Layer::Cylinder(c) => c as *const _ as *const sys::CompositionLayerBaseHeader,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_library_path() {
        let j = r#"{ "file_format_version": "1.0.0", "runtime": { "name": "SteamVR", "library_path": "..\/bin\/linux64\/vrclient.so" } }"#;
        assert_eq!(
            library_path(j).as_deref(),
            Some("../bin/linux64/vrclient.so")
        );
        assert_eq!(library_path("{}"), None);
        assert_eq!(srgb8(0.010), 25);
    }
}

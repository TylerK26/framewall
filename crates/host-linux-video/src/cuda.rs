//! Just enough of the CUDA driver API (libcuda, loaded at run time) to hand
//! a Vulkan buffer to NVENC: import it, then copy it into FFmpeg's frames.

use std::ffi::{c_int, c_uint, c_void};
use std::os::fd::{AsRawFd, BorrowedFd};

use anyhow::{anyhow, bail, Result};

pub type CUresult = c_int;
pub type CUdevice = c_int;
pub type CUdeviceptr = u64;
pub type CUcontext = *mut c_void;
pub type CUexternalMemory = *mut c_void;

const CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD: c_uint = 1;
const CU_MEMORYTYPE_DEVICE: c_uint = 2;

#[repr(C)]
struct ExternalMemoryHandleDesc {
    ty: c_uint,
    handle: [u64; 2], // union { int fd; struct { void *handle; const void *name; } win32; const void *nvSciBufObject; }
    size: u64,
    flags: c_uint,
    reserved: [c_uint; 16],
}

#[repr(C)]
struct ExternalMemoryBufferDesc {
    offset: u64,
    size: u64,
    flags: c_uint,
    reserved: [c_uint; 16],
}

#[repr(C)]
pub struct Memcpy2D {
    pub src_x_in_bytes: usize,
    pub src_y: usize,
    pub src_memory_type: c_uint,
    pub src_host: *const c_void,
    pub src_device: CUdeviceptr,
    pub src_array: *mut c_void,
    pub src_pitch: usize,
    pub dst_x_in_bytes: usize,
    pub dst_y: usize,
    pub dst_memory_type: c_uint,
    pub dst_host: *mut c_void,
    pub dst_device: CUdeviceptr,
    pub dst_array: *mut c_void,
    pub dst_pitch: usize,
    pub width_in_bytes: usize,
    pub height: usize,
}

struct Api {
    _lib: libloading::Library,
    init: unsafe extern "C" fn(c_uint) -> CUresult,
    device_get_count: unsafe extern "C" fn(*mut c_int) -> CUresult,
    device_get: unsafe extern "C" fn(*mut CUdevice, c_int) -> CUresult,
    device_get_uuid: unsafe extern "C" fn(*mut [u8; 16], CUdevice) -> CUresult,
    ctx_push: unsafe extern "C" fn(CUcontext) -> CUresult,
    ctx_pop: unsafe extern "C" fn(*mut CUcontext) -> CUresult,
    import: unsafe extern "C" fn(*mut CUexternalMemory, *const ExternalMemoryHandleDesc) -> CUresult,
    mapped_buffer: unsafe extern "C" fn(*mut CUdeviceptr, CUexternalMemory, *const ExternalMemoryBufferDesc) -> CUresult,
    destroy: unsafe extern "C" fn(CUexternalMemory) -> CUresult,
    mem_free: unsafe extern "C" fn(CUdeviceptr) -> CUresult,
    memcpy2d: unsafe extern "C" fn(*const Memcpy2D) -> CUresult,
}

fn api() -> Result<&'static Api> {
    static API: std::sync::OnceLock<std::result::Result<Api, String>> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        let lib = libloading::Library::new("libcuda.so.1").map_err(|e| format!("loading libcuda.so.1 (NVIDIA's driver): {e}"))?;
        macro_rules! sym {
            ($name:literal) => {
                *lib.get(concat!($name, "\0").as_bytes()).map_err(|e| format!("libcuda: {}: {e}", $name))?
            };
        }
        let api = Api {
            init: sym!("cuInit"),
            device_get_count: sym!("cuDeviceGetCount"),
            device_get: sym!("cuDeviceGet"),
            device_get_uuid: sym!("cuDeviceGetUuid"),
            ctx_push: sym!("cuCtxPushCurrent_v2"),
            ctx_pop: sym!("cuCtxPopCurrent_v2"),
            import: sym!("cuImportExternalMemory"),
            mapped_buffer: sym!("cuExternalMemoryGetMappedBuffer"),
            destroy: sym!("cuDestroyExternalMemory"),
            mem_free: sym!("cuMemFree_v2"),
            memcpy2d: sym!("cuMemcpy2D_v2"),
            _lib: lib,
        };
        if (api.init)(0) != 0 {
            return Err("cuInit failed".to_string());
        }
        Ok(api)
    })
    .as_ref()
    .map_err(|e| anyhow!("{e}"))
}

fn check(r: CUresult, what: &str) -> Result<()> {
    if r != 0 {
        bail!("CUDA {what} failed ({r})");
    }
    Ok(())
}

/// The CUDA device index of the GPU with this (Vulkan) UUID.
pub fn device_index(uuid: &[u8; 16]) -> Result<i32> {
    let api = api()?;
    let mut n = 0;
    unsafe { check((api.device_get_count)(&mut n), "cuDeviceGetCount")? };
    for i in 0..n {
        let mut dev = 0;
        let mut u = [0u8; 16];
        unsafe {
            check((api.device_get)(&mut dev, i), "cuDeviceGet")?;
            check((api.device_get_uuid)(&mut u, dev), "cuDeviceGetUuid")?;
        }
        if &u == uuid {
            return Ok(i);
        }
    }
    bail!("CUDA doesn't see the GPU the desktop draws on")
}

/// A Vulkan buffer, seen from CUDA.
pub struct Imported {
    ctx: CUcontext,
    mem: CUexternalMemory,
    pub ptr: CUdeviceptr,
}

struct Pushed(CUcontext);

impl Pushed {
    fn new(ctx: CUcontext) -> Result<Pushed> {
        unsafe { check((api()?.ctx_push)(ctx), "cuCtxPushCurrent")? };
        Ok(Pushed(ctx))
    }
}

impl Drop for Pushed {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            let mut old = std::ptr::null_mut();
            unsafe { (api.ctx_pop)(&mut old) };
        }
        let _ = self.0;
    }
}

impl Imported {
    /// Imports an opaque-fd export of `size` bytes (the fd is duplicated).
    pub fn new(ctx: CUcontext, fd: BorrowedFd<'_>, size: u64) -> Result<Imported> {
        let api = api()?;
        let _p = Pushed::new(ctx)?;
        let dup = unsafe { libc::dup(fd.as_raw_fd()) };
        if dup < 0 {
            bail!("dup: {}", std::io::Error::last_os_error());
        }
        let desc = ExternalMemoryHandleDesc {
            ty: CU_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD,
            handle: [dup as u32 as u64, 0],
            size,
            flags: 0,
            reserved: [0; 16],
        };
        let mut mem = std::ptr::null_mut();
        let r = unsafe { (api.import)(&mut mem, &desc) };
        if r != 0 {
            unsafe { libc::close(dup) };
            bail!("CUDA couldn't import the Vulkan buffer ({r})");
        }
        // CUDA owns the fd now.
        let bdesc = ExternalMemoryBufferDesc { offset: 0, size, flags: 0, reserved: [0; 16] };
        let mut ptr = 0;
        let r = unsafe { (api.mapped_buffer)(&mut ptr, mem, &bdesc) };
        if r != 0 {
            unsafe { (api.destroy)(mem) };
            bail!("CUDA couldn't map the Vulkan buffer ({r})");
        }
        Ok(Imported { ctx, mem, ptr })
    }

    /// Copies rows (device to device).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_2d(&self, src_offset: u64, src_pitch: usize, dst: CUdeviceptr, dst_pitch: usize, width: usize, height: usize) -> Result<()> {
        let api = api()?;
        let _p = Pushed::new(self.ctx)?;
        let c = Memcpy2D {
            src_x_in_bytes: 0,
            src_y: 0,
            src_memory_type: CU_MEMORYTYPE_DEVICE,
            src_host: std::ptr::null(),
            src_device: self.ptr + src_offset,
            src_array: std::ptr::null_mut(),
            src_pitch,
            dst_x_in_bytes: 0,
            dst_y: 0,
            dst_memory_type: CU_MEMORYTYPE_DEVICE,
            dst_host: std::ptr::null_mut(),
            dst_device: dst,
            dst_array: std::ptr::null_mut(),
            dst_pitch,
            width_in_bytes: width,
            height,
        };
        unsafe { check((api.memcpy2d)(&c), "cuMemcpy2D") }
    }
}

impl Drop for Imported {
    fn drop(&mut self) {
        if let Ok(api) = api() {
            if let Ok(_p) = Pushed::new(self.ctx) {
                unsafe {
                    (api.mem_free)(self.ptr);
                    (api.destroy)(self.mem);
                }
            }
        }
    }
}

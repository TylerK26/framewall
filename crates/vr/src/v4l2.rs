//! The bits of the V4L2 API the decoder uses (linux/videodev2.h), with the
//! layouts of 64-bit Linux (checked against the kernel headers: sizes below).

#![allow(non_camel_case_types, dead_code)]

use std::io;
use std::os::fd::RawFd;

pub const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub const BUF_TYPE_VIDEO_CAPTURE_MPLANE: u32 = 9;
pub const BUF_TYPE_VIDEO_OUTPUT_MPLANE: u32 = 10;
pub const MEMORY_MMAP: u32 = 1;
pub const PIX_FMT_HEVC: u32 = 0x4356_4548;
pub const PIX_FMT_H264: u32 = 0x3436_3248;
pub const PIX_FMT_NV12: u32 = 0x3231_564e;
pub const CID_MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;
pub const EVENT_SOURCE_CHANGE: u32 = 5;
pub const BUF_FLAG_ERROR: u32 = 0x40;
pub const SEL_TGT_COMPOSE: u32 = 0x100;

pub const VIDIOC_QUERYCAP: u64 = 0x8068_5600;
pub const VIDIOC_G_FMT: u64 = 0xc0d0_5604;
pub const VIDIOC_S_FMT: u64 = 0xc0d0_5605;
pub const VIDIOC_REQBUFS: u64 = 0xc014_5608;
pub const VIDIOC_QUERYBUF: u64 = 0xc058_5609;
pub const VIDIOC_QBUF: u64 = 0xc058_560f;
pub const VIDIOC_EXPBUF: u64 = 0xc040_5610;
pub const VIDIOC_DQBUF: u64 = 0xc058_5611;
pub const VIDIOC_STREAMON: u64 = 0x4004_5612;
pub const VIDIOC_STREAMOFF: u64 = 0x4004_5613;
pub const VIDIOC_G_CTRL: u64 = 0xc008_561b;
pub const VIDIOC_DQEVENT: u64 = 0x8088_5659;
pub const VIDIOC_SUBSCRIBE_EVENT: u64 = 0x4020_565a;
pub const VIDIOC_G_SELECTION: u64 = 0xc040_565e;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct capability {
    pub driver: [u8; 16],
    pub card: [u8; 32],
    pub bus_info: [u8; 32],
    pub version: u32,
    pub capabilities: u32,
    pub device_caps: u32,
    pub reserved: [u32; 3],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct plane_pix_format {
    pub sizeimage: u32,
    pub bytesperline: u32,
    pub reserved: [u16; 6],
}

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct pix_format_mplane {
    pub width: u32,
    pub height: u32,
    pub pixelformat: u32,
    pub field: u32,
    pub colorspace: u32,
    pub plane_fmt: [plane_pix_format; 8],
    pub num_planes: u8,
    pub flags: u8,
    pub ycbcr_enc: u8,
    pub quantization: u8,
    pub xfer_func: u8,
    pub reserved: [u8; 7],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct format {
    pub type_: u32,
    pub pad: u32,
    pub fmt: [u8; 200],
}

impl format {
    pub fn pix_mp(&self) -> pix_format_mplane {
        // SAFETY: the union's first 192 bytes are pix_mp for the MPLANE types;
        // the packed struct can be read unaligned.
        unsafe { std::ptr::read_unaligned(self.fmt.as_ptr() as *const pix_format_mplane) }
    }
    pub fn set_pix_mp(&mut self, p: &pix_format_mplane) {
        // SAFETY: as above.
        unsafe { std::ptr::write_unaligned(self.fmt.as_mut_ptr() as *mut pix_format_mplane, *p) }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct requestbuffers {
    pub count: u32,
    pub type_: u32,
    pub memory: u32,
    pub capabilities: u32,
    pub flags: u8,
    pub reserved: [u8; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct timeval {
    pub sec: i64,
    pub usec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct plane {
    pub bytesused: u32,
    pub length: u32,
    pub m: u64, // mem_offset (u32) / userptr / fd
    pub data_offset: u32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct buffer {
    pub index: u32,
    pub type_: u32,
    pub bytesused: u32,
    pub flags: u32,
    pub field: u32,
    pub pad: u32,
    pub timestamp: timeval,
    pub timecode: [u32; 4],
    pub sequence: u32,
    pub memory: u32,
    pub planes: *mut plane, // the union m: planes for MPLANE types
    pub length: u32,
    pub reserved2: u32,
    pub request_fd: i32,
    pub pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct exportbuffer {
    pub type_: u32,
    pub index: u32,
    pub plane: u32,
    pub flags: u32,
    pub fd: i32,
    pub reserved: [u32; 11],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct event_subscription {
    pub type_: u32,
    pub id: u32,
    pub flags: u32,
    pub reserved: [u32; 5],
}

#[repr(C, align(8))]
#[derive(Clone, Copy)]
pub struct event {
    pub type_: u32,
    pub pad: u32,
    pub u: [u8; 64],
    pub pending: u32,
    pub sequence: u32,
    pub timestamp: [i64; 2],
    pub id: u32,
    pub reserved: [u32; 8],
    pub pad2: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct rect {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct selection {
    pub type_: u32,
    pub target: u32,
    pub flags: u32,
    pub r: rect,
    pub reserved: [u32; 9],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct control {
    pub id: u32,
    pub value: i32,
}

const _: () = {
    assert!(std::mem::size_of::<capability>() == 104);
    assert!(std::mem::size_of::<pix_format_mplane>() == 192);
    assert!(std::mem::size_of::<format>() == 208);
    assert!(std::mem::size_of::<requestbuffers>() == 20);
    assert!(std::mem::size_of::<buffer>() == 88);
    assert!(std::mem::offset_of!(buffer, timestamp) == 24);
    assert!(std::mem::offset_of!(buffer, planes) == 64);
    assert!(std::mem::offset_of!(buffer, length) == 72);
    assert!(std::mem::size_of::<plane>() == 64);
    assert!(std::mem::offset_of!(plane, data_offset) == 16);
    assert!(std::mem::size_of::<exportbuffer>() == 64);
    assert!(std::mem::size_of::<event_subscription>() == 32);
    assert!(std::mem::size_of::<event>() == 136);
    assert!(std::mem::offset_of!(event, pending) == 72);
    assert!(std::mem::size_of::<selection>() == 64);
    assert!(std::mem::size_of::<control>() == 8);
};

/// A zeroed V4L2 struct.
pub fn zeroed<T: Copy>() -> T {
    // SAFETY: only used for the plain C structs above, for which all-zero is valid
    // (a null planes pointer included).
    unsafe { std::mem::zeroed() }
}

/// ioctl, retried on EINTR.
pub fn ioctl<T>(fd: RawFd, req: u64, arg: &mut T) -> io::Result<()> {
    loop {
        // SAFETY: `arg` is the struct this request takes.
        let r = unsafe { libc::ioctl(fd, req as _, arg as *mut T) };
        if r >= 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

pub fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

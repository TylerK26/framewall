//! Timestamped logging to stderr (the launcher sends it to
//! ~/.cache/framewall-vr.log): "HH:MM:SS.mmm message".

use std::fmt;
use std::io::Write;

pub fn write(args: fmt::Arguments) {
    let mut tv = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    // SAFETY: plain libc calls with valid pointers.
    let (h, m, s) = unsafe {
        libc::gettimeofday(&mut tv, std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tv.tv_sec, &mut tm);
        (tm.tm_hour, tm.tm_min, tm.tm_sec)
    };
    let line = format!("{h:02}:{m:02}:{s:02}.{:03} {args}\n", tv.tv_usec / 1000);
    let _ = std::io::stderr().lock().write_all(line.as_bytes());
}

#[macro_export]
macro_rules! fwlog {
    ($($arg:tt)*) => { $crate::log::write(format_args!($($arg)*)) };
}

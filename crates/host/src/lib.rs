//! framewall (the PC side): streams the PC's screens plus virtual monitors
//! to a VR headset running framewall-vr, as one wall.
//!
//! Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.

pub mod cli;
pub mod ipc;
pub mod logger;
pub mod media;
pub mod paired;
pub mod platform;
pub mod server;
pub mod wall;

/// The program: `args` without the program name; returns the exit code.
pub fn run(args: Vec<String>) -> i32 {
    cli::main(args)
}

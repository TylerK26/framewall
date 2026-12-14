//! framewall without a console window (Windows): what the login autostart
//! runs (`framewallw.exe serve`). Output goes to the log file.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    std::process::exit(framewall::run(std::env::args().skip(1).collect()));
}

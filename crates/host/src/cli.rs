//! The command line.

use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use framewall_host_api::{config, Config, Preset};

use crate::ipc::{self, RequestError};
use crate::paired::Paired;
use crate::platform;
use crate::server::{auto_bitrate, Host};
use crate::wall::WallManager;

const USAGE: &str = "\
framewall: stream this PC's screens plus virtual monitors to a VR headset
(framewall-vr) as one wall.

usage: framewall [--config FILE] COMMAND

  install            start framewall at login (and now); checks the desktop
  uninstall          stop it and remove the autostart (config and pairing kept)
  restart            restart the service (after changing config.toml)
  status             what runs, the desktop, the encoder, the wall, the headsets
  pair PIN [NAME]    pair the headset showing PIN (`pair` alone: who's waiting)
  paired             the paired headsets
  forget NAME|KEY    unpair a headset (by name or key fingerprint; `all`)
  presets            the wall presets and their sizes with your screens
  up PRESET          put a wall up without a headset, e.g. up 2 1920x1080 60
  down               take the wall down, screens back where they were
  config             where config.toml is (`config --example`: print an example)
  serve              run the service in this terminal (what the autostart runs)
  version

Settings: config.toml in {config}. Log: FRAMEWALL_LOG=debug for more.";

pub fn main(args: Vec<String>) -> i32 {
    match run(args) {
        Ok(()) => 0,
        Err(e) => {
            // The logger is up by now (the service's also writes its file).
            log::error!("{e:#}");
            1
        }
    }
}

fn run(mut args: Vec<String>) -> Result<()> {
    let mut config_path: Option<PathBuf> = std::env::var_os("FRAMEWALL_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from);
    while let Some(a) = args.first() {
        match a.as_str() {
            "--config" | "-c" => {
                args.remove(0);
                if args.is_empty() {
                    bail!("--config needs a file");
                }
                config_path = Some(PathBuf::from(args.remove(0)));
            }
            _ => break,
        }
    }
    let cmd = if args.is_empty() { String::new() } else { args.remove(0) };
    let rest = args;
    if cmd != "serve" {
        crate::logger::init(None);
    }
    let load = || Config::load(config_path.as_deref());
    match cmd.as_str() {
        "serve" => {
            let cfg = load();
            crate::logger::init(cfg.as_ref().ok().map(|c| c.log_path()).as_deref());
            serve(cfg?)
        }
        "install" => install(config_path.as_deref()),
        "uninstall" => uninstall(),
        "restart" => {
            platform::service::restart()?;
            println!("framewall: restarted");
            Ok(())
        }
        "status" => status(&load()?),
        "pair" => pair(&rest),
        "paired" => paired(&load()?),
        "forget" => forget(&load()?, &rest),
        "presets" | "apps" => presets(&load()?),
        "up" => up(&rest),
        "down" => down(&load()?),
        "config" => {
            if rest.first().map(String::as_str) == Some("--example") {
                print!("{}", config::EXAMPLE);
            } else {
                let p = config_path.unwrap_or_else(Config::default_path);
                println!("{}{}", p.display(), if p.exists() { "" } else { " (not there yet: defaults; `framewall install` creates it)" });
            }
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("framewall {} (protocol {})", env!("CARGO_PKG_VERSION"), framewall_proto::PROTOCOL_VERSION);
            Ok(())
        }
        "" | "help" | "--help" | "-h" => {
            println!("{}", USAGE.replace("{config}", &config::config_dir().display().to_string()));
            Ok(())
        }
        other => bail!("unknown command {other} (framewall help)"),
    }
}

fn serve(cfg: Config) -> Result<()> {
    log::info!("framewall {} starting{}", env!("CARGO_PKG_VERSION"), if platform::fake() { " (fake platform)" } else { "" });
    let listener = ipc::listen()?;
    let host = Host::new(cfg)?;
    // Windows: the service is found by its mutex and asked to stop with an
    // event (`install`, `restart`, `uninstall`).
    #[cfg(all(windows, feature = "platform"))]
    let _windows = {
        let m = framewall_windows::service::take_serve_mutex()?;
        let h = host.clone();
        let w = framewall_windows::service::watch_stop(move || {
            log::info!("asked to stop");
            h.shutdown();
            std::process::exit(0);
        })?;
        (m, w)
    };
    host.run(listener)
}

fn install(config_path: Option<&std::path::Path>) -> Result<()> {
    let path = config_path.map(PathBuf::from).unwrap_or_else(Config::default_path);
    if !path.exists() {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(&path, config::EXAMPLE).with_context(|| format!("writing {}", path.display()))?;
        println!("framewall: wrote {} (edit it, then `framewall restart`)", path.display());
    }
    let cfg = Config::load(Some(&path))?;
    let mut desktop = platform::detect(&cfg)?;
    desktop.check()?;
    for w in desktop.warnings() {
        println!("warning: {w}");
    }
    // Stop a running one (e.g. `framewall serve` in a terminal) first.
    if ipc::request("quit").is_ok() {
        std::thread::sleep(std::time::Duration::from_millis(800));
    }
    let exe = std::env::current_exe().context("finding framewall's own path")?;
    platform::service::install(&exe)?;
    println!("framewall: \"{}\" runs at login on port {}; {}", cfg.name, cfg.port, desktop.label());
    println!("  {}", platform::describe_encoder(&cfg));
    if cfg!(windows) {
        println!("  firewall: TCP and UDP {} (install.ps1 adds the rules)", cfg.port);
    } else {
        println!("  firewall: allow TCP and UDP {} from your network", cfg.port);
    }
    println!("  pair: start framewall-vr in the headset; it shows a PIN; run  framewall pair PIN");
    print_presets(&cfg, &mut WallManager::new(desktop, &cfg));
    Ok(())
}

fn uninstall() -> Result<()> {
    let _ = ipc::request("quit");
    platform::service::uninstall()?;
    println!("framewall: removed from login (config and pairing kept in {})", config::config_dir().display());
    Ok(())
}

fn status(cfg: &Config) -> Result<()> {
    println!("{}", platform::service::status());
    match ipc::request("status") {
        Ok(text) => print!("{text}"),
        Err(RequestError::NotRunning) => {
            println!("framewall isn't running");
            let mut d = platform::detect(cfg)?;
            if let Err(e) = d.check() {
                println!("problem: {e:#}");
            }
            println!("{}", d.status().trim_end());
            for w in d.warnings() {
                println!("warning: {w}");
            }
        }
        Err(e) => return Err(e.into()),
    }
    println!("{}", platform::describe_encoder(cfg));
    Ok(())
}

fn pair(rest: &[String]) -> Result<()> {
    let text = ipc::request(format!("pair {}", rest.join(" ")).trim_end())?;
    print!("{text}");
    Ok(())
}

fn paired(cfg: &Config) -> Result<()> {
    let list = Paired::new(&cfg.paired_path()).list();
    if list.is_empty() {
        println!("no paired headsets (start framewall-vr in the headset: it shows a PIN; run `framewall pair PIN`)");
    }
    for h in list {
        println!("\"{}\"  key {}  paired {}", h.name, h.fingerprint(), h.paired);
    }
    Ok(())
}

fn forget(cfg: &Config, rest: &[String]) -> Result<()> {
    let what = rest.join(" ");
    if what.is_empty() {
        bail!("usage: framewall forget NAME|KEY|all (see `framewall paired`)");
    }
    let gone = Paired::new(&cfg.paired_path()).forget(&what)?;
    if gone.is_empty() {
        bail!("no paired headset {what} (see `framewall paired`)");
    }
    for h in gone {
        println!("forgot \"{}\" ({})", h.name, h.fingerprint());
    }
    Ok(())
}

fn presets(cfg: &Config) -> Result<()> {
    let d = platform::detect(cfg)?;
    print_presets(cfg, &mut WallManager::new(d, cfg));
    Ok(())
}

fn print_presets(cfg: &Config, wm: &mut WallManager) {
    println!("  wall presets (the headset picks the one at its refresh rate):");
    for p in &cfg.presets {
        match wm.preview(p) {
            Ok(plan) => {
                let (w, h) = plan.wall;
                println!(
                    "    {p}: wall {w}x{h}, {} Mbit/s ({})",
                    auto_bitrate(w as u32, h as u32, p.hz).min(cfg.max_bitrate_kbps) / 1000,
                    if plan.in_wall.is_empty() {
                        "virtual monitors only".to_string()
                    } else {
                        format!("with {}", plan.in_wall.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "))
                    }
                );
            }
            Err(e) => println!("    {p}: {e:#}"),
        }
    }
}

fn up(rest: &[String]) -> Result<()> {
    let preset: Preset = rest.join(" ").parse().map_err(anyhow::Error::msg)?;
    print!("{}", ipc::request(&format!("up {preset}"))?);
    Ok(())
}

fn down(cfg: &Config) -> Result<()> {
    match ipc::request("down") {
        Ok(t) => {
            print!("{t}");
            Ok(())
        }
        Err(RequestError::NotRunning) => {
            // Nothing holds virtual monitors: put back what a crashed
            // service may have left.
            let d = platform::detect(cfg)?;
            let mut wm = WallManager::new(d, cfg);
            let leftover = wm.leftover();
            wm.down()?;
            println!("{}", if leftover { "screens put back" } else { "no wall was up" });
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

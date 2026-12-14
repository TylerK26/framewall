# framewall

**DISCLAIMER: This whole repository is vibecoded, I have not reviewed everything that claude wrote, proceed with caution and I am not responsible for any damages caused to your computer or your headset.**

Stream your PC's desktop to a VR headset as a **monitor wall**: your real
screens plus any number of **virtual monitors**, captured together as **one**
stream and shown as separate curved panels side by side around you.

Built for the **Steam Frame**. framewall is two programs, both in Rust: the
host on the PC (`framewall`) and the headset app (`framewall-vr`). They
speak their own encrypted protocol; nothing else (Sunshine, Moonlight) is
needed.

| Host | Status |
|---|---|
| **niri** | Tested with the Steam Frame: virtual monitors, 144 Hz, foveation, input, sound, panel editing |
| **KDE Plasma 6** (Wayland) | Tested with the Steam Frame (NVIDIA) |
| **Windows 10/11** | Tested with the Steam Frame, installed from the release package: virtual monitors, video, one panel per monitor, input, sound |
| **Sway, Hyprland** | Tested headless, without a headset: virtual monitors, screen arrangement, capture, foveation, sound |
| **GNOME** (Wayland) | Tested headless, without a headset: virtual monitors, screen arrangement, capture, foveation, sound |
| Other wlroots-style compositors (labwc, Wayfire, river, ...) | Untested in this version |

> 1.0 is a rewrite. The Sunshine-based 0.3 ran on KDE, niri and Windows;
> 1.0 keeps every desktop it supported. The PC and the headset both need
> 1.0: it doesn't talk to 0.3. The old version is still there as the
> `0.3.0` release.

X11 sessions aren't supported and won't be.

- **One stream for the whole wall.** No juggling a stream per monitor.
- **Virtual monitors on demand.** They exist only while you're connected and
  are removed when you're done; your screens go back where they were.
  Count, resolution and refresh rate are set in one config file.
- **Smooth at 144 Hz.** framewall-vr is a native OpenXR app: SteamVR places
  the panels itself at display time, so head movement stays smooth whatever
  the stream does.
- **Pair once with a PIN** shown in the headset. Everything between the two
  is encrypted, and each side only talks to the other once paired.
- **Resize the panels in the headset**: grab a panel's corner with the
  pointer and drag.
- **Your room or a dark void** around the panels (passthrough).
- **Controllers:** a laser pointer drives the PC's mouse, an on-screen
  keyboard types on the PC, or the controllers act as an Xbox controller
  (with rumble). The PC's sound plays in the headset.

## How it works

- **Host** (`framewall`, `crates/host`): a service that runs at login. When
  the headset starts a stream, it adds the virtual monitors, arranges them
  left and right of your physical screens (which move as one block and get
  their arrangement back afterwards), captures the wall's rectangle, and
  encodes it as one HEVC stream on the GPU:

  | Desktop | Virtual monitors | Capture |
  |---|---|---|
  | KDE Plasma | KWin's own virtual outputs (`zkde_screencast`; `krfb-virtualmonitor` as a fallback) | KWin's `stream_region` via PipeWire |
  | GNOME | Mutter's virtual monitors (`RecordVirtual`) | Mutter's `RecordArea` via PipeWire |
  | niri, Sway, Hyprland, labwc, ... | Sway/Hyprland: their own headless outputs; others: the kernel's vkms driver through a small root helper | `wlr-screencopy`, each screen on its own, combined on the GPU |
  | Windows | the SudoVDA driver | Desktop Duplication, combined on the GPU |

  A GPU compute pass puts the screens together and converts the picture to
  the encoder's format (and does the foveation warp, below) without a copy
  through the CPU, then FFmpeg encodes it: VA-API on Intel and AMD, NVENC on
  NVIDIA (Linux); NVENC, AMF or Quick Sync on Windows. Nothing is sent while
  the screen doesn't change.
- **Transport** (`crates/proto`): a TCP control connection encrypted with
  Noise (`Noise_XX_25519_ChaChaPoly_BLAKE2s`), and UDP for the picture and
  sound, encrypted with keys from that connection. Each video frame travels
  with Reed-Solomon parity packets (20% by default), so lost Wi-Fi packets
  are rebuilt instead of freezing the picture until the next keyframe. One
  port, 48389, for both (TCP and UDP). The headset finds hosts on the LAN by
  itself and asks which one to use.
- **Headset** (`framewall-vr`, `crates/vr`): decodes on the headset's
  hardware decoder; each frame is sampled straight from the decoder's buffer
  and converted in one GPU pass into an image that every panel shows its
  own part of: every monitor, physical or virtual, is its own panel, in the
  monitors' arrangement (side by side, or above each other). The panels are
  OpenXR cylinder layers, which SteamVR composites itself.
- **Foveated streaming** (optional): the host sends a smaller stream than
  the wall, warped so the spot you look at keeps full resolution and the
  rest is squeezed; the headset sends where you look (eye tracking, else
  head direction) and undoes the warp as it draws.

## Setup

### 1. Host: Linux

Requirements: one of the desktops above on Wayland; a GPU with a hardware
encoder (Intel or AMD with VA-API, or NVIDIA); FFmpeg and PipeWire (any
current desktop has them). To build: Rust (`rustup`), clang and the
FFmpeg and PipeWire development files:

```sh
sudo pacman -S --needed rustup clang ffmpeg libpipewire          # Arch
sudo apt install cargo clang libavcodec-dev libavutil-dev libpipewire-0.3-dev   # Debian/Ubuntu
```

Then build and install it for your user:

```sh
git clone https://github.com/TylerK26/framewall.git ~/src/framewall
~/src/framewall/scripts/linux/install.sh
```

Or download `framewall-VERSION-linux-x86_64.tar.gz` from the
[latest release](https://github.com/TylerK26/framewall/releases/latest)
(built on Arch: it needs a current FFmpeg) and run its
`scripts/install.sh --bin-dir bin`.

`install.sh` puts framewall in `~/.local/opt/framewall` (linked from
`~/.local/bin/framewall`), writes `~/.config/framewall/config.toml` if
there's none, and starts the service (`framewall install`: a systemd user
unit, started with your desktop). With your password, after asking, it
also:
- adds a udev rule so framewall can create the headset's mouse, keyboard
  and gamepad (`/dev/uinput`);
- on niri, labwc, Wayfire, river, ... (not KDE, GNOME, Sway or Hyprland):
  installs the **vkms helper**. There's no common way to make a virtual
  monitor on those compositors, so framewall uses the kernel's vkms driver:
  one virtual graphics card with up to 8 connectors, which framewall "plugs
  in" while you stream and "unplugs" afterwards. That needs root, so a
  small socket-activated service does it and nothing else. The vkms card
  stays until the next reboot: removing it while the compositor runs can
  crash the compositor.

Open **TCP and UDP port 48389** in your firewall for your home network.

`framewall status` shows what runs, the desktop, the screens, and which
GPU and encoder it uses. To update: `git pull` and run `install.sh` again.
To remove: `install.sh --uninstall` (your config and pairing stay in
`~/.config/framewall`).

Notes per desktop:
- **KDE Plasma:** KWin only lets programs listed in a `.desktop` file use
  its screen capture; `framewall install` writes one
  (`~/.local/share/applications/framewall-kwin.desktop`). Screens are
  arranged with `kscreen-doctor` (part of Plasma).
- **GNOME:** the virtual monitors show up in Settings as "Virtual remote
  monitor" while you stream. Screens are arranged as a temporary
  configuration: nothing is saved, no "keep these settings?" prompt.
- **Sway, Hyprland:** they make the virtual monitors themselves (Sway's
  `create_output`, Hyprland's headless outputs). `FRAMEWALL_VIRTUAL=vkms`
  in the service's environment uses vkms instead.
- Screens in the wall should use 100% scaling: scaled screens are captured
  at their logical size, and rotated screens stay black.

### 1. Host: Windows

Windows 10 21H2+ or 11 (64-bit) with a GPU that has a hardware encoder
(NVIDIA, AMD or Intel). Download `framewall-windows-VERSION.zip` from the
[latest release](https://github.com/TylerK26/framewall/releases/latest),
extract it, and run `install.ps1`:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

The zip holds framewall, FFmpeg, the SudoVDA virtual display driver and
ViGEmBus (for the gamepad). `install.ps1` asks for administrator rights
once, to install the drivers and add firewall rules for port 48389 (TCP
and UDP, private and domain networks only). **Set the network the headset
connects through to Private** (Settings > Network & internet > the
network's properties > Network profile type): on a Public network the
headset can't reach the PC; `install.ps1` lists networks that are still
Public. Everything else installs for your user only, in
`%LOCALAPPDATA%\Programs\framewall`, and starts at every login (no Windows
service, no console window). The config is `%APPDATA%\framewall\config.toml`;
after editing it, run `framewall restart`.

> **Security note: SudoVDA's certificate.** SudoVDA is signed with its
> author's own certificate (`CN=sudovda@su.mk`), not by Microsoft. Windows
> only installs it once that certificate is in the machine's **Trusted
> Root** and **Trusted Publishers** stores. Anything else signed with that
> certificate would then be trusted as well. `install.ps1` asks before
> adding it. `uninstall.ps1 -RemoveDriver` removes the driver and the
> certificate.

Windows notes:
- The wall is captured on one GPU: the one driving the primary screen (or
  `adapter` in the config); the virtual monitors render there too. Screens
  on another GPU show as black areas.
- While a wall is up, Windows' display mode is Extend.
- Display scaling is fine on Windows.

Updating: extract the new zip and run its `install.ps1` (settings and
pairing are kept). Uninstall: `%LOCALAPPDATA%\Programs\framewall\uninstall.ps1`
(`-RemoveDriver` also removes SudoVDA and its certificate, `-Purge` your
settings and pairing).

### 2. Headset: framewall-vr

On the headset (Desktop mode or SSH), download
`framewall-vr-VERSION-steamos-aarch64.tar.gz` from the
[latest release](https://github.com/TylerK26/framewall/releases/latest) and
run its installer:

```sh
tar xf framewall-vr-*-steamos-aarch64.tar.gz
./framewall-vr-*-steamos-aarch64/install.sh
```

It's installed to `~/.local/opt/framewall-vr` with the launcher at
`~/framewall-vr`. In desktop mode, right click `~/framewall-vr` and click
"Add to Steam", then launch it from Steam.

SteamVR starts a new app at 72 Hz: in SteamVR's video settings, set
framewall-vr's refresh rate to what you want (144 Hz works smoothly on the
Steam Frame), and make sure the host has a preset at that rate.

### 3. Pick the computer and pair

Start framewall-vr. It lists the computers running framewall on your
network: point at one and pull the trigger. Paired ones come first, the
one you used last at the top. The first time with a computer, the headset
shows a 4-digit PIN. On that PC:

```sh
framewall pair 1234
```

From then on it connects without a PIN. To skip the list and always
connect to one PC, set `host` in the headset's settings to its address or
name (that also reaches a PC the list can't find: another subnet, a VPN).
The menu's **Switch computer** goes back to the list. `framewall
paired` lists paired headsets, `framewall forget NAME` unpairs one. The PIN
is checked without ever being sent (SPAKE2), and each side remembers the
other's key, so nobody else on the network can connect or listen in.

## Using it

- **Controllers:**

  | Input | Does |
  |---|---|
  | Grip (one controller) | Laser on, on that controller; again on the same controller turns it off |
  | Trigger (light pull) or bumper | Left click (on the laser's controller) |
  | Thumbstick click | Right click |
  | Thumbstick | Scroll |
  | Both grips together | Open / close the menu |
  | B or Y (while the laser is on or the keyboard is shown) | Show / hide the on-screen keyboard |

  With the laser off and the menu closed, the controllers are an **Xbox
  controller** on the PC (sticks, triggers, bumpers, stick clicks, A/B/X/Y,
  d-pad, menu = Start, view = Back), with rumble. While the laser is on, or
  the menu or keyboard is open, the gamepad is released.
- **On-screen keyboard:** a US keyboard floating low in front of you. Both
  controllers can type on it. Shift, Ctrl, Alt and Meta are sticky: tap
  once for the next key only, twice quickly to lock. Pull on the bar under
  the keys to move it; that controller's thumbstick pushes it away or pulls
  it closer.
- **Menu** (both grips): passthrough, recenter, panels face you, keyboard,
  all panels smaller / bigger, foveated streaming, **edit panels**, switch
  computer, quit (pull twice), and the stream's frame rate, latency and
  connection.
- **Computer list:** opens at start (unless `host` is set) and from Switch
  computer. If a connection fails or the stream ends, the list comes back
  and says why.
- **Edit panels** (from the menu): handles appear on every panel's corners.
  - Pull the trigger on a **corner** and drag to resize that panel; the
    other panels move to make room.
  - Pull on a panel's **body** and move up or down to raise or lower the
    wall; that controller's **thumbstick** pushes the wall away or pulls it
    closer.
  - The menu has the gap between panels, all panels smaller / bigger,
    reset sizes, and Done.

  The sizes are saved on the headset.

Headset settings: `~/.config/framewall-vr/settings.toml` (created with
comments on the first run; panel settings apply as soon as you save it).
`~/framewall-vr --list` lists the host's presets, `--pair` pairs again,
`--forget` forgets the host, `--quit` closes a wall left running. The log
is `~/.cache/framewall-vr.log`.

## Configuration (host)

`config.toml` (`framewall config` shows where; every setting is described in
[`crates/host-api/config.example.toml`](crates/host-api/config.example.toml)):

| Setting | Meaning |
|---|---|
| `presets` | One line per wall: `"COUNT WIDTHxHEIGHT REFRESH"`, e.g. `"2 1920x1080 144"`. The headset picks the one at its refresh rate. |
| `physical` | Physical screens in the wall: `"all"` (default), `"primary"`, names (`"DP-1 HDMI-A-1"`), or `"none"`. Screens left out keep working where they are; the wall goes to their right. |
| `encoder` / `adapter` | `"auto"` (default): Linux uses the GPU the desktop draws on (so hybrid laptops work in any MUX mode): VA-API on Intel/AMD, NVENC on NVIDIA. Windows uses the primary screen's GPU. Or set them (see the example). |
| `vaapi_quality` | `speed` (default, what 144 Hz walls need), `balanced`, `quality` |
| `fec_percent` | Parity packets per 100 video packets (20). More rides out bigger bursts of Wi-Fi loss. |
| `max_bitrate_kbps` | The highest bitrate (200000). By default the host picks one from the stream size. |
| `audio` | Stream the PC's sound (true) |
| `port` | TCP and UDP port (48389) |
| `name` | How the PC shows up in the headset |

After changing it: `framewall restart`. Settings from the Sunshine-based
versions (`sunshine`, `sunshine_dir`, ...) are ignored with a warning, so an
old config keeps working.

Commands: `framewall status`, `pair`, `paired`, `forget`, `presets`,
`up PRESET` / `down` (a wall without a headset, for trying the layout),
`restart`, `install`, `uninstall`, `serve` (run in a terminal instead of the
service). `FRAMEWALL_LOG=debug` logs more; the service's log is
`~/.config/framewall/framewall.log` (Windows: `%APPDATA%\framewall`).

## Tips

- **Match the refresh rate to the headset.** A stream faster than the
  headset only costs GPU time.
- **Sharper text:** set the headset's `bitrate_kbps` higher, and switch the
  PC's font smoothing to **grayscale**: RGB subpixel fringes smear after
  video compression and VR scaling.
- **Short freezes over Wi-Fi:** raise `fec_percent` (e.g. 40) or lower the
  bitrate.
- **Foveated streaming** (headset setting `foveated`, or the menu) halves
  the pixels to encode and send at about the same sharpness where you look.

## Known limitations

- Most of 1.0 is untested on real hardware so far (see the table at the
  top).
- Linux: screens in the wall should use 100% scaling and no rotation.
- Don't add or remove other monitors while a wall is streaming: the desktop
  reshuffles the layout and the mouse mapping goes wrong until you
  reconnect.
- One headset streams at a time; a second one takes over.

## Development

One Cargo workspace:

| Crate | What |
|---|---|
| `crates/proto` | The protocol: control messages, pairing, media packets, FEC, discovery, the wall layout and foveation math |
| `crates/host-api` | What the host needs from a platform (traits), config, the wall plan |
| `crates/host` | `framewall`: CLI, service, sessions; a fake platform for tests |
| `crates/host-linux` | Linux desktops (KWin, wlroots, GNOME), uinput, PipeWire sound, systemd, the vkms helper |
| `crates/host-linux-video` | Linux capture (wlr-screencopy, PipeWire), Vulkan compose, FFmpeg encoders |
| `crates/host-windows` | Windows: SudoVDA, Desktop Duplication, D3D11, encoders, SendInput, ViGEm, WASAPI |
| `crates/vr` | `framewall-vr`, the headset app |

```sh
cargo test -p framewall-proto -p framewall-host-api
cargo test -p framewall --no-default-features   # host core without a desktop
scripts/test-e2e.sh                              # host + a test client, fake desktop and encoder
cargo run -p framewall --example testclient -- --host 127.0.0.1:48389   # a stand-in headset
```

The headset app cross-compiles from any Linux PC with `cargo-zigbuild`
(`scripts/vr/package.sh`); the Windows zip is built by the `windows`
workflow.

## Credits

framewall builds on these projects, each under its own license:

- [FFmpeg](https://ffmpeg.org) encodes the video. The Windows zip ships
  [BtbN's FFmpeg builds](https://github.com/BtbN/FFmpeg-Builds) (GPL, with
  x264 and x265).
- [SudoVDA](https://github.com/SudoMaker/SudoVDA) makes the virtual monitors
  on Windows. The Windows zip ships the driver files from
  [Apollo](https://github.com/ClassicOldSong/Apollo)'s installer.
- [ViGEmBus](https://github.com/nefarius/ViGEmBus) and
  [nefcon](https://github.com/nefarius/nefcon) provide the Xbox controller on
  Windows and install it.
- [PipeWire](https://pipewire.org) carries the sound and the GNOME and KDE
  captures on Linux.
- [OpenXR](https://www.khronos.org/openxr/) and SteamVR run the headset app,
  [Vulkan](https://www.vulkan.org) draws it.
- Rust crates, among them [snow](https://github.com/mcginty/snow) (the Noise
  protocol), [spake2](https://github.com/RustCrypto/PAKEs) (PIN pairing),
  [reed-solomon-simd](https://github.com/AndersTrier/reed-solomon-simd)
  (error correction), [ash](https://github.com/ash-rs/ash),
  [openxr](https://github.com/Ralith/openxrs),
  [wayland-rs](https://github.com/Smithay/wayland-rs),
  [pipewire-rs](https://gitlab.freedesktop.org/pipewire/pipewire-rs),
  [zbus](https://github.com/z-galaxy/zbus),
  [windows-rs](https://github.com/microsoft/windows-rs),
  [vigem-client](https://github.com/CasualX/vigem-client) and
  [font8x8](https://gitlab.com/saibatizoku/font8x8-rs).

framewall 0.3 was built on [Sunshine](https://github.com/LizardByte/Sunshine)
and [Moonlight](https://moonlight-stream.org); 1.0 replaces them with its own
code.

Each package lists what it ships: the Windows zip in `licenses/NOTICE.txt`,
the Linux and headset packages in `LICENSES/rust-crates.txt`.

## License

GPL-3.0-or-later.

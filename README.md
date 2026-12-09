# framewall

**DISCLAIMER: This whole repository is vibecoded, I have not reviewed everything that claude wrote, proceed with caution and I am not responsible for any damages caused to your computer or your headset.**

Stream your PC's desktop to a VR headset as a **monitor wall**: your real
screens plus any number of **virtual monitors**, captured together as **one**
stream and shown as separate curved panels side by side around you.

Built for the **Steam Frame**. The host PC can run:

| Host | Status |
|---|---|
| **KDE Plasma 6** (Wayland) | Tested |
| **niri** | Tested ([Other Wayland compositors](#other-wayland-compositors-niri-sway-hyprland)) |
| **Windows 10/11** | Tested on one laptop ([Windows host](#windows-host)) |
| **Sway, Hyprland**, other wlroots-style compositors | Experimental: tested in headless/nested test sessions only |
| **GNOME** (Wayland) | Experimental: tested against a headless Mutter only ([GNOME](#gnome)) |

X11 sessions aren't supported and won't be.

- **One stream for the whole wall.** No juggling a stream per monitor.
- **Virtual monitors on demand.** They exist only while you're connected and
  are removed when you close the stream. Count, resolution and refresh rate
  are set in one config file.
- **Smooth at 144 Hz.** framewall-vr is a native OpenXR app: SteamVR places
  the panels itself at display time, so head movement stays smooth whatever
  the stream does, and each frame is on the panels ~1.5 ms after it's decoded.
- **Your room or a dark void** around the panels (passthrough), switchable
  from an in-headset menu.
- **Controllers:** a laser pointer drives the PC's mouse, an on-screen
  keyboard types on the PC, or the controllers act as an Xbox controller
  (with rumble). The PC's own mouse and keyboard keep working too.

## How it works

- **Host** (`host/framewall`, Python, one program with a backend per desktop):
  on KDE it creates KWin virtual monitors with
  `krfb-virtualmonitor`, lays them out left and right of your physical screens
  (which keep their arrangement, and get it back afterwards), and runs a
  dedicated Sunshine instance. Sunshine needs a small patch
  (`sunshine/0001-kwingrab-workspace-capture.patch`). It adds
  `output_name = workspace`, which captures a region spanning several screens
  through KWin's `stream_region` instead of a single monitor. The region is the
  wall's exact rectangle, which framewall writes to a file named by
  `SUNSHINE_KWIN_WORKSPACE_REGION_FILE`. Without that file it falls back to the
  bounding box of all screens.
  On Windows the virtual monitors come from the
  [SudoVDA](https://github.com/SudoMaker/SudoVDA) driver, and
  `sunshine/0004-*.patch` adds the same `output_name = workspace` to Sunshine's
  Desktop Duplication capture (the region file is
  `SUNSHINE_WORKSPACE_REGION_FILE`).
  The other Linux desktops work the same way with their own virtual monitors
  and capture: wlr-screencopy for niri, Sway, Hyprland, ... (`0006-*.patch`)
  and a Mutter screencast for GNOME (`0007-*.patch`).
- **Headset** (`vr/`, `framewall-vr`): shows every monitor of the wall as its
  own panel, side by side on a curve around you. It's a native OpenXR app
  (Vulkan) for the Steam Frame built on Moonlight's streaming library
  (moonlight-common-c), and reuses the Moonlight app's pairing. The wall is
  decoded on the headset's hardware decoder; each frame is sampled straight
  from the decoder's buffer and converted in one GPU pass (~0.5 ms) as soon
  as it's decoded, into an image that every panel shows its own region of.
  The panels are OpenXR cylinder layers, which SteamVR composites itself.
- **Panel editor** (`host/framewall-panels`): a small window on the PC with
  sliders for the panels' sizes and placement, applied live in the headset.
- **Foveated streaming** (optional, `FOVEATED=1` on the headset): the host
  sends a smaller stream than the wall, warped so the spot you look at keeps
  full resolution and the rest is squeezed (`sunshine/0003-*.patch`; on
  Windows `0005-*.patch`, in Sunshine's D3D11 converter). The
  headset sends where you look (the Frame's eye tracking, else your head
  direction) to Sunshine's port + 6 (UDP) and undoes each frame's warp as it
  draws the wall, reading the fovea position from a strip under the picture.

## Requirements

**Host (KDE Plasma)**
- **KDE Plasma 6 on Wayland** (tested on 6.8, CachyOS)
- Python 3.11 or newer
- `krfb` (for `krfb-virtualmonitor`) and `kscreen` (`kscreen-doctor`)
- A hardware encoder Sunshine supports (tested: Intel Arc iGPU via VAAPI)
- The patched Sunshine, built with `sunshine/build.sh` (installs to
  `~/.local/opt/sunshine-wall`; your regular Sunshine package stays as is)
- The physical screens you include must use **100% scaling**

**Host (niri, Sway, Hyprland, ...)**: see
[Other Wayland compositors](#other-wayland-compositors-niri-sway-hyprland).

**Host (GNOME)**: see [GNOME](#gnome).

**Host (Windows)**: see [Windows host](#windows-host).

**Headset**
- Steam Frame (SteamOS)
- The **Moonlight** flatpak (`com.moonlight_stream.Moonlight`), once, to pair
  with the host: framewall-vr uses its pairing

A fast link matters: the Steam Frame's 6 GHz wireless adapter works well.

## Setup

These steps are for a Linux host. Steps 1 and 2 are the same on every Linux
desktop; niri, Sway, Hyprland and GNOME need a few extra packages, listed in
their sections ([Other Wayland compositors](#other-wayland-compositors-niri-sway-hyprland),
[GNOME](#gnome)). For Windows, see [Windows host](#windows-host), then
continue at step 3.

### 1. Host: build the patched Sunshine

Install the build dependencies first (Arch / CachyOS package names; for other
distros see [Sunshine's build docs](https://docs.lizardbyte.dev/projects/sunshine/latest/md_docs_2building.html)):

```sh
sudo pacman -S --needed base-devel cmake ninja git boost nlohmann-json \
    nodejs npm shaderc python-jinja python-setuptools libva libdrm \
    libpipewire libpulse opus miniupnpc libcap libevdev libnotify \
    libayatana-appindicator numactl wayland libx11 libxcb libxfixes \
    libxrandr libxtst mesa vulkan-icd-loader qt6-base qt6-svg curl \
    openssl icu avahi
```

- **Boost 1.89 or newer, with its development files** (`boost`, not just
  `boost-libs`). Without it, Sunshine tries to build its own Boost, and that
  fails with current CMake (a `source_group` error in Boost.Locale).
- **Node.js 20.19+ or 22.12+** with npm, for Sunshine's web UI.
- **NVIDIA GPUs:** also `cuda` (the CUDA toolkit), for NVENC. The build turns
  it on by itself when the toolkit is installed. Without it, NVIDIA falls back
  to Sunshine's Vulkan encoder, which can show blocks of wrong colours.

Then build:

```sh
git clone https://github.com/TylerK26/framewall.git
cd framewall
./sunshine/build.sh          # NVENC is built in when the CUDA toolkit is installed
```

### 2. Host: configure and start

```sh
host/install.sh                               # framewall + framewall-panels into ~/.local
$EDITOR ~/.config/framewall/config.toml       # presets, encoder, GPU, port
framewall install
```

`host/install.sh` copies framewall to `~/.local/opt/framewall-host` (with
`framewall` and `framewall-panels` in `~/.local/bin`) and writes
`~/.config/framewall/config.toml` from `host/config.example.toml` if you have
no config yet. **Upgrading from v0.2 or older** (the shell version, installed
by copying `host/framewall` to `~/.local/bin`): run `sunshine/build.sh`,
`host/install.sh` and `framewall install` as above. Your
`~/.config/framewall/config` keeps working: `framewall install` converts it
to `config.toml` (the old file is kept as `config.bash-old`), and pairing is
kept.

`framewall install` prints the wall presets, the web UI address, and the
ports to open in your firewall. Open only those; for example, with ufw and
the default port:

```sh
sudo ufw allow proto tcp to any port 48384,48389,48394,48410
sudo ufw allow proto udp to any port 48395,48398,48399,48400,48402
```

Sunshine's web UI (port 48390, used to enter pairing PINs) answers only on
the PC itself, so it needs no firewall rule.

It runs as a systemd user service (`framewall.service`) from login. Run
`framewall install` again after changing the config; pairing is kept.
`host/install.sh --uninstall` removes framewall again (config and pairing
stay in `~/.config/framewall`).

The service works out the desktop each time it starts (at every login), so
one `framewall install` covers every desktop you log into. It goes by the
session's `XDG_CURRENT_DESKTOP`, which systemd user services only see if the
session passes it on (Plasma, GNOME and `niri-session` do; on Sway and
Hyprland, `systemctl --user import-environment` or `uwsm` does). Otherwise it
uses the desktop you installed on. `FRAMEWALL_BACKEND=wlr framewall install`
(or `kwin`, `gnome`) pins one.

### 3. Headset: pair with Moonlight

1. Install Moonlight (Discover in Desktop mode, or
   `flatpak install flathub com.moonlight_stream.Moonlight`).
2. In Moonlight, add the host by IP and port, e.g. `192.168.1.20:48389`, and
   pair it. Enter the PIN at `https://localhost:48390` on the PC.
   I recommend using the ip given by the 6ghz wireless dongle for the lowest latency

framewall-vr connects to the first reachable host whose name ends in
" wall". If you've paired more than one framewall PC, set
`HOST="<PC name> wall"` in `~/.config/framewall-vr.conf` on the headset to
pick one.

That's all Moonlight is needed for: framewall-vr streams on its own.

### 4. Headset: framewall-vr

On the headset (Desktop mode or SSH), download
`framewall-vr-VERSION-steamos-aarch64.tar.gz` from the
[latest release](https://github.com/TylerK26/framewall/releases/latest) and
run its installer:

```sh
tar xf framewall-vr-*-steamos-aarch64.tar.gz
./framewall-vr-*-steamos-aarch64/install.sh
```

Or build it from source instead:

```sh
git clone https://github.com/TylerK26/framewall.git ~/src/framewall
~/src/framewall/vr/build.sh
```

That downloads its dependencies (moonlight-common-c and the OpenXR SDK) and
builds it. Either way it's installed to `~/.local/opt/framewall-vr` with the
launcher at `~/framewall-vr`. In desktop mode, right click `~/framewall-vr`
(click the thumbstick) and click "Add to Steam", then launch it from Steam.
It picks the host's preset matching the headset's refresh rate.

- **Refresh rate:** SteamVR starts a new app at 72 Hz. In SteamVR's video
  settings, set framewall-vr's refresh rate to what you want (144 Hz works
  smoothly on the Steam Frame), and make sure the host has a preset at that
  rate (`host/config.example.toml` has 90, 108, 120 and 144). The per-app render
  resolution doesn't matter: the panels are shown at the headset's own
  resolution regardless.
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
  d-pad, menu = Start, view = Back), with rumble. The grips never reach the
  PC. While the laser is on, or the menu or keyboard is open, the gamepad is
  released.
- **On-screen keyboard** (menu → Show keyboard, or B/Y with the laser on): a
  US keyboard floating low in front of you. Both controllers point at it; a
  trigger or bumper pull presses the key under that controller's dot and
  holds it until you let go, so the PC repeats it and you can type with both
  hands. Shift, Ctrl, Alt and Meta are sticky: tap once for the next key
  only, tap twice quickly to lock one (tap again to release it), e.g. lock
  Alt and tap Tab to switch windows. The laser controller still drives the
  mouse when it points at the panels instead. Hide closes it. To move it,
  pull on the bar under the keys: it follows that controller's laser (turned
  to face you) until you let go, and that controller's thumbstick pushes it
  away (forward) or pulls it closer (back). Shown again, it comes back where
  you left it, or low in front of you if you've turned well away from it.
- **Menu** (both grips): passthrough on/off (remembered), recenter the panels
  in front of you, panels face you on/off (remembered; when on, each panel
  stays where it is but turns to face your head as you lean or move, instead
  of keeping its angle to where you sit), show / hide the keyboard, all panels smaller / bigger, quit (pull twice), and the
  stream's frame rate, latency and connection. While it's open, nothing
  reaches the PC.
- **Passthrough** uses OpenXR's own blend mode (`ALPHA_BLEND`): SteamVR shows
  your room through the app with whatever camera source it uses.
- **Panel sizes and placement:** run `framewall-panels` on the PC while
  streaming (see below). It's a small window with a slider for each panel's
  size, plus distance, height, the gap between panels and the "panels turn
  to face you" switch. The window is on
  your PC's screen, so you can see it in the headset and drag the sliders with
  the laser or the PC's mouse; the panels change as you drag, and the other
  panels move to make room. framewall-vr saves the values on the headset, in
  `~/.config/framewall-vr.conf`.
- That file (created on the first run) can also be edited by hand: save it and
  the panels change right away. It has the stream settings too (preset,
  bitrate, audio, passthrough), which apply on the next start; see
  `client/framewall-vr.conf.example`.
- `~/framewall-vr --list` lists the host's presets, `~/framewall-vr --quit`
  closes a wall left running. The log is `~/.cache/framewall-vr.log`; every
  5 s it shows the headset's and the video's frame rates, missed frames and
  the decoded-to-on-screen time.

To update later: extract a newer release and run its `install.sh`, or, from
source, `git -C ~/src/framewall pull && ~/src/framewall/vr/build.sh`. Your
settings are kept either way.

To make a release tarball, run `vr/package.sh --version vX.Y.Z` on the
headset from a clean checkout; it writes the tarball and its checksum to
`vr/dist/`.

### 5. Host: the panel editor (optional)

`framewall-panels` needs PySide6 or PyQt6, Qt 6.4 or newer with TLS (e.g.
`python-pyqt6` on Arch; the Windows zip includes it). `host/install.sh`
installs it.

It shows up as **Framewall panels** in the app menu, and it can be opened
before or after the stream starts. framewall-vr connects to it at the
host's address on Sunshine's `PORT` + 5 (TCP 48394 by default, among the
ports above). The link is TLS using Moonlight's pairing: the editor accepts
only headsets paired with this PC's Sunshine, and the headset only talks to
the PC it paired with, so nobody else on the network can move the panels.

## Other Wayland compositors (niri, Sway, Hyprland)

**niri: tested** (niri 26.04, streaming to the headset). **Sway, Hyprland and
the rest: experimental**, tested only in headless or nested test sessions
(Sway, Hyprland 0.57). Compositors that offer the wlroots protocols
`wlr-screencopy` and `wlr-output-management` (niri, Sway, Hyprland, labwc,
Wayfire, river, ...) share one backend (`wlr`), picked automatically. It
needs `wlr-randr`, plus the patched Sunshine (patch 0006 adds
`output_name = workspace` for wlr-screencopy: each screen in the wall is
captured on its own and they're combined on the GPU).

Virtual monitors:
- **Sway and Hyprland** make them themselves (Sway's `create_output`,
  Hyprland's headless outputs): nothing else to install.
- **Everywhere else** (niri, labwc, Wayfire, ...) there's no common way to
  make one, so framewall uses the kernel's **vkms** driver: one virtual
  graphics card with up to 8 connectors, which framewall "plugs in" while you
  stream and "unplugs" afterwards. That needs root, so `host/install.sh`
  offers to install a small helper service (`framewall-vkms`) that can only
  plug and unplug those connectors. Your compositor sees them as ordinary
  monitors named `Virtual-1`, `Virtual-2`, ... (`FRAMEWALL_VIRTUAL=vkms` in
  the service's environment uses vkms on Sway and Hyprland too.)

framewall sets their size, refresh rate and position.

```sh
sudo pacman -S --needed wlr-randr
host/install.sh                 # outside Sway/Hyprland: answer "y" for the vkms helper
framewall install
```

To remove everything: `host/install.sh --uninstall` (your config in
`~/.config/framewall` is kept). The helper alone:
`sudo host/vkms-helper/install.sh --uninstall`. The vkms card itself stays
until the next reboot: removing it while the compositor runs can crash the
compositor (seen on niri).

Scaled screens are captured at their logical size (a 2560x1440 screen at 200%
streams as 1280x720), and rotated screens stay black; use 100% and no
rotation for screens in the wall.

## GNOME

**Experimental** (tested against Mutter 51 run headless, not yet on a real
GNOME desktop). The `gnome` backend is picked automatically on GNOME
(Wayland). Nothing runs as root:

- **Virtual monitors** are Mutter's own: each one is a "virtual" screencast
  stream (the same kind GNOME Remote Desktop uses), kept open by a small
  process (`framewall-gnome-monitors`, a user unit) while you stream. They
  show up in Settings as "Virtual remote monitor" and go away when it stops.
- **Screens** are arranged through Mutter's DisplayConfig interface (the one
  GNOME Settings uses), as a temporary configuration: nothing is saved to
  `monitors.xml`, there's no "keep these settings?" prompt, and `down` puts
  your screens back.
- **Capture**: patch 0007 adds `capture = mutter`: one Mutter screencast of
  the wall's rectangle (`RecordArea`).

It needs PyGObject and GStreamer's PipeWire plugin (`framewall install`
checks):

```sh
sudo pacman -S --needed python-gobject gst-plugin-pipewire     # Arch
sudo apt install python3-gi gir1.2-gstreamer-1.0 gstreamer1.0-pipewire  # Debian/Ubuntu
host/install.sh
framewall install
```

`host/install.sh --uninstall` removes it all. As on the other compositors,
screens in the wall should use 100% scaling.

## Windows host

Windows 10 21H2+ or 11 (64-bit) with a GPU that has a hardware encoder
(NVIDIA, AMD or Intel). Nothing to build: download
`framewall-windows-<version>.zip` from the
[latest release](https://github.com/TylerK26/framewall/releases/latest),
extract it, and run `install.ps1`:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

The zip holds the patched Sunshine, an embedded Python with PySide6, the
SudoVDA driver and ViGEmBus. `install.ps1` asks for administrator rights
once, to install the drivers and add firewall rules for framewall's ports
(private and domain networks only). **Set the network the headset connects
through to Private**: your Wi-Fi or Ethernet, and the Steam Frame wireless
adapter's network if you use it (Settings > Network & internet > the network's
properties > Network profile type, or `Set-NetConnectionProfile -InterfaceAlias
"Wi-Fi" -NetworkCategory Private` as administrator). On a Public network the
headset can't reach the PC; `install.ps1` lists networks that are still
Public. Everything
else installs for your user only, in `%LOCALAPPDATA%\Programs\framewall`.
framewall then starts at every login (no Windows service). The config is
`%APPDATA%\framewall\config.toml`. After editing it, run `framewall install`
again. Pair as in step 3; the PIN goes in at `https://localhost:48390`.

> **Security note: SudoVDA's certificate.** SudoVDA, the virtual display
> driver, is signed with its author's own certificate (`CN=sudovda@su.mk`),
> not by Microsoft. Windows only installs it once that certificate is in the
> machine's **Trusted Root** and **Trusted Publishers** stores (Apollo's
> installer does the same). Anything else signed with that certificate would
> then be trusted as well. `install.ps1` asks before adding it.
> `uninstall.ps1 -RemoveDriver` removes the driver and the certificate.

Windows limitations, for now:
- SDR only.
- The wall is captured on one GPU: the one driving the primary screen (or
  `adapter` in the config). The virtual monitors are rendered there.
  Physical screens on another GPU, and rotated screens, show as black areas.
- Gamepads (the controllers as an Xbox controller) need ViGEmBus, which the
  installer offers. Mouse and keyboard work without it.
- Display scaling is fine on Windows (positions are in pixels).
- While a wall is up, Windows' display mode is Extend: when Windows mirrors
  a new virtual monitor onto an existing screen (seen on a laptop with one
  screen), framewall switches to Extend, since a mirrored monitor has no
  desktop of its own to capture. Screens you had on Duplicate get extended
  too. If `framewall.log` says "virtual monitor 1 never appeared", press
  Win+P, pick Extend, and start the stream again.
- Tested on one PC so far: a laptop (Intel Arc iGPU, one screen), streaming
  to the Steam Frame.

Updating: extract the new zip and run its `install.ps1` (settings and
pairing are kept). Uninstall:
`%LOCALAPPDATA%\Programs\framewall\uninstall.ps1` (`-RemoveDriver` also
removes SudoVDA and its certificate, `-Purge` your settings and pairing).

To build the zip yourself, run the workflow (GitHub Actions → Windows →
Run workflow; the zip is under the run's Artifacts), or follow its steps: it
builds Sunshine with MSYS2 UCRT64 and runs `windows/package.ps1`. A release
tag (e.g. `0.3.0`) builds it as that version.

## Configuration

Host (`config.toml`, see `host/config.example.toml` for every setting):

| Setting | Meaning |
|---|---|
| `presets` | One line per wall: `"COUNT WIDTHxHEIGHT REFRESH"`, e.g. `"2 1920x1080 144"` |
| `physical` | Physical screens in the wall: `"all"` (default), `"primary"`, a list of output names, or `"none"`. Screens left out keep working where they are. |
| `encoder` / `adapter` | `"auto"` (default). On Linux: the GPU the desktop draws on, picked each time the service starts (VA-API on Intel/AMD, NVENC on NVIDIA if Sunshine was built with CUDA, else Vulkan), so hybrid laptops work in any MUX mode. On Windows: the GPU of the primary screen. Or set an encoder (Linux: `vaapi`, `nvenc`, `vulkan`, `software`; Windows: `nvenc`, `amdvce`, `quicksync`, `software`) and a GPU |
| `vaapi_quality` | VA-API encoder preset: `speed` (default; the fastest, which 144 Hz walls need), `balanced`, `quality`, `auto` |
| `fec_percent` | Error correction share of the stream (Sunshine's default is 20); more rides out bigger bursts of Wi-Fi loss |
| `port` | Sunshine base port (separate from a normal Sunshine on 47989) |
| `name` | Host name shown in Moonlight |

The wall is side by side: the physical screens in the middle (moving as one
block, keeping their arrangement), the virtual monitors split left and right.

**Multiple monitors.** All physical screens are included by default, in the
arrangement you have; your arrangement is restored when the stream ends. Set
`physical` to include only some of them: the others keep working where they
are, and the wall is placed to their right. Multi-monitor layouts are tested
with simulated screens only.

Headset (`~/.config/framewall-vr.conf`): `SIZE`, `SCREENS_SIZE`,
`VIRTUAL1_SIZE`, `VIRTUAL2_SIZE`, ..., `DISTANCE`, `HEIGHT`, `GAP`,
`FACE_HEAD` (applied live; `FACE_HEAD` is also in the menu), `PASSTHROUGH` (also in the menu), and `APP`, `BITRATE_KBPS`, `AUDIO`,
`HOST`, `QUIT_ON_EXIT`, `FOVEATED`, `FOVEATED_SCALE`, `FOVEA` (applied on the next start; `FOVEATED` is also in the menu).

**Foveated streaming** (`FOVEATED=1`): the stream is `FOVEATED_SCALE` of the
wall per side (0.7 = about half the pixels, so half the encoding work and
Wi-Fi traffic at the same quality), with the middle `FOVEA` of it (per side)
at full resolution where you look; the rest of the wall is squeezed into what
is left (by 1.9x with the defaults, about what the headset's display shows
anyway at normal panel sizes). The menu shows whether the host is foveating
and whether it follows your eyes or your head. Needs the host's Sunshine built
with patch 0003 (Linux) or 0005 (Windows); an older host still works, just less sharp (the whole wall
scaled into the smaller stream).

## Tips

- **Match the refresh rate to the headset.** framewall-vr picks the preset at
  the headset's rate; a stream faster than the headset only costs GPU time.
- **Sharper text:**
  - Raise `BITRATE_KBPS` (e.g. `150000`).
  - Switch the host's font smoothing to **grayscale**: RGB subpixel fringes
    smear after video compression and VR scaling.
- **Brief freezes with blocky images** come from short bursts of Wi-Fi packet
  loss: the picture waits for a new keyframe (Sunshine's VA-API encoder can't
  recover any other way). On a Linux host, the Steam Frame's USB wireless
  adapter currently drops out briefly from time to time, which is the likely
  cause; it isn't framewall's encoder or decoder. A higher `FEC_PERCENT` or a
  lower `BITRATE_KBPS` may soften it.
- **Hybrid laptops (Linux):** `encoder = "auto"` follows the MUX mode: in integrated and
  hybrid mode the desktop draws on the integrated GPU and framewall encodes there
  (VA-API), keeping the discrete GPU free for games and asleep when idle; in
  discrete mode it encodes on the NVIDIA GPU (NVENC). Switching modes needs a
  reboot anyway, and the service picks again when it starts.

## Known limitations

- Linux: KDE Plasma and niri; experimentally GNOME, Sway, Hyprland and
  other wlroots-style compositors (see the table at the top).
- Linux: screens must use 100% scaling.
- Windows: see [Windows host](#windows-host).
- `krfb-virtualmonitor` also opens a VNC server per virtual monitor (ports
  5911, 5912, …). framewall runs it in an empty network namespace, so those
  servers can't be reached at all, not even from the PC. That needs
  unprivileged user namespaces (on by default on Arch, Fedora and Ubuntu);
  without them `framewall up` warns, and you should keep those ports closed in
  your firewall.
- Don't add or remove other monitors while a wall is streaming: the desktop
  reshuffles the layout and the mouse mapping goes wrong until you reconnect.

## Roadmap

- Windows: more hardware (desktops with NVIDIA/AMD GPUs, several screens);
  later a one-file installer (`.exe`) instead of the zip.
- GNOME, Sway, Hyprland: test on real desktops. Wayland only everywhere: no
  X11.
- niri's own virtual outputs instead of vkms, once they land in niri.

## License

GPL-3.0-or-later. The Sunshine patches are derivatives of
[Sunshine](https://github.com/LizardByte/Sunshine) (GPL-3.0).

framewall-vr @VERSION@ for the Steam Frame (SteamOS, aarch64)
===========================================================

The headset side of framewall: shows the wall streamed from your PC as
separate curved panels around you. The PC side (`framewall`, for Windows
and Linux) comes from the same release page and repository:

    https://github.com/TylerK26/framewall

Install (Desktop mode Konsole, or SSH):

    tar xf framewall-vr-@VERSION@-steamos-aarch64.tar.gz
    ./framewall-vr-@VERSION@-steamos-aarch64/install.sh

That installs to ~/.local/opt/framewall-vr and puts the launcher at
~/framewall-vr. In Desktop mode, right click ~/framewall-vr, click
"Add to Steam", then launch it from Steam. SteamVR starts new apps at
72 Hz: set framewall-vr's refresh rate in SteamVR's video settings.

Picking the PC and pairing: the headset lists the computers running
`framewall` on the local network; point at one and pull the trigger. The
first time with a PC it shows a PIN; on that PC, run

    framewall pair PIN

To always connect to one PC (or reach one the list can't find: another
subnet, a VPN), set `host` in ~/.config/framewall-vr/settings.toml to its
address. The menu's "Switch computer" goes back to the list.

Settings: ~/.config/framewall-vr/settings.toml, created with comments on
the first start (settings.example.toml in this folder is the same). Panels
can also be moved and resized in the headset: both grips open the menu,
then "Edit panels". Log: ~/.cache/framewall-vr.log.

Update: extract a newer release and run its install.sh. Settings are kept.

Contents
  framewall-vr            the app
  framewall-vr-launcher   launcher template (install.sh writes ~/framewall-vr)
  install.sh              installer
  settings.example.toml   the settings, documented
  LICENSES/               licenses of framewall and the Rust crates built in
  SOURCES.txt             exact source versions of this build

framewall is GPL-3.0-or-later. The source of this build is in the
repository at the commit listed in SOURCES.txt.

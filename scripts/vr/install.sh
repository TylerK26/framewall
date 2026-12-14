#!/usr/bin/env bash
# Install framewall-vr from a release tarball. Run on the headset (Steam
# Frame), from the extracted folder:
#
#   ./install.sh [--prefix DIR]     default prefix: ~/.local/opt/framewall-vr
#
# Installs the app into the prefix and the Steam launcher as ~/framewall-vr
# (add that to Steam as a non-Steam game). Running it again with a newer
# release updates in place; your settings (~/.config/framewall-vr/) are
# kept, and settings from the older app (~/.config/framewall-vr.conf) are
# taken over on the first start.
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
prefix="$HOME/.local/opt/framewall-vr"
while [[ $# -gt 0 ]]; do
    case "$1" in
    --prefix) prefix="$2"; shift 2 ;;
    *) echo "usage: $0 [--prefix DIR]" >&2; exit 2 ;;
    esac
done

if [[ "$(uname -m)" != aarch64 ]]; then
    echo "this build is for the Steam Frame (aarch64); this machine is $(uname -m)" >&2
    exit 1
fi

mkdir -p "$prefix"
install -m 755 "$here/framewall-vr" "$prefix/framewall-vr.new"
mv -f "$prefix/framewall-vr.new" "$prefix/framewall-vr"
install -m 644 "$here/settings.example.toml" "$prefix/settings.example.toml"
# An OpenXR loader from an older release (libopenxr_loader.so.1) may stay:
# framewall-vr uses one next to it if present, else the system's, else it
# loads SteamVR's runtime directly. It needs none of them.
rm -f "$prefix/libopenvr_api.so"   # from the overlay version

launcher="$HOME/framewall-vr"
sed "s|^BIN=.*|BIN=\"$prefix/framewall-vr\"|" "$here/framewall-vr-launcher" > "$launcher.new"
chmod 755 "$launcher.new"
mv -f "$launcher.new" "$launcher"

# The binary needs only glibc; Vulkan, OpenXR, PulseAudio and the video
# decoder are found at run time. Check what it will find.
[[ -e /dev/video-dec0 ]] || echo "warning: no /dev/video-dec0 (the hardware video decoder)" >&2
have_pulse=0
for f in /usr/lib/libpulse-simple.so.0 /usr/lib64/libpulse-simple.so.0 /usr/lib/*/libpulse-simple.so.0; do
    [[ -e "$f" ]] && have_pulse=1
done
((have_pulse)) || echo "note: no libpulse-simple.so.0: framewall-vr will play no sound" >&2

echo "installed: $prefix/framewall-vr"
echo "launcher:  $launcher"
echo
echo "In Desktop mode, right click ~/framewall-vr, click \"Add to Steam\","
echo "then launch it from Steam. Set its refresh rate in SteamVR's video settings."
echo "The first start shows a PIN in the headset: on the PC, run  framewall pair PIN"

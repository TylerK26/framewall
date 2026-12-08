#!/bin/sh
# Install framewall's host programs for this user (Linux):
#   ~/.local/opt/framewall-host/   framewall, framewall-panels, framewall_host/
#   ~/.local/bin/framewall, ~/.local/bin/framewall-panels (links)
#   the "Framewall panels" app menu entry
# and, on desktops other than KDE Plasma, Sway and Hyprland (niri, labwc, ...), the
# virtual monitor helper (vkms, asks for your password once; see
# vkms-helper/install.sh).
# Then configure (~/.config/framewall/config.toml) and run `framewall install`.
#
#   host/install.sh               install / update
#   host/install.sh --uninstall   remove all of it (your config and pairing
#                                 in ~/.config/framewall are kept)
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dest=${FRAMEWALL_PREFIX:-$HOME/.local/opt/framewall-host}
bin=$HOME/.local/bin
apps=$HOME/.local/share/applications
conf=${XDG_CONFIG_HOME:-$HOME/.config}/framewall

as_root() {
    if [ "$(id -u)" = 0 ]; then "$@"; elif command -v sudo >/dev/null; then sudo "$@"; else
        echo "framewall: need root for: $*" >&2; return 1; fi
}

if [ "${1:-}" = "--uninstall" ]; then
    [ -x "$bin/framewall" ] && "$bin/framewall" uninstall || true
    rm -f "$bin/framewall" "$bin/framewall-panels" "$apps/framewall-panels.desktop"
    rm -rf "$dest"
    if [ -e /etc/systemd/system/framewall-vkms.socket ]; then
        echo "framewall: removing the virtual monitor helper (needs your password)"
        as_root sh "$here/vkms-helper/install.sh" --uninstall
    fi
    echo "framewall: removed (config and pairing kept in $conf; delete that folder to remove them too)"
    exit 0
fi

python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null ||
    { echo "framewall needs Python 3.11 or newer (python3)" >&2; exit 1; }

rm -rf "$dest.new"
mkdir -p "$dest.new"
cp -R "$here/framewall" "$here/framewall-panels" "$here/framewall_host" "$here/vkms-helper" "$dest.new/"
find "$dest.new" -name __pycache__ -prune -exec rm -rf {} +
rm -rf "$dest"
mv "$dest.new" "$dest"

mkdir -p "$bin" "$apps"
ln -sfn "$dest/framewall" "$bin/framewall"
ln -sfn "$dest/framewall-panels" "$bin/framewall-panels"
cp "$here/framewall-panels.desktop" "$apps/framewall-panels.desktop"

if [ ! -e "$conf/config.toml" ] && [ ! -e "$conf/config" ]; then
    mkdir -p "$conf"
    cp "$here/config.example.toml" "$conf/config.toml"
    echo "framewall: wrote $conf/config.toml (edit the presets, then run \`framewall install\`)"
fi

# The virtual monitor helper: not on KDE (krfb-virtualmonitor), GNOME
# (Mutter's virtual monitors), Sway or Hyprland (their own headless outputs).
desk=$(printf '%s' "${XDG_CURRENT_DESKTOP:-}" | tr 'A-Z' 'a-z')
case "$desk" in
    *kde*|*plasma*|*gnome*|*sway*|*hyprland*) need_vkms=no ;;
    *) need_vkms=yes ;;
esac
case "$desk" in
    *kde*|*plasma*) ;;
    *gnome*)
        python3 -c "import gi; gi.require_version('Gst', '1.0'); from gi.repository import Gst; Gst.init(None); \
import sys; sys.exit(Gst.ElementFactory.find('pipewiresrc') is None)" 2>/dev/null ||
            echo "framewall: also install PyGObject and GStreamer's PipeWire plugin" \
                 "(e.g. pacman -S python-gobject gst-plugin-pipewire): they keep the virtual monitors open" ;;
    *)
        command -v wlr-randr >/dev/null ||
            echo "framewall: also install wlr-randr (e.g. pacman -S wlr-randr): it arranges the screens" ;;
esac
if [ "$need_vkms" = yes ]; then
    if [ -e /etc/systemd/system/framewall-vkms.socket ] &&
        cmp -s "$here/vkms-helper/framewall-vkms-helper" /usr/local/libexec/framewall-vkms-helper; then
        :   # installed and current
    else
        echo "framewall: the virtual monitors need a small root helper (vkms): it can only plug and"
        echo "  unplug framewall's virtual monitors, runs only when asked, and only you can ask it."
        printf "  Install it now (asks for your password)? [Y/n] "
        read -r answer || answer=n
        case "$answer" in
            [nN]*) echo "  skipped: run \`sudo $here/vkms-helper/install.sh $(id -un)\` later" ;;
            *) as_root sh "$here/vkms-helper/install.sh" "$(id -un)" ;;
        esac
    fi
fi
echo "framewall: installed to $dest; run \`framewall install\` to (re)start the service"
echo "  remove everything with: $here/install.sh --uninstall"

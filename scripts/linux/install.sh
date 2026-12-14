#!/bin/sh
# Install framewall's host for this user (Linux):
#   ~/.local/opt/framewall/        framewall, framewall-vkms-helper
#   ~/.local/bin/framewall         (a link)
#   ~/.config/framewall/config.toml (if there is none yet)
# then `framewall install` (the login service). With your password (asks
# first): a udev rule so framewall may create the headset's input devices,
# and, on desktops other than KDE Plasma, GNOME, Sway and Hyprland (niri,
# labwc, ...), the virtual monitor helper (vkms; see root-setup.sh).
#
#   scripts/linux/install.sh                  build (cargo) and install / update
#   scripts/linux/install.sh --bin-dir DIR    install the programs in DIR instead
#                                             (framewall, framewall-vkms-helper)
#   scripts/linux/install.sh --uninstall      remove all of it (your config and
#                                             pairing in ~/.config/framewall stay)
#
# FRAMEWALL_PREFIX changes ~/.local/opt/framewall.
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
dest=${FRAMEWALL_PREFIX:-$HOME/.local/opt/framewall}
bin=$HOME/.local/bin
conf=${XDG_CONFIG_HOME:-$HOME/.config}/framewall
bindir=
mode=install

while [ $# -gt 0 ]; do
    case "$1" in
        --bin-dir) bindir=${2:?--bin-dir needs a folder}; shift 2 ;;
        --bin-dir=*) bindir=${1#--bin-dir=}; shift ;;
        --uninstall) mode=uninstall; shift ;;
        -h|--help) sed -n '2,19p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "unknown option: $1 (see --help)" >&2; exit 2 ;;
    esac
done

as_root() {
    if [ "$(id -u)" = 0 ]; then "$@"; elif command -v sudo >/dev/null; then sudo "$@"; else
        echo "framewall: need root for: $*" >&2; return 1; fi
}

ask() {   # ask "question" -> 0 for yes (the default)
    printf '%s [Y/n] ' "$1"
    read -r answer || answer=n
    case "$answer" in [nN]*) return 1 ;; *) return 0 ;; esac
}

if [ "$mode" = uninstall ]; then
    if [ -x "$dest/framewall" ]; then "$dest/framewall" uninstall || true; fi
    rm -f "$bin/framewall"
    rm -rf "$dest"
    if [ -e /etc/systemd/system/framewall-vkms.socket ] || [ -e /etc/udev/rules.d/70-framewall-uinput.rules ]; then
        echo "framewall: removing the system pieces (vkms helper, uinput rule; needs your password)"
        as_root sh "$here/root-setup.sh" uninstall
    fi
    echo "framewall: removed (config and pairing kept in $conf; delete that folder to remove them too)"
    exit 0
fi

# ---- the programs -------------------------------------------------------------
if [ -z "$bindir" ]; then
    command -v cargo >/dev/null ||
        { echo "framewall: cargo not found: install Rust (https://rustup.rs) or use --bin-dir" >&2; exit 1; }
    echo "framewall: building (cargo build --release)..."
    (cd "$root" && cargo build --release -p framewall --bin framewall &&
        cargo build --release -p framewall-linux --bin framewall-vkms-helper)
    bindir=${CARGO_TARGET_DIR:-$root/target}/release
fi
for f in framewall framewall-vkms-helper; do
    [ -x "$bindir/$f" ] || { echo "framewall: $bindir/$f is missing" >&2; exit 1; }
done

rm -rf "$dest.new"
mkdir -p "$dest.new"
cp "$bindir/framewall" "$bindir/framewall-vkms-helper" "$dest.new/"
rm -rf "$dest"
mv "$dest.new" "$dest"
mkdir -p "$bin"
ln -sfn "$dest/framewall" "$bin/framewall"
case ":$PATH:" in *":$bin:"*) ;; *) echo "framewall: add $bin to your PATH" ;; esac

# ---- config ---------------------------------------------------------------------
example=$root/crates/host-api/config.example.toml
[ -f "$example" ] || example=$bindir/config.example.toml
if [ ! -e "$conf/config.toml" ] && [ -f "$example" ]; then
    mkdir -p "$conf"
    cp "$example" "$conf/config.toml"
    echo "framewall: wrote $conf/config.toml (the presets and other settings)"
fi

# ---- system pieces (root) -------------------------------------------------------
if [ ! -e /etc/udev/rules.d/70-framewall-uinput.rules ] && [ ! -w /dev/uinput ]; then
    echo "framewall: the headset's mouse, keyboard and gamepad need /dev/uinput, which only root"
    echo "  may use now. A udev rule can give it to whoever is logged in at this PC."
    if ask "  Install the rule now (asks for your password)?"; then
        as_root sh "$here/root-setup.sh" udev
    else
        echo "  skipped: run \`sudo $here/root-setup.sh udev\` later"
    fi
fi

# The virtual monitor helper: not on KDE (KWin's own virtual outputs), GNOME
# (Mutter's), Sway or Hyprland (their headless outputs).
desk=$(printf '%s' "${XDG_CURRENT_DESKTOP:-}" | tr 'A-Z' 'a-z')
case "$desk" in
    *kde*|*plasma*|*gnome*|*sway*|*hyprland*) need_vkms=no ;;
    *) need_vkms=yes ;;
esac
if [ "$need_vkms" = yes ]; then
    if [ -e /etc/systemd/system/framewall-vkms.socket ] &&
        cmp -s "$dest/framewall-vkms-helper" /usr/local/libexec/framewall-vkms-helper; then
        :   # installed and current
    else
        echo "framewall: the virtual monitors need a small root helper (vkms): it can only plug and"
        echo "  unplug framewall's virtual monitors, runs only when asked, and only you can ask it."
        if ask "  Install it now (asks for your password)?"; then
            as_root sh "$here/root-setup.sh" vkms "$(id -un)" "$dest/framewall-vkms-helper"
        else
            echo "  skipped: run \`sudo $here/root-setup.sh vkms $(id -un) $dest/framewall-vkms-helper\` later"
        fi
    fi
fi

# ---- the service ----------------------------------------------------------------
"$dest/framewall" install

port=$(sed -n 's/^[[:space:]]*port[[:space:]]*=[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$conf/config.toml" 2>/dev/null | head -n 1)
port=${port:-48389}
echo "framewall: installed to $dest"
echo "  If a firewall runs, open port $port for TCP and UDP from the headset's network, e.g."
echo "    sudo firewall-cmd --permanent --add-port=$port/tcp --add-port=$port/udp && sudo firewall-cmd --reload"
echo "    sudo ufw allow $port/tcp && sudo ufw allow $port/udp"
echo "  remove everything with: $here/install.sh --uninstall"

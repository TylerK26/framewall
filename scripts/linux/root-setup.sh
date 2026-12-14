#!/bin/sh
# framewall's system-wide pieces (Linux), as root. install.sh runs this
# through sudo; you can also run it yourself:
#
#   sudo scripts/linux/root-setup.sh udev
#       /etc/udev/rules.d/70-framewall-uinput.rules: the user at the seat may
#       use /dev/uinput (the headset's mouse, keys and gamepad), and
#       /etc/modules-load.d/framewall-uinput.conf (load uinput at boot)
#   sudo scripts/linux/root-setup.sh vkms USER HELPER
#       the virtual monitor helper (vkms) for USER only:
#       /usr/local/libexec/framewall-vkms-helper (a copy of HELPER),
#       /etc/systemd/system/framewall-vkms.socket, framewall-vkms@.service,
#       /etc/modprobe.d/framewall-vkms.conf. Nothing runs until framewall
#       asks (socket activation).
#   sudo scripts/linux/root-setup.sh uninstall
#       removes all of the above. A vkms device made earlier stays until the
#       next reboot (removing it while you're logged in can crash the
#       compositor).
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
libexec=/usr/local/libexec/framewall-vkms-helper
units=/etc/systemd/system
modprobe=/etc/modprobe.d/framewall-vkms.conf
rule=/etc/udev/rules.d/70-framewall-uinput.rules
modload=/etc/modules-load.d/framewall-uinput.conf

[ "$(id -u)" = 0 ] || { echo "run as root: sudo $0 $*" >&2; exit 1; }

case "${1:-}" in
udev)
    install -D -m 644 "$here/70-framewall-uinput.rules" "$rule"
    printf 'uinput\n' > "$modload"
    chmod 644 "$modload"
    modprobe uinput 2>/dev/null || true
    udevadm control --reload 2>/dev/null || true
    udevadm trigger --action=change --sysname-match=uinput 2>/dev/null || true
    echo "framewall: /dev/uinput is now yours while you're logged in at this PC ($rule)."
    ;;
vkms)
    user=${2:-}
    helper=${3:-}
    [ -n "$user" ] && [ -n "$helper" ] || { echo "usage: sudo $0 vkms USER HELPER" >&2; exit 2; }
    id -u "$user" >/dev/null 2>&1 || { echo "no such user: $user" >&2; exit 2; }
    case "$user" in *[!A-Za-z0-9._-]*) echo "unusual user name: $user" >&2; exit 2 ;; esac
    [ -f "$helper" ] || { echo "no helper at $helper" >&2; exit 2; }
    install -D -o root -g root -m 755 "$helper" "$libexec"
    install -D -m 644 "$here/framewall-vkms@.service" "$units/framewall-vkms@.service"
    sed "s/@USER@/$user/" "$here/framewall-vkms.socket" > "$units/framewall-vkms.socket"
    chmod 644 "$units/framewall-vkms.socket"
    install -D -m 644 "$here/framewall-vkms.conf" "$modprobe"
    systemctl daemon-reload
    systemctl enable framewall-vkms.socket
    systemctl restart framewall-vkms.socket
    echo "framewall: vkms helper installed for $user (/run/framewall-vkms.sock)."
    ;;
uninstall)
    systemctl disable --now framewall-vkms.socket 2>/dev/null || true
    rm -f "$units/framewall-vkms.socket" "$units/framewall-vkms@.service" "$libexec" "$modprobe" "$rule" "$modload"
    systemctl daemon-reload 2>/dev/null || true
    udevadm control --reload 2>/dev/null || true
    echo "framewall: system pieces removed (vkms helper, uinput rule)."
    if [ -d /sys/kernel/config/vkms/framewall ]; then
        echo "  framewall's virtual monitor device stays until the next reboot."
    fi
    ;;
*)
    echo "usage: sudo $0 udev | vkms USER HELPER | uninstall" >&2
    exit 2
    ;;
esac

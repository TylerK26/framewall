#!/bin/sh
# Install or remove framewall's virtual monitor helper (vkms), as root:
#
#   sudo host/vkms-helper/install.sh USER       install, for USER only
#   sudo host/vkms-helper/install.sh --uninstall
#
# Installs:
#   /usr/local/libexec/framewall-vkms-helper
#   /etc/systemd/system/framewall-vkms.socket, framewall-vkms@.service
#   /etc/modprobe.d/framewall-vkms.conf
# Nothing runs until framewall asks (socket activation). Uninstalling removes
# all of these; a vkms device made earlier stays until the next reboot
# (removing it while you're logged in can crash the compositor).
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
libexec=/usr/local/libexec/framewall-vkms-helper
units=/etc/systemd/system
modprobe=/etc/modprobe.d/framewall-vkms.conf

[ "$(id -u)" = 0 ] || { echo "run as root: sudo $0 ${1:-USER}" >&2; exit 1; }

if [ "${1:-}" = "--uninstall" ]; then
    systemctl disable --now framewall-vkms.socket 2>/dev/null || true
    rm -f "$units/framewall-vkms.socket" "$units/framewall-vkms@.service" "$libexec" "$modprobe"
    systemctl daemon-reload
    echo "framewall: vkms helper removed."
    if [ -d /sys/kernel/config/vkms/framewall ]; then
        echo "  framewall's virtual monitor device stays until the next reboot."
    fi
    exit 0
fi

user=${1:-}
[ -n "$user" ] || { echo "usage: sudo $0 USER | --uninstall" >&2; exit 2; }
id -u "$user" >/dev/null 2>&1 || { echo "no such user: $user" >&2; exit 2; }

install -D -m 755 "$here/framewall-vkms-helper" "$libexec"
install -D -m 644 "$here/framewall-vkms@.service" "$units/framewall-vkms@.service"
sed "s/@USER@/$user/" "$here/framewall-vkms.socket" > "$units/framewall-vkms.socket"
chmod 644 "$units/framewall-vkms.socket"
install -D -m 644 "$here/framewall-vkms.conf" "$modprobe"
systemctl daemon-reload
systemctl enable framewall-vkms.socket
systemctl restart framewall-vkms.socket
echo "framewall: vkms helper installed for $user (/run/framewall-vkms.sock)."
echo "  remove it with: sudo $0 --uninstall"

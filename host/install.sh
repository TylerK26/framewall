#!/bin/sh
# Install framewall's host programs for this user (Linux):
#   ~/.local/opt/framewall-host/   framewall, framewall-panels, framewall_host/
#   ~/.local/bin/framewall, ~/.local/bin/framewall-panels (links)
#   the "Framewall panels" app menu entry
# Then configure (~/.config/framewall/config.toml) and run `framewall install`.
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
dest=${FRAMEWALL_PREFIX:-$HOME/.local/opt/framewall-host}
bin=$HOME/.local/bin

python3 -c 'import sys; sys.exit(sys.version_info < (3, 11))' 2>/dev/null ||
    { echo "framewall needs Python 3.11 or newer (python3)" >&2; exit 1; }

rm -rf "$dest.new"
mkdir -p "$dest.new"
cp -R "$here/framewall" "$here/framewall-panels" "$here/framewall_host" "$dest.new/"
find "$dest.new" -name __pycache__ -prune -exec rm -rf {} +
rm -rf "$dest"
mv "$dest.new" "$dest"

mkdir -p "$bin"
ln -sfn "$dest/framewall" "$bin/framewall"
ln -sfn "$dest/framewall-panels" "$bin/framewall-panels"
mkdir -p "$HOME/.local/share/applications"
cp "$here/framewall-panels.desktop" "$HOME/.local/share/applications/framewall-panels.desktop"

conf=${XDG_CONFIG_HOME:-$HOME/.config}/framewall
if [ ! -e "$conf/config.toml" ] && [ ! -e "$conf/config" ]; then
    mkdir -p "$conf"
    cp "$here/config.example.toml" "$conf/config.toml"
    echo "framewall: wrote $conf/config.toml (edit the presets, then run \`framewall install\`)"
fi
echo "framewall: installed to $dest; run \`framewall install\` to (re)start the service"

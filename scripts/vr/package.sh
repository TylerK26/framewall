#!/usr/bin/env bash
# Build a framewall-vr release tarball for the Steam Frame (aarch64). Runs on
# any Linux machine with Rust, zig and cargo-zigbuild (the binary needs no
# libraries but glibc 2.35+; everything else is loaded at run time):
#
#   scripts/vr/package.sh [--version VER] [--out DIR] [--allow-dirty]
#
#   --version      release version (default: `git describe --tags --always`)
#   --out          where the tarball goes (default: dist/)
#   --allow-dirty  package uncommitted changes (not for releases)
#
# Writes framewall-vr-VER-steamos-aarch64.tar.gz and its .sha256: the
# stripped binary, the launcher, an installer, the example settings, the
# licenses and the exact source versions. It does not install anything.
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
version=""
out="$repo/dist"
dirty=0
while [[ $# -gt 0 ]]; do
    case "$1" in
    --version) version="$2"; shift 2 ;;
    --out) out="$2"; shift 2 ;;
    --allow-dirty) dirty=1; shift ;;
    *) echo "usage: $0 [--version VER] [--out DIR] [--allow-dirty]" >&2; exit 2 ;;
    esac
done

commit="$(git -C "$repo" rev-parse HEAD)"
if [[ $dirty == 0 && -n "$(git -C "$repo" status --porcelain --untracked-files=no)" ]]; then
    echo "the repo has uncommitted changes; a release must match a commit (--allow-dirty to package anyway)" >&2
    git -C "$repo" status --short --untracked-files=no >&2
    exit 1
fi
[[ -n "$version" ]] || version="$(git -C "$repo" describe --tags --always)"

target=aarch64-unknown-linux-gnu
glibc=2.35   # the oldest glibc it runs on (the Frame has newer)
command -v cargo-zigbuild >/dev/null || { echo "needs cargo-zigbuild (and zig): pip install cargo-zigbuild" >&2; exit 1; }
(cd "$repo" && CARGO_PROFILE_RELEASE_DEBUG=0 CARGO_PROFILE_RELEASE_STRIP=symbols \
    cargo zigbuild --release --locked --target "$target.$glibc" -p framewall-vr)
bin="${CARGO_TARGET_DIR:-$repo/target}/$target/release/framewall-vr"

arch=aarch64
name="framewall-vr-$version-steamos-$arch"
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
pkg="$stage/$name"
mkdir -p "$pkg/LICENSES"

install -m 755 "$bin" "$pkg/framewall-vr"
install -m 755 "$here/framewall-vr" "$pkg/framewall-vr-launcher"
install -m 755 "$here/install.sh" "$pkg/install.sh"
install -m 644 "$repo/crates/vr/settings.example.toml" "$pkg/settings.example.toml"
sed "s/@VERSION@/$version/g" "$here/README.txt" > "$pkg/README.txt"
install -m 644 "$repo/LICENSE" "$pkg/LICENSES/framewall-GPL-3.0.txt"
# The Rust crates built into the binary, with their licenses.
(cd "$repo" && cargo tree --locked -p framewall-vr --target "$target" -e normal,build --prefix none \
    -f '{p}  {l}  {r}' | sed 's/ (\*)$//; s/ ([^)]*framewall[^)]*)//' | sort -u) > "$pkg/LICENSES/rust-crates.txt"

cat > "$pkg/SOURCES.txt" <<SRC
framewall-vr $version, built $(date -u +%Y-%m-%d) with $(rustc --version) for $target (glibc $glibc+)

framewall  https://github.com/TylerK26/framewall  $commit$([[ $dirty == 1 ]] && echo " (with uncommitted changes)")

The Rust crates and their exact versions are pinned in Cargo.lock at that
commit (listed with their licenses in LICENSES/rust-crates.txt). To
rebuild: check out the commit and run scripts/vr/package.sh.

Linked: $(readelf -d "$pkg/framewall-vr" 2>/dev/null | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort -u | tr '\n' ' ')
Loaded at run time: libvulkan.so.1, an OpenXR loader or SteamVR's runtime
(from its active_runtime.json), libpulse-simple.so.0 (sound), /dev/video-dec0.
SRC

mkdir -p "$out"
tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "$out/$name.tar.gz" "$name"
(cd "$out" && sha256sum "$name.tar.gz" > "$name.tar.gz.sha256")
echo "release: $out/$name.tar.gz"
cat "$out/$name.tar.gz.sha256"

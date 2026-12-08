#!/usr/bin/env bash
# Build Sunshine with framewall's patches and install it to a private prefix
# (default ~/.local/opt/sunshine-wall). Your normal Sunshine package is not
# touched.
#
#   sunshine/build.sh [--prefix DIR] [--src DIR] [--cuda | --no-cuda]
#
# The patches (0*.patch, applied in order):
#   0001  `output_name = workspace` for Sunshine's KWin capture: the bounding
#         box of all screens as one stream (KWin's stream_region).
#   0002  SUNSHINE_CAPTURE_GPU_VENDOR: framewall tells Sunshine which GPU KWin
#         draws on, so NVENC reads KWin's frames straight from the NVIDIA GPU
#         on a hybrid laptop in discrete mode too.
#   0003  Foveated streaming: with SUNSHINE_FOVEATION_PORT set, framewall-vr's
#         gaze requests (UDP) make the converter warp the wall into a smaller
#         stream, full resolution where you look (see vr/src/fovea.h).
#   0004  Windows: `output_name = workspace` for Desktop Duplication: the
#         region in SUNSHINE_WORKSPACE_REGION_FILE (several displays) as one
#         stream.
#   0005  Windows: foveated streaming in the D3D11 converter (0003's shared
#         code moves to src/framewall_fovea*.h).
#   0006  `output_name = workspace` for wlr-screencopy capture (niri, Sway,
#         Hyprland, ...): every screen inside SUNSHINE_WORKSPACE_REGION_FILE
#         is captured on its own and drawn into one GPU buffer.
#   0007  `capture = mutter` (GNOME): one Mutter screencast (RecordArea) of
#         the rectangle in SUNSHINE_WORKSPACE_REGION_FILE.
# The Windows build is GitHub Actions' (.github/workflows/windows.yml); this
# script builds for Linux. 0004/0005 change nothing on Linux.
#
# NVENC (NVIDIA's encoder) needs CUDA: it's built in when the CUDA toolkit is
# installed (nvcc in PATH or /opt/cuda), unless --no-cuda. framewall's host
# picks NVENC automatically when KWin draws on an NVIDIA GPU and this build
# has it (see share/framewall-build in the prefix).
#
# Build dependencies (Arch/CachyOS names; see Sunshine's build docs for
# others): base-devel cmake ninja git boost nlohmann-json nodejs npm shaderc
# python-jinja python-setuptools libva libdrm libpipewire libpulse opus
# miniupnpc libcap libevdev libnotify libayatana-appindicator numactl
# wayland libx11 libxcb libxfixes libxrandr libxtst mesa vulkan-icd-loader
# qt6-base qt6-svg curl openssl icu avahi. Add `cuda` for NVENC.
#
# Copyright (C) 2026 framewall contributors. GPL-3.0-or-later.
set -euo pipefail

# Tested Sunshine commit (the patch applies to it as-is).
SUNSHINE_COMMIT=90a05dcaacaf5cc060d2fd9757096e6f031044dd
SUNSHINE_REPO=https://github.com/LizardByte/Sunshine.git

here="$(cd "$(dirname "$0")" && pwd)"
prefix="$HOME/.local/opt/sunshine-wall"
src="$HOME/.cache/framewall/sunshine-src"
cuda=auto
while [[ $# -gt 0 ]]; do
    case "$1" in
    --prefix) prefix="$2"; shift 2 ;;
    --src) src="$2"; shift 2 ;;
    --cuda) cuda=ON; shift ;;
    --no-cuda) cuda=OFF; shift ;;
    *) echo "usage: $0 [--prefix DIR] [--src DIR] [--cuda | --no-cuda]" >&2; exit 2 ;;
    esac
done

# CUDA (for NVENC): Arch puts nvcc in /opt/cuda/bin, on PATH only in new login shells.
if [[ "$cuda" != OFF ]] && ! command -v nvcc >/dev/null && [[ -x /opt/cuda/bin/nvcc ]]; then
    export PATH="$PATH:/opt/cuda/bin" CUDA_PATH="${CUDA_PATH:-/opt/cuda}"
fi
if [[ "$cuda" == auto ]]; then
    if command -v nvcc >/dev/null; then cuda=ON; else cuda=OFF; fi
    echo "CUDA toolkit $([[ $cuda == ON ]] && echo found: building with NVENC || echo "not found: building without NVENC (install cuda for NVIDIA GPUs)")"
elif [[ "$cuda" == ON ]] && ! command -v nvcc >/dev/null; then
    echo "--cuda: nvcc not found (install the CUDA toolkit)" >&2
    exit 1
fi

# Sunshine needs Boost >= 1.89 with its CMake files (Arch/CachyOS: the `boost`
# package, not just `boost-libs`). Without it, Sunshine falls back to building
# Boost 1.89 from source, which fails to configure with CMake 4.x
# (Boost.Locale: "source_group ... is not a prefix of file").
boost_cfg=$(ls -d /usr/lib/cmake/Boost-* /usr/lib64/cmake/Boost-* /usr/lib/*/cmake/Boost-* \
    /usr/local/lib/cmake/Boost-* 2>/dev/null | sed 's/.*Boost-//' | sort -V | tail -1 || true)
if [[ -z "$boost_cfg" ]] || [[ "$(printf '%s\n' 1.89.0 "$boost_cfg" | sort -V | head -1)" != 1.89.0 ]]; then
    echo "Boost >= 1.89 development files not found${boost_cfg:+ (found $boost_cfg)}." >&2
    echo "Install them first, e.g. on Arch/CachyOS: sudo pacman -S boost" >&2
    exit 1
fi

if [[ ! -d "$src/.git" ]]; then
    git clone "$SUNSHINE_REPO" "$src"
fi
cd "$src"
git fetch --quiet origin "$SUNSHINE_COMMIT" 2>/dev/null || true
git checkout --quiet --force "$SUNSHINE_COMMIT"
git submodule update --init --recursive --depth 1
git -c user.name=framewall -c user.email=framewall@localhost am --quiet --3way "$here"/0*.patch ||
    { git am --abort 2>/dev/null; echo "patches did not apply" >&2; exit 1; }

export BRANCH=framewall COMMIT="$(git rev-parse HEAD)" BUILD_VERSION="framewall-${SUNSHINE_COMMIT:0:7}"
cmake -S . -B build -G Ninja -Wno-dev \
    -D BUILD_DOCS=OFF -D BUILD_TESTS=OFF -D BUILD_WERROR=OFF -D BOOST_USE_STATIC=OFF \
    -D CMAKE_BUILD_TYPE=Release -D CMAKE_INSTALL_PREFIX="$prefix" \
    -D SUNSHINE_ASSETS_DIR=share/sunshine -D SUNSHINE_EXECUTABLE_PATH="$prefix/bin/sunshine" \
    -D SUNSHINE_ENABLE_CUDA=$cuda -D CUDA_FAIL_ON_MISSING=OFF \
    -D SUNSHINE_ENABLE_DRM=ON -D SUNSHINE_ENABLE_PORTAL=ON -D SUNSHINE_ENABLE_TRAY=ON \
    -D SUNSHINE_ENABLE_VAAPI=ON -D SUNSHINE_ENABLE_VULKAN=ON -D SUNSHINE_ENABLE_WAYLAND=ON \
    -D SUNSHINE_ENABLE_X11=ON -D SUNSHINE_PUBLISHER_NAME=framewall
# Up to one job per 2 GiB of available memory (each C++ job can take 1-2 GiB;
# all cores at once has run 16 GB machines out of memory), at least one.
mem_kib=$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)
jobs=$(( mem_kib / (2 * 1024 * 1024) ))
(( jobs > $(nproc) )) && jobs=$(nproc)
(( jobs < 1 )) && jobs=1
echo "build: $jobs parallel jobs ($(( mem_kib / 1024 / 1024 )) GiB available)"
cmake --build build -j "$jobs"

# Install into a staging dir and copy only the prefix: the full install also
# writes system files (udev rules, systemd units) that the regular Sunshine
# package already provides.
stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
DESTDIR="$stage" cmake --install build >/dev/null
# What this build can do, for framewall's host (it picks the encoder).
mkdir -p "$stage$prefix/share"
printf 'commit=%s\ncuda=%s\n' "$SUNSHINE_COMMIT" "$cuda" > "$stage$prefix/share/framewall-build"
# Swap the new prefix in whole: a running Sunshine keeps its files (the old
# prefix stays as $prefix.old until the next build) and picks up the new
# build when the framewall service restarts.
mkdir -p "$(dirname "$prefix")"
rm -rf "$prefix.new" "$prefix.old"
cp -a "$stage$prefix" "$prefix.new"
[[ -e "$prefix" ]] && mv "$prefix" "$prefix.old"
mv "$prefix.new" "$prefix"
echo "installed: $prefix/bin/sunshine (NVENC: $([[ $cuda == ON ]] && echo yes || echo no))"
"$prefix/bin/sunshine" --version 2>&1 | grep -m1 -i version || true

#!/bin/sh
# Regenerates the committed SPIR-V (the build itself doesn't need glslc).
set -eu
cd "$(dirname "$0")"
for s in wall.vert wall.frag; do
    glslc -O --target-env=vulkan1.1 "$s" -o "$s.spv"
done
spirv-val --target-env vulkan1.1 wall.vert.spv
spirv-val --target-env vulkan1.1 wall.frag.spv

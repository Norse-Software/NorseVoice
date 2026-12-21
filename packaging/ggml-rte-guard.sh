#!/bin/sh
# Adds an include guard to ggml's Vulkan shader header rte.glsl in this build's copy of the
# whisper-rs-sys source. Some ggml shaders include rte.glsl twice, and shaderc 2026.5 and newer
# refuses the repeated RoundingModeRTE execution mode, so the Vulkan shaders fail to build.
# The guard changes nothing else (the file is MIT, kept as is apart from the three lines).
#
# usage: ggml-rte-guard.sh <dir>...
#   <dir> is a CARGO_HOME (its registry/src is searched) or a `cargo vendor` directory.
#   In a vendor directory the crate's .cargo-checksum.json is updated to match.
# Safe to run more than once; a file that already has the guard is left alone.
set -eu
found=0
for root in "$@"; do
  for rte in \
    "$root"/registry/src/*/whisper-rs-sys-*/whisper.cpp/ggml/src/ggml-vulkan/vulkan-shaders/rte.glsl \
    "$root"/whisper-rs-sys*/whisper.cpp/ggml/src/ggml-vulkan/vulkan-shaders/rte.glsl; do
    [ -f "$rte" ] || continue
    found=$((found + 1))
    if ! grep -q 'GGML_VK_RTE_GLSL' "$rte"; then
      { printf '#ifndef GGML_VK_RTE_GLSL\n#define GGML_VK_RTE_GLSL\n'; cat "$rte"; printf '#endif\n'; } > "$rte.new"
      mv "$rte.new" "$rte"
    fi
    crate=${rte%/whisper.cpp/*}
    if [ -f "$crate/.cargo-checksum.json" ]; then
      sum=$(sha256sum "$rte" | cut -d' ' -f1)
      sed -i "s|\(\"whisper.cpp/ggml/src/ggml-vulkan/vulkan-shaders/rte.glsl\":\"\)[0-9a-f]*\"|\1$sum\"|" \
        "$crate/.cargo-checksum.json"
    fi
  done
done
echo "ggml-rte-guard: $found rte.glsl checked"

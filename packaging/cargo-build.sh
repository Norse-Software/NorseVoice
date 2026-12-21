#!/usr/bin/env bash
# The build itself, the same on every distribution: checks the versions of Rust and PipeWire, fetches the crates and
# compiles every program. Used by the recipes; also fine to run on its own.
# CARGO_TARGET_DIR moves the build files (default: target/ in the source tree).
# NORSE_VOICE_JOBS limits how many compilers run at once (default: one per processor).
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$root"
want="$(sed -n 's/^rust-version = "\(.*\)"/\1/p' Cargo.toml)"
have="$(rustc --version 2>/dev/null | cut -d' ' -f2 | cut -d- -f1 || true)"
if [ -z "$have" ] || [ "$(printf '%s\n%s\n' "$want" "$have" | sort -V | head -n1)" != "$want" ]; then
  echo "Norse Voice needs Rust $want or newer; this computer has ${have:-none}." >&2
  echo "Get it from your distribution or from https://rustup.rs and run this again." >&2
  exit 1
fi
if ! pkg-config --atleast-version=0.3.65 libpipewire-0.3; then
  echo "The build needs the development files of PipeWire 0.3.65 or newer; this computer has" \
    "$(pkg-config --modversion libpipewire-0.3 2>/dev/null || echo none)." >&2
  echo "The ready packages of a release also run on older versions." >&2
  exit 1
fi
jobs=()
[ -z "${NORSE_VOICE_JOBS:-}" ] || jobs=(-j "$NORSE_VOICE_JOBS")
cargo_home="${CARGO_HOME:-$HOME/.cargo}"
target="${CARGO_TARGET_DIR:-$root/target}"
# Keeps the folders of this computer out of the programs, so they can be shared.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$root=. --remap-path-prefix=$cargo_home=/cargo"
map="-ffile-prefix-map=$cargo_home=/cargo -ffile-prefix-map=$target=/target"
export CFLAGS="${CFLAGS:+$CFLAGS }$map" CXXFLAGS="${CXXFLAGS:+$CXXFLAGS }$map"
cargo fetch --locked
# shaderc 2026.5 refuses ggml's double include of rte.glsl; see the script.
sh packaging/ggml-rte-guard.sh "$cargo_home"
build() { cargo build --release --locked "${jobs[@]}" "$@"; }

features=(--features nv-worker/vulkan)
# whisper.cpp needs glslc and Vulkan headers that know this type (Debian 12's do not).
if ! command -v glslc >/dev/null || ! "${CXX:-c++}" -fsyntax-only -x c++ - 2>/dev/null \
    <<<$'#include <vulkan/vulkan.h>\nVkLayerSettingsCreateInfoEXT settings;'; then
  echo "glslc or the Vulkan headers are missing or too old: speech recognition will run on the" \
    "processor, not the graphics card." >&2
  features=()
fi
build --workspace "${features[@]}"

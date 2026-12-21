#!/usr/bin/env bash
# Builds Norse Voice from source on Debian, Ubuntu and their relatives, and makes .deb packages.
# Run it as yourself, from any folder; it never uses sudo. See README.md next to it.
#   packaging/debian/build.sh [output folder]      (default: dist/ in the source tree)
# CARGO_TARGET_DIR moves the build files (default: target/ in the source tree, a few GB).
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
out="${1:-$root/dist}"
packages=(build-essential cmake pkg-config clang libclang-dev git libasound2-dev libpipewire-0.3-dev
          libspa-0.2-dev libvulkan-dev glslc)

missing=()
for p in "${packages[@]}"; do
  [[ "$(dpkg-query -W -f '${Status}' "$p" 2>/dev/null)" == *'ok installed'* ]] || missing+=("$p")
done
if [ "${#missing[@]}" -gt 0 ]; then
  echo "Some packages the build needs are not installed. Install them, then run this again:" >&2
  echo "  sudo apt install ${missing[*]}" >&2
  exit 1
fi
bash "$root/packaging/cargo-build.sh"
bash "$here/make-deb.sh" "${CARGO_TARGET_DIR:-$root/target}/release" "$out"
v="$("$root/packaging/version.sh")"
echo
echo "Done. Install with:"
echo "  sudo apt install $out/norse-voice-$v-x86_64.deb $out/norse-voice-enhance-$v-x86_64.deb"

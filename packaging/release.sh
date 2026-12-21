#!/usr/bin/env bash
# Makes the files of a Norse Voice release, ready for the owner to sign and publish.
#
#   packaging/release.sh                    build everything, then check it
#   packaging/release.sh --check <folder>   check a finished folder; builds nothing
#
# The files go to <dist>/v<version>/ (NORSE_VOICE_DIST, default dist/ in the source tree). The check
# fails on a missing or extra file, a wrong checksum or version, a program that needs a newer glibc
# than the packages promise, and on anything that names this computer or the person who uses it.
# This script never signs and never uploads. NORSE_VOICE_CACHE: see podman/build.sh.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/.." && pwd)"
image="norse-voice-build:ubuntu20.04"
version="$("$here/version.sh")"

check() { # check <folder>
  local dir words
  dir="$(cd "$1" && pwd)"
  # What must not be in a release: this computer's name and this person's login, name and address.
  words="$(printf '%s\n' "$(id -un)" "$(basename "$HOME")" "$(uname -n)" \
    "$(git config --global user.name 2>/dev/null || true)" \
    "$(git config --global user.email 2>/dev/null || true)")"
  podman image exists "$image" || { echo "release.sh: the image $image is missing; packaging/podman/build.sh makes it" >&2; exit 1; }
  # No network, nothing writable: the words above never leave this computer.
  podman run --rm --network=none --security-opt label=disable -e PRIVATE_WORDS="$words" \
    -v "$root:/src:ro" -v "$dir:/release:ro" "$image" \
    bash /src/packaging/podman/check-release.sh /release "$version"
}

case "${1:-}" in
  --check) check "${2:?usage: release.sh --check <folder>}"; exit 0 ;;
  "") ;;
  *) sed -n '2,11p' "${BASH_SOURCE[0]}" >&2; exit 2 ;;
esac

if [ -n "$(git -C "$root" status --porcelain 2>/dev/null)" ]; then
  echo "release.sh: note: the source tree has changes that are not committed" >&2
fi
dist="${NORSE_VOICE_DIST:-$root/dist}"
mkdir -p "$dist"
out="$(cd "$dist" && pwd)/v$version"
if [ -e "$out/SHA256SUMS.sig" ]; then
  echo "release.sh: $out is already signed. Move it away before you build $version again." >&2
  exit 1
fi
if [ -d "$out" ] && [ -n "$(ls -A "$out")" ]; then
  echo "release.sh: $out has files from an earlier build; they are replaced" >&2
fi
NORSE_VOICE_DIST="$out" bash "$here/podman/build.sh"
check "$out"
cat <<DONE

The release files are in $out
Nothing is signed and nothing is uploaded. What is left is for the owner:
  1. sign SHA256SUMS with the release key, which gives SHA256SUMS.sig (the app's updater needs it)
  2. publish the files as v$version on https://github.com/Norse-Software/NorseVoice/releases
DONE

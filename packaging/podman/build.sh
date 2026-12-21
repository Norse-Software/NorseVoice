#!/usr/bin/env bash
# Builds every Norse Voice release file (.deb, .rpm, Arch .pkg.tar.zst, Slackware .txz, .tar.xz and
# SHA256SUMS) in Podman: the programs once, on Ubuntu 20.04 (glibc 2.31), then the packages around
# them. Usually started by packaging/release.sh, which also checks the result.
#
# Takes the shared build lock itself: do not wrap it in another flock on the same file (deadlock).
#
# Environment:
#   NORSE_VOICE_CACHE  cargo registry + target cache (default: $XDG_CACHE_HOME/norse-voice-build)
#   NORSE_VOICE_DIST   output directory (default: dist, relative to the repo root)
#   NORSE_VOICE_SKIP_BUILD=1  skip `cargo build` and package the programs in the cache as they are
#                      (used to test the packaging alone)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
image="norse-voice-build:ubuntu20.04"
arch_image="docker.io/library/archlinux:base-devel"
cache="${NORSE_VOICE_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/norse-voice-build}"
# One target folder per base image: cargo does not notice that the C compiler changed.
target="$cache/target-ubuntu20.04"
lock="${XDG_CACHE_HOME:-$HOME/.cache}/coding-build.lock"
dist="${NORSE_VOICE_DIST:-dist}"
case "$dist" in /*) ;; *) dist="$root/$dist" ;; esac

version="$("$root/packaging/version.sh")"
"$root/packaging/version.sh" --check
epoch="$(git -C "$root" log -1 --format=%ct 2>/dev/null || date +%s)"

mkdir -p "$cache/cargo" "$target" "$dist" "$(dirname "$lock")"

if ! podman image exists "$image"; then
  echo "build.sh: building image $image"
  flock -o "$lock" nice -n 19 podman build -t "$image" -f "$here/Containerfile" "$here"
fi

# A fixed host name: rpm and pacman write the name of the machine into packages.
run=(nice -n 19 podman run --rm --userns=keep-id --hostname norse-voice-build
  --security-opt label=disable -e HOME=/tmp -e SOURCE_DATE_EPOCH="$epoch"
  -v "$root:/src:ro" -v "$dist:/out")

# The lock guards the heavy cargo build; the packaging-only path (no cargo) does not need it.
locker=(flock -o "$lock")
[ "${NORSE_VOICE_SKIP_BUILD:-0}" = 1 ] && locker=()
"${locker[@]}" "${run[@]}" \
  -e NORSE_VERSION="$version" -e NORSE_VOICE_SKIP_BUILD="${NORSE_VOICE_SKIP_BUILD:-0}" \
  -v "$cache/cargo:/cache/cargo" -v "$target:/cache/target" \
  "$image" bash /src/packaging/podman/in-container.sh

# The Arch packages hold the same programs; makepkg only exists on Arch.
"${run[@]}" --network=none -v "$target/release:/programs:ro" \
  -e NORSE_VERSION="$version" -e NORSE_VOICE_BIN_DIR=/programs \
  "$arch_image" bash /src/packaging/podman/arch-package.sh

(cd "$dist" && LC_ALL=C sha256sum -- norse-voice*-"$version"-x86_64.{deb,rpm,pkg.tar.zst,tar.xz} \
   norse-voice*-"${version/-/_}"-x86_64-1_nv.txz > SHA256SUMS)
echo "build.sh: packages in $dist"

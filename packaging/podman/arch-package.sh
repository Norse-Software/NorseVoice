#!/usr/bin/env bash
# Runs INSIDE an Arch container (started by build.sh): makes the Arch packages from the programs
# that were already built, with the same PKGBUILD a person builds from source with.
# Environment: NORSE_VERSION, NORSE_VOICE_BIN_DIR (see the PKGBUILD), SOURCE_DATE_EPOCH.
set -euo pipefail
: "${NORSE_VERSION:?}" "${NORSE_VOICE_BIN_DIR:?}" "${SOURCE_DATE_EPOCH:?}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export BUILDDIR="$work/build" PKGDEST="$work/out" SRCDEST="$work" SRCPKGDEST="$work" LOGDEST="$work"
export PACKAGER="Norse Software <noreply@norse-software.invalid>"
mkdir -p "$BUILDDIR" "$PKGDEST"
cd /src/packaging/arch
# --nodeps: nothing is compiled, so the build dependencies are not needed.
makepkg --nodeps --nocheck --noconfirm
pkgver="$(bash /src/packaging/version.sh arch)"
# An alpha sorts after the last test version and before the finished one, or pacman calls it a
# downgrade.
finished="${NORSE_VERSION%%-*}"
[ "$(vercmp "$pkgver-1" 0.0.1-22)" = 1 ] || { echo "arch-package.sh: $pkgver is not newer than 0.0.1" >&2; exit 1; }
[ "$pkgver" = "$finished" ] || [ "$(vercmp "$pkgver-1" "$finished-1")" = -1 ] \
  || { echo "arch-package.sh: $pkgver is not older than $finished" >&2; exit 1; }
for name in norse-voice norse-voice-enhance; do
  install -m 0644 "$PKGDEST/$name-$pkgver-1-x86_64.pkg.tar.zst" "/out/$name-$NORSE_VERSION-x86_64.pkg.tar.zst"
done

#!/usr/bin/env bash
# Makes norse-voice and norse-voice-enhance .deb packages from built programs. The same script
# makes the release files (packaging/podman) and the packages of a person who builds at home
# (build.sh next to it).
# usage: make-deb.sh <folder with the programs> <output folder>
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
pkg="$(cd "$here/.." && pwd)"
bindir="${1:?usage: make-deb.sh <folder with the programs> <output folder>}"
out="${2:?usage: make-deb.sh <folder with the programs> <output folder>}"
mkdir -p "$out"
version="$("$pkg/version.sh" deb)"
file_version="$("$pkg/version.sh")"
maintainer="Norse Software <noreply@norse-software.invalid>"
homepage="https://github.com/Norse-Software/NorseVoice"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

finish() { # finish <tree> <package>: sizes, checksums, and the .deb itself
  local tree=$1 name=$2
  mv "$tree/usr/share/doc/$name/LICENSE" "$tree/usr/share/doc/$name/copyright"
  sed -i "s/^Installed-Size:.*/Installed-Size: $(du -sk --apparent-size --exclude=DEBIAN "$tree" | cut -f1)/" \
    "$tree/DEBIAN/control"
  (cd "$tree" && find . -path ./DEBIAN -prune -o -type f -print | LC_ALL=C sort | sed 's|^\./||' \
     | xargs -d '\n' md5sum > DEBIAN/md5sums)
  find "$tree" -type d -exec chmod 0755 {} +
  chmod 0644 "$tree/DEBIAN/control" "$tree/DEBIAN/md5sums"
  dpkg-deb --root-owner-group -Zxz -z9 --build "$tree" "$out/$name-$file_version-x86_64.deb"
}

# --- norse-voice ------------------------------------------------------------------------------
# The GUI opens its display libraries while it runs (dlopen), so no tool can find them: they are
# listed by hand. "a | b" covers the names before and after Debian's 64-bit time change.
main="$work/main"
bash "$pkg/stage.sh" "$main" --only main --bin-dir "$bindir" --license-dir /usr/share/doc/norse-voice
mapfile -t programs < <(find "$main/usr/bin" "$main/usr/libexec" -type f)
mkdir -p "$main/DEBIAN"
cat > "$main/DEBIAN/control" <<CTRL
Package: norse-voice
Version: $version
Section: sound
Priority: optional
Architecture: amd64
Maintainer: $maintainer
Installed-Size: 0
Depends: libc6 (>= $("$pkg/glibc-floor.sh" "${programs[@]}")), libgcc-s1, libasound2t64 | libasound2, libpipewire-0.3-0t64 | libpipewire-0.3-0, libgl1, libegl1, libwayland-client0, libwayland-egl1, libxkbcommon0, libxkbcommon-x11-0, libx11-6, libx11-xcb1, libxcursor1, libxi6
Recommends: norse-voice-enhance (= $version), pipewire, pkexec | policykit-1, xdg-utils
Homepage: $homepage
Description: Control panel for USB microphones
 Norse Voice is a control panel for USB microphones on Linux. It consists of
 a background service (norse-voiced), a GUI with tray icon (norse-voice) and
 a command line client (norse-voice-ctl).
CTRL
cat > "$main/DEBIAN/postinst" <<'POST'
#!/bin/sh
set -e
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload >/dev/null 2>&1 || true
  udevadm trigger --subsystem-match=usb >/dev/null 2>&1 || true
fi
exit 0
POST
cp "$main/DEBIAN/postinst" "$main/DEBIAN/postrm"
chmod 0755 "$main/DEBIAN/postinst" "$main/DEBIAN/postrm"
# Version 0.0.1 did not tell dpkg that the autostart file is a setting, so dpkg would now ask about it
# in the middle of the upgrade, and an upgrade nobody answers would stop.
cat > "$main/DEBIAN/preinst" <<'PRE'
#!/bin/sh
set -e
if [ "$1" = upgrade ] && dpkg --compare-versions "$2" lt '26.12.1~'; then
  rm -f /etc/xdg/autostart/norse-voice-tray.desktop
fi
exit 0
PRE
chmod 0755 "$main/DEBIAN/preinst"
printf '/etc/xdg/autostart/norse-voice-tray.desktop\n' > "$main/DEBIAN/conffiles"
chmod 0644 "$main/DEBIAN/conffiles"
finish "$main" norse-voice

# --- norse-voice-enhance ----------------------------------------------------------------------
enhance="$work/enhance"
bash "$pkg/stage.sh" "$enhance" --only enhance --bin-dir "$bindir" \
  --worker-dir /usr/libexec/norse-voice --license-dir /usr/share/doc/norse-voice-enhance
mkdir -p "$enhance/DEBIAN"
cat > "$enhance/DEBIAN/control" <<CTRL
Package: norse-voice-enhance
Version: $version
Section: sound
Priority: optional
Architecture: amd64
Maintainer: $maintainer
Installed-Size: 0
Depends: libc6 (>= $("$pkg/glibc-floor.sh" "$enhance/usr/libexec/norse-voice/norse-voice-enhance")), libgcc-s1, libstdc++6, libvulkan1
Recommends: mesa-vulkan-drivers | vulkan-icd
Enhances: norse-voice
Homepage: $homepage
Description: Offline voice enhancement and transcription worker for Norse Voice
 Optional processing worker (norse-voice-enhance) for Norse Voice. It runs
 offline noise reduction (DeepFilterNet3 on CPU) and speech transcription
 (whisper.cpp on CPU or GPU via Vulkan) in a sandboxed child process.
CTRL
finish "$enhance" norse-voice-enhance

#!/usr/bin/env bash
# Runs INSIDE a clean container (started by test-install.sh). Environment: VERSION, HOW (apt, dnf,
# zypper, pacman or slackware). /release has the files of the release, /old maybe an older version.
# Every step prints "RESULT <step> pass|FAIL|skipped (why)" and the script goes on.
set -uo pipefail
export LC_ALL=C DEBIAN_FRONTEND=noninteractive
name=norse-voice
work="$(mktemp -d)"
sv="${VERSION/-/_}"

result() { echo "RESULT $1 $2"; }
step() { # step <name> <function>
  echo; echo "=== $1"
  if "$2"; then result "$1" pass; else result "$1" FAIL; fi
}

# --- the distribution's own tools -------------------------------------------------------------
case "$HOW" in
  apt)
    apt-get update -q >/dev/null
    new=("/release/$name-$VERSION-x86_64.deb" "/release/$name-enhance-$VERSION-x86_64.deb")
    old=(/old/norse-voice_0.0.1_*.deb)
    add() { apt-get install -y -q --no-install-recommends "$@"; }
    del() { apt-get purge -y -q norse-voice norse-voice-enhance; }
    installed() { dpkg-query -W -f '${Version}\n' norse-voice; }
    tools=(pipewire xvfb libgl1-mesa-dri) ;;
  dnf)
    new=("/release/$name-$VERSION-x86_64.rpm" "/release/$name-enhance-$VERSION-x86_64.rpm")
    old=(/old/norse-voice-0.0.1-*.rpm)
    add() { dnf install -y -q --setopt=install_weak_deps=False "$@"; }
    del() { dnf remove -y -q norse-voice norse-voice-enhance; }
    installed() { rpm -q --qf '%{VERSION}\n' norse-voice; }
    tools=(pipewire xorg-x11-server-Xvfb mesa-dri-drivers) ;;
  zypper)
    new=("/release/$name-$VERSION-x86_64.rpm" "/release/$name-enhance-$VERSION-x86_64.rpm")
    old=(/old/norse-voice-0.0.1-*.rpm)
    add() { zypper --non-interactive --quiet install --no-recommends --allow-unsigned-rpm "$@"; }
    del() { zypper --non-interactive --quiet remove norse-voice norse-voice-enhance; }
    installed() { rpm -q --qf '%{VERSION}\n' norse-voice; }
    tools=(pipewire pipewire-spa-plugins-0_2 xorg-x11-server-Xvfb Mesa-dri) ;;
  pacman)
    pacman -Sy --noconfirm >/dev/null
    new=("/release/$name-$VERSION-x86_64.pkg.tar.zst" "/release/$name-enhance-$VERSION-x86_64.pkg.tar.zst")
    old=(/old/norse-voice-0.0.1-*.pkg.tar.zst /old/norse-voice-enhance-0.0.1-*.pkg.tar.zst)
    add() { if [ -f "$1" ]; then pacman -U --noconfirm "$@"; else pacman -S --noconfirm --needed "$@"; fi; }
    del() { pacman -R --noconfirm norse-voice norse-voice-enhance; }
    installed() { pacman -Q norse-voice | cut -d' ' -f2 | cut -d- -f1; }
    tools=(pipewire xorg-server-xvfb mesa) ;;
  slackware)
    new=("/release/$name-$sv-x86_64-1_nv.txz" "/release/$name-enhance-$sv-x86_64-1_nv.txz")
    old=(/old/norse-voice-0.0.1-x86_64-1_nv.txz)
    add() {
      if [ -f "$1" ]; then upgradepkg --install-new "$@"; else slackpkg -batch=on -default_answer=y install "$@"; fi
    }
    del() { removepkg norse-voice norse-voice-enhance; }
    installed() { basename /var/lib/pkgtools/packages/norse-voice-[0-9]* | cut -d- -f3; }
    # The image is a small part of Slackware, and Slackware packages name no dependencies: this is
    # the part of a full install that Norse Voice uses.
    slackpkg -batch=on -default_answer=y update >/dev/null 2>&1
    add pipewire alsa-lib libglvnd mesa libdrm libX11 libXau libXcursor libXdmcp libXext libXfixes \
      libXi libXrender libxcb libxkbcommon libxshmfence libXxf86vm wayland vulkan-sdk llvm elfutils \
      dbus eudev libpciaccess libcap >/dev/null 2>&1
    tools=(xorg-server-xvfb libXfont2 libfontenc freetype font-util xkbcomp xkeyboard-config libxkbfile
           pixman harfbuzz brotli libpng glib2 graphite2 bzip2 libunwind lm_sensors libedit libffi zstd nettle gmp) ;;
esac
want_version="$(case "$HOW" in apt|dnf|zypper) echo "${VERSION/-/\~}" ;; pacman) echo "${VERSION/-/}" ;; slackware) echo "$sv" ;; esac)"
programs() { ls /usr/bin/norse-voice* /usr/libexec/norse-voice/* /usr/lib/norse-voice/* 2>/dev/null; }
helper() { programs | grep "/$1\$"; }

echo "INFO glibc $(ldd --version | sed -n '1s/.* //p')"

# --- the steps --------------------------------------------------------------------------------
install_new() {
  add "${new[@]}" || return 1
  [ "$(installed)" = "$want_version" ] || { echo "installed: $(installed), expected $want_version"; return 1; }
  [ "$(programs | wc -l)" -ge 8 ] || { programs; return 1; }
}

libraries() {
  local ok=0 p so known
  for p in $(programs); do
    if ldd "$p" | grep "not found"; then echo "missing for $p"; ok=1; fi
  done
  # Opened by the window while it runs, so ldd does not show them.
  known="$(ldconfig -p)"
  for so in libEGL.so.1 libGL.so.1 libwayland-client.so.0 libwayland-egl.so.1 libxkbcommon.so.0 \
            libxkbcommon-x11.so.0 libX11.so.6 libX11-xcb.so.1 libXcursor.so.1 libXi.so.6; do
    grep -q "$so .*x86-64" <<<"$known" || { echo "not installed: $so"; ok=1; }
  done
  return $ok
}

service() {
  local out="" pid i
  norse-voiced --sim podmic-usb & pid=$!
  for i in $(seq 50); do
    out="$(norse-voice-ctl devices 2>&1)" && grep -qi podmic <<<"$out" && break
    sleep 0.2
  done
  echo "$out"
  norse-voice-ctl --version && norse-voice-mcp --version && norse-voice-re --help >/dev/null
  i=$?
  kill "$pid"; wait "$pid" 2>/dev/null
  [ $i = 0 ] && grep -qi podmic <<<"$out"
}

# A PipeWire of its own with one made-up microphone in it: no sound card, no session manager.
engine() {
  local pid out i
  cat > "$work/test.conf" <<'CONF'
context.properties = { core.daemon = true core.name = pipewire-0 support.dbus = false default.clock.rate = 48000 }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert support.* = support/libspa-support }
context.modules = [
  { name = libpipewire-module-protocol-native } { name = libpipewire-module-metadata }
  { name = libpipewire-module-spa-node-factory } { name = libpipewire-module-client-node }
  { name = libpipewire-module-access args = { } } { name = libpipewire-module-adapter }
  { name = libpipewire-module-link-factory }
]
context.objects = [
  { factory = adapter args = { factory.name = support.null-audio-sink node.name = nv-test-mic
      node.description = "Test microphone" media.class = "Audio/Source/Virtual" audio.position = "MONO" } }
]
CONF
  pipewire -c "$work/test.conf" & pid=$!
  for i in $(seq 50); do [ -S "$XDG_RUNTIME_DIR/pipewire-0" ] && break; sleep 0.1; done
  out="$("$(helper norse-voice-engine)" --probe)"; i=$?
  echo "$out"
  echo "INFO pipewire $(sed -n 's/.*"version":"\([^"]*\)".*/\1/p' <<<"$out")"
  if [ $i = 0 ]; then
    # Opens a stream on it, too: that needs more of PipeWire than a list does.
    out="$( (echo '{"op":"open","device":"t","target":{"kind":"node","name":"nv-test-mic"}}'; sleep 2) \
      | "$(helper norse-voice-engine)" 2>&1 | head -c 4000)"
    echo "$out"
  fi
  kill "$pid"; wait "$pid" 2>/dev/null
  [ $i = 0 ] && grep -q nv-test-mic <<<"$out" && ! grep -qi '"error":"' <<<"$out"
}

# What the app needs to update itself: the root helper, and the policy that names it.
updater() {
  local policy=/usr/share/polkit-1/actions/no.norsesoftware.norse-voice.policy path f
  path="$(sed -n 's/.*exec\.path">\([^<]*\)<.*/\1/p' "$policy")"
  echo "the policy names $path"
  [ -n "$path" ] && [ "$path" = "$(helper norse-voice-update-helper)" ] || return 1
  for f in "$path:755" "$policy:644" "${path%/*}:755"; do
    [ "$(stat -c '%U:%G %a' "${f%:*}")" = "root:root ${f##*:}" ] || { stat -c '%n %U:%G %a' "${f%:*}"; return 1; }
  done
  # Given nothing, it has to refuse and leave the installed version alone.
  ! "$path" </dev/null && [ "$(installed)" = "$want_version" ]
}

worker() { "$(helper norse-voice-enhance)" --version 2>&1 | grep -F "$VERSION"; }   # it keeps stdout for the service

# The window on a virtual screen, with simulated devices. It has to stay up and draw.
window() {
  local x app i
  Xvfb :7 -screen 0 1280x900x24 >/dev/null 2>&1 & x=$!
  sleep 2
  DISPLAY=:7 LIBGL_ALWAYS_SOFTWARE=1 timeout 60 norse-voice --demo & app=$!
  sleep 8
  kill -0 "$app"; i=$?
  kill "$app"; wait "$app" 2>/dev/null
  kill "$x"; wait "$x" 2>/dev/null
  return $i
}

remove() {
  del || return 1
  [ -z "$(programs)" ] && [ ! -e /usr/share/applications/norse-voice.desktop ] \
    && [ ! -e /usr/libexec/norse-voice ] && [ ! -e /usr/lib/norse-voice ]
}

# The same commands as the app's updater runs (Format::command in crates/nv-update/src/package.rs).
upgrade() {
  case "$HOW" in
    apt) apt-get --yes --no-remove --no-install-recommends --option=Dpkg::Options::=--force-confdef \
           --option=Dpkg::Options::=--force-confold install "${new[@]}" ;;
    dnf) dnf --assumeyes --setopt=install_weak_deps=False install "${new[@]}" ;;
    zypper) zypper --non-interactive install --no-recommends --allow-unsigned-rpm "${new[@]}" ;;
    pacman) pacman --upgrade --noconfirm "${new[@]}" ;;
    slackware) upgradepkg "${new[0]}" ;;   # the old one has no norse-voice-enhance to upgrade
  esac </dev/null || return 1
  [ "$(installed)" = "$want_version" ] && norse-voice --version | grep -F "$VERSION" && del >/dev/null
}

export XDG_RUNTIME_DIR="$work/run" HOME="$work/home"
export XDG_CONFIG_HOME="$HOME/.config"
mkdir -p "$XDG_RUNTIME_DIR" "$HOME"; chmod 700 "$XDG_RUNTIME_DIR"
step install install_new
step libraries libraries
step service service
step worker worker
step updater updater
echo; echo "=== tools for the test itself"
HOME=/root add "${tools[@]}" >/dev/null 2>&1 || echo "some test tools did not install"
step engine engine
step window window
step remove remove
echo; echo "=== upgrade"
if [ ! -f "${old[0]}" ]; then
  result upgrade "skipped (no older package)"
elif [ "$(printf '2.35\n%s\n' "$(ldd --version | sed -n '1s/.* //p')" | sort -V | head -n1)" != 2.35 ] \
    && [ "$HOW" != slackware ]; then
  result upgrade "skipped (0.0.1 needs glibc 2.35)"
elif ! add "${old[@]}"; then
  result upgrade "FAIL (0.0.1 did not install)"
else
  echo "before: $(installed)"
  step upgrade upgrade
fi
rm -rf "$work"

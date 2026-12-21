#!/usr/bin/env bash
# Runs INSIDE the build container (started by build.sh). Source is at /src (read-only),
# cargo cache at /cache, output at /out. Environment: NORSE_VERSION, SOURCE_DATE_EPOCH.
set -euo pipefail

: "${NORSE_VERSION:?}" "${SOURCE_DATE_EPOCH:?}"
export SOURCE_DATE_EPOCH
arch=x86_64
rpm_version="$(bash /src/packaging/version.sh rpm)"
slack_version="$(bash /src/packaging/version.sh slackware)"
name=norse-voice
enh_name=norse-voice-enhance
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
pack() { # pack <folder> <what in it> <archive.xz>: the same bytes for the same files
  tar -C "$1" --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner -cf - "$2" \
    | xz -9 -T1 > "$3"
}

bindir=/cache/target/release
if [ "${NORSE_VOICE_SKIP_BUILD:-0}" != 1 ]; then
  export CARGO_TARGET_DIR=/cache/target NORSE_VOICE_JOBS=4
  bash /src/packaging/cargo-build.sh
fi

floor="$(bash /src/packaging/glibc-floor.sh "$bindir"/norse-voice{,d,-ctl,-mcp,-re,-engine,-enhance})"
echo "in-container.sh: the programs need glibc $floor"

# --- .deb -----------------------------------------------------------------------------------
bash /src/packaging/debian/make-deb.sh "$bindir" /out

# --- .rpm (main + enhance subpackage) -------------------------------------------------------
stage="$work/rpmstage"
bash /src/packaging/stage.sh "$stage" --only main --bin-dir "$bindir" --license-dir /usr/share/licenses/$name
bash /src/packaging/stage.sh "$stage" --only enhance --bin-dir "$bindir" \
  --worker-dir /usr/libexec/norse-voice --license-dir /usr/share/licenses/$enh_name
find "$stage" -type d -exec chmod 0755 {} +
top="$work/rpmtop"
mkdir -p "$top"/{BUILD,RPMS,SRPMS,SOURCES,SPECS}
cat > "$top/SPECS/$name.spec" <<SPEC
Name:           $name
Version:        $rpm_version
Release:        1
Summary:        Control panel for USB microphones
License:        GPL-3.0-or-later
URL:            https://github.com/Norse-Software/NorseVoice
BuildArch:      $arch
Vendor:         Norse Software
# The GUI opens these while it runs (dlopen), so rpm cannot find them by itself. The names of the
# libraries work on Fedora and openSUSE alike; the packages are called something else on each.
Requires:       libEGL.so.1()(64bit)
Requires:       libGL.so.1()(64bit)
Requires:       libwayland-client.so.0()(64bit)
Requires:       libwayland-egl.so.1()(64bit)
Requires:       libxkbcommon.so.0()(64bit)
Requires:       libxkbcommon-x11.so.0()(64bit)
Requires:       libX11.so.6()(64bit)
Requires:       libX11-xcb.so.1()(64bit)
Requires:       libXcursor.so.1()(64bit)
Requires:       libXi.so.6()(64bit)
Recommends:     $enh_name = %{version}-%{release}
Recommends:     xdg-utils
# The updater asks for the password with pkexec: in polkit on Fedora, on its own on openSUSE.
Recommends:     polkit
Recommends:     pkexec

%global debug_package %{nil}
%global __os_install_post %{nil}
%global _build_id_links none
%define _binary_payload w9.xzdio
%define source_date_epoch_from_changelog 0
%define use_source_date_epoch_as_buildtime 1
%define _buildhost norse-voice-build
%define clamp_mtime_to_source_date_epoch 1

%description
Norse Voice is a control panel for USB microphones on Linux. It consists of a
background service (norse-voiced), a GUI with tray icon (norse-voice) and a
command line client (norse-voice-ctl).

%package enhance
Summary:        Offline voice enhancement and speech transcription worker for Norse Voice
Enhances:       $name = %{version}-%{release}

%description enhance
Optional processing worker (norse-voice-enhance) for Norse Voice. It runs
offline noise reduction (DeepFilterNet3 on CPU) and speech transcription
(whisper.cpp on CPU or GPU via Vulkan) in a sandboxed child process.

%install
mkdir -p %{buildroot}
cp -a $stage/. %{buildroot}/

%post
udevadm control --reload >/dev/null 2>&1 || :
udevadm trigger --subsystem-match=usb >/dev/null 2>&1 || :

%postun
udevadm control --reload >/dev/null 2>&1 || :

%files
%defattr(-,root,root,-)
%license /usr/share/licenses/$name/LICENSE
/usr/bin/norse-voice
/usr/bin/norse-voiced
/usr/bin/norse-voice-ctl
/usr/bin/norse-voice-mcp
/usr/bin/norse-voice-re
%dir /usr/libexec/norse-voice
/usr/libexec/norse-voice/norse-voice-engine
/usr/libexec/norse-voice/norse-voice-update-helper
/usr/share/polkit-1/actions/no.norsesoftware.norse-voice.policy
/usr/lib/udev/rules.d/70-norse-voice.rules
/usr/lib/systemd/user/norse-voiced.service
/usr/lib/systemd/user/norse-voice-tray.service
/usr/share/applications/norse-voice.desktop
/usr/share/metainfo/norse-voice.metainfo.xml
/usr/share/icons/hicolor/*/*/*
%config(noreplace) /etc/xdg/autostart/norse-voice-tray.desktop

%files enhance
%defattr(-,root,root,-)
%license /usr/share/licenses/$enh_name/LICENSE
%dir /usr/libexec/norse-voice
/usr/libexec/norse-voice/norse-voice-enhance

%changelog
* $(date -u -d "@$SOURCE_DATE_EPOCH" +'%a %b %d %Y') Norse Software <noreply@norse-software.invalid> - $rpm_version-1
- Release build
SPEC
rpmbuild -bb --define "_topdir $top" --target "$arch-linux" "$top/SPECS/$name.spec"
for p in "$name" "$enh_name"; do
  cp "$top/RPMS/$arch/$p-$rpm_version-1.$arch.rpm" "/out/$p-$NORSE_VERSION-$arch.rpm"
done

# --- generic tarball --------------------------------------------------------------------------
tdir="$work/tar/$name-$NORSE_VERSION-$arch"
bash /src/packaging/stage.sh "$tdir" --only all --bin-dir "$bindir" --worker-dir /usr/libexec/norse-voice
install -m 0755 /src/packaging/tarball/install.sh "$tdir/install.sh"
pack "$work/tar" "$name-$NORSE_VERSION-$arch" "/out/$name-$NORSE_VERSION-$arch.tar.xz"

# --- Slackware .txz (Slackware 15.0 and current) ------------------------------------------------
sdir="$work/slack"
bash /src/packaging/stage.sh "$sdir" --only main --bin-dir "$bindir" --license-dir "/usr/doc/$name-$slack_version"
mkdir -p "$sdir/lib/udev/rules.d"
mv "$sdir/usr/lib/udev/rules.d/70-norse-voice.rules" "$sdir/lib/udev/rules.d/"
rm -rf "$sdir/usr/lib/udev" "$sdir/usr/lib/systemd"
rmdir "$sdir/usr/lib" 2>/dev/null || true
mkdir -p "$sdir/install"
cp /src/packaging/slackware/slack-desc "$sdir/install/slack-desc"
cp /src/packaging/slackware/doinst.sh "$sdir/install/doinst.sh"
chmod 0755 "$sdir/install/doinst.sh"
find "$sdir" -type d -exec chmod 0755 {} +
pack "$sdir" . "/out/$name-$slack_version-$arch-1_nv.txz"

sdir_enh="$work/slack-enhance"
bash /src/packaging/stage.sh "$sdir_enh" --only enhance --bin-dir "$bindir" \
  --worker-dir /usr/libexec/norse-voice --license-dir "/usr/doc/$enh_name-$slack_version"
mkdir -p "$sdir_enh/install"
cp /src/packaging/slackware/slack-desc.enhance "$sdir_enh/install/slack-desc"
find "$sdir_enh" -type d -exec chmod 0755 {} +
pack "$sdir_enh" . "/out/$enh_name-$slack_version-$arch-1_nv.txz"

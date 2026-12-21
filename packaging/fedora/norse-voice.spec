# Builds Norse Voice from source on Fedora, RHEL's relatives and openSUSE. build.sh next to this
# file runs every step (packaging/opensuse/build.sh on openSUSE). By hand:
#   packaging/source-tarball.sh ~/rpmbuild/SOURCES
#   rpmbuild -ba packaging/fedora/norse-voice.spec
# The archive has the top folder NorseVoice-%%{upstream}/, like the one GitHub makes for a release.
# With `source-tarball.sh <folder> --vendor` the crates are in it and the build needs no network.
# "~" sorts before the finished version. packaging/version.sh --check compares this with Cargo.toml.
%global upstream 26.12.1-alpha
Name:           norse-voice
Version:        %(echo %{upstream} | sed 's/-/~/')
Release:        1%{?dist}
Summary:        Control panel for USB microphones
License:        GPL-3.0-or-later
URL:            https://github.com/Norse-Software/NorseVoice
Source0:        %{url}/archive/v%{upstream}/NorseVoice-%{upstream}.tar.gz

ExclusiveArch:  x86_64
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
Recommends:     norse-voice-enhance = %{version}-%{release}
Recommends:     xdg-utils
# The updater asks for the password with pkexec: in polkit on Fedora, on its own on openSUSE.
Recommends:     polkit
Recommends:     pkexec
BuildRequires:  cargo >= 1.95
BuildRequires:  rust >= 1.95
BuildRequires:  gcc
BuildRequires:  gcc-c++
BuildRequires:  cmake
BuildRequires:  clang-devel
BuildRequires:  pkgconfig
BuildRequires:  pkgconfig(libpipewire-0.3)
BuildRequires:  pkgconfig(libspa-0.2)
# alsa-lib: gain on the RØDE microphones is set through the sound card's controls (nv-drivers);
# the runtime requirement on libasound.so.2 is found automatically.
BuildRequires:  pkgconfig(alsa)
BuildRequires:  pkgconfig(vulkan)
BuildRequires:  /usr/bin/glslc
BuildRequires:  desktop-file-utils

# The programs are Rust with their symbols kept for crash reports: no separate debug package.
%global debug_package %{nil}

%description
Norse Voice is a control panel for USB microphones on Linux. It consists of a
background service (norse-voiced), a GUI with tray icon (norse-voice) and a
command line client (norse-voice-ctl).

%package enhance
Summary:        Offline voice enhancement and speech transcription worker for Norse Voice
Enhances:       norse-voice = %{version}-%{release}

%description enhance
Optional processing worker (norse-voice-enhance) for Norse Voice. It runs
offline noise reduction (DeepFilterNet3 on CPU) and speech transcription
(whisper.cpp on CPU or GPU via Vulkan) in a sandboxed child process.

%prep
%autosetup -n NorseVoice-%{upstream}
if [ -f vendor-config.toml ] && [ -d vendor-crates ]; then
  mkdir -p .cargo
  printf '\n' >> .cargo/config.toml
  cat vendor-config.toml >> .cargo/config.toml
  sh packaging/ggml-rte-guard.sh vendor-crates
else
  export CARGO_HOME=%{_builddir}/cargo-home
  cargo fetch --locked
  # shaderc 2026.5 refuses ggml's double include of rte.glsl; see the script.
  sh packaging/ggml-rte-guard.sh "$CARGO_HOME"
fi

%build
export CARGO_HOME=%{_builddir}/cargo-home
export CARGO_TARGET_DIR=%{_builddir}/target
# Keeps the build folder's path out of the programs.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=%{_builddir}=."
cargo build --release --locked --workspace --features nv-worker/vulkan

%check
export CARGO_HOME=%{_builddir}/cargo-home
export CARGO_TARGET_DIR=%{_builddir}/target
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=%{_builddir}=."
# Non-GUI crates only; the GUI needs a display.
cargo test --release --locked \
  -p nv-core -p nv-guard -p nv-drivers -p nv-sim -p nv-profile -p nv-ipc -p nv-look
desktop-file-validate packaging/files/norse-voice.desktop

%install
bash packaging/stage.sh %{buildroot} --only main --bin-dir %{_builddir}/target/release \
  --license-dir %{_licensedir}/%{name}
bash packaging/stage.sh %{buildroot} --only enhance --bin-dir %{_builddir}/target/release \
  --worker-dir /usr/libexec/norse-voice --license-dir %{_licensedir}/%{name}-enhance

%post
udevadm control --reload >/dev/null 2>&1 || :
udevadm trigger --subsystem-match=usb >/dev/null 2>&1 || :

%postun
udevadm control --reload >/dev/null 2>&1 || :

%files
%license %{_licensedir}/%{name}/LICENSE
%{_bindir}/norse-voice
%{_bindir}/norse-voiced
%{_bindir}/norse-voice-ctl
%{_bindir}/norse-voice-mcp
%{_bindir}/norse-voice-re
%dir /usr/libexec/norse-voice
/usr/libexec/norse-voice/norse-voice-engine
/usr/libexec/norse-voice/norse-voice-update-helper
/usr/share/polkit-1/actions/no.norsesoftware.norse-voice.policy
/usr/lib/udev/rules.d/70-norse-voice.rules
/usr/lib/systemd/user/norse-voiced.service
/usr/lib/systemd/user/norse-voice-tray.service
%{_datadir}/applications/norse-voice.desktop
%{_datadir}/metainfo/norse-voice.metainfo.xml
%{_datadir}/icons/hicolor/*/*/*
%config(noreplace) /etc/xdg/autostart/norse-voice-tray.desktop

%files enhance
%license %{_licensedir}/%{name}-enhance/LICENSE
%dir /usr/libexec/norse-voice
/usr/libexec/norse-voice/norse-voice-enhance

%changelog
* Mon Dec 21 2026 Norse Software <noreply@norse-software.invalid> - 26.12.1~alpha-1
- First public alpha

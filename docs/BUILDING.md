# Building Norse Voice from source

Most people do not need this: a [release](https://github.com/Norse-Software/NorseVoice/releases) has
ready packages. Build it yourself if you want to change something, or prefer to run what you compiled.

You need 64-bit Linux, about 8 GB of free disk, and network the first time. The programs run on
processors from about 2013 and newer (Intel Haswell, AMD Excavator): the speech tools use AVX2.

The build needs PipeWire 0.3.65 or newer. Ubuntu 22.04 and Slackware 15.0 have an older one: use the
ready packages there, which run on them.

## 1. Get the source

```sh
git clone https://github.com/Norse-Software/NorseVoice
cd NorseVoice
```

or unpack the source archive of a release. Git is not needed to build.

## 2. Get Rust

Norse Voice needs Rust 1.95 or newer. Arch, Fedora and openSUSE Tumbleweed have it as a package.
RHEL 9 and its relatives have it too. On Debian and Ubuntu the packaged Rust is too old: use
[rustup.rs](https://rustup.rs).

## 3. Build and install, per distribution

Each recipe makes real packages, so your package manager knows every file and can remove them again.
Run the recipes as yourself, except on Slackware.

### Debian 12 and newer, Ubuntu 24.04 and newer, and their relatives

```sh
sudo apt install build-essential cmake pkg-config clang libclang-dev git \
  libasound2-dev libpipewire-0.3-dev libspa-0.2-dev libvulkan-dev glslc
packaging/debian/build.sh
sudo apt install ./dist/norse-voice-*-x86_64.deb ./dist/norse-voice-enhance-*-x86_64.deb
```

On Debian 12 the Vulkan headers are too old for the speech tools, which then use the processor instead
of the graphics card. The packages of a release do not have that limit.

Remove: `sudo apt remove norse-voice norse-voice-enhance`

### Fedora, and RHEL's relatives

```sh
sudo dnf install rpm-build git gcc gcc-c++ cmake clang-devel cargo rust desktop-file-utils \
  alsa-lib-devel pipewire-devel vulkan-headers vulkan-loader-devel glslc
packaging/fedora/build.sh
sudo dnf install ./dist/norse-voice-*.rpm
```

Remove: `sudo dnf remove norse-voice norse-voice-enhance`

### openSUSE

```sh
sudo zypper install rpm-build git gcc gcc-c++ cmake clang-devel cargo rust desktop-file-utils \
  alsa-devel pipewire-devel vulkan-headers vulkan-devel shaderc
packaging/opensuse/build.sh
sudo zypper install --allow-unsigned-rpm ./dist/norse-voice-*.rpm
```

Remove: `sudo zypper remove norse-voice norse-voice-enhance`

### Arch Linux and relatives

```sh
cd packaging/arch
makepkg -si
```

`makepkg -s` installs what the build needs, and `-i` installs the result.

Remove: `sudo pacman -R norse-voice norse-voice-enhance`

### Slackware -current

With a full install, as root, with cargo on root's `PATH`:

```sh
packaging/slackware/build.sh
upgradepkg --install-new /tmp/norse-voice-*_SBo.txz
```

Remove: `removepkg norse-voice norse-voice-enhance`

### Any other distribution

Install a C and C++ compiler, `cmake`, `pkg-config`, `libclang`, and the development files of ALSA,
PipeWire (0.3.65 or newer) and the Vulkan loader. `glslc` (from shaderc) is needed for speech
recognition on the graphics card. Then:

```sh
packaging/cargo-build.sh
packaging/stage.sh build/norse-voice
cp packaging/tarball/install.sh build/norse-voice/
sudo build/norse-voice/install.sh
```

No package manager keeps track of these files. To remove Norse Voice, delete the files that
`cd build/norse-voice && find usr etc -type f` lists, each under `/`.

## Good to know

* `CARGO_TARGET_DIR` moves the build files, and `NORSE_VOICE_JOBS=4` limits how many compilers run at
  once if the computer has little memory.
* To build without network, make an archive with every crate in it on a computer that has network:
  `packaging/source-tarball.sh <folder> --vendor`. The Fedora, openSUSE and Slackware recipes accept it.
* To try a build without installing it: `target/release/norse-voice --demo`.
* An app you built yourself tells you about a new version but does not install it.
* The tests: `cargo test --workspace`. Those that need a microphone, a screen or a sound server use
  made-up ones.

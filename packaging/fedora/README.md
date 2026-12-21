# Norse Voice on Fedora

Also for RHEL 9 and newer, AlmaLinux and Rocky Linux.

**Ready packages:**

```sh
sudo dnf install ./norse-voice-<version>-x86_64.rpm ./norse-voice-enhance-<version>-x86_64.rpm
```

**Build it yourself:**

```sh
sudo dnf install rpm-build git gcc gcc-c++ cmake clang-devel cargo rust desktop-file-utils \
  alsa-lib-devel pipewire-devel vulkan-headers vulkan-loader-devel glslc
packaging/fedora/build.sh
sudo dnf install ./dist/norse-voice-*.rpm
```

`build.sh` makes a source archive and gives it to `rpmbuild` with [norse-voice.spec](norse-voice.spec).
If Fedora's Rust is older than 1.95, install Rust from [rustup.rs](https://rustup.rs); `build.sh` uses it.

**Remove:** `sudo dnf remove norse-voice norse-voice-enhance`

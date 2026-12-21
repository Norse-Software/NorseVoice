# Norse Voice on Ubuntu

Also for Linux Mint, Pop!_OS and other relatives of Ubuntu.

**Ready packages:** Ubuntu 22.04 and newer can install the `.deb` files of a release.

```sh
sudo apt install ./norse-voice-<version>-x86_64.deb ./norse-voice-enhance-<version>-x86_64.deb
```

Ubuntu 22.04 plays sound through PulseAudio unless you changed it. Norse Voice then controls the
microphone, but the meters and the Recording studio need PipeWire as the sound server.

**Build it yourself** on Ubuntu 24.04 and newer; 22.04 is too old for that. Ubuntu's own Rust is too old, so get Rust from
[rustup.rs](https://rustup.rs) first.

```sh
sudo apt install build-essential cmake pkg-config clang libclang-dev git \
  libasound2-dev libpipewire-0.3-dev libspa-0.2-dev libvulkan-dev glslc
packaging/ubuntu/build.sh
sudo apt install ./dist/norse-voice-*-x86_64.deb ./dist/norse-voice-enhance-*-x86_64.deb
```

The recipe is the one in [../debian](../debian).

**Remove:** `sudo apt remove norse-voice norse-voice-enhance`

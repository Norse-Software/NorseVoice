# Norse Voice on Debian

**Ready packages:** Debian 12 and newer can install the `.deb` files of a release.

```sh
sudo apt install ./norse-voice-<version>-x86_64.deb ./norse-voice-enhance-<version>-x86_64.deb
```

**Build it yourself.** Debian's own Rust is too old, so get Rust from [rustup.rs](https://rustup.rs) first.

```sh
sudo apt install build-essential cmake pkg-config clang libclang-dev git \
  libasound2-dev libpipewire-0.3-dev libspa-0.2-dev libvulkan-dev glslc
packaging/debian/build.sh
sudo apt install ./dist/norse-voice-*-x86_64.deb ./dist/norse-voice-enhance-*-x86_64.deb
```

`build.sh` checks that everything is there, compiles, and calls `make-deb.sh`, which puts the packages
together. The release files are made by the same `make-deb.sh`.

**Remove:** `sudo apt remove norse-voice norse-voice-enhance`

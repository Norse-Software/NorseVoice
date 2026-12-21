# Norse Voice on other distributions

A release has `norse-voice-<version>-x86_64.tar.xz` for distributions without a recipe here. It needs
glibc 2.31 or newer, PipeWire, ALSA (`libasound.so.2`) and, for the speech tools, the Vulkan loader
(`libvulkan.so.1`).

```sh
tar xf norse-voice-<version>-x86_64.tar.xz
cd norse-voice-<version>-x86_64
sudo ./install.sh          # or: ./install.sh <folder>, to look at the files first
```

No package manager knows about these files, so the app can tell you about a new version but not
install it. To remove Norse Voice, delete the files that `tar tf` lists under `usr/` and `etc/`.

**Build it yourself:** [docs/BUILDING.md](../../docs/BUILDING.md), under "Any other distribution".

# Norse Voice on openSUSE

**Ready packages** (the packages are not signed, which zypper asks about):

```sh
sudo zypper install --allow-unsigned-rpm ./norse-voice-<version>-x86_64.rpm ./norse-voice-enhance-<version>-x86_64.rpm
```

**Build it yourself:**

```sh
sudo zypper install rpm-build git gcc gcc-c++ cmake clang-devel cargo rust desktop-file-utils \
  alsa-devel pipewire-devel vulkan-headers vulkan-devel shaderc
packaging/opensuse/build.sh
sudo zypper install --allow-unsigned-rpm ./dist/norse-voice-*.rpm
```

The spec file is the one in [../fedora](../fedora): it asks for libraries by the names both
distributions share.

**Remove:** `sudo zypper remove norse-voice norse-voice-enhance`

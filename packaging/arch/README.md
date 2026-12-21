# Norse Voice on Arch Linux

Also for EndeavourOS, CachyOS, Manjaro and other relatives. Norse Voice is not in the AUR.

**Ready packages:**

```sh
sudo pacman -U norse-voice-<version>-x86_64.pkg.tar.zst norse-voice-enhance-<version>-x86_64.pkg.tar.zst
```

**Build it yourself:**

```sh
cd packaging/arch
makepkg -si
```

`makepkg -s` installs what the build needs. The [PKGBUILD](PKGBUILD) builds the source tree it lies in;
copied alone into an empty folder it downloads the released source instead.

**Remove:** `sudo pacman -R norse-voice norse-voice-enhance`

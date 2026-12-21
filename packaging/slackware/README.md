# Norse Voice on Slackware

For Slackware 15.0 and -current, 64-bit, with a full install.

**Ready packages** (as root). Slackware file names use `_` where the version has `-`:

```sh
upgradepkg --install-new norse-voice-<version>-x86_64-1_nv.txz norse-voice-enhance-<version>-x86_64-1_nv.txz
```

Slackware 15.0 plays sound through PulseAudio unless you ran `pipewire-enable.sh`. Norse Voice then
controls the microphone, but the meters and the Recording studio need PipeWire as the sound server.
There is no systemd: the tray icon starts with the desktop and starts the service when it needs it.

**Build it yourself** on -current (as root). The PipeWire of Slackware 15.0 is too old to build with, so
use the ready packages there. Norse Voice needs Rust 1.95 or newer: Slackware's own, or
[rustup.rs](https://rustup.rs) with cargo on root's `PATH`.

```sh
packaging/slackware/build.sh
upgradepkg --install-new /tmp/norse-voice-*_SBo.txz
```

`build.sh` makes the source archive and runs `norse-voice.SlackBuild` and
`norse-voice-enhance.SlackBuild` on it. The two also work the usual way, with
`NorseVoice-<version>.tar.gz` next to them.

**Remove:** `removepkg norse-voice norse-voice-enhance`

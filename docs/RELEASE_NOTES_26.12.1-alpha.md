# Norse Voice 26.12.1-alpha

The first public version of Norse Voice: a control panel, recording studio and soundboard for USB
microphones on Linux. It is an alpha. Expect rough edges, and keep a copy of recordings that matter.

## What is in it

* **Your microphone's own settings**, for three microphones we have tested ourselves:
  * RØDE PodMic USB, firmware 1.1.9: gain, high-pass filter, Off/Basic/Advanced processing, tone,
    compressor, noise gate, Aural Exciter and Big Bottom.
  * RØDE NT-USB+, firmware 1.0.9: gain, high-pass filter, and the noise gate, compressor, Aural
    Exciter and Big Bottom on or off.
  * RØDE Wireless Micro, firmware 2.3.1: output level, noise reduction and channels.
* **Profiles** on your own computer. Settings that a microphone forgets are put back when you plug it in.
* **Recording studio** for any microphone: a mixer with eight voice presets, a teleprompter, editing
  that never changes the recording, Clean up tools, and export with loudness targets.
* **Enhance and transcripts** on your own computer, with the optional package `norse-voice-enhance` and a
  model you download from the app.
* **Soundboard** with 16 pads in up to 8 banks, its own track in recordings, and sounds made by code.
* **Norse Voice Mix**, your processed voice and the soundboard as one microphone for other programs.
* **Tray icon and mini window**, with a message when a microphone is plugged in or out.
* **Updates from the app.** It looks for new versions by itself only if you say yes, and installs nothing
  without your click.
* **A command line tool and an MCP server** for scripts and AI assistants.

## Which file to download

| System | Files |
|---|---|
| Ubuntu 22.04 and newer, Debian 12 and newer | `norse-voice-26.12.1-alpha-x86_64.deb` |
| Fedora 44 and newer, AlmaLinux 9, openSUSE Tumbleweed | `norse-voice-26.12.1-alpha-x86_64.rpm` |
| Arch Linux | `norse-voice-26.12.1-alpha-x86_64.pkg.tar.zst` |
| Slackware 15.0 | `norse-voice-26.12.1_alpha-x86_64-1_nv.txz` |
| Other distributions with glibc 2.31 and PipeWire 0.3.44, or newer | `norse-voice-26.12.1-alpha-x86_64.tar.xz` |

The packages called `norse-voice-enhance` are optional and add Enhance and speech recognition. The
commands are in the [README](../README.md#install). `SHA256SUMS` and `SHA256SUMS.sig` are for checking a
download, see [Updates](UPDATES.md).

## Not verified yet

* **Norse Voice Mix in other programs.** No person has used it in OBS, Discord or Audacity. The steps in
  the README follow how those programs are documented to work.
* **Other firmware versions** than the three above. On those, Norse Voice shows the microphone and
  writes nothing to it.
* **The packages on real computers with each distribution.** They were installed, started and removed in
  clean containers of the distributions in the table (Ubuntu 22.04 and 24.04, Debian 12 and 13, Fedora 44
  and 45). The containers had no real microphone, sound card, Wayland, udev or systemd. Updating from an
  older version was not tested on AlmaLinux 9. See [How Norse Voice is packaged](PACKAGING.md).
* **Relatives of these distributions**, such as Linux Mint, Rocky Linux and CachyOS. They should work with
  the same package, but we have not tried them.

## Known limits

* Building from source needs Rust 1.95 and PipeWire 0.3.65, or newer, so it does not work on Ubuntu 22.04
  or Slackware 15.0. The ready packages do.
* The `.tar.xz` has no uninstall script.
* 64-bit Intel and AMD processors only. The speech tools need AVX2, so about 2013 or newer.
* The studio and the level meters need PipeWire as the sound server. Ubuntu 22.04 and Slackware 15.0 use
  PulseAudio unless you change it.
* The PodMic USB's mute is shown, but only its wheel changes it. Direct monitoring and headphone level
  cannot be controlled on any of the three microphones.
* Norse Voice Mix adds a delay of about 70 to 100 ms and keeps your microphone in use while it is on.

## Tell us

Please report problems in the [issues](https://github.com/Norse-Software/NorseVoice/issues), with your
microphone, its firmware and your distribution. Never attach USB capture files: they can hold serial
numbers.

Norse Voice is not made by, affiliated with or endorsed by RØDE.

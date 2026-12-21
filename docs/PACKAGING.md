# How Norse Voice is packaged

For people who maintain packages, and for whoever makes a release. To build for your own computer, see
[BUILDING.md](BUILDING.md).

## The parts

There are two packages. `norse-voice` has the app, the service, the command line client, the MCP server
and the audio engine. `norse-voice-enhance` is optional: offline noise reduction and speech
recognition. The main package recommends it and never needs it.

| File | Where | Package |
|---|---|---|
| `norse-voice`, `norse-voiced`, `norse-voice-ctl`, `norse-voice-mcp`, `norse-voice-re` | `/usr/bin/` | `norse-voice` |
| `norse-voice-engine` (started by the service) | `/usr/libexec/norse-voice/` | `norse-voice` |
| `norse-voice-update-helper` (installs updates as root, started by `pkexec`) | `/usr/libexec/norse-voice/` | `norse-voice` |
| `no.norsesoftware.norse-voice.policy` (lets `pkexec` ask for the password) | `/usr/share/polkit-1/actions/` | `norse-voice` |
| `70-norse-voice.rules` (access to supported microphones) | `/usr/lib/udev/rules.d/` | `norse-voice` |
| `norse-voiced.service`, `norse-voice-tray.service` | `/usr/lib/systemd/user/` | `norse-voice` |
| `norse-voice-tray.desktop` | `/etc/xdg/autostart/` | `norse-voice` |
| `norse-voice.desktop`, metainfo, icons | `/usr/share/` | `norse-voice` |
| `norse-voice-enhance` (started by the service) | `/usr/libexec/norse-voice/` | `norse-voice-enhance` |

Arch uses `/usr/lib/norse-voice/` where the others use `/usr/libexec/norse-voice/`; the service looks in
both, and `stage.sh` writes the helper's real path into the polkit policy. Slackware has the udev rule
in `/lib/udev/rules.d/` and no systemd units.

[`packaging/stage.sh`](../packaging/stage.sh) is the only place that decides this, and every format uses
it. `tools/check-packaging.sh` fails when a program is built but not installed.

## Making a release

```sh
packaging/release.sh
```

This builds everything in Podman, writes `SHA256SUMS` and checks the result. The files end up in
`dist/v<version>/`:

| File | For |
|---|---|
| `norse-voice[-enhance]-<version>-x86_64.deb` | Debian, Ubuntu and relatives |
| `norse-voice[-enhance]-<version>-x86_64.rpm` | Fedora, RHEL's relatives, openSUSE |
| `norse-voice[-enhance]-<version>-x86_64.pkg.tar.zst` | Arch and relatives |
| `norse-voice[-enhance]-<version with _ for ->-x86_64-1_nv.txz` | Slackware |
| `norse-voice-<version>-x86_64.tar.xz` | everything else |
| `SHA256SUMS` | the app's updater, and anyone who wants to check a download |

Every format holds the same programs, compiled once. The app's updater depends on these names.

The script never signs and never uploads. The owner signs `SHA256SUMS`, which gives `SHA256SUMS.sig`,
and publishes the files. The updater refuses a release without a valid signature.

`packaging/release.sh --check <folder>` checks a finished folder again. The check fails on:

* a missing, extra or changed file, or a wrong version inside a package
* a program that differs between two formats
* a program that needs a newer glibc or libstdc++ than promised below
* a polkit policy that names a helper which is not in the package, or a file not owned by root
* a debug build of the updater, whose test hooks could point it somewhere else
* a home folder path, or the login, name, mail address or computer name of the person who built it

## Versions

The version is in the root `Cargo.toml` and nowhere else by hand, except where a format cannot read it;
`packaging/version.sh --check` finds those that disagree. `packaging/version.sh` gives each format its
own spelling, chosen so an alpha sorts before the finished version:

| | Example | Sorts before |
|---|---|---|
| Tag and file names | `v26.12.1-alpha` | |
| `.deb`, `.rpm` | `26.12.1~alpha` | `26.12.1` |
| Arch | `26.12.1alpha` | `26.12.1` |
| Slackware | `26.12.1_alpha` | Slackware does not compare versions |

## Why Ubuntu 20.04

A program compiled against one glibc runs on that version and every newer one, so the build uses an old
base. The packages promise **glibc 2.31** and the libstdc++ of GCC 10, which covers Ubuntu 22.04, Debian
12, RHEL 9 and Slackware 15.0 and everything newer.

Ubuntu 20.04 is too old for some of the build's tools, so the image brings its own, each pinned to a git
commit or an exact version: CMake, `glslc`, the Vulkan headers, and PipeWire.

PipeWire needs care because an old distribution has an old one. The release build uses the headers of
1.0.5, but links the engine against a library built from 0.3.43, which is older than any we support
(Slackware 15.0 has 0.3.44). If the code starts to use a newer function, the release build stops with a
link error instead of giving an engine that cannot start on somebody's computer. PipeWire older than
0.3.49 does not say how much sound it wants from a buffer; the engine reads the stream's clock there
instead.

Nothing from Ubuntu 20.04 is shipped. All system libraries come from the distribution that runs the
programs.

## Tested on

`packaging/podman/test-install.sh <folder>` installs the packages in clean containers with each
distribution's own tool, and then:

* **install**: both packages, with the right version
* **libraries**: no missing library, including those the window opens while it runs
* **service**: `norse-voiced` with a simulated microphone, asked by `norse-voice-ctl devices`
* **engine**: connects to that distribution's PipeWire and opens a stream on a made-up microphone
* **worker**: `norse-voice-enhance` starts
* **updater**: the root helper and its policy are in place, owned by root, and it refuses empty input
* **window**: the app on a virtual X11 screen
* **remove**: nothing is left
* **upgrade**: from the test version 0.0.1, with the commands the app's updater uses

The result for 26.12.1-alpha on 21 December 2026:

| Distribution | glibc | PipeWire | install | libraries | service | engine | worker | updater | window | remove | upgrade |
|---|---|---|---|---|---|---|---|---|---|---|---|
| Ubuntu 22.04 | 2.35 | 0.3.48 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Ubuntu 24.04 | 2.39 | 1.0.5 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Debian 12 | 2.36 | 0.3.65 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Debian 13 | 2.41 | 1.4.2 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Fedora 44 | 2.43 | 1.6.12 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Fedora 45 | 2.44 | 1.6.12 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| AlmaLinux 9 | 2.34 | 1.4.11 | pass | pass | pass | pass | pass | pass | pass | pass | skipped (0.0.1 needs glibc 2.35) |
| openSUSE Tumbleweed | 2.44 | 1.6.12 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Arch Linux | 2.44 | 1.6.12 | pass | pass | pass | pass | pass | pass | pass | pass | pass |
| Slackware 15.0 | 2.33 | 0.3.44 | pass | pass | pass | pass | pass | pass | pass | pass | pass |

The sound path was tested on its own with a made-up microphone that plays a tone, recorded from
"Norse Voice Mix", at 48 and 44.1 kHz: no gaps or clicks on Ubuntu 22.04 and 24.04, Debian 12 and 13,
and Slackware 15.0. The `.tar.xz` was installed and run on Debian 12.

Not tested this way, since a container has none of it: a real microphone, Wayland, sound through real
hardware, a graphics card, udev and systemd.

## Notes per format

* **Updates**: the app installs them itself, see [UPDATES.md](UPDATES.md). It needs `pkexec`, which every
  format recommends and none requires: `pkexec | policykit-1` (Debian), `polkit` (Fedora, Arch),
  `pkexec` (openSUSE). Slackware has polkit in a full install.
* **`.deb`**: `packaging/debian/make-deb.sh` makes them, for releases and for people who build at home.
  `a | b` in `Depends` covers the names before and after Debian's 64-bit time change.
* **`.rpm`**: release files come from a small spec in `packaging/podman/in-container.sh`, home builds from
  `packaging/fedora/norse-voice.spec`. The file lists of the two must match, and
  `tools/check-packaging.sh` compares them. Requirements are library names, because Fedora and openSUSE
  name the packages differently. The files are not signed with an RPM key.
* **Arch**: one `PKGBUILD` for both. With `NORSE_VOICE_BIN_DIR` set it packages finished programs.
* **Slackware**: `-1_nv.txz` files from a release, `-1_SBo.txz` from the SlackBuilds.
* **`packaging/ggml-rte-guard.sh`**: shaderc 2026.5 refuses a shader header that whisper.cpp includes twice.
  Every recipe runs this script, which adds an include guard to the build's own copy. Remove it when a
  newer `whisper-rs-sys` has the fix.
* The CPU level for the speech tools is fixed in `.cargo/config.toml` (AVX2), so the result does not
  depend on the computer that built it.

The build image stays after a build. `podman image rm norse-voice-build:ubuntu20.04` removes it, and
the cache is in `${XDG_CACHE_HOME:-~/.cache}/norse-voice-build` unless `NORSE_VOICE_CACHE` says otherwise.

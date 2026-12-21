# User Guide

Norse Voice is a control panel, voice recording studio and soundboard for USB microphones on Linux.
Hardware status (pre-alpha): the **RØDE Wireless Micro** on firmware 2.3.1 can be controlled (output
level, noise reduction for each transmitter, and channel routing), because those settings are
verified against our own USB captures. The **RØDE PodMic USB** (firmware 1.1.9) and the **RØDE
NT-USB+** (firmware 1.0.9) can be controlled as far as each setting has been read and written from
Linux: on the PodMic USB everything RØDE Central sets (gain, the high-pass filter, Off, Basic or
Advanced processing, the Basic tone controls, the compressor, noise gate, Aural Exciter and Big
Bottom; mute is shown and changed only with its wheel); on the NT-USB+
gain, the high-pass filter and the compressor, noise gate, Aural Exciter and Big Bottom switches. On
other
firmware they are shown as detected and work as normal USB microphones.
Everything also works with **simulated** devices, and the Recording Studio and Soundboard work
with any microphone PipeWire sees. A setting is only written to a real device when it is verified;
everything else is read-only.

**Names.** Norse Voice is the name of the project and of its maker. On your desktop the app is
called **Voice**: that is its name in the application menu, in the tray and in the window titles
(**Voice**, **Voice mini**, **Voice Prompter**, **Voice Soundboard**). The programs keep their longer
names (`norse-voice`, `norse-voiced`, `norse-voice-ctl`), and so does the microphone that other
programs see, **Norse Voice Mix**. Some messages inside the app still say "Norse Voice" for the
whole project.

## 1. Installing

See `README.md` for the packages of each distribution (`.deb`, `.rpm`, Arch, Slackware and a
`.tar.xz` for the rest) and `docs/BUILDING.md` for building from source. Packages install the
binaries in `/usr/bin`, the udev rule in `/usr/lib/udev/rules.d/`, user systemd units for the
service and tray in `/usr/lib/systemd/user/`, and an XDG autostart file for the tray in
`/etc/xdg/autostart/`. The first time you open the app, it checks how your session starts background
programs and sets up the tray at login (see Section 4).

To build it yourself, use the recipe for your distribution in `packaging/`; it makes the same
packages.

| Binary | Role |
|---|---|
| `norse-voiced` | Background service (owns devices, profiles, Recording Studio, and Soundboard) |
| `norse-voice` | Desktop app (main window, `--tray`, `--mini`, `--demo`) |
| `norse-voice-ctl` | Command-line client |
| `norse-voice-mcp` | MCP server over stdio for assistants |
| `norse-voice-re` | Analysis tool for own USB captures (read-only, for development) |

## 2. First Start

Try the app without a microphone:

```sh
norse-voice --demo
```

Demo mode runs simulated devices inside the app. Nothing is sent to hardware, and profiles are kept
in memory only. Other demo flags: `--demo-detected` (adds a detected PodMic USB that cannot be
controlled yet) and `--demo-empty` (no devices, empty screen).

With the background service (normal mode):

```sh
norse-voiced --sim podmic-usb,wireless-micro &     # simulated devices until you connect real hardware
norse-voice
```

## 3. USB Access (udev)

Packages install `70-norse-voice.rules`. This rule grants the logged-in user access (`uaccess`) to
the hidraw control nodes of the exact PodMic USB (`19f7:004a`), Wireless Micro receiver
(`19f7:006a`) and NT-USB+ (`19f7:0035`) USB IDs. It never matches the whole vendor and never matches the bootloader ID
(`19f7:004b`).

Packages reload udev rules automatically.

**Without a terminal:** if the rule is missing, the app shows the **Give Voice access** card
with a **Set up access** button. Your system's password dialog (polkit) asks for your password once.
The app then writes the rule to `/etc/udev/rules.d/`, reloads udev, and asks the service to rescan.

The password dialog requires a running polkit authentication agent. GNOME, KDE, and most full
desktops start one automatically. When Norse Voice starts, it detects your desktop and whether a
password helper is running:

* **None running, one installed** (common on Hyprland): the card offers **Start password helper and
  try again** (or starts the helper before opening the password dialog).
* **None installed:** the card names the package to install from your software centre (for example
  `hyprpolkitagent` on Hyprland).

Terminal instructions remain tucked away under **For terminal users**.

**By hand** (the exact rule built into the app):

```sh
norse-voice --udev-rule | sudo tee /etc/udev/rules.d/70-norse-voice.rules
sudo udevadm control --reload
sudo udevadm trigger --action=change --subsystem-match=hidraw
```

Unplug and replug the microphone if access does not appear right away.

**Firmware:** Norse Voice only writes to firmware versions verified with our own captures (today
`2.3.1` on Wireless Micro, `1.1.9` on PodMic USB and `1.0.9` on NT-USB+). On any other version the
device is shown as detected, and nothing is written to it, not even a question. Norse Voice never
updates firmware and never saves anything into a microphone's own memory.

**PodMic USB:** gain (22 to 63 dB), the high-pass filter, processing (Off, Basic or Advanced), the
Basic tone controls (depth, sparkle, punch), the compressor, noise gate, Aural Exciter and Big Bottom
can all be changed. Settings with steps follow the microphone's own steps, so a value can come back
slightly different from what you typed (a ratio of 3.0 becomes 2.99, as in RØDE Central). Some
compressor values have no formula yet; for those Norse Voice offers only the values RØDE Central was
seen to send. The microphone keeps its settings itself when it is unplugged, except gain: Norse
Voice puts the gain you set back a few seconds after it is plugged in (the system first sets it to
its maximum). The mute state is read once a second and shown in the window and the tray; mute and
unmute with the wheel on the microphone, Norse Voice never changes it.

**NT-USB+:** gain (0 to 24 dB), the high-pass filter (off, 75 Hz or 100 Hz) and the noise gate,
compressor, Aural Exciter and Big Bottom switches can be changed. The headphone and mix dials on the microphone work inside it and tell the computer nothing, so the
headphone level stays unverified. It has no mute button.

**Gain on both microphones** is the microphone's own input volume, the same control your system's
sound settings move for it (the ALSA mixer control `Mic Capture Volume` of the microphone's sound
card). Norse Voice sets it in whole dB, so changing it in Norse Voice moves the system's slider too,
and the other way round. Norse Voice reads gain when it shows the microphone, so a change made in
the system's sound settings shows up the next time the window reads the microphone's settings (for
example when you reopen it). The audio is not interrupted. If Norse Voice says it may not open the
sound card, log in at the computer itself (not over SSH) or add your user to the `audio` group. When
a microphone is plugged in, the system usually sets its gain to the maximum.

The NT-USB+ forgets changes when it is unplugged or the computer sleeps, unless they are saved into
it (which Norse Voice never does). So Norse Voice keeps the settings you change for it on this
computer (`$XDG_CONFIG_HOME/norse-voice/device-settings/`) and puts them back, one at a time and only
those that differ, when the microphone connects, when the service starts and after the computer
wakes up. Gain is put back last, a few seconds after the microphone connects (so the system's own
setting comes first), and only if you changed gain in Norse Voice; a gain changed in the system's
sound settings never counts as "changed elsewhere". The first time, Norse Voice changes nothing and takes the microphone's settings as they
are. If the microphone was changed elsewhere since Norse Voice last saw it (in RØDE Central or on
another computer), Norse Voice changes nothing and asks: **Use my Norse Voice settings** puts yours
back, **Keep what's on the microphone** keeps its settings and remembers them as yours. The
command line can make the same choice; an assistant cannot. You do not need the window open to
find out: the tray shows a message ("NT-USB+: your settings were not applied") once per conflict,
and a click on it opens Norse Voice where you choose. Until you do, the tray menu shows
**Settings not applied. Choose in Voice…**. The message needs a notification service such
as mako or swaync; without one, the tray menu still shows it.

## 4. Service and Autostart

`norse-voiced` must be running for the app, tray, CLI, and MCP server to work. It runs as your user,
never as root.

**systemd (most distributions):**

```sh
systemctl --user enable --now norse-voiced     # start now and at login
systemctl --user status norse-voiced
journalctl --user -u norse-voiced -e           # logs
```

**Without systemd (for example Slackware):** start `norse-voiced` from your desktop startup file
(for example `exec-once = norse-voiced` in Hyprland, or a `.desktop` file in
`$XDG_CONFIG_HOME/autostart/`). The tray icon has its own autostart entry
(`/etc/xdg/autostart/norse-voice-tray.desktop`, running `norse-voice --tray`) for sessions without
systemd.

**Tray:** whenever you open the app, RustGuard checks how your session launches login programs and
sets up the tray if enabled:

* **With a systemd user session** (GNOME, KDE, Hyprland with uwsm, and most others): the app enables
  `norse-voiced.service` and `norse-voice-tray.service`.
* **Without systemd, with XDG autostart** (Xfce, MATE, LXDE, and others): the autostart file handles
  it.
* **Neither** (for example Hyprland without uwsm): the app starts the tray when you open the main
  window, and **Settings** tells you to add `norse-voice --tray` to your compositor startup.

The tray icon stays hidden until a known microphone is connected (or a Recording Studio take is
open), and disappears when disconnected. Its right-click menu contains only what the connected device
supports: mute and gain on PodMic USB (on a real PodMic USB the mute is shown greyed out, since only
its wheel changes it); output level, noise reduction for TX1 and TX2, and channel
routing on Wireless Micro; and one submenu per device when multiple devices are attached. If the
device needs USB access, the menu points you there. While a Recording Studio take is active, a group
at the top of the menu lets you pause/resume, add a marker, or stop (you can never start a new
recording from the tray). Turn off **Start the tray at login** under **Settings → Tray** if you do
not want login autostart.

Only one service instance runs per socket. The socket lives in `$XDG_RUNTIME_DIR/norse-voice/` and
is accessible only to your user. When using `--socket <path>`, the parent directory must belong to
you and not be writable by others (never `/tmp` directly).

## 5. Main Window

The main window has five tabs, switched by clicking or with `Ctrl+1` through `Ctrl+5`:

* **Device** (`Ctrl+1`): device selector and hardware setting cards. The panel is built strictly from
  what the connected device supports (a Wireless Micro never gets PodMic features). Status badges
  show the device state: `Simulated`, `Detected, not controllable yet`, `Read only`, or `Verified`.
  On PodMic USB, the hero card also lets you switch **Processing** between **Basic** and
  **Advanced**. Taller cards (such as **Compressor**) show all sliders when vertical window height
  allows and fold extra controls under **More** only in shorter windows. Press `M` to mute or
  unmute the selected microphone, and `Ctrl+S` to save changes to the current profile. If a hardware
  parameter is locked by safety rules (hardware lock), it stays read-only and the interface
  explains why. The profile picker and **Save** sit at the top of this page only. Sliders and
  switches respond at once: the window shows your change immediately and sends it to the device in
  the background, so dragging a slider on a real microphone never makes the window stall. If the
  device refuses a change, a notice says why and the control goes back to what the device really
  has. With no supported microphone connected, the page offers **Record with any
  microphone**, which opens the Recording studio.
* **Recording studio** (`Ctrl+2`): voice recording room with mixer, teleprompter, multi-track
  timeline, non-destructive editing, Clean up tools, lines/takes manager, and export (see Section 11).
* **Soundboard** (`Ctrl+3`): 16-pad soundboard in up to 8 banks with pop-out window and mix strip
  (see Section 12).
* **Profiles** (`Ctrl+4`): saved device profiles per model. Apply a profile to a connected device,
  save current settings under a name, mark a profile as the model default (**Set as default** /
  **Remove as default**), or delete it (**Delete…** with a confirmation step). On this page, pick a
  profile in the list to apply it, make it the default or delete it; if **Apply** is greyed out, the
  page says which microphone to select on the **Device** page first. Names that differ
  only in case are treated as the same profile and warn before overwriting.
* **Settings** (`Ctrl+5`): **Colour pack**, **Canvas opacity**, **Tray** options (if the session
  cannot start the tray by itself, Settings says so), **Keys** (opens
  the key editor), **Norse Voice Mix** (whether it is on, and **Open the Recording studio**, where
  its switch is),
  **Processing** (GPU settings), **Models** (local speech and enhance models), and
  **About**, laid out in a single centered column up to 560 px wide. Across the app, toolbar and
  header tool buttons are borderless at rest, while action buttons inside cards and dialogs are
  framed.

If the connection to `norse-voiced` drops, the window shows what happened and offers **Start
service** and **Try again**. When the connection is back, the window reads everything from the
service again.

## 6. Profiles and Default Profile

Profiles are plain TOML files stored in `$XDG_CONFIG_HOME/norse-voice/profiles/` (falling back to
`~/.config/norse-voice/profiles/`). They are always stored on your computer, never written to the
microphone's flash memory.

```toml
name = "Podcast voice"
device = "podmic-usb"

[values]
"input.gain" = 42.0
"comp.enabled" = true
"processing.mode" = 2
```

On the PodMic USB, `processing.mode` is `0` (Off), `1` (Basic) or `2` (Advanced). It replaces the
older `tone.mode`, so an old profile line `"tone.mode" = 1` (Advanced) becomes
`"processing.mode" = 2`; an old `tone.mode` line is skipped as an unknown setting. Off shows neither
the tone controls nor the processing chain, Basic shows Depth, Sparkle and Punch, and Advanced shows
every stage. The noise gate also lists Attack, Hold, Release and Hysteresis, and the Monitor card
lists Headphones. The ranges are the ones RØDE's own app shows (the gate's hysteresis in percent,
hold and release from 50 ms to 2 s). On a real PodMic USB they are read from the microphone and a
profile changes them all, `processing.mode` too (on the microphone that is two settings, which Norse
Voice writes together). Mute is never written.

Any value rejected by the device or RustGuard is skipped and reported, never forced. If a setting
cannot be read when you save (for example a transmitter in its case), the profile keeps the value
it had before, or leaves the setting out, and the device shows as edited. If only some of a profile's
settings could be applied, the device shows as edited too; if none could, applying fails and the
device keeps its settings. `norse-voice-ctl apply` prints how many settings are now as in the profile.

Norse Voice writes to a real device at most five times a second, whichever client asks (app, tray,
command line or assistant). Quick changes to one setting, such as dragging a slider, are collected:
the last value is written about 0.2 s after the last move, so only the newest value of a setting you
are dragging is sent. Simulated devices are not limited.

**Default profile** per device model is stored in `$XDG_CONFIG_HOME/norse-voice/config.toml`
(optional). A default profile is applied by itself only to **simulated** devices. Nothing is written
to a real device when it connects: apply the profile yourself (**Profiles → Apply**, or
`norse-voice-ctl apply`). The file is read on each connect, so edits take effect without restarting
the service:

```toml
[default-profile]
"podmic-usb" = "Podcast voice"
"wireless-micro" = "Interview"
```

Unknown keys are ignored. Set the default from **Profiles → Set as default** or via
`norse-voice-ctl default <device> <profile>`.

**Deleting a profile:** select it in **Profiles**, click **Delete…**, and confirm (or run
`norse-voice-ctl delete <profile>`). Only the local TOML file is removed; if it was the model
default, that entry is cleared from `config.toml`.

## 7. Settings: Look, Processing, and Models

### Colour Packs and Canvas Opacity

Under **Settings** (arranged in a single centered column up to 560 px wide):

* **Colour pack**: **Seidr** (violet, default), **Frost** (cyan), **Navy** (deep blue), and **Rose**
  (plum and rose).
* **Canvas opacity**: background transparency down to 50%. Cards always remain opaque. Saved in
  `$XDG_CONFIG_HOME/norse-voice/look.toml`:

```toml
pack = "seidr"
canvas_opacity = 0.86
```

Background blur behind the transparent canvas is handled by your desktop compositor (Hyprland and KDE
Plasma support it; GNOME does not). See `docs/hyprland.md` for compositor rules.

### Processing (GPU)

Under **Settings → Processing** (requires `norse-voiced`):

* **Use GPU**: switch between **Auto** and **Off**. Transcription can use Vulkan when a supported
  GPU has enough free memory; live voice processing and **Enhance** run on the CPU. **Transcription
  device** shows the GPU that transcription may use: **Available** means a GPU may be used, not that
  a job runs on it.
* **Active device**: displays a badge with the active GPU name or **CPU**. When GPU processing is
  unavailable, the reason is shown underneath.
* **Detected GPUs**: lists each detected GPU with its name, backend badge (**Vulkan**, **CUDA**, or
  **CPU**), an **In use** badge when active, and VRAM (`<total> VRAM (<free> free)`). Before the
  first processing job starts, it notes that GPUs are probed automatically.
* **Safety breaker recovery**: if the GPU safety breaker (`gpu.compute`) trips after repeated
  errors, a warning banner (*"The GPU safety breaker tripped after repeated errors."*) appears with
  a **Try GPU again** button.

### Models and Downloads

Under **Settings → Models** (requires `norse-voiced`), Norse Voice manages a fixed catalog of local
models (DeepFilterNet3 for **Enhance**, and Whisper / NB-Whisper models for **Speech**). The network
is used only to fetch a model you choose:

* **Model list:** displays the storage directory (shown from your home folder, `~/…`) and free disk space, and for each model its name,
  kind (**Enhance** or **Speech**), size and SPDX licence, and verification status (**Downloaded ·
  Verified**, **Downloaded · Unverified**, **Partial**, **Corrupt**, or **Not downloaded**).
* **Consent before downloading:** clicking **Download…** (or **Resume…** for partial files,
  **Download again…** if corrupt) opens an explicit confirmation prompt stating the model name,
  size, licence, and source host with **Confirm download** and **Cancel**.
* **Progress and cancelling:** active downloads show a progress bar, percentage, transferred bytes,
  transfer rate, estimated time remaining, and **Cancel** (cancelling keeps partial data so
  **Resume…** can continue later).
* **Importing local files:** click **Import model file…** to open the built-in file browser and
  import a model file already on disk (matched and SHA-256 verified against the fixed catalog).
* **Verifying and deleting:** click **Verify** to re-check a file's SHA-256 checksum, or **Delete**
  to remove it from disk and see how much space was freed.
* **Assistant downloads:** if an assistant starts a model download over MCP, a highlighted banner at
  the top of the card (and on the model row) reads **The assistant is downloading …** with live
  progress and a **Cancel** button.

### Updates

**Settings → Updates** shows your version. **Check for updates** asks GitHub for the newest one, and
**Download and install** fetches the package for your system, checks its signature, asks for your
password and installs it with your package manager. Then press **Restart Norse Voice**. Installing
and restarting are refused while a recording is open.

The first time you open the app it asks whether it may look for new versions by itself, at most once
a day. Until you say yes, nothing is asked of GitHub unless you press the button. A new version shows
as a small dot on the **Settings** tab and one line in the tray menu.

A copy built from source, from the `.tar.xz` or on a system with a read-only `/usr` only gets the
release's address. What is sent, how the check is made safe and what the messages mean:
[UPDATES.md](UPDATES.md).

## 8. Tray and Mini Window

`norse-voice --tray` shows only the StatusNotifierItem tray icon and keeps working when the main
window is closed. Its menu shows the device and current profile, **Mute**, **Gain +3 dB** and
**Gain −3 dB**, profile selection, **Mini window**, and **Open Voice**. Scrolling over the tray
icon changes gain in 1 dB steps.

The tray menu also has **Make the mix available to other programs** (the Norse Voice Mix switch,
see Section 13).

`norse-voice --mini` opens the compact mini window (360×148, opaque, mute and gain). Its window
title is `Voice mini`, which window rules in `docs/hyprland.md` match. Both `--tray` and
`--mini` wait for `norse-voiced` and connect automatically when it starts.

**Connection notifications:** the tray shows a desktop notification via
`org.freedesktop.Notifications` when a supported microphone is plugged in or out (`PodMic USB
connected` / `PodMic USB disconnected`) and when a transmitter of the Wireless Micro comes or goes
(`TX1 connected` / `TX1 disconnected`). It does so also while its icon is hidden, before the first
microphone is there. There is no message for what is already connected when the tray or the service
starts. It waits 2 seconds before reporting a disconnect, so a quick replug (also into another port)
says nothing, and shows at most one notification per microphone or transmitter every 10 seconds.
Plugging in the receiver gives one message: its transmitters are quiet for the first 5 seconds, and
when the receiver is unplugged. Enabled by default; toggle it in **Settings → Tray** (**Show a
message when a microphone or transmitter connects or disconnects**) or in the tray menu. Stored in
`$XDG_CONFIG_HOME/norse-voice/app.toml` (`transmitter_messages = true|false`, for both). If no
notification daemon is running, Settings suggests installing `mako` or `swaync`.

## 9. Command Line

`norse-voice-ctl` talks to `norse-voiced`. Get device IDs from `devices`.

```sh
norse-voice-ctl devices                       # list devices
norse-voice-ctl state sim-podmic-usb          # all settings
norse-voice-ctl get sim-podmic-usb input.gain
norse-voice-ctl set sim-podmic-usb input.gain 40
norse-voice-ctl set sim-podmic-usb processing.mode Advanced
norse-voice-ctl profiles
norse-voice-ctl save sim-podmic-usb "Evening talk"
norse-voice-ctl apply sim-podmic-usb "Evening talk"
norse-voice-ctl default sim-podmic-usb "Evening talk"  # set model default
norse-voice-ctl default podmic-usb --none              # clear model default
norse-voice-ctl delete "Evening talk"                  # delete profile file
norse-voice-ctl watch                         # stream changes (Ctrl+C to stop)
norse-voice-ctl voice-mix on                  # Norse Voice Mix for OBS, Discord, Audacity (section 13)
norse-voice-ctl kept <device>                 # NT-USB+: the settings Norse Voice keeps, any conflict
norse-voice-ctl resolve-settings <device> use-mine         # conflict: put your settings back
norse-voice-ctl resolve-settings <device> keep-microphone  # conflict: keep the microphone's
norse-voice-ctl update check                  # is there a newer version? (one request to GitHub)
norse-voice-ctl update install                # download, check, ask for the password, install
norse-voice-ctl --json devices                # machine-readable, one JSON value per line
```

Every write reads the value back from the service and prints it. `--socket <path>` targets a custom
socket. Exit codes: `1` = request failed, `2` = CLI usage error.

## 10. MCP

`norse-voice-mcp` lets an assistant control Norse Voice under the same safety rules, plus extra
guardrails for assistants: at most 6 dB per gain call, at most 5 writes per second, only writable
settings, no device changes while a recording is running, and it can never overwrite an existing user profile. Register it in Claude Code:

```sh
claude mcp add norse-voice -- norse-voice-mcp
```

`norse-voiced` must be running. See `docs/mcp.md` for the full tool reference.

## 11. Recording Studio

Press `Ctrl+2` or click the **Recording studio** tab. The Recording Studio is a voice-focused room
for narration, YouTube voice-over, podcasts, and voice acting — laid out top to bottom as **Mixer
(or Prompter) on top, Tracks in the middle, Lines beside the tracks, and Transport at the bottom**,
with no musical grids, MIDI, or bars/beats.

### Layout and Window Sizes

* Drag the horizontal divider (with its centered grip pill) between the top band (**Mixer** or
  **Prompter**) and **Tracks** to resize them. Double-click the divider (or focus it and press
  `Enter`, `Space`, or `Home`) to fit the mixer to its content height (or reset the prompter height),
  and use `Up`/`Down` arrow keys (`Shift+Up`/`Shift+Down` for larger steps) to resize from the
  keyboard. Dragging the mixer far enough up folds it to a single meter line; click **Fold** or
  **Open mixer** in the header to toggle manually.
* **Simple** (`232` px default) and **Advanced** (content-measured up to 60% of window height,
  while **Tracks** always keep at least `120` px) remember their mixer heights independently across
  sessions in `$XDG_CONFIG_HOME/norse-voice/config.toml` (`simple_mixer_height`,
  `advanced_mixer_height`, and `track_row_height`).
* The tracks always keep room for one whole track. In a low window the transcript gets smaller
  first, then the teleprompter or the mixer; in **Advanced** the meters get shorter. If you open
  **Transcript** and there is no room below the tracks, the transcript takes their place; press
  **Transcript** again to bring the tracks back.
* In wide windows (1600 px and wider), the **Lines** panel sits beside the tracks whenever a script
  or line takes exist. In compact or medium windows, click **Lines** in the tracks header to open it
  as a drawer.
* In compact windows (<900×600), the mixer stays folded to a meter line (use **Open mixer** to open
  strips as an overlay). Transport buttons (**Record**, **Pause**, **Stop**, **Play**, **Marker**,
  and **Mistake**) become icon-only with tooltips and accessible names while **Pre-roll** and
  **Pick up** keep their text labels, and a **Tracks | Transcript** switch in the header swaps
  between full-height **Tracks** (shown by default, remembered for the session) and **Transcript**
  instead of splitting vertical space. When a script is loaded, the prompter can take the tracks'
  place: choose **Prompter** in the switch at the top of the prompter; **Tracks** brings them back.

### Sources and Hardware DSP

The Recording Studio works with **any** microphone PipeWire sees (other USB mics, audio interfaces,
built-in mics, or headsets), not only devices with a native Norse Voice driver. Sources are
addressed by device ID or PipeWire node (`pw:<node.name>`).

* **Wireless Micro:** in **Split** mode, TX1 and TX2 record to separate tracks (`TX1 (left)` and
  `TX2 (right)`), and each has its own mixer strip with its own voice preset, A/B, fader and mute. In **Merged** mode the receiver sends the same sound on both channels, so Norse
  Voice treats it as **one voice**: the strip and its voice preset shape both, and the mix holds the
  voice once. The tracks `TX1` and `TX2` are still both recorded, and hold the same sound. You can
  switch between the two modes while recording. When you first go to **Split**, both strips start
  as the merged one was.
* **Other microphones:** any microphone gets one strip with every software block and voice preset. If
  it has two or more channels (many USB and built-in microphones do), the strip shapes all of them
  and the mix holds their average, so the voice is not twice as loud. The separate track holds the
  first channel.
* **PodMic USB (hardware DSP lock):** PodMic USB runs its high-pass filter, noise gate, compressor,
  and tone inside the microphone itself (configured via profiles on the **Device** tab). In the
  Studio mixer, its strip shows **In the mic** — Norse Voice leaves its sound untouched and applies
  only the final **Mix limiter** (−1.0 dB) on the mix bus.
* Norse Voice never changes your desktop's default microphone or system input volume.

### Microphone Test

Click **Test mic** in the mixer header (press `Esc` or **Close** to dismiss) to open the **Microphone
test** sheet over the tracks:

* **Source:** lists all available PipeWire microphones and known devices. Click **Look again** to
  rescan. Testing never changes your system default microphone or volume.
* **Level:** real-time per-channel meters aiming for **−18 dBFS** while speaking normally, with
  peak, RMS, short-term LUFS, true peak (dBTP), a `CLIP` indicator, and a plain verdict (*No speech
  yet*, *Too low*, *Good*, *Too hot*, or *Clipping*) with advice.
* **Listening:** switch between **Off**, **Direct**, and **Processed, low delay** (which leaves out
  stages that add latency while keeping them in the recording). When real-time scheduling is
  available, toggle **Lower delay** (**128 samples instead of 256**). Outputs that may be speakers
  show a warning and require checking **I am wearing headphones**; Bluetooth outputs report their
  added latency (150–300 ms). If automatic howl/feedback protection triggers (*"Listening stopped:
  it sounded like feedback."*), click **Reset feedback** to re-enable monitoring. If your USB
  microphone's own **Direct monitoring** is enabled on the **Device** tab at the same time as
  **Listening** (**Direct** or **Processed, low delay**), your voice reaches your headphones twice a
  few milliseconds apart, causing a subtle metallic echo — turn off **Direct monitoring** on the
  **Device** tab or set **Listening** to **Off** (Norse Voice warns when both are active, and
  automatically mutes live listening during take playback).
* **Delay:** reports **Processing** latency, **Buffer** (samples and ms), **Real-time priority**
  (**Yes** or **No: audio may crackle under load**), and **You hear yourself** latency. Click
  **Measure delay** and hold your headphones to the microphone to play a short sweep and measure
  **Mouth to ear** latency in ms (along with sample rate/quantum, confidence %, and peak SNR).

### Recording, Pause, Markers, and Assistant Requests

Recordings stream continuously to `$XDG_MUSIC_DIR/Norse Voice/` with **raw per-source tracks**
(24-bit WAV/BWF) and the **finished mix** (32-bit float WAV), switching to RF64 automatically above
4 GB. A `take.toml` journal synced every 2 seconds plus a remaining-disk-time readout in the
transport (`Disk … left`, warning under 1 hour, critical under 10 minutes) protect against power loss
or crashes.

If the disk is busy with something else, recording waits for it: up to ten seconds of sound is kept
in memory, and nothing is lost. If it takes longer than that, the sound that does not fit is lost.
Norse Voice then writes silence of the same length, so every track and the mix keep their place in
time, puts a **Sound lost** marker where it happened, and says how much was lost in a red-edged row
above the transport until you click **Dismiss**. `norse-voice-ctl studio status` and `studio stop`
say it too, and the marker is in the take's `take.toml` with `kind = "dropout"`.

* **Time display:** when nothing records or plays, the transport shows the playhead, followed by
  the take's length (`00:12:14.5 / 40:50`). The Tracks clock is labelled **Playhead**. Lengths read
  `m:ss` (`h:mm:ss` from an hour); selections, chapters and cut edges read to the millisecond
  (`12:31.200`). A selection also shows its length in a chip on the first track.
* **Record (`R`)**: starts a new take. Toggle **Count-in 3 s** in the transport bar to show a
  large **3, 2, 1** over the tracks first. During the count-in the time field shows **COUNT-IN**
  and the seconds left. The clock and the ruler count from when it is over. The
  count-in is recorded too and then cut away, so an
  early start is never lost: if you spoke during it, the transport asks **You started early. Keep
  it?** after **Stop**. **Keep** brings the count-in back; **Dismiss** leaves it cut (you can still
  restore it at its seam).
* **Pause / Resume (`P`)**: toggles pause. **Pause** appears in the transport only while a take is
  open; when nothing is recorded the transport shows **Record**, **Stop** and **Play**. While paused, nothing is written to disk while meters
  stay live, and a warning-accented row above the transport shows who paused (**Paused by you**,
  **Paused automatically**, or **Paused by the assistant**), how long it has been paused, and three
  ways to continue:
  * **Resume here**: continues writing in the same take from the pause point.
  * **Pre-roll** (`Shift+P`, **Resume with pre-roll**): plays the last 2 seconds in your headphones before
    resuming at the pause point.
  * **Pick up** (**Pick up from last marker** / **Pick up from line start**): jumps back
    to the start of the current script line, or the last marker before the pause point, plays 2 s pre-roll, and records a fresh attempt while
    non-destructively cutting the replaced stretch as a retake. `Backspace` does the same at once,
    without the pre-roll, also while recording.
* **Stop (`S`)**: stops and finalizes the take (during the count-in
  too: the take is kept, with all of it cut). Afterwards,
  **Continue this take** lets you append more recording to the same take later (even days later). It is
  offered for the take shown in the tracks whenever nothing is being recorded, also after a
  restart; in a small window it is in the take menu.
  The time beside it is then the take's length as the tracks show it (in **Edited** without what is
  cut). When stopped (or when playback is running), **Stop** stops playback and returns to where
  playback started. Opening another take stops playback too.
* **Play / Pause (`Space`)**: shown in the transport bar whenever a take is not actively recording
  or paused for recording (hidden while recording). Click **Play** to play the active selection
  when one exists, or from the playhead otherwise; while playing, it becomes **Pause** to pause at
  the current position and resume from there. Pressing `Space` plays or pauses when idle unless a
  focused control (such as a button or slider) owns `Space`.
* **Compact transport (<900×600):** **Record**, **Pause**, **Stop**, **Play**, **Marker**, and
  **Mistake** show icons only with tooltips and accessible names, while **Pre-roll** and **Pick up**
  on the **Paused** row keep their text labels.
* **Markers**: click **Marker** (`M`) or **Mistake** while recording or paused; on a stopped take `M`
  puts a marker at the playhead. `Backspace` while recording goes back to the last marker or line
  start and records again from there (see **Pick up**); when there is none, it marks a mistake and
  the recording goes on.
* **Automatic pauses:** the **Auto-pause** button next to **Count-in** opens three rules that pause a
  take by itself. The switches show what the service has now.
  * **Before sleep (always on):** while recording, `norse-voiced` holds a `delay` inhibitor with
    `org.freedesktop.login1` and pauses cleanly if the system prepares to sleep.
  * **Transmitter dropout:** with a single Wireless Micro receiver and one active transmitter,
    recording pauses automatically on dropout and drops a marker; with multiple sources/transmitters,
    it drops a marker and mutes only that track.
  * **Long silence:** pauses after 10–300 seconds with nothing heard (30 s when you switch it on). It
    is off by default.
  * **End of script:** pauses when the prompter reaches the last line. It is switched on when you load
    a script.
  * **TX dropout:** pauses when a wireless transmitter drops out. It is on by default.
  * You can also change them with `norse-voice-ctl studio auto-pause` (see below); rules you do not
    mention stay as they are. The assistant cannot change them.
  * An automatic pause never resumes on its own; you must confirm continuation.
* **Other tabs:** while a take is recording or paused, a **REC** or **PAUSED** pill with the time
  shows at the right of the header on every other tab. Click it to go to the Recording studio.
* **Assistant / CLI requests:** if an assistant (`norse-voice-mcp`) or CLI asks to start,
  resume, or continue a take, a row appears above the transport showing what it asked for and a
  countdown timer with **Allow** and **Decline**. Recording never starts without your explicit
  confirmation. Requests you make yourself with `norse-voice-ctl studio` are your own and are not
  shown as assistant requests.

### Channel Strips and Voice Mixer

In the **Mixer** region, toggle **Simple | Advanced** in the header:

* **Fixed DSP chain:** `Trim` → `High-pass` (with **Pop guard**) → `Noise reduction` → `Gate` →
  `Compressor` → `De-esser` → `Voice EQ` (**Warmth**, **Mud cut**, **Presence**, **Air**) →
  **Body** → **Shine** → Channel Fader (`M` Mute / `S` Solo) → Mix bus and **Mix limiter**
  (−1.0 dB).
* **Advanced chain pages in whole cards:** a card is never cut in half and there are no scrollbars.
  A `+3 ›` chip at the end shows the next page and a `‹` chip takes you back; the mouse wheel also
  moves one card at a time. **Trim** is a row in the **High-pass** card. The chain uses one row
  unless the mixer is tall enough for two (drag the divider down). In a low mixer a card shows its
  title, switch and first values and says "Make the mixer taller to edit"; **Voice EQ** keeps its
  curve.
* **Mix limiter:** the **Limit at …** switch and its ceiling apply to the recorded mix (`Mix.wav`)
  as well as to what you hear. It is on at −1 dB by default, and a voice preset's loudness target
  sets the ceiling (*Audiobook*: −3.5 dB). Switched off, `Mix.wav` is not limited (it can go over
  0 dBFS); listening keeps a safety limiter.
* **Mix strip:** while a take with a Mix track records, the **Mix** strip shows the mix exactly as
  it is written to `Mix.wav`, including pan, the soundboard and the mix limiter. It shows the
  take's integrated loudness so far (for example "Take −16.2 LUFS"), and its gain reduction is that
  of the limiter on `Mix.wav`. At other times it shows the short-term loudness marked "Estimated":
  it is worked out from the loudest channel and the faders, and is measured only while a take with
  a Mix track records.
* **Soundboard strip:** when the mixer is wide enough, a **Soundboard** strip follows **Mix**. Its
  fader sets the level of the whole soundboard and `M` mutes it; this is the same level as on the
  **Soundboard** tab. It takes its room from the settings pane first and then from the channel
  strips, so **Compare** stays written out; only in a narrow mixer does it shrink to **C**.
* **Delay:** every recorded channel comes out the same time late (the longest the chain can take,
  whatever is switched on), so channels line up in the mix. **Processed, low delay** listening is not
  delayed by it.
* **If a stage fails:** if a processing stage fails in the audio engine (for example, its output is
  no longer a number), the engine switches it off at once and the rest of the chain keeps working.
  The mixer shows the stage as off, as one undoable step, and a warning says what happened. Turn it
  on again, or use **Undo**, to try again. **Trim** cannot be switched off; if it fails you only get
  the warning.
* **Faders, pan, mute and solo** shape the recorded **Mix** (and the master fader the whole mix,
  before the limiter). Every microphone's own track is always recorded as it is, so a fader that was
  wrong never costs you the recording. While recording, the transport says **Not in the mix: …** when
  a channel is muted or another one is soloed. They do not change live listening.
* **Simple**: uses a compact `232` px default height (remembered separately from **Advanced**) and
  shows the voice preset picker, easy tone/character sliders (each row shows the name, a slider of at
  most 180 px and, faint at the right, the value), fader, peak and
  gain-reduction meters (hover a meter to read its loudness target), `M` / `S`, and custom preset
  actions (**Save as…**, **Duplicate…**, **Rename…**, **Delete** with brief undo).
* **Advanced**: expands automatically to fit its stage cards (up to 60% of the window height while
  **Tracks** keep at least `120` px, remembered independently across sessions), showing every stage
  with full non-truncated titles, exact numeric values, per-stage gain reduction, an **A / B**
  comparison toggle with **Copy A to B** / **Copy B to A**, and the interactive Voice EQ table and
  frequency-response curve. When vertical space allows, overflowing stage cards wrap into
  equal-height rows; otherwise they stay on one horizontal row with soft edge fades and a dedicated
  thin scrollbar below the cards that never covers any control. Calculated chain latency (`Adds … ms
  when you listen to the mix`) is shown in the pane footer and in the **Listen** tooltip without
  pushing the cards.
* **Eight built-in voice presets:** *Natural*, *Radio*, *Podcast host*, *Podcast guest*,
  *Audiobook*, *YouTube narration*, *Voice-over*, and *Noisy room* (plus *Off*). Each sets the
  chain and loudness target. *Natural* is a 70 Hz high-pass and a gentle 1.5:1 compressor, not "no
  processing". Both **A** and **B** slots are kept in the audio engine, so switching to **B** always
  plays B's settings.
* **Compare & Listen:** hold (or click when latched) **Compare** (shown as **C** on narrow
  strips) on software-processed input strips to hear the channel without its processing. **Compare**
  and **Listen** are heard only while **Test mic** is set to **Processed, low delay**; with listening
  off or on **Direct** they are greyed out and the tip says why (the Compare key does nothing then).
  In
  **Advanced** mode, click **Listen** on *Pop guard* or *De-esser* (the low-delay path has no noise
  reduction, so *Noise reduction* has no **Listen**; placed on
  its own sub-header row below the stage title, with calculated chain latency shown in its tooltip
  and the footer) to hear only what that stage removes for 30 seconds. Neither affects what is
  written to disk. If **Direct monitoring** is active on the **Device** tab while **Listening**
  (**Direct** or **Processed, low delay**) is enabled, the strip warns that you will hear yourself
  twice — turn off one of them; live listening also mutes automatically during take playback.
* **Assistant badges & recording lock:** when an assistant changes a strip over MCP, an **Assistant**
  badge appears on the strip for 10 seconds (click it to undo if it is still the latest mixer
  change). When a recording is active or the lock is already enabled, a compact **Assistant while
  recording** toggle badge appears in the mixer footer to allow or block assistant mixer changes
  during a take; you can always adjust the mixer yourself.

### Timeline and Non-Destructive Editing

Raw recording files are never modified. All cuts, parts, and undo steps are stored in `edits.toml`
per take.

The service keeps waveform overviews in memory (up to 128 MB), so zooming and scrolling never
re-read the peak files. For older takes, or takes recovered after a crash, the overview is rebuilt
once in the background; the waveform appears as soon as it is ready. Continuing a take keeps its
overview and only re-reads the last few minutes of audio, so recording resumes at once.

Waveforms load in the background: zooming and scrolling never wait for them. Until the detail
arrives, a coarser or finer version stands in, and the chunks just outside the view are fetched
ahead while you scroll or play. If a take's overview is being rebuilt (after a crash or for an
older take), the track says "Building overview…" and the waveform appears by itself when the
service has it.

The **Tracks** heading has **Transcript**, **Lines**, **Clean up** and **Export**. Click the take's
name (for example "Episode 13 ▾") for **Takes…**, **Rename…**, **Continue this take** and **Delete
take…**. **Rename…** gives a stopped take a new name (1–120 characters); only the name shown in Norse
Voice changes, and the folder and its files keep their names (CLI: `norse-voice-ctl studio rename
<take> <name>`; MCP: `rename_take`). The drawers (**Clean up**, **Takes**, **History**, **Chapters**)
open on the right of the tracks, under the toolbar, so **Export** and the button that opened them
stay visible. Close a drawer with its ✕ or `Esc`.

#### Pad Row and Soundboard Sounds on the Timeline

* **Pad row:** press **Pads** in the tracks toolbar, or `Ctrl+B`, to show the soundboard's pads in a
  row right above the transport. The row shows the bank you have chosen: click a bank number to
  switch, click a pad to play it (each pad shows its key), and **Stop all** stops every pad with a
  short fade. A playing pad shows its progress along the bottom. The row takes its height from the
  tracks, never from the mixer, and always leaves one whole track; in a very small window there is
  no room for it, and the **Pads** button says so. With no sounds yet, the row says so and **Open
  Soundboard tab** takes you to the **Soundboard** tab (the same as `Ctrl+3`). The row remembers
  whether it is shown.
* **Blocks on the Soundboard track:** when a take has a **Soundboard** track, every sound played
  during the take shows on it as a small named block from where it started to where it ended. Hover
  a block to see the sound, who played it (you or the assistant) and when. Soundboard markers are
  drawn in the accent colour so they stand out from pause markers.
* **Removing a sound you played by mistake:** right-click its block on the Soundboard track and
  choose **Remove from mix…**, then **Remove**. Norse Voice makes a new version of the mix without
  that sound in the background (the track shows *Changing the mix… %* while it works) and uses it
  for playback and for the **Edited** and **Enhanced** exports. `Mix.wav` and `Soundboard.wav` are
  never changed, and the **Original** export is still the recording as it was. The block stays on
  the track, faint and struck through; right-click it and choose **Restore to mix** to put the
  sound back, or **Undo mix change** to go back to the mix before your last Remove or Restore.
  * *How it works:* while you record, the soundboard is added to the mix before the mix fader and
    limiter, and the same sound is also saved alone in `Soundboard.wav`. Removing a hit subtracts
    that saved sound from the mix, in the hit's own stretch only (up to 0.1 s after it stopped,
    never into the next sound), at the level it was mixed at. Your voices are not mixed again, so
    their faders, pan, mute and Merged/Split settings stay exactly as you recorded them.
  * *What it cannot do perfectly:* where the mix was close to full scale, the limiter may have
    turned it down while the sound played, and a faint trace can remain. A sound that played at
    the same moment as the removed one is taken out of that stretch too, because `Soundboard.wav`
    holds all pads together. The note after the job tells you when either happened. If the mix
    has an **Enhance** version, it is not used while sounds are removed (it was made with them);
    run Enhance again to get one without them.
  * You need a take with a Soundboard track. Removing waits while the take is being recorded.
    From a terminal: `norse-voice-ctl studio hit list|remove|restore|undo <take> [<n>...]`; the
    assistant uses `remove_soundboard_hit` and `restore_soundboard_hit`.

#### Removing what you don't want

* **Selecting and cutting a stretch:** when nothing is selected, the timeline bar prompts
  *"Drag across the tracks to select. Delete cuts it."* Dragging across the tracks selects a range,
  shows its duration in the bar (`Selected …`), and enables **Cut** (with `Delete` / `Ctrl+X` in
  its tooltip; `Backspace` does the same when no take is open). The stretch disappears from the
  tracks at once, the playhead stands at the seam, and the bar says what was cut with an **Undo**
  (`Cut 1.2 s · Undo`). If nothing could be cut, the bar says why in the warning colour and your
  selection stays. Right-clicking the selection opens a menu with **Cut**, **Silence on this track**,
  **Play selection**, and **Export selection**.
* **Trimming from the playhead:** **Cut before playhead** (`Ctrl+[`) and **Cut after playhead**
  (`Ctrl+]`) remove everything before or after the playhead across all tracks in one undoable step
  (shown with `Undo` in the bar), without modifying raw take files on disk.
* **Deleting a whole take:** choose **Delete take…** (in the take menu, or on every take in the **Takes** drawer)
  to inspect the take's name, length, and disk size and move the whole take folder to the
  freedesktop Trash, showing **`Moved to Trash · Undo`** in the transport bar. If the filesystem has
  no Trash, the dialog explains why and offers **Delete permanently** only behind an explicit
  confirmation checkbox. Deletion is refused while recording, playing back, or exporting that take,
  can also be run via `norse-voice-ctl studio delete-take <take> --yes`, and is never available to
  the assistant over MCP.

#### New recording and Clear…

The Tracks heading has two buttons for starting over, next to the take's name and its menu.

* **New recording** (`Ctrl+N`, a **+** in compact windows): when a take is open, a small dialog asks
  what should happen to it. **Keep "<name>"** keeps it, and you can give it a better name right there
  (the same rename as in the take menu: only the name changes, not the folder). **Delete it** moves
  it to the Trash, with **`Moved to Trash · Undo`** in the transport, exactly like **Delete take…**.
  **Cancel** (or `Esc`) leaves everything as it was. Afterwards the studio is empty and ready for
  **Record**: the script and the teleprompter stay as they are, and nothing is created on disk until
  you press Record. The kept take is under **Takes…** (in the heading while the studio is empty).
  New recording is off while a take is recording or paused; stop first.
* **Clear…** opens a menu, each item with a line that says what it does, or why it is grey:
  **Clear selection** (drag across the tracks first), **Clear before playhead**, **Clear after
  playhead**, and **Clear everything**. Clearing is cutting: it uses the same non-destructive cuts as
  the tools above, as one undoable step. **Clear everything** cuts the whole take, so Edited is
  empty, but the take itself stays in Takes; Undo (`Ctrl+Z`), History or Original bring it back.
  Nothing is deleted from disk. Clear… is off while a take is recording or paused. To get rid of a
  whole take, use **New recording → Delete it** or **Delete take…**.
* The assistant can clear a take (`clear_take`) or cut parts of it, but it can never delete a take.

#### Split and delete like an NLE

Like the blade in DaVinci Resolve and other video editors:

* **Split at playhead** (the knife in the edit tools, `Ctrl+\`) sets a split point on every track at
  the playhead. The tracks stay in sync: all of them are split at the same time. A split point is a
  white line through the tracks. It cuts nothing by itself, is saved in the take's edit list (no
  audio file changes) and is one undoable step.
* **Blade** (`B`): while it is on, a click on the tracks sets a split point where you click. Click
  **Blade** again or press `Esc` to go back to normal clicks.
* **Pick a piece:** when a take has split points, a click on the tracks picks the piece between the
  two split points around the click (the start and end of the take count as split points). It is
  shown as a selection, and the playhead goes where you clicked. Dragging still selects any stretch.
* **Delete or Backspace** takes the picked piece (or any selection) out of every track and closes
  the gap: in **Edited** the rest moves up, together with its markers, chapters, line takes and
  soundboard blocks. One `Ctrl+Z` brings it back; another takes the split point away. Not while
  recording.
* **Ctrl+I** still starts a new export part at the playhead (the same as **Add chapter**); split
  points are not chapters and do not change what an export by chapters writes.
* The assistant has the same tools: `split_at` sets a split point, `delete_piece` deletes the piece
  around a position (ripple), and `cut` deletes any range. They follow the normal editing rules:
  one undoable step each, never while recording. From a terminal:
  `norse-voice-ctl studio split-at <take> <time>` sets a split point, and `studio cut` deletes a
  range.

* **Toolbar:** shows the take name and length, **`Listen enhanced`**, **Chapters**, **Add chapter**
  (`C`), **History** (`Ctrl+H`), **Cut** (`Delete` / `Ctrl+X`), **Cut before playhead** (`Ctrl+[`),
  **Cut after playhead** (`Ctrl+]`), **Split at playhead** (`Ctrl+\`, a split point on every
  track), **Blade** (`B`), **Play from playhead** /
  **Play selection** (`Space` / `Shift+Space`), **Original** /
  **Edited** view toggle, **Snap** toggle (hold `Alt` to drag freely), **Zoom to selection**
  (`Ctrl+E`), **−** and **+** next to **⇕**
  (track height, `64`–`160` px, hidden in compact windows), **Zoom out** (`Ctrl+-`),
  **Zoom in** (`Ctrl+=`), **Zoom to fit** (`Ctrl+0`), and **Follow** (re-enables following the
  recording head after manual scrolling).
* **Edited and Original:** a take opens in **Edited**: what you cut is gone, and a thin line with a
  small notch (a seam) marks where. Click a seam to bring the cut back. **Original** shows the whole
  recording with cut stretches hatched. Both sides of every cut are blended over 10 ms, so cuts do
  not click.
* **Cutting precisely:** zoom in until you see single waves (`Ctrl`+wheel around the pointer, or
  `Ctrl+E` to fill the view with the selection). The ruler shows the exact time at the pointer, and
  the length while you drag. With **Snap** on, the end of a selection or a cut edge goes to markers,
  parts and other cuts, and otherwise to the quiet spot right next to it (at most 8 points and
  0.25 s away); hold `Alt` to place it freely.
* **Navigating, scrubbing, and zooming:** drag the scrollbar under the tracks to move
  along the take, or drag the frame in **Whole take** at the top (click to jump there). Click the
  ruler to move the playhead, or drag along the ruler to scrub audio in 40 ms varispeed slices; near
  either end of the ruler the timeline scrolls on.
  `Ctrl`+wheel or pinch zooms around the pointer down to 10 ms across the view (`Ctrl+E` zooms to
  the selection); `Shift`+wheel or horizontal swipe scrolls in time; `J` / `L` shuttle playback
  backward/forward at `±1×`, `±2×`, or `±4×`, and `K` stops (hold `K` with `J` or `L` to jog at
  `±0.25×`). Use `Left`/`Right` (`1 s`), `Shift+Left`/`Shift+Right` (`10 s`), `,`/`.` (`10 ms`, moves the playhead),
  `Alt+Left`/`Alt+Right` (markers), `Ctrl+Left`/`Ctrl+Right` (script lines), `Page Up`/`Page Down`,
  and `Home`/`End` to move the playhead. Tracks use a fixed default row height (`96` px, zoomable
  `64`–`160` px via **−** and **+** next to **⇕**, saved in `config.toml`) and scroll vertically when
  they overflow instead of stretching to fill empty space. Drag a track's bottom edge to resize it
  individually, double-click to fold to 32 px, or click **Show alone** in a track header to focus
  one track.
* **Selecting and cutting:** editing works both after **Stop** and while **Paused** (up to the
  frames recorded so far); editing is disabled only while actively recording. Drag across the lanes
  to select a time range on all tracks (so voices never drift out of sync). Hold `Ctrl` while dragging
  inside a single track to limit the selection to that track — cutting a single-track selection
  **silences** that track instead of shortening the timeline. Press `Ctrl+A` to select all, `Esc` to
  clear the selection (never stops a recording).
* **Picked cut menu & edges:** click a hatched cut (**Original**) or a seam (**Edited**) to open a
  small popup with **Restore cut** and **Play around cut** (`Shift+click` on a seam plays 2 s before
  and after it). In **Original**, drag either edge of a cut (snaps unless `Alt` is held), or select
  a cut edge or selection boundary and nudge it by 10 ms with `Alt+,` and `Alt+.` (or
  `Left`/`Right` when an edge is focused). Plain `,` and `.` move the playhead, not the edge.
* **Playback:** press `Space` when idle to play from the playhead (or pause/resume) unless a
  focused control owns `Space`, and `Shift+Space` to play the selection; **Stop** in the transport
  returns the playhead to where playback started (available when paused or stopped; blocked while
  actively recording).
* **Chapters (`C`):** click **Add chapter** (or press `C`) to add a chapter boundary at the
  playhead. Named chapter bands appear along the top of the timeline ruler: click a band to jump
  the playhead to that chapter, drag a boundary divider between chapters to move it (snaps unless
  `Alt` is held), or double-click a band to open the **Chapters** drawer and rename it. Click
  **Chapters** in the toolbar to open the **Chapters** drawer (**Add at playhead**, jump to any
  chapter, **Rename** with **Save** / **Cancel**, **Move to playhead**, and **Delete**). All
  chapter edits are non-destructive and undoable/redoable in **Edit history**.
* **Edit history (`Ctrl+H`):** opens the **Edit history** drawer over the right side of the tracks,
  storing up to 500 undoable steps tagged with **You**, **Assistant**, or the Clean up tool name
  (plus **Now**, **Undone**, **Reverted**, and **Before any edits**). Click any step to jump to
  it, or click **Revert** on an applied assistant step to undo all assistant edits from that step
  onward in one new step while keeping your own edits. `Ctrl+Z` (undo) and `Ctrl+Shift+Z` /
  `Ctrl+Y` (redo) automatically target whichever region you used most recently (**Mixer** or
  **Tracks**).

### Transcription and Text-Based Cutting

When a take is open (and neither **Microphone test** nor **Clean up** is open), **Transcript**
appears below the tracks in medium and wide windows (use **Transcript** in the header to show or
hide it). In compact windows (<900×600), use the **Tracks | Transcript** switch in the region
header to swap between **Tracks** (default) and **Transcript** at full height (remembered for the
session):

* **Transcribe:** if the take has no transcript yet, click **Transcribe** to transcribe it locally on
  your computer (uses Vulkan GPU if available and enabled under **Settings → Processing**, otherwise
  CPU). While running, a progress bar (`Transcribing…`), status note, and **Cancel transcription**
  button are shown (or `"Waiting for the recording to finish"` if queued).
* **Navigating & selecting:** click any word to move the timeline playhead to that word;
  `Shift+click` selects a range of words and mirrors that selection onto the timeline. During
  playback, the active word is highlighted and scrolled into view.
* **Cutting & restoring by text:** click **Strike selected** (or press `Delete` / `Backspace`, or
  right-click a word and choose **Strike word**) to cut the selected words on the timeline as **one
  undoable edit step**. Cut words appear struck through and dimmed. Select cut words and click
  **Restore selected** (or right-click → **Restore word**) to bring them back in one undo step.
* **Fillers & low confidence:** hesitation words are highlighted; click **Next filler** to jump to
  the next uncut filler word. Voiced possible-filler gaps appear inline (`gap …s`); click one to
  select it or right-click → **Strike filler gap** to cut it. Words with low confidence show a
  dotted underline.
* **Search:** type in **Search transcript** to highlight matching words and see the hit count
  (`pos/hits` or `0 hits`). Press `Enter` or click `<` / `>` (**Previous transcript match** / **Next
  transcript match**) to step through matches.

### Clean Up Drawer

Click **Clean up** in the tracks header to open the **Clean up** drawer (press `Esc` or **Close** to
dismiss). Each tool runs non-destructively in the background with a progress bar and **Cancel**:
**Find** (or **Compare** / **Check**) previews findings in a list and outlines them on the timeline
(and works while **Paused** too), **Play** / **Stop** previews 1 s before and after the selected
finding, and **Apply** writes one undoable edit step on a stopped take.

1. **Tighten pauses:** finds silences longer than **Longer than** (e.g. 700 ms) and shortens them to
   **Shorten to** (e.g. 400 ms), with **Keep breaths at the edges**. Findings can be stepped through
   with **Previous** / **Next** and skipped individually (**Skip this one** / **Keep this one**).
2. **Clean gaps between lines:** for takes read with the teleprompter. When you listen back, you
   often hear a breath before each line and the click of the key or mouse you pressed for **Next
   line**. This tool finds, at every line change, where the last word of the line ends and where
   the first word of the next line starts, and turns everything in between (breaths, key and mouse
   clicks, lip smacks) into a natural pause filled with the take's own room tone, with soft
   crossfades so nothing clicks. Set **Pause** (250 to 1500 ms, 500 ms by default): it is the time
   from one line's last word to the next line's first. Half of it is left before the first line and
   after the last. **Find** shows the result first, for example "4 gaps, 3.2 s removed", lists each
   gap and outlines it on the timeline; gaps can be skipped one by one. The tool is careful: it
   never cuts into speech, and a line change it is not sure about (speech that runs across the
   change, a line without speech, a soundboard sound in the gap) is listed as **Left as is** and
   not touched. **Apply all** makes ordinary cuts and room tone fills in **Edited** as one undo
   step; the recording files are never changed. If the take has no room tone yet, it is captured
   first from the quietest part. A take recorded without the teleprompter has no line changes, so
   the tool says so; use **Tighten pauses** there.
3. **Room tone:** captures 10 s of room sound (from your selection or the quietest part of the take;
   click **Capture room tone** to capture without editing yet) and fills cuts and silences with smooth
   50 ms crossfades instead of digital silence (**Fill cuts and silences**).
4. **Reduce breaths:** detects breaths and makes each one quieter by **Lower by** (−3 to −20 dB),
   with soft edges so there is no click. The recording does not change: each breath gets a level
   change in the take's edit list. You hear it when you play the take in the studio, and every
   export includes it. **Undo** takes it back as one step. Raw playback and exports of the raw tracks
   stay untouched. Running it again replaces the level changes it made before where they overlap,
  instead of adding to them, so two runs at −20 dB stay at −20 dB.
5. **Fix pops:** finds plosives (p-sounds) and makes each one 10 dB quieter for its short length,
   with soft edges (individual findings can be skipped). It works like **Reduce breaths**: a level
   change in the edit list, one undo step, and the recording is not changed. Running it again
   replaces its earlier changes in the same way.
6. **Match voice:** compares the tone of the current take against another reference take (**Sound
   like**) and suggests **Voice EQ** and **Trim** values (**Apply to strip**; unavailable on PodMic
   USB because its EQ lives in the mic).
7. **Mouth clicks:** finds mouth clicks and places **markers only** (**Add markers**) so you can
   inspect and fix them by hand (individual findings can be skipped).
8. **Loudness check:** measures integrated LUFS, true peak (dBTP), short-term max, LRA, RMS, and
   noise floor against platform targets (**YouTube voice**, **YouTube**, **Podcast**, **Audiobook
   (ACX)**, and **Broadcast (EBU R128)**) with pass/fail per rule.

Stretches lowered by **Reduce breaths** or **Fix pops** are drawn lower on the waveform under a
faint band. When there is room, a chip shows how much they were lowered, for example `−6 dB`.
**Undo** removes the change like any other edit. Each run is one **Undo** step, and **Undo**
brings back the run before.

#### Enhance Voice (inside Clean up)

At the bottom of the **Clean up** drawer, **Enhance voice** creates a non-destructive enhanced copy
of each voice track using the local DeepFilterNet3 model (see Section 7 → **Models and Downloads**):

* **Strength:** slider from `0 %` to `100 %` (default `70 %`) blending between the original and
  enhanced voice for live listening, auditioning, and playback/export.
* **Listen enhanced while playing** (also **`Listen enhanced`** on the timeline toolbar): auditions
  voice enhancement live during playback by streaming ~2-second lookahead chunks on the CPU into
  temporary scratch storage without writing to take files (`Mix.wav`, `take.toml`, or
  `versions.toml`). Adjusting the **Strength** slider updates the blend live while playing. If CPU
  enhancement cannot keep up, playback falls back cleanly to original audio without silence and
  shows **`Playing original`** on the timeline bar (*"Enhanced preview couldn't keep up — playing
  original"* in **Enhance voice**). Waits while recording per D17.32, and clears temporary chunks
  immediately when playback stops.
* **Keep enhanced version** (and **Enhance take**): processes all voice tracks of a stopped take
  into a permanent non-destructive **Enhanced** version (`enhanced/` and `versions.toml`) while
  keeping original recording files untouched. Shows a progress bar and **Cancel** while running (or
  `"Waiting for the recording to finish…"` if queued).
* **Preview 10 s** (switches to **Stop preview** while playing): enhances and plays a 10-second
  window around the playhead (or the active timeline selection).
* **A | B** and **Loudness-matched A/B:** toggle between **A** (Original) and **B** (Enhanced)
  during preview or after enhancing; keep **Loudness-matched A/B** checked (offered with the 10 s preview) to
  make the louder side quieter to the same integrated LUFS, so loudness differences do not skew
  comparison. **Loudness matched (X dB)** is the cut applied to the louder side, scaled with
  **Strength**; it appears once **Preview 10 s** has measured both sides. While **Listen enhanced**
  is on, changing **Strength** only changes what you hear; use **Keep enhanced version** to save it.
* **Active device line:** shows whether processing runs on CPU (and whether a ready GPU is detected)
  along with estimated seconds remaining during a job.
* **Track version:** once enhanced, each voice track (excluding `Soundboard.wav`) has an
  **Original** | **Enhanced** selector to choose which version is active for that track.

### Teleprompter and Lines Panel

Click **Show prompter** (`Ctrl+T`) to replace the mixer with the **Prompter** (on ultra-wide windows
≥2400 px with an unfolded mixer, both stand side by side).

* **Scripts:** click **Load script…** to open a `.txt` or `.md` file. Markdown headings (`#`, `##`)
  become named sections/parts in the take. Scripts are split into sentences automatically (or kept
  line-by-line when **One line per row** is enabled under **Options**). Supported cues: `[pause]` /
  `[pause 2s]`, `//` (short breath mark), and dimmed stage directions (`[note: ...]` or `>`).
* **Reading face & Options:** shows the current sentence large and centred, with the previous line
  dimmed above and upcoming lines below. During recording, words highlight progressively. Under
  **Options**, choose **Mode** (**Manual**, **Fixed speed** 90–220 wpm, or **Follow voice**, which
  tracks your spoken words on-device and learns your reading pace; when running on CPU it displays
  *"Runs on CPU, may lag."*), **Speed**, **Text size** (24–96 pt in tab), **Reduce motion**
  (disables the 120 ms fade), **One line per row**, and **Missing lines only** (skips script lines
  that already have a usable take). Status pills in the header and footer indicate **`Following`**
  or **`Lagging`** in Follow voice mode, **`Voice active`** when speech is detected, and
  **`Waiting at pause`** at `[pause]` cues.
* **Controls (for the mouse, so keys do not click in the recording):** a row of large buttons
  (44 px high) under the text, in the studio tab and in the popped-out window. From the left:
  **Previous line** and **Pause take** / **Resume take**; at the right **Retake line**, **Retake
  chapter** and the big accent **Next line**, where the pointer can rest. The buttons never move:
  one that cannot be used now is grey, and its tooltip says why. Tooltips show the key from your
  keymap (for example `Space` for **Next line** while recording). **Retake line** starts the
  current line again as a new take; **Retake chapter** reads the chapter of the current line again
  in a stopped take. In narrow windows the secondary buttons show only their icon. In Manual mode a
  small tip says that **Follow voice** turns lines without clicks; close it with the **x** (it stays
  closed until the app restarts). Under the buttons, a **Line** stepper (when paused or stopped)
  and **Start over** at the end of the script. While recording, **Previous line**
  (`Shift+Backspace`) goes back to read a line again as a new take; **Line** stepping waits until
  you pause or stop. In a script with Markdown headings, click **Use script headings** under
  **Chapters** to see them on the timeline.
* **Popped-out window (`Open in window`):** opens an opaque black window titled `Voice
  Prompter` (can be moved to a secondary monitor or teleprompter glass). Its toolbar provides
  **Text size** (24–160 pt), **Mirror horizontally** (for beam-splitter prompter glass), **Mirror
  vertically** (for upside-down monitors), **Fullscreen** (`F11`; `Esc` exits fullscreen), and
  **Back to tab**, along with live status cues (**`Following`**, **`Lagging`**, **`Voice active`**,
  and **`Waiting at pause`**). In fullscreen, the toolbar hides until you move the pointer to the
  top edge.
* **Lines panel:** lists every script line with status (**Missing**, **1 take**, **N takes** with the
  chosen take starred), filters (**All**, **Missing**, **Several takes**), and **Record missing
  lines** (switches the teleprompter into **Missing lines only** mode at the first unrecorded line;
  click **Show all lines** to return to the full script). Click any line to inspect its takes and
  **Listen** (plays kept takes in edited time and cut retakes in raw recording time), **Use this
  take** (switches the active take non-destructively in one undo step), or **Show in timeline**.
  When you stop, the attempts you read again are cut for you, and only the chosen take (the last) of
  each line stays. That is one step: **Undo** brings them back. A take from before this, or with the
  cuts undone, has a **Cut … unused takes** button here and in the **Export** dialog.

#### Retake a chapter

Not happy with one chapter of a take you read from a script with headings? Read just that chapter
again:

1. With the take stopped, click **Retake** next to the chapter in the **Chapters** drawer,
   right-click its band on the timeline ruler and choose **Retake chapter N**, or click **Retake
   chapter** in the prompter's footer (it takes the chapter of the line the prompter shows).
2. The take continues (the same take, nothing new is created), the prompter jumps to the
   chapter's first line, and the usual count-in plays (kept as a cut you can restore).
3. Read the chapter. After its last line the recording stops by itself.
4. The new reading plays in the chapter's place: on the timeline in **Edited**, when you listen,
   and in exports, also **One file per chapter**, although it was recorded at the end of the take.
   The old reading is cut (why: `chapter-retake`), in one step that **Undo** reverses.

Afterwards the prompter's footer offers **Use previous reading** (hear the chapter as it was) and
**Retake chapter N+1** (go on with the next one). A chapter read more than once shows a band per
reading on the ruler and **Reading 1 2 …** buttons in the **Chapters** drawer: click a number to
hear that reading instead, or right-click the band and choose **Use previous reading**. Each choice
is one undoable step. If you stop before the chapter's last line, the reading you had stays in use
and the new one waits under **Reading**. The audio files are never changed.

From the command line: `norse-voice-ctl studio chapters <take>` lists the chapters and their
readings, `studio retake-chapter <take> <n>` asks to read chapter `n` again (you confirm it in the
app, like `studio record`), and `studio use-reading <take> <n> <reading>` chooses a reading. An
assistant uses `request_retake_chapter` (always confirmed by you in the app) and
`choose_chapter_reading`.

### Export

Click **Export…** (`Ctrl+Shift+E`) to open the **Export** dialog:

* **Export:** **Whole take**, **One file per chapter** (based on timeline chapters, or on
  the script's headings when the take has none, naming files `<name> - 01 Intro.<ext>`), **One file
  per line** (takes recorded with the teleprompter: one small file per script line with its chosen
  take, named `<name> - 01 First words.<ext>` with the script's line number, and all with the same
  change in loudness so they fit together), or **Selection** (exports the timeline
  selection; disabled when no range is selected or the selection is completely cut in Edited mode).
  Toggle **Split at pauses** (when the take contains pauses) to write one file per segment between
  recorded pauses. Toggle **Chapter timestamps (.txt)** (when chapters exist and **Edited** is
  selected) to write `<name> - chapters.txt` with YouTube-ready timestamps (`00:00 Intro`, or
  `H:MM:SS` at 1 hour and above) that you can paste into a video description. Whole-take **Edited**
  exports also embed native chapters into **MP3** (ID3v2 `CHAP` + `CTOC`) and **M4A** (AAC via
  `ffmpeg`).
* **Clean gaps between lines:** shown for takes read with the teleprompter. When switched on, the
  export first runs **Clean gaps between lines** (with the **Pause** set in **Clean up**) on
  **Edited** as one undo step, then exports the cleaned take. It is off by default because it
  changes the timing of the take; run it in **Clean up** first to hear what it removes. It does
  nothing for **Original**.
* **Version:** three choices. **Original** is the raw recording: no edits and no **Enhance**.
  **Edited** (the default) is your edits on the raw tracks, without **Enhance**. **Enhanced** is
  your edits with the **Enhance** version of each track that has one, at the strength you set; it
  appears only once the take has been through **Enhance**. Chapters come from the edits, so they
  need **Edited** or **Enhanced**.
* **Tracks:** **Mix** or **Each track** (when exporting Whole take).
* **Quick pick:** at the top, **Standard** (the YouTube voice WAV below) or **Small file**, with the
  size each would take for the files listed, marked "about" (bitrate times length; Opus size varies a
  little). **Small file** is the *Small file: Opus for speech* preset: mono Opus at 32 kbps with the
  usual −16 LUFS speech loudness, about 240 kB a minute or 14 MB an hour. It is made for a speaking
  voice; music and noise come out thin. It works with **One file per chapter** and **One file per
  line** too. From the command line: `studio export <take> ./dir --preset small-opus-speech-32`.
* **Preset & Format:** built-in presets include *YouTube voice* (WAV 48 kHz 24-bit mono, −16 LUFS),
  *YouTube: finished audio* (−14 LUFS), *Podcast* (MP3/Opus/Vorbis), *Archive: FLAC*, *Broadcast:
  WAV EBU R128*, *Editing: WAV per track*, *Apple: ALAC*, and *Apple: AAC* (requires `ffmpeg`). You
  can also override **Format** independently (WAV 16/24/32-float, BWF 24-bit, AIFF 24-bit, CAF
  24-bit, FLAC 16/24-bit, ALAC, MP3 128/192/320 kbps, Opus 64/96 kbps, Vorbis 96/160 kbps, and AAC
  128/256 kbps with `ffmpeg`).
* **Loudness:** displays the preset's LUFS and true-peak target; normalization runs at export and
  reports measured and adjusted loudness per file. **Meets target** means the file is within the
  target's tolerance (1 LU for podcast and YouTube, and for a level you pick yourself; 0.5 LU for
  broadcast) and its peaks are under the ceiling.
* **Done:** a finished export shows a green **Export finished** card with the folder and **Show in
  folder**. **Close** is then the main button; **Export … again** exports once more.
* **Names & Folder:** type a **File name** (the take's name by default); chapters, lines, parts and
  tracks get their number or name added after it. A live file list shows what will be written, with
  a size estimate. Click **Choose folder…** (default: `Export/` inside the
  take folder) or **Save as…** (for single-file exports) using the built-in file browser. Picking a
  folder in the app also permits an assistant over MCP to export to that folder (or to a visible
  sub-folder of it). Exports started from the command line or by the assistant do not add folders.
* **No accidental overwrites:** existing files are never overwritten automatically; collisions get
  ` (2)` unless you click **Replace … file** twice to arm and confirm replacement (with **Keep
  both** to revert).
* **Finished export:** shows progress, **Cancel**, per-file loudness results, and **Show in folder**.

### Shortcuts, Key Editor, and Foot Pedals

Open **Settings → Keys → Edit keys…** to open the **Keys** dialog (stored in
`$XDG_CONFIG_HOME/norse-voice/keys.toml` with per-state conflict checking):

* **Three built-in keymaps:**
  * **Norse Voice** (default): `R` record, `P` pause/resume (`Shift+P` resume with pre-roll), `S`
    stop, `M` marker in the studio (`M` mutes the microphone on the Device, Profiles and
    Settings tabs; `Shift+M` mutes the first mixer strip), `Space` pauses when the prompter is hidden / advances line when the prompter is shown /
    plays & pauses when stopped (unless a focused control owns `Space`), `Shift+Space` plays the
    selection, `Backspace` mistake marker / retake line, `Shift+Backspace` previous line while
    recording, `J`/`K`/`L` shuttle playhead,
    `Alt+,`/`Alt+.` nudge picked cut edge or selection boundary by 10 ms, `,`/`.` nudge the playhead by 10 ms,
    `Delete`/`Ctrl+X` cut (also `Backspace` when no take is open), `Ctrl+[` cut before playhead, `Ctrl+]` cut after playhead,
    `C` add chapter at playhead, `Ctrl+I` split part, `Ctrl+\` split at playhead, `B` blade mode,
    `Ctrl+N` new recording, `Ctrl+Z` undo,
    `Ctrl+Shift+Z` / `Ctrl+Y` redo, `Ctrl+H` history, `Ctrl+T` toggle prompter, `Ctrl+B` show or
    hide the pad row, `Ctrl+E` zoom to selection, `Ctrl+Shift+E` export.
  * **Like a DAW**: `Space` stops recording and playback, `Ctrl+Space` pauses/resumes, and
    `Page Down` / `Right` advances the prompter.
  * **Numpad pads**: like Norse Voice, but the number keys `1`–`9` play pads 1–9 and `0` plays
    pad 10 (the numpad with NumLock on, and the number row). Pads 11 and 12 keep `F23`/`F24`. Pads
    13–16 have no key until you give them one; click them or run
    `norse-voice-ctl soundboard play <13..16>`. The default keymap is unchanged.
* **Tooltips:** tooltips show the keys from your own key settings, for example for **Mute**,
  **Strike selected** and **Compare**.
* **Editing & search:** press `/` to focus search, click a key chip to **Change** or **Remove**, or
  click **+** to **Add key** (supports modifiers and foot pedals). Click **Import…**, **Export…**,
  or **Reset all** (with **Undo**). Importing a keys file refuses keys the app owns (`Ctrl+1`–`Ctrl+6`,
  `Ctrl+S`, `Ctrl+T`, and `Esc` for Stop) and lists them as skipped. The **Soundboard** section of
  the list explains which pads have no key.
* **Reserved & fixed keys:** `Tab`, `Shift+Tab`, `F6`, `Shift+F6`, and `Ctrl+Q` cannot be rebound.
  `Ctrl+1`–`Ctrl+5` (tabs), `Ctrl+S` (save profile), and `Ctrl+T` (toggle prompter) are fixed app
  shortcuts. `Esc` can never be bound to **Stop recording** — it closes sheets/drawers or clears
  selections instead.
* **Foot pedals & global Wayland shortcuts:** USB foot pedals that send keyboard events (`F13`–`F35`,
  `Page Down`, `Page Up`, `Space`) bind like ordinary keys. Actions that support global triggering
  display their `norse-voice-ctl` command under their name in the key editor so you can bind them as
  desktop shortcuts in Wayland (e.g. `norse-voice-ctl studio pause`, `resume`, `stop`, `marker`,
  `retake`).

### Studio CLI (`norse-voice-ctl studio`)

```sh
norse-voice-ctl studio status
norse-voice-ctl studio record --title "Episode 13" --count-in 3000
norse-voice-ctl studio pause
norse-voice-ctl studio resume --mode here              # or --mode pick-up; optional --preroll <0..10>
norse-voice-ctl studio stop
norse-voice-ctl studio marker --label "Good take"      # or --at-ms 12500 after stopping (--edited: edited time)
norse-voice-ctl studio retake                         # optional --line <id>
norse-voice-ctl studio cut <take> 12.5 15.0 --why "cough"   # --edited: times as the timeline shows them
norse-voice-ctl studio auto-pause --silence 60 --script-end off
norse-voice-ctl studio rename <take> "New name"        # new display name, 1-120 characters
norse-voice-ctl studio hit list <take>                # soundboard sounds in the take, numbered from 1
norse-voice-ctl studio hit remove <take> 2 3           # take hits 2 and 3 out of the mix (new version)
norse-voice-ctl studio hit restore <take> 2            # put hit 2 back; `hit undo <take>` goes back one step
norse-voice-ctl studio chapters <take>                 # chapters in play order with their readings
norse-voice-ctl studio retake-chapter <take> 2         # read chapter 2 again (confirm in the app)
norse-voice-ctl studio use-reading <take> 2 1          # hear reading 1 of chapter 2 again (undoable)
norse-voice-ctl studio clean-gaps <take> --preview     # list the gaps between teleprompter lines
norse-voice-ctl studio clean-gaps <take> --pause 700   # clean them: 0.7 s pauses, one undo step
norse-voice-ctl studio undo <take> [--agent]          # --agent undoes only top assistant step
norse-voice-ctl studio history <take>
norse-voice-ctl studio export-presets
norse-voice-ctl studio export <take> ./Export --preset youtube-voice-wav --what parts --wait   # or --raw / --enhanced
norse-voice-ctl studio delete-take <take> --yes        # moves stopped take to Trash (requires --yes)
```

`studio resume --mode pick-up` goes back to the start of the current script line, or the last
marker before the pause point, and asks for confirmation in the app; it fails with a hint to add a
marker if there is nothing to go back to. `studio auto-pause [--tx-dropout on|off]
[--silence <10..300>|off] [--script-end on|off]` shows or changes when recording pauses by itself;
rules you do not mention stay. Pausing before sleep is always on.

`studio record` and `studio resume` always create a `pending` confirmation in the app rather than
recording unattended. `studio cut` accepts seconds (`12.5`), `mm:ss.mmm`, or `hh:mm:ss.mmm`. `studio cut` and
`studio marker --at-ms` count raw recording time by default; with the count-in on, that is 3 s off
from the timeline. Add `--edited` to use the time the timeline shows (cuts such as the count-in
removed). `studio export <take> ./dir/episode.mp3` names the result `episode`. Use
`--raw` on `studio export` to export the raw recording (Original), `--enhanced` to use the
**Enhance** version of each track (with your edits), and `--wait` to wait for completion.

## 12. Soundboard

Press `Ctrl+3` or click the **Soundboard** tab to trigger sound effects, jingles, stings, bleeps, or
backing audio during recordings, streams, or calls — without external tools or manual virtual
cables.

### Banks, Pads, and Play Modes

* **First run with local Test Tone:** the default bank starts empty except for one locally generated
  250 ms **Test Tone** so you can verify routing immediately. Norse Voice never bundles third-party
  sound packs or an online clip downloader.
* **Importing:** drop files or a folder on the pads, or use **Add files…** / **Add a folder…** in the
  **Add sounds** panel (shown while no pad is selected). Files fill the empty pads in order. In the
  file browser, `Ctrl+click` and `Shift+click` pick several files, and `Ctrl+A` picks all.
* **Adding many sounds:** choose **Add a folder…** (or drop a folder on the pads). Norse Voice looks
  through the folder and its sub-folders and puts each sound on a free pad of the selected bank
  (hidden files and folders are skipped; at most 256 audio files). The same sound is added only
  once, and one already on a pad is skipped. A report tells you "12 of 20 added" and why the rest
  were left out. If the bank was full, choose **Add a bank** to put the rest on a new bank (up to 8
  banks). One **Undo** takes the whole import back. The same from the command line:
  `norse-voice-ctl soundboard import <folder>`, and add `--new-banks` to use new banks.
* **Where a sound came from:** each clip can carry a license, an author, a link to its source and
  tags (`norse-voice-ctl soundboard clip-info <sha256> --license "CC BY 4.0" --author "<name>"
  --source-url https://... --tags applause,crowd`). `norse-voice-ctl soundboard library` lists
  every clip with this info and the pads that use it.
* **The Library:** **Library** in the bank bar shows every sound with its license, author and
  tags. Search by name, author, license or tag, or narrow by a tag. **Listen** plays a sound in your
  headphones only (it must be on a pad). **Put on pad** asks the service to put the sound on the selected
  empty pad, or the first empty one, together with its license, author, source and tags; you can
  also drag it onto a pad. It never replaces a pad that already has a sound, and **Undo** takes it
  back as one step (CLI: `norse-voice-ctl soundboard put <sha256> [--bank <id|index>] [--slot
  <1-16>]`). Fill in license, author, source link and
  tags, then **Save info**. **Copy credits** copies a text for your video description with one
  line for each sound whose license asks for credit (CC BY and similar); the CLI prints the same
  with `norse-voice-ctl soundboard credits`. CC0 needs no credit; sounds with no license info are
  not listed, so check where they came from.
* **Where to find sounds:** the **Library** lists a few places with free sounds (Freesound,
  Openverse, OpenGameArt, Pixabay, Sonniss GDC). A page opens in your browser only when you click
  **Open**. Norse Voice downloads nothing. Always read the license on the page of each sound. The
  list was checked on 18 December 2026.
* **Generate a sound:** **Generate a sound…** (in the **Library**, under **Where to find sounds**,
  and on an empty pad) makes a sound by code in Norse Voice, from a recipe: Censor beep (1 kHz),
  Countdown (3, 2, 1, go), Ding, Swoosh, Riser, Drum hit, Rimshot, Wrong buzzer, Correct chime,
  Laser zap, Pop, Radio static and Applause (synthetic). Applause (synthetic) is many short
  filtered claps: it sounds like clapping, not like a real audience. Each recipe has three
  controls: **Length** (each recipe has its own limits, for example 0.1 to 10 s for the censor
  beep), **Pitch** (−12 to +12 semitones) and **Brightness** (0 to 100 %; the sheet says what it
  does for the chosen recipe). **Reset** goes back to the recipe's own sound. The same recipe with
  the same controls always gives the same sound. **Preview** plays it in your headphones only;
  nothing is stored or recorded. **Add to pad** keeps the sound in the library and puts it on the
  empty pad you opened the sheet from (or the selected or first empty pad); **Add to library**
  only keeps it in the library, to put on a pad later. Either way it is stored like an imported
  sound: a copy in `clips/`, loudness-matched to −18 LUFS with no clipping, named after the
  recipe, with the license "CC0, generated with Norse Voice" and the tags `generated` and the
  recipe. It never replaces a pad that already has a sound, and **Undo** takes an added pad back
  as one step. CLI: `norse-voice-ctl soundboard recipes` lists the recipes and their limits;
  `norse-voice-ctl soundboard generate <recipe> [--length <ms>] [--pitch <semitones>]
  [--brightness <0-100>] [--bank <id|index>] [--slot <1-16>]` adds one to a pad, `--library-only`
  only to the library, and `--preview` plays it in the headphones without storing it. The
  assistant can make sounds too (MCP `soundboard_generate_sound`), under the same rules as its
  other soundboard changes; it cannot preview them.
* **Sharing a bank:** **Export bank…** writes the bank as a folder (choose a new, empty folder;
  `bank.toml` and `clips/`). **Import bank…** adds such a folder as a new bank, checking each file
  against its checksum when the bank file lists one. CLI: `norse-voice-ctl soundboard export-bank
  <bank> <folder>` and `import-bank <folder>`. Banks with clip info are saved as `schema = 2`
  (older versions cannot read them); banks without clip info keep the old format.
* **When the assistant imports:** every pad of a bank folder imported by the assistant comes in with
  routing to the Norse Voice Mix virtual source switched off and its gain limited to ±6 dB,
  whatever the bank file says; importing a bank yourself keeps the bank's settings, and the import
  card says "N pads send to the Norse Voice Mix source" when any of its pads were set to go to the
  virtual source. The assistant's
  imports and clip-info changes follow the same rule as its other soundboard changes: while you
  record, or while the virtual source is on, they wait until you turn on **Allow the assistant to
  trigger soundboard clips**. For the assistant, a folder import looks at no more than 10,000 files
  and folders, every file it reads counts towards a 512 MB limit (duplicates included), a bank
  folder's `clips` folder must be a real folder, not a link, and an export copies only sound files
  that are visible and inside your home folder (other pads are left out and listed).
* **Banks and grids:** create up to **8 banks** (`+` button, **Rename bank**, **Delete bank** with
  two-step confirmation), each with **16 pads** (4×4 grid), saved as `bank.toml` files under
  `$XDG_CONFIG_HOME/norse-voice/soundboard/banks/`.
* **Pop out:** click **Pop out** to move the soundboard into a compact, opaque window titled `Norse
  Voice Soundboard` (banks, **Stop all**, pads, level, and mute). Click **Back to tab** or close the
  window to return it to the main tab.
* **Four play modes** (set in the **Inspector**):
  * **One-Shot:** starts from the trimmed start on each trigger (re-triggering restarts cleanly).
  * **Toggle:** first trigger starts playback; next trigger fades out and stops.
  * **Hold:** plays only while the pad button, key, or foot pedal is held down, then fades out on
    release.
  * **Loop:** repeats continuously until triggered again (from the app, a key, the CLI or an
    assistant) or stopped.

### Adding Clips, Loudness Normalization, and Pad Inspector

Drop audio files directly from your desktop onto pads, double-click an empty pad, or select a pad
and click **Add sound…** (or **Replace clip…**) in the **Inspector**. **Add sound** never replaces
a pad: a file with the same name becomes a new pad (`clap`, `clap-2`, …). To change an existing pad,
use **Replace clip…**; a trim that no longer fits the shorter clip is reset to the whole clip.

* **Supported formats:** **WAV**, **FLAC**, **MP3**, **Ogg Vorbis**, **Opus**, **AIFF**, **CAF**,
  **ALAC**, and **AAC-LC** (`.m4a`) are decoded locally and resampled to **48 kHz** stereo.
* **Automatic loudness normalization:** clips are analysed once on import and normalized toward
  **−18 LUFS** with a **−1.0 dBTP** ceiling (automatic gain capped at +12 dB; clips under 1 s use
  max momentary LUFS or RMS fallback so short stings are not over-amplified). Toggle **Normalise
  loudness** or adjust per-pad **Gain** (−24 to +12 dB) in the Inspector.
* **Copy vs link:** imported clips are copied to `$XDG_DATA_HOME/norse-voice/soundboard/clips/` by
  default so moving or cleaning up your Downloads folder does not break pads (linking is supported by
  the backend/MCP).
* **Pad settings:** the **Inspector** always keeps **Name**, **Gain**, and **Plays** mode visible
  at the top. Click **More** (remembered for the session; a scrollbar appears automatically whenever
  controls overflow) to edit **File** info, **Colour** stripe, **Loudness** normalization, **Trim**
  start/end handles and millisecond fields on the clip's **128-point waveform** bar (showing kept
  audio, trimmed ends, and the live playhead while playing), **Fade** in/out (default **5 ms** in /
  **150 ms** out to prevent clicks), **Cue only** toggle, **Key** (**Change keys…**), **Preview in
  headphones**, **Replace clip…**, and **Remove pad** (two-click confirmation; original audio files
  stay on disk).

### Routing, Mix Strip, and Zero Cost at Rest

The **Soundboard mix** strip at the bottom of the tab controls:

* **Level** slider and **Mute soundboard** toggle. Level, **Mute** and **Duck** are remembered when
  Norse Voice restarts.
* **Duck:** lowers the whole soundboard by a fixed 12 dB. It does not follow your voice.
* **Headphones only:** plays in your headphones only, not on the recording: the pads stay off
  `Soundboard.wav` and `Mix.wav`. (Right-clicking any pad also cues just that pad in headphones.)
* **Recording routing:** a take started from the Recording studio gets its own Soundboard track as
  soon as your boards contain sounds of your own, even if the Soundboard tab is closed (a board
  with only the built-in **Test Tone** does not add the track). Un-cued pads record to that track
  (`Soundboard.wav`, 32-bit float stereo, synced with silence when idle), sum into `Mix.wav` before
  the mix limiter, and insert `soundboard` markers on the timeline. Norse Voice also saves which pad played, when it
  started and stopped, and whether you or the assistant played it; the markers show who played
  them (MCP: `list_soundboard_hits`). When **Headphones only** is off
  and `Soundboard.wav` is active during a recording, the mix strip shows **`On the recording`**.
  While recording without a Soundboard track, the tab says "This take has no soundboard track".
* **Into Norse Voice Mix:** while **Make the mix available to other programs** is on (section 13),
  every pad plays into the "Norse Voice Mix" microphone that OBS, Discord or Audacity hear, unless
  the pad plays in headphones only or was kept out with `send_to_virtual_source: false`
  (MCP `soundboard_configure_pad`). While it is on,
  the assistant can only play pads when **Allow the assistant to trigger soundboard clips** is on.
  `norse-voice-ctl soundboard level --virtual on` is refused while Norse Voice Mix is off.
* **Playback faults:** if a sound's file goes missing, only that pad is marked **Unavailable**; the
  rest keeps working. Put the file back (or add the sound again) and press **Try again** in the
  Soundboard tab, or run `norse-voice-ctl soundboard retry`. If the service switches the whole
  soundboard off after repeated playback faults, the tab says "Playback is off: <reason>" with the
  same **Try again** button (also in the pop-out), and the button or command switches it back on.
* **Assistant guardrail:** **Allow the assistant to trigger soundboard clips** is **off** every time
  Norse Voice starts.
  When off, `norse-voice-mcp` can still list banks/pads, configure pads, and stop audio, but cannot
  play clips during an active recording. When on, assistant triggers are rate-limited (at
  most 2 per second) and shown on the strip as `Assistant plays …`.
* **Zero cost at rest & playback lease:** when neither the Soundboard tab, the `Norse Voice
  Soundboard` pop-out window, a recording, nor the virtual source is active, no audio engine or
  PipeWire stream runs. While the tab or pop-out window is open, the service holds a playback-only
  lease (no microphone is opened, so your desktop's microphone privacy indicator stays off). Triggering
  a pad via shortcut or CLI while hidden spins up playback on demand and shuts down **5 seconds**
  after the last sound finishes. Closing the app, or losing its connection, releases the lease and
  closes the pop-out window, so the audio engine stops when nothing else needs it. If the app
  closes or crashes, looping, toggle and hold sounds stop when no soundboard window is open any more;
  one-shot sounds play to their end. If two windows are open, closing one changes nothing.

### Soundboard Keys, Foot Pedals, and CLI

* **Default keys:** slots 1–12 in the active bank are bound to **`F13`–`F24`** by default (the **Numpad pads** keymap, see above, adds number keys), and
  **`Ctrl+Shift+Backspace`** triggers **Stop all**. Pressing `Esc` while the Soundboard tab or pop-out
  window has focus stops playing pads (never stops a recording). Recording and prompter keys (`R`,
  `P`, `S`, `Space`, `Backspace`, `M`) are never overridden while recording.
* **Pad row:** `Ctrl+B` shows or hides the pad row in the Recording studio (see **Pad Row and
  Soundboard Sounds on the Timeline**).
* **Foot pedals:** USB foot pedals sending `F13`–`F24` work out of the box on pads 1–12 and can be
  rebound in **Settings → Keys**.
* **CLI & global shortcuts:**

```sh
norse-voice-ctl soundboard list
norse-voice-ctl soundboard play <pad-or-slot>
norse-voice-ctl soundboard stop <pad-or-slot>
norse-voice-ctl soundboard stop-all
norse-voice-ctl soundboard level --gain-db -6 [--mute on|off] [--duck on|off]
norse-voice-ctl soundboard bank <bank>
norse-voice-ctl soundboard retry                  # switch the soundboard back on after a fault
norse-voice-ctl soundboard import <folder> [--new-banks]
norse-voice-ctl soundboard library
norse-voice-ctl soundboard put <sha256> [--bank <id|index>] [--slot <1-16>]   # library sound onto an empty pad
norse-voice-ctl soundboard recipes                # the sound generator's recipes and limits
norse-voice-ctl soundboard generate censor-beep --length 800 [--pitch 2] [--bank <id|index>] [--slot <1-16>]
norse-voice-ctl soundboard generate ding --library-only   # only into the library
norse-voice-ctl soundboard generate swoosh --preview      # headphones only, nothing stored
norse-voice-ctl soundboard clip-info <sha256> --license "CC BY 4.0" --author "<name>"
norse-voice-ctl soundboard credits
norse-voice-ctl soundboard export-bank <bank> <folder>
norse-voice-ctl soundboard import-bank <folder>
```

## 13. Norse Voice Mix

The switch **Make the mix available to other programs** is at the top of the mixer in the
**Recording studio**, under **Norse Voice Mix: off** (on a folded mixer it reads **Mix off**, and in
a small window it is only the icon). Click it to open the switch and its status: a badge (**Off**,
**Starting**, **On** or **Problem**), what the source holds, which microphones are in it while it is
on (point at that line for the node name), and the reminder that your microphone stays in use. If
audio ran dry or frames were dropped since it was switched on, a line says how often; nothing is
shown while both are zero. The button is lit and reads **Norse Voice Mix: on** while the source is
on.

**Settings → Norse Voice Mix** says whether it is on and has **Open the Recording studio**. The tray
has its own **Make the mix available to other programs** item.

### Norse Voice Mix in OBS, Discord and Audacity

Norse Voice can give other programs the same sound it records into `Mix.wav`: your voice after the
studio's processing, each microphone placed and levelled as in the mixer, the soundboard, the mix
fader and the limiter at −1 dBTP, in stereo at 48 kHz. It shows up as a microphone called
**Norse Voice Mix**.

**Do you need it?** Often not:

* **Choosing the microphone itself in OBS, Discord or Audacity is enough** when you only want your
  voice. A PodMic USB already sends its own processed sound (its high-pass filter, gate, compressor
  and tone run inside the microphone), so the program hears that, with nothing in between and no
  extra delay.
* **You need Norse Voice Mix** when the other program should hear something only Norse Voice
  makes: the **soundboard**, the studio's voice settings (a preset, EQ,
  compressor and the rest) on a microphone that has no processing of its own, the mix fader and
  limiter, or several microphones as one source. A program that listens to the microphone directly
  never hears the soundboard.
* It also costs something: about 70 to 100 ms of delay (see below), and your microphone stays in
  use while it is on.

1. Turn it on: **Make the mix available to other programs** under **Norse Voice Mix** at the top of
   the studio's mixer, the tray menu, or `norse-voice-ctl voice-mix on`. It stays on until you turn
   it off, also after a restart.
2. Pick **Norse Voice Mix** as the microphone in each program:
   * **OBS:** add an **Audio Input Capture** source (PipeWire or PulseAudio) and choose
     **Norse Voice Mix** as the device. If you also have your microphone itself as a source in OBS,
     mute or remove it, or the audience hears you twice.
   * **Discord:** **User Settings → Voice & Video → Input Device → Norse Voice Mix**. Turn off
     Discord's own noise suppression and echo cancellation if your voice sounds processed twice.
   * **Audacity:** in the Audio Setup toolbar choose the **PulseAudio** host (on some versions
     **ALSA → pipewire** or **pulse**) and then **Norse Voice Mix** as the recording device. If it is
     not listed, choose **Norse Voice Mix** as the default input in your system's sound settings
     while you record, and use the **default** device in Audacity.
3. Norse Voice never makes it your system's default microphone: you choose it in each program.

These steps follow how each program is documented to work; they have not been tried here in OBS,
Discord or Audacity, and menu names can differ between versions.

Good to know:

* **Your microphone is in use while it is on**, even with the Norse Voice window closed: the service
  keeps it open and runs the audio engine. The studio's mixer and the tray say so. Turn it off when
  you do not need it.
* **Every microphone Norse Voice can open is in it.** A microphone you plug in later joins after a
  couple of seconds; one you unplug leaves. With no microphone connected it gives silence, but it
  stays there, so OBS and Discord keep the device.
* **Latency:** about 70 to 100 ms from your mouth to the other program. That is fine for streams,
  calls and recordings; for listening to yourself live, use the studio's monitoring or your
  microphone's headphone output instead.
* Mute, solo, levels and placement in the studio mixer change what the programs hear at once.
* While a recording is running you can still use it; the take and Norse Voice Mix get the same
  mix.
* No PipeWire or WirePlumber setting files are changed: the microphone exists only while the
  switch is on.

From a script or an assistant:

```sh
norse-voice-ctl voice-mix            # on or off, and which microphones are in it
norse-voice-ctl voice-mix on
norse-voice-ctl voice-mix off
norse-voice-ctl --json voice-mix     # on, active, node, devices, error
```

MCP: `get_voice_mix` and `set_voice_mix` (see `docs/mcp.md`).

## 14. Troubleshooting

**"cannot reach the Norse Voice service" or the app says the service is not running.**
`norse-voiced` is not running. Run `systemctl --user start norse-voiced`, or start `norse-voiced`
in a terminal to read its output. Check that `$XDG_RUNTIME_DIR` is set (standard desktop sessions set
it; `su` or bare `ssh` often do not).

**Microphone appears as "Detected, not controllable".**
The app, `norse-voice-ctl devices`, and MCP report the exact reason (for example missing udev rule,
service running with `--no-hardware`, unverified firmware, or a driver disabled after repeated errors
that needs unplug/replug). Firmware other than the verified versions (Wireless Micro 2.3.1, PodMic USB
1.1.9, NT-USB+ 1.0.9) is never written to. Audio capture continues normally.

**"the service did not answer within 5 seconds".**
The service is running but hung. Check `systemctl --user status norse-voiced` and restart with
`systemctl --user restart norse-voiced`.

**"speaks protocol version ...".**
The app and service come from different versions (typical after an upgrade). Restart the service:
`systemctl --user restart norse-voiced`. After an update from the app, press **Restart Norse Voice**.

**The update did not install.**
Nothing was changed; the card says why. See [UPDATES.md](UPDATES.md#when-it-does-not-work).

**Device missing completely from the list:**
Check `lsusb` (PodMic USB is `19f7:004a`, Wireless Micro receiver is `19f7:006a`, NT-USB+ is
`19f7:0035`) and verify the udev
rule is installed (Section 3). Hotplug events come from the kernel; unplug and replug if the list
does not update.

**No tray icon on GNOME.**
GNOME does not show StatusNotifierItem tray icons without an extension. Install *AppIndicator and
KStatusNotifierItem Support*. Everything else (window, CLI, service) works without it. On Waybar,
enable the `tray` module (see `docs/hyprland.md`).

**Missing background blur.**
Blur is done by the compositor. On Hyprland, enable `decoration:blur` (see `docs/hyprland.md`;
windowrule syntax depends on your Hyprland version). On KDE Plasma, add a window rule forcing
background blur. GNOME Mutter does not blur behind normal windows. Also check that **Canvas
opacity** in **Settings** is below 100%.

**"not writable" in CLI or MCP.**
The setting is not `WriteVerified` yet, or the device does not have that capability. That is the
safety layer working as designed.

**"edits.toml" was edited by hand or damaged.**
Norse Voice repairs it when it reads it. Stretches that end before they start are left out, and
level changes are limited to −60…+12 dB with edges of at most 1000 ms. The service log says what was
fixed. The file itself is only rewritten by your next edit.

**"OBS doesn't show Norse Voice Mix."**
The source only exists while **Make the mix available to other programs** is on: check **Norse Voice
Mix** at the top of the studio's mixer or run `norse-voice-ctl voice-mix`. It should say **On**; if
it says **Problem**, the line under the switch says why. Then reload the device list in OBS: close
and reopen the properties of the source, or restart OBS, because a program may read the list of
microphones only once. It is listed as **Norse Voice Mix** (node `norse_voice.mix`), and your
system's default microphone is not changed, so choose it by hand.

**More logs:** run `norse-voiced --rustguard-help` for logging and crash-report options.

## 15. Uninstalling

```sh
systemctl --user disable --now norse-voiced        # stop and disable the service
# remove package: sudo apt remove norse-voice / sudo dnf remove norse-voice / sudo pacman -R norse-voice
rm -r "${XDG_CONFIG_HOME:-$HOME/.config}/norse-voice"   # profiles, config.toml, look.toml, keys.toml, soundboard banks (optional)
```

Uninstalling the package removes the binaries, udev rule, systemd units, tray autostart entry,
desktop files, and icons. Norse Voice never sends a save-to-flash command, but the Wireless Micro keeps its last
settings by itself, and uninstalling does not reset them: change them back before you remove
Norse Voice if you want the old values. No device reset is needed. `$XDG_RUNTIME_DIR/norse-voice/` is cleared automatically on log-out.

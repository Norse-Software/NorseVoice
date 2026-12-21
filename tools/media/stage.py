"""The stage: a desktop of its own, off screen, with its own sound system, service and app.

Nothing here touches the desktop you work on:

* a virtual KWin (no window, no display) holds a nested Hyprland with one headless output;
* PipeWire and WirePlumber run in their own runtime folder with every hardware monitor off, so
  no real microphone or speaker exists there. Two virtual microphones play `sounds.py`;
* `norse-voiced` runs with simulated devices, an empty USB bus and its own folders;
* the pointer and the keys go to the nested compositor's own sockets.

`Stage.close` stops what was started here and nothing else, and removes the temporary folders.
"""

import contextlib
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import subprocess
import tempfile
import time

import sounds
import wl

HYPR = """
hl.monitor({ output = "SHOT", mode = "%(pw)dx%(ph)d@60", position = "0x0", scale = %(scale)g })
hl.monitor({ output = "", mode = "preferred", position = "5000x0", scale = 1 })
hl.config({
    general = { gaps_in = 0, gaps_out = 0, border_size = 1, layout = "dwindle",
        col = { active_border = "rgba(ffffff24)", inactive_border = "rgba(ffffff14)" } },
    decoration = { rounding = 14, rounding_power = 2.4,
        shadow = { enabled = true, range = 36, render_power = 3, color = 0x99000008 },
        blur = { enabled = true, size = 8, passes = 3, ignore_opacity = true, vibrancy = 0.2 } },
    animations = { enabled = false },
    cursor = { no_hardware_cursors = 1 },
    input = { follow_mouse = 0 },
    misc = { disable_hyprland_logo = true, disable_splash_rendering = true,
        force_default_wallpaper = 0 },
    ecosystem = { no_update_news = true, no_donation_nag = true },
})
hl.window_rule({ name = "stage", match = { class = "norse-voice" }, float = true })
"""

PIPEWIRE = """
context.properties = { core.daemon = true core.name = pipewire-0 support.dbus = false
  default.clock.rate = 48000 default.clock.quantum = 1024 }
context.spa-libs = { audio.convert.* = audioconvert/libspa-audioconvert
  support.* = support/libspa-support }
context.modules = [
  { name = libpipewire-module-protocol-native }
  { name = libpipewire-module-metadata }
  { name = libpipewire-module-spa-node-factory }
  { name = libpipewire-module-client-node }
  { name = libpipewire-module-access args = { } }
  { name = libpipewire-module-adapter }
  { name = libpipewire-module-link-factory }
  { name = libpipewire-module-session-manager }
]
context.objects = [
  { factory = metadata args = { metadata.name = default } }
  { factory = spa-node-factory args = { factory.name = support.node.driver
      node.name = Dummy-Driver node.group = pipewire.dummy priority.driver = 20000 } }
%s
]
"""

NODE = """  { factory = adapter args = { factory.name = support.null-audio-sink node.name = "%s"
      node.description = "%s" media.class = "%s" audio.position = %s object.linger = true
      priority.session = %d } }
"""

WIREPLUMBER = """
wireplumber.profiles = { main = {
  monitor.alsa = disabled monitor.alsa-midi = disabled monitor.bluez = disabled
  monitor.bluez-midi = disabled monitor.v4l2 = disabled monitor.libcamera = disabled
  support.reserve-device = disabled support.logind = disabled
} }
"""

# The node names are what the studio shows on the tracks.
MICS = (("Host", "Host (virtual microphone)"), ("Guest", "Guest (virtual microphone)"))


class Stage:
    def __init__(self, bins, size=(1300, 860), scale=2.0, window=(1180, 760), seconds=120):
        self.bins = pathlib.Path(bins).resolve()
        self.size, self.scale, self.window = size, scale, window
        real = os.environ.get("XDG_RUNTIME_DIR") or tempfile.gettempdir()
        # Socket paths have a limit of 108 bytes, so the runtime folder has a short name.
        self.run = pathlib.Path(tempfile.mkdtemp(prefix="nvm", dir=real))
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="nv-media-"))
        self.procs = []
        for sub in ("config/norse-voice", "data", "cache", "state", "usb", "home/Music", "logs"):
            (self.root / sub).mkdir(parents=True)
        # The app would start its tray in this bare session; the pictures do not need it.
        (self.root / "config/norse-voice/tray-at-login-off").touch()
        # "No" to the question about looking for new versions, as the window writes it. So no picture
        # shows the question, and no window asks the network for anything by itself.
        (self.root / "config/norse-voice/app.toml").write_text("update_check = false\n")
        self.env = {
            "PATH": os.environ["PATH"], "LANG": "C.UTF-8", "USER": "demo", "LOGNAME": "demo",
            "HOME": str(self.root / "home"), "XDG_RUNTIME_DIR": str(self.run),
            "XDG_CONFIG_HOME": str(self.root / "config"), "XDG_DATA_HOME": str(self.root / "data"),
            "XDG_CACHE_HOME": str(self.root / "cache"), "XDG_STATE_HOME": str(self.root / "state"),
            "XDG_MUSIC_DIR": str(self.root / "home/Music"), "NV_TRASH_NO_MOUNT": "1",
            "NV_LOGIND_BUS": "off", "HYPRLAND_NO_SD_VARS": "1", "HYPRLAND_NO_SD_NOTIFY": "1",
            "HYPRLAND_NO_SD_TARGET": "1", "HYPRLAND_NO_CRASHREPORTER": "1",
            "DBUS_SESSION_BUS_ADDRESS": f"unix:path={self.run}/no-bus",
        }
        try:
            self._sound(seconds)
            self._desktop()
        except BaseException:
            self.close()
            raise

    # --- processes ---
    def start(self, name, *cmd, **env):
        log = open(self.root / "logs" / f"{name}.log", "wb")
        p = subprocess.Popen(
            [str(c) for c in cmd], env={**self.env, **env}, stdin=subprocess.DEVNULL, stdout=log,
            stderr=log, start_new_session=True, cwd=self.root,
        )
        self.procs.append((name, p))
        return p

    def stop(self, *procs):
        for p in procs:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGTERM)
        for p in procs:
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                os.killpg(p.pid, signal.SIGKILL)
                p.wait()
        self.procs = [(n, p) for n, p in self.procs if p not in procs]

    def close(self):
        for _, p in reversed(self.procs):
            self.stop(p)
        # The nested compositor and the tray start sessions of their own: find what still lives
        # with this stage's private runtime folder in its environment, and nothing else.
        mark = f"XDG_RUNTIME_DIR={self.run}".encode()
        for sig in (signal.SIGTERM, signal.SIGKILL):
            left = [int(d.name) for d in pathlib.Path("/proc").glob("[0-9]*") if self._has(d, mark)]
            for pid in left:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, sig)
            if left:
                time.sleep(1)
        # Something may still write its last file while the folder is being removed.
        for folder in (self.run, self.root):
            for _ in range(20):
                shutil.rmtree(folder, ignore_errors=True)
                if not folder.exists():
                    break
                time.sleep(0.1)

    @staticmethod
    def _has(proc, mark):
        try:
            return mark in (proc / "environ").read_bytes().split(b"\0")
        except OSError:
            return False

    def wait(self, what, ready, seconds=20):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            got = ready()
            if got:
                return got
            time.sleep(0.05)
        for f in (self.root / "logs").iterdir():
            print(f"--- {f.name}\n" + f.read_text(errors="replace")[-1500:])
        raise SystemExit(f"{what} did not start")

    def out(self, *cmd):
        return subprocess.run(
            [str(c) for c in cmd], env=self.env, capture_output=True, text=True, timeout=60
        ).stdout

    # --- sound ---
    def _sound(self, seconds):
        nodes = NODE % ("demo.speakers", "Demo headphones", "Audio/Sink", "[ FL FR ]", 1000)
        for name, label in MICS:
            nodes += NODE % (name, label, "Audio/Source/Virtual", "[ MONO ]", 900)
        conf = self.root / "config/pipewire"
        conf.mkdir()
        (conf / "stage.conf").write_text(PIPEWIRE % nodes)
        wp = self.root / "config/wireplumber/wireplumber.conf.d"
        wp.mkdir(parents=True)
        (wp / "stage.conf").write_text(WIREPLUMBER)
        self.start("pipewire", "pipewire", "-c", "stage.conf")
        self.wait("PipeWire", (self.run / "pipewire-0").exists)
        self.start("wireplumber", "wireplumber")
        self.wait("the virtual microphones", lambda: "Guest" in self.out("pw-cli", "ls", "Node"))
        self.voices = [self.root / f"{n}.wav" for n, _ in MICS]
        for path, voice in zip(self.voices, sounds.interview(seconds)):
            sounds.write(path, voice)
        self.players = []

    def talk(self):
        """Both voices start from the beginning, in step."""
        self.stop(*self.players)
        for (name, _), path in zip(MICS, self.voices):
            self.players.append(self.start(
                f"play-{name}", "pw-cat", "-p", "--target", "0", "-P",
                f'{{ node.name = "talk.{name}" node.autoconnect = false }}', path))
        for name, _ in MICS:
            port = f"talk.{name}:output_MONO"
            self.wait("a voice", lambda: port in self.out("pw-link", "-o"))
            self.out("pw-link", port, f"{name}:input_MONO")

    def hush(self):
        self.stop(*self.players)
        self.players = []

    # --- desktop ---
    def _desktop(self):
        w, h = self.size
        pw, ph = round(w * self.scale), round(h * self.scale)
        conf = self.root / "hypr.lua"
        conf.write_text(HYPR % {"pw": pw, "ph": ph, "scale": self.scale})
        nest = self.root / "nest.sh"
        nest.write_text(f'#!/bin/sh\nexec Hyprland -c "{conf}"\n')
        nest.chmod(0o755)
        self.start("kwin", "dbus-run-session", "--", "kwin_wayland", "--virtual", "--width", 1280,
                   "--height", 720, "--no-lockscreen", "--no-global-shortcuts", "--socket", "kw-0", nest)
        hypr = self.run / "hypr"
        sig = self.wait("Hyprland", lambda: [d for d in hypr.glob("*") if (d / ".socket.sock").exists()])
        self.env["HYPRLAND_INSTANCE_SIGNATURE"] = sig[0].name
        # One word that begins with "wayland-" and a digit: the nested compositor's socket.
        self.env["WAYLAND_DISPLAY"] = self.wait(
            "Hyprland's socket", lambda: [p.name for p in self.run.glob("wayland-?")])[0]
        time.sleep(1)
        self.out("hyprctl", "output", "create", "headless", "SHOT")
        self.wait("the output", lambda: "SHOT" in self.out("hyprctl", "monitors"))
        errors = self.out("hyprctl", "configerrors").strip()
        if errors:
            raise SystemExit(f"Hyprland: {errors}")
        sky = self.root / "sky.png"
        sounds.backdrop(sky, pw, ph)
        paper = self.root / "paper.conf"
        paper.write_text(
            f"ipc = off\nsplash = false\npreload = {sky}\nwallpaper = SHOT,{sky}\n"
            f"wallpaper {{\n    monitor = SHOT\n    path = {sky}\n    fit_mode = cover\n}}\n")
        self.start("paper", "hyprpaper", "-c", paper)
        time.sleep(1.5)
        self.out("hyprctl", "dismissnotify")
        self.pointer = wl.Pointer(str(self.run / self.env["WAYLAND_DISPLAY"]), "SHOT")
        self.park()

    # --- the service and the app ---
    def service(self, sim="podmic-usb"):
        """`norse-voiced` without any real device; `sim` may be empty for no device at all."""
        self.start("service", self.bins / "norse-voiced", "--sim", sim, "--no-hardware",
                   "--usb-root", self.root / "usb", "--engine", self.bins / "norse-voice-engine")
        self.wait("norse-voiced", (self.run / "norse-voice/daemon.sock").exists)

    def borrow_service(self):
        """The service of this machine, by a link to its socket. Only for reading (scene "real")."""
        mine = pathlib.Path(os.environ["XDG_RUNTIME_DIR"]) / "norse-voice/daemon.sock"
        if not mine.exists():
            raise SystemExit("norse-voiced does not run on this machine")
        (self.run / "norse-voice").mkdir(mode=0o700)
        (self.run / "norse-voice/daemon.sock").symlink_to(mine)

    def ctl(self, *args):
        return self.out(self.bins / "norse-voice-ctl", *args)

    def ask(self, op, **fields):
        """One request to the service of this stage, as the app sends it."""
        if not hasattr(self, "wire"):
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(str(self.run / "norse-voice/daemon.sock"))
            s.settimeout(10)
            self.wire = s.makefile("rw", encoding="utf-8")
            source = pathlib.Path(__file__).parents[2] / "crates/nv-ipc/src/lib.rs"
            version = re.search(r"pub const VERSION: u32 = (\d+)", source.read_text())[1]
            hello = self.ask("hello", version=int(version), client="gui")
            if "message" in hello:
                raise SystemExit(hello["message"])
        self.wire.write(json.dumps({"op": op, **fields}) + "\n")
        self.wire.flush()
        return json.loads(self.wire.readline())

    def prefs(self, text):
        """What the app remembers about its layout (`config.toml`)."""
        (self.root / "config/norse-voice/config.toml").write_text(text)

    def look(self, pack, opacity=0.86):
        (self.root / "config/norse-voice/look.toml").write_text(
            f'pack = "{pack}"\ncanvas_opacity = {opacity}\n')

    def app(self, *args, size=None, at=None):
        w, h = size or self.window
        x, y = at or ((self.size[0] - w) // 2, (self.size[1] - h) // 2)
        p = self.start("app", self.bins / "norse-voice", *args)
        self.wait("the app", lambda: "norse-voice" in self.out("hyprctl", "clients"))
        self.dispatch(f'hl.dsp.window.resize({{ x = {w}, y = {h}, relative = false }})')
        self.dispatch(f'hl.dsp.window.move({{ x = {x}, y = {y}, relative = false }})')
        self.origin = (x, y)
        time.sleep(1.2)
        return p

    def dispatch(self, lua):
        return self.out("hyprctl", "dispatch", lua)

    # --- hands ---
    def park(self):
        """The pointer rests in the corner, off the window."""
        self.pointer.place(self.size[0] - 2, self.size[1] - 2, self.size)

    def move(self, x, y, seconds=0.0):
        """Moves to a point in the window, in an eased line when `seconds` is not 0."""
        tx, ty = self.origin[0] + x, self.origin[1] + y
        sx, sy = self.pointer.pos
        steps = max(1, int(seconds * 60))
        for i in range(1, steps + 1):
            k = i / steps
            k = k * k * (3 - 2 * k)
            self.pointer.place(sx + (tx - sx) * k, sy + (ty - sy) * k, self.size)
            if steps > 1:
                time.sleep(1 / 60)

    def click(self, x, y, seconds=0.0, hold=0.06, button=0x110):
        self.move(x, y, seconds)
        time.sleep(0.05)
        self.pointer.button(True, button)
        time.sleep(hold)
        self.pointer.button(False, button)

    def drag(self, start, end, seconds=0.8):
        self.move(*start, seconds=0.25)
        self.pointer.button(True)
        time.sleep(0.05)
        self.move(*end, seconds=seconds)
        time.sleep(0.05)
        self.pointer.button(False)

    def scroll(self, points, seconds=1.0):
        """Turns the wheel evenly, down for `points` above 0."""
        steps = max(1, int(seconds * 60))
        for _ in range(steps):
            self.pointer.wheel(points / steps / 15)
            time.sleep(1 / 60)

    def key(self, chord):
        """`"ctrl+shift+e"`, `"r"`, `"Escape"`."""
        *mods, key = chord.split("+")
        args = [a for m in mods for a in ("-M", m)] + ["-k", key] + [a for m in mods for a in ("-m", m)]
        self.out("wtype", *args)

    # --- camera ---
    def shot(self, path, cursor=False, kind="png"):
        self.out("grim", *(["-c"] if cursor else []), "-t", kind, "-o", "SHOT", path)
        return path

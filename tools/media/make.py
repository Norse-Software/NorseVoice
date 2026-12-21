#!/usr/bin/env python3
"""Makes the pictures and GIFs of README.md from the real app. See README.md in this folder.

    python3 tools/media/make.py --bin <target>/release [scene ...]

Needs kwin_wayland, Hyprland, hyprpaper, PipeWire, WirePlumber, grim, wtype, ffmpeg, and Python
with numpy and Pillow. Nothing appears on your screen and no real microphone is opened, except
the scene "real" with --real (see `real` below), which only reads.
"""

import argparse
import pathlib
import subprocess
import sys
import tempfile
import threading
import time

from PIL import Image

import stage

OUT = pathlib.Path(__file__).resolve().parents[2] / "docs/media"
RECIPES = (
    ("countdown", "warning"), ("ding", "accent"), ("correct-chime", "success"),
    ("wrong-buzzer", "danger"), ("swoosh", "accent"), ("riser", "accent"), ("rimshot", "warning"),
    ("drum-hit", "neutral"), ("applause", "success"), ("laser", "accent"), ("pop", "neutral"),
    ("radio-static", "neutral"), ("censor-beep", "danger"),
)
PREFS = "simple_mixer_height = 232.0\ntrack_row_height = {row}.0\npad_row = {pads}\n"


# Names that fit on the pads of the studio's one-row pad line.
SHORT = ("3-2-1", "Ding", "Yes", "Nope", "Swish", "Riser", "Rim", "Drum", "Clap", "Laser", "Pop",
         "Static", "Beep")


def sounds_on_pads(s, names=None):
    """A bank of sounds the app makes itself, in place of its test tone."""
    bank = s.ask("soundboard-list")["banks"][0]["id"]
    s.ask("soundboard-clear-pad", bank_id=bank, pad_id="test-tone")
    s.ask("soundboard-rename-bank", bank_id=bank, name="Show")
    for recipe, _ in RECIPES:
        s.ctl("soundboard", "generate", recipe)
    pads = s.ask("soundboard-list")["banks"][0]["pads"]
    for n, pad in enumerate(sorted(pads, key=lambda p: p["slot"])[:len(RECIPES)]):
        tint = RECIPES[n][1]
        label = names[n] if names else pad["label"].replace(" (synthetic)", "")
        s.ask("soundboard-configure-pad", bank_id=bank, pad_id=pad["id"], tint=tint, label=label)


def studio(s, row=70, pads=False, script=None):
    """The service without a device, two virtual microphones and their voice presets."""
    s.service("")
    sounds_on_pads(s, SHORT)
    for mic, preset in (("Host", "podcast-host"), ("Guest", "podcast-guest")):
        s.ask("studio-apply-voice-preset", channel=f"pw:{mic}", preset=preset)
    if script:
        s.ask("studio-load-script", text=script)
    s.prefs(PREFS.format(row=row, pads=str(pads).lower()))


def record(s, name, seconds=0.0):
    s.ask("studio-start", name=name, sources=["pw:Host", "pw:Guest"], count_in_secs=0.0)
    s.talk()
    time.sleep(seconds)


class Film:
    """Takes pictures of the stage as fast as asked while `with` runs, then writes a GIF."""

    def __init__(self, s, path, fps=12, width=None, colours=200, cursor=True):
        self.s, self.path, self.gap = s, path, 1 / fps
        self.width, self.colours, self.cursor = width, colours, cursor
        self.tmp = pathlib.Path(tempfile.mkdtemp(prefix="film-", dir=s.root))
        self.times, self.go = [], True

    def _run(self):
        due = time.monotonic()
        while self.go:
            now = time.monotonic()
            self.s.shot(self.tmp / f"{len(self.times):05}.ppm", cursor=self.cursor, kind="ppm")
            self.times.append(now)
            due = max(due + self.gap, time.monotonic())
            time.sleep(max(0, due - time.monotonic()))

    def __enter__(self):
        self.t = threading.Thread(target=self._run)
        self.t.start()
        return self

    def __exit__(self, *error):
        self.go = False
        self.t.join()
        if error[0] is None:
            self._write()

    def _write(self):
        last, lines = None, []
        ends = self.times[1:] + [self.times[-1] + self.gap]
        for i, (a, b) in enumerate(zip(self.times, ends)):
            f = self.tmp / f"{i:05}.ppm"
            data = f.read_bytes()
            if data == last:
                lines[-1][1] += b - a
                f.unlink()
            else:
                lines.append([f.name, b - a])
            last = data
        text = "".join(f"file {n}\nduration {d:.3f}\n" for n, d in lines) + f"file {lines[-1][0]}\n"
        (self.tmp / "list.txt").write_text(text)
        scale = f"scale={self.width}:-2:flags=lanczos," if self.width else ""
        graph = (
            f"[0:v]{scale}split[a][b];[a]palettegen=max_colors={self.colours}:stats_mode=full[p];"
            "[b][p]paletteuse=dither=bayer:bayer_scale=5:diff_mode=rectangle"
        )
        subprocess.run(
            ["ffmpeg", "-v", "error", "-y", "-f", "concat", "-i", self.tmp / "list.txt",
             "-lavfi", graph, "-fps_mode", "vfr", "-loop", "0", self.path], check=True)
        print(f"{self.path.name}: {len(lines)} pictures, {sum(d for _, d in lines):.1f} s, "
              f"{self.path.stat().st_size / 1e6:.2f} MB")


def still(s, name, width=2000, part=None):
    """A picture of the screen, or of `part` of it: left, top, right and bottom in the window."""
    raw = s.shot(s.root / "still.png")
    img = Image.open(raw).convert("RGB")
    if part:
        x, y = s.origin
        img = img.crop([round(v * s.scale) for v in (x + part[0], y + part[1], x + part[2], y + part[3])])
    edge = round(4 * s.scale)  # the resting pointer may show a tip in the corner
    img = img.crop((edge, edge, img.width - edge, img.height - edge))
    if img.width > width:
        img = img.resize((width, round(img.height * width / img.width)), Image.LANCZOS)
    path = OUT / f"{name}.png"
    img.save(path, optimize=True)
    print(f"{path.name}: {img.width}x{img.height}, {path.stat().st_size / 1e6:.2f} MB")


# --- the scenes -----------------------------------------------------------------------------
# Points are in the window, from its top left corner, for the window size the scene asks for.
# After a change to the app's layout, look at the pictures and adjust them.

MARGIN = 18


def framed(w, h, scale=1.0, **more):
    """A stage with a thin edge of sky around a window of w x h."""
    return dict(size=(w + 2 * MARGIN, h + 2 * MARGIN), window=(w, h), scale=scale, **more)


def hero(s):
    """GIF: two voices are recorded while pads are played."""
    studio(s, row=64, pads=True)
    s.app()
    s.key("ctrl+2")
    record(s, "Episode 1", 19)
    s.move(520, 640)
    with Film(s, OUT / "hero-studio.gif", fps=12):
        time.sleep(1.0)
        s.click(385, 742, 0.7)
        time.sleep(1.3)
        s.click(800, 742, 0.7)
        time.sleep(2.2)
        s.move(520, 640, 0.7)
        time.sleep(1.2)


def device(s):
    """GIF: the simulated PodMic USB from Basic to Advanced, and each part of its processing."""
    s.service("podmic-usb")
    s.app()
    s.ctl("set", "sim-podmic-usb", "processing.mode", "Basic")
    s.move(620, 420)
    time.sleep(0.8)
    with Film(s, OUT / "device-advanced.gif", fps=15):
        time.sleep(1.0)
        s.click(820, 170, 0.7)
        time.sleep(1.2)
        s.click(1058, 266, 0.7)  # the noise gate
        time.sleep(0.5)
        s.drag((918, 325), (966, 325), 0.9)
        time.sleep(0.6)
        s.move(860, 420, 0.4)
        s.scroll(320, 1.2)
        time.sleep(0.6)
        s.drag((378, 303), (344, 303), 0.8)  # the compressor
        time.sleep(0.4)
        s.drag((700, 303), (734, 303), 0.8)  # the exciter
        time.sleep(0.4)
        s.drag((984, 303), (1016, 303), 0.8)  # the bass
        time.sleep(1.2)
        s.move(860, 420, 0.4)
        s.scroll(-320, 1.0)
        time.sleep(0.4)
        s.click(1058, 266, 0.5)
        time.sleep(0.3)
        s.click(748, 170, 0.7)
        s.move(620, 420, 0.5)
        time.sleep(0.6)


def pads(s):
    """GIF: soundboard pads are played."""
    s.service("podmic-usb")
    sounds_on_pads(s)
    s.app()
    s.key("ctrl+3")
    time.sleep(1.0)
    s.click(94, 398)  # a pad is chosen before the film starts, so the last picture fits the first
    s.move(240, 640)
    time.sleep(4.5)
    with Film(s, OUT / "soundboard.gif", fps=15):
        time.sleep(0.5)
        s.click(94, 190, 0.6)
        time.sleep(1.5)
        s.click(235, 295, 0.5)
        time.sleep(0.6)
        s.click(376, 295, 0.4)
        time.sleep(0.6)
        s.click(94, 398, 0.6)
        time.sleep(2.4)
        s.move(240, 640, 0.6)
        time.sleep(2.2)


def finished(s, seconds=34):
    """A finished take, "Episode 1", open in the studio."""
    s.app()
    s.key("ctrl+2")
    record(s, "Episode 1", seconds * 0.45)
    s.ctl("soundboard", "play", "3")
    time.sleep(seconds * 0.55)
    s.ctl("studio", "stop")
    s.hush()


def cut(s):
    """GIF: drag across the tracks, Delete, and Undo."""
    studio(s, row=64)
    finished(s)
    s.click(949, 80)  # folds the mixer
    s.park()
    time.sleep(0.6)

    def once():
        s.drag((410, 302), (560, 302), 1.0)
        time.sleep(0.7)
        s.key("Delete")
        time.sleep(1.7)
        s.key("ctrl+z")
        time.sleep(0.4)
        s.key("Escape")
        s.move(640, 655, 0.6)
        time.sleep(0.9)

    s.move(640, 655)
    once()
    with Film(s, OUT / "edit-cut.gif", fps=15):
        time.sleep(0.6)
        once()


def stills(s):
    """Pictures of the studio: clean up, export and the teleprompter."""
    studio(s, row=64, script=(
        "# Welcome\nGood evening, and welcome to the show.\n[pause]\n"
        "Tonight we talk about winter light, warm coffee and how to record a voice at home.\n"
        "# The room\nStart with the room, not the microphone.\n"
        "A carpet, a bookcase and a thick curtain do more than any plug-in.\n"
        "# Goodbye\nThank you for listening, and see you next week.\n"))
    finished(s)
    s.click(945, 320)
    time.sleep(0.8)
    s.click(781, 586)
    time.sleep(1.5)
    s.park()
    time.sleep(0.3)
    still(s, "clean-up")
    s.key("Escape")
    time.sleep(0.3)
    s.key("ctrl+shift+e")
    time.sleep(0.8)
    still(s, "export")
    s.key("Escape")
    time.sleep(0.3)
    s.key("ctrl+t")
    time.sleep(0.6)
    s.ask("studio-prompter-set", line=1)
    time.sleep(0.8)
    still(s, "prompter")


def mixer(s):
    """GIF: the mixer goes from Simple to Advanced while two voices are recorded."""
    studio(s, row=64)
    s.app()
    s.key("ctrl+2")
    record(s, "Episode 1", 10)
    s.move(620, 560)
    with Film(s, OUT / "mixer-advanced.gif", fps=12):
        time.sleep(1.2)
        s.click(988, 80, 0.7)
        time.sleep(1.6)
        s.click(1058, 162, 0.5)  # the first turn of the page; the button is then lower
        time.sleep(2.2)
        for _ in range(3):
            s.click(1058, 214, 0.3)
            time.sleep(2.2)
        s.click(912, 80, 0.8)
        s.move(620, 560, 0.6)
        time.sleep(0.8)


def voice_mix(s):
    """Picture: Norse Voice Mix is on."""
    studio(s, row=64)
    s.app()
    s.key("ctrl+2")
    record(s, "Episode 1", 12)
    s.ctl("voice-mix", "on")
    s.click(542, 80)
    s.park()
    time.sleep(2.5)
    still(s, "voice-mix")


def packs(s):
    """Pictures: the same panel in the four colour packs."""
    s.service("podmic-usb")
    s.ctl("set", "sim-podmic-usb", "processing.mode", "Advanced")
    s.ctl("save", "sim-podmic-usb", "Podcast voice")
    for pack in ("seidr", "frost", "navy", "rose"):
        s.look(pack)
        app = s.app()
        still(s, f"look-{pack}", 1200)
        s.stop(app)
        time.sleep(0.5)


def updates(s):
    """Picture: the Updates card in Settings, before anybody has asked for a new version. Nothing here
    presses the button, so nothing goes on the network."""
    s.service("podmic-usb")
    s.app()
    s.click(610, 25)
    s.park()
    time.sleep(1.0)
    # Only the card: the one above it names a folder of the person who runs this.
    still(s, "updates", part=(202, 293, 786, 524))


def mini(s):
    """Picture: the mini window."""
    s.service("podmic-usb")
    s.app("--mini")
    still(s, "mini", 800)


def real(s):
    """Picture: a real PodMic USB, through the service that runs on this machine. The app is only
    opened: no key, no click, nothing is written. The device page asks for readings alone and opens
    no audio. The service's profile names would show, so look at the picture before you use it."""
    s.borrow_service()
    s.app()
    time.sleep(1.5)
    still(s, "podmic-usb")


SCENES = {
    "hero": (hero, framed(1120, 890)),
    "device": (device, framed(1120, 760)),
    "pads": (pads, framed(1000, 700)),
    "cut": (cut, framed(1000, 680)),
    "stills": (stills, framed(1120, 820, 2.0)),
    "mixer": (mixer, framed(1120, 890)),
    "voice-mix": (voice_mix, framed(1120, 700, 2.0)),
    "packs": (packs, framed(1000, 680, 1.5)),
    "updates": (updates, framed(1000, 900, 2.0)),
    "mini": (mini, framed(360, 148, 2.0)),
    "real": (real, framed(1120, 600, 2.0)),
}


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("--bin", required=True, help="the folder with the release programs")
    p.add_argument("--real", action="store_true", help="allow the scene that reads a real microphone")
    p.add_argument("scene", nargs="*", help=", ".join(SCENES))
    a = p.parse_args()
    names = a.scene or [n for n in SCENES if n != "real"]
    if "real" in names and not a.real:
        sys.exit("The scene \"real\" shows this machine's own microphone and settings: add --real.")
    OUT.mkdir(parents=True, exist_ok=True)
    for name in names:
        scene, size = SCENES[name]
        s = stage.Stage(a.bin, **size)
        try:
            s.look("seidr")
            scene(s)
        finally:
            s.close()


if __name__ == "__main__":
    main()

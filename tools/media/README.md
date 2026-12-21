# The pictures in the README

`make.py` makes every picture and GIF in `docs/media/` from the real app, on a screen nobody sees. It
does not touch your desktop, mouse, microphones or settings.

```sh
cargo build --release --locked -p nv-daemon -p nv-app -p nv-cli -p nv-audio --bins
tools/media/make.py --bin target/release              # everything except the real microphone
tools/media/make.py --bin target/release hero cut     # only these scenes
```

You need Hyprland, hyprpaper, KWin, PipeWire with WirePlumber, `grim`, `wtype`, `ffmpeg`, and Python 3 with
numpy and Pillow.

| File | What it does |
|---|---|
| `make.py` | The scenes, and how the pictures are saved |
| `stage.py` | The hidden screen: its own Hyprland, sound server, service, home folder and pointer |
| `sounds.py` | The generated voices and the sky behind the window |
| `wl.py` | The pointer |

**What is real:** the app, the service, the recording and every number on screen. **What is not:** the
microphones are simulated or virtual, and the voices are generated. The README says so beside the
pictures.

`podmic-usb.png` is the exception. `make.py --real real` opens the app against the service that runs on
your computer, with your own microphone and settings. It presses nothing and changes nothing. Look at the
picture before you publish it, since your profile's name may show.

The clicks are points in the window. After a change to the layout, look at every picture and adjust them.
Set `TMPDIR` to a folder on a fast disk if a recording has gaps.

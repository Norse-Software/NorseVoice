#!/usr/bin/env python3
"""Writes the interface icons of Norse Voice from their sources.

Copied (D35: a copy, not a dependency) from the icon generator of Norse Vecpixel, commit afd5ddf, which is
Norse Software's own work under the MIT licence: Copyright (c) 2026 Norse Software. The notice stays with the
copy; see assets/icons/LICENSES.md. Changes: the output folder, this text, the tray icons.

Reads `glyphs-24.txt` (24 grid masters) and `glyphs-16.txt` (hand-tuned 16 grid masters; every icon not listed
there is derived from its 24 master by `derive16`), paints them by role (stroke 2.0 / 1.5, round caps and joins,
rectangle corners x 1.2, bodies as outlines, secondary parts at 50 %, unlit parts at 32 %) and writes

  assets/icons/glyphs/24/<id>.svg         the 24 grid master (used when an icon is drawn larger than 18 px)
  assets/icons/glyphs/16/<id>.svg         the 16 grid master (18 px and smaller)
  assets/icons/glyphs/24-active/<id>.svg  the active form (bodies solid, details knocked out), for the chosen tool

The files use `currentColor`; the program replaces it with white and tints the picture.

The tray icons (assets/icons/tray/*.svg) are written too: a few fixed shapes in the colours a panel needs, since
a tray has no theme to tint them with.

Run from the repository root:  python3 -I tools/icons/make_icons.py          (writes the files)
                               python3 -I tools/icons/make_icons.py --check  (fails if a file is out of date)
Python 3 standard library only.
"""

import math
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "..", ".."))
OUT = os.path.join(REPO, "assets", "icons", "glyphs")

STROKE = {24: 2.0, 16: 1.5}
RADIUS = 1.2
HIERARCHY = 0.5
FAINT = 0.32

# ---------------------------------------------------------------- source files


def load_glyphs(path):
    """id -> list of (role, element); `+ id` includes are resolved."""
    raw, cur = {}, None
    if not os.path.exists(path):
        return {}
    for line in open(path, encoding="utf-8"):
        line = line.rstrip("\n")
        s = line.strip()
        if s.startswith("= "):
            cur = s[2:].split()[0]
            raw[cur] = []
        elif not s or s.startswith("#"):
            continue
        elif cur is not None:
            if s.startswith("+ "):
                raw[cur].append(("+", s[2:].strip()))
            else:
                role, el = s.split(" ", 1)
                raw[cur].append((role, el.strip()))

    def resolve(i, depth=0):
        out = []
        for role, el in raw.get(i, []):
            if role == "+":
                out.extend(resolve(el, depth + 1) if depth < 8 else [])
            else:
                out.append((role, el))
        return out

    return {i: resolve(i) for i in raw if not i.startswith("_")}


# ---------------------------------------------------------------- path geometry (for derive16)
NUM = re.compile(r"[-+]?(?:\d+\.?\d*|\.\d+)(?:[eE][-+]?\d+)?")
COUNTS = {"M": 2, "L": 2, "H": 1, "V": 1, "C": 6, "S": 4, "Q": 4, "T": 2, "A": 7, "Z": 0}


def parse_path(d):
    i, n, out, cmd = 0, len(d), [], None

    def skip():
        nonlocal i
        while i < n and d[i] in " ,\t\n":
            i += 1

    def num():
        nonlocal i
        skip()
        m = NUM.match(d, i)
        if not m:
            raise ValueError("bad path near %r" % d[i:])
        i = m.end()
        return float(m.group())

    def flag():
        nonlocal i
        skip()
        c = d[i]
        i += 1
        return float(c)

    while True:
        skip()
        if i >= n:
            break
        if d[i].isalpha():
            cmd = d[i]
            i += 1
            if cmd in "Zz":
                out.append(("Z", []))
                continue
        c = cmd.upper()
        if c == "A":
            args = [num(), num(), num(), flag(), flag(), num(), num()]
        else:
            args = [num() for _ in range(COUNTS[c])]
        out.append((cmd, args))
        if cmd == "M":
            cmd = "L"
        elif cmd == "m":
            cmd = "l"
    return out


def absolutize(segs):
    res, cx, cy, sx, sy, lc, lq = [], 0.0, 0.0, 0.0, 0.0, None, None
    for cmd, a in segs:
        rel, c = cmd.islower(), cmd.upper()
        ox, oy = (cx, cy) if rel else (0.0, 0.0)
        nlc = nlq = None
        if c == "M":
            cx, cy = a[0] + ox, a[1] + oy
            sx, sy = cx, cy
            res.append(("M", [cx, cy]))
        elif c == "L":
            cx, cy = a[0] + ox, a[1] + oy
            res.append(("L", [cx, cy]))
        elif c == "H":
            cx = a[0] + ox
            res.append(("L", [cx, cy]))
        elif c == "V":
            cy = a[0] + oy
            res.append(("L", [cx, cy]))
        elif c == "C":
            p = [a[0] + ox, a[1] + oy, a[2] + ox, a[3] + oy, a[4] + ox, a[5] + oy]
            res.append(("C", p))
            nlc = (p[2], p[3])
            cx, cy = p[4], p[5]
        elif c == "S":
            r = (2 * cx - lc[0], 2 * cy - lc[1]) if lc else (cx, cy)
            p = [r[0], r[1], a[0] + ox, a[1] + oy, a[2] + ox, a[3] + oy]
            res.append(("C", p))
            nlc = (p[2], p[3])
            cx, cy = p[4], p[5]
        elif c == "Q":
            p = [a[0] + ox, a[1] + oy, a[2] + ox, a[3] + oy]
            res.append(("Q", p))
            nlq = (p[0], p[1])
            cx, cy = p[2], p[3]
        elif c == "T":
            r = (2 * cx - lq[0], 2 * cy - lq[1]) if lq else (cx, cy)
            p = [r[0], r[1], a[0] + ox, a[1] + oy]
            res.append(("Q", p))
            nlq = r
            cx, cy = p[2], p[3]
        elif c == "A":
            p = [a[0], a[1], a[2], a[3], a[4], a[5] + ox, a[6] + oy]
            res.append(("A", p))
            cx, cy = p[5], p[6]
        elif c == "Z":
            res.append(("Z", []))
            cx, cy = sx, sy
        lc, lq = nlc, nlq
    return res


def fmt(v):
    s = ("%.3f" % v).rstrip("0").rstrip(".")
    return "0" if s in ("", "-0") else s


def path_str(segs):
    out = []
    for c, p in segs:
        if c == "A":
            out.append("A%s %s %s %d %d %s %s" % (fmt(p[0]), fmt(p[1]), fmt(p[2]), p[3], p[4], fmt(p[5]), fmt(p[6])))
        else:
            out.append(c + " ".join(fmt(v) for v in p))
    return "".join(out)


K = 2.0 / 3.0


def snap(v):
    """24 grid -> the 16 grid's half-pixel lattice (ends and straight edges on x.5)."""
    return math.floor(v * K) + 0.5


def snap_int(v):
    return float(round(v * K))


def r_half(v, step=0.5, low=0.5):
    return max(low, round(v * K / step) * step)


def derive_path(d):
    segs = absolutize(parse_path(d))
    out, prev, pd = [], (0.0, 0.0), (0.0, 0.0)
    for c, p in segs:
        if c == "Z":
            out.append(("Z", []))
            continue
        ax, ay = p[-2], p[-1]
        nx, ny = snap(ax), snap(ay)
        dd = (nx - ax * K, ny - ay * K)
        if c in ("M", "L"):
            out.append((c, [nx, ny]))
        elif c == "C":
            out.append(("C", [p[0] * K + pd[0], p[1] * K + pd[1], p[2] * K + dd[0], p[3] * K + dd[1], nx, ny]))
        elif c == "Q":
            out.append(("Q", [p[0] * K + (pd[0] + dd[0]) / 2, p[1] * K + (pd[1] + dd[1]) / 2, nx, ny]))
        elif c == "A":
            out.append(("A", [r_half(p[0]), r_half(p[1]), p[2], int(p[3]), int(p[4]), nx, ny]))
        pd = dd
    return path_str(out)


ATTR = re.compile(r'([a-zA-Z:-]+)="([^"]*)"')


def el_parts(el):
    tag = re.match(r"<\s*(\w+)", el).group(1)
    return tag, dict(ATTR.findall(el))


def el_build(tag, attrs):
    return "<%s %s/>" % (tag, " ".join('%s="%s"' % (k, v) for k, v in attrs.items()))


FILLED = {"dot", "hole", "ghost", "level", "grad"}


def derive_el(role, el):
    tag, a = el_parts(el)
    filled = role in FILLED
    if "transform" in a:
        a["transform"] = re.sub(NUM, lambda m: fmt(float(m.group()) * K), a["transform"], count=0)
        # the angle was scaled too: put it back
        m = re.match(r"rotate\(([-\d.]+)", a["transform"])
        if m:
            ang = round(float(m.group(1)) / K, 2)
            a["transform"] = "rotate(%s%s" % (fmt(ang), a["transform"][m.end():])
    if "stroke-dasharray" in a:
        a["stroke-dasharray"] = " ".join(fmt(float(v) * K) for v in re.findall(NUM, a["stroke-dasharray"]))
    if tag == "path":
        a["d"] = derive_path(a["d"])
    elif tag == "circle":
        a["cx"], a["cy"] = fmt(snap(float(a["cx"]))), fmt(snap(float(a["cy"])))
        a["r"] = fmt(r_half(float(a["r"]), 0.25 if filled else 0.5))
    elif tag == "ellipse":
        a["cx"], a["cy"] = fmt(snap(float(a["cx"]))), fmt(snap(float(a["cy"])))
        a["rx"], a["ry"] = fmt(r_half(float(a["rx"]))), fmt(r_half(float(a["ry"])))
    elif tag == "rect":
        x, y, w, h = (float(a[k]) for k in ("x", "y", "width", "height"))
        if filled:
            a["x"], a["y"] = fmt(snap_int(x)), fmt(snap_int(y))
        else:
            a["x"], a["y"] = fmt(snap(x)), fmt(snap(y))
        a["width"], a["height"] = fmt(max(1.0, snap_int(w))), fmt(max(1.0, snap_int(h)))
        if "rx" in a:
            a["rx"] = fmt(max(0.0, round(float(a["rx"]) * K * 4) / 4))
    return el_build(tag, a)


def derive16(parts):
    return [(role, derive_el(role, el)) for role, el in parts]


# ---------------------------------------------------------------- painting (one colour plus opacity)


def with_(el, attrs):
    base = el[:-2].rstrip() if el.endswith("/>") else el
    return "%s %s/>" % (base, attrs) if attrs else base + "/>"


def radius(el, factor=RADIUS):
    if not el.startswith("<rect"):
        return el
    tag, a = el_parts(el)
    if "rx" not in a:
        return el
    new = min(float(a["rx"]) * factor, min(float(a["width"]), float(a["height"])) * 0.5)
    a["rx"] = fmt(new)
    return el_build(tag, a)


def paint(parts, grid, mode="none", prefix="i"):
    """(defs, body) of one icon. mode: 'none' = the normal form (bodies outlined), 'solid' = the active form."""
    s = grid / 24.0
    sw = STROKE.get(grid, 2.0 * s)
    layers = [dict(drawn="", knocks="", over="", cuts="")]
    defs = ""
    gi = 0
    for role, el0 in parts:
        el = radius(el0)
        if role == "cut":
            layers[-1]["cuts"] += with_(el, 'fill="#000" stroke="#000" stroke-width="%s"' % fmt(sw))
            layers.append(dict(drawn="", knocks="", over="", cuts=""))
            continue
        L = layers[-1]
        knock_line = with_(el, 'fill="none" stroke="#000"')
        knock_fill = with_(el, 'fill="#000" stroke="none"')
        if role == "line":
            L["drawn"] += with_(el, 'fill="none"')
        elif role == "line2":
            L["drawn"] += with_(el, 'fill="none" stroke-opacity="%s"' % fmt(HIERARCHY))
        elif role == "faint":
            L["drawn"] += with_(el, 'fill="none" stroke-opacity="%s"' % fmt(FAINT))
        elif role == "body":
            L["drawn"] += with_(el, 'fill="currentColor"' if mode == "solid" else 'fill="none"')
        elif role == "frame":
            L["drawn"] += with_(el, 'fill="none"')
        elif role in ("dot", "level"):
            L["drawn"] += with_(el, 'fill="currentColor" stroke="none"')
        elif role == "ghost":
            L["drawn"] += with_(el, 'fill="currentColor" fill-opacity="%s" stroke="none"' % fmt(FAINT))
        elif role == "solid":
            L["drawn"] += with_(el, 'fill="currentColor"')
        elif role == "detail":
            if mode == "solid":
                L["knocks"] += knock_line
            else:
                L["drawn"] += with_(el, 'fill="none"')
        elif role == "hole":
            if mode == "solid":
                L["knocks"] += knock_fill
            else:
                L["drawn"] += with_(el, 'fill="currentColor" stroke="none"')
        elif role == "knock":
            L["knocks"] += knock_line
        elif role == "neg":
            L["knocks"] += with_(el, 'fill="none" stroke="#000" stroke-width="%s"' % fmt(sw + 2.4 * s))
            L["over"] += with_(el, 'fill="none"')
        elif role == "grad":
            gid = "%sg%d" % (prefix, gi)
            gi += 1
            _, a = el_parts(el)
            x0, x1 = float(a.get("x", 0)), float(a.get("x", 0)) + float(a.get("width", grid))
            defs += ('<linearGradient id="%s" gradientUnits="userSpaceOnUse" x1="%s" y1="0" x2="%s" y2="0">'
                     '<stop offset="0" stop-color="currentColor" stop-opacity="0"/>'
                     '<stop offset="1" stop-color="currentColor" stop-opacity="1"/></linearGradient>') % (gid, fmt(x0), fmt(x1))
            L["drawn"] += with_(el, 'fill="url(#%s)" stroke="none"' % gid)
        else:
            raise ValueError("unknown role %s" % role)
    full = 'x="-2" y="-2" width="%s" height="%s"' % (fmt(grid + 4), fmt(grid + 4))
    body = ""
    count = len(layers)
    for i, l in enumerate(layers):
        k = l["knocks"] + "".join(later["cuts"] for later in layers[i:count - 1])
        if not l["drawn"] and not l["over"]:
            continue
        if not k:
            body += l["drawn"]
        else:
            mid = "%sk%d" % (prefix, i)
            defs += '<mask id="%s" maskUnits="userSpaceOnUse" %s><rect %s fill="#fff" stroke="none"/>%s</mask>' % (mid, full, full, k)
            body += '<g mask="url(#%s)">%s</g>' % (mid, l["drawn"])
        if l["over"]:
            kk = "".join(later["cuts"] for later in layers[i:count - 1])
            if not kk:
                body += l["over"]
            else:
                mid = "%sn%d" % (prefix, i)
                defs += '<mask id="%s" maskUnits="userSpaceOnUse" %s><rect %s fill="#fff" stroke="none"/>%s</mask>' % (mid, full, full, kk)
                body += '<g mask="url(#%s)">%s</g>' % (mid, l["over"])
    return ("<defs>%s</defs>" % defs if defs else ""), body


def root_attrs(grid):
    return ('fill="none" stroke="currentColor" stroke-width="%s" stroke-linecap="round" stroke-linejoin="round"'
            % fmt(STROKE.get(grid, 2.0 * grid / 24.0)))


def standalone(parts, grid, mode="none"):
    defs, body = paint(parts, grid, mode, prefix="m")
    return ('<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="%d" viewBox="0 0 %d %d" %s>%s%s</svg>\n'
            % (grid, grid, grid, grid, root_attrs(grid), defs, body))




# Tray icons: fixed colours (a tray has no theme to tint them with). Colours are the Norse Voice
# "recording" and "warning" roles of nv-look.
TRAY_RECORDING = "#FF4D5E"
TRAY_PAUSED = "#F59E0B"


def tray_icons():
    """name -> svg text of the tray icon variants (24 grid, plain shapes, no stroke)."""
    head = '<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24">'
    return {
        "recording.svg": head + '<circle cx="12" cy="12" r="8" fill="%s"/></svg>\n' % TRAY_RECORDING,
        "paused.svg": head
        + '<rect x="5.5" y="4" width="5" height="16" rx="1.5" fill="%s"/>' % TRAY_PAUSED
        + '<rect x="13.5" y="4" width="5" height="16" rx="1.5" fill="%s"/></svg>\n' % TRAY_PAUSED,
    }


def sync(root, files, subs, check):
    """Brings the .svg files under root/<sub> in line with files (rel path -> text); returns the stale list."""
    stale = []
    for sub in subs:
        os.makedirs(os.path.join(root, sub), exist_ok=True)
        for f in sorted(os.listdir(os.path.join(root, sub))):
            if f.endswith(".svg") and "%s/%s" % (sub, f) not in files:
                stale.append("%s/%s (no source)" % (sub, f))
                if not check:
                    os.remove(os.path.join(root, sub, f))
    for rel, text in sorted(files.items()):
        path = os.path.join(root, rel)
        old = open(path, encoding="utf-8").read() if os.path.exists(path) else None
        if old != text:
            stale.append(rel)
            if not check:
                with open(path, "w", encoding="utf-8") as fh:
                    fh.write(text)
    return stale


def main():
    check = "--check" in sys.argv[1:]
    m24 = load_glyphs(os.path.join(HERE, "glyphs-24.txt"))
    hand16 = load_glyphs(os.path.join(HERE, "glyphs-16.txt"))
    unknown = sorted(k for k in hand16 if k not in m24)
    if unknown:
        sys.exit("16 grid masters without a 24 grid master: %s" % unknown)
    files = {}
    for k, parts in m24.items():
        files["24/%s.svg" % k] = standalone(parts, 24)
        files["24-active/%s.svg" % k] = standalone(parts, 24, "solid")
        files["16/%s.svg" % k] = standalone(hand16.get(k) or derive16(parts), 16)
    stale = sync(OUT, files, ("24", "16", "24-active"), check)
    tray = {"tray/" + k: v for k, v in tray_icons().items()}
    stale += sync(os.path.dirname(OUT), tray, ("tray",), check)
    if check:
        if stale:
            sys.exit("out of date (run python3 -I tools/icons/make_icons.py): %s" % ", ".join(stale))
        print("icons up to date: %d (and %d tray icons)" % (len(m24), len(tray)))
    else:
        print("icons: %d (16 grid hand-tuned: %d), files changed: %d" % (len(m24), len(hand16), len(stale)))


if __name__ == "__main__":
    main()

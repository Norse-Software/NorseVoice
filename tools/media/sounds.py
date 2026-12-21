"""Everything the pictures need that is not the app: two made-up voices and a backdrop.

No recording of a person is used. The "voices" are sums of sine waves shaped like vowels, with
noise for consonants and breaths, so the waveforms, the meters and the clean up tools have
something speech-like to work on. They say nothing.
"""

import wave

import numpy as np

RATE = 48000
VOWELS = np.array(
    [(730, 1090, 2440), (270, 2290, 3010), (300, 870, 2240), (530, 1840, 2480), (570, 840, 2410),
     (440, 1020, 2240), (660, 1720, 2410), (490, 1350, 1690)], float)


def _smooth(points, times, t):
    return np.interp(t, times, points)


def voice(seconds, seed, pitch, talk):
    """A voice that "speaks" during the `(start, end)` spans in `talk`, mono, about -16 dBFS RMS."""
    rng = np.random.default_rng(seed)
    n = int(seconds * RATE)
    out = np.zeros(n)
    noise = np.zeros(n)
    for start, end in talk:
        t = np.arange(int((end - start) * RATE)) / RATE
        syllables, at = [], 0.0
        while at < end - start - 0.12:
            length = rng.uniform(0.13, 0.26)
            syllables.append((at, length, rng.uniform(0.45, 1.0) * (1.25 if rng.random() < 0.25 else 1)))
            at += length + (rng.uniform(0.08, 0.2) if rng.random() < 0.16 else rng.uniform(0.0, 0.035))
        if not syllables:
            continue
        amp = np.zeros_like(t)
        for at, length, level in syllables:
            x = np.clip((t - at) / length, 0, 1)
            amp = np.maximum(amp, level * np.sin(np.pi * x) ** 0.6 * (x > 0) * (x < 1))
        mids = np.array([a + d / 2 for a, d, _ in syllables])
        shapes = VOWELS[rng.integers(0, len(VOWELS), len(mids))] * rng.uniform(0.94, 1.08, (len(mids), 1))
        f0 = pitch * _smooth(rng.uniform(0.88, 1.18, len(mids)), mids, t) * (1.08 - 0.16 * t / t[-1])
        phase = 2 * np.pi * np.cumsum(f0) / RATE
        part = np.zeros_like(t)
        formants = [_smooth(shapes[:, i], mids, t) for i in range(3)]
        for k in range(1, int(4200 / pitch)):
            f = k * f0
            gain = sum(
                g / (1 + ((f - fm) / bw) ** 2)
                for fm, bw, g in zip(formants, (70, 110, 170), (1.0, 0.55, 0.3))
            )
            part += gain / k**0.35 * np.sin(k * phase + k * 0.7)
        i = int(start * RATE)
        out[i : i + len(t)] += part * amp
        # Consonants: short bursts of high noise between syllables.
        for at, length, _ in syllables:
            if rng.random() < 0.45:
                j, m = i + int(at * RATE), int(rng.uniform(0.03, 0.08) * RATE)
                m = min(m, n - j)
                noise[j : j + m] += rng.normal(0, 0.5, m) * np.hanning(m) * rng.uniform(0.3, 1)
        # A breath before the phrase.
        j = i - int(0.42 * RATE)
        if j > 0:
            m = int(0.3 * RATE)
            noise[j : j + m] += rng.normal(0, 0.12, m) * np.hanning(m)
    spec = np.fft.rfft(noise)
    freq = np.fft.rfftfreq(n, 1 / RATE)
    noise = np.fft.irfft(spec * np.exp(-(((freq - 5200) / 2600) ** 2)), n)
    out = out / (np.sqrt(np.mean(out[np.abs(out) > 1e-4] ** 2)) + 1e-9) * 0.17 + noise * 0.4
    out += rng.normal(0, 10 ** (-68 / 20), n)
    return np.tanh(out * 1.15) / 1.15


def interview(seconds):
    """Two voices that take turns, with pauses to tighten and a little talking over each other."""
    rng = np.random.default_rng(7)
    host, guest, at, mine = [], [], 0.7, True
    while at < seconds - 1.5:
        for _ in range(int(rng.integers(2, 4))):
            length = min(rng.uniform(1.3, 3.0), seconds - at - 0.4)
            if length < 0.4:
                break
            (host if mine else guest).append((at, at + length))
            at += length + rng.uniform(0.28, 0.6)
        at += rng.uniform(-0.25, 0.35)
        mine = not mine
    return voice(seconds, 11, 112.0, host), voice(seconds, 23, 196.0, guest) * 0.85


def write(path, mono):
    data = (np.clip(mono, -1, 1) * 32767).astype("<i2")
    with wave.open(str(path), "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(data.tobytes())


def backdrop(path, width, height):
    """A drawn night sky with northern lights, as the desktop behind the window."""
    from PIL import Image, ImageFilter

    w, h = width // 2, height // 2
    y, x = np.mgrid[0:h, 0:w] / np.array([h, w]).reshape(2, 1, 1)
    sky = np.array([10, 12, 28.0]) * (1 - y[..., None]) + np.array([24, 20, 48.0]) * y[..., None]
    for base, amp, freq, phase, colour, height_ in (
        (0.52, 0.10, 1.3, 0.4, (92, 74, 210), 0.34),
        (0.40, 0.13, 1.8, 2.1, (60, 196, 190), 0.26),
        (0.66, 0.07, 2.4, 4.0, (176, 84, 190), 0.24),
    ):
        edge = base + amp * np.sin(2 * np.pi * (freq * x + phase)) + 0.03 * np.sin(17 * x + phase)
        above = edge - y
        glow = np.where(above > 0, np.exp(-above / height_), np.exp(above / 0.03))
        rays = 0.72 + 0.28 * np.sin(60 * x + 9 * np.sin(5 * x + phase))
        sky += glow[..., None] * rays[..., None] * np.array(colour, float) * 0.46
    rng = np.random.default_rng(3)
    for sx, sy, b in zip(rng.random(240), rng.random(240) ** 1.6 * 0.42, rng.random(240)):
        sky[int(sy * h), int(sx * w)] += 170 * b
    img = Image.fromarray(np.clip(sky, 0, 255).astype("uint8")).filter(ImageFilter.GaussianBlur(0.7))
    img.resize((width, height), Image.LANCZOS).save(path)

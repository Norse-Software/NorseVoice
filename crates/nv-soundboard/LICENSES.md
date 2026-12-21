# Third-Party Licenses & SB0 Verification (`nv-soundboard`)

Norse Voice is licensed under **GPL-3.0-or-later** (CONTRIBUTING.md, Decision D10).

## SB0: `symphonia` 0.6 License Verification

Verified against `Cargo.lock` and the Cargo registry source tree for all 16 `symphonia` 0.6.1 crates:

- **Main crate:** `symphonia` `0.6.1`
- **Subcrates in `Cargo.lock`:**
  - `symphonia-bundle-flac` `0.6.1`
  - `symphonia-bundle-mp3` `0.6.1`
  - `symphonia-codec-aac` `0.6.1`
  - `symphonia-codec-adpcm` `0.6.1`
  - `symphonia-codec-alac` `0.6.1`
  - `symphonia-codec-pcm` `0.6.1`
  - `symphonia-codec-vorbis` `0.6.1`
  - `symphonia-common` `0.6.1`
  - `symphonia-core` `0.6.1`
  - `symphonia-format-caf` `0.6.1`
  - `symphonia-format-isomp4` `0.6.1`
  - `symphonia-format-mkv` `0.6.1`
  - `symphonia-format-ogg` `0.6.1`
  - `symphonia-format-riff` `0.6.1`
  - `symphonia-metadata` `0.6.1`
- **SPDX License (`Cargo.toml`):** `MPL-2.0` on every crate.
- **Source headers & `LICENSE` check:** Every source header uses MPL-2.0 Exhibit A (`https://mozilla.org/MPL/2.0/`). None of the 16 crates attach MPL-2.0 Exhibit B (`"Incompatible With Secondary Licenses"`). Both `symphonia` and `symphonia-core` also carry `#![forbid(unsafe_code)]`.
- **Compatibility verdict:** Under MPL-2.0 §3.3, `symphonia` 0.6.1 is **compatible with `GPL-3.0-or-later`** and may be used as a production dependency in `nv-soundboard` (SB2 decoding/import).

## Dependencies Used in SB1 & SB2

| Crate | Version | License | Role |
|---|---|---|---|
| `ebur128` | `0.1.11` | `MIT` | EBU R128 loudness (`I`, `M`) and 4× true-peak measurement |
| `serde` / `toml` | `1.x` | `MIT OR Apache-2.0` | Versioned `bank.toml` (`schema = 1`) serialization |
| `nv-look` | workspace | `GPL-3.0-or-later` | Norse semantic palette tokens (`Pack`, `Tokens`, `Rgb`) |
| `symphonia` | `0.6.1` | `MPL-2.0` (Exhibit A only) | WAV/PCM, FLAC, MP3, Vorbis, AIFF, CAF, ALAC, AAC-LC decoding |
| `opus` (`opusic-sys`) | `0.4` | `MIT OR Apache-2.0` / `BSD-3-Clause` | Ogg Opus decoding (`libopus`) |
| `ogg` | `0.9` | `BSD-3-Clause` | Ogg container demuxing for `.opus` |
| `sha2` | `0.11` | `MIT OR Apache-2.0` | Content-addressed SHA-256 clip hashing |

## Bundled Sound Assets Policy (D17.33 & `07-soundboard.md` §8)

- Empty initial board with one locally synthesized test tone only (no third-party sound packs).
- Never bundle CC BY-NC, CC BY-SA 4.0, proprietary vendor sounds, or commercial royalty-free packs forbidding redistribution.
- Never use trademarked product names ("RØDE", "SMART Pads", "Stream Deck", "Farrago", "Soundpad") in code, UI labels, or assets.

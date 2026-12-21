//! "Generate a sound…" (D17.44): short sounds made by code in Norse Voice, from a fixed list of
//! recipes (censor beep, countdown, ding, swoosh and so on), with a few controls each.
//!
//! Nothing here is a sound file: every recipe is a small, deterministic program (a fixed noise
//! seed per recipe), so the same recipe and controls always give the same samples, and the tests
//! pin the SHA-256 of each recipe's output. The result is 48 kHz stereo `f32`, with short fades
//! so it never clicks, and a peak of at most -1 dBTP.
//!
//! [`generate_clip`] stores the sound like an imported one: a WAV file in the clips folder named
//! by its SHA-256, measured for the -18 LUFS normalization, with the name, license
//! ([`GENERATED_LICENSE`]) and origin both on the [`ClipRef`] and inside the WAV file (a RIFF
//! `LIST`/`INFO` chunk), so a generated sound that sits in the library without a pad still shows
//! its name and license ([`read_generated_info`]).

use crate::decode::{CHANNELS, DecodeLimits, SAMPLE_RATE, decode_bytes, encode_wav_pcm16};
use crate::error::{Result, SoundboardError};
use crate::library::{sha256_bytes, store_unique_clip_bytes};
use crate::loudness::{NormalizationConfig, analyze_and_plan, measure_clip_loudness};
use crate::model::{ClipRef, ClipStorage, LoudnessMetadata};
use std::f64::consts::{PI, TAU};
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// The license every generated sound gets. Made by Norse Voice from code, so nobody else holds a
/// right to it. (Not "by …": a license naming "BY" asks for credit in the credit text.)
pub const GENERATED_LICENSE: &str = "CC0, generated with Norse Voice";

/// The author every generated sound gets.
pub const GENERATED_AUTHOR: &str = "Norse Voice";

/// The tag every generated sound gets (the recipe id is the second tag).
pub const GENERATED_TAG: &str = "generated";

/// The software name written into the WAV file; [`read_generated_info`] trusts only files that
/// carry it.
const SOFTWARE: &str = "Norse Voice sound generator";

/// Pitch control range in semitones (0 is the recipe's own pitch).
pub const PITCH_RANGE: (f32, f32) = (-12.0, 12.0);

/// Brightness control range in percent (50 is the recipe's own colour).
pub const BRIGHTNESS_RANGE: (f32, f32) = (0.0, 100.0);

/// Default brightness in percent.
pub const DEFAULT_BRIGHTNESS: f32 = 50.0;

/// Highest sample peak a sound is scaled to before the true-peak check (-3 dBFS).
const PEAK_TARGET: f64 = 0.707_945_784_384_137_9;

/// The highest true peak a generated sound may have, in dBTP.
pub const MAX_TRUE_PEAK_DBTP: f64 = -1.0;

const FS: f64 = SAMPLE_RATE as f64;

/// A recipe for a generated sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Recipe {
    /// A steady 1 kHz bleep to cover a word.
    CensorBeep,
    /// Three short pips and a long one ("3, 2, 1, go").
    Countdown,
    /// One bell-like ding.
    Ding,
    /// A whoosh of filtered noise that sweeps up and down, left to right.
    Swoosh,
    /// Rising noise and tone that build up to a moment.
    Riser,
    /// A deep drum hit with a pitch drop.
    DrumHit,
    /// "Ba-dum-tss": two drum hits and a cymbal, after a joke.
    Rimshot,
    /// A harsh two-part buzz for a wrong answer.
    WrongBuzzer,
    /// Two rising chime notes for a right answer.
    CorrectChime,
    /// A falling sci-fi zap.
    Laser,
    /// A short, round pop.
    Pop,
    /// Crackling radio noise.
    RadioStatic,
    /// Many short filtered claps; like applause, never a real audience.
    Applause,
}

/// What a recipe is and what its controls take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecipeInfo {
    /// The recipe.
    pub recipe: Recipe,
    /// Stable id (`censor-beep`), used by the service, the CLI and MCP.
    pub id: &'static str,
    /// Name to show, also the clip's title and the pad's label.
    pub name: &'static str,
    /// One line about the sound.
    pub description: &'static str,
    /// Default length in milliseconds.
    pub default_length_ms: u32,
    /// Shortest length in milliseconds.
    pub min_length_ms: u32,
    /// Longest length in milliseconds.
    pub max_length_ms: u32,
    /// What the brightness control does for this recipe.
    pub brightness_does: &'static str,
}

/// Every recipe, in the order the app lists them.
pub const RECIPES: &[RecipeInfo] = &[
    RecipeInfo {
        recipe: Recipe::CensorBeep,
        id: "censor-beep",
        name: "Censor beep",
        description: "A steady 1 kHz bleep to cover a word.",
        default_length_ms: 1_000,
        min_length_ms: 100,
        max_length_ms: 10_000,
        brightness_does: "adds harmonics (a harder beep)",
    },
    RecipeInfo {
        recipe: Recipe::Countdown,
        id: "countdown",
        name: "Countdown",
        description: "Three short pips and a long one: 3, 2, 1, go.",
        default_length_ms: 3_600,
        min_length_ms: 1_200,
        max_length_ms: 7_200,
        brightness_does: "adds harmonics to the pips",
    },
    RecipeInfo {
        recipe: Recipe::Ding,
        id: "ding",
        name: "Ding",
        description: "One bell-like ding.",
        default_length_ms: 1_500,
        min_length_ms: 300,
        max_length_ms: 5_000,
        brightness_does: "makes the upper bell tones stronger",
    },
    RecipeInfo {
        recipe: Recipe::Swoosh,
        id: "swoosh",
        name: "Swoosh",
        description: "Filtered noise that sweeps up and down, left to right.",
        default_length_ms: 700,
        min_length_ms: 200,
        max_length_ms: 3_000,
        brightness_does: "sweeps higher",
    },
    RecipeInfo {
        recipe: Recipe::Riser,
        id: "riser",
        name: "Riser",
        description: "Rising noise and tone that build up to a moment.",
        default_length_ms: 3_000,
        min_length_ms: 1_000,
        max_length_ms: 10_000,
        brightness_does: "rises to a higher, airier top",
    },
    RecipeInfo {
        recipe: Recipe::DrumHit,
        id: "drum-hit",
        name: "Drum hit",
        description: "A deep drum hit with a pitch drop.",
        default_length_ms: 500,
        min_length_ms: 150,
        max_length_ms: 2_000,
        brightness_does: "adds a sharper click at the start",
    },
    RecipeInfo {
        recipe: Recipe::Rimshot,
        id: "rimshot",
        name: "Rimshot",
        description: "Ba-dum-tss: two drum hits and a cymbal, after a joke.",
        default_length_ms: 1_600,
        min_length_ms: 1_000,
        max_length_ms: 3_000,
        brightness_does: "makes the cymbal brighter",
    },
    RecipeInfo {
        recipe: Recipe::WrongBuzzer,
        id: "wrong-buzzer",
        name: "Wrong buzzer",
        description: "A harsh two-part buzz for a wrong answer.",
        default_length_ms: 800,
        min_length_ms: 300,
        max_length_ms: 3_000,
        brightness_does: "makes the buzz harsher",
    },
    RecipeInfo {
        recipe: Recipe::CorrectChime,
        id: "correct-chime",
        name: "Correct chime",
        description: "Two rising chime notes for a right answer.",
        default_length_ms: 900,
        min_length_ms: 400,
        max_length_ms: 3_000,
        brightness_does: "adds overtones to the notes",
    },
    RecipeInfo {
        recipe: Recipe::Laser,
        id: "laser",
        name: "Laser zap",
        description: "A falling sci-fi zap.",
        default_length_ms: 400,
        min_length_ms: 100,
        max_length_ms: 2_000,
        brightness_does: "adds harmonics (a buzzier zap)",
    },
    RecipeInfo {
        recipe: Recipe::Pop,
        id: "pop",
        name: "Pop",
        description: "A short, round pop.",
        default_length_ms: 120,
        min_length_ms: 40,
        max_length_ms: 500,
        brightness_does: "adds a click to the start",
    },
    RecipeInfo {
        recipe: Recipe::RadioStatic,
        id: "radio-static",
        name: "Radio static",
        description: "Crackling radio noise.",
        default_length_ms: 2_000,
        min_length_ms: 300,
        max_length_ms: 10_000,
        brightness_does: "opens up the noise band",
    },
    RecipeInfo {
        recipe: Recipe::Applause,
        id: "applause",
        name: "Applause (synthetic)",
        description: "Many short filtered claps. Like applause, but never a real audience.",
        default_length_ms: 4_000,
        min_length_ms: 1_000,
        max_length_ms: 10_000,
        brightness_does: "makes the claps sharper",
    },
];

impl Recipe {
    /// What the recipe is and what its controls take.
    pub fn info(self) -> &'static RecipeInfo {
        RECIPES
            .iter()
            .find(|r| r.recipe == self)
            .expect("every recipe is in RECIPES")
    }

    /// The stable id.
    pub fn id(self) -> &'static str {
        self.info().id
    }

    /// The recipe with this id (case-insensitive; `_` and spaces count as `-`).
    pub fn from_id(id: &str) -> Result<Self> {
        let wanted: String = id
            .trim()
            .chars()
            .map(|c| match c {
                '_' | ' ' => '-',
                c => c.to_ascii_lowercase(),
            })
            .collect();
        RECIPES
            .iter()
            .find(|r| r.id == wanted)
            .map(|r| r.recipe)
            .ok_or_else(|| {
                let ids: Vec<&str> = RECIPES.iter().map(|r| r.id).collect();
                SoundboardError::Synth(format!(
                    "There is no sound recipe called {id:?}. The recipes are: {}.",
                    ids.join(", ")
                ))
            })
    }

    /// The fixed noise seed of the recipe (the same output every time).
    fn seed(self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self.id().bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h | 1
    }
}

/// The controls of a recipe. `None` takes the recipe's default.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SynthParams {
    /// Length in milliseconds (per recipe, see [`RecipeInfo`]).
    pub length_ms: Option<u32>,
    /// Pitch in semitones, [`PITCH_RANGE`] (0 = the recipe's own pitch).
    pub pitch: Option<f32>,
    /// Brightness in percent, [`BRIGHTNESS_RANGE`] (50 = the recipe's own colour).
    pub brightness: Option<f32>,
}

/// The controls as they were used: checked, with the defaults filled in. Pitch is rounded to a
/// tenth of a semitone and brightness to a whole percent, so the same settings always give the
/// same sound.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ResolvedParams {
    /// Length in milliseconds.
    pub length_ms: u32,
    /// Pitch in semitones.
    pub pitch: f32,
    /// Brightness in percent.
    pub brightness: f32,
}

impl SynthParams {
    /// Checks the controls against the recipe's limits and fills in the defaults.
    pub fn resolve(&self, recipe: Recipe) -> Result<ResolvedParams> {
        let info = recipe.info();
        let length_ms = self.length_ms.unwrap_or(info.default_length_ms);
        if !(info.min_length_ms..=info.max_length_ms).contains(&length_ms) {
            return Err(SoundboardError::Synth(format!(
                "The length of {} must be {} to {} ms.",
                info.name, info.min_length_ms, info.max_length_ms
            )));
        }
        let pitch = self.pitch.unwrap_or(0.0);
        if !pitch.is_finite() || !(PITCH_RANGE.0..=PITCH_RANGE.1).contains(&pitch) {
            return Err(SoundboardError::Synth(format!(
                "The pitch must be {} to {} semitones.",
                PITCH_RANGE.0, PITCH_RANGE.1
            )));
        }
        let brightness = self.brightness.unwrap_or(DEFAULT_BRIGHTNESS);
        if !brightness.is_finite()
            || !(BRIGHTNESS_RANGE.0..=BRIGHTNESS_RANGE.1).contains(&brightness)
        {
            return Err(SoundboardError::Synth(format!(
                "The brightness must be {} to {} percent.",
                BRIGHTNESS_RANGE.0, BRIGHTNESS_RANGE.1
            )));
        }
        Ok(ResolvedParams {
            length_ms,
            pitch: (pitch * 10.0).round() / 10.0,
            brightness: brightness.round(),
        })
    }
}

/// A sound made from a recipe: 48 kHz stereo interleaved `f32`.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedSound {
    /// The recipe.
    pub recipe: Recipe,
    /// The controls used.
    pub params: ResolvedParams,
    /// Interleaved stereo samples at [`SAMPLE_RATE`].
    pub samples: Vec<f32>,
}

impl GeneratedSound {
    /// Length in milliseconds.
    pub fn duration_ms(&self) -> u64 {
        (self.samples.len() as u64 / u64::from(CHANNELS)) * 1_000 / u64::from(SAMPLE_RATE)
    }

    /// The name to show (the recipe's name).
    pub fn title(&self) -> &'static str {
        self.recipe.info().name
    }

    /// Where the sound came from, in one line.
    pub fn origin(&self) -> String {
        format!(
            "Generated by Norse Voice from the {:?} recipe (length {} ms, pitch {:+.1} semitones, \
             brightness {}%).",
            self.recipe.id(),
            self.params.length_ms,
            self.params.pitch,
            self.params.brightness
        )
    }

    /// The tags the clip gets.
    pub fn tags(&self) -> Vec<String> {
        vec![GENERATED_TAG.to_owned(), self.recipe.id().to_owned()]
    }

    /// The sound as a 16-bit PCM WAV file with the name, license, author, tags and origin in a
    /// `LIST`/`INFO` chunk.
    pub fn wav_bytes(&self) -> Result<Vec<u8>> {
        let plain = encode_wav_pcm16(&self.samples, CHANNELS, SAMPLE_RATE)?;
        let info = InfoChunk {
            title: self.title().to_owned(),
            license: GENERATED_LICENSE.to_owned(),
            author: GENERATED_AUTHOR.to_owned(),
            comment: self.origin(),
            tags: self.tags(),
        };
        Ok(insert_info_chunk(&plain, &info))
    }

    /// SHA-256 of the samples as a plain 16-bit WAV (no info chunk); what the fixed tests pin.
    pub fn pcm_sha256(&self) -> Result<String> {
        Ok(sha256_bytes(&encode_wav_pcm16(
            &self.samples,
            CHANNELS,
            SAMPLE_RATE,
        )?))
    }
}

/// Makes the sound of `recipe` with `params`. Pure: the same input always gives the same samples.
pub fn synthesize(recipe: Recipe, params: &SynthParams) -> Result<GeneratedSound> {
    let p = params.resolve(recipe)?;
    let frames = (u64::from(p.length_ms) * u64::from(SAMPLE_RATE) / 1_000) as usize;
    let ctx = Ctx {
        frames,
        len_s: frames as f64 / FS,
        ratio: 2f64.powf(f64::from(p.pitch) / 12.0),
        bright: f64::from(p.brightness) / 100.0,
        rng: Rng::new(recipe.seed()),
    };
    let (mut left, mut right) = match recipe {
        Recipe::CensorBeep => mono(censor_beep(ctx)),
        Recipe::Countdown => mono(countdown(ctx)),
        Recipe::Ding => mono(ding(ctx)),
        Recipe::Swoosh => swoosh(ctx),
        Recipe::Riser => riser(ctx),
        Recipe::DrumHit => mono(drum_hit(ctx)),
        Recipe::Rimshot => mono(rimshot(ctx)),
        Recipe::WrongBuzzer => mono(wrong_buzzer(ctx)),
        Recipe::CorrectChime => mono(correct_chime(ctx)),
        Recipe::Laser => mono(laser(ctx)),
        Recipe::Pop => mono(pop(ctx)),
        Recipe::RadioStatic => mono(radio_static(ctx)),
        Recipe::Applause => applause(ctx),
    };
    finish(&mut left, &mut right);
    let mut samples = Vec::with_capacity(frames * 2);
    for (l, r) in left.iter().zip(&right) {
        samples.push(*l as f32);
        samples.push(*r as f32);
    }
    limit_true_peak(&mut samples)?;
    Ok(GeneratedSound {
        recipe,
        params: p,
        samples,
    })
}

/// A generated sound stored in the clips folder, ready for a pad or the library.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedClip {
    /// The clip reference (copied into the clips folder, with name, license, author and tags).
    pub clip: ClipRef,
    /// The loudness measurement and normalization plan (-18 LUFS / -1 dBTP).
    pub loudness: LoudnessMetadata,
    /// The name to show (also the pad label).
    pub title: String,
    /// The recipe and controls used.
    pub params: ResolvedParams,
    /// The recipe.
    pub recipe: Recipe,
}

/// Makes the sound and stores it in `clips_dir` the way an imported clip is stored: a WAV named
/// by its SHA-256 (an identical file is reused, nothing is overwritten), decoded again to check
/// it, and measured for the -18 LUFS normalization.
pub fn generate_clip(
    recipe: Recipe,
    params: &SynthParams,
    clips_dir: &Path,
) -> Result<GeneratedClip> {
    let sound = synthesize(recipe, params)?;
    let (clip, loudness) = store_generated(&sound, clips_dir)?;
    Ok(GeneratedClip {
        clip,
        loudness,
        title: sound.title().to_owned(),
        params: sound.params,
        recipe,
    })
}

/// Stores an already made sound (see [`generate_clip`]).
pub fn store_generated(
    sound: &GeneratedSound,
    clips_dir: &Path,
) -> Result<(ClipRef, LoudnessMetadata)> {
    let wav = sound.wav_bytes()?;
    let sha256 = sha256_bytes(&wav);
    let decoded = decode_bytes(&wav, Some("wav"), DecodeLimits::default())?;
    let loudness = analyze_and_plan(
        &decoded.samples,
        decoded.channels,
        decoded.sample_rate,
        0,
        None,
        &NormalizationConfig::default(),
    )?;
    let path = store_unique_clip_bytes(
        clips_dir,
        &sha256,
        "wav",
        &wav,
        DecodeLimits::default().max_file_bytes,
    )?;
    let clip = ClipRef {
        path,
        storage: ClipStorage::Copied,
        original_name: Some(format!("{}.wav", sound.title())),
        sha256: Some(sha256),
        duration_ms: Some(decoded.duration_ms()),
        license: Some(GENERATED_LICENSE.to_owned()),
        author: Some(GENERATED_AUTHOR.to_owned()),
        source_url: None,
        tags: sound.tags(),
    };
    clip.validate("<generate>")?;
    Ok((clip, loudness))
}

/// The loudness plan of a sound that is not stored (for a preview at the level a pad would play).
pub fn plan_generated(sound: &GeneratedSound) -> Result<LoudnessMetadata> {
    analyze_and_plan(
        &sound.samples,
        CHANNELS,
        SAMPLE_RATE,
        0,
        None,
        &NormalizationConfig::default(),
    )
}

// ----- The info chunk inside the WAV file -----

/// Name, license and origin of a generated sound, as written into its WAV file.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InfoChunk {
    /// Title (`INAM`).
    pub title: String,
    /// License (`ICOP`).
    pub license: String,
    /// Author (`IART`).
    pub author: String,
    /// Where it came from (`ICMT`).
    pub comment: String,
    /// Tags (`IKEY`, separated by `; `).
    pub tags: Vec<String>,
}

fn push_info_field(out: &mut Vec<u8>, id: &[u8; 4], text: &str) {
    let mut bytes: Vec<u8> = text
        .bytes()
        .filter(|b| *b != 0)
        .take(1_000)
        .collect::<Vec<u8>>();
    bytes.push(0);
    out.extend_from_slice(id);
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(&bytes);
    if bytes.len() % 2 == 1 {
        out.push(0);
    }
}

/// Puts a `LIST`/`INFO` chunk between the `fmt ` and `data` chunks of a plain 44-byte-header WAV.
fn insert_info_chunk(plain: &[u8], info: &InfoChunk) -> Vec<u8> {
    let mut list = Vec::new();
    list.extend_from_slice(b"INFO");
    push_info_field(&mut list, b"INAM", &info.title);
    push_info_field(&mut list, b"IART", &info.author);
    push_info_field(&mut list, b"ICOP", &info.license);
    push_info_field(&mut list, b"ICMT", &info.comment);
    push_info_field(&mut list, b"IKEY", &info.tags.join("; "));
    push_info_field(&mut list, b"ISFT", SOFTWARE);
    let mut out = Vec::with_capacity(plain.len() + list.len() + 8);
    out.extend_from_slice(&plain[..36]);
    out.extend_from_slice(b"LIST");
    out.extend_from_slice(&(list.len() as u32).to_le_bytes());
    out.extend_from_slice(&list);
    out.extend_from_slice(&plain[36..]);
    let riff = (out.len() - 8) as u32;
    out[4..8].copy_from_slice(&riff.to_le_bytes());
    out
}

/// Reads the name, license and origin from a WAV file that the sound generator made. `None` for
/// any other file (or a file it cannot read). Reads only the first 64 KiB.
pub fn read_generated_info(path: &Path) -> Option<InfoChunk> {
    let mut head = Vec::with_capacity(4_096);
    File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    parse_generated_info(&head)
}

fn parse_generated_info(head: &[u8]) -> Option<InfoChunk> {
    if head.len() < 12 || &head[..4] != b"RIFF" || &head[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12;
    while pos + 8 <= head.len() {
        let id = &head[pos..pos + 4];
        let size = u32::from_le_bytes(head[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        if id == b"data" {
            return None;
        }
        if id == b"LIST" && body + 4 <= head.len() && &head[body..body + 4] == b"INFO" {
            let end = body.checked_add(size)?.min(head.len());
            let mut info = InfoChunk::default();
            let mut software = String::new();
            let mut p = body + 4;
            while p + 8 <= end {
                let fid = &head[p..p + 4];
                let fsize = u32::from_le_bytes(head[p + 4..p + 8].try_into().ok()?) as usize;
                let fbody = p + 8;
                let fend = fbody.checked_add(fsize)?.min(end);
                let text: String = String::from_utf8_lossy(&head[fbody..fend])
                    .trim_end_matches('\0')
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                match fid {
                    b"INAM" => info.title = text,
                    b"IART" => info.author = text,
                    b"ICOP" => info.license = text,
                    b"ICMT" => info.comment = text,
                    b"IKEY" => {
                        info.tags = text
                            .split(';')
                            .map(|t| t.trim().to_lowercase())
                            .filter(|t| !t.is_empty())
                            .collect();
                    }
                    b"ISFT" => software = text,
                    _ => {}
                }
                p = fbody.saturating_add(fsize).saturating_add(fsize & 1);
            }
            return (software == SOFTWARE && !info.title.is_empty()).then_some(info);
        }
        pos = body.checked_add(size)? + (size & 1);
    }
    None
}

// ----- Building blocks -----

/// What every recipe gets.
struct Ctx {
    frames: usize,
    len_s: f64,
    /// Pitch as a frequency ratio.
    ratio: f64,
    /// Brightness, 0 to 1.
    bright: f64,
    rng: Rng,
}

/// xorshift64*: a small, fixed pseudo-random generator (no dependency, same numbers everywhere).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// Uniform in [0, 1).
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Uniform in [-1, 1).
    fn noise(&mut self) -> f64 {
        self.unit() * 2.0 - 1.0
    }
}

/// A biquad filter (RBJ cookbook), direct form I.
#[derive(Clone, Copy, Default)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    x1: f64,
    x2: f64,
    y1: f64,
    y2: f64,
}

#[derive(Clone, Copy)]
enum Shape {
    Low,
    High,
    Band,
}

impl Biquad {
    fn new(shape: Shape, freq: f64, q: f64) -> Self {
        let mut f = Biquad::default();
        f.set(shape, freq, q);
        f
    }

    fn set(&mut self, shape: Shape, freq: f64, q: f64) {
        let freq = freq.clamp(20.0, FS * 0.45);
        let w0 = TAU * freq / FS;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * q.max(0.05));
        let (b0, b1, b2) = match shape {
            Shape::Low => ((1.0 - cos) / 2.0, 1.0 - cos, (1.0 - cos) / 2.0),
            Shape::High => ((1.0 + cos) / 2.0, -(1.0 + cos), (1.0 + cos) / 2.0),
            Shape::Band => (alpha, 0.0, -alpha),
        };
        let a0 = 1.0 + alpha;
        self.b0 = b0 / a0;
        self.b1 = b1 / a0;
        self.b2 = b2 / a0;
        self.a1 = -2.0 * cos / a0;
        self.a2 = (1.0 - alpha) / a0;
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.b1 * self.x1 + self.b2 * self.x2
            - self.a1 * self.y1
            - self.a2 * self.y2;
        self.x2 = self.x1;
        self.x1 = x;
        self.y2 = self.y1;
        self.y1 = y;
        y
    }
}

fn mono(v: Vec<f64>) -> (Vec<f64>, Vec<f64>) {
    (v.clone(), v)
}

fn time(i: usize) -> f64 {
    i as f64 / FS
}

/// A raised-cosine edge: 0 at `x <= 0`, 1 at `x >= 1`.
fn smooth(x: f64) -> f64 {
    if x <= 0.0 {
        0.0
    } else if x >= 1.0 {
        1.0
    } else {
        0.5 - 0.5 * (PI * x).cos()
    }
}

/// A tone segment from `start` for `dur` seconds with `edge`-second soft edges (0 outside).
fn gate(t: f64, start: f64, dur: f64, edge: f64) -> f64 {
    let u = t - start;
    if u < 0.0 || u > dur {
        return 0.0;
    }
    smooth(u / edge) * smooth((dur - u) / edge)
}

/// A band-limited sawtooth from its phase (radians): harmonics up to 0.45 of the sample rate
/// (at most 80), with a gentle low-pass at `cutoff`.
fn saw(phase: f64, f0: f64, cutoff: f64) -> f64 {
    let n = ((FS * 0.45 / f0).floor() as usize).clamp(1, 80);
    let (s1, c1) = phase.sin_cos();
    let mut prev = 0.0;
    let mut cur = s1;
    let mut sum = 0.0;
    for k in 1..=n {
        let hz = f0 * k as f64;
        let w = 1.0 / (1.0 + (hz / cutoff).powi(2));
        sum += cur / k as f64 * w;
        let next = 2.0 * c1 * cur - prev;
        prev = cur;
        cur = next;
    }
    sum
}

/// DC removal, the short fades, and nothing that is not finite.
fn finish(left: &mut [f64], right: &mut [f64]) {
    for ch in [&mut *left, &mut *right] {
        // One-pole high-pass at about 15 Hz.
        let a = (-TAU * 15.0 / FS).exp();
        let (mut x1, mut y1) = (0.0, 0.0);
        for s in ch.iter_mut() {
            let x = if s.is_finite() { *s } else { 0.0 };
            let y = a * (y1 + x - x1);
            x1 = x;
            y1 = y;
            *s = y;
        }
        let n = ch.len();
        let fade_in = ((FS * 0.003) as usize).min(n / 4).max(1);
        let fade_out = ((FS * 0.012) as usize).min(n / 4).max(1);
        for (i, s) in ch.iter_mut().take(fade_in).enumerate() {
            *s *= smooth(i as f64 / fade_in as f64);
        }
        for (i, s) in ch.iter_mut().rev().take(fade_out).enumerate() {
            *s *= smooth(i as f64 / fade_out as f64);
        }
    }
}

/// Scales to a -3 dBFS sample peak, then down further if the true peak would be above -1 dBTP.
fn limit_true_peak(samples: &mut [f32]) -> Result<()> {
    let peak = samples.iter().fold(0.0f32, |m, s| m.max(s.abs()));
    if peak <= 0.0 {
        return Err(SoundboardError::Synth("The recipe made silence.".into()));
    }
    let g = (PEAK_TARGET / f64::from(peak)) as f32;
    for s in samples.iter_mut() {
        *s *= g;
    }
    let m = measure_clip_loudness(samples, CHANNELS, SAMPLE_RATE, 0, None)?;
    if let Some(tp) = m.true_peak_dbtp
        && tp > MAX_TRUE_PEAK_DBTP - 0.2
    {
        let g = 10f64.powf((MAX_TRUE_PEAK_DBTP - 0.3 - tp) / 20.0) as f32;
        for s in samples.iter_mut() {
            *s *= g;
        }
    }
    Ok(())
}

// ----- The recipes -----

fn censor_beep(c: Ctx) -> Vec<f64> {
    let f = 1_000.0 * c.ratio;
    let h = c.bright;
    (0..c.frames)
        .map(|i| {
            let ph = TAU * f * time(i);
            ph.sin() + h * (0.30 * (3.0 * ph).sin() + 0.15 * (5.0 * ph).sin())
        })
        .collect()
}

fn countdown(c: Ctx) -> Vec<f64> {
    let step = c.len_s / 3.6;
    let pip = (step * 0.12).clamp(0.06, 0.25);
    let pip_f = 880.0 * c.ratio;
    let go_f = 1_760.0 * c.ratio;
    let h = c.bright;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let mut s = 0.0;
            for k in 0..3 {
                let g = gate(t, step * f64::from(k), pip, 0.004);
                if g > 0.0 {
                    let ph = TAU * pip_f * t;
                    s += g * (ph.sin() + h * 0.35 * (2.0 * ph).sin());
                }
            }
            let go = gate(t, step * 3.0, c.len_s - step * 3.0, 0.004);
            if go > 0.0 {
                let ph = TAU * go_f * t;
                let decay = (-(t - step * 3.0) / (step * 0.8)).exp();
                s += go * (0.4 + 0.6 * decay) * (ph.sin() + h * 0.25 * (2.0 * ph).sin());
            }
            s
        })
        .collect()
}

fn ding(c: Ctx) -> Vec<f64> {
    let f0 = 1_046.5 * c.ratio;
    let partials = [
        (1.0, 1.0, 0.22),
        (2.0, 0.45, 0.15),
        (2.76, 0.30, 0.10),
        (5.40, 0.15, 0.06),
        (8.93, 0.08, 0.04),
    ];
    let lift = 0.2 + 1.6 * c.bright;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let mut s = 0.0;
            for (k, (r, a, d)) in partials.iter().enumerate() {
                let hz = f0 * r;
                if hz >= FS * 0.45 {
                    continue;
                }
                let amp = if k >= 2 { a * lift } else { *a };
                s += amp * (TAU * hz * t).sin() * (-t / (c.len_s * d)).exp();
            }
            s * smooth(t / 0.0015)
        })
        .collect()
}

fn swoosh(mut c: Ctx) -> (Vec<f64>, Vec<f64>) {
    let base = 300.0 * c.ratio;
    let span = 6.0 + 10.0 * c.bright;
    let mut f = Biquad::new(Shape::Band, base, 1.0);
    let (mut l, mut r) = (Vec::with_capacity(c.frames), Vec::with_capacity(c.frames));
    for i in 0..c.frames {
        let x = (i as f64 / c.frames as f64).powf(0.8);
        let rise = (PI * x).sin();
        if i % 16 == 0 {
            f.set(Shape::Band, base * span.powf(rise), 1.0);
        }
        let s = f.run(c.rng.noise()) * rise * rise;
        let theta = PI / 2.0 * (0.15 + 0.7 * x);
        l.push(s * theta.cos());
        r.push(s * theta.sin());
    }
    (l, r)
}

fn riser(mut c: Ctx) -> (Vec<f64>, Vec<f64>) {
    let lo = 250.0 * c.ratio;
    let hi = (2_500.0 + 5_000.0 * c.bright) * c.ratio;
    let mut fl = Biquad::new(Shape::Band, lo, 1.5);
    let mut fr = Biquad::new(Shape::Band, lo, 1.5);
    let (mut l, mut r) = (Vec::with_capacity(c.frames), Vec::with_capacity(c.frames));
    let mut phase = 0.0;
    for i in 0..c.frames {
        let x = i as f64 / c.frames as f64;
        if i % 16 == 0 {
            let fc = lo * (hi / lo).powf(x);
            fl.set(Shape::Band, fc, 1.5);
            fr.set(Shape::Band, fc, 1.5);
        }
        let tone_f = 110.0 * c.ratio * 8f64.powf(x);
        phase = (phase + TAU * tone_f / FS) % TAU;
        let env = x * x;
        let tone = 0.35 * phase.sin();
        l.push(env * (fl.run(c.rng.noise()) + tone));
        r.push(env * (fr.run(c.rng.noise()) + tone));
    }
    (l, r)
}

/// A drum: a sine with a fast pitch drop and an exponential decay.
fn drum(t: f64, phase: &mut f64, top: f64, bottom: f64, drop: f64, decay: f64) -> f64 {
    let f = bottom + (top - bottom) * (-t / drop).exp();
    *phase = (*phase + TAU * f / FS) % TAU;
    (*phase).sin() * (-t / decay).exp()
}

fn drum_hit(mut c: Ctx) -> Vec<f64> {
    let mut phase = 0.0;
    let mut hp = Biquad::new(Shape::High, 2_000.0, 0.7);
    let click = 0.15 + 0.6 * c.bright;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let body = drum(
                t,
                &mut phase,
                180.0 * c.ratio,
                55.0 * c.ratio,
                0.035,
                c.len_s / 5.0,
            );
            let n = hp.run(c.rng.noise()) * (-t / 0.003).exp() * click;
            body + n
        })
        .collect()
}

fn rimshot(mut c: Ctx) -> Vec<f64> {
    let hits = [0.0, 0.14 * c.len_s];
    let cym_at = 0.30 * c.len_s;
    let mut phases = [0.0, 0.0];
    let mut snare = Biquad::new(Shape::Band, 1_800.0 * c.ratio, 0.8);
    let cym_cut = (5_000.0 + 5_000.0 * c.bright) * c.ratio;
    let mut hp1 = Biquad::new(Shape::High, cym_cut, 0.7);
    let mut hp2 = Biquad::new(Shape::High, cym_cut, 0.7);
    let metal = [205.3, 304.4, 369.6, 522.7, 540.0, 800.0];
    let cym_decay = (c.len_s - cym_at) / 4.0;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let mut s = 0.0;
            for (k, at) in hits.iter().enumerate() {
                if t >= *at {
                    let u = t - at;
                    let (top, bottom) = if k == 0 {
                        (260.0, 190.0)
                    } else {
                        (170.0, 110.0)
                    };
                    s += 0.8
                        * drum(
                            u,
                            &mut phases[k],
                            top * c.ratio,
                            bottom * c.ratio,
                            0.02,
                            0.09,
                        );
                }
            }
            let n = c.rng.noise();
            let sn = snare.run(n);
            if t < cym_at {
                s += 0.5 * sn * (-t / 0.05).exp();
            }
            if t >= cym_at {
                let u = t - cym_at;
                let sq: f64 = metal
                    .iter()
                    .map(|m| (TAU * m * 3.3 * c.ratio * u).sin().signum())
                    .sum::<f64>()
                    / 6.0;
                let raw = 0.6 * sq + 0.7 * n;
                s += 0.9 * hp2.run(hp1.run(raw)) * (-u / cym_decay).exp() * smooth(u / 0.001);
            }
            s
        })
        .collect()
}

fn wrong_buzzer(c: Ctx) -> Vec<f64> {
    let f1 = 120.0 * c.ratio;
    // A tritone above: harsh, and the two never cancel each other out the way a slight detune
    // would.
    let f2 = 169.7 * c.ratio;
    let cutoff = 600.0 + 3_000.0 * c.bright;
    let (mut p1, mut p2) = (0.0f64, 0.0f64);
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            p1 = (p1 + TAU * f1 / FS) % TAU;
            p2 = (p2 + TAU * f2 / FS) % TAU;
            let g =
                gate(t, 0.0, 0.42 * c.len_s, 0.008) + gate(t, 0.5 * c.len_s, 0.5 * c.len_s, 0.008);
            if g <= 0.0 {
                return 0.0;
            }
            g * (saw(p1, f1, cutoff) + 0.6 * saw(p2, f2, cutoff))
        })
        .collect()
}

fn correct_chime(c: Ctx) -> Vec<f64> {
    let notes = [(0.0, 784.0, 0.22), (0.16 * c.len_s, 1_046.5, 0.30)];
    let over = 0.3 + 1.4 * c.bright;
    let partials = [(1.0, 1.0), (2.0, 0.35), (3.0, 0.15), (4.2, 0.08)];
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let mut s = 0.0;
            for (at, f, d) in notes {
                if t < at {
                    continue;
                }
                let u = t - at;
                let env = smooth(u / 0.002) * (-u / (c.len_s * d)).exp();
                for (k, (r, a)) in partials.iter().enumerate() {
                    let hz = f * c.ratio * r;
                    if hz >= FS * 0.45 {
                        continue;
                    }
                    let amp = if k == 0 { *a } else { a * over };
                    s += env * amp * (TAU * hz * u).sin();
                }
            }
            s
        })
        .collect()
}

fn laser(c: Ctx) -> Vec<f64> {
    let hi = 3_000.0 * c.ratio;
    let lo = 200.0 * c.ratio;
    let h = c.bright;
    let mut phase = 0.0f64;
    (0..c.frames)
        .map(|i| {
            let x = i as f64 / c.frames as f64;
            let f = hi * (lo / hi).powf(x.powf(0.6));
            phase = (phase + TAU * f / FS) % TAU;
            let env = (-3.0 * x).exp();
            env * (phase.sin() + h * (0.5 * (2.0 * phase).sin() + 0.25 * (3.0 * phase).sin()))
        })
        .collect()
}

fn pop(mut c: Ctx) -> Vec<f64> {
    let mut phase = 0.0f64;
    let mut hp = Biquad::new(Shape::High, 3_000.0, 0.7);
    let click = 0.3 * c.bright;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let f = (250.0 + 650.0 * (1.0 - (-t / 0.006).exp())) * c.ratio;
            phase = (phase + TAU * f / FS) % TAU;
            let body = phase.sin() * (-t / (c.len_s / 4.0)).exp();
            body + click * hp.run(c.rng.noise()) * (-t / 0.0015).exp()
        })
        .collect()
}

fn radio_static(mut c: Ctx) -> Vec<f64> {
    let q = 0.5 + (1.0 - c.bright) * 1.5;
    let mut band = Biquad::new(Shape::Band, 2_000.0 * c.ratio, q);
    let mut crackle = 0.0f64;
    let decay = (-1.0 / (FS * 0.0008)).exp();
    let mut whistle = 0.0f64;
    (0..c.frames)
        .map(|i| {
            let t = time(i);
            let hiss = band.run(c.rng.noise());
            if c.rng.unit() < 0.002 {
                crackle += (0.5 + 0.5 * c.rng.unit()) * if c.rng.unit() < 0.5 { -1.0 } else { 1.0 };
            }
            crackle *= decay;
            let flutter = 0.75 + 0.25 * (TAU * 3.1 * t).sin() * (TAU * 0.7 * t + 1.0).sin();
            let wf = 1_200.0 * c.ratio + 40.0 * (TAU * 0.5 * t).sin();
            whistle = (whistle + TAU * wf / FS) % TAU;
            flutter * (hiss + 0.6 * crackle) + 0.04 * whistle.sin()
        })
        .collect()
}

fn applause(mut c: Ctx) -> (Vec<f64>, Vec<f64>) {
    let n = c.frames;
    let len = c.len_s;
    // How busy the claps are over time: in over 0.25 s, out over the last 40 %.
    let density = |t: f64| smooth(t / 0.25) * smooth((len - t) / (0.4 * len));
    let mut out = [vec![0.0f64; n], vec![0.0f64; n]];
    let rate = 45.0; // claps per second per side
    let lift = 0.7 + 0.6 * c.bright;
    for ch in &mut out {
        let mut t = 0.0f64;
        loop {
            t += -(1.0 - c.rng.unit()).ln() / rate;
            if t >= len {
                break;
            }
            let amp = density(t) * (0.5 + 0.5 * c.rng.unit());
            let dur = 0.006 + 0.012 * c.rng.unit();
            let centre = (800.0 + 1_600.0 * c.rng.unit()) * c.ratio * lift;
            let mut f = Biquad::new(Shape::Band, centre, 1.5 + 1.5 * c.rng.unit());
            let start = (t * FS) as usize;
            let frames = ((dur * 4.0) * FS) as usize;
            for k in 0..frames {
                let Some(slot) = ch.get_mut(start + k) else {
                    break;
                };
                let u = k as f64 / FS;
                *slot += amp * f.run(c.rng.noise()) * (-u / (dur / 3.0)).exp();
            }
        }
        // A quiet bed of soft noise under the claps.
        let mut lp = Biquad::new(Shape::Low, 3_000.0 * c.ratio, 0.7);
        for (i, s) in ch.iter_mut().enumerate() {
            *s += 0.05 * density(time(i)) * lp.run(c.rng.noise());
        }
    }
    let [l, r] = out;
    (l, r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nv-synth-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// SHA-256 of each recipe's output with the default controls (16-bit WAV, no info chunk).
    /// A change here means the sound changed: listen to it before updating the value.
    const FIXED: &[(&str, &str)] = &[
        (
            "censor-beep",
            "cd61c8c8a704f47452896679466f849f3a4006987ac66610b2b13a48288a5ddf",
        ),
        (
            "countdown",
            "c31c69e28ac0ae16f27cde7e02eea54868ff0e26e3c4410cdef2aeb482375fbb",
        ),
        (
            "ding",
            "8fcd33eb176bd7cdbf1e9e4f6c504e385db8fbf2e7782bfadae3e205a8eed395",
        ),
        (
            "swoosh",
            "a1feebb24c3986e099b6feea5e6cc49c5f1dc7ed13dbefe9603dbff2f93122ff",
        ),
        (
            "riser",
            "929303f05443f7f96554a9bcb30a37289673c954262e7b0b845cdc659138ff5c",
        ),
        (
            "drum-hit",
            "5b2e2daa54bb415b0aa31e69c000528fdd00e8b615b3636e2a19f5a12085efed",
        ),
        (
            "rimshot",
            "fe5ad2cafe4cfbf43ebcb3fe62f9490952e4fca9c4ff466fbc31a06336de10cb",
        ),
        (
            "wrong-buzzer",
            "f9d947b3cc475da55f12490847c1d2fea0c2e425293c0a6366b263dfb386c53c",
        ),
        (
            "correct-chime",
            "48ce2d8c249d0928568755d2d9109cf70b6aba876a27f7f5f84cd4c27b9fbfd8",
        ),
        (
            "laser",
            "d704fd25717372e7ff6d685a4fcbc8137d2b1c5a2820704e1d4ab3019f8e6213",
        ),
        (
            "pop",
            "18b0eac5d049efa3c7041103d321415cf91932af43c5d1ee4e09b1837e3f77c6",
        ),
        (
            "radio-static",
            "d79f1c8213d553ab73eae7e226bcc10b0929eefa17e9984dfe725ca4b6e160e1",
        ),
        (
            "applause",
            "7e38d526e7f071fcab9ad881df361d3b625afdc5818ee46b1d805c98c56f8c0d",
        ),
    ];

    #[test]
    fn every_recipe_gives_its_fixed_sound() {
        assert_eq!(FIXED.len(), RECIPES.len());
        let mut wrong = Vec::new();
        for (id, want) in FIXED {
            let r = Recipe::from_id(id).unwrap();
            let got = synthesize(r, &SynthParams::default())
                .unwrap()
                .pcm_sha256()
                .unwrap();
            if got != *want {
                wrong.push(format!("(\"{id}\", \"{got}\"),"));
            }
        }
        assert!(wrong.is_empty(), "changed:\n{}", wrong.join("\n"));
    }

    #[test]
    fn the_same_settings_give_the_same_samples() {
        let p = SynthParams {
            length_ms: Some(900),
            pitch: Some(3.04),
            brightness: Some(70.2),
        };
        let a = synthesize(Recipe::Swoosh, &p).unwrap();
        let b = synthesize(Recipe::Swoosh, &p).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.params.pitch, 3.0);
        assert_eq!(a.params.brightness, 70.0);
        let c = synthesize(
            Recipe::Swoosh,
            &SynthParams {
                pitch: Some(-3.0),
                ..p
            },
        )
        .unwrap();
        assert_ne!(a.samples, c.samples, "the pitch changes the sound");
    }

    #[test]
    fn every_recipe_keeps_its_length_peak_and_quiet_edges() {
        for info in RECIPES {
            for (len, pitch, bright) in [
                (info.min_length_ms, -12.0, 0.0),
                (info.default_length_ms, 0.0, 50.0),
                (info.max_length_ms, 12.0, 100.0),
            ] {
                {
                    let s = synthesize(
                        info.recipe,
                        &SynthParams {
                            length_ms: Some(len),
                            pitch: Some(pitch),
                            brightness: Some(bright),
                        },
                    )
                    .unwrap();
                    let what = format!("{} {len} ms {pitch} st {bright}%", info.id);
                    assert_eq!(s.samples.len(), len as usize * 48 * 2, "{what}");
                    assert_eq!(s.duration_ms(), u64::from(len), "{what}");
                    assert!(s.samples.iter().all(|x| x.is_finite()), "{what}");
                    let m = measure_clip_loudness(&s.samples, 2, 48_000, 0, None).unwrap();
                    let tp = m.true_peak_dbtp.unwrap();
                    assert!(tp <= MAX_TRUE_PEAK_DBTP, "{what}: {tp} dBTP");
                    assert!(tp > -12.0, "{what}: too quiet, {tp} dBTP");
                    // No click: the first and last samples are (close to) zero.
                    for x in [s.samples[0], s.samples[1]] {
                        assert!(x.abs() < 1e-3, "{what}: starts at {x}");
                    }
                    let n = s.samples.len();
                    for x in [s.samples[n - 1], s.samples[n - 2]] {
                        assert!(x.abs() < 1e-3, "{what}: ends at {x}");
                    }
                }
            }
        }
    }

    #[test]
    fn controls_outside_their_limits_are_refused() {
        let info = Recipe::CensorBeep.info();
        for p in [
            SynthParams {
                length_ms: Some(info.min_length_ms - 1),
                ..SynthParams::default()
            },
            SynthParams {
                length_ms: Some(info.max_length_ms + 1),
                ..SynthParams::default()
            },
            SynthParams {
                pitch: Some(12.5),
                ..SynthParams::default()
            },
            SynthParams {
                pitch: Some(f32::NAN),
                ..SynthParams::default()
            },
            SynthParams {
                brightness: Some(-1.0),
                ..SynthParams::default()
            },
            SynthParams {
                brightness: Some(100.5),
                ..SynthParams::default()
            },
        ] {
            let e = synthesize(Recipe::CensorBeep, &p).unwrap_err();
            assert!(matches!(e, SoundboardError::Synth(_)), "{e:?}");
        }
        assert!(Recipe::from_id("Censor_Beep").is_ok());
        let e = Recipe::from_id("real-audience").unwrap_err();
        assert!(e.to_string().contains("censor-beep"), "{e}");
    }

    #[test]
    fn recipe_ids_are_unique_and_every_recipe_is_listed() {
        let mut ids: Vec<&str> = RECIPES.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), RECIPES.len());
        for r in RECIPES {
            assert_eq!(Recipe::from_id(r.id).unwrap(), r.recipe);
            assert!(r.min_length_ms <= r.default_length_ms);
            assert!(r.default_length_ms <= r.max_length_ms);
            assert!(r.max_length_ms <= 10_000);
        }
    }

    #[test]
    fn a_stored_sound_is_a_normal_clip_with_its_name_and_license() {
        let dir = tmpdir();
        let g = generate_clip(Recipe::Ding, &SynthParams::default(), &dir).unwrap();
        let file = dir.join(&g.clip.path);
        assert!(file.is_file());
        assert_eq!(g.clip.storage, ClipStorage::Copied);
        assert_eq!(g.clip.original_name.as_deref(), Some("Ding.wav"));
        assert_eq!(g.clip.license.as_deref(), Some(GENERATED_LICENSE));
        assert!(!crate::catalog::license_requires_credit(GENERATED_LICENSE));
        assert_eq!(g.clip.tags, vec!["generated".to_owned(), "ding".to_owned()]);
        let sha = crate::library::sha256_file(&file, 1 << 30).unwrap();
        assert_eq!(g.clip.sha256.as_deref(), Some(sha.as_str()));
        assert!(g.clip.path.starts_with(&sha));
        assert_eq!(g.clip.duration_ms, Some(1_500));
        // Measured for the -18 LUFS pad level, like an import.
        assert!(g.loudness.computed_gain_db.is_finite());
        // The same sound again reuses the file.
        let again = generate_clip(Recipe::Ding, &SynthParams::default(), &dir).unwrap();
        assert_eq!(again.clip.path, g.clip.path);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);

        // The file says what it is, for the library.
        let info = read_generated_info(&file).unwrap();
        assert_eq!(info.title, "Ding");
        assert_eq!(info.license, GENERATED_LICENSE);
        assert_eq!(info.author, GENERATED_AUTHOR);
        assert_eq!(info.tags, vec!["generated".to_owned(), "ding".to_owned()]);
        assert!(info.comment.contains("\"ding\" recipe"), "{}", info.comment);
        // A generated sound no pad uses shows its name and license in the library.
        let lib = crate::catalog::build_library(&[], Some(&dir));
        assert_eq!(lib.len(), 1);
        assert_eq!(lib[0].title, "Ding");
        assert_eq!(lib[0].license.as_deref(), Some(GENERATED_LICENSE));
        assert_eq!(lib[0].author.as_deref(), Some(GENERATED_AUTHOR));
        assert_eq!(lib[0].sha256.as_deref(), Some(sha.as_str()));
        assert!(lib[0].matches(Some("generated"), Some("ding")));
        // Decoders read past the info chunk.
        let decoded = crate::decode::decode_file(&file).unwrap();
        assert_eq!(decoded.duration_ms(), 1_500);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn other_wav_files_carry_no_generated_info() {
        let s = synthesize(Recipe::Pop, &SynthParams::default()).unwrap();
        let plain = encode_wav_pcm16(&s.samples, 2, 48_000).unwrap();
        assert!(parse_generated_info(&plain).is_none());
        let mut other = insert_info_chunk(
            &plain,
            &InfoChunk {
                title: "Pop".into(),
                ..InfoChunk::default()
            },
        );
        // An info chunk from other software is not trusted.
        let pos = other.windows(4).position(|w| w == b"ISFT").unwrap();
        other[pos + 8] = b'X';
        assert!(parse_generated_info(&other).is_none());
        assert!(parse_generated_info(b"RIFF\x04\0\0\0WAVE").is_none());
        assert!(parse_generated_info(b"").is_none());
        // A truncated or lying chunk size is not a panic.
        let mut bad = s.wav_bytes().unwrap();
        bad.truncate(60);
        let _ = parse_generated_info(&bad);
        let mut huge = s.wav_bytes().unwrap();
        huge[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        let _ = parse_generated_info(&huge);
    }
}

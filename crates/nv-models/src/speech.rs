//! The speech models as data (D17.32, research 06, 4.2, 5.4 and 6.4).
//!
//! NB-Whisper (the National Library of Norway, Apache-2.0) for Norwegian, OpenAI Whisper
//! (MIT, ggml conversion by the whisper.cpp project) for English and the rest. Nothing here
//! downloads anything: the model manager (this crate) owns downloading, checking and deleting.
//! `nv-speech` re-exports this module as `nv_speech::catalog`. An agent may only fetch models from
//! this list, never an address it makes up (D17.32 point 9).

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The language asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// Let the model detect it.
    #[default]
    Auto,
    /// Norwegian bokmål.
    Nb,
    /// English.
    En,
}

impl Language {
    /// The code whisper.cpp takes (`no` for Norwegian, as NB-Whisper is trained).
    pub fn whisper_code(self) -> &'static str {
        match self {
            Language::Auto => "auto",
            Language::Nb => "no",
            Language::En => "en",
        }
    }
}

/// Model family.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Family {
    /// NB-Whisper, fine-tuned for Norwegian (also writes English).
    NbWhisper,
    /// OpenAI Whisper, multilingual.
    Whisper,
}

/// Model size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Size {
    /// 39 M parameters.
    Tiny,
    /// 74 M.
    Base,
    /// 244 M.
    Small,
    /// 769 M.
    Medium,
    /// Whisper large-v3-turbo (809 M, 4 decoder layers).
    LargeV3Turbo,
    /// 1550 M (NB-Whisper large).
    Large,
}

/// Weight format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quant {
    /// 16-bit floats (the full model).
    F16,
    /// 5-bit quantised.
    Q5_0,
    /// 8-bit quantised.
    Q8_0,
}

/// One model the program knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ModelEntry {
    /// Stable id, also written into `transcript.json`.
    pub id: &'static str,
    /// Family.
    pub family: Family,
    /// Size.
    pub size: Size,
    /// Weight format.
    pub quant: Quant,
    /// File name in the models folder.
    pub file_name: &'static str,
    /// Hugging Face repository.
    pub repo: &'static str,
    /// File name in the repository.
    pub remote_file: &'static str,
    /// File size in bytes.
    pub bytes: u64,
    /// Pinned SHA-256 (lower-case hex). `None` until the model manager wave fills it in.
    pub sha256: Option<&'static str>,
    /// Licence of the weights (SPDX).
    pub license: &'static str,
    /// Rough working memory in MB (RAM on the CPU, VRAM on a GPU).
    pub mem_mb: u32,
}

impl ModelEntry {
    /// The download address the model manager will use (a fixed Hugging Face file).
    pub fn url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/main/{}",
            self.repo, self.remote_file
        )
    }

    /// File size in MB, for the consent text ("NB-Whisper small (488 MB, Apache-2.0)").
    pub fn size_mb(&self) -> u64 {
        self.bytes.div_ceil(1_000_000)
    }
}

#[allow(clippy::too_many_arguments)]
const fn nb(
    id: &'static str,
    size: Size,
    quant: Quant,
    file_name: &'static str,
    repo: &'static str,
    remote_file: &'static str,
    bytes: u64,
    sha256: &'static str,
    mem_mb: u32,
) -> ModelEntry {
    ModelEntry {
        id,
        family: Family::NbWhisper,
        size,
        quant,
        file_name,
        repo,
        remote_file,
        bytes,
        sha256: Some(sha256),
        license: "Apache-2.0",
        mem_mb,
    }
}

const fn wh(
    id: &'static str,
    size: Size,
    quant: Quant,
    file_name: &'static str,
    bytes: u64,
    sha256: &'static str,
    mem_mb: u32,
) -> ModelEntry {
    ModelEntry {
        id,
        family: Family::Whisper,
        size,
        quant,
        file_name,
        repo: "ggerganov/whisper.cpp",
        remote_file: file_name,
        bytes,
        sha256: Some(sha256),
        license: "MIT",
        mem_mb,
    }
}

/// Every model the program knows. Sizes are the Hugging Face file sizes (December 2026).
pub static CATALOG: &[ModelEntry] = &[
    nb(
        "nb-whisper-tiny",
        Size::Tiny,
        Quant::F16,
        "nb-whisper-tiny.bin",
        "NbAiLab/nb-whisper-tiny",
        "ggml-model.bin",
        77_691_730,
        "2f9dd799ee36b6a9c8d642e9b1df8ecf2135efdd5a91b1d9ca0b3c0decda535f",
        300,
    ),
    nb(
        "nb-whisper-base",
        Size::Base,
        Quant::F16,
        "nb-whisper-base.bin",
        "NbAiLab/nb-whisper-base",
        "ggml-model.bin",
        147_951_482,
        "05fc04a7f16b634b99e0cbbe5e4e78a00469b834219e83df39ab4f8bca5c4b97",
        400,
    ),
    nb(
        "nb-whisper-small",
        Size::Small,
        Quant::F16,
        "nb-whisper-small.bin",
        "NbAiLab/nb-whisper-small",
        "ggml-model.bin",
        487_601_984,
        "a0fc1555f5bd51044b0ea88bb9b7891e1ee331a8087eddb0afc3a05839db48ab",
        900,
    ),
    nb(
        "nb-whisper-medium",
        Size::Medium,
        Quant::F16,
        "nb-whisper-medium.bin",
        "NbAiLab/nb-whisper-medium",
        "ggml-model.bin",
        1_533_763_076,
        "f73141401d203ee77fc7ddf7bf97926a8a85fe85faa6066a6920e4815f48a73d",
        2_100,
    ),
    nb(
        "nb-whisper-large",
        Size::Large,
        Quant::F16,
        "nb-whisper-large.bin",
        "NbAiLab/nb-whisper-large",
        "ggml-model.bin",
        3_095_033_483,
        "0f2f66f22e11a7c7da3c582d8e5c89cb2c0011753ba9c7c9731e320a4ba33e76",
        3_900,
    ),
    nb(
        "nb-whisper-large-q5_0",
        Size::Large,
        Quant::Q5_0,
        "nb-whisper-large-q5_0.bin",
        "NbAiLab/nb-whisper-large",
        "ggml-model-q5_0.bin",
        1_081_140_203,
        "feb5951ae694a62cfeb81fb501f6cfa8cc50d96bcddb1e4e8215f7006bac23a2",
        1_900,
    ),
    wh(
        "whisper-tiny",
        Size::Tiny,
        Quant::F16,
        "ggml-tiny.bin",
        77_691_713,
        "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        300,
    ),
    wh(
        "whisper-base",
        Size::Base,
        Quant::F16,
        "ggml-base.bin",
        147_951_465,
        "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        400,
    ),
    wh(
        "whisper-small",
        Size::Small,
        Quant::F16,
        "ggml-small.bin",
        487_601_967,
        "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        900,
    ),
    wh(
        "whisper-large-v3-turbo",
        Size::LargeV3Turbo,
        Quant::F16,
        "ggml-large-v3-turbo.bin",
        1_624_555_275,
        "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        2_400,
    ),
    wh(
        "whisper-large-v3-turbo-q5_0",
        Size::LargeV3Turbo,
        Quant::Q5_0,
        "ggml-large-v3-turbo-q5_0.bin",
        574_041_195,
        "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        1_200,
    ),
];

/// The whole list.
pub fn catalog() -> &'static [ModelEntry] {
    CATALOG
}

/// The entry with `id`.
pub fn model_by_id(id: &str) -> Option<&'static ModelEntry> {
    CATALOG.iter().find(|m| m.id == id)
}

/// The entry whose local file name is `name`.
pub fn model_by_file(name: &str) -> Option<&'static ModelEntry> {
    CATALOG.iter().find(|m| m.file_name == name)
}

/// `$XDG_DATA_HOME/norse-voice/models/` (default `~/.local/share/norse-voice/models/`). Not the
/// cache folder: a clean-up job must not delete gigabytes the person has to fetch again.
pub fn models_dir() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".local/share"))
        })?;
    Some(data.join("norse-voice").join("models"))
}

/// What the machine has, from the worker's probe (research 06, 6.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Machine {
    /// A usable GPU (`gpu.compute` is on).
    pub gpu: bool,
    /// Free VRAM in MB.
    pub vram_mb: u32,
    /// Available RAM in MB.
    pub ram_mb: u32,
    /// CPU threads.
    pub cores: u32,
}

/// A model and where and how to run it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ModelChoice {
    /// The model.
    pub model: &'static ModelEntry,
    /// Run on the GPU.
    pub gpu: bool,
    /// CPU threads to give whisper.cpp.
    pub threads: u32,
}

fn entry(id: &str) -> &'static ModelEntry {
    model_by_id(id).unwrap_or(&CATALOG[0])
}

/// The VRAM budget: at most `min(free - 1 GB, 60 % of free)` (research 06, 6.4).
fn vram_budget(m: &Machine) -> u32 {
    u32::try_from(gpu_budget_mb(u64::from(m.vram_mb))).unwrap_or(u32::MAX)
}

/// The part of the free GPU memory a job may use, in MB: at most `min(free − 1 GB, 60 % of
/// free)` (research 06, 6.4), so the compositor, the browser, a game or a video editor keep
/// their room. It is taken from the *free* memory when the job starts, so a GPU another program
/// is using gets a smaller model, or none.
pub fn gpu_budget_mb(free_mb: u64) -> u64 {
    free_mb.saturating_sub(1024).min(free_mb / 10 * 6)
}

/// The GPU memory a speech model needs, in MB: the list's working memory for a model on it,
/// else 1.5 × the file size (a made-up model in a test).
pub fn gpu_need_mb(id: &str, file_bytes: u64) -> u64 {
    model_by_id(id).map_or_else(
        || (file_bytes / 1_000_000).saturating_mul(3) / 2 + 64,
        |m| u64::from(m.mem_mb),
    )
}

/// Whether a model that needs `need_mb` fits the budget of `free_mb` free GPU memory.
pub fn fits_gpu(need_mb: u64, free_mb: u64) -> bool {
    need_mb <= gpu_budget_mb(free_mb)
}

/// The best of the `installed` speech models (ids) that fits the GPU budget for `free_mb` free
/// memory (research 06, 6.4): NB-Whisper first for Norwegian, Whisper first for English and
/// automatic detection; then the biggest size, full weights before quantised ones. `None` when
/// none fits: the job runs on the CPU.
pub fn pick_installed_for_gpu<S: AsRef<str>>(
    installed: &[S],
    language: Language,
    free_mb: u64,
) -> Option<&'static ModelEntry> {
    let norwegian = language == Language::Nb;
    installed
        .iter()
        .filter_map(|id| model_by_id(id.as_ref()))
        .filter(|m| fits_gpu(u64::from(m.mem_mb), free_mb))
        .max_by_key(|m| {
            let preferred = (m.family == Family::NbWhisper) == norwegian;
            (preferred, m.size, m.quant == Quant::F16)
        })
}

/// CPU threads for a job: cores - 2, at least 1 (research 06, 6.1).
fn job_threads(m: &Machine) -> u32 {
    m.cores.saturating_sub(2).max(1)
}

/// The model for transcribing a take (D17.32, research 06, 6.4). Norwegian gets NB-Whisper,
/// English and automatic detection get Whisper.
///
/// * GPU: budget ≥ 6 GB gives large (NB-Whisper large, Whisper large-v3-turbo), ≥ 3 GB large q5
///   (NB-Whisper large q5_0, turbo q5_0), ≥ 1.5 GB small; less falls back to the CPU.
/// * CPU: small with 4 cores and 4 GB RAM, base with 2 GB, tiny below that.
pub fn pick_model(machine: &Machine, language: Language) -> ModelChoice {
    let norwegian = language == Language::Nb;
    if machine.gpu {
        let budget = vram_budget(machine);
        let id = match (norwegian, budget) {
            (true, b) if b >= 6 * 1024 => Some("nb-whisper-large"),
            (true, b) if b >= 3 * 1024 => Some("nb-whisper-large-q5_0"),
            (true, b) if b >= 1536 => Some("nb-whisper-small"),
            (false, b) if b >= 6 * 1024 => Some("whisper-large-v3-turbo"),
            (false, b) if b >= 3 * 1024 => Some("whisper-large-v3-turbo-q5_0"),
            (false, b) if b >= 1536 => Some("whisper-small"),
            _ => None,
        };
        if let Some(id) = id {
            return ModelChoice {
                model: entry(id),
                gpu: true,
                threads: job_threads(machine).min(4),
            };
        }
    }
    let size = if machine.cores >= 4 && machine.ram_mb >= 4096 {
        "small"
    } else if machine.ram_mb >= 2048 {
        "base"
    } else {
        "tiny"
    };
    let id = format!(
        "{}-{size}",
        if norwegian { "nb-whisper" } else { "whisper" }
    );
    ModelChoice {
        model: entry(&id),
        gpu: false,
        threads: job_threads(machine),
    }
}

/// The model for the teleprompter's Follow voice (research 06, 4.6; D17.32): small on a GPU;
/// on the CPU base with 8 threads or more, tiny with 6–7, always 2 threads. `None` below 6
/// threads: then the teleprompter follows the voice activity rules alone (research 05, 7.3).
pub fn pick_follow_model(machine: &Machine, language: Language) -> Option<ModelChoice> {
    let prefix = if language == Language::Nb {
        "nb-whisper"
    } else {
        "whisper"
    };
    if machine.gpu && vram_budget(machine) >= 1536 {
        return Some(ModelChoice {
            model: entry(&format!("{prefix}-small")),
            gpu: true,
            threads: 2,
        });
    }
    let size = match machine.cores {
        c if c >= 8 => "base",
        6 | 7 => "tiny",
        _ => return None,
    };
    Some(ModelChoice {
        model: entry(&format!("{prefix}-{size}")),
        gpu: false,
        threads: 2,
    })
}

#[cfg(test)]
mod gpu_budget_tests {
    use super::*;

    const ALL: &[&str] = &[
        "whisper-small",
        "whisper-large-v3-turbo",
        "whisper-large-v3-turbo-q5_0",
        "nb-whisper-small",
        "nb-whisper-large",
        "nb-whisper-large-q5_0",
    ];

    fn pick(free_mb: u64, language: Language) -> Option<&'static str> {
        pick_installed_for_gpu(ALL, language, free_mb).map(|m| m.id)
    }

    #[test]
    fn the_budget_keeps_a_gigabyte_and_forty_percent_free() {
        assert_eq!(gpu_budget_mb(0), 0);
        assert_eq!(gpu_budget_mb(1_000), 0);
        assert_eq!(gpu_budget_mb(2_000), 976);
        assert_eq!(gpu_budget_mb(16_000), 9_600);
        assert!(fits_gpu(900, 2_600));
        assert!(!fits_gpu(900, 1_800));
    }

    /// A 16 GB card that is free gets the large models; one a game is using (3 GB free) gets
    /// small; 1 GB free gets nothing (the CPU).
    #[test]
    fn the_model_follows_the_free_memory() {
        assert_eq!(pick(15_500, Language::Nb), Some("nb-whisper-large"));
        assert_eq!(pick(15_500, Language::En), Some("whisper-large-v3-turbo"));
        assert_eq!(pick(15_500, Language::Auto), Some("whisper-large-v3-turbo"));
        assert_eq!(pick(4_200, Language::Nb), Some("nb-whisper-large-q5_0"));
        assert_eq!(pick(3_000, Language::Nb), Some("nb-whisper-small"));
        // English has a 1.2 GB turbo q5_0, which still fits the 1.8 GB budget.
        assert_eq!(
            pick(3_000, Language::En),
            Some("whisper-large-v3-turbo-q5_0")
        );
        assert_eq!(pick(2_200, Language::En), Some("whisper-small"));
        assert_eq!(pick(1_000, Language::En), None);
        // Only what is installed.
        assert_eq!(
            pick_installed_for_gpu(&["whisper-small"], Language::Nb, 15_500).map(|m| m.id),
            Some("whisper-small")
        );
        assert_eq!(
            pick_installed_for_gpu(&["not-a-model"], Language::En, 15_500),
            None
        );
    }

    #[test]
    fn the_need_comes_from_the_list_or_the_file_size() {
        assert_eq!(gpu_need_mb("whisper-small", 0), 900);
        assert_eq!(gpu_need_mb("made-up", 100_000_000), 214);
    }
}

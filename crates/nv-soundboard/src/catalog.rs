//! The clip library: an index over the clips on the banks (and the files in the clips folder)
//! with the info per clip (`license`, `author`, `source_url`, tags), searching, editing the info,
//! and the credit text for the sounds a board uses.
//!
//! The info lives on the clip reference inside `bank.toml` (`schema = 2`), so it travels with an
//! exported bank. There is no second file that could disagree with the banks.

use crate::error::Result;
use crate::library::is_supported_audio_path;
use crate::model::{
    Bank, ClipStorage, MAX_AUTHOR_LEN, MAX_LICENSE_LEN, clean_info_text, clean_source_url,
    clean_tags,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// A pad that uses a library clip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryUse {
    /// Bank id.
    pub bank_id: String,
    /// Pad id.
    pub pad_id: String,
    /// Pad label.
    pub label: String,
}

/// One clip in the library, with its info and the pads that use it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LibraryClip {
    /// Lowercase SHA-256 of the file, when known.
    pub sha256: Option<String>,
    /// The clip file name inside the clips folder (copied) or the linked file path.
    pub file: String,
    /// Copied or linked.
    pub storage: ClipStorage,
    /// A name to show: the original file name when known, otherwise the first pad label.
    pub title: String,
    /// Clip duration in milliseconds, when known.
    pub duration_ms: Option<u64>,
    /// License, if known.
    pub license: Option<String>,
    /// Author, if known.
    pub author: Option<String>,
    /// Where the sound came from, if known.
    pub source_url: Option<String>,
    /// Lowercase tags.
    pub tags: Vec<String>,
    /// The pads that use the clip. Empty for a file in the clips folder that no pad uses.
    pub used_by: Vec<LibraryUse>,
    /// False when the clip file is not there.
    pub present: bool,
}

/// A change to the info of a clip. `None` leaves a field alone; empty text clears it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClipInfoPatch {
    /// New license text.
    pub license: Option<String>,
    /// New author text.
    pub author: Option<String>,
    /// New source link.
    pub source_url: Option<String>,
    /// New tag list (replaces the old one).
    pub tags: Option<Vec<String>>,
}

impl ClipInfoPatch {
    /// True when nothing would change.
    pub fn is_empty(&self) -> bool {
        self.license.is_none()
            && self.author.is_none()
            && self.source_url.is_none()
            && self.tags.is_none()
    }

    /// Checks and cleans every field, so applying the patch cannot fail later.
    pub fn cleaned(&self) -> Result<CleanPatch> {
        Ok(CleanPatch {
            license: match &self.license {
                Some(v) => Some(clean_info_text("license", v, MAX_LICENSE_LEN)?),
                None => None,
            },
            author: match &self.author {
                Some(v) => Some(clean_info_text("author", v, MAX_AUTHOR_LEN)?),
                None => None,
            },
            source_url: match &self.source_url {
                Some(v) => Some(clean_source_url(v)?),
                None => None,
            },
            tags: match &self.tags {
                Some(v) => Some(clean_tags(v)?),
                None => None,
            },
        })
    }
}

/// A [`ClipInfoPatch`] that has been checked (`Some(None)` clears a field).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanPatch {
    license: Option<Option<String>>,
    author: Option<Option<String>>,
    source_url: Option<Option<String>>,
    tags: Option<Vec<String>>,
}

impl CleanPatch {
    /// Applies the change to one clip reference.
    pub fn apply(&self, clip: &mut crate::model::ClipRef) {
        if let Some(v) = &self.license {
            clip.license = v.clone();
        }
        if let Some(v) = &self.author {
            clip.author = v.clone();
        }
        if let Some(v) = &self.source_url {
            clip.source_url = v.clone();
        }
        if let Some(v) = &self.tags {
            clip.tags = v.clone();
        }
    }
}

/// Changes the info of every pad whose clip has `sha256`. Returns how many pads changed.
pub fn set_clip_info(banks: &mut [Bank], sha256: &str, patch: &ClipInfoPatch) -> Result<usize> {
    let clean = patch.cleaned()?;
    let mut changed = 0;
    for pad in banks.iter_mut().flat_map(|b| b.pads.iter_mut()) {
        if pad.clip.sha256.as_deref() == Some(sha256) {
            clean.apply(&mut pad.clip);
            changed += 1;
        }
    }
    Ok(changed)
}

/// Builds the library: one entry per distinct clip on the banks, then the files in `clips_dir` that
/// no pad uses. Sorted by title, then file.
pub fn build_library(banks: &[Bank], clips_dir: Option<&Path>) -> Vec<LibraryClip> {
    let mut by_key: BTreeMap<String, LibraryClip> = BTreeMap::new();
    let mut used_files: std::collections::HashSet<String> = std::collections::HashSet::new();
    for bank in banks {
        for pad in bank.pads.iter().filter(|p| !p.is_voice_fx()) {
            let clip = &pad.clip;
            let key = clip
                .sha256
                .clone()
                .unwrap_or_else(|| format!("file:{}", clip.path));
            if clip.storage == ClipStorage::Copied {
                used_files.insert(clip.path.clone());
            }
            let present = match clip.storage {
                ClipStorage::Copied => clips_dir
                    .map(|d| d.join(&clip.path))
                    .is_some_and(|p| fs::metadata(p).is_ok()),
                ClipStorage::Linked => fs::metadata(&clip.path).is_ok(),
            };
            let entry = by_key.entry(key).or_insert_with(|| LibraryClip {
                sha256: clip.sha256.clone(),
                file: clip.path.clone(),
                storage: clip.storage,
                title: clip
                    .original_name
                    .clone()
                    .unwrap_or_else(|| pad.label.clone()),
                duration_ms: clip.duration_ms,
                license: clip.license.clone(),
                author: clip.author.clone(),
                source_url: clip.source_url.clone(),
                tags: clip.tags.clone(),
                used_by: Vec::new(),
                present,
            });
            entry.used_by.push(LibraryUse {
                bank_id: bank.id.clone(),
                pad_id: pad.id.clone(),
                label: pad.label.clone(),
            });
        }
    }
    let mut out: Vec<LibraryClip> = by_key.into_values().collect();

    if let Some(dir) = clips_dir
        && let Ok(entries) = fs::read_dir(dir)
    {
        let mut orphans = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.')
                || used_files.contains(&name)
                || !is_supported_audio_path(&path)
            {
                continue;
            }
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let sha = name
                .get(..64)
                .filter(|h| h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
                .map(str::to_owned);
            // A sound the generator made says what it is inside the file (D17.44).
            let generated = name
                .to_ascii_lowercase()
                .ends_with(".wav")
                .then(|| crate::synth::read_generated_info(&path))
                .flatten();
            let (title, license, author, tags) = match generated {
                Some(info) => (
                    info.title,
                    Some(info.license).filter(|l| !l.is_empty()),
                    Some(info.author).filter(|a| !a.is_empty()),
                    clean_tags(&info.tags).unwrap_or_default(),
                ),
                None => (name.clone(), None, None, Vec::new()),
            };
            orphans.push(LibraryClip {
                sha256: sha,
                file: name.clone(),
                storage: ClipStorage::Copied,
                title,
                duration_ms: None,
                license,
                author,
                source_url: None,
                tags,
                used_by: Vec::new(),
                present: true,
            });
        }
        out.extend(orphans);
    }
    out.sort_by(|a, b| {
        a.title
            .to_lowercase()
            .cmp(&b.title.to_lowercase())
            .then_with(|| a.file.cmp(&b.file))
    });
    out
}

impl LibraryClip {
    /// True when the clip matches `query` (case-insensitive, in the title, author, license, source,
    /// tags or the label of a pad using it) and, if given, carries `tag`.
    pub fn matches(&self, query: Option<&str>, tag: Option<&str>) -> bool {
        if let Some(tag) = tag {
            let tag = tag.trim().to_lowercase();
            if !tag.is_empty() && !self.tags.contains(&tag) {
                return false;
            }
        }
        let Some(q) = query
            .map(|q| q.trim().to_lowercase())
            .filter(|q| !q.is_empty())
        else {
            return true;
        };
        let hit = |s: &str| s.to_lowercase().contains(&q);
        hit(&self.title)
            || self.author.as_deref().is_some_and(hit)
            || self.license.as_deref().is_some_and(hit)
            || self.source_url.as_deref().is_some_and(hit)
            || self.tags.iter().any(|t| hit(t))
            || self.used_by.iter().any(|u| hit(&u.label))
    }
}

/// True when a license asks for credit: it names "BY" (for example `CC BY 4.0`, `CC-BY-SA-4.0`).
/// `CC0` and an empty license do not.
pub fn license_requires_credit(license: &str) -> bool {
    license
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| t.eq_ignore_ascii_case("by"))
}

/// The credit text for a board, and how the clips on it were counted.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credits {
    /// Text for a video description: a heading and one line per sound that needs credit. Empty
    /// when no sound needs credit.
    pub text: String,
    /// Sounds that need credit and are in `text`.
    pub credited: usize,
    /// Sounds whose license is known and needs no credit (for example CC0).
    pub no_credit_needed: usize,
    /// Sounds with no license info (check where they came from).
    pub unknown_license: usize,
}

/// Builds the credit text for the sounds on `banks` (each distinct sound once, in bank order).
pub fn credits_text(banks: &[Bank]) -> Credits {
    let mut seen = std::collections::HashSet::new();
    let mut lines = Vec::new();
    let mut out = Credits::default();
    for pad in banks
        .iter()
        .flat_map(|b| b.pads.iter())
        .filter(|p| !p.is_voice_fx())
    {
        let clip = &pad.clip;
        let key = clip
            .sha256
            .clone()
            .unwrap_or_else(|| format!("file:{}", clip.path));
        if !seen.insert(key) {
            continue;
        }
        match clip.license.as_deref() {
            None => out.unknown_license += 1,
            Some(l) if license_requires_credit(l) => {
                out.credited += 1;
                let title = clip.original_name.as_deref().unwrap_or(&pad.label);
                let title = title
                    .rsplit_once('.')
                    .map_or(title, |(stem, _)| stem)
                    .to_owned();
                let mut line = format!("\"{title}\"");
                match clip.author.as_deref() {
                    Some(a) => line.push_str(&format!(" by {a}")),
                    None => line.push_str(" (author unknown)"),
                }
                line.push_str(&format!(" ({l})"));
                if let Some(url) = &clip.source_url {
                    line.push(' ');
                    line.push_str(url);
                }
                lines.push(line);
            }
            Some(_) => out.no_credit_needed += 1,
        }
    }
    if !lines.is_empty() {
        out.text = format!("Sound credits\n{}\n", lines.join("\n"));
    }
    out
}

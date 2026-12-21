//! "Apply voice effect…" on a finished take (VX7, D17.56): what the job runs.
//!
//! * **Always from raw.** The voice tracks on disk are raw, also in a take that was recorded with
//!   a voice effect on, so the effect is never applied twice.
//! * **The voice settings.** A take does not hold the mixer settings it was recorded with. The
//!   voices are shaped with the settings the mixer has *now* for the same channel (matched by the
//!   track's name, as solo and mute do on playback), which is what a new recording would sound
//!   like. Without a channel in the mixer, or with `voice_settings = false`, the plain raw voice
//!   gets the effect. A channel that is muted now is still heard: mute belongs to playback.
//! * **The mix.** Playback and export use `Mix.wav`, which holds the voices as they were live. So
//!   the job also puts a mix together again from every voice and the Soundboard track (without
//!   the hits that were taken out). A voice that was not chosen keeps the effect it was given
//!   before, if it has such a version.
//! * **Original stays.** The versions are listed in `versions.toml` like Enhance's, with what was
//!   used; the switch between Original and the version is `choose-version`.

use super::hit_removal;
use super::voice_fx::{clamp_amount, params_map};
use crate::processing::{VersionEntry, VersionsFile};
use crate::service::{Service, lock};
use nv_dsp::{ChainSettings, VoiceEffect, VoiceFxParams};
use nv_ipc::worker::{ToWorker, VoiceFxJob, VoiceFxMix, VoiceFxVoice};
use nv_ipc::{PreviewRange, StudioTakeSummary, VOICE_FX_VERSION, VoiceFxApplied, VoiceFxApply};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// The folder in a take for versions with a voice effect.
pub(crate) const VOICE_FX_DIR: &str = "voice-fx";

/// The checked inputs of one job.
#[derive(Clone, Debug)]
pub(crate) struct ApplyPlan {
    params: Value,
    /// Every voice; `output` is the bare file name in the scratch folder.
    voices: Vec<VoiceFxVoice>,
    mix: Option<VoiceFxMix>,
    /// What to write in `versions.toml` for a voice track.
    applied: VoiceFxApplied,
    /// The mix's file, the voices with an effect in it and the hits taken out of it.
    mix_info: Option<(String, Vec<String>, String)>,
    /// The files that get a version, the mix last.
    pub(crate) tracks: Vec<String>,
    /// Play and export the version at once.
    pub(crate) select: bool,
    /// What people should know about the result.
    pub(crate) note: Option<String>,
}

impl ApplyPlan {
    /// What was used, for the version of `track`.
    pub(crate) fn applied(&self, track: &str) -> VoiceFxApplied {
        let mut a = self.applied.clone();
        match &self.mix_info {
            Some((file, voices, hits)) if file == track => {
                a.tracks.clone_from(voices);
                a.soundboard.clone_from(hits);
            }
            _ => a.tracks = vec![track.to_owned()],
        }
        a
    }

    /// The voice tracks that are not worked on.
    pub(crate) fn others(&self) -> Vec<String> {
        self.voices
            .iter()
            .filter(|v| v.output.is_none())
            .filter_map(|v| v.raw.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .collect()
    }

    /// The job for the worker. `name` gives a track's file name in the scratch folder.
    pub(crate) fn job(
        &self,
        num: u64,
        take_dir: &Path,
        scratch: &Path,
        preview: Option<PreviewRange>,
        name: impl Fn(&str) -> String,
    ) -> ToWorker {
        let out = |p: &PathBuf| scratch.join(name(&p.to_string_lossy()));
        ToWorker::VoiceFx(VoiceFxJob {
            job: num,
            take_dir: take_dir.to_path_buf(),
            scratch: scratch.to_path_buf(),
            params: self.params.clone(),
            voices: self
                .voices
                .iter()
                .map(|v| VoiceFxVoice {
                    output: v.output.as_ref().map(out),
                    ..v.clone()
                })
                .collect(),
            mix: self.mix.as_ref().map(|m| VoiceFxMix {
                output: out(&m.output),
                ..m.clone()
            }),
            preview,
        })
    }
}

/// Whether the track is the take's mix.
fn is_mix(name: &str) -> bool {
    name.eq_ignore_ascii_case("mix")
}

/// The version of the track with a voice effect, when it is chosen and still fits the take: the
/// file is there, as long as the recording (which may have been continued), and for the mix made
/// with the soundboard hits that are in it now.
pub(crate) fn chosen_version<'a>(
    versions: &'a VersionsFile,
    take_dir: &Path,
    file: &str,
    name: &str,
    hits: Option<&hit_removal::Active>,
) -> Option<&'a VersionEntry> {
    let t = versions
        .tracks
        .iter()
        .find(|t| t.file == file && t.selected == VOICE_FX_VERSION)?;
    let v = t.versions.iter().find(|v| v.id == VOICE_FX_VERSION)?;
    let fits_hits = !is_mix(name)
        || v.voice_fx.as_ref().map_or("", |a| a.soundboard.as_str())
            == hits.map_or("", |h| h.stamp.as_str());
    (fits_hits && same_length(&take_dir.join(&v.file), &take_dir.join(file))).then_some(v)
}

fn same_length(a: &Path, b: &Path) -> bool {
    let frames = |p: &Path| nv_export::WavReader::open(p).map(|r| r.frames()).ok();
    let n = frames(a);
    n.is_some() && n == frames(b)
}

/// The versions with a voice effect that are chosen now (the other tracks as recorded): what the
/// Edited export uses. `None` when there is none.
pub(crate) fn chosen(
    take_dir: &Path,
    hits: Option<&hit_removal::Active>,
) -> Result<Option<VersionsFile>, String> {
    let mut versions =
        VersionsFile::load(take_dir).map_err(|e| format!("load versions.toml: {e}"))?;
    if !versions
        .tracks
        .iter()
        .any(|t| t.selected == VOICE_FX_VERSION)
    {
        return Ok(None);
    }
    let journal = nv_record::Journal::read(take_dir).map_err(|e| format!("read take.toml: {e}"))?;
    let use_it: Vec<String> = journal
        .tracks
        .iter()
        .filter(|t| chosen_version(&versions, take_dir, &t.file, &t.name, hits).is_some())
        .map(|t| t.file.clone())
        .collect();
    versions.tracks.retain(|t| use_it.contains(&t.file));
    Ok((!versions.tracks.is_empty()).then_some(versions))
}

/// What the mixer has now for one voice.
#[derive(Clone, Copy, Default)]
struct StripNow {
    chain: Option<ChainSettings>,
    gain_db: f32,
    pan: f32,
}

impl Service {
    /// The mixer's settings now for the tracks called `names`, and its mix bus.
    fn strips_now(&self, names: &[&str]) -> (Vec<StripNow>, f32, nv_dsp::MixSettings) {
        let devices = self.studio_devices();
        let mut st = lock(&self.studio().state);
        let selected = st.selected_sources.clone();
        st.mixer.sync_devices(&devices, &selected);
        let mixer = &st.mixer;
        let strips = names
            .iter()
            .map(|name| {
                let strip = mixer.shown().find(|c| {
                    c.channel == *name
                        || c.label.eq_ignore_ascii_case(name)
                        || nv_ipc::pipewire_source_name(&c.channel)
                            .is_some_and(|n| n.eq_ignore_ascii_case(name))
                        || c.channel
                            .rsplit('/')
                            .next()
                            .is_some_and(|s| s.eq_ignore_ascii_case(name))
                        || (["TX1", "TX2"].contains(name)
                            && mixer.receivers.contains(&(c.channel.clone(), true)))
                });
                strip.map_or_else(StripNow::default, |c| StripNow {
                    // D17.6: a PodMic USB's strip stays off.
                    chain: c
                        .software_processing_allowed
                        .then(|| *c.active_chain())
                        .filter(|s| *s != with_nothing_on(s)),
                    gain_db: c.fader_db,
                    pan: c.pan,
                })
            })
            .collect();
        (strips, mixer.mix_fader_db, mixer.mix)
    }

    /// The effect by id: its values and what to write down about it.
    fn effect_to_apply(
        &self,
        id: &str,
        amount: Option<f32>,
    ) -> Result<(VoiceFxParams, VoiceFxApplied), String> {
        if amount.is_some_and(|a| !a.is_finite()) {
            return Err("The amount must be a number from 0 to 100.".into());
        }
        let ready = VoiceEffect::READY.into_iter().find(|e| e.id() == id);
        if let Some(e) = ready {
            let amount = clamp_amount(amount.unwrap_or(50.0));
            let params = e.params_at(amount);
            let applied = VoiceFxApplied {
                effect: e.id().to_owned(),
                name: e.name().to_owned(),
                amount: Some(amount),
                params: params_map(&params, false),
                applied_afterwards: true,
                ..VoiceFxApplied::default()
            };
            return Ok((params, applied));
        }
        if let Some(p) = self.saved_voice_effects().into_iter().find(|p| p.id == id) {
            let applied = VoiceFxApplied {
                effect: VoiceEffect::Custom.id().to_owned(),
                custom: Some(p.id),
                name: p.name,
                params: params_map(&p.params, false),
                applied_afterwards: true,
                ..VoiceFxApplied::default()
            };
            return Ok((p.params, applied));
        }
        let ids: Vec<&str> = VoiceEffect::READY.iter().map(|e| e.id()).collect();
        Err(format!(
            "No voice effect called {id:?}. Use one of {}, or a saved effect from voice-fx-list.",
            ids.join(", ")
        ))
    }

    /// Checks the request against the take and works out the job.
    pub(crate) fn plan_voice_fx(
        &self,
        r: &VoiceFxApply,
        take: &StudioTakeSummary,
    ) -> Result<ApplyPlan, String> {
        let id = &r.take;
        let (params, mut applied) = self.effect_to_apply(&r.effect, r.amount)?;
        let dir = &take.path;
        let is_sb = |f: &str, n: &str| f == nv_record::SOUNDBOARD_TRACK_FILE || n == "Soundboard";
        let voices: Vec<_> = take
            .tracks
            .iter()
            .filter(|t| !is_mix(&t.name) && !is_sb(&t.file, &t.name))
            .collect();
        if voices.is_empty() {
            return Err(format!(
                "Take \"{id}\" has no raw voice track to apply a voice effect to."
            ));
        }
        let mut chosen = vec![r.tracks.is_empty(); voices.len()];
        for want in &r.tracks {
            match voices
                .iter()
                .position(|t| t.file == *want || t.name.eq_ignore_ascii_case(want))
            {
                Some(i) => chosen[i] = true,
                None => {
                    let names: Vec<&str> = voices.iter().map(|t| t.file.as_str()).collect();
                    return Err(format!(
                        "Take \"{id}\" has no voice track \"{want}\"; its voice tracks are: {}. \
                         The mix is made again from them.",
                        names.join(", ")
                    ));
                }
            }
        }
        for t in take.tracks.iter().filter(|t| !is_sb(&t.file, &t.name)) {
            if !dir.join(&t.file).is_file() {
                return Err(format!(
                    "The track file {} of take \"{id}\" is missing on disk.",
                    t.file
                ));
            }
        }

        let versions = VersionsFile::load(dir).map_err(|e| format!("versions.toml: {e}"))?;
        let names: Vec<&str> = voices.iter().map(|t| t.name.as_str()).collect();
        let (strips, fader_db, mix_bus) = self.strips_now(&names);
        let used_settings = r.voice_settings
            && strips
                .iter()
                .zip(&chosen)
                .any(|(s, on)| *on && s.chain.is_some());
        applied.voice_settings = used_settings;
        let json = |v: serde_json::Result<Value>| v.map_err(|e| e.to_string());

        let mut in_mix = Vec::new();
        let mut plain = Vec::new();
        let mut out = Vec::with_capacity(voices.len());
        for ((t, on), strip) in voices.iter().zip(&chosen).zip(&strips) {
            let raw = dir.join(&t.file);
            let before = versions
                .tracks
                .iter()
                .find(|v| v.file == t.file)
                .and_then(|v| v.versions.iter().find(|e| e.id == VOICE_FX_VERSION))
                .map(|e| dir.join(&e.file))
                .filter(|p| !on && same_length(p, &raw));
            if *on || before.is_some() {
                in_mix.push(t.file.clone());
            } else {
                plain.push(t.name.as_str());
            }
            let chain = match strip.chain {
                Some(c) if r.voice_settings && before.is_none() => {
                    Some(json(serde_json::to_value(c))?)
                }
                _ => None,
            };
            out.push(VoiceFxVoice {
                input: before.unwrap_or_else(|| raw.clone()),
                raw,
                chain,
                output: on.then(|| PathBuf::from(&t.file)),
                gain_db: strip.gain_db,
                pan: strip.pan,
            });
        }

        let mut tracks: Vec<String> = voices
            .iter()
            .zip(&chosen)
            .filter(|(_, on)| **on)
            .map(|(t, _)| t.file.clone())
            .collect();
        let (mut mix, mut mix_info) = (None, None);
        if let Some(m) = take
            .tracks
            .iter()
            .find(|t| is_mix(&t.name) && t.channels == 2)
        {
            let hits = hit_removal::active(dir);
            let soundboard = take
                .tracks
                .iter()
                .find(|t| is_sb(&t.file, &t.name))
                .map(|t| {
                    hits.as_ref()
                        .and_then(|h| h.for_track(&t.file))
                        .map_or_else(|| dir.join(&t.file), Path::to_path_buf)
                })
                .filter(|p| p.is_file());
            mix = Some(VoiceFxMix {
                recorded: dir.join(&m.file),
                soundboard,
                output: PathBuf::from(&m.file),
                fader_db,
                limiter: if mix_bus.limiter.enabled {
                    Some(json(serde_json::to_value(mix_bus.limiter.params))?)
                } else {
                    None
                },
            });
            mix_info = Some((
                m.file.clone(),
                in_mix,
                hits.map(|h| h.stamp).unwrap_or_default(),
            ));
            tracks.push(m.file.clone());
        }

        Ok(ApplyPlan {
            params: json(serde_json::to_value(params))?,
            voices: out,
            mix,
            applied,
            note: note(mix_info.is_some(), used_settings, &plain, dir),
            mix_info,
            tracks,
            select: r.select && r.preview.is_none(),
        })
    }
}

/// `s` with every stage off and no trim (the other values as they are).
fn with_nothing_on(s: &ChainSettings) -> ChainSettings {
    let mut off = *s;
    off.trim_db = 0.0;
    for id in nv_dsp::StageId::CHAIN {
        off.set_enabled(id, false);
    }
    off
}

/// What people should know about the result.
fn note(mix: bool, settings: bool, plain: &[&str], dir: &Path) -> Option<String> {
    if !mix {
        return None;
    }
    let how = if settings {
        "with the voice settings the mixer has now"
    } else {
        "without the mixer's voice settings"
    };
    let mut text = format!("The mix was put together again from the raw tracks, {how}.");
    if !plain.is_empty() {
        let live = nv_record::read_voice_fx_uses(dir);
        text.push_str(&format!(
            " {} {} no effect in it{}.",
            plain.join(" and "),
            if plain.len() == 1 { "has" } else { "have" },
            if live.is_empty() {
                ""
            } else {
                ", also where one was on while recording"
            }
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests;

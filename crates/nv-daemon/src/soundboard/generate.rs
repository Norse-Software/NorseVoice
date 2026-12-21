//! "Generate a sound…" (D17.44): sounds made by code from fixed recipes. A generated sound is
//! stored like an imported one (a WAV in the clips folder named by its SHA-256, measured for
//! -18 LUFS, with name, license `CC0, generated with Norse Voice` and origin) and, unless it goes
//! to the library only, put on an empty pad as one undo step. A preview plays in the headphones
//! only and stores nothing in the library.
//!
//! The sound is made outside the soundboard lock (F9); the lock is taken to read the banks and
//! again to write them, and the slot is checked again at the second step.

use super::{ActivePadVoice, err};
use crate::service::{Service, lock};
use nv_audio::proto::{
    Command as EngineCommand, PadAudioSpec, SoundboardPlayMode as AudioPlayMode,
};
use nv_ipc::{
    Response, SoundboardClipInfo, SoundboardGeneratedSound, SoundboardRecipe,
    SoundboardSynthParams, StudioCaller,
};
use nv_soundboard::{
    MAX_PADS_PER_BANK, PITCH_RANGE, PlayMode, RECIPES, Recipe, SynthParams, validate_id,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// The engine pad id of the preview. It starts with `_`, which no real pad id may, so it never
/// meets a pad of a bank.
pub const PREVIEW_PAD_ID: &str = "_generator-preview";

/// The file the preview is written to: `preview/generated-preview.wav` next to the clips folder
/// (never inside it, so the preview is never in the library).
pub(super) fn preview_path(clips_dir: &Path) -> Option<PathBuf> {
    Some(
        clips_dir
            .parent()?
            .join("preview")
            .join("generated-preview.wav"),
    )
}

fn to_params(p: &SoundboardSynthParams) -> SynthParams {
    SynthParams {
        length_ms: p.length_ms,
        pitch: p.pitch,
        brightness: p.brightness,
    }
}

/// The recipes as the protocol carries them.
pub fn recipe_list() -> Vec<SoundboardRecipe> {
    RECIPES
        .iter()
        .map(|r| SoundboardRecipe {
            id: r.id.to_owned(),
            name: r.name.to_owned(),
            description: r.description.to_owned(),
            default_length_ms: r.default_length_ms,
            min_length_ms: r.min_length_ms,
            max_length_ms: r.max_length_ms,
            min_pitch: PITCH_RANGE.0,
            max_pitch: PITCH_RANGE.1,
            brightness_does: r.brightness_does.to_owned(),
        })
        .collect()
}

impl Service {
    /// The recipes of "Generate a sound…".
    pub(super) fn soundboard_recipes(&self) -> Response {
        Response::SoundboardRecipes {
            recipes: recipe_list(),
        }
    }

    /// Makes a sound from a recipe, stores it in the clip library and (unless `library_only`)
    /// puts it on an empty pad.
    pub(super) fn soundboard_generate_sound(
        &self,
        recipe: &str,
        params: &SoundboardSynthParams,
        bank_id: Option<&str>,
        slot: Option<u8>,
        library_only: bool,
        by: StudioCaller,
    ) -> Response {
        if let Some(refusal) = self.agent_board_edit_refusal(by, "Generating a sound") {
            return refusal;
        }
        let recipe = match Recipe::from_id(recipe) {
            Ok(r) => r,
            Err(e) => return err(e.to_string()),
        };
        let synth = to_params(params);
        if let Err(e) = synth.resolve(recipe) {
            return err(e.to_string());
        }
        if library_only && (bank_id.is_some() || slot.is_some()) {
            return err(
                "A sound for the library only goes on no pad: leave out bank and slot, or put it \
                 on a pad.",
            );
        }
        if let Some(id) = bank_id
            && let Err(e) = validate_id("bank", id)
        {
            return err(e.to_string());
        }
        if let Some(s) = slot
            && usize::from(s) >= MAX_PADS_PER_BANK
        {
            return err(format!(
                "Slot {s} does not exist: the slots are 0 to {}.",
                MAX_PADS_PER_BANK - 1
            ));
        }

        // Look at the board briefly: which bank, and is there room?
        let (target_id, clips_dir) = {
            let st = lock(&self.soundboard().state);
            let Some(clips_dir) = st.config.clips_dir.clone() else {
                return err("The soundboard has no clips folder, so the sound cannot be stored.");
            };
            if library_only {
                (None, clips_dir)
            } else {
                let banks = match st.load_banks() {
                    Ok(b) => b,
                    Err(msg) => return err(msg),
                };
                let target = match bank_id {
                    Some(id) => banks.iter().find(|b| b.id == id),
                    None => st
                        .active_bank_id
                        .as_deref()
                        .and_then(|id| banks.iter().find(|b| b.id == id))
                        .or_else(|| banks.first()),
                };
                let Some(target) = target else {
                    return err(match bank_id {
                        Some(id) => format!("Soundboard bank {id:?} was not found."),
                        None => "There is no soundboard bank to put the sound on.".to_owned(),
                    });
                };
                if let Some(msg) = super::library::slot_problem(target, slot) {
                    return err(msg);
                }
                (Some(target.id.clone()), clips_dir)
            }
        };

        // Made, checked and measured outside the lock (F9).
        let generated = match nv_soundboard::generate_clip(recipe, &synth, &clips_dir) {
            Ok(g) => g,
            Err(e) => return err(format!("The sound could not be made: {e}")),
        };
        let sound = SoundboardGeneratedSound {
            sha256: generated.clip.sha256.clone().unwrap_or_default(),
            title: generated.title.clone(),
            recipe: recipe.id().to_owned(),
            file: generated.clip.path.clone(),
            duration_ms: generated.clip.duration_ms.unwrap_or(0),
            params: SoundboardSynthParams {
                length_ms: Some(generated.params.length_ms),
                pitch: Some(generated.params.pitch),
                brightness: Some(generated.params.brightness),
            },
            info: SoundboardClipInfo {
                license: generated.clip.license.clone(),
                author: generated.clip.author.clone(),
                source_url: None,
                tags: generated.clip.tags.clone(),
            },
        };
        let Some(target_id) = target_id else {
            return Response::SoundboardGenerated {
                sound,
                bank_id: None,
                pad: None,
            };
        };
        match self.place_on_empty_pad(
            &target_id,
            slot,
            generated.clip,
            generated.loudness,
            generated.title,
            by,
        ) {
            Ok((bank_id, pad)) => Response::SoundboardGenerated {
                sound,
                bank_id: Some(bank_id),
                pad: Some(Box::new(pad)),
            },
            // The file stays in the library; only the pad could not be made.
            Err(msg) => err(format!(
                "{msg} The sound was added to the library instead (see the Library)."
            )),
        }
    }

    /// Makes a sound and plays it in the headphones only, at the level a pad would play it.
    /// Nothing goes into the library or onto a pad; no recording is marked.
    pub(super) fn soundboard_preview_sound(
        &self,
        recipe: &str,
        params: &SoundboardSynthParams,
    ) -> Response {
        self.ensure_soundboard_pipewire_probed();
        if let Err(why) = self.sentinel().check_soundboard() {
            return err(format!(
                "Soundboard playback is switched off ({why}). Fix the cause, then press Try \
                 again in the Soundboard tab or run `norse-voice-ctl soundboard retry`."
            ));
        }
        let recipe = match Recipe::from_id(recipe) {
            Ok(r) => r,
            Err(e) => return err(e.to_string()),
        };
        let Some(path) = ({
            let st = lock(&self.soundboard().state);
            st.config.clips_dir.as_deref().and_then(preview_path)
        }) else {
            return err(
                "The soundboard has no clips folder, so there is nowhere to make the preview.",
            );
        };

        // Made and measured outside the lock (F9).
        let sound = match nv_soundboard::synthesize(recipe, &to_params(params)) {
            Ok(s) => s,
            Err(e) => return err(e.to_string()),
        };
        let gain_db = match nv_soundboard::plan_generated(&sound) {
            Ok(l) => l.computed_gain_db as f32,
            Err(e) => return err(format!("The sound could not be measured: {e}")),
        };
        let duration_ms = sound.duration_ms();
        if let Err(e) = write_preview(&path, &sound) {
            return err(format!("The preview could not be written: {e}"));
        }

        let need_lease = !lock(&self.soundboard().state).lease_active;
        if need_lease {
            if let Err(msg) = self.acquire_playback_lease() {
                return err(msg);
            }
            if let Err(why) = self.sb_command(&EngineCommand::SoundboardOpen { sink: None }) {
                self.release_playback_lease();
                return err(format!("The soundboard could not start playing: {why}"));
            }
        }
        let spec = PadAudioSpec {
            pad_id: PREVIEW_PAD_ID.to_owned(),
            label: format!("Preview: {}", sound.title()),
            path,
            mode: AudioPlayMode::OneShot,
            trim_start_ms: 0,
            trim_end_ms: None,
            fade_in_ms: 0,
            fade_out_ms: 30,
            gain_db,
            cue_only: true,
            voice_mix: true,
        };
        let sent = self
            .sb_command(&EngineCommand::SoundboardPutPad { pad: spec })
            .and_then(|()| {
                self.sb_command(&EngineCommand::SoundboardPlay {
                    pad_id: PREVIEW_PAD_ID.to_owned(),
                    cue_only: Some(true),
                    gain_db: 0.0,
                    mode: Some(AudioPlayMode::OneShot),
                })
            });
        if let Err(why) = sent {
            if need_lease {
                let _ = self.sb_command(&EngineCommand::SoundboardClose);
                self.release_playback_lease();
            }
            return err(format!("The preview could not be played: {why}"));
        }
        {
            let mut st = lock(&self.soundboard().state);
            let now = Instant::now();
            st.prune_finished_voices(now);
            if need_lease {
                st.lease_active = true;
            }
            // Kept so the playback stream stays open until the preview ends; never shown in the
            // status (see `status_snapshot`).
            st.active_pads.retain(|v| v.pad_id != PREVIEW_PAD_ID);
            st.active_pads.push(ActivePadVoice {
                bank_id: String::new(),
                pad_id: PREVIEW_PAD_ID.to_owned(),
                label: format!("Preview: {}", sound.title()),
                mode: PlayMode::OneShot,
                cue_only: true,
                started_at: now,
                duration_ms: Some(duration_ms),
                reported_position_ms: None,
                engine_confirmed: false,
                by: StudioCaller::User,
            });
        }
        self.sync_soundboard_idle_timer();
        Response::SoundboardPreview { duration_ms }
    }
}

/// Writes the preview WAV through a temporary file and a rename, so the engine never reads a
/// half-written file.
fn write_preview(path: &Path, sound: &nv_soundboard::GeneratedSound) -> std::io::Result<()> {
    let bytes = sound
        .wav_bytes()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    let dir = path
        .parent()
        .ok_or_else(|| std::io::Error::other("the preview path has no folder"))?;
    fs::create_dir_all(dir)?;
    if fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(std::io::Error::other(
            "refusing to write the preview into a symlinked folder",
        ));
    }
    let tmp = dir.join(".generated-preview.wav.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_preview_lives_next_to_the_clips_folder_not_in_it() {
        let p = preview_path(Path::new("/data/norse-voice/soundboard/clips")).unwrap();
        assert_eq!(
            p,
            Path::new("/data/norse-voice/soundboard/preview/generated-preview.wav")
        );
        assert!(validate_id("pad", PREVIEW_PAD_ID).is_err());
    }

    #[test]
    fn every_recipe_is_listed_with_its_limits() {
        let list = recipe_list();
        assert_eq!(list.len(), RECIPES.len());
        assert!(list.iter().any(|r| r.id == "censor-beep"));
        assert!(list.iter().all(|r| r.min_length_ms <= r.max_length_ms));
    }
}

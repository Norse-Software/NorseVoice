//! "Apply voice effect…" on a finished recording (VX7, D17.56): the wire types.
//!
//! It is one more kind of processing job, next to Enhance, so it uses the same requests, events
//! and switch between versions (see [`crate::ProcessingJobSpec`]):
//!
//! | Request | What |
//! |---|---|
//! | `processing-start` with `{"kind": "voice-fx", ...}` ([`VoiceFxApply`]) | Queue the job; answered with the job |
//! | `processing-status`, `processing-cancel` | As for every job |
//! | `processing-start` with `{"kind": "choose-version", "version": "voice-fx"}` | Play and export the version with the effect (`"original"` goes back) |
//!
//! The job makes a new **version** of every chosen voice track,
//! `<take>/voice-fx/<track>.voice-fx.wav`, always from the raw track (so an effect that was on
//! while recording is not applied twice), and of the mix (`Mix.voice-fx.wav`), put together from
//! the voices and the Soundboard track. Every file has the length of the raw track and is lined
//! up with it sample for sample. The recorded files are never changed. What was used is written
//! to the version's entry in `<take>/versions.toml` ([`VoiceFxApplied`]).

use crate::PreviewRange;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The version id the job makes, in `versions.toml` and for `choose-version`.
pub const VOICE_FX_VERSION: &str = "voice-fx";

/// The job: which take, which tracks and which effect.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxApply {
    /// Take id (folder name) from `studio-list-takes`.
    pub take: String,
    /// Voice tracks that get the effect, by file or name; empty is every voice track. The mix
    /// and the Soundboard track cannot be named: the mix is made again from the voices.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tracks: Vec<String>,
    /// A ready-made effect (`"robot"`) or a saved effect's id, from `voice-fx-list`.
    pub effect: String,
    /// The ready-made effect's one slider, 0 to 100 (default 50). Not used by a saved effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f32>,
    /// Shape the voices with the mixer's voice settings as they are now (EQ, compressor, ...)
    /// before the effect, as the live path does. The take does not hold the settings it was
    /// recorded with. `false` uses the plain raw voice.
    #[serde(default = "crate::studio::default_true")]
    pub voice_settings: bool,
    /// Play and export the new version at once. `false` leaves the version that is chosen now.
    #[serde(default)]
    pub select: bool,
    /// Only this range, as a preview (not a version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<PreviewRange>,
}

/// What a version was made with, in `<take>/versions.toml` and
/// [`VersionInfo::voice_fx`](crate::VersionInfo::voice_fx).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceFxApplied {
    /// The effect's id: ready-made, or `"custom"` for a saved one.
    pub effect: String,
    /// The saved effect's id, when `effect` is `"custom"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom: Option<String>,
    /// What the menu showed for it.
    pub name: String,
    /// The slider, 0 to 100, for a ready-made effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<f32>,
    /// It was applied after the recording, not while recording (always true here; the effects
    /// that were on while recording are `[[voice_fx]]` in `take.toml`).
    pub applied_afterwards: bool,
    /// The mixer's voice settings shaped the voice before the effect.
    #[serde(default)]
    pub voice_settings: bool,
    /// The voice track files that have the effect: the track itself, or for the mix the voices
    /// in it.
    #[serde(default)]
    pub tracks: Vec<String>,
    /// For the mix: which soundboard hits were taken out of it when it was made (empty when
    /// none was). When the hits change, the mix is not used until the effect is applied again.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub soundboard: String,
    /// Every value the effect used, by parameter id (`"voice-fx.pitch"`), in physical units.
    #[serde(default)]
    pub params: BTreeMap<String, f32>,
}

/// The job as the service sends it to the worker.
pub mod worker {
    use super::PreviewRange;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;

    /// One voice of the take.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct VoiceFxVoice {
        /// The raw track.
        pub raw: PathBuf,
        /// What to read: the raw track, or for a voice that keeps an effect it already has,
        /// that version.
        pub input: PathBuf,
        /// `nv_dsp::ChainSettings`: the mixer's voice settings, run before the effect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub chain: Option<serde_json::Value>,
        /// The result inside the job's scratch folder, for a voice that gets the effect. `None`
        /// for a voice that is only needed in the mix.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub output: Option<PathBuf>,
        /// Its fader in the mix, in dB.
        pub gain_db: f32,
        /// Its place in the mix, -1 (left) to 1 (right).
        pub pan: f32,
    }

    /// The mix to put together from the voices.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct VoiceFxMix {
        /// The recorded mix: the new one gets its length.
        pub recorded: PathBuf,
        /// The Soundboard track, when the take has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub soundboard: Option<PathBuf>,
        /// The result inside the job's scratch folder.
        pub output: PathBuf,
        /// The mix fader, in dB.
        pub fader_db: f32,
        /// `nv_dsp::LimiterParams` of the mix limiter; `None` when it is off.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub limiter: Option<serde_json::Value>,
    }

    /// Apply a voice effect to one or more raw tracks, and make the mix again.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct VoiceFxJob {
        /// Job number (the service's).
        pub job: u64,
        /// The take folder (read only).
        pub take_dir: PathBuf,
        /// The job's scratch folder: the only place the job may write.
        pub scratch: PathBuf,
        /// `nv_dsp::VoiceFxParams`: the effect's values.
        pub params: serde_json::Value,
        /// Every voice of the take, in the take's order.
        pub voices: Vec<VoiceFxVoice>,
        /// The mix, when the take has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub mix: Option<VoiceFxMix>,
        /// Only this range of the take (a preview).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub preview: Option<PreviewRange>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worker::ToWorker;
    use crate::{ProcessingJobSpec, ProcessingKind, ProcessingStartRequest, Request, StudioCaller};
    use serde_json::json;

    fn round_trip<T: Serialize + for<'de> Deserialize<'de> + PartialEq + std::fmt::Debug>(v: &T) {
        let text = serde_json::to_string(v).unwrap();
        assert_eq!(&serde_json::from_str::<T>(&text).unwrap(), v, "{text}");
    }

    #[test]
    fn the_request_goes_there_and_back() {
        let apply = VoiceFxApply {
            take: "2026-12-20 Take 1".into(),
            tracks: vec!["TX1".into()],
            effect: "robot".into(),
            amount: Some(62.5),
            voice_settings: false,
            select: true,
            preview: Some(PreviewRange {
                from_frame: 48_000,
                to_frame: 96_000,
            }),
        };
        let spec = ProcessingJobSpec::VoiceFx(apply);
        assert_eq!(spec.kind(), ProcessingKind::VoiceFx);
        assert_eq!(spec.take(), "2026-12-20 Take 1");
        let req = Request::ProcessingStart(ProcessingStartRequest {
            job: spec,
            by: StudioCaller::User,
        });
        round_trip(&req);
        let v = serde_json::to_value(&req).unwrap();
        assert_eq!(v["op"], "processing-start");
        assert_eq!(v["job"]["kind"], "voice-fx");
        assert_eq!(v["job"]["effect"], "robot");
    }

    #[test]
    fn a_short_request_gets_the_defaults() {
        let spec: ProcessingJobSpec =
            serde_json::from_value(json!({"kind": "voice-fx", "take": "t", "effect": "cave"}))
                .unwrap();
        let ProcessingJobSpec::VoiceFx(a) = spec else {
            panic!("not a voice effect job")
        };
        assert!(a.tracks.is_empty() && a.amount.is_none() && a.preview.is_none());
        assert!(a.voice_settings, "the mixer's settings are used by default");
        assert!(!a.select, "a version is not chosen unless asked for");
    }

    #[test]
    fn what_was_applied_goes_there_and_back() {
        round_trip(&VoiceFxApplied {
            effect: "custom".into(),
            custom: Some("my-orc".into()),
            name: "My orc".into(),
            amount: None,
            applied_afterwards: true,
            voice_settings: true,
            tracks: vec!["01 TX1.wav".into()],
            soundboard: "[1]".into(),
            params: BTreeMap::from([("voice-fx.pitch".into(), -5.3)]),
        });
        let old: VoiceFxApplied = serde_json::from_value(
            json!({"effect": "robot", "name": "Robot", "applied_afterwards": true}),
        )
        .unwrap();
        assert!(old.params.is_empty() && old.soundboard.is_empty());
    }

    #[test]
    fn the_worker_job_goes_there_and_back() {
        let job = ToWorker::VoiceFx(worker::VoiceFxJob {
            job: 7,
            take_dir: "/takes/t".into(),
            scratch: "/takes/.nv-processing/job-7".into(),
            params: json!({"pitch_st": -4.0}),
            voices: vec![worker::VoiceFxVoice {
                raw: "/takes/t/01 TX1.wav".into(),
                input: "/takes/t/01 TX1.wav".into(),
                chain: Some(json!({"trim_db": 3.0})),
                output: Some("/takes/.nv-processing/job-7/01 TX1.wav".into()),
                gain_db: -2.0,
                pan: 0.25,
            }],
            mix: Some(worker::VoiceFxMix {
                recorded: "/takes/t/Mix.wav".into(),
                soundboard: Some("/takes/t/Soundboard.wav".into()),
                output: "/takes/.nv-processing/job-7/Mix.wav".into(),
                fader_db: 0.0,
                limiter: Some(json!({"ceiling_db": -1.0})),
            }),
            preview: None,
        });
        round_trip(&job);
        assert_eq!(serde_json::to_value(&job).unwrap()["op"], "voice-fx");
    }
}

//! "Preview 10 s" (research 06 §7.1): enhance a short range of a take into a small file, for the
//! worker process. The range is read into memory, so it is meant for seconds, not minutes.

use std::fs;
use std::path::Path;

use crate::engine::{Continue, Enhancer};
use crate::error::{Error, Result};
use crate::wav::{F32Writer, WavReader};

/// The longest range [`Enhancer::enhance_range`] takes, in seconds.
pub const MAX_RANGE_SECONDS: u64 = 120;

impl Enhancer {
    /// Enhances frames `from_frame..to_frame` of `input` into `output` (32-bit float WAV at the
    /// input's rate and channel count, exactly as many frames as the range, lined up with it). The
    /// end is clamped to the file; the range may be at most [`MAX_RANGE_SECONDS`] long. The file
    /// appears atomically; on any error none is left. Returns the frames written.
    pub fn enhance_range(
        &self,
        input: &Path,
        output: &Path,
        from_frame: u64,
        to_frame: u64,
        progress: impl FnMut(f32) -> Continue,
    ) -> Result<u64> {
        let mut reader = WavReader::open(input)?;
        let (rate, channels, frames) = (reader.sample_rate(), reader.channels(), reader.frames());
        let to = to_frame.min(frames);
        if from_frame >= to {
            return Err(Error::Invalid(format!(
                "the range {from_frame}..{to_frame} holds no audio (the track has {frames} frames)"
            )));
        }
        if to - from_frame > MAX_RANGE_SECONDS * u64::from(rate) {
            return Err(Error::Invalid(format!(
                "a preview is at most {MAX_RANGE_SECONDS} s long"
            )));
        }
        let mut samples = Vec::new();
        reader.read_into(from_frame, to - from_frame, &mut samples)?;
        drop(reader);
        let out = self.enhance_buffer(rate, channels, &samples, progress)?;
        let part = Self::part_path(output);
        let written = (|| {
            let mut w = F32Writer::create(&part, channels, rate, [0; 32])?;
            w.write(&out)?;
            w.finish()
        })();
        match written {
            Ok(n) => {
                fs::rename(&part, output).inspect_err(|_| {
                    let _ = fs::remove_file(&part);
                })?;
                Ok(n)
            }
            Err(e) => {
                let _ = fs::remove_file(&part);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Continue, EnhanceOptions, Enhancer, FakeModel};
    use std::sync::Arc;

    #[test]
    fn a_range_comes_out_as_long_as_it_went_in() {
        let dir = std::env::temp_dir().join(format!("nv-enhance-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut w = hound::WavWriter::create(&input, spec).unwrap();
        for i in 0..96_000u32 {
            w.write_sample(0.1 * (i as f32 * 0.05).sin()).unwrap();
        }
        w.finalize().unwrap();
        let e = Enhancer::with_model(Arc::new(FakeModel::default()), EnhanceOptions::default())
            .unwrap();
        let out = dir.join("out.wav");
        let n = e
            .enhance_range(&input, &out, 24_000, 72_000, |_| Continue::Yes)
            .unwrap();
        assert_eq!(n, 48_000);
        assert_eq!(hound::WavReader::open(&out).unwrap().duration(), 48_000);
        assert!(
            e.enhance_range(&input, &dir.join("x.wav"), 96_000, 99_000, |_| {
                Continue::Yes
            })
            .is_err()
        );
        assert!(!dir.join("x.wav").exists());
        assert!(
            e.enhance_range(&input, &dir.join("y.wav"), 0, 48_000, |_| Continue::Cancel)
                .is_err()
        );
        assert!(!dir.join("y.wav").exists() && !Enhancer::part_path(&dir.join("y.wav")).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

//! Strength as a blend of the original and the enhanced take (research 06, section 7.1). Both
//! are lined up sample for sample, so the slider works at playback and export without running the
//! model again. 0 % gives the original bit for bit, 100 % the enhanced file bit for bit.

use std::fs;
use std::path::Path;

use crate::engine::{Continue, Enhancer};
use crate::error::{Error, Result};
use crate::wav::{F32Writer, WavReader};

/// `out = original + strength * (enhanced - original)`, with `strength` clamped to 0..=1.
/// At 0 (or below, or NaN) `out` is a copy of `original`; at 1 it is a copy of `enhanced`.
/// All three slices must have the same length.
pub fn mix(original: &[f32], enhanced: &[f32], strength: f32, out: &mut [f32]) {
    assert_eq!(original.len(), enhanced.len(), "mix: lengths differ");
    assert_eq!(original.len(), out.len(), "mix: lengths differ");
    let s = if strength.is_nan() {
        0.0
    } else {
        strength.clamp(0.0, 1.0)
    };
    if s == 0.0 {
        out.copy_from_slice(original);
    } else if s == 1.0 {
        out.copy_from_slice(enhanced);
    } else {
        for ((o, &a), &b) in out.iter_mut().zip(original).zip(enhanced) {
            *o = a + s * (b - a);
        }
    }
}

/// [`mix`] in place: `buf` holds the original and becomes the blend.
pub fn mix_in_place(buf: &mut [f32], enhanced: &[f32], strength: f32) {
    assert_eq!(buf.len(), enhanced.len(), "mix: lengths differ");
    let s = if strength.is_nan() {
        0.0
    } else {
        strength.clamp(0.0, 1.0)
    };
    if s == 0.0 {
        return;
    }
    if s == 1.0 {
        buf.copy_from_slice(enhanced);
        return;
    }
    for (a, &b) in buf.iter_mut().zip(enhanced) {
        *a += s * (b - *a);
    }
}

/// Writes the blend of two WAV files with the same rate, channels and length to `output`
/// (32-bit float, atomically). For export of a track at a chosen strength.
pub fn mix_files(
    original: &Path,
    enhanced: &Path,
    output: &Path,
    strength: f32,
    mut progress: impl FnMut(f32) -> Continue,
) -> Result<()> {
    let mut a = WavReader::open(original)?;
    let mut b = WavReader::open(enhanced)?;
    if (a.sample_rate(), a.channels(), a.frames()) != (b.sample_rate(), b.channels(), b.frames()) {
        return Err(Error::Invalid(format!(
            "the files do not match: {} Hz, {} ch, {} frames against {} Hz, {} ch, {} frames",
            a.sample_rate(),
            a.channels(),
            a.frames(),
            b.sample_rate(),
            b.channels(),
            b.frames()
        )));
    }
    let part = Enhancer::part_path(output);
    let mut w = F32Writer::create(&part, a.channels(), a.sample_rate(), [0; 32])?;
    let result = (|| {
        const BLOCK: u64 = 48_000;
        let total = a.frames();
        let (mut x, mut y) = (Vec::new(), Vec::new());
        let mut out = Vec::new();
        let mut done = 0;
        while done < total {
            if progress(done as f32 / total as f32) != Continue::Yes {
                return Err(Error::Cancelled);
            }
            let n = BLOCK.min(total - done);
            x.clear();
            y.clear();
            a.read_into(done, n, &mut x)?;
            b.read_into(done, n, &mut y)?;
            out.resize(x.len(), 0.0);
            mix(&x, &y, strength, &mut out);
            w.write(&out)?;
            done += n;
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            w.finish()?;
            fs::rename(&part, output).inspect_err(|_| {
                let _ = fs::remove_file(&part);
            })?;
            let _ = progress(1.0);
            Ok(())
        }
        Err(e) => {
            drop(w);
            let _ = fs::remove_file(&part);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_are_exact_copies() {
        let a = [0.1f32, -0.3, f32::MIN_POSITIVE, 0.999_999_9];
        let b = [0.7f32, 0.2, -0.5, f32::MAX];
        let mut o = [0.0f32; 4];
        mix(&a, &b, 0.0, &mut o);
        assert_eq!(o.map(f32::to_bits), a.map(f32::to_bits));
        mix(&a, &b, -1.0, &mut o);
        assert_eq!(o.map(f32::to_bits), a.map(f32::to_bits));
        mix(&a, &b, f32::NAN, &mut o);
        assert_eq!(o.map(f32::to_bits), a.map(f32::to_bits));
        mix(&a, &b, 1.0, &mut o);
        assert_eq!(o.map(f32::to_bits), b.map(f32::to_bits));
        mix(&a, &b, 0.5, &mut o);
        assert!((o[0] - 0.4).abs() < 1e-7);
        let mut c = a;
        mix_in_place(&mut c, &b, 0.0);
        assert_eq!(c.map(f32::to_bits), a.map(f32::to_bits));
    }
}

//! Models: the pinned model files, loading them, and the [`Denoiser`] trait that the real model
//! (DeepFilterNet3) and the [`FakeModel`](crate::FakeModel) share.

use std::fs;
use std::io::Read;
use std::path::Path;

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

use crate::df::tract::{Df3Graphs, Df3Session};
use crate::error::{Error, Result};

// The pins (D17.32: SHA-256 locked in the code) live in the lean catalogue of `nv-models`, so the
// service can list models without compiling tract. They are re-exported from here unchanged.
pub use nv_models::enhance::{DEEPFILTERNET3, MODELS, ModelPin, PinnedFile};

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Checks size and SHA-256 of `bytes` against a pin.
pub fn verify_bytes(bytes: &[u8], pin: &PinnedFile) -> Result<()> {
    if bytes.len() as u64 != pin.bytes {
        return Err(Error::Model(format!(
            "{}: {} bytes, expected {}",
            pin.name,
            bytes.len(),
            pin.bytes
        )));
    }
    let sum = sha256_hex(bytes);
    if sum != pin.sha256 {
        return Err(Error::Model(format!(
            "{}: SHA-256 {sum} does not match the pinned {}",
            pin.name, pin.sha256
        )));
    }
    Ok(())
}

/// The DeepFilterNet3 files in memory: `config.ini` and the three ONNX graphs.
#[derive(Clone)]
pub struct ModelFiles {
    pub(crate) config: String,
    pub(crate) enc: Vec<u8>,
    pub(crate) erb_dec: Vec<u8>,
    pub(crate) df_dec: Vec<u8>,
}

impl std::fmt::Debug for ModelFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelFiles")
            .field("enc_bytes", &self.enc.len())
            .field("erb_dec_bytes", &self.erb_dec.len())
            .field("df_dec_bytes", &self.df_dec.len())
            .finish()
    }
}

impl ModelFiles {
    /// Reads the archive and checks it against `pin` (size and SHA-256) before unpacking.
    pub fn from_archive_verified(path: &Path, pin: &ModelPin) -> Result<Self> {
        let bytes = fs::read(path)?;
        verify_bytes(&bytes, &pin.archive)?;
        Self::from_archive_bytes(&bytes)
    }

    /// Reads a DeepFilterNet ONNX archive (`*.tar.gz` with `enc.onnx`, `erb_dec.onnx`,
    /// `df_dec.onnx` and `config.ini`) without checking a pin.
    pub fn from_archive(path: &Path) -> Result<Self> {
        Self::from_archive_bytes(&fs::read(path)?)
    }

    /// Like [`ModelFiles::from_archive`], from memory.
    pub fn from_archive_bytes(bytes: &[u8]) -> Result<Self> {
        let mut archive = tar::Archive::new(GzDecoder::new(bytes));
        let mut config = None;
        let mut enc = None;
        let mut erb_dec = None;
        let mut df_dec = None;
        let entries = archive
            .entries()
            .map_err(|e| Error::Model(format!("cannot read the model archive: {e}")))?;
        for entry in entries {
            let mut entry =
                entry.map_err(|e| Error::Model(format!("damaged model archive: {e}")))?;
            let path = entry
                .path()
                .map_err(|e| Error::Model(format!("damaged model archive: {e}")))?
                .into_owned();
            let slot = if path.ends_with("enc.onnx") {
                &mut enc
            } else if path.ends_with("erb_dec.onnx") {
                &mut erb_dec
            } else if path.ends_with("df_dec.onnx") {
                &mut df_dec
            } else if path.ends_with("config.ini") {
                let mut text = String::new();
                entry
                    .read_to_string(&mut text)
                    .map_err(|e| Error::Model(format!("config.ini: {e}")))?;
                config = Some(text);
                continue;
            } else {
                continue;
            };
            let mut buf = Vec::new();
            entry
                .read_to_end(&mut buf)
                .map_err(|e| Error::Model(format!("{}: {e}", path.display())))?;
            *slot = Some(buf);
        }
        Self::assemble(config, enc, erb_dec, df_dec)
    }

    /// Reads an unpacked model folder with the four files.
    pub fn from_dir(dir: &Path) -> Result<Self> {
        let read = |name: &str| fs::read(dir.join(name)).ok();
        let config = fs::read_to_string(dir.join("config.ini")).ok();
        Self::assemble(
            config,
            read("enc.onnx"),
            read("erb_dec.onnx"),
            read("df_dec.onnx"),
        )
    }

    fn assemble(
        config: Option<String>,
        enc: Option<Vec<u8>>,
        erb_dec: Option<Vec<u8>>,
        df_dec: Option<Vec<u8>>,
    ) -> Result<Self> {
        let missing = |name: &str| Error::Model(format!("the model has no {name}"));
        Ok(ModelFiles {
            config: config.ok_or_else(|| missing("config.ini"))?,
            enc: enc.ok_or_else(|| missing("enc.onnx"))?,
            erb_dec: erb_dec.ok_or_else(|| missing("erb_dec.onnx"))?,
            df_dec: df_dec.ok_or_else(|| missing("df_dec.onnx"))?,
        })
    }
}

/// A streaming mono denoiser at 48 kHz that works in hops of [`Denoiser::hop_size`] samples.
///
/// The model itself is shared (`Sync`) and cheap to open sessions from; each chunk of audio gets
/// a fresh [`DenoiseSession`], so results do not depend on how many threads run.
pub trait Denoiser: Send + Sync {
    /// Name for reports and logs.
    fn name(&self) -> &str;
    /// Samples per call of [`DenoiseSession::process`].
    fn hop_size(&self) -> usize;
    /// Output sample `n + delay()` belongs to input sample `n`. The engine removes it, so the
    /// enhanced file lines up with the original sample for sample.
    fn delay(&self) -> usize;
    /// A fresh state.
    fn session(&self) -> Result<Box<dyn DenoiseSession>>;
}

/// The state of one stream. `input` and `output` are both `hop_size` samples long.
pub trait DenoiseSession: Send {
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<()>;
}

/// DeepFilterNet3 through tract. Loading optimises the three graphs once (about a second).
pub struct DeepFilterNet3 {
    graphs: Df3Graphs,
}

impl DeepFilterNet3 {
    /// `atten_limit_db`: the most the model may attenuate, in dB; 100 or more means no limit
    /// (libDF's default).
    pub fn load(files: &ModelFiles, atten_limit_db: f32) -> Result<Self> {
        if !atten_limit_db.is_finite() || atten_limit_db < 0.0 {
            return Err(Error::Invalid(format!(
                "attenuation limit {atten_limit_db} dB must be 0 or more"
            )));
        }
        let graphs = Df3Graphs::new(files, atten_limit_db)?;
        if graphs.params.sr != 48_000 {
            return Err(Error::Model(format!(
                "the model runs at {} Hz, expected 48000",
                graphs.params.sr
            )));
        }
        Ok(DeepFilterNet3 { graphs })
    }
}

impl Denoiser for DeepFilterNet3 {
    fn name(&self) -> &str {
        DEEPFILTERNET3.title
    }
    fn hop_size(&self) -> usize {
        self.graphs.params.hop_size
    }
    fn delay(&self) -> usize {
        self.graphs.params.delay()
    }
    fn session(&self) -> Result<Box<dyn DenoiseSession>> {
        Ok(Box::new(Df3Run(self.graphs.session()?)))
    }
}

struct Df3Run(Df3Session);

impl DenoiseSession for Df3Run {
    fn process(&mut self, input: &[f32], output: &mut [f32]) -> Result<()> {
        self.0.process(input, output).map(|_lsnr| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_rejects_wrong_bytes() {
        let pin = PinnedFile {
            name: "x",
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            bytes: 3,
        };
        verify_bytes(b"abc", &pin).unwrap();
        assert!(verify_bytes(b"abd", &pin).is_err());
        assert!(verify_bytes(b"abcd", &pin).is_err());
    }

    #[test]
    fn a_broken_archive_is_an_error_not_a_panic() {
        assert!(ModelFiles::from_archive_bytes(b"not a tar.gz").is_err());
        assert!(ModelFiles::from_archive_bytes(&[]).is_err());
    }
}

//! The Enhance model pins: DeepFilterNet3's archive and its members, by name, size and SHA-256
//! (D17.32: SHA-256 locked in the code). Pure data; `nv-enhance` runs the model and re-exports
//! these items, and [`crate::catalog`] puts the archive on the list of models.

/// One file with its pinned SHA-256 (lower-case hex) and size in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinnedFile {
    /// File name (for archive members: the path inside the archive).
    pub name: &'static str,
    /// Pinned SHA-256, lower-case hex.
    pub sha256: &'static str,
    /// Pinned size in bytes.
    pub bytes: u64,
}

/// A model the program knows, with everything the model manager needs (D17.32: SHA-256 locked
/// in the code, downloads only from this list). Nothing here downloads anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelPin {
    /// Stable id, also the folder name under `$XDG_DATA_HOME/norse-voice/models/`.
    pub id: &'static str,
    /// Name for people.
    pub title: &'static str,
    /// The file that is downloaded or imported.
    pub archive: PinnedFile,
    /// The files inside the archive.
    pub members: &'static [PinnedFile],
    /// SPDX licence of the code and the weights.
    pub licence: &'static str,
    /// Where the archive comes from: the official repository, pinned to a commit.
    pub source_url: &'static str,
}

/// DeepFilterNet3 (48 kHz), the official ONNX export from the DeepFilterNet repository
/// (`models/DeepFilterNet3_onnx.tar.gz`, commit 7b14b89 of 6 Nov 2026, which states that the
/// weights are under the same licence as the code). Checked on 13 Dec 2026.
pub const DEEPFILTERNET3: ModelPin = ModelPin {
    id: "deepfilternet3",
    title: "DeepFilterNet3",
    archive: PinnedFile {
        name: "DeepFilterNet3_onnx.tar.gz",
        sha256: "c94d91f70911001c946e0fabb4aa9adc37045f45a03b56008cb0c8244cb63616",
        bytes: 7_983_136,
    },
    members: &[
        PinnedFile {
            name: "tmp/export/enc.onnx",
            sha256: "7c5399d3da8a50ebef1c1a0ae421b33376aa5e45d0e92df16da7e83c9c131916",
            bytes: 1_954_042,
        },
        PinnedFile {
            name: "tmp/export/erb_dec.onnx",
            sha256: "ab669a1d10afe20911728b33053a452071042317a90581092b325da7b2f9d895",
            bytes: 3_292_397,
        },
        PinnedFile {
            name: "tmp/export/df_dec.onnx",
            sha256: "23114ce3b0f6464b763ee62f7bb8aab6b2a129a21eabd5bcfe59413db05f278a",
            bytes: 3_340_803,
        },
        PinnedFile {
            name: "tmp/export/config.ini",
            sha256: "415eb925d44990d938fb739f514aa3662c1ec0ea836cff044fa1291b82cb4290",
            bytes: 2_067,
        },
    ],
    licence: "MIT OR Apache-2.0",
    source_url: "https://github.com/Rikorose/DeepFilterNet/raw/7b14b895fe7fc42cab72b4a4c1e49c982bd6404b/models/DeepFilterNet3_onnx.tar.gz",
};

/// Every Enhance model the program knows.
pub const MODELS: &[ModelPin] = &[DEEPFILTERNET3];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_are_well_formed() {
        for m in MODELS {
            for f in std::iter::once(&m.archive).chain(m.members) {
                assert_eq!(f.sha256.len(), 64, "{}", f.name);
                assert!(
                    f.sha256
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                );
                assert!(f.bytes > 0);
            }
            assert!(
                m.source_url
                    .starts_with("https://github.com/Rikorose/DeepFilterNet/")
            );
            assert!(m.source_url.ends_with(m.archive.name));
        }
    }
}

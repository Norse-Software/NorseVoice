//! The soundboard bus settings that are kept between runs: level, Mute and Duck (decision 8).
//!
//! "Allow the assistant to trigger soundboard clips" is deliberately not here: it always starts
//! off. The file is a small TOML next to the banks folder, written atomically.

use crate::error::{Result, SoundboardError};
use crate::store::write_atomic;
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::Path;

/// File name of the persisted bus settings.
pub const BUS_FILE_NAME: &str = "bus.toml";

/// Bus level in dB, Mute and Duck.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BusSettings {
    /// Bus gain in dB.
    #[serde(default)]
    pub gain_db: f32,
    /// Bus mute.
    #[serde(default)]
    pub mute: bool,
    /// Duck the soundboard under the voice.
    #[serde(default)]
    pub duck: bool,
}

impl BusSettings {
    /// Loads the settings from `path`. A missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).map_err(|e| {
                SoundboardError::io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(SoundboardError::io(e)),
        }
    }

    /// Saves the settings atomically at `path`, creating its folder.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(SoundboardError::io)?;
        }
        let text = toml::to_string(self).map_err(|e| {
            SoundboardError::io(io::Error::new(io::ErrorKind::InvalidData, e.to_string()))
        })?;
        write_atomic(path, text.as_bytes()).map_err(SoundboardError::io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_defaults_when_missing() {
        let dir = std::env::temp_dir().join(format!("nv-bus-{}", std::process::id()));
        let path = dir.join(BUS_FILE_NAME);
        assert_eq!(BusSettings::load(&path).unwrap(), BusSettings::default());
        let s = BusSettings {
            gain_db: -4.5,
            mute: true,
            duck: true,
        };
        s.save(&path).unwrap();
        assert_eq!(BusSettings::load(&path).unwrap(), s);
        fs::write(&path, "gain_db = \"loud\"").unwrap();
        assert!(BusSettings::load(&path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

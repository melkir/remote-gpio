//! Keep the legacy HomeKit-keyed estimates and a separate crash marker.
//! A marker survives until the corresponding position is safely on disk.
use anyhow::{Context, Result};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::blinds::Position;
use crate::config;
use crate::model::{Blind, Percent};

pub struct Positions {
    estimates: PathBuf,
    marker: PathBuf,
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes).context("invalid JSON state")?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Positions {
    pub fn new(estimates: PathBuf) -> Self {
        Self { marker: estimates.with_file_name("motion.json"), estimates }
    }

    pub fn load(&self) -> ([Position; 4], [bool; 4]) {
        let mut uncertain = read::<[bool; 4]>(&self.marker)
            .unwrap_or_else(|e| {
                tracing::warn!(path = %self.marker.display(), "cannot load motion markers: {e:#}");
                Some([true; 4])
            })
            .unwrap_or_default();
        let saved = read::<BTreeMap<String, serde_json::Value>>(&self.estimates).unwrap_or_else(|e| {
            tracing::warn!(path = %self.estimates.display(), "cannot load positions: {e:#}");
            uncertain = [true; 4];
            None
        });
        let positions = Blind::EVERY.map(|b| {
            let key = (b.number() + 1).to_string();
            let value = saved
                .as_ref()
                .and_then(|map| map.get(&key))
                .and_then(|v| serde_json::from_value::<Percent>(v.clone()).ok());
            if saved.is_some() && value.is_none() {
                uncertain[b.index()] = true;
                tracing::warn!(channel = %b.channel(), "missing or invalid saved position");
            }
            if uncertain[b.index()] {
                tracing::warn!(channel = %b.channel(), "position uncertain; fully open or close to recalibrate");
            }
            Position::at(value.unwrap_or(Percent::OPEN))
        });
        (positions, uncertain)
    }

    pub fn mark(&self, pending: [bool; 4]) -> Result<()> {
        config::write_atomic(&self.marker, &serde_json::to_vec(&pending)?, 0o600)
    }

    pub fn save(&self, blinds: [Position; 4]) -> Result<()> {
        let saved: BTreeMap<String, u8> =
            Blind::EVERY.iter().map(|b| ((b.number() + 1).to_string(), blinds[b.index()].current.get())).collect();
        config::write_atomic(&self.estimates, &serde_json::to_vec_pretty(&saved)?, 0o600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_state_is_normal_but_broken_state_is_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let files = Positions::new(dir.path().join("positions.json"));
        assert_eq!(files.load().1, [false; 4]);
        std::fs::write(&files.estimates, "{").unwrap();
        assert_eq!(files.load().1, [true; 4]);
        files.save([Position::at(Percent::CLOSED); 4]).unwrap();
        std::fs::write(&files.marker, "[true]").unwrap();
        let (estimates, uncertain) = files.load();
        assert_eq!(uncertain, [true; 4]);
        assert_eq!(estimates, [Position::at(Percent::CLOSED); 4]);
    }
}

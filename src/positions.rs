//! Atomic position estimates and recovery flags keyed by HomeKit accessory ID.
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

use crate::blinds::Position;
use crate::config;
use crate::model::{Blind, Percent};

#[derive(Serialize, Deserialize)]
struct Saved {
    position: Percent,
    // True during travel and until an interrupted move has been recalibrated.
    uncertain: bool,
}

fn key(blind: Blind) -> String {
    (blind.number() + 1).to_string()
}

pub fn load(path: &Path) -> ([Position; 4], [bool; 4]) {
    let open = [Position::at(Percent::OPEN); 4];
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (open, [false; 4]),
        Err(e) => {
            tracing::warn!(path = %path.display(), "cannot read positions: {e}");
            return (open, [true; 4]);
        }
    };
    // Decode entries separately so one bad channel does not discard the others.
    let mut values = match serde_json::from_slice::<BTreeMap<String, serde_json::Value>>(&bytes) {
        Ok(values) => values,
        Err(e) => {
            tracing::warn!(path = %path.display(), "cannot parse positions: {e}");
            return (open, [true; 4]);
        }
    };
    let mut uncertain = [true; 4];
    let positions = Blind::EVERY.map(|blind| {
        let Some(saved) = values.remove(&key(blind)).and_then(|v| serde_json::from_value::<Saved>(v).ok()) else {
            tracing::warn!(channel = %blind.channel(), "missing or invalid saved position");
            return Position::at(Percent::OPEN);
        };
        uncertain[blind.index()] = saved.uncertain;
        if saved.uncertain {
            tracing::warn!(channel = %blind.channel(), "position uncertain; fully open or close to recalibrate");
        }
        Position::at(saved.position)
    });
    (positions, uncertain)
}

pub fn save(path: &Path, blinds: [Position; 4], uncertain: [bool; 4]) -> Result<()> {
    let entries: BTreeMap<_, _> = Blind::EVERY
        .into_iter()
        .map(|b| {
            let i = b.index();
            (key(b), Saved { position: blinds[i].current, uncertain: uncertain[i] })
        })
        .collect();
    config::write_atomic(path, &serde_json::to_vec_pretty(&entries)?, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_state_is_normal_but_broken_or_legacy_state_is_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("positions.json");
        assert_eq!(load(&path).1, [false; 4]);
        for invalid in ["{", r#"{"2":10,"3":20,"4":30,"5":40}"#] {
            std::fs::write(&path, invalid).unwrap();
            assert_eq!(load(&path), ([Position::at(Percent::OPEN); 4], [true; 4]));
        }
    }

    #[test]
    fn one_file_round_trips_estimates_and_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("positions.json");
        let estimates = [Position::at(Percent::CLOSED); 4];
        let uncertain = [true, false, false, true];
        save(&path, estimates, uncertain).unwrap();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(load(&path), (estimates, uncertain));
    }
}

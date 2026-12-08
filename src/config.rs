//! `/etc/somfy/config.toml`, plus the state directory and atomic file writes.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_PATH: &str = "/etc/somfy/config.toml";
pub const SYSTEM_STATE_DIR: &str = "/var/lib/somfy";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Driver {
    /// Log frames instead of transmitting them.
    Fake,
    /// CC1101 radio clocked by pigpiod.
    Rts,
}

/// Unknown top-level keys are ignored so configs written by older releases
/// (with `[gpio]` / `[telis]` tables) keep loading.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub driver: Driver,
    pub homekit: bool,
    pub rts: Rts,
    pub positioning: Positioning,
}

impl Default for Config {
    fn default() -> Self {
        let on_pi = cfg!(all(target_os = "linux", any(target_arch = "arm", target_arch = "aarch64")));
        Self {
            driver: if on_pi { Driver::Rts } else { Driver::Fake },
            homekit: false,
            rts: Rts::default(),
            positioning: Positioning::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rts {
    pub spi_device: String,
    pub gpio: RtsGpio,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RtsGpio {
    /// BCM pin wired to the CC1101's GDO0 (async TX data in).
    pub gdo0: u8,
}

impl Default for Rts {
    fn default() -> Self {
        Self { spi_device: "/dev/spidev0.0".into(), gpio: RtsGpio::default() }
    }
}

impl Default for RtsGpio {
    fn default() -> Self {
        Self { gdo0: 18 }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Positioning {
    pub l1: Timing,
    pub l2: Timing,
    pub l3: Timing,
    pub l4: Timing,
}

impl Positioning {
    pub fn blinds(&self) -> [Timing; 4] {
        [self.l1, self.l2, self.l3, self.l4]
    }
}

/// Measured full-travel times of one blind. `slack_ms` is the part of a full
/// open that happens before the blind visibly moves off its closed stop.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Timing {
    pub open_ms: u64,
    pub close_ms: u64,
    pub slack_ms: u64,
}

impl Default for Timing {
    fn default() -> Self {
        Self { open_ms: 10_000, close_ms: 10_000, slack_ms: 0 }
    }
}

impl Timing {
    /// How long to drive from `from` to `to` (both 0–100).
    pub fn travel(self, from: u8, to: u8) -> Duration {
        let opening = to > from;
        let full = if opening { self.open_ms } else { self.close_ms };
        let visible = full.saturating_sub(self.slack_ms);
        let mut ms = (visible * u64::from(from.abs_diff(to))).div_ceil(100);
        if opening && from == 0 {
            ms += self.slack_ms;
        }
        Duration::from_millis(ms.max(1))
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        if config.rts.gpio.gdo0 > 53 {
            bail!("rts.gpio.gdo0 must be a BCM GPIO in 0..=53");
        }
        for (i, t) in config.positioning.blinds().iter().enumerate() {
            let key = format!("positioning.l{}", i + 1);
            if t.open_ms == 0 || t.close_ms == 0 {
                bail!("{key}: open_ms and close_ms must be greater than 0");
            }
            if t.slack_ms > t.open_ms.min(t.close_ms) {
                bail!("{key}: slack_ms must not exceed open_ms or close_ms");
            }
        }
        Ok(config)
    }
}

/// Where `rts.json`, `hap.json` and `positions.json` live.
pub fn state_dir() -> PathBuf {
    std::env::var_os("STATE_DIRECTORY").or_else(|| std::env::var_os("SOMFY_STATE_DIR")).map_or_else(
        || PathBuf::from(if cfg!(debug_assertions) { "./hap-state" } else { SYSTEM_STATE_DIR }),
        PathBuf::from,
    )
}

/// Replace `path` with `bytes` via fsynced temp file + rename, so a crash
/// leaves either the old or the new contents.
pub fn write_atomic(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let dir = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension("tmp");
    let mut file = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    // Persist the rename itself; some filesystems refuse to fsync a directory.
    let _ = fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn travel_time_is_proportional_with_slack_from_closed() {
        let t = Timing { open_ms: 12_000, close_ms: 10_000, slack_ms: 2_000 };
        assert_eq!(t.travel(100, 50), Duration::from_secs(4));
        assert_eq!(t.travel(50, 100), Duration::from_secs(5));
        assert_eq!(t.travel(0, 50), Duration::from_secs(7));
        assert_eq!(t.travel(0, 100), Duration::from_secs(12));
    }

    #[test]
    fn legacy_tables_are_ignored_and_bad_timings_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "driver = \"rts\"\n[telis.gpio]\nup = 26\n[gpio]\nchip = \"x\"\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().driver, Driver::Rts);
        fs::write(&path, "[positioning.l2]\nopen_ms = 1000\nslack_ms = 2000\n").unwrap();
        assert!(Config::load(&path).is_err());
        assert_eq!(Config::load(&dir.path().join("missing")).unwrap(), Config::default());
    }
}

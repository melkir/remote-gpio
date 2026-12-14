//! `/etc/somfy/config.toml`, plus the state directory and atomic file writes.

use anyhow::{bail, Context, Error, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::model::Percent;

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
    pub gdo0: Bcm,
}

/// A Broadcom GPIO number (0–53), as pigpiod addresses pins.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u8", into = "u8")]
pub struct Bcm(u8);

impl Bcm {
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Bcm {
    type Error = Error;
    fn try_from(pin: u8) -> Result<Self> {
        if pin > 53 {
            bail!("GPIO {pin} is not a BCM pin in 0..=53");
        }
        Ok(Self(pin))
    }
}

impl From<Bcm> for u8 {
    fn from(pin: Bcm) -> Self {
        pin.0
    }
}

impl Default for Rts {
    fn default() -> Self {
        Self { spi_device: "/dev/spidev0.0".into(), gpio: RtsGpio::default() }
    }
}

impl Default for RtsGpio {
    fn default() -> Self {
        Self { gdo0: Bcm(18) }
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
/// Only [`Timing::new`] builds one, so travel times are always positive and
/// the slack fits inside them.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "TimingFile")]
pub struct Timing {
    open_ms: u64,
    close_ms: u64,
    slack_ms: u64,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TimingFile {
    open_ms: u64,
    close_ms: u64,
    slack_ms: u64,
}

impl Default for TimingFile {
    fn default() -> Self {
        let Timing { open_ms, close_ms, slack_ms } = Timing::default();
        Self { open_ms, close_ms, slack_ms }
    }
}

impl TryFrom<TimingFile> for Timing {
    type Error = Error;
    fn try_from(t: TimingFile) -> Result<Self> {
        Self::new(t.open_ms, t.close_ms, t.slack_ms)
    }
}

impl Default for Timing {
    fn default() -> Self {
        Self { open_ms: 10_000, close_ms: 10_000, slack_ms: 0 }
    }
}

impl Timing {
    pub fn new(open_ms: u64, close_ms: u64, slack_ms: u64) -> Result<Self> {
        if open_ms == 0 || close_ms == 0 {
            bail!("open_ms and close_ms must be greater than 0");
        }
        if slack_ms > open_ms.min(close_ms) {
            bail!("slack_ms must not exceed open_ms or close_ms");
        }
        Ok(Self { open_ms, close_ms, slack_ms })
    }

    /// (full travel, visible travel) in the direction of `from` -> `to`.
    fn spans(self, from: Percent, to: Percent) -> (u64, u64) {
        let full = if to > from { self.open_ms } else { self.close_ms };
        (full, full.saturating_sub(self.slack_ms).max(1))
    }

    /// Slack applies when opening off the closed stop.
    fn slack(self, from: Percent, to: Percent) -> u64 {
        if from == Percent::CLOSED && to > from {
            self.slack_ms
        } else {
            0
        }
    }

    /// Allow the entire stroke, including slack, when the starting point is unknown.
    pub fn full_travel(self, opening: bool) -> Duration {
        Duration::from_millis(if opening { self.open_ms } else { self.close_ms })
    }

    /// How long to drive from `from` to `to`.
    pub fn travel(self, from: Percent, to: Percent) -> Duration {
        let (_, visible) = self.spans(from, to);
        let ms = (visible * u64::from(from.get().abs_diff(to.get()))).div_ceil(100) + self.slack(from, to);
        Duration::from_millis(ms.max(1))
    }

    /// Where a blind driven from `from` toward `to` is after `elapsed`: the
    /// inverse of [`Timing::travel`], stopping at `to`.
    pub fn reached(self, from: Percent, to: Percent, elapsed: Duration) -> Percent {
        let (_, visible) = self.spans(from, to);
        let ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX).saturating_sub(self.slack(from, to));
        let distance = from.get().abs_diff(to.get());
        let moved = u8::try_from(ms.saturating_mul(100) / visible).map_or(distance, |m| m.min(distance));
        Percent::saturating(if to > from { from.get() + moved } else { from.get() - moved })
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let config: Self = match fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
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
    // `O_NOFOLLOW`: root writes into directories the service user owns, so a
    // planted `*.tmp` symlink must not redirect the write.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(&tmp)
        .with_context(|| format!("creating {}", tmp.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))?;
    // Persist the rename itself. Only "this filesystem can't fsync a
    // directory" is tolerated: rolling codes rely on the rename surviving.
    match fs::File::open(dir).and_then(|d| d.sync_all()) {
        Err(e) if e.kind() != std::io::ErrorKind::Unsupported && e.raw_os_error() != Some(nix::libc::EINVAL) => {
            Err(e).with_context(|| format!("syncing {}", dir.display()))
        }
        Ok(()) | Err(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn travel_time_is_proportional_with_slack_from_closed() {
        let t = Timing::new(12_000, 10_000, 2_000).unwrap();
        let p = |v: u8| Percent::try_from(v).unwrap();
        assert_eq!(t.travel(p(100), p(50)), Duration::from_secs(4));
        assert_eq!(t.travel(p(50), p(100)), Duration::from_secs(5));
        assert_eq!(t.travel(p(0), p(50)), Duration::from_secs(7));
        assert_eq!(t.travel(p(0), p(100)), Duration::from_secs(12));
    }

    #[test]
    fn reached_inverts_travel_and_stops_at_the_target() {
        let t = Timing::new(12_000, 10_000, 2_000).unwrap();
        let p = |v: u8| Percent::try_from(v).unwrap();
        assert_eq!(t.reached(p(100), p(0), Duration::from_secs(4)), p(50));
        assert_eq!(t.reached(p(0), p(100), Duration::from_secs(1)), p(0)); // still in slack
        assert_eq!(t.reached(p(0), p(100), Duration::from_secs(7)), p(50));
        assert_eq!(t.reached(p(20), p(30), Duration::from_secs(60)), p(30));
        for (from, to) in [(100, 37), (0, 81), (42, 43)] {
            assert_eq!(t.reached(p(from), p(to), t.travel(p(from), p(to))), p(to));
        }
    }

    #[test]
    fn legacy_tables_are_ignored_and_bad_timings_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "driver = \"rts\"\n[telis.gpio]\nup = 26\n[gpio]\nchip = \"x\"\n").unwrap();
        assert_eq!(Config::load(&path).unwrap().driver, Driver::Rts);
        fs::write(&path, "[positioning.l2]\nopen_ms = 1000\nslack_ms = 2000\n").unwrap();
        assert!(Config::load(&path).is_err());
        fs::write(&path, "[rts.gpio]\ngdo0 = 54\n").unwrap();
        assert!(Config::load(&path).is_err());
        assert_eq!(Config::load(&dir.path().join("missing")).unwrap(), Config::default());
    }

    #[test]
    fn write_atomic_refuses_a_planted_temp_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(&victim, dir.path().join("state.tmp")).unwrap();
        assert!(write_atomic(&dir.path().join("state.json"), b"evil", 0o600).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }
}

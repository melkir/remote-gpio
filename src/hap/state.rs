//! Persistent HomeKit identity (`hap.json`), setup code/URI, QR, and mDNS.

use anyhow::{Context, Result};
use base64::Engine;
use ed25519_dalek::SigningKey;
use rand::{rand_core::UnwrapErr, rngs::SysRng, Rng, RngExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use crate::config;

pub const PORT: u16 = 5010;
/// HAP accessory category 2: bridge.
const CATEGORY: u64 = 2;
/// pair-setup is refused after this many wrong setup codes (until reset).
pub const MAX_SETUP_FAILURES: u32 = 100;

pub fn path() -> PathBuf {
    config::state_dir().join("hap.json")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HapState {
    pub device_id: String,
    /// `XXX-XX-XXX`, the SRP password.
    pub setup_code: String,
    pub setup_id: String,
    pub config_number: u32,
    pub state_number: u32,
    #[serde(with = "hex::serde")]
    pub ltsk: [u8; 32],
    pub paired_controllers: Vec<Pairing>,
    #[serde(default)]
    pub setup_failed_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pairing {
    pub identifier: String,
    #[serde(with = "hex::serde")]
    pub public_key: [u8; 32],
    pub admin: bool,
}

impl HapState {
    pub fn load_or_init(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let state = Self::generate();
                state.save(path)?;
                Ok(state)
            }
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn generate() -> Self {
        let mut rng = UnwrapErr(SysRng);
        let mut ltsk = [0u8; 32];
        rng.fill_bytes(&mut ltsk);
        let id: [u8; 6] = rng.random();
        let code = rng.random_range(0..100_000_000u32);
        let alphabet = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        Self {
            device_id: id.map(|b| format!("{b:02X}")).join(":"),
            setup_code: format!("{:03}-{:02}-{:03}", code / 100_000, code / 1_000 % 100, code % 1_000),
            setup_id: (0..4)
                .filter_map(|_| alphabet.get(rng.random_range(0..alphabet.len())).copied().map(char::from))
                .collect(),
            config_number: 1,
            state_number: 1,
            ltsk,
            paired_controllers: Vec::new(),
            setup_failed_attempts: 0,
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        config::write_atomic(path, &serde_json::to_vec_pretty(self)?, 0o600)
    }

    pub fn paired(&self) -> bool {
        !self.paired_controllers.is_empty()
    }

    pub fn signing_key(&self) -> SigningKey {
        SigningKey::from_bytes(&self.ltsk)
    }

    fn code_digits(&self) -> String {
        self.setup_code.chars().filter(char::is_ascii_digit).collect()
    }

    /// The code as Apple prints it: `1234-5678`.
    pub fn display_code(&self) -> String {
        let digits = self.code_digits();
        let (a, b) = digits.split_at(digits.len().min(4));
        format!("{a}-{b}")
    }

    /// `X-HM://` URI encoded in the pairing QR code.
    pub fn setup_uri(&self) -> String {
        const IP_TRANSPORT: u64 = 2;
        let code: u64 = self.code_digits().parse().unwrap_or(0);
        let mut payload = (CATEGORY << 31) | (IP_TRANSPORT << 27) | code;
        let mut base36 = [b'0'; 9];
        for slot in base36.iter_mut().rev() {
            *slot = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ".get((payload % 36) as usize).copied().unwrap_or(b'0');
            payload /= 36;
        }
        format!("X-HM://{}{}", String::from_utf8_lossy(&base36), self.setup_id)
    }
}

pub fn qr(text: &str) -> Result<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::with_error_correction_level(text, qrcode::EcLevel::Q)?;
    Ok(code.render::<Dense1x2>().dark_color(Dense1x2::Light).light_color(Dense1x2::Dark).build())
}

/// Advertise `_hap._tcp`. Keep the daemon alive for as long as HomeKit runs.
pub fn advertise(state: &HapState) -> Result<mdns_sd::ServiceDaemon> {
    let daemon = mdns_sd::ServiceDaemon::new().context("creating mDNS daemon")?;
    let short: String = state.device_id.chars().filter(|c| *c != ':').take(6).collect();
    let instance = format!("Somfy {short}");
    let host = format!("somfy-{}.local.", short.to_lowercase());
    let digest = Sha512::digest(format!("{}{}", state.setup_id, state.device_id));
    let props: HashMap<String, String> = HashMap::from([
        ("c#", state.config_number.to_string()),
        ("ff", "0".into()),
        ("id", state.device_id.clone()),
        ("md", "Somfy Telis 4".into()),
        ("pv", "1.1".into()),
        ("s#", state.state_number.to_string()),
        ("sf", if state.paired() { "0" } else { "1" }.into()),
        ("ci", CATEGORY.to_string()),
        ("sh", base64::engine::general_purpose::STANDARD.encode(digest.first_chunk::<4>().unwrap_or(&[0; 4]))),
    ])
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    let addr = [IpAddr::V4(Ipv4Addr::UNSPECIFIED)];
    let info =
        mdns_sd::ServiceInfo::new("_hap._tcp.local.", &instance, &host, &addr[..], PORT, props)?.enable_addr_auto();
    daemon.register(info).context("registering mDNS service")?;
    tracing::info!(instance, paired = state.paired(), "HomeKit advertised on port {PORT}");
    Ok(daemon)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_uri_encodes_category_flags_and_code() {
        let mut state = HapState::generate();
        state.setup_code = "518-08-582".into();
        state.setup_id = "1QJ8".into();
        // payload = category 2 << 31 | IP flag 2 << 27 | 51808582, base36.
        assert_eq!(state.setup_uri(), "X-HM://0024BRZUU1QJ8");
        assert_eq!(state.display_code(), "5180-8582");
    }

    #[test]
    fn state_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hap.json");
        let created = HapState::load_or_init(&path).unwrap();
        let loaded = HapState::load_or_init(&path).unwrap();
        assert_eq!(created.ltsk, loaded.ltsk);
        assert_eq!(created.setup_code.len(), 10);
        assert_eq!(created.device_id.len(), 17);
    }
}

//! Somfy RTS: frame encoding, the pulse train, persisted rolling codes, and the
//! CC1101 + pigpiod radio that puts it on the air. See docs/RTS_DRIVER.md.

use anyhow::{bail, Context, Result};
use rand::{rand_core::UnwrapErr, rngs::SysRng, RngExt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::{self, Config, Driver};
use crate::model::{Button, Channel};

// --- Frame -------------------------------------------------------------------

/// 7-byte frame: key, command|checksum, rolling code (BE), remote id (BE),
/// then each byte XORed with the previous obfuscated one.
pub fn frame(button: Button, code: u16, remote: u32) -> [u8; 7] {
    let [_, r2, r1, r0] = remote.to_be_bytes();
    let [c1, c0] = code.to_be_bytes();
    let mut bytes = [0xA7, button.code() << 4, c1, c0, r2, r1, r0];
    bytes[1] |= bytes.iter().fold(0, |acc, b| acc ^ b ^ (b >> 4)) & 0x0F;
    for i in 1..bytes.len() {
        bytes[i] ^= bytes[i - 1];
    }
    bytes
}

// --- Waveform ----------------------------------------------------------------

/// A pulse train already serialized for pigpiod's `WVAG`: per pulse, the
/// on-mask, off-mask and delay in µs, each a little-endian u32.
pub struct Wave {
    pub bytes: Vec<u8>,
    pub pulses: u32,
    pub duration: Duration,
}

/// Timings from the Somfy patent (US7860481 B2, 1280 µs bit period),
/// cross-checked against Pi-Somfy. Do not tune.
pub fn wave(frame: [u8; 7], gpio: u8, frames: usize) -> Wave {
    let mask = 1u32 << gpio;
    let mut w = Wave { bytes: Vec::new(), pulses: 0, duration: Duration::ZERO };
    let mut pulse = |high: bool, us: u32| {
        let (on, off) = if high { (mask, 0) } else { (0, mask) };
        for word in [on, off, us] {
            w.bytes.extend_from_slice(&word.to_le_bytes());
        }
        w.pulses += 1;
        w.duration += Duration::from_micros(u64::from(us));
    };
    for repeat in 0..frames {
        if repeat == 0 {
            pulse(true, 9_415); // wake-up
            pulse(false, 89_565);
        }
        for _ in 0..if repeat == 0 { 2 } else { 7 } {
            pulse(true, 2_560); // hardware sync
            pulse(false, 2_560);
        }
        pulse(true, 4_550); // software sync
        pulse(false, 640);
        for byte in frame {
            for bit in (0..8).rev() {
                let one = (byte >> bit) & 1 == 1; // Manchester: 1 = rising edge
                pulse(!one, 640);
                pulse(one, 640);
            }
        }
        pulse(false, 30_415); // inter-frame gap
    }
    w
}

// --- Rolling codes -----------------------------------------------------------

/// Codes reserved on disk ahead of use. A crash may skip up to this many codes
/// per channel, which receivers absorb; it can never replay one.
const RESERVE: u16 = 16;
const STATE_FILE: &str = "rts.json";

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Remote {
    remote_id: u32,
    reserved_until: u16,
}

#[derive(Debug, Serialize, Deserialize)]
struct CodeFile {
    schema_version: u32,
    channels: BTreeMap<Channel, Remote>,
}

/// One virtual remote per channel, indexed by `Channel as usize`.
#[derive(Debug)]
struct Codes {
    path: PathBuf,
    remotes: [Remote; 5],
    next: [u16; 5],
}

impl Codes {
    fn load(path: PathBuf) -> Result<Self> {
        let remotes = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let file: CodeFile =
                    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
                if file.schema_version != 1 {
                    bail!("unsupported {} schema_version {}", path.display(), file.schema_version);
                }
                let remotes = Channel::EVERY.map(|c| file.channels.get(&c).copied());
                let remotes = remotes.map(|r| r.filter(|r| (1..=0xFF_FFFF).contains(&r.remote_id)));
                let [Some(l1), Some(l2), Some(l3), Some(l4), Some(all)] = remotes else {
                    bail!("{} must hold a valid remote for each of L1-L4 and ALL", path.display());
                };
                [l1, l2, l3, l4, all]
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let mut rng = UnwrapErr(SysRng);
                let mut remotes = [Remote { remote_id: 0, reserved_until: 1 }; 5];
                for i in 0..remotes.len() {
                    while remotes[i].remote_id == 0 || remotes[..i].iter().any(|r| r.remote_id == remotes[i].remote_id)
                    {
                        remotes[i].remote_id = rng.random_range(1..=0xFF_FFFF);
                    }
                }
                save(&path, &remotes)?;
                remotes
            }
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let next = remotes.map(|r| r.reserved_until);
        Ok(Self { path, remotes, next })
    }

    /// Hand out the next code (and the remote id), persisting a fresh reserve
    /// first when needed. A handed-out code is spent even if transmission then
    /// fails: the motor may have heard part of it, so it must never carry a
    /// different command.
    fn take(&mut self, channel: Channel) -> Result<(u16, u32)> {
        let i = channel as usize;
        if self.next[i] == self.remotes[i].reserved_until {
            let mut remotes = self.remotes;
            remotes[i].reserved_until = self.next[i].wrapping_add(RESERVE);
            save(&self.path, &remotes)?;
            self.remotes = remotes;
        }
        let code = self.next[i];
        self.next[i] = code.wrapping_add(1);
        Ok((code, self.remotes[i].remote_id))
    }
}

fn save(path: &Path, remotes: &[Remote; 5]) -> Result<()> {
    let channels = Channel::EVERY.into_iter().zip(remotes.iter().copied()).collect();
    let bytes = serde_json::to_vec_pretty(&CodeFile { schema_version: 1, channels })?;
    config::write_atomic(path, &bytes, 0o600)
}

// --- Radio -------------------------------------------------------------------

/// pigpiod is unauthenticated, so it is only ever reached over loopback
/// (installed with `pigpiod -l`). Never make this configurable.
const PIGPIOD: [SocketAddr; 2] = [
    SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::LOCALHOST), 8888),
    SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 8888),
];

/// CC1101 init: async serial OOK at 433.42 MHz (26 MHz crystal); the Pi
/// generates the Manchester stream itself, so packet handling stays off.
const CC1101_INIT: &[&[u8]] = &[
    &[0x02, 0x0D],             // IOCFG0: GDO0 is the async TX data input
    &[0x08, 0x30],             // PKTCTRL0: async serial mode
    &[0x4D, 0x10, 0xAB, 0x85], // FREQ2..0 (burst)
    &[0x10, 0xF5],             // MDMCFG4..2: ~2.4 kBaud, OOK, no sync word
    &[0x11, 0x83],
    &[0x12, 0x30],
    &[0x18, 0x18], // MCSM0: calibrate on IDLE -> TX
    &[0x22, 0x11], // FREND0: PATABLE[1] for OOK "on"
    &[0x23, 0xE9], // FSCAL3..0
    &[0x24, 0x2A],
    &[0x25, 0x00],
    &[0x26, 0x1F],
    &[0x2C, 0x81], // TEST2..0
    &[0x2D, 0x35],
    &[0x2E, 0x09],
    &[0x7E, 0x00, 0xC6], // PATABLE (burst): off, ~10 dBm
    &[0x36],             // SIDLE
];
const CC1101_STX: u8 = 0x35;
const CC1101_SIDLE: u8 = 0x36;

// pigpiod socket commands.
const MODES: u32 = 0;
const WRITE: u32 = 4;
const WVCLR: u32 = 27;
const WVAG: u32 = 28;
const WVBSY: u32 = 32;
const WVHLT: u32 = 33;
const WVCRE: u32 = 49;
const WVDEL: u32 = 50;
const WVTX: u32 = 51;
const WVNEW: u32 = 53;

enum Radio {
    /// `driver = "fake"`: frames are logged, nothing is transmitted.
    Fake,
    Hardware {
        spi: Box<dyn Write + Send>,
        pi: TcpStream,
    },
}

/// A direction or Stop may have reached the motor even though the call failed.
#[derive(Debug)]
pub struct DeliveryUnknown;

impl std::fmt::Display for DeliveryUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("radio delivery uncertain")
    }
}

/// Owns the rolling codes and the radio. Blocking: call from `spawn_blocking`.
pub struct Transmitter {
    codes: Codes,
    radio: Radio,
    gdo0: u8,
}

impl Transmitter {
    pub fn open(config: &Config) -> Result<Self> {
        let codes = Codes::load(config::state_dir().join(STATE_FILE))?;
        let gdo0 = config.rts.gpio.gdo0.get();
        let radio = match config.driver {
            Driver::Fake => Radio::Fake,
            Driver::Rts => {
                let mut spi = open_spi(&config.rts.spi_device)?;
                spi.write_all(&[0x30]).context("resetting CC1101")?; // SRES
                std::thread::sleep(Duration::from_millis(1));
                for command in CC1101_INIT {
                    spi.write_all(command).context("configuring CC1101")?;
                }
                tracing::info!(spi = config.rts.spi_device, "CC1101 configured for 433.42 MHz OOK");
                Radio::Hardware { spi, pi: wait_for_pigpiod(gdo0)? }
            }
        };
        Ok(Self { codes, radio, gdo0 })
    }

    /// Press `button` on `channel`'s virtual remote. A failed transmission is
    /// retried once with the same frame, which receivers treat as a repeat.
    pub fn send(&mut self, channel: Channel, button: Button) -> Result<()> {
        let (code, remote) = self.codes.take(channel)?;
        let bytes = frame(button, code, remote);
        tracing::info!(%channel, ?button, code, remote, frame = hex::encode(bytes), "rts transmit");
        let wave = wave(bytes, self.gdo0, button.frames());
        if let Radio::Hardware { spi, pi } = &mut self.radio {
            if let Err(e) = transmit(spi, pi, &wave) {
                tracing::warn!("rts transmit failed ({e:#}); reconnecting to pigpiod and retrying");
                let retry = connect_pigpio(self.gdo0).and_then(|connection| {
                    *pi = connection;
                    transmit(spi, pi, &wave)
                });
                // A failed reconnect cannot rule out delivery on the first attempt.
                if e.is::<DeliveryUnknown>() && retry.as_ref().is_err_and(|err| !err.is::<DeliveryUnknown>()) {
                    return retry.context(DeliveryUnknown);
                }
                return retry;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn open_fake(path: PathBuf) -> Result<Self> {
        Ok(Self { codes: Codes::load(path)?, radio: Radio::Fake, gdo0: 18 })
    }

    /// The rolling code `channel` will use next (1 + frames sent, on fresh state).
    #[cfg(test)]
    pub fn next_code(&self, channel: Channel) -> u16 {
        self.codes.next[channel as usize]
    }
}

fn transmit(spi: &mut Box<dyn Write + Send>, pi: &mut TcpStream, wave: &Wave) -> Result<()> {
    pigpio(pi, WVNEW, 0, 0, &[])?;
    pigpio(pi, WVAG, wave.pulses, 0, &wave.bytes)?;
    let id = pigpio(pi, WVCRE, 0, 0, &[])?;
    spi.write_all(&[CC1101_STX])?;
    let mut sent = || -> Result<()> {
        pigpio(pi, WVTX, id, 0, &[])?;
        wait_for_wave(wave.duration, || Ok(pigpio(pi, WVBSY, 0, 0, &[])? != 0))
    };
    let sent = sent();
    if sent.is_err() {
        let _ = pigpio(pi, WVHLT, 0, 0, &[]);
    }
    let deleted = pigpio(pi, WVDEL, id, 0, &[]);
    let idled = spi.write_all(&[CC1101_SIDLE]);
    sent.and(deleted).and(idled.map_err(Into::into)).context(DeliveryUnknown)
}

// Socket timeouts cannot catch a daemon that keeps replying "busy".
fn wait_for_wave(duration: Duration, mut busy: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + duration + Duration::from_secs(1);
    std::thread::sleep(duration.saturating_sub(Duration::from_millis(20)));
    while busy()? {
        if Instant::now() >= deadline {
            bail!("pigpiod still busy one second after expected wave completion");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// At boot pigpiod may still be starting. Waiting this long before giving up
/// also keeps systemd's restarts below the unit's start limit (5 in 300 s).
const PIGPIOD_STARTUP: Duration = Duration::from_secs(60);

fn wait_for_pigpiod(gdo0: u8) -> Result<TcpStream> {
    let deadline = Instant::now() + PIGPIOD_STARTUP;
    let mut warned = false;
    loop {
        match connect_pigpio(gdo0) {
            Err(e) if Instant::now() < deadline => {
                if !std::mem::replace(&mut warned, true) {
                    tracing::warn!("waiting for pigpiod: {e:#}");
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            result => return result,
        }
    }
}

fn connect_pigpio(gdo0: u8) -> Result<TcpStream> {
    let mut s = TcpStream::connect(&PIGPIOD[..]).context("connecting to pigpiod on loopback :8888")?;
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    pigpio(&mut s, MODES, u32::from(gdo0), 1, &[])?; // output
    pigpio(&mut s, WRITE, u32::from(gdo0), 0, &[])?; // low
    pigpio(&mut s, WVCLR, 0, 0, &[])?;
    Ok(s)
}

/// One pigpiod socket command. The reply echoes the command and ends with a
/// status (negative = pigpio error); none of the commands used here return
/// extension bytes.
fn pigpio(s: &mut TcpStream, cmd: u32, p1: u32, p2: u32, ext: &[u8]) -> Result<u32> {
    let ext_len = u32::try_from(ext.len())?;
    let mut request: Vec<u8> = [cmd, p1, p2, ext_len].iter().flat_map(|w| w.to_le_bytes()).collect();
    request.extend_from_slice(ext);
    s.write_all(&request)?;
    let mut reply = [0u8; 16];
    s.read_exact(&mut reply)?;
    let word = |i: usize| [reply[i], reply[i + 1], reply[i + 2], reply[i + 3]];
    let echoed = u32::from_le_bytes(word(0));
    let status = i32::from_le_bytes(word(12));
    if echoed != cmd {
        bail!("pigpiod answered command {echoed} to command {cmd}");
    }
    u32::try_from(status).map_err(|_| anyhow::anyhow!("pigpiod command {cmd} failed with error {status}"))
}

#[cfg(target_os = "linux")]
fn open_spi(path: &str) -> Result<Box<dyn Write + Send>> {
    use spidev::{SpiModeFlags, Spidev, SpidevOptions};
    let mut spi = Spidev::open(path).with_context(|| format!("opening {path}"))?;
    let options = SpidevOptions::new().bits_per_word(8).max_speed_hz(4_000_000).mode(SpiModeFlags::SPI_MODE_0).build();
    spi.configure(&options).with_context(|| format!("configuring {path}"))?;
    Ok(Box::new(spi))
}

#[cfg(not(target_os = "linux"))]
/// Off Linux there is no spidev: write the SPI bytes to a plain file, so the
/// whole radio path can run against a recording pigpiod in tests.
fn open_spi(path: &str) -> Result<Box<dyn Write + Send>> {
    let sink = std::fs::OpenOptions::new().append(true).open(path);
    Ok(Box::new(sink.with_context(|| format!("opening {path} (an SPI sink file off Linux)"))?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuously_busy_wave_times_out() {
        let mut polls = 0;
        let result = wait_for_wave(Duration::ZERO, || {
            polls += 1;
            anyhow::ensure!(polls < 500, "poll limit exceeded");
            Ok(true)
        });
        assert!(result.unwrap_err().to_string().contains("still busy"));
    }

    #[test]
    fn frame_matches_known_vector() {
        // Checksum over the clear nibbles, then XOR chaining (Pi-Somfy reference).
        assert_eq!(frame(Button::Up, 0x00A7, 0x12_3456), [0xA7, 0x82, 0x82, 0x25, 0x37, 0x03, 0x55]);
    }

    #[test]
    fn wave_has_patent_structure() {
        let w = wave([0; 7], 18, 4);
        // first frame: wake 2 + hw sync 4 + sw sync 2 + 112 Manchester + gap 1;
        // repeats replace wake-up with 14 hw-sync pulses.
        assert_eq!(w.pulses, 121 + 3 * 129);
        assert_eq!(w.bytes.len(), w.pulses as usize * 12);
        assert_eq!(&w.bytes[..12], &[0, 0, 4, 0, 0, 0, 0, 0, 0xC7, 0x24, 0, 0]); // 1<<18 high, 9415 µs
        assert_eq!(wave([0; 7], 18, 20).pulses, 121 + 19 * 129);
    }

    #[test]
    fn codes_are_reserved_before_use_and_survive_reload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATE_FILE);
        let mut codes = Codes::load(path.clone()).unwrap();
        let (first, remote) = codes.take(Channel::L3).unwrap();
        assert_eq!(first, 1);
        assert_eq!(codes.take(Channel::L3).unwrap(), (2, remote));

        // A restart resumes past the persisted reserve, never below it.
        let mut reloaded = Codes::load(path).unwrap();
        assert_eq!(reloaded.take(Channel::L3).unwrap(), (1 + RESERVE, remote));
        assert_eq!(reloaded.take(Channel::L1).unwrap().0, 1);
        let ids: std::collections::BTreeSet<_> = reloaded.remotes.iter().map(|r| r.remote_id).collect();
        assert_eq!(ids.len(), 5);
    }
}

//! HAP pairing: TLV8, SRP-6a (3072-bit, SHA-512), pair-setup M1–M6 and
//! pair-verify M1–M4, plus the AEAD/HKDF helpers they share with the session.

use chacha20poly1305::aead::{AeadInOut, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce, Tag};
use ed25519_dalek::{Signature, Signer, Verifier, VerifyingKey};
use num_bigint::BigUint;
use rand::{rand_core::UnwrapErr, rngs::SysRng, Rng};
use sha2::{Digest, Sha512};
use std::sync::LazyLock;
use x25519_dalek::{EphemeralSecret, PublicKey};

use super::state::{HapState, Pairing, MAX_SETUP_FAILURES};

// --- Crypto helpers ----------------------------------------------------------

pub fn hkdf(ikm: &[u8], salt: &[u8], info: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    // Expanding 32 bytes from SHA-512 cannot exceed HKDF's 255-block limit.
    let _ = hkdf::Hkdf::<Sha512>::new(Some(salt), ikm).expand(info, &mut out);
    out
}

pub fn nonce(counter: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_le_bytes());
    n.into()
}

fn label(label: [u8; 8]) -> Nonce {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&label);
    n.into()
}

/// Encrypt in place and append the 16-byte tag.
pub fn seal(key: &[u8; 32], nonce: &Nonce, aad: &[u8], mut data: Vec<u8>) -> Vec<u8> {
    let cipher = ChaCha20Poly1305::new(&Key::from(*key));
    if let Ok(tag) = cipher.encrypt_inout_detached(nonce, aad, data.as_mut_slice().into()) {
        data.extend_from_slice(&tag);
    }
    data
}

/// Verify and decrypt `ciphertext || tag`.
pub fn open(key: &[u8; 32], nonce: &Nonce, aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
    let (body, tag) = sealed.split_at_checked(sealed.len().checked_sub(16)?)?;
    let tag = Tag::try_from(tag).ok()?;
    let mut data = body.to_vec();
    let cipher = ChaCha20Poly1305::new(&Key::from(*key));
    cipher.decrypt_inout_detached(nonce, aad, data.as_mut_slice().into(), &tag).ok()?;
    Some(data)
}

// --- TLV8 --------------------------------------------------------------------

const METHOD: u8 = 0x00;
const IDENTIFIER: u8 = 0x01;
const SALT: u8 = 0x02;
const PUBLIC_KEY: u8 = 0x03;
const PROOF: u8 = 0x04;
const ENCRYPTED: u8 = 0x05;
const STATE: u8 = 0x06;
const ERROR: u8 = 0x07;
const SIGNATURE: u8 = 0x0A;
const PERMISSIONS: u8 = 0x0B;
const SEPARATOR: u8 = 0xFF;

/// The admin bit of `PERMISSIONS`.
const ADMIN: u8 = 1;
/// The least HAP allows an accessory to support.
const MAX_PAIRINGS: usize = 16;

/// TLV8 error codes, paired with the state byte (`M2`, `M4`, …) they answer.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    Unknown = 1,
    Authentication = 2,
    MaxPeers = 4,
    MaxTries = 5,
    Unavailable = 6,
}

type Step = Result<Vec<u8>, (u8, Fail)>;

/// Encode items, splitting values over 255 bytes into consecutive fragments.
pub fn tlv(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(tag, value) in items {
        let mut chunks = value.chunks(255).peekable();
        if chunks.peek().is_none() {
            out.extend_from_slice(&[tag, 0]);
        }
        for chunk in chunks {
            out.extend_from_slice(&[tag, chunk.len() as u8]);
            out.extend_from_slice(chunk);
        }
    }
    out
}

pub fn error(state: u8, fail: Fail) -> Vec<u8> {
    tlv(&[(STATE, &[state]), (ERROR, &[fail as u8])])
}

/// Decoded TLV8: consecutive fragments of one tag are joined.
pub struct Tlv(Vec<(u8, Vec<u8>)>);

impl Tlv {
    pub fn parse(mut input: &[u8]) -> Option<Self> {
        let mut items: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut last_len = 0;
        while let [tag, len, rest @ ..] = input {
            let (value, tail) = rest.split_at_checked(usize::from(*len))?;
            match items.last_mut() {
                Some((prev, joined)) if prev == tag && last_len == 255 => joined.extend_from_slice(value),
                _ => items.push((*tag, value.to_vec())),
            }
            last_len = usize::from(*len);
            input = tail;
        }
        input.is_empty().then_some(Self(items))
    }

    pub fn get(&self, tag: u8) -> Option<&[u8]> {
        self.0.iter().find(|(t, _)| *t == tag).map(|(_, v)| v.as_slice())
    }

    fn array<const N: usize>(&self, tag: u8) -> Option<[u8; N]> {
        self.get(tag)?.try_into().ok()
    }

    pub fn state(&self) -> u8 {
        self.get(STATE).and_then(|v| v.first().copied()).unwrap_or(0)
    }
}

// --- SRP-6a ------------------------------------------------------------------

/// RFC 5054 3072-bit group, generator 5.
static N: LazyLock<BigUint> = LazyLock::new(|| {
    BigUint::parse_bytes(
        b"FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB\
5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD96\
1C62F356208552BB9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2\
EC07A28FB5C55DF06F4C52C9DE2BCBF6955817183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33\
A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D226\
1AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E208E24FA074E5AB31\
43DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
        16,
    )
    .unwrap_or_default()
});
const N_LEN: usize = 384;

fn pad(value: &BigUint) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0; N_LEN.saturating_sub(bytes.len())];
    out.extend_from_slice(&bytes);
    out
}

fn sha(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().fold(Sha512::new(), Digest::chain_update).finalize().to_vec()
}

fn int(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

/// Server half of an SRP exchange, for username `Pair-Setup`.
pub struct Srp {
    salt: [u8; 16],
    b: BigUint,
    b_pub: Vec<u8>,
    verifier: BigUint,
}

impl Srp {
    fn new(password: &[u8], salt: [u8; 16], b: &[u8; 32]) -> Self {
        let g = BigUint::from(5u32);
        let x = int(&sha(&[&salt, &sha(&[b"Pair-Setup:", password])]));
        let verifier = g.modpow(&x, &N);
        let k = int(&sha(&[&pad(&N), &pad(&g)]));
        let b = int(b);
        let b_pub = pad(&((k * &verifier + g.modpow(&b, &N)) % &*N));
        Self { salt, b, b_pub, verifier }
    }

    /// Check the client proof; on success return (server proof M2, session key K).
    fn verify(&self, a_pub: &[u8], m1: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
        let a = int(a_pub);
        if (&a % &*N) == BigUint::ZERO {
            return None;
        }
        let a_pad = pad(&a);
        let u = int(&sha(&[&a_pad, &self.b_pub]));
        let s = (a * self.verifier.modpow(&u, &N)).modpow(&self.b, &N);
        let k = sha(&[&pad(&s)]);
        let hn_xor_hg: Vec<u8> = sha(&[&N.to_bytes_be()]).iter().zip(sha(&[&[5]])).map(|(n, g)| n ^ g).collect();
        let expected = sha(&[&hn_xor_hg, &sha(&[b"Pair-Setup"]), &self.salt, &a_pad, &self.b_pub, &k]);
        let equal = expected.len() == m1.len() && expected.iter().zip(m1).fold(0, |d, (x, y)| d | (x ^ y)) == 0;
        equal.then(|| (sha(&[&a_pad, &expected, &k]), k))
    }
}

// --- Pair setup --------------------------------------------------------------

#[derive(Default)]
pub enum Setup {
    #[default]
    Idle,
    AwaitingProof(Box<Srp>),
    AwaitingExchange(Vec<u8>),
}

/// Handle one pair-setup message. The returned flag is true when the reply
/// claims a new pairing, which must not be sent unless `state` is saved.
pub fn setup(session: &mut Setup, body: &[u8], state: &mut HapState) -> (Vec<u8>, bool) {
    let Some(msg) = Tlv::parse(body) else { return (error(2, Fail::Unknown), false) };
    let step = match (msg.state(), std::mem::take(session)) {
        (1, _) => setup_m1(session, state),
        (3, Setup::AwaitingProof(srp)) => setup_m3(session, &msg, &srp, state),
        (5, Setup::AwaitingExchange(key)) => setup_m5(&msg, &key, state),
        (m, _) => Err((m.saturating_add(1), Fail::Unknown)),
    };
    let completed = msg.state() == 5 && step.is_ok();
    (step.unwrap_or_else(|(m, fail)| error(m, fail)), completed)
}

/// Re-checked at every step: another connection may have paired, or used up
/// the attempts, while this exchange was in flight.
fn pairable(state: &HapState, reply: u8) -> Result<(), (u8, Fail)> {
    if state.paired() {
        return Err((reply, Fail::Unavailable));
    }
    if state.setup_failed_attempts >= MAX_SETUP_FAILURES {
        tracing::warn!("pair-setup locked after repeated failures; run `somfy homekit --reset`");
        return Err((reply, Fail::MaxTries));
    }
    Ok(())
}

fn setup_m1(session: &mut Setup, state: &HapState) -> Step {
    pairable(state, 2)?;
    let mut rng = UnwrapErr(SysRng);
    let (mut salt, mut b) = ([0u8; 16], [0u8; 32]);
    rng.fill_bytes(&mut salt);
    rng.fill_bytes(&mut b);
    let srp = Srp::new(state.setup_code.as_bytes(), salt, &b);
    let reply = tlv(&[(STATE, &[2]), (PUBLIC_KEY, &srp.b_pub), (SALT, &salt)]);
    *session = Setup::AwaitingProof(Box::new(srp));
    Ok(reply)
}

fn setup_m3(session: &mut Setup, tlv_in: &Tlv, srp: &Srp, state: &mut HapState) -> Step {
    pairable(state, 4)?;
    let (Some(a), Some(m1)) = (tlv_in.get(PUBLIC_KEY), tlv_in.get(PROOF)) else {
        return Err((4, Fail::Authentication));
    };
    let Some((m2, key)) = srp.verify(a, m1) else {
        state.setup_failed_attempts = state.setup_failed_attempts.saturating_add(1);
        tracing::warn!(failures = state.setup_failed_attempts, "pair-setup: wrong setup code");
        let locked = state.setup_failed_attempts >= MAX_SETUP_FAILURES;
        return Err((4, if locked { Fail::MaxTries } else { Fail::Authentication }));
    };
    *session = Setup::AwaitingExchange(key);
    Ok(tlv(&[(STATE, &[4]), (PROOF, &m2)]))
}

fn setup_m5(tlv_in: &Tlv, srp_key: &[u8], state: &mut HapState) -> Step {
    pairable(state, 6)?;
    let auth = (6, Fail::Authentication);
    let key = hkdf(srp_key, b"Pair-Setup-Encrypt-Salt", b"Pair-Setup-Encrypt-Info");
    let plain = open(&key, &label(*b"PS-Msg05"), &[], tlv_in.get(ENCRYPTED).ok_or(auth)?).ok_or(auth)?;
    let sub = Tlv::parse(&plain).ok_or(auth)?;
    let id = sub.get(IDENTIFIER).ok_or(auth)?;
    let ltpk: [u8; 32] = sub.array(PUBLIC_KEY).ok_or(auth)?;
    let signature = Signature::from_bytes(&sub.array(SIGNATURE).ok_or(auth)?);
    let device_x = hkdf(srp_key, b"Pair-Setup-Controller-Sign-Salt", b"Pair-Setup-Controller-Sign-Info");
    let signed = [&device_x[..], id, &ltpk].concat();
    VerifyingKey::from_bytes(&ltpk).ok().filter(|k| k.verify(&signed, &signature).is_ok()).ok_or(auth)?;

    let signing = state.signing_key();
    let accessory_ltpk = signing.verifying_key().to_bytes();
    let accessory_x = hkdf(srp_key, b"Pair-Setup-Accessory-Sign-Salt", b"Pair-Setup-Accessory-Sign-Info");
    let accessory_id = state.device_id.as_bytes();
    let proof = signing.sign(&[&accessory_x[..], accessory_id, &accessory_ltpk].concat()).to_bytes();
    let sub = tlv(&[(IDENTIFIER, accessory_id), (PUBLIC_KEY, &accessory_ltpk), (SIGNATURE, &proof)]);
    let sealed = seal(&key, &label(*b"PS-Msg06"), &[], sub);

    let identifier = String::from_utf8_lossy(id).into_owned();
    tracing::info!(controller = identifier, "pair-setup complete");
    state.paired_controllers.retain(|p| p.identifier != identifier);
    state.paired_controllers.push(Pairing { identifier, public_key: ltpk, admin: true });
    state.setup_failed_attempts = 0;
    Ok(tlv(&[(STATE, &[6]), (ENCRYPTED, &sealed)]))
}

// --- Pair verify -------------------------------------------------------------

#[derive(Default)]
pub enum Verify {
    #[default]
    Idle,
    AwaitingFinish {
        shared: [u8; 32],
        accessory_pub: [u8; 32],
        ios_pub: [u8; 32],
    },
}

pub enum Verified {
    Reply(Vec<u8>),
    /// Send `reply` in the clear, then encrypt the connection with `shared`.
    Session {
        reply: Vec<u8>,
        shared: [u8; 32],
        controller: String,
    },
}

pub fn verify(session: &mut Verify, body: &[u8], state: &HapState) -> Verified {
    let Some(msg) = Tlv::parse(body) else { return Verified::Reply(error(2, Fail::Unknown)) };
    let step = match (msg.state(), std::mem::take(session)) {
        (1, _) => verify_m1(session, &msg, state).map(Verified::Reply),
        (3, Verify::AwaitingFinish { shared, accessory_pub, ios_pub }) => {
            verify_m3(&msg, &shared, &accessory_pub, &ios_pub, state).map(|(reply, controller)| Verified::Session {
                reply,
                shared,
                controller,
            })
        }
        (m, _) => Err((m.saturating_add(1), Fail::Unknown)),
    };
    step.unwrap_or_else(|(m, fail)| Verified::Reply(error(m, fail)))
}

fn verify_key(shared: &[u8; 32]) -> [u8; 32] {
    hkdf(shared, b"Pair-Verify-Encrypt-Salt", b"Pair-Verify-Encrypt-Info")
}

fn verify_m1(session: &mut Verify, tlv_in: &Tlv, state: &HapState) -> Result<Vec<u8>, (u8, Fail)> {
    let ios_pub: [u8; 32] = tlv_in.array(PUBLIC_KEY).ok_or((2, Fail::Authentication))?;
    let secret = EphemeralSecret::random();
    let accessory_pub = PublicKey::from(&secret).to_bytes();
    let shared = secret.diffie_hellman(&PublicKey::from(ios_pub)).to_bytes();
    let id = state.device_id.as_bytes();
    let proof = state.signing_key().sign(&[&accessory_pub[..], id, &ios_pub].concat()).to_bytes();
    let sub = tlv(&[(IDENTIFIER, id), (SIGNATURE, &proof)]);
    let sealed = seal(&verify_key(&shared), &label(*b"PV-Msg02"), &[], sub);
    *session = Verify::AwaitingFinish { shared, accessory_pub, ios_pub };
    Ok(tlv(&[(STATE, &[2]), (PUBLIC_KEY, &accessory_pub), (ENCRYPTED, &sealed)]))
}

fn verify_m3(
    tlv_in: &Tlv,
    shared: &[u8; 32],
    accessory_pub: &[u8; 32],
    ios_pub: &[u8; 32],
    state: &HapState,
) -> Result<(Vec<u8>, String), (u8, Fail)> {
    let auth = (4, Fail::Authentication);
    let sealed = tlv_in.get(ENCRYPTED).ok_or(auth)?;
    let sub = Tlv::parse(&open(&verify_key(shared), &label(*b"PV-Msg03"), &[], sealed).ok_or(auth)?).ok_or(auth)?;
    let id = sub.get(IDENTIFIER).ok_or(auth)?;
    let signature = Signature::from_bytes(&sub.array(SIGNATURE).ok_or(auth)?);
    let controller = String::from_utf8_lossy(id).into_owned();
    let pairing = state.paired_controllers.iter().find(|p| p.identifier == controller).ok_or(auth)?;
    let signed = [&ios_pub[..], id, accessory_pub].concat();
    VerifyingKey::from_bytes(&pairing.public_key).ok().filter(|k| k.verify(&signed, &signature).is_ok()).ok_or(auth)?;
    tracing::info!(controller, "pair-verify complete");
    Ok((tlv(&[(STATE, &[4])]), controller))
}

// --- Pairings management -----------------------------------------------------

/// `POST /pairings`, for admin controllers: Home adds the people a home is
/// shared with, lists them, and removes them. The returned flag is true when
/// the reply claims a change, which must not be sent unless `state` is saved.
pub fn pairings(body: &[u8], caller: Option<&str>, state: &mut HapState) -> (Vec<u8>, bool) {
    const ADD: u8 = 3;
    const REMOVE: u8 = 4;
    const LIST: u8 = 5;
    let Some(msg) = Tlv::parse(body) else { return (error(2, Fail::Unknown), false) };
    let admin = state.paired_controllers.iter().any(|p| Some(p.identifier.as_str()) == caller && p.admin);
    if !admin {
        return (error(2, Fail::Authentication), false);
    }
    match msg.get(METHOD) {
        Some(&[ADD]) => match add_pairing(&msg, state) {
            Ok(()) => (tlv(&[(STATE, &[2])]), true),
            Err(fail) => (error(2, fail), false),
        },
        Some(&[REMOVE]) => {
            let Some(id) = msg.get(IDENTIFIER) else { return (error(2, Fail::Unknown), false) };
            let id = String::from_utf8_lossy(id);
            state.paired_controllers.retain(|p| p.identifier != id);
            tracing::info!(removed = %id, "pairing removed");
            // Without an admin nobody could manage or remove the others.
            if !state.paired_controllers.iter().any(|p| p.admin) {
                state.paired_controllers.clear();
            }
            (tlv(&[(STATE, &[2])]), true)
        }
        Some(&[LIST]) => (list_pairings(state), false),
        _ => (error(2, Fail::Unknown), false),
    }
}

/// Add a controller, or change the permissions of one already paired.
fn add_pairing(msg: &Tlv, state: &mut HapState) -> Result<(), Fail> {
    let id = msg.get(IDENTIFIER).ok_or(Fail::Unknown)?;
    let public_key: [u8; 32] = msg.array(PUBLIC_KEY).ok_or(Fail::Unknown)?;
    let [permissions] = msg.array(PERMISSIONS).ok_or(Fail::Unknown)?;
    let admin = permissions & ADMIN != 0;
    let identifier = String::from_utf8_lossy(id).into_owned();
    let full = state.paired_controllers.len() >= MAX_PAIRINGS;
    match state.paired_controllers.iter_mut().find(|p| p.identifier == identifier) {
        Some(existing) if existing.public_key != public_key => return Err(Fail::Unknown),
        Some(existing) => existing.admin = admin,
        None if full => return Err(Fail::MaxPeers),
        None => {
            tracing::info!(controller = identifier, admin, "pairing added");
            state.paired_controllers.push(Pairing { identifier, public_key, admin });
        }
    }
    Ok(())
}

fn list_pairings(state: &HapState) -> Vec<u8> {
    let mut out = tlv(&[(STATE, &[2])]);
    for (i, p) in state.paired_controllers.iter().enumerate() {
        if i > 0 {
            out.extend(tlv(&[(SEPARATOR, &[])]));
        }
        let permissions = if p.admin { ADMIN } else { 0 };
        out.extend(tlv(&[
            (IDENTIFIER, p.identifier.as_bytes()),
            (PUBLIC_KEY, &p.public_key),
            (PERMISSIONS, &[permissions]),
        ]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_is_the_3072_bit_prime() {
        assert_eq!(N.bits(), 3072);
        assert_eq!(pad(&BigUint::from(1u32)).len(), N_LEN);
    }

    #[test]
    fn tlv_fragments_long_values_and_joins_them_back() {
        let long = vec![7u8; 300];
        let encoded = tlv(&[(STATE, &[1]), (PUBLIC_KEY, &long), (SALT, &[])]);
        assert_eq!(encoded.len(), 3 + (2 + 255) + (2 + 45) + 2);
        let parsed = Tlv::parse(&encoded).unwrap();
        assert_eq!(parsed.state(), 1);
        assert_eq!(parsed.get(PUBLIC_KEY), Some(&long[..]));
        assert_eq!(parsed.get(SALT), Some(&[][..]));
        assert!(Tlv::parse(&[STATE, 2, 1]).is_none());
    }

    #[test]
    fn aead_round_trips_and_rejects_tampering() {
        let key = [9u8; 32];
        let mut sealed = seal(&key, &nonce(3), b"ad", b"hello".to_vec());
        assert_eq!(open(&key, &nonce(3), b"ad", &sealed).unwrap(), b"hello");
        assert!(open(&key, &nonce(4), b"ad", &sealed).is_none());
        sealed[0] ^= 1;
        assert!(open(&key, &nonce(3), b"ad", &sealed).is_none());
    }

    /// Plays the iOS side of SRP against the accessory.
    #[test]
    fn srp_accepts_the_right_code_only() {
        let srp = Srp::new(b"111-22-333", [1; 16], &[2; 32]);
        let g = BigUint::from(5u32);
        let a = int(&[3; 32]);
        let a_pub = pad(&g.modpow(&a, &N));
        let client_proof = |password: &[u8]| {
            let x = int(&sha(&[&srp.salt, &sha(&[b"Pair-Setup:", password])]));
            let k = int(&sha(&[&pad(&N), &pad(&g)]));
            let u = int(&sha(&[&a_pub, &srp.b_pub]));
            let b_pub = int(&srp.b_pub);
            let gx = g.modpow(&x, &N);
            let base = (b_pub + &*N * &k - (k * gx) % &*N) % &*N;
            let s = base.modpow(&(&a + u * x), &N);
            let key = sha(&[&pad(&s)]);
            let hxor: Vec<u8> = sha(&[&N.to_bytes_be()]).iter().zip(sha(&[&[5]])).map(|(n, g)| n ^ g).collect();
            sha(&[&hxor, &sha(&[b"Pair-Setup"]), &srp.salt, &a_pub, &srp.b_pub, &key])
        };
        assert!(srp.verify(&a_pub, &client_proof(b"111-22-333")).is_some());
        assert!(srp.verify(&a_pub, &client_proof(b"111-22-334")).is_none());
        assert!(srp.verify(&pad(&N), &client_proof(b"111-22-333")).is_none());
    }

    #[test]
    fn a_stale_exchange_cannot_finish_once_paired() {
        let mut state = HapState::generate();
        let mut session = Setup::AwaitingProof(Box::new(Srp::new(b"111-22-333", [1; 16], &[2; 32])));
        state.paired_controllers.push(crate::hap::state::Pairing {
            identifier: "first".into(),
            public_key: [0; 32],
            admin: true,
        });
        let body = tlv(&[(STATE, &[3]), (PUBLIC_KEY, &[1]), (PROOF, &[0])]);
        assert_eq!(setup(&mut session, &body, &mut state), (error(4, Fail::Unavailable), false));
    }

    #[test]
    fn admins_add_list_and_remove_other_controllers() {
        fn pairing(id: &str, admin: bool) -> Pairing {
            Pairing { identifier: id.into(), public_key: [7; 32], admin }
        }
        fn add(id: &str, key: u8, permissions: u8) -> Vec<u8> {
            let (id, key) = (id.as_bytes(), [key; 32]);
            tlv(&[(STATE, &[1]), (METHOD, &[3]), (IDENTIFIER, id), (PUBLIC_KEY, &key), (PERMISSIONS, &[permissions])])
        }
        let ok = || (tlv(&[(STATE, &[2])]), true);
        let refused = |fail| (error(2, fail), false);
        let mut state = HapState::generate();
        state.paired_controllers.push(pairing("owner", true));

        assert_eq!(pairings(&add("guest", 7, 0), Some("owner"), &mut state), ok());
        assert_eq!(state.paired_controllers, [pairing("owner", true), pairing("guest", false)]);
        // Guests manage nothing, and a known identifier cannot change its key.
        assert_eq!(pairings(&add("other", 7, 1), Some("guest"), &mut state), refused(Fail::Authentication));
        assert_eq!(pairings(&add("guest", 8, 1), Some("owner"), &mut state), refused(Fail::Unknown));
        assert_eq!(state.paired_controllers.len(), 2);

        let (list, changed) = pairings(&tlv(&[(STATE, &[1]), (METHOD, &[5])]), Some("owner"), &mut state);
        assert!(!changed);
        let key = [7; 32];
        let expected: [(u8, &[u8]); 8] = [
            (STATE, &[2]),
            (IDENTIFIER, b"owner"),
            (PUBLIC_KEY, &key),
            (PERMISSIONS, &[1]),
            (SEPARATOR, &[]),
            (IDENTIFIER, b"guest"),
            (PUBLIC_KEY, &key),
            (PERMISSIONS, &[0]),
        ];
        assert_eq!(list, tlv(&expected));

        for i in state.paired_controllers.len()..MAX_PAIRINGS {
            assert_eq!(pairings(&add(&i.to_string(), 7, 0), Some("owner"), &mut state), ok());
        }
        assert_eq!(pairings(&add("late", 7, 0), Some("owner"), &mut state), refused(Fail::MaxPeers));
        // An existing controller can still be promoted or demoted when full.
        assert_eq!(pairings(&add("guest", 7, 1), Some("owner"), &mut state), ok());
        assert_eq!(pairings(&add("guest", 7, 0), Some("owner"), &mut state), ok());

        // Removing the last admin unpairs the bridge.
        let remove = tlv(&[(STATE, &[1]), (METHOD, &[4]), (IDENTIFIER, b"owner")]);
        assert_eq!(pairings(&remove, Some("owner"), &mut state), ok());
        assert!(!state.paired());
    }
}

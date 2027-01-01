//! HAP-over-TCP: a minimal HTTP/1.1 server whose connections switch to
//! ChaCha20-Poly1305 framing after pair-verify, and push `EVENT/1.0` messages.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use super::pairing::{self, hkdf, nonce, open, seal, Setup, Verified, Verify};
use super::state::{self, HapState, PORT};
use crate::blinds::{Blinds, Snapshot};

/// Largest plaintext per encrypted frame, and the cap on a buffered request.
const FRAME: usize = 1024;
const MAX_REQUEST: usize = 16 * FRAME;

/// Anyone on the LAN can connect, so connections that have not completed
/// pair-verify are limited in number and lifetime. Paired controllers are not.
const MAX_UNVERIFIED: usize = 16;
const UNVERIFIED_LIFETIME: Duration = Duration::from_secs(120);
/// A peer that stops reading loses its connection after this long.
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

struct Hap {
    state: Mutex<HapState>,
    path: PathBuf,
    blinds: Arc<Blinds>,
    /// Whether any controller is paired, which the mDNS record must reflect.
    paired: watch::Sender<bool>,
}

impl Hap {
    fn new(state: HapState, path: PathBuf, blinds: Arc<Blinds>) -> Self {
        let paired = watch::Sender::new(state.paired());
        Self { state: Mutex::new(state), path, blinds, paired }
    }

    fn state(&self) -> Result<MutexGuard<'_, HapState>> {
        self.state.lock().map_err(|_| anyhow::anyhow!("HAP state mutex poisoned"))
    }

    /// Apply `edit` to a copy of the state, persist the copy if it changed,
    /// and make it live. If saving fails, `commit(&reply)` decides whether the
    /// copy may go live anyway (it must not when the reply claims a pairing
    /// change); otherwise the live state is left untouched and `failed` is
    /// returned instead of the reply.
    fn transact(
        &self,
        edit: impl FnOnce(&mut HapState) -> (Vec<u8>, bool),
        failed: impl FnOnce() -> Vec<u8>,
    ) -> Result<Vec<u8>> {
        let mut live = self.state()?;
        let mut staged = live.clone();
        let (reply, must_persist) = edit(&mut staged);
        if staged == *live {
            return Ok(reply);
        }
        if let Err(e) = staged.save(&self.path) {
            tracing::error!("saving HomeKit state: {e:#}");
            if must_persist {
                return Ok(failed());
            }
        }
        let paired = staged.paired();
        *live = staged;
        self.paired.send_if_modified(|p| std::mem::replace(p, paired) != paired);
        Ok(reply)
    }

    /// Whether `controller` is still paired (removed controllers lose their sessions).
    fn is_paired(&self, controller: &str) -> Result<bool> {
        Ok(self.state()?.paired_controllers.iter().any(|p| p.identifier == controller))
    }
}

/// Load the identity, then advertise it and serve HAP in the background.
pub fn start(blinds: Arc<Blinds>) -> Result<()> {
    let path = state::path();
    let state = HapState::load_or_init(&path)?;
    tracing::info!(code = state.display_code(), uri = state.setup_uri(), paired = state.paired(), "HomeKit");
    let daemon = mdns_sd::ServiceDaemon::new().context("creating mDNS daemon")?;
    state::advertise(&daemon, &state)?;
    let hap = Arc::new(Hap::new(state, path, blinds));
    tokio::spawn(readvertise(daemon, Arc::clone(&hap), hap.paired.subscribe()));
    tokio::spawn(async move {
        let result = match TcpListener::bind(("0.0.0.0", PORT)).await {
            Ok(listener) => serve(listener, hap).await,
            Err(e) => Err(e.into()),
        };
        if let Err(e) = result {
            tracing::error!("HAP server stopped: {e:#}");
        }
    });
    Ok(())
}

/// Home only offers bridges that advertise themselves as unpaired, so announce
/// again whenever the first pairing is added or the last one removed.
async fn readvertise(daemon: mdns_sd::ServiceDaemon, hap: Arc<Hap>, mut paired: watch::Receiver<bool>) {
    while paired.changed().await.is_ok() {
        if let Err(e) = hap.state().and_then(|state| state::advertise(&daemon, &state)) {
            tracing::warn!("updating the HomeKit mDNS record: {e:#}");
        }
    }
}

async fn serve(listener: TcpListener, hap: Arc<Hap>) -> Result<()> {
    let unverified = Arc::new(Semaphore::new(MAX_UNVERIFIED));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                // Usually transient (e.g. out of file descriptors): back off and keep serving.
                tracing::warn!("HAP accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
        };
        let Ok(slot) = Arc::clone(&unverified).try_acquire_owned() else {
            tracing::debug!("HAP connection {peer} refused: too many unverified connections");
            continue;
        };
        let _ = stream.set_nodelay(true);
        let hap = Arc::clone(&hap);
        tokio::spawn(async move {
            if let Err(e) = Conn::new(stream, Some(slot)).run(&hap).await {
                tracing::debug!("HAP connection {peer} closed: {e:#}");
            }
        });
    }
}

struct Session {
    read_key: [u8; 32],
    write_key: [u8; 32],
    reads: u64,
    writes: u64,
    controller: String,
}

struct Conn {
    stream: TcpStream,
    session: Option<Session>,
    /// This connection's share of [`MAX_UNVERIFIED`], given back by pair-verify.
    slot: Option<OwnedSemaphorePermit>,
    /// Ciphertext not yet decrypted (encrypted connections only).
    sealed: Vec<u8>,
    /// Request bytes not yet parsed.
    plain: Vec<u8>,
    setup: Setup,
    verify: Verify,
    subscriptions: HashSet<(u64, u64)>,
}

struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// What a request produces.
enum Reply {
    Send(Vec<u8>),
    /// Send in the clear, then encrypt everything after it.
    SendThenEncrypt(Vec<u8>, [u8; 32], String),
}

fn response(status: &str, content_type: &str, body: &[u8]) -> Vec<u8> {
    let head = format!("HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n", body.len());
    [head.as_bytes(), body].concat()
}

fn json(value: &Value) -> Vec<u8> {
    response("200 OK", "application/hap+json", value.to_string().as_bytes())
}

fn tlv8(body: &[u8]) -> Vec<u8> {
    response("200 OK", "application/pairing+tlv8", body)
}

impl Conn {
    fn new(stream: TcpStream, slot: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            stream,
            session: None,
            slot,
            sealed: Vec::new(),
            plain: Vec::new(),
            setup: Setup::Idle,
            verify: Verify::Idle,
            subscriptions: HashSet::new(),
        }
    }

    async fn run(mut self, hap: &Hap) -> Result<()> {
        let mut updates = hap.blinds.subscribe();
        let mut seen = *updates.borrow_and_update();
        let mut buf = [0u8; 4096];
        let expiry = tokio::time::sleep(UNVERIFIED_LIFETIME);
        tokio::pin!(expiry);
        loop {
            tokio::select! {
                () = &mut expiry, if self.session.is_none() => bail!("not verified in time"),
                read = self.stream.read(&mut buf) => {
                    let n = read?;
                    if n == 0 {
                        return Ok(());
                    }
                    self.ingest(buf.get(..n).context("read past buffer")?)?;
                    while let Some(request) = self.next_request()? {
                        tracing::debug!(method = request.method, path = request.path, "HAP request");
                        match self.handle(hap, request, &seen).await? {
                            Reply::Send(bytes) => self.send(bytes).await?,
                            Reply::SendThenEncrypt(bytes, shared, controller) => {
                                self.send(bytes).await?;
                                self.encrypt(&shared, controller)?;
                            }
                        }
                    }
                }
                changed = updates.changed() => {
                    changed?;
                    let now = *updates.borrow_and_update();
                    if let Some(session) = &self.session {
                        if !hap.is_paired(&session.controller)? {
                            bail!("controller {} was removed", session.controller);
                        }
                        if let Some(body) = super::events(&self.subscriptions, &seen, &now) {
                            let body = body.to_string();
                            let head = format!("EVENT/1.0 200 OK\r\nContent-Type: application/hap+json\r\nContent-Length: {}\r\n\r\n", body.len());
                            self.send([head.as_bytes(), body.as_bytes()].concat()).await?;
                        }
                    }
                    seen = now;
                }
            }
        }
    }

    /// Reads answer from `seen`, the snapshot events are diffed against, so a
    /// value a client reads is never newer than the events it will receive.
    async fn handle(&mut self, hap: &Hap, request: Request, seen: &Snapshot) -> Result<Reply> {
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        match &self.session {
            Some(session) if !hap.is_paired(&session.controller)? => {
                bail!("controller {} was removed", session.controller);
            }
            None if !matches!(path, "/pair-setup" | "/pair-verify") => {
                return Ok(Reply::Send(response("401 Unauthorized", "text/plain", b"")));
            }
            Some(_) | None => {}
        }
        let reply = match (request.method.as_str(), path) {
            ("POST", "/pair-setup") => {
                let setup = &mut self.setup;
                let body = hap.transact(
                    |state| pairing::setup(setup, &request.body, state),
                    || pairing::error(6, pairing::Fail::Unknown),
                )?;
                tlv8(&body)
            }
            ("POST", "/pair-verify") => match pairing::verify(&mut self.verify, &request.body, &*hap.state()?) {
                Verified::Reply(body) => tlv8(&body),
                Verified::Session { reply, shared, controller } => {
                    return Ok(Reply::SendThenEncrypt(tlv8(&reply), shared, controller));
                }
            },
            ("POST", "/pairings") => {
                let caller = self.session.as_ref().map(|s| s.controller.as_str());
                let body = hap.transact(
                    |state| pairing::pairings(&request.body, caller, state),
                    || pairing::error(2, pairing::Fail::Unknown),
                )?;
                tlv8(&body)
            }
            ("GET", "/accessories") => json(&super::accessories(seen)),
            ("GET", "/characteristics") => {
                let ids = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "id").map(|(_, v)| v);
                json(&super::read(&ids.unwrap_or_default(), seen))
            }
            ("PUT", "/characteristics") => {
                #[derive(serde::Deserialize)]
                struct Writes {
                    characteristics: Vec<Value>,
                }
                let Ok(Writes { characteristics }) = serde_json::from_slice(&request.body) else {
                    return Ok(Reply::Send(response("400 Bad Request", "text/plain", b"")));
                };
                match super::write(characteristics, &mut self.subscriptions, &hap.blinds).await {
                    None => response("204 No Content", "application/hap+json", b""),
                    Some(body) => response("207 Multi-Status", "application/hap+json", body.to_string().as_bytes()),
                }
            }
            (method, path) => {
                tracing::warn!("HAP: unhandled {method} {path}");
                response("404 Not Found", "text/plain", b"")
            }
        };
        Ok(Reply::Send(reply))
    }

    fn encrypt(&mut self, shared: &[u8; 32], controller: String) -> Result<()> {
        self.session = Some(Session {
            read_key: hkdf(shared, b"Control-Salt", b"Control-Write-Encryption-Key"),
            write_key: hkdf(shared, b"Control-Salt", b"Control-Read-Encryption-Key"),
            reads: 0,
            writes: 0,
            controller,
        });
        self.slot = None;
        // Anything that arrived after the pair-verify request is already ciphertext.
        let early = std::mem::take(&mut self.plain);
        self.ingest(&early)
    }

    /// Buffer received bytes, decrypting every complete frame.
    fn ingest(&mut self, bytes: &[u8]) -> Result<()> {
        let Some(session) = &mut self.session else {
            self.plain.extend_from_slice(bytes);
            return Ok(());
        };
        self.sealed.extend_from_slice(bytes);
        while let [lo, hi, ..] = self.sealed[..] {
            let len = usize::from(u16::from_le_bytes([lo, hi]));
            if len > FRAME {
                bail!("encrypted frame of {len} bytes");
            }
            // `len <= FRAME`, so this cannot overflow: 2-byte length + body + 16-byte tag.
            let end = len.saturating_add(18);
            let Some(frame) = self.sealed.get(2..end) else { break };
            let plain = open(&session.read_key, &nonce(session.reads), &[lo, hi], frame).context("decrypting frame")?;
            session.reads = session.reads.checked_add(1).context("nonce space exhausted")?;
            self.plain.extend_from_slice(&plain);
            self.sealed.drain(..end);
        }
        Ok(())
    }

    fn next_request(&mut self) -> Result<Option<Request>> {
        let mut headers = [httparse::EMPTY_HEADER; 32];
        let mut parsed = httparse::Request::new(&mut headers);
        let httparse::Status::Complete(head) = parsed.parse(&self.plain)? else {
            if self.plain.len() > MAX_REQUEST {
                bail!("request headers too large");
            }
            return Ok(None);
        };
        let length = parsed
            .headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case("content-length"))
            .map_or(Some(0), |h| std::str::from_utf8(h.value).ok().and_then(|v| v.trim().parse::<usize>().ok()))
            .context("invalid Content-Length")?;
        // Checked: a hostile Content-Length must not wrap past the cap.
        let end = head.checked_add(length).filter(|&end| end <= MAX_REQUEST).context("request too large")?;
        let Some(body) = self.plain.get(head..end) else { return Ok(None) };
        let request = Request {
            method: parsed.method.unwrap_or_default().to_owned(),
            path: parsed.path.unwrap_or_default().to_owned(),
            body: body.to_vec(),
        };
        self.plain.drain(..end);
        Ok(Some(request))
    }

    async fn send(&mut self, message: Vec<u8>) -> Result<()> {
        let bytes = match &mut self.session {
            None => message,
            Some(session) => {
                let mut out =
                    Vec::with_capacity(message.len().saturating_add(message.len().div_ceil(FRAME).saturating_mul(18)));
                for chunk in message.chunks(FRAME) {
                    let aad = (chunk.len() as u16).to_le_bytes();
                    out.extend_from_slice(&aad);
                    out.extend(seal(&session.write_key, &nonce(session.writes), &aad, chunk.to_vec()));
                    session.writes = session.writes.checked_add(1).context("nonce space exhausted")?;
                }
                out
            }
        };
        Ok(tokio::time::timeout(SEND_TIMEOUT, self.stream.write_all(&bytes))
            .await
            .context("peer stopped reading")??)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Timing;
    use crate::rts::Transmitter;

    /// Plays the iPhone side of an encrypted session over loopback.
    #[tokio::test]
    async fn encrypted_session_frames_requests_and_replies() {
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let mut state = HapState::generate();
        state.paired_controllers.push(super::state::Pairing {
            identifier: "phone".into(),
            public_key: [0; 32],
            admin: true,
        });
        let hap = Hap::new(state, dir.path().join("hap.json"), blinds);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let mut conn = Conn::new(listener.accept().await.unwrap().0, None);
        let shared = [7u8; 32];
        conn.encrypt(&shared, "phone".into()).unwrap();
        tokio::spawn(async move { conn.run(&hap).await });

        let to_accessory = hkdf(&shared, b"Control-Salt", b"Control-Write-Encryption-Key");
        let from_accessory = hkdf(&shared, b"Control-Salt", b"Control-Read-Encryption-Key");
        let mut writes = 0;
        let mut reads = 0;
        let mut exchange = async |request: &[u8]| {
            let aad = (request.len() as u16).to_le_bytes();
            let frame = [&aad[..], &seal(&to_accessory, &nonce(writes), &aad, request.to_vec())].concat();
            writes += 1;
            client.write_all(&frame).await.unwrap();
            let mut header = [0u8; 2];
            client.read_exact(&mut header).await.unwrap();
            let mut sealed = vec![0u8; usize::from(u16::from_le_bytes(header)) + 16];
            client.read_exact(&mut sealed).await.unwrap();
            reads += 1;
            String::from_utf8(open(&from_accessory, &nonce(reads - 1), &header, &sealed).unwrap()).unwrap()
        };

        let reply = exchange(b"GET /characteristics?id=2.9 HTTP/1.1\r\nHost: x\r\n\r\n").await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(reply.ends_with(r#"{"characteristics":[{"aid":2,"iid":9,"value":100}]}"#), "{reply}");

        // A non-object body is a 400, not a crash; the session carries on.
        let reply = exchange(b"PUT /characteristics HTTP/1.1\r\nContent-Length: 2\r\n\r\n[]").await;
        assert!(reply.starts_with("HTTP/1.1 400"), "{reply}");
        let reply = exchange(b"GET /characteristics?id=2.9 HTTP/1.1\r\n\r\n").await;
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
    }

    /// A `Content-Length` near `usize::MAX` used to wrap past the size cap and
    /// panic on the body slice, before any authentication.
    #[tokio::test]
    async fn a_huge_content_length_closes_the_connection_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let hap = Hap::new(HapState::generate(), dir.path().join("hap.json"), blinds);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let conn = Conn::new(listener.accept().await.unwrap().0, None);
        let server = tokio::spawn(async move { conn.run(&hap).await });
        let request = format!("POST /pair-setup HTTP/1.1\r\nContent-Length: {}\r\n\r\nx", usize::MAX);
        client.write_all(request.as_bytes()).await.unwrap();
        let error = server.await.expect("connection task must not panic").unwrap_err();
        assert!(error.to_string().contains("request too large"), "{error:#}");
    }

    fn hap(dir: &tempfile::TempDir, state: HapState) -> Hap {
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        Hap::new(state, dir.path().join("hap.json"), blinds)
    }

    #[test]
    fn only_the_first_and_last_pairing_change_the_advertisement() {
        let dir = tempfile::tempdir().unwrap();
        let hap = hap(&dir, HapState::generate());
        let mut paired = hap.paired.subscribe();
        let mut edit = |change: &dyn Fn(&mut HapState)| {
            let edited = |s: &mut HapState| {
                change(s);
                (Vec::new(), true)
            };
            hap.transact(edited, Vec::new).unwrap();
            let changed = paired.has_changed().unwrap();
            (changed, *paired.borrow_and_update())
        };
        let add = |id: &'static str| {
            move |s: &mut HapState| {
                s.paired_controllers.push(state::Pairing { identifier: id.into(), public_key: [0; 32], admin: true });
            }
        };
        assert_eq!(edit(&add("a")), (true, true));
        assert_eq!(edit(&add("b")), (false, true));
        assert_eq!(edit(&|s| s.paired_controllers.clear()), (true, false));
    }

    #[tokio::test]
    async fn unverified_connections_are_capped_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, Arc::new(hap(&dir, HapState::generate()))));
        let started = tokio::time::Instant::now();
        let mut held = Vec::new();
        for _ in 0..MAX_UNVERIFIED {
            held.push(TcpStream::connect(addr).await.unwrap());
        }
        let mut extra = TcpStream::connect(addr).await.unwrap();
        assert_eq!(extra.read(&mut [0; 1]).await.unwrap(), 0);
        // From here the clock jumps to the next timer whenever all is idle.
        tokio::time::pause();
        assert!(started.elapsed() < UNVERIFIED_LIFETIME);
        for client in &mut held {
            assert_eq!(client.read(&mut [0; 1]).await.unwrap(), 0);
        }
        assert!(started.elapsed() >= UNVERIFIED_LIFETIME);

        tokio::time::resume();
        // The expired connections gave their slots back.
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(b"GET /accessories HTTP/1.1\r\n\r\n").await.unwrap();
        let mut reply = [0; 12];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"HTTP/1.1 401");
    }
}

//! HAP-over-TCP: a minimal HTTP/1.1 server whose connections switch to
//! ChaCha20-Poly1305 framing after pair-verify, and push `EVENT/1.0` messages.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use super::pairing::{self, hkdf, nonce, open, seal, Setup, Verified, Verify};
use super::state::{self, HapState, PORT};
use crate::blinds::Blinds;

/// Largest plaintext per encrypted frame, and the cap on a buffered request.
const FRAME: usize = 1024;
const MAX_REQUEST: usize = 16 * FRAME;

struct Hap {
    state: Mutex<HapState>,
    path: PathBuf,
    blinds: Arc<Blinds>,
}

impl Hap {
    fn state(&self) -> Result<MutexGuard<'_, HapState>> {
        self.state.lock().map_err(|_| anyhow::anyhow!("HAP state mutex poisoned"))
    }
}

/// Load the identity, advertise it, and serve HAP in the background. Keep the
/// returned daemon alive for as long as HomeKit should stay visible.
pub fn start(blinds: Arc<Blinds>) -> Result<mdns_sd::ServiceDaemon> {
    let path = state::path();
    let state = HapState::load_or_init(&path)?;
    tracing::info!(code = state.display_code(), uri = state.setup_uri(), paired = state.paired(), "HomeKit");
    let daemon = state::advertise(&state)?;
    let hap = Arc::new(Hap { state: Mutex::new(state), path, blinds });
    tokio::spawn(async move {
        if let Err(e) = serve(hap).await {
            tracing::error!("HAP server stopped: {e:#}");
        }
    });
    Ok(daemon)
}

async fn serve(hap: Arc<Hap>) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", PORT)).await?;
    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let hap = Arc::clone(&hap);
        tokio::spawn(async move {
            if let Err(e) = Conn::new(stream).run(&hap).await {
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
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
            session: None,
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
        loop {
            tokio::select! {
                read = self.stream.read(&mut buf) => {
                    let n = read?;
                    if n == 0 {
                        return Ok(());
                    }
                    self.ingest(&buf[..n])?;
                    while let Some(request) = self.next_request()? {
                        tracing::debug!(method = request.method, path = request.path, "HAP request");
                        match self.handle(hap, request).await? {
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
                    if self.session.is_some() {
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

    async fn handle(&mut self, hap: &Hap, request: Request) -> Result<Reply> {
        let (path, query) = request.path.split_once('?').unwrap_or((&request.path, ""));
        if self.session.is_none() && !matches!(path, "/pair-setup" | "/pair-verify") {
            return Ok(Reply::Send(response("401 Unauthorized", "text/plain", b"")));
        }
        let reply = match (request.method.as_str(), path) {
            ("POST", "/pair-setup") => {
                let mut state = hap.state()?;
                let (mut body, must_persist) = pairing::setup(&mut self.setup, &request.body, &mut state);
                if let Err(e) = state.save(&hap.path) {
                    tracing::error!("saving pair-setup state: {e:#}");
                    if must_persist {
                        body = pairing::error(6, pairing::Fail::Unknown);
                    }
                }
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
                let mut state = hap.state()?;
                let (mut body, changed) = pairing::pairings(&request.body, caller, &mut state);
                if changed {
                    if let Err(e) = state.save(&hap.path) {
                        tracing::error!("saving pairings: {e:#}");
                        body = pairing::error(2, pairing::Fail::Unknown);
                    }
                }
                tlv8(&body)
            }
            ("GET", "/accessories") => json(&super::accessories(&hap.blinds.snapshot())),
            ("GET", "/characteristics") => {
                let ids = form_urlencoded::parse(query.as_bytes()).find(|(k, _)| k == "id").map(|(_, v)| v);
                json(&super::read(&ids.unwrap_or_default(), &hap.blinds.snapshot()))
            }
            ("PUT", "/characteristics") => {
                let writes = serde_json::from_slice::<Value>(&request.body)
                    .ok()
                    .and_then(|mut v| serde_json::from_value(v["characteristics"].take()).ok());
                let Some(writes) = writes else {
                    return Ok(Reply::Send(response("400 Bad Request", "text/plain", b"")));
                };
                match super::write(writes, &mut self.subscriptions, &hap.blinds).await {
                    Ok(None) => response("204 No Content", "application/hap+json", b""),
                    Ok(Some(body)) => response("207 Multi-Status", "application/hap+json", body.to_string().as_bytes()),
                    Err(e) => {
                        tracing::warn!("HomeKit write failed: {e:#}");
                        response("400 Bad Request", "text/plain", b"")
                    }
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
            let Some(frame) = self.sealed.get(2..2 + len + 16) else { break };
            let plain = open(&session.read_key, &nonce(session.reads), &[lo, hi], frame).context("decrypting frame")?;
            session.reads += 1;
            self.plain.extend_from_slice(&plain);
            self.sealed.drain(..2 + len + 16);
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
        if head + length > MAX_REQUEST {
            bail!("request too large");
        }
        if self.plain.len() < head + length {
            return Ok(None);
        }
        let request = Request {
            method: parsed.method.unwrap_or_default().to_owned(),
            path: parsed.path.unwrap_or_default().to_owned(),
            body: self.plain[head..head + length].to_vec(),
        };
        self.plain.drain(..head + length);
        Ok(Some(request))
    }

    async fn send(&mut self, message: Vec<u8>) -> Result<()> {
        let bytes = match &mut self.session {
            None => message,
            Some(session) => {
                let mut out = Vec::with_capacity(message.len() + 18 * message.len().div_ceil(FRAME));
                for chunk in message.chunks(FRAME) {
                    let aad = (chunk.len() as u16).to_le_bytes();
                    out.extend_from_slice(&aad);
                    out.extend(seal(&session.write_key, &nonce(session.writes), &aad, chunk.to_vec()));
                    session.writes += 1;
                }
                out
            }
        };
        Ok(self.stream.write_all(&bytes).await?)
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
        let hap = Hap { state: Mutex::new(HapState::generate()), path: dir.path().join("hap.json"), blinds };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let mut conn = Conn::new(listener.accept().await.unwrap().0);
        let shared = [7u8; 32];
        conn.encrypt(&shared, "phone".into()).unwrap();
        tokio::spawn(async move { conn.run(&hap).await });

        let to_accessory = hkdf(&shared, b"Control-Salt", b"Control-Write-Encryption-Key");
        let from_accessory = hkdf(&shared, b"Control-Salt", b"Control-Read-Encryption-Key");
        let request = b"GET /characteristics?id=2.9 HTTP/1.1\r\nHost: x\r\n\r\n";
        let aad = (request.len() as u16).to_le_bytes();
        let frame = [&aad[..], &seal(&to_accessory, &nonce(0), &aad, request.to_vec())].concat();
        client.write_all(&frame).await.unwrap();

        let mut header = [0u8; 2];
        client.read_exact(&mut header).await.unwrap();
        let mut sealed = vec![0u8; usize::from(u16::from_le_bytes(header)) + 16];
        client.read_exact(&mut sealed).await.unwrap();
        let reply = String::from_utf8(open(&from_accessory, &nonce(0), &header, &sealed).unwrap()).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(reply.ends_with(r#"{"characteristics":[{"aid":2,"iid":9,"value":100}]}"#), "{reply}");
    }
}

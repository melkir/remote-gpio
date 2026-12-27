//! HTTP API on `127.0.0.1:5002`: `POST /command`, `GET /events` (SSE),
//! `GET /health`, `GET /ws`, `GET /channel`, and the embedded PWA.

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, Stream, StreamExt};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

use crate::blinds::{Blinds, Snapshot};
use crate::model::{Blind, Channel, Request};

pub const ADDR: (&str, u16) = ("127.0.0.1", 5002);

fn router(blinds: Arc<Blinds>) -> Router {
    Router::new()
        .route("/channel", get(|State(b): State<Arc<Blinds>>| async move { b.snapshot().selected.as_str() }))
        .route("/health", get(health))
        .route("/events", get(events))
        .route("/command", post(command))
        .route("/ws", get(upgrade))
        .fallback(assets)
        .with_state(blinds)
}

pub async fn serve(blinds: Arc<Blinds>) -> Result<()> {
    let app = router(blinds);
    let listener = tokio::net::TcpListener::bind(ADDR).await?;
    tracing::info!("listening on http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, app).await?)
}

/// A passive read: never wait for the operation lock or transmit a probe.
async fn health(State(blinds): State<Arc<Blinds>>) -> impl IntoResponse {
    let h = blinds.snapshot().health;
    let ready = !h.draining && !h.storage_error && h.last_send_ok != Some(false);
    let uncertain: Vec<_> = Blind::EVERY.into_iter().filter(|b| h.uncertain[b.index()]).map(Blind::channel).collect();
    let status = if ready { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(serde_json::json!({
            "ready": ready, "draining": h.draining, "storage_error": h.storage_error,
            "last_send_ok": h.last_send_ok, "send_failures": h.send_failures, "uncertain": uncertain,
        })),
    )
}

async fn run(blinds: &Arc<Blinds>, request: Request) -> Result<(), String> {
    tracing::info!(?request, "command");
    blinds.handle(request).await.map_err(|e| {
        tracing::error!("command failed: {e:#}");
        format!("{e:#}")
    })
}

/// 200 on success, 500 when the radio fails. Malformed bodies never get here:
/// the `Json` extractor rejects them with 4xx.
async fn command(State(blinds): State<Arc<Blinds>>, Json(request): Json<Request>) -> Response {
    match run(&blinds, request).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// The selected channel now and on every change.
fn selections(mut rx: watch::Receiver<Snapshot>) -> impl Stream<Item = Channel> {
    let first = rx.borrow_and_update().selected;
    futures_util::stream::once(async move { first }).chain(futures_util::stream::unfold(
        (rx, first),
        |(mut rx, mut last)| async move {
            loop {
                rx.changed().await.ok()?;
                let selected = rx.borrow_and_update().selected;
                if selected != last {
                    last = selected;
                    return Some((selected, (rx, last)));
                }
            }
        },
    ))
}

async fn events(State(blinds): State<Arc<Blinds>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let stream = selections(blinds.subscribe()).map(|c| Ok(Event::default().event("selection").data(c.as_str())));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Browsers let any website open a WebSocket here with the user's cookies, and
/// say which one in `Origin`. Other clients send none.
fn same_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else { return true };
    let host = origin.to_str().ok().and_then(|o| o.split_once("://")).map(|(_, host)| host.as_bytes());
    host.is_some_and(|o| headers.get(header::HOST).is_some_and(|h| o.eq_ignore_ascii_case(h.as_bytes())))
}

async fn upgrade(State(blinds): State<Arc<Blinds>>, headers: HeaderMap, ws: WebSocketUpgrade) -> Response {
    if !same_origin(&headers) {
        tracing::warn!(origin = ?headers.get(header::ORIGIN), host = ?headers.get(header::HOST), "refused cross-site WebSocket");
        return StatusCode::FORBIDDEN.into_response();
    }
    ws.on_upgrade(|s| socket(s, blinds))
}

/// Bidirectional API for non-browser clients: pushes the selection as text,
/// accepts the `POST /command` JSON as text frames.
async fn socket(socket: WebSocket, blinds: Arc<Blinds>) {
    let (mut tx, rx) = socket.split();
    let mut updates = Box::pin(selections(blinds.subscribe()));
    let (errors, mut notifications) = tokio::sync::mpsc::channel(8);
    // A slow reader must not block subsequent commands, especially Stop.
    let receive = receive_commands(rx, blinds, errors);
    let transmit = async move {
        let mut ping = tokio::time::interval(Duration::from_secs(30));
        loop {
            let message = tokio::select! {
                Some(channel) = updates.next() => Message::Text(channel.as_str().into()),
                _ = ping.tick() => Message::Ping(axum::body::Bytes::new()),
                error = notifications.recv() => match error {
                    Some(error) => Message::Text(serde_json::json!({ "error": error }).to_string().into()),
                    None => return,
                },
            };
            if tx.send(message).await.is_err() {
                return;
            }
        }
    };
    tokio::pin!(receive);
    tokio::select! {
        () = &mut receive => {},
        () = transmit => receive.await,
    }
}

async fn receive_commands(
    mut rx: impl Stream<Item = Result<Message, axum::Error>> + Unpin,
    blinds: Arc<Blinds>,
    errors: tokio::sync::mpsc::Sender<String>,
) {
    while let Some(Ok(message)) = rx.next().await {
        let Message::Text(text) = message else { continue };
        let result = match serde_json::from_str::<Request>(&text) {
            Ok(request) => run(&blinds, request).await,
            Err(e) => Err(format!("invalid command: {e}")),
        };
        if let Err(error) = result {
            if errors.try_send(error).is_err() {
                tracing::warn!("dropping WebSocket error notification");
            }
        }
    }
}

#[derive(rust_embed::Embed)]
#[folder = "app/dist/"]
#[allow_missing = true]
struct Assets;

/// Release builds embed `app/dist`; in debug builds use the Vite dev server
/// (port 5173), which proxies the API here. Names under `assets/` carry a
/// content hash, so they cache forever and a stale one is a 404, not the page.
async fn assets(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let file = Assets::get(if path.is_empty() { "index.html" } else { path });
    let hashed = path.starts_with("assets/");
    if hashed && file.is_none() {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")]).into_response();
    }
    let cache = if hashed { "public, max-age=31536000, immutable" } else { "no-cache" };
    match file.or_else(|| Assets::get("index.html")) {
        Some(file) => ([(header::CONTENT_TYPE, file.metadata.mimetype()), (header::CACHE_CONTROL, cache)], file.data)
            .into_response(),
        None => (StatusCode::NOT_FOUND, "no frontend embedded; run `bun --cwd=app run dev`").into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Timing;
    use crate::model::{Blind, Percent};
    use crate::rts::Transmitter;
    use tokio_tungstenite::{connect_async, tungstenite::Message as Frame};

    #[tokio::test]
    async fn health_is_passive_and_tracks_transmission_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let b = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let probe = || async {
            let response = health(State(Arc::clone(&b))).await.into_response();
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
            (status, serde_json::from_slice::<serde_json::Value>(&bytes).unwrap())
        };
        let (status, initial) = probe().await;
        assert_eq!(status, StatusCode::OK);
        assert!(initial["last_send_ok"].is_null());

        // Prevent the fake transmitter from reserving its first rolling code.
        let tmp = dir.path().join("rts.tmp");
        std::fs::create_dir(&tmp).unwrap();
        let request = Request::Down { channel: Some(Channel::L1) };
        assert!(b.handle(request).await.is_err());
        let (status, failed) = probe().await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(failed["last_send_ok"], false);
        assert_eq!(failed["uncertain"], serde_json::json!([]));
        std::fs::remove_dir(tmp).unwrap();
        b.handle(Request::Stop { channel: Some(Channel::L1) }).await.unwrap();
        let (status, recovered) = probe().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(recovered["send_failures"], 1);
        assert_eq!(recovered["last_send_ok"], true);
        assert!(b.finish_moves(Duration::from_secs(1)).await);
        assert_eq!(probe().await.0, StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn websocket_refuses_other_websites() {
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error};
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router(blinds)).await.unwrap() });
        let connect = |origin: String| async move {
            let mut request = format!("ws://{addr}/ws").into_client_request().unwrap();
            request.headers_mut().insert(header::ORIGIN, origin.parse().unwrap());
            connect_async(request).await
        };
        assert!(connect(format!("http://{addr}")).await.is_ok());
        for origin in ["https://evil.example".to_owned(), format!("http://{addr}.evil.example"), "null".to_owned()] {
            let Err(Error::Http(response)) = connect(origin).await else { panic!("accepted") };
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        server.abort();
    }

    #[tokio::test]
    async fn a_stale_hashed_asset_is_not_answered_with_the_page() {
        let response = assets(Uri::from_static("/assets/index-old.js")).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn websocket_applies_commands_in_order_before_reporting_errors() {
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let blinds = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let app = router(Arc::clone(&blinds));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (mut ws, _) = connect_async(url).await.unwrap();
        for command in [
            r#"{"command":"select","channel":"L2"}"#,
            r#"{"command":"down"}"#,
            r#"{"command":"select","channel":"L3"}"#,
            "invalid",
        ] {
            ws.feed(Frame::text(command)).await.unwrap();
        }
        ws.flush().await.unwrap();
        // Selection notifications can be coalesced. The error is a barrier
        // for all preceding commands on this socket.
        let received_error = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(frame) = ws.next().await {
                if let Frame::Text(text) = frame.unwrap() {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                        return json["error"].is_string();
                    }
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(received_error);
        let state = blinds.snapshot();
        assert_eq!(state.selected, Channel::L3);
        assert_eq!(state.blind(Blind::B2).target, Percent::CLOSED);
        assert_eq!(state.blind(Blind::B1).target, Percent::OPEN);
        assert_eq!(state.blind(Blind::B3).target, Percent::OPEN);
        server.abort();
    }
    #[tokio::test]
    async fn unread_errors_do_not_block_stop() {
        let dir = tempfile::tempdir().unwrap();
        let radio = Transmitter::open_fake(dir.path().join("rts.json")).unwrap();
        let b = Blinds::new(radio, [Timing::default(); 4], dir.path().join("positions.json"));
        let (errors, replies) = tokio::sync::mpsc::channel(1);
        let frames =
            [r#"{"command":"down"}"#, "bad", "bad", r#"{"command":"stop"}"#].map(|text| Ok(Message::Text(text.into())));
        tokio::time::timeout(
            Duration::from_secs(2),
            receive_commands(futures_util::stream::iter(frames), Arc::clone(&b), errors),
        )
        .await
        .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(b.snapshot().blind(Blind::B1).state(), 2);
    }
}

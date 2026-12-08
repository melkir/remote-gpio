//! HTTP API on `127.0.0.1:5002`: `POST /command`, `GET /events` (SSE),
//! `GET /ws`, `GET /channel`, and the embedded PWA.

use anyhow::Result;
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{header, StatusCode, Uri};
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
use crate::model::{Channel, Request};

pub const ADDR: (&str, u16) = ("127.0.0.1", 5002);

pub async fn serve(blinds: Arc<Blinds>) -> Result<()> {
    let app = Router::new()
        .route("/channel", get(|State(b): State<Arc<Blinds>>| async move { b.snapshot().selected.as_str() }))
        .route("/events", get(events))
        .route("/command", post(command))
        .route(
            "/ws",
            get(|ws: WebSocketUpgrade, State(b): State<Arc<Blinds>>| async move { ws.on_upgrade(|s| socket(s, b)) }),
        )
        .fallback(assets)
        .with_state(blinds);
    let listener = tokio::net::TcpListener::bind(ADDR).await?;
    tracing::info!("listening on http://{}", listener.local_addr()?);
    Ok(axum::serve(listener, app).await?)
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

/// Bidirectional API for non-browser clients: pushes the selection as text,
/// accepts the `POST /command` JSON as text frames.
async fn socket(socket: WebSocket, blinds: Arc<Blinds>) {
    let (mut tx, mut rx) = socket.split();
    let mut updates = Box::pin(selections(blinds.subscribe()));
    let mut ping = tokio::time::interval(Duration::from_secs(30));
    loop {
        let sent = tokio::select! {
            Some(channel) = updates.next() => tx.send(Message::Text(channel.as_str().into())).await,
            _ = ping.tick() => tx.send(Message::Ping(axum::body::Bytes::new())).await,
            message = rx.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    match serde_json::from_str::<Request>(&text) {
                        Ok(request) => {
                            let blinds = Arc::clone(&blinds);
                            tokio::spawn(async move { run(&blinds, request).await });
                        }
                        Err(e) => tracing::warn!("invalid WebSocket command: {e}"),
                    }
                    Ok(())
                }
                Some(Ok(_)) => Ok(()),
                Some(Err(_)) | None => return,
            },
        };
        if sent.is_err() {
            return;
        }
    }
}

#[derive(rust_embed::Embed)]
#[folder = "app/dist/"]
#[allow_missing = true]
struct Assets;

/// Release builds embed `app/dist`; in debug builds use the Vite dev server
/// (port 5173), which proxies the API here.
async fn assets(uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');
    let file = Assets::get(if path.is_empty() { "index.html" } else { path });
    match file.or_else(|| Assets::get("index.html")) {
        Some(file) => ([(header::CONTENT_TYPE, file.metadata.mimetype().to_owned())], file.data).into_response(),
        None => (StatusCode::NOT_FOUND, "no frontend embedded; run `bun --cwd=app run dev`").into_response(),
    }
}

//! The long-running daemon: MCP over HTTP for any number of clients sharing
//! one bench, and a read-only live view of that bench for a browser.
//!
//! | Path          | What                                                    |
//! |---------------|---------------------------------------------------------|
//! | `/mcp`        | MCP, streamable HTTP transport                          |
//! | `/`           | the live view (one self-contained page)                 |
//! | `/api/state`  | connected devices and server facts, as JSON             |
//! | `/api/events` | recent and live events, as server-sent events           |
//! | `/healthz`    | `ok`, for supervisors; needs no token                   |
//!
//! Everything a browser can reach here only reads. Instruments are driven
//! through MCP alone, where the safety policy applies.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::stream::{self, Stream};
use hwmcp_session::{Event, SessionManager};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;

use crate::mcp;

const PAGE: &str = include_str!("../assets/live.html");

/// Headers that proxies and tunnels add: their presence means the request did not start on this machine.
const FORWARDED: [&str; 6] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
];

struct Shared {
    manager: Arc<SessionManager>,
    token: Option<String>,
    /// Listening on a loopback address only: then, unless a token is set, requests must also be
    /// addressed to one.
    loopback: bool,
    /// The MCP address clients on this machine use, for the setup instructions.
    mcp_url: String,
    started: Instant,
}

/// Serve until interrupted.
pub async fn run(
    manager: Arc<SessionManager>,
    data_dir: PathBuf,
    bench: Arc<tokio::sync::Mutex<crate::bench::Bench>>,
    listen: SocketAddr,
    token: Option<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let token = token.filter(|t| !t.is_empty());
    let loopback = listen.ip().is_loopback();
    if !loopback && token.is_none() {
        return Err(format!(
            "listening on {listen} would let anyone who can reach this machine drive the instruments; \
             set --token (or HARDWARE_MCP_TOKEN), or listen on 127.0.0.1"
        )
        .into());
    }
    if let Some(token) = &token {
        if token.len() < 16 {
            return Err("the token must be at least 16 characters".into());
        }
    }
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .map_err(|e| format!("cannot listen on {listen}: {e}"))?;
    let address = listener.local_addr()?;
    // A daemon on every interface is reached from this machine through loopback.
    let reachable = if address.ip().is_unspecified() {
        SocketAddr::new(std::net::Ipv4Addr::LOCALHOST.into(), address.port())
    } else {
        address
    };
    let app = router(
        manager,
        data_dir,
        bench,
        token.clone(),
        loopback,
        format!("http://{reachable}/mcp"),
    );
    // Tests and supervisors read this line to learn the port.
    eprintln!("hardware-mcp: listening on http://{address}");
    eprintln!("hardware-mcp: MCP endpoint http://{address}/mcp, live view http://{address}/");
    if token.is_some() {
        eprintln!(
            "hardware-mcp: a token is required (Authorization: Bearer ..., or ?token=... for the live view)"
        );
    }
    tokio::select! {
        served = axum::serve(listener, app) => served?,
        () = interrupted() => eprintln!("hardware-mcp: shutting down"),
    }
    Ok(())
}

async fn interrupted() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut terminate) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = terminate.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn router(
    manager: Arc<SessionManager>,
    data_dir: PathBuf,
    bench: Arc<tokio::sync::Mutex<crate::bench::Bench>>,
    token: Option<String>,
    loopback: bool,
    mcp_url: String,
) -> Router {
    let has_token = token.is_some();
    let shared = Arc::new(Shared {
        manager: Arc::clone(&manager),
        token,
        loopback,
        mcp_url,
        started: Instant::now(),
    });
    // The guard below checks the Host header for every route. With a token, the token is what
    // keeps strangers out, and the host name is whatever the network or a tunnel calls this machine.
    let mut config = StreamableHttpServerConfig::default();
    if !loopback || has_token {
        config = config.disable_allowed_hosts();
    }
    // One prototype, cloned per client session, so saved files are numbered together.
    let prototype = mcp::Server::new(manager, data_dir, bench);
    let mcp = StreamableHttpService::new(
        move || Ok(prototype.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    Router::new()
        .route("/", get(page))
        .route("/api/state", get(state))
        .route("/api/events", get(events))
        .route("/api/clients", get(clients))
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(Arc::clone(&shared), guard))
        .route("/healthz", get(|| async { "ok\n" }))
        .with_state(shared)
}

/// Refuse requests that a web page in the user's browser could be tricked
/// into making, and requests without the token when one is set.
async fn guard(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let host = headers.get(HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    if shared.token.is_none() {
        // Without a token, being on this machine is the only credential there is.
        if shared.loopback && !is_loopback_host(host) {
            // A page on another site that resolves its own name to 127.0.0.1 (DNS rebinding),
            // or a tunnel passing the outside world in.
            return refuse(
                StatusCode::FORBIDDEN,
                "without a token this server only answers to localhost, 127.0.0.1 or [::1]; to reach it through a tunnel or proxy, start it with --token",
            );
        }
        // A tunnel that rewrites the Host header would otherwise let anyone on the internet in.
        if FORWARDED.iter().any(|name| headers.contains_key(*name)) {
            return refuse(
                StatusCode::FORBIDDEN,
                "this request came through a proxy or tunnel; start the server with --token before exposing it",
            );
        }
    }
    if let Some(origin) = headers.get(ORIGIN) {
        // Browsers send Origin on cross-site requests; MCP clients send none.
        let same = origin
            .to_str()
            .ok()
            .and_then(|o| o.strip_prefix("http://").or_else(|| o.strip_prefix("https://")))
            .is_some_and(|o| !host.is_empty() && o.eq_ignore_ascii_case(host));
        if !same {
            return refuse(
                StatusCode::FORBIDDEN,
                "requests from other web origins are refused",
            );
        }
    }
    if let Some(expected) = &shared.token {
        let bearer = headers
            .get(AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
            .map(str::to_string);
        // EventSource cannot set headers, so the live view passes the token in the URL.
        let query = request.uri().query().and_then(|q| {
            q.split('&')
                .find_map(|pair| pair.strip_prefix("token="))
                .map(str::to_string)
        });
        let given = bearer.or(query).unwrap_or_default();
        if !same_bytes(given.as_bytes(), expected.as_bytes()) {
            let mut response = refuse(StatusCode::UNAUTHORIZED, "a valid token is required");
            response
                .headers_mut()
                .insert(WWW_AUTHENTICATE, "Bearer".parse().expect("static header"));
            return response;
        }
    }
    next.run(request).await
}

fn refuse(status: StatusCode, why: &str) -> Response {
    (status, Json(json!({ "error": why }))).into_response()
}

/// Whether a Host header names this machine's loopback interface.
fn is_loopback_host(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => host.rsplit_once(':').map_or(host, |(name, _port)| name),
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
}

/// Compare without stopping at the first difference, so timing does not leak the token.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn page() -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
        ],
        PAGE,
    )
}

async fn state(State(shared): State<Arc<Shared>>) -> Json<Value> {
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": shared.started.elapsed().as_secs(),
        "drivers": shared.manager.registry().drivers().len(),
        "plugins": shared.manager.plugins(),
        "devices": shared.manager.devices().await,
    }))
}

/// How to connect each AI client to this daemon: the same instructions `hardware-mcp setup` prints.
async fn clients(State(shared): State<Arc<Shared>>) -> Json<Value> {
    let setup = crate::clients::Setup::here(Some(shared.mcp_url.clone()));
    Json(json!({
        "mcp_url": shared.mcp_url,
        "token_required": shared.token.is_some(),
        "checked": crate::clients::CHECKED,
        "clients": crate::clients::cards(&setup),
    }))
}

/// Recent events first (only those after `Last-Event-ID` when the browser
/// reconnects), then live ones. A viewer that fell behind gets a `lagged`
/// event and should reload the state.
async fn events(
    State(shared): State<Arc<Shared>>,
    headers: HeaderMap,
) -> Sse<impl Stream<Item = Result<SseEvent, Infallible>>> {
    let seen: Option<u64> = headers
        .get("last-event-id")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.parse().ok());
    let (history, live) = shared.manager.subscribe();
    let backlog: VecDeque<Event> = history
        .into_iter()
        .filter(|e| seen.is_none_or(|seen| e.seq > seen))
        .collect();
    let stream = stream::unfold((backlog, live), |(mut backlog, mut live)| async move {
        let message = match backlog.pop_front() {
            Some(event) => frame(&event),
            None => match live.recv().await {
                Ok(event) => frame(&event),
                Err(RecvError::Lagged(missed)) => {
                    SseEvent::default().event("lagged").data(missed.to_string())
                }
                Err(RecvError::Closed) => return None,
            },
        };
        Some((Ok(message), (backlog, live)))
    });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn frame(event: &Event) -> SseEvent {
    SseEvent::default()
        .id(event.seq.to_string())
        .data(serde_json::to_string(event).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_recognized_with_and_without_a_port() {
        for host in [
            "localhost",
            "localhost:7878",
            "LOCALHOST:1",
            "127.0.0.1:7878",
            "[::1]:7878",
            "[::1]",
        ] {
            assert!(is_loopback_host(host), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "evil.example:7878",
            "127.0.0.1.evil.example",
            "localhost.evil.example:80",
            "192.168.1.5:7878",
            "[::2]:1",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
    }

    #[test]
    fn tokens_compare_by_content_and_length() {
        assert!(same_bytes(b"abc", b"abc"));
        assert!(!same_bytes(b"abc", b"abd"));
        assert!(!same_bytes(b"abc", b"abcd"));
        assert!(!same_bytes(b"", b"a"));
    }
}

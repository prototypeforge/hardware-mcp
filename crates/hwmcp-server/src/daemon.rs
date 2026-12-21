//! The long-running daemon: MCP over HTTP for any number of clients sharing
//! one bench, and a read-only live view of that bench for a browser.
//!
//! | Path          | What                                                    |
//! |---------------|---------------------------------------------------------|
//! | `/mcp`        | MCP, streamable HTTP transport                          |
//! | `/`           | the live view (one self-contained page)                 |
//! | `/api/state`  | connected devices and server facts, as JSON             |
//! | `/api/events` | recent and live events, as server-sent events           |
//! | `/bench`      | the virtual bench; see [`crate::board`]                 |
//! | `/healthz`    | `ok`, for supervisors; needs no token                   |
//!
//! Nothing a browser can reach here sets anything on an instrument. The virtual
//! bench reads the values drivers mark `dashboard`, and saves its own layout.
//! Instruments are driven through MCP alone, where the safety policy applies.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::extract::DefaultBodyLimit;
use axum::extract::{Request, State};
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE,
};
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
const BENCH_PAGE: &str = include_str!("../assets/bench.html");

/// Headers that proxies and tunnels add: their presence means the request did not start on this machine.
const FORWARDED: [&str; 16] = [
    "forwarded",
    "via",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-forwarded-port",
    "x-forwarded-server",
    "x-original-forwarded-for",
    "x-original-host",
    "x-real-ip",
    "x-client-ip",
    "true-client-ip",
    "cf-connecting-ip",
    "fastly-client-ip",
    "fly-client-ip",
    "x-envoy-external-address",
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
    /// Tells this run of the server from the one before it in event ids.
    run: u64,
}

/// Serve until interrupted.
pub async fn run(
    manager: Arc<SessionManager>,
    data_dir: crate::store::Saved,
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
    // The canvas of the virtual bench is kept next to the saved devices.
    let config_dir = bench
        .lock()
        .await
        .path()
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    let app = router(
        Arc::clone(&manager),
        data_dir,
        bench,
        config_dir,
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
    close_devices(&manager).await;
    Ok(())
}

/// Disconnect everything before the process exits, and say what may still be on.
pub async fn close_devices(manager: &SessionManager) {
    for (alias, e) in manager.disconnect_all().await {
        eprintln!("hardware-mcp: {alias}: {e}");
    }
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
    data_dir: crate::store::Saved,
    bench: Arc<tokio::sync::Mutex<crate::bench::Bench>>,
    config_dir: std::path::PathBuf,
    token: Option<String>,
    loopback: bool,
    mcp_url: String,
) -> Router {
    let board = Arc::new(crate::board::Board::new(Arc::clone(&manager), config_dir));
    let board = Router::new()
        .route("/api/bench/values", get(crate::board::values))
        .route("/api/bench/read", get(crate::board::read))
        .route(
            "/api/bench/layout",
            get(crate::board::layout)
                .put(crate::board::save)
                .layer(DefaultBodyLimit::max(crate::board::MAX_LAYOUT_BYTES)),
        )
        .with_state(board);
    let shared = Arc::new(Shared {
        manager: Arc::clone(&manager),
        token,
        loopback,
        mcp_url,
        started: Instant::now(),
        run: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64),
    });
    // The guard below checks the Host header for every route, MCP included: any loopback
    // address without a token, anything with one. The MCP service's own list would only
    // know localhost and 127.0.0.1 and refuse a daemon listening on another loopback address.
    let config = StreamableHttpServerConfig::default().disable_allowed_hosts();
    // One prototype, cloned per client session, so saved files are numbered together.
    let prototype = mcp::Server::new(manager, data_dir, bench);
    let mcp = StreamableHttpService::new(
        move || Ok(prototype.clone()),
        Arc::new(LocalSessionManager::default()),
        config,
    );
    Router::new()
        .route("/", get(page))
        .route("/bench", get(bench_page))
        .merge(board)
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
                .map(percent_decoded)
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
    let mut response = next.run(request).await;
    // Whatever is served stays what it says it is, is not framed by another page, and the
    // address (which may carry the token) is not passed on to pages it links to.
    for (name, value) in [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
    ] {
        response
            .headers_mut()
            .insert(name, value.parse().expect("static header"));
    }
    response
}

/// A query value as the client meant it: browsers and HTTP libraries write
/// characters such as `+`, `/` and `=` in a token as `%2B`, `%2F`, `%3D`.
fn percent_decoded(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = |i: usize| bytes.get(i).and_then(|b| (*b as char).to_digit(16));
        match (bytes[at], hex(at + 1), hex(at + 2)) {
            (b'%', Some(high), Some(low)) => {
                out.push((high * 16 + low) as u8);
                at += 3;
            }
            (other, _, _) => {
                out.push(other);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
    // Any address in 127.0.0.0/8 is this machine: the daemon may listen on one of them.
    name.eq_ignore_ascii_case("localhost")
        || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Compare without stopping at the first difference, so timing does not leak the token.
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn page() -> impl IntoResponse {
    served(PAGE)
}

async fn bench_page() -> impl IntoResponse {
    served(BENCH_PAGE)
}

fn served(page: &'static str) -> impl IntoResponse {
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "no-store"),
            // The page is one file: its own script and styles, and requests to this server only.
            (
                CONTENT_SECURITY_POLICY,
                "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; \
                 connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
                 frame-ancestors 'none'",
            ),
        ],
        page,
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
    // A browser that reconnects says what it saw last. After a restart that id belongs to
    // the run before, whose numbers mean nothing now: then everything is sent.
    let run = shared.run;
    let seen: Option<u64> = headers
        .get("last-event-id")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split_once('-'))
        .filter(|(of_run, _)| of_run.parse() == Ok(run))
        .and_then(|(_, seq)| seq.parse().ok());
    let (history, live) = shared.manager.subscribe();
    let backlog: VecDeque<Event> = history
        .into_iter()
        .filter(|e| seen.is_none_or(|seen| e.seq > seen))
        .collect();
    let stream = stream::unfold((backlog, live), move |(mut backlog, mut live)| async move {
        let message = match backlog.pop_front() {
            Some(event) => frame(run, &event),
            None => match live.recv().await {
                Ok(event) => frame(run, &event),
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

fn frame(run: u64, event: &Event) -> SseEvent {
    SseEvent::default()
        .id(format!("{run}-{}", event.seq))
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

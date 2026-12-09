use anyhow::{Context, Result};
use bytes::Bytes;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::{GracefulShutdown, Watcher};
use socket2::{Domain, Protocol, Socket, Type};
use std::convert::Infallible;
use std::future::{self, Future};
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};

use crate::routes::NanoWeb;

#[derive(Clone)]
pub struct ServeConfig {
    pub public_dir: PathBuf,
    pub port: u16,
    pub dev: bool,
    pub spa_mode: bool,
    pub config_prefix: String,
    pub log_requests: bool,
}

struct AppState {
    server: Arc<NanoWeb>,
    config: ServeConfig,
}

/// How long the server waits on a connection.
#[derive(Clone, Copy)]
struct Limits {
    /// For each request's head, counted from when the connection opens or its
    /// previous exchange ends, so it is also how long an idle keep-alive
    /// connection is kept.
    header_read: Duration,
    /// For the responses in progress at shutdown, before their connections
    /// are closed.
    drain: Duration,
}

impl Limits {
    const DEFAULT: Self = Self {
        header_read: Duration::from_secs(30),
        drain: Duration::from_secs(10),
    };
}

/// Serves `config.public_dir` until SIGINT or SIGTERM. Then it stops
/// accepting, closes idle connections and gives responses in progress up to
/// ten seconds to finish, and returns once every connection is closed. A
/// second signal returns at once. Dropping the future stops the server too,
/// without waiting for its connections.
///
/// Each core gets a thread that accepts and serves its own connections on a
/// runtime of its own, so a request never moves between threads, and no
/// thread wakes another to hand it work. The cost is balance: a connection
/// stays on the thread that accepted it, and on Linux the kernel picks that
/// thread by a hash of the connection's addresses and ports. Many short
/// connections spread evenly, but a few long-lived ones, such as a reverse
/// proxy's keep-alive pool, can leave one core busy while the others idle.
pub async fn start_server(config: ServeConfig) -> Result<()> {
    let server = Arc::new(NanoWeb::new());
    server.populate_routes(&config.public_dir, &config.config_prefix)?;
    info!("Routes loaded: {}", server.route_count());

    let addr: SocketAddr = ([0, 0, 0, 0], config.port).into();
    let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let listeners = bind(addr, threads).with_context(|| format!("Failed to listen on {addr}"))?;
    info!(
        "Starting server on http://{} with {threads} threads",
        listeners[0].local_addr()?
    );
    info!("Serving directory: {:?}", config.public_dir);

    let state = Arc::new(AppState { server, config });
    run(
        listeners,
        state,
        Limits::DEFAULT,
        shutdown_signal(),
        shutdown_signal(),
    )
    .await
}

/// Serves on `listeners`, a thread each, until `shutdown` completes, then
/// drains as `start_server` describes, returning at once if `force` completes
/// during the drain.
async fn run(
    listeners: Vec<std::net::TcpListener>,
    state: Arc<AppState>,
    limits: Limits,
    shutdown: impl Future<Output = ()>,
    force: impl Future<Output = ()>,
) -> Result<()> {
    // Dropping `stop` tells every thread to stop accepting and drain. Each
    // thread drops its `done` once its connections are closed.
    let (stop, stopped) = watch::channel(());
    let (done, mut drained) = mpsc::channel::<()>(1);
    for (i, listener) in listeners.into_iter().enumerate() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = {
            let _context = runtime.enter();
            TcpListener::from_std(listener)?
        };
        let state = state.clone();
        let stopped = stopped.clone();
        let done = done.clone();
        std::thread::Builder::new()
            .name(format!("nano-web-{i}"))
            .spawn(move || {
                runtime.block_on(accept(listener, state, limits, stopped));
                // Closes the connections the drain gave up on.
                drop(runtime);
                drop(done);
            })?;
    }
    drop(done);

    shutdown.await;
    info!("Shutdown signal received, finishing responses in progress");
    drop(stop);
    tokio::select! {
        _ = drained.recv() => {}
        () = force => warn!("Second shutdown signal received, closing connections"),
    }
    Ok(())
}

/// A listener per thread, all on one port: the one `addr` names, or with port
/// 0 one the kernel picks. Fails if another server is listening on it.
fn bind(addr: SocketAddr, count: usize) -> Result<Vec<std::net::TcpListener>> {
    let first = socket()?;
    first.bind(&addr.into())?;
    first.listen(8192)?; // Large backlog for high concurrency
    share(first, count)
}

/// On Linux each thread gets a socket of its own in a `SO_REUSEPORT` group
/// with `first`, and the kernel spreads connections across them.
///
/// The kernel lets two sockets share a port only if both set `SO_REUSEPORT`.
/// `first` did not while it was bound and started listening, so a server
/// already on the port made that fail, and it joins the group only now. A
/// second server, whose first socket does the same, finds the port in use
/// rather than quietly taking a share of the connections.
#[cfg(target_os = "linux")]
fn share(first: Socket, count: usize) -> Result<Vec<std::net::TcpListener>> {
    let addr = first.local_addr()?;
    let mut sockets = vec![first];
    if count > 1 {
        sockets[0].set_reuse_port(true)?;
    }
    for _ in 1..count {
        let socket = socket()?;
        socket.set_reuse_port(true)?;
        socket.bind(&addr)?;
        socket.listen(8192)?;
        sockets.push(socket);
    }
    Ok(sockets.into_iter().map(Into::into).collect())
}

/// Elsewhere `SO_REUSEPORT` does not balance connections, so the threads share
/// `first`.
#[cfg(not(target_os = "linux"))]
fn share(first: Socket, count: usize) -> Result<Vec<std::net::TcpListener>> {
    let first = std::net::TcpListener::from(first);
    (0..count).map(|_| Ok(first.try_clone()?)).collect()
}

fn socket() -> Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    // Lets a restarted server bind while its old connections sit in
    // TIME_WAIT. Windows does not need it for that, and there it would let
    // another socket bind the port this one listens on, which is why std
    // leaves it unset there too.
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// Accepts on one listener and serves its connections on this thread until
/// the sender of `stop` is dropped, then drains them.
async fn accept(
    listener: TcpListener,
    state: Arc<AppState>,
    limits: Limits,
    mut stop: watch::Receiver<()>,
) {
    let mut http = http1::Builder::new();
    http.timer(TokioTimer::new())
        .header_read_timeout(limits.header_read)
        .keep_alive(true);
    let connections = GracefulShutdown::new();
    let mut warned: Option<Instant> = None;
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(serve(stream, state.clone(), http.clone(), connections.watcher()));
                }
                Err(e) if gone(&e) => debug!("Accept failed: {e}"),
                // Usually the process is out of file descriptors, and every
                // accept fails until connections close: back off, and warn
                // once a second rather than once an attempt.
                Err(e) => {
                    if warned.is_none_or(|at| at.elapsed() >= Duration::from_secs(1)) {
                        warn!("Accept failed: {e}");
                        warned = Some(Instant::now());
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = stop.changed() => break,
        }
    }
    // Refuse new connections rather than queue ones nobody will accept.
    drop(listener);
    if tokio::time::timeout(limits.drain, connections.shutdown())
        .await
        .is_err()
    {
        warn!("Closing connections still busy after {:?}", limits.drain);
    }
}

/// Whether an accept failed because of the connection it was accepting, which
/// was aborted before it could be or brought a network error with it. The next
/// accept is unaffected.
fn gone(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::Interrupted
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::HostUnreachable
    )
}

async fn serve(stream: TcpStream, state: Arc<AppState>, http: http1::Builder, connection: Watcher) {
    // Send each response as soon as it is written. Under Nagle's algorithm a
    // short segment waits while an earlier one is unacknowledged, and clients
    // delay that ACK by tens of milliseconds, so every pipelined response
    // after the first would wait that long.
    if let Err(e) = stream.set_nodelay(true) {
        debug!("Failed to set TCP_NODELAY: {e}");
    }
    let io = TokioIo::new(stream);

    // No `pipeline_flush`: to batch pipelined responses into one write, which
    // browsers never ask for, it makes hyper copy every body into its write
    // buffer. Without it the body goes to the socket as it is, with `writev`.
    let served = if state.config.dev {
        let service = service_fn(move |req| handle_dev_request(req, state.clone()));
        connection.watch(http.serve_connection(io, service)).await
    } else {
        let service = service_fn(move |req| future::ready(handle_request(req, &state)));
        connection.watch(http.serve_connection(io, service)).await
    };
    if let Err(e) = served {
        debug!("Connection error: {e}");
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }
}

/// Serves a request in `--dev` mode, first reloading the file behind its path
/// if it changed on disk. That reads and compresses the file, so it runs on
/// the blocking pool rather than holding up every other connection on this
/// thread.
async fn handle_dev_request(
    req: Request<Incoming>,
    state: Arc<AppState>,
) -> Result<HyperResponse, Infallible> {
    if matches!(*req.method(), Method::GET | Method::HEAD)
        && let Ok(path) = crate::path::validate_request_path(req.uri().path())
    {
        let reload = state.clone();
        let reloaded = tokio::task::spawn_blocking(move || {
            let config = &reload.config;
            reload
                .server
                .refresh_if_modified(&path, &config.public_dir, &config.config_prefix)
        })
        .await;
        if let Ok(Err(e)) = reloaded {
            debug!("Reloading {} failed: {e}", req.uri().path());
        }
    }
    handle_request(req, &state)
}

type HyperResponse = Response<Full<Bytes>>;

#[allow(clippy::needless_pass_by_value, clippy::unnecessary_wraps)]
fn handle_request(
    req: Request<hyper::body::Incoming>,
    state: &AppState,
) -> Result<HyperResponse, std::convert::Infallible> {
    let is_head = req.method() == Method::HEAD;

    if req.method() != Method::GET && !is_head {
        return Ok(response(
            StatusCode::METHOD_NOT_ALLOWED,
            "Method Not Allowed",
        ));
    }

    let raw_path = req.uri().path();

    // Health check
    if raw_path == "/_health" {
        let body = format!(
            r#"{{"status":"ok","timestamp":"{}"}}"#,
            httpdate::fmt_http_date(std::time::SystemTime::now())
        );
        return Ok(Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body)))
            .expect("health check response"));
    }

    // Path validation — use the sanitized path for all lookups
    let path = match crate::path::validate_request_path(raw_path) {
        Ok(sanitized) => sanitized,
        Err(e) => {
            warn!("Path validation failed for '{}': {}", raw_path, e);
            return Ok(response(StatusCode::BAD_REQUEST, "Bad Request"));
        }
    };

    let accept_encoding = req
        .headers()
        .get("accept-encoding")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("");

    let if_none_match = req
        .headers()
        .get("if-none-match")
        .and_then(|h| h.to_str().ok());

    let mut buf = state.server.get_response(&path, accept_encoding);

    // Try with trailing slash
    if buf.is_none() && !path.ends_with('/') {
        let with_slash = format!("{path}/");
        buf = state.server.get_response(&with_slash, accept_encoding);
    }

    // SPA fallback
    if buf.is_none() && state.config.spa_mode {
        debug!("SPA fallback for: {}", path);
        buf = state.server.get_response("/", accept_encoding);
    }

    let resp = if let Some(ref b) = buf {
        // ETag conditional: return 304 if client already has this version
        if if_none_match
            .is_some_and(|value| crate::response_buffer::etag_matches(value.as_bytes(), &b.etag))
        {
            return Ok(Response::builder()
                .status(StatusCode::NOT_MODIFIED)
                .header("etag", b.etag.as_ref())
                .header("cache-control", b.cache_control.as_ref())
                .body(Full::new(Bytes::new()))
                .expect("304 response"));
        }
        build_response(b.as_ref(), is_head)
    } else {
        debug!("Route not found: {path}");
        response(StatusCode::NOT_FOUND, "Not Found")
    };

    if state.config.log_requests {
        info!(
            method = %req.method(),
            path = %path,
            status = resp.status().as_u16(),
            "request"
        );
    }

    Ok(resp)
}

fn response(status: StatusCode, body: &'static str) -> HyperResponse {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::from_static(body.as_bytes())))
        .expect("error response")
}

fn build_response(buf: &crate::response_buffer::ResponseBuffer, head_only: bool) -> HyperResponse {
    // Headers are precomputed once per route (response_buffer::build_headers); the
    // hot path just clones the block and attaches the (cheaply ref-counted) body.
    // HEAD keeps the full headers — including Content-Length — but drops the body.
    let body = if head_only {
        Bytes::new()
    } else {
        buf.body.clone()
    };

    let mut resp = Response::new(Full::new(body));
    *resp.headers_mut() = buf.headers.clone();
    resp
}

#[cfg(test)]
mod tests;

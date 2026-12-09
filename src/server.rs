use anyhow::Result;
use bytes::Bytes;
use http_body_util::Full;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use socket2::{Domain, Protocol, Socket, Type};
use std::future;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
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

/// Serves `config.public_dir` until SIGINT or SIGTERM, or until this future is
/// dropped.
///
/// Each core gets a thread that accepts and serves its own connections on a
/// runtime of its own, so a request never moves between threads, and no
/// thread wakes another to hand it work.
pub async fn start_server(config: ServeConfig) -> Result<()> {
    let server = Arc::new(NanoWeb::new());
    server.populate_routes(&config.public_dir, &config.config_prefix)?;

    let state = Arc::new(AppState {
        server,
        config: config.clone(),
    });

    info!("Routes loaded: {}", state.server.route_count());

    let addr: SocketAddr = ([0, 0, 0, 0], config.port).into();
    let threads = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    // Every thread stops once `stop` is dropped: when this returns, or when
    // the future is dropped first.
    let (stop, stopped) = watch::channel(());
    for (i, listener) in bind(addr, threads)?.into_iter().enumerate() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let listener = {
            let _context = runtime.enter();
            TcpListener::from_std(listener)?
        };
        let state = state.clone();
        let stopped = stopped.clone();
        std::thread::Builder::new()
            .name(format!("nano-web-{i}"))
            .spawn(move || runtime.block_on(accept(listener, state, stopped)))?;
    }

    info!("Starting server on http://{addr} with {threads} threads");
    info!("Serving directory: {:?}", config.public_dir);

    shutdown_signal().await;
    info!("Shutdown signal received, stopping server");
    drop(stop);
    Ok(())
}

/// A listener per thread. On Linux each is its own socket bound with
/// `SO_REUSEPORT`, and the kernel spreads connections across them. Elsewhere
/// `SO_REUSEPORT` does not balance connections, so the threads share one
/// socket.
fn bind(addr: SocketAddr, count: usize) -> Result<Vec<std::net::TcpListener>> {
    if cfg!(target_os = "linux") {
        return (0..count).map(|_| listen(addr)).collect();
    }
    let listener = listen(addr)?;
    (0..count).map(|_| Ok(listener.try_clone()?)).collect()
}

fn listen(addr: SocketAddr) -> Result<std::net::TcpListener> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_os = "linux")]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(8192)?; // Large backlog for high concurrency
    Ok(socket.into())
}

/// Accepts on one listener and serves its connections on this thread until
/// the sender of `stop` is dropped.
async fn accept(listener: TcpListener, state: Arc<AppState>, mut stop: watch::Receiver<()>) {
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    tokio::spawn(serve(stream, state.clone()));
                }
                // Usually the process is out of file descriptors, which passes
                // as connections close.
                Err(e) => {
                    warn!("Accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            _ = stop.changed() => return,
        }
    }
}

async fn serve(stream: TcpStream, state: Arc<AppState>) {
    // Send each response as soon as it is written. Under Nagle's algorithm a
    // short segment waits while an earlier one is unacknowledged, and clients
    // delay that ACK by tens of milliseconds, so every pipelined response
    // after the first would wait that long.
    if let Err(e) = stream.set_nodelay(true) {
        debug!("Failed to set TCP_NODELAY: {e}");
    }

    let service = service_fn(move |req| future::ready(handle_request(req, &state)));

    // No `pipeline_flush`: to batch pipelined responses into one write, which
    // browsers never ask for, it makes hyper copy every body into its write
    // buffer. Without it the body goes to the socket as it is, with `writev`.
    if let Err(e) = http1::Builder::new()
        .keep_alive(true)
        .serve_connection(TokioIo::new(stream), service)
        .await
    {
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

    // Dev mode: refresh if modified
    if state.config.dev {
        let _ = state.server.refresh_if_modified(
            &path,
            &state.config.public_dir,
            &state.config.config_prefix,
        );
    }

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
        if let Some(etag) = if_none_match
            && etag == b.etag.as_ref()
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

use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::routes::NanoWeb;

mod connection;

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
    let date = tokio::spawn(connection::keep_date());
    let mut connections = JoinSet::new();
    let mut warned: Option<Instant> = None;
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    connections.spawn(connection::serve(stream, state.clone(), limits, stop.clone()));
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
            Some(_) = connections.join_next() => {}
            _ = stop.changed() => break,
        }
    }
    // Refuse new connections rather than queue ones nobody will accept.
    drop(listener);
    let drained = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(limits.drain, drained).await.is_err() {
        warn!("Closing connections still busy after {:?}", limits.drain);
    }
    date.abort();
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

#[cfg(test)]
mod tests;

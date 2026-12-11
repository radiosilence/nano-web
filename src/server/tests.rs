use super::*;
use std::future;
use std::path::Path;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

/// Larger than the socket buffers at both ends, so a response this size is
/// still being written while its client reads nothing. Not on Windows, where
/// a send larger than the buffer is taken whole while the buffer has room.
const LARGE: usize = 64 << 20;

/// Serves `dir` on a loopback port from two threads until `stop` is sent or
/// dropped, and returns the port, `stop`, and the server's task.
fn start(dir: &Path, limits: Limits) -> (SocketAddr, oneshot::Sender<()>, JoinHandle<Result<()>>) {
    let server = Arc::new(NanoWeb::new());
    server.populate_routes(dir, "TEST_").unwrap();
    let config = ServeConfig {
        public_dir: dir.to_path_buf(),
        port: 0,
        dev: false,
        spa_mode: false,
        config_prefix: "TEST_".to_string(),
        log_requests: false,
    };
    let listeners = bind(([127, 0, 0, 1], 0).into(), 2).unwrap();
    let addr = listeners[0].local_addr().unwrap();
    let (stop, stopped) = oneshot::channel();
    let shutdown = async {
        let _ = stopped.await;
    };
    let state = Arc::new(AppState { server, config });
    let task = tokio::spawn(run(listeners, state, limits, shutdown, future::pending()));
    (addr, stop, task)
}

fn large_file() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("large.bin"), vec![7; LARGE]).unwrap();
    dir
}

/// Sends a request for `path` and reads its whole response.
async fn get(stream: &mut TcpStream, path: &str) -> String {
    let request = format!("GET {path} HTTP/1.1\r\nhost: test\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    let length = loop {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0, "closed before the response's head");
        bytes.extend_from_slice(&chunk[..n]);
        if let Some((head, _)) = split(&bytes) {
            break content_length(head);
        }
    };
    while split(&bytes).unwrap().1.len() < length {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0, "closed before the response's body");
        bytes.extend_from_slice(&chunk[..n]);
    }
    split(&bytes).unwrap().0.to_string()
}

/// A response's head and as much of its body as `bytes` holds.
fn split(bytes: &[u8]) -> Option<(&str, &[u8])> {
    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    Some((std::str::from_utf8(&bytes[..end]).unwrap(), &bytes[end..]))
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().unwrap())
        })
        .expect("no content-length")
}

/// Everything `stream` sends until it closes, which must be within five
/// seconds, and how the last read ended.
async fn until_closed(stream: &mut TcpStream) -> (Vec<u8>, io::Result<usize>) {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut bytes))
        .await
        .expect("the connection is still open");
    (bytes, read)
}

#[test]
fn the_listeners_share_the_port_the_kernel_picked() {
    let listeners = bind(([127, 0, 0, 1], 0).into(), 4).unwrap();
    assert_eq!(listeners.len(), 4);
    let port = listeners[0].local_addr().unwrap().port();
    assert_ne!(port, 0);
    for listener in &listeners {
        assert_eq!(listener.local_addr().unwrap().port(), port);
    }
}

#[test]
fn a_second_server_on_the_port_finds_it_in_use() {
    let first = bind(([0, 0, 0, 0], 0).into(), 2).unwrap();
    let addr = first[0].local_addr().unwrap();
    for count in [1, 2] {
        let err = bind(addr, count).unwrap_err();
        let in_use = err
            .chain()
            .filter_map(|e| e.downcast_ref::<io::Error>())
            .any(|e| e.kind() == io::ErrorKind::AddrInUse);
        assert!(in_use, "{err:?}");
    }
}

#[tokio::test]
async fn connections_that_send_nothing_close_after_the_header_timeout() {
    let dir = TempDir::new().unwrap();
    let limits = Limits {
        header_read: Duration::from_millis(500),
        ..Limits::DEFAULT
    };
    let (addr, _stop, _task) = start(dir.path(), limits);

    let mut silent = TcpStream::connect(addr).await.unwrap();
    let mut idle = TcpStream::connect(addr).await.unwrap();
    let head = get(&mut idle, "/_health").await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");

    for stream in [&mut silent, &mut idle] {
        let (bytes, read) = until_closed(stream).await;
        read.unwrap();
        assert_eq!(bytes, b"");
    }
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Winsock takes a whole send while its buffer has room, so no response is still being written"
)]
async fn shutdown_finishes_the_responses_in_progress() {
    let dir = large_file();
    let (addr, stop, task) = start(dir.path(), Limits::DEFAULT);

    let mut idle = TcpStream::connect(addr).await.unwrap();
    get(&mut idle, "/_health").await;
    let mut busy = TcpStream::connect(addr).await.unwrap();
    busy.write_all(b"GET /large.bin HTTP/1.1\r\nhost: test\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0; 12];
    busy.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"HTTP/1.1 200");

    stop.send(()).unwrap();
    let (bytes, read) = until_closed(&mut idle).await;
    read.unwrap();
    assert_eq!(bytes, b"");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!task.is_finished(), "stopped before its response was sent");

    let (rest, read) = until_closed(&mut busy).await;
    read.unwrap();
    let response = [&first[..], &rest].concat();
    let (head, body) = split(&response).unwrap();
    assert_eq!(content_length(head), LARGE);
    assert_eq!(body.len(), LARGE);
    assert!(body.iter().all(|&b| b == 7));

    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("still draining with no connections left")
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect(addr).await.is_err());
}

#[tokio::test]
#[cfg_attr(
    windows,
    ignore = "Winsock takes a whole send while its buffer has room, so no response is still being written"
)]
async fn shutdown_closes_responses_still_busy_after_the_drain_limit() {
    let dir = large_file();
    let limits = Limits {
        drain: Duration::from_millis(300),
        ..Limits::DEFAULT
    };
    let (addr, stop, task) = start(dir.path(), limits);

    let mut busy = TcpStream::connect(addr).await.unwrap();
    busy.write_all(b"GET /large.bin HTTP/1.1\r\nhost: test\r\n\r\n")
        .await
        .unwrap();
    let mut first = [0; 12];
    busy.read_exact(&mut first).await.unwrap();

    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("still draining after the limit")
        .unwrap()
        .unwrap();
    let (rest, _) = until_closed(&mut busy).await;
    assert!(rest.len() < LARGE, "the whole response was sent");
}

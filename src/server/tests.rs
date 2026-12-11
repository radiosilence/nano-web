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
    response(stream, &mut Vec::new()).await.0
}

/// Reads one response, given whatever of it `bytes` already holds, and
/// returns its head and body, leaving anything after it in `bytes`. A
/// response with no `content-length` has no body here.
async fn response(stream: &mut TcpStream, bytes: &mut Vec<u8>) -> (String, Vec<u8>) {
    let (head, length) = loop {
        if let Some((head, _)) = split(bytes) {
            break (head.to_string(), content_length(head).unwrap_or(0));
        }
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0, "closed before the response's head");
        bytes.extend_from_slice(&chunk[..n]);
    };
    let length = if head.starts_with("HTTP/1.1 304") {
        0
    } else {
        length
    };
    while bytes.len() < head.len() + length {
        let mut chunk = [0; 4096];
        let n = stream.read(&mut chunk).await.unwrap();
        assert_ne!(n, 0, "closed before the response's body");
        bytes.extend_from_slice(&chunk[..n]);
    }
    let body = bytes[head.len()..head.len() + length].to_vec();
    bytes.drain(..head.len() + length);
    (head, body)
}

/// A response's head and as much of its body as `bytes` holds.
fn split(bytes: &[u8]) -> Option<(&str, &[u8])> {
    let end = bytes.windows(4).position(|w| w == b"\r\n\r\n")? + 4;
    Some((std::str::from_utf8(&bytes[..end]).unwrap(), &bytes[end..]))
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().unwrap())
    })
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
    assert_eq!(content_length(head), Some(LARGE));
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

fn site() -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join("a.txt"), "first").unwrap();
    std::fs::write(dir.path().join("b.txt"), "second").unwrap();
    dir
}

#[tokio::test]
async fn pipelined_requests_are_answered_in_order_on_one_connection() {
    let dir = site();
    let (addr, _stop, _task) = start(dir.path(), Limits::DEFAULT);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /a.txt HTTP/1.1\r\n\r\nGET /b.txt?x=1 HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    let (head, body) = response(&mut stream, &mut bytes).await;
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(!head.contains("connection:"), "{head}");
    assert!(head.contains("\r\ndate: "), "{head}");
    assert_eq!(body, b"first");
    let (_, body) = response(&mut stream, &mut bytes).await;
    assert_eq!(body, b"second");

    stream
        .write_all(b"GET /a.txt HTTP/1.1\r\n\r\n")
        .await
        .unwrap();
    let (_, body) = response(&mut stream, &mut bytes).await;
    assert_eq!(body, b"first");
}

#[tokio::test]
async fn http_1_0_connections_close_unless_kept_alive() {
    let dir = site();
    let (addr, _stop, _task) = start(dir.path(), Limits::DEFAULT);

    let mut once = TcpStream::connect(addr).await.unwrap();
    once.write_all(b"GET /a.txt HTTP/1.0\r\n\r\n")
        .await
        .unwrap();
    let (bytes, read) = until_closed(&mut once).await;
    read.unwrap();
    let (head, body) = split(&bytes).unwrap();
    assert!(head.contains("connection: close\r\n"), "{head}");
    assert_eq!(body, b"first");

    let mut kept = TcpStream::connect(addr).await.unwrap();
    kept.write_all(b"GET /a.txt HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .await
        .unwrap();
    let mut bytes = Vec::new();
    let (head, _) = response(&mut kept, &mut bytes).await;
    assert!(head.contains("connection: keep-alive\r\n"), "{head}");
    kept.write_all(b"GET /b.txt HTTP/1.0\r\n\r\n")
        .await
        .unwrap();
    let (rest, read) = until_closed(&mut kept).await;
    read.unwrap();
    assert!(rest.ends_with(b"second"));
}

#[tokio::test]
async fn a_request_with_a_body_is_answered_then_closed() {
    let dir = site();
    let (addr, _stop, _task) = start(dir.path(), Limits::DEFAULT);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"POST /a.txt HTTP/1.1\r\ncontent-length: 11\r\n\r\nGET /b.txt ")
        .await
        .unwrap();
    let (bytes, read) = until_closed(&mut stream).await;
    read.unwrap();
    let (head, body) = split(&bytes).unwrap();
    assert!(
        head.starts_with("HTTP/1.1 405 Method Not Allowed\r\n"),
        "{head}"
    );
    assert!(head.contains("allow: GET, HEAD\r\n"), "{head}");
    assert!(head.contains("connection: close\r\n"), "{head}");
    assert_eq!(body, b"Method Not Allowed");
}

#[tokio::test]
async fn malformed_and_oversized_heads_are_refused_then_closed() {
    let dir = site();
    let (addr, _stop, _task) = start(dir.path(), Limits::DEFAULT);

    let mut garbage = TcpStream::connect(addr).await.unwrap();
    garbage.write_all(b"GET / HTTP/9\r\n\r\n").await.unwrap();
    let (bytes, read) = until_closed(&mut garbage).await;
    read.unwrap();
    assert!(bytes.starts_with(b"HTTP/1.1 400 Bad Request\r\n"));

    let mut long = TcpStream::connect(addr).await.unwrap();
    let field = format!("x-long: {}\r\n", "a".repeat(70 << 10));
    long.write_all(format!("GET / HTTP/1.1\r\n{field}\r\n").as_bytes())
        .await
        .unwrap();
    let (bytes, _) = until_closed(&mut long).await;
    assert!(bytes.starts_with(b"HTTP/1.1 431 Request Header Fields Too Large\r\n"));
}

#[tokio::test]
async fn head_requests_get_no_body_even_for_errors() {
    let dir = site();
    let (addr, _stop, _task) = start(dir.path(), Limits::DEFAULT);
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(
            b"HEAD /missing HTTP/1.1\r\n\r\nHEAD /a.txt HTTP/1.1\r\nconnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    let (bytes, read) = until_closed(&mut stream).await;
    read.unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let (missing, found) = text.split_once("\r\n\r\n").unwrap();
    assert!(
        missing.starts_with("HTTP/1.1 404 Not Found\r\n"),
        "{missing}"
    );
    assert!(missing.contains("content-length: 9"), "{missing}");
    assert!(found.starts_with("HTTP/1.1 200 OK\r\n"), "{found}");
    assert!(found.contains("content-length: 5"), "{found}");
    assert!(found.ends_with("\r\n\r\n"), "{found}");
}

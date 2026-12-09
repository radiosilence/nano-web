# Serving through AF_XDP

`nano-web serve-xdp` serves nano-web's files without the kernel's TCP stack. An
XDP program hands the server's port to an `AF_XDP` socket, and nano-web answers
with a TCP of its own: nano-web as a driver, after
[The Secret To 10 Million Concurrent Connections](https://highscalability.com/the-secret-to-10-million-concurrent-connections-the-kernel-i/).

It is an experiment. It is built only with the `xdp` feature and runs only on
Linux, and it speaks plain HTTP/1.1 over IPv4 on one interface, with a TCP
that does what a server of unchanging files needs and little more. `serve` is
still the server to deploy.

## How it works

- **Steering.** An XDP program runs on every packet the interface receives.
  IPv4 TCP to the server's port on one of its addresses goes to the `AF_XDP`
  socket of the queue it arrived on. Everything else passes to the kernel as
  before, so SSH, ARP, IPv6, other ports, and the same port on the host's
  other addresses are untouched. The program is two dozen instructions,
  assembled in `src/xdp/bpf.rs` and loaded with the `bpf` syscall. It is
  attached through a BPF link, so the kernel detaches it when the process
  exits, however it exits.
- **A socket and a thread per queue.** A NIC sends all of a connection's
  packets to one receive queue, so each queue's thread keeps its own
  connections and shares nothing with the others but the responses. Each
  socket shares 16 MB with the kernel: 8,192 frames of 2 KB, half for
  receiving and half for sending. Frames are copied in and out (`XDP_COPY`),
  which works with every driver, veth included.
- **Polling.** A thread takes a batch of frames, answers them, and sends.
  After 256 passes that find nothing it sleeps in `poll` until a frame
  arrives, or for 10 ms, which is how often the timers are checked.
- **No send buffer.** Every response head is built once at startup, from the
  route table `serve` uses, and the bodies are that table's file contents, so
  each file is held once. A connection queues references to those bytes.
  Sending is copying a slice into a frame, and a retransmission is copying it
  again.
- **No handshake state.** A SYN is answered with a SYN cookie, so a connection
  takes no memory until the client's ACK completes the handshake. The cookie
  covers the client's initial sequence number and carries the MSS. After the
  handshake a connection is a record of about 300 bytes, and the kernel
  holds nothing for it.
- **The TCP.**
  - Slow start from ten segments, then congestion avoidance.
  - A lost segment is sent again after three duplicate ACKs, alone, with
    NewReno's fast recovery (RFC 6582). Each of the first two duplicates
    lets a new segment out (limited transmit, RFC 3042), so a small window
    can still bring the third. After a timeout it goes back to the first
    unacknowledged byte.
  - RTT estimates per RFC 6298, with Karn's rule and a 200 ms floor.
  - A client's shut window is probed on a persist timer, backing off to once
    a minute, for as long as the client answers, so a player that stops
    reading while it buffers keeps its connection.
  - The send window is taken only from segments newer than the one that last
    set it (SND.WL1 and SND.WL2).
  - The MSS is the smaller of the client's and the interface's MTU less 40.
  - A reset ends a connection only at the next sequence number, and a reset
    or SYN elsewhere in the window is answered with a challenge ACK
    (RFC 5961).
- **Limits.**
  - Once a megabyte of responses, or 1,024 slices of them, is queued, a
    connection stops answering until the client acknowledges some of them.
    The requests it sends meanwhile wait in its 16 KB receive window, which
    closes as they fill it. A client that pipelines faster than it reads is
    made to wait, rather than growing the queue.
  - Past `--max-connections` (10,000 by default, shared between the queues),
    SYNs go unanswered and handshakes that complete are reset.
  - A connection that hears nothing for two minutes is closed, with a FIN if
    its responses have all arrived and a reset if not. One that takes more
    than 30 seconds over a request is closed with a FIN after the responses
    it has.
- **HTTP/1.1**, parsed with httparse:
  - GET and HEAD, keep-alive and pipelining;
  - encodings and ETags negotiated as `serve` negotiates them, with lists,
    weak tags and `*` in `If-None-Match`;
  - targets in absolute form (`GET http://host/path`), and up to 100 headers;
  - `connection: close` for HTTP/1.0 and when the client asks;
  - 405 for other methods and 400 for a request with a body, both closing the
    connection.

## Running it

```sh
cargo build --release --features xdp
sudo target/release/nano-web serve-xdp ./public --iface eth0 --port 80
```

It needs Linux 5.9 or later. Without root, it needs these capabilities:
- `CAP_BPF` and `CAP_NET_ADMIN` for the program and its map;
- `CAP_NET_RAW` for the sockets;
- `CAP_IPC_LOCK` for 16 MB of frames per queue, unless the locked-memory
  limit allows that much.

What it serves:
- **Addresses:** every IPv4 address of the interface, or those given with
  `--addr`, repeated for more. It binds the port on each of them in the kernel
  without listening, so nothing else on the host can take the port there, and
  a second server fails to start rather than taking the interface from the
  first.
- **Queues:** every receive queue the interface has, with a thread each.
  `--queue` serves one alone. On a NIC with several queues, the connections
  that arrive on the others then reach the kernel, which resets them, so
  steer the port to that queue first, for example with
  `ethtool -N eth0 flow-type tcp4 dst-port 80 action 0`.
- **The MSS** follows the interface's MTU: a 1450-byte MTU, as on a VXLAN
  overlay or a Hetzner private network, gives segments of 1410 bytes.

Packets that the host routes to itself never pass an XDP hook, so the server
can't be reached over loopback, or from a proxy or container on the same
machine through the host's addresses. A sender on the same host whose packets
do arrive on the interface, as one end of a veth pair does, leaves its TCP
checksum for offload to finish. The server takes such a segment without
checking its payload, since it never crossed a wire.

`--dev` and `--log-requests` do nothing here. Once every 10 seconds in which
something happened, each queue's thread logs its counters: connections open,
opened, closed and reset, refusals, timeouts, retransmissions, window probes,
and frames dropped for a bad checksum or cookie.

## Measuring it

`bench/xdp/veth.sh up` makes two network namespaces joined by a veth pair:
`nwsrv` (10.77.0.1) and `nwcli` (10.77.0.2). `bench/xdp/run.sh kernel|xdp`
then serves a set of files from `nwsrv`, with `serve` or with `serve-xdp`, and
loads it with wrk from `nwcli`. Both need root, and touch no other interface.

The script keeps the two sides on separate CPUs, so CPU 0's busy time is the
server's whole cost:
- The server is pinned to CPU 0, and wrk runs on CPUs 1-3 with three threads.
- RPS moves the kernel server's receive processing to CPU 0, and the client's
  to CPUs 1-3. veth would otherwise run each packet's receive on the CPU that
  sent it.
- With XDP attached, `vsrv` receives through NAPI, which runs as a thread
  pinned to CPU 0.

Busy time comes from `/proc/stat` around each run, and the server's is split
into user time and kernel time (system, irq and softirq). Per request is that
time divided by the requests served.

Two settings on the client side keep wrk from being what is measured:
- The client's checksum offload is off, so it checks every checksum the
  `AF_XDP` server computes, and computes its own in full, as a client on
  another host would.
- With a connection per request, wrk runs out of ports: each one spends a
  minute in TIME_WAIT, and `connect()` then costs more than the server spends
  on the request. `veth.sh` lets the client reuse a port after a second, from
  a wider range.

### Results

These are medians of three 10-second runs, alternating between servers, on
a 4-vCPU VM (Xeon at 2.3 GHz, Linux 6.18), with `serve` built from main. wrk
keeps 100 connections open, or 20 for the 1 MB file. CPU is the server's time
per request in µs, user + kernel.

| Load | `serve` | `serve-xdp` | `serve` CPU | `serve-xdp` CPU |
| --- | --: | --: | --: | --: |
| 13 B file, keep-alive | 66,097/s | 258,613/s | 2.3 + 12.7 | 0.5 + 3.2 |
| 576 B HTML, too small to compress, keep-alive | 68,580/s | 225,264/s | 2.1 + 12.4 | 0.6 + 3.8 |
| 79 KB JS as 55 B of brotli, keep-alive | 70,468/s | 229,668/s | 2.5 + 11.6 | 0.7 + 3.6 |
| 13 B file, 16 requests pipelined | 333,782/s | 665,246/s | 1.2 + 1.8 | 0.4 + 1.1 |
| 13 B file, a connection per request | 21,183/s | 68,831/s | 3.9 + 43.0 | 1.3 + 13.0 |
| 1 MB file, keep-alive | 960/s | 671/s | 217 + 821 | 213 + 1,263 |

- **Small responses:** 3.3 to 3.9 times the requests, at a quarter to a
  third of the CPU. Nearly all of the saving is kernel time, which falls
  from about 12 µs a request to under 4.
- **A connection per request:** 3.2 times. `serve`'s kernel spends 43 µs on
  each connection, accepting it and setting up and tearing down a socket.
  `serve-xdp` answers the SYN with a cookie and has no socket.
- **Pipelining:** twice. `serve` already spreads each syscall over 16
  requests, which leaves less to save.
- **The 1 MB file is slower:** 671 requests a second against 960, at 1.5 ms
  of CPU each against 1.0 ms. Each of its 719 segments is a frame of its own,
  copied and checksummed in software, then copied again by the kernel. `serve`'s
  kernel hands veth 64 KB at a time instead. With that turned off
  (`ethtool -K vsrv gso off`), `serve` spent about 10% more CPU on this file,
  so segmentation offload explains only part of the difference. The rest is
  not yet profiled.
- **Memory:** with 18,000 idle keep-alive connections open, each after one
  request, `serve` had grown by 11.7 KB per connection, and the kernel by
  4.3 KB for each socket. `serve-xdp` had grown by 1.0 KB per connection,
  its hash table's spare room included, and the kernel by nothing. The
  sandbox capped open files at 20,000, which is what limited the count.

Beyond the throughput runs:
- No run had a socket error or a non-2xx response, and the client's kernel
  checked every checksum.
- With 3% of packets dropped each way by nftables, 30 of 30 downloads of the
  1 MB file came through intact in each of three runs, taking 15, 18 and
  21 s. The kernel's `serve` took 3 s with Linux's defaults, and 13 s with
  SACK, RACK and tail loss probes turned off. Most of the difference is
  retransmission timeouts: when a segment sent again during fast recovery is
  lost, or its ACK is, with the whole 64 KB window already in flight, no
  further ACK comes until a 200 ms timeout.
- One connection pipelined a hundred requests for the 1 MB file and read
  nothing for 3 s. The server stayed at 25 MB resident, and all hundred
  responses arrived intact within 0.3 s of the client starting to read.
- A client with a 4 KB receive buffer read nothing for 130 s, then received
  all of a 4 MB file intact. The server probed its window nine times
  meanwhile.
- On a veth pair with two queues each way, 16 clients at a time downloaded a
  4 MB file 64 times, all intact. The two queues' threads served 37 and 27
  of the connections.
- With the MTU at 1450, the server offered an MSS of 1410, and a 4 MB
  download came through intact.

## What it leaves out

- **IPv4 only.**
- **Copy mode only.** Zero-copy (`XDP_ZEROCOPY`) needs driver support, and
  removes most of what this server spends in the kernel.
- **No TLS.** Plain HTTP only.
- **No window scaling or SACK.** Neither side has more than 64 KB in flight,
  so one connection moves at most 64 KB per round trip: about 26 Mbit/s at
  20 ms. Without SACK, fast recovery repairs one lost segment per round trip,
  and a lost retransmission waits for the retransmission timeout.
- **No tail loss probe** (RACK-TLP). Losing the last segments of a response,
  or the last ACKs of a full window, also waits for the timeout, at least
  200 ms.
- **No segmentation offload.** Every segment is built and checksummed in
  software. Received checksums are checked in software too.
- **No `TIME_WAIT`, timestamps, ECN or path MTU discovery.** ICMP goes to the
  kernel, which knows nothing of these connections. The MSS is rounded down
  to one of 16 sizes, from 88 to 1460 bytes, to fit in the SYN cookie.
- **Every handshake uses a SYN cookie.** If both the handshake's last ACK and
  the request's first segment are lost, the next segment fails the cookie and
  the client is reset. Linux does the same, but only under a SYN flood.
- **No `Date` header, and `/_health` has no timestamp.** A response is fixed
  bytes, so anything that changes over time would change it while in flight.
  TechEmpower's plaintext test requires `Date`, so this server would fail it.
- **No graceful shutdown.** The process stops at once, and the kernel resets
  the connections it had.
- **Timers** are checked every 10 ms on the connections that have one running,
  and every connection is looked at once a second for being idle. That suits
  tens of thousands of connections; millions would need a timer wheel.
- **No request log, `--dev` reloading or runtime config changes.** Files over
  2 GB are not served.

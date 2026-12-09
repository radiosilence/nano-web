# Serving through AF_XDP

`nano-web serve-xdp` serves nano-web's files without the kernel's TCP stack. An
XDP program hands the server's port to an `AF_XDP` socket, and nano-web answers
with a TCP of its own: nano-web as a driver, after
[The Secret To 10 Million Concurrent Connections](https://highscalability.com/the-secret-to-10-million-concurrent-connections-the-kernel-i/).

It is an experiment. It is built only with the `xdp` feature and runs only on
Linux, and it speaks plain HTTP/1.1 over IPv4 on one queue of one interface,
with a TCP that does what a server of unchanging files needs and little more.
`serve` is still the server to deploy.

## How it works

- **Steering.** An XDP program runs on every packet the interface receives.
  IPv4 TCP to the server's port, on the queue it serves, goes to the `AF_XDP`
  socket. Everything else passes to the kernel as before, so SSH, ARP, IPv6 and other ports are
  untouched. The program is 21 instructions, assembled in `src/xdp/bpf.rs` and
  loaded with the `bpf` syscall. It is attached through a BPF link, so the
  kernel detaches it when the process exits, however it exits.
- **The socket.** The process and the kernel share 16 MB: 8,192 frames of
  2 KB, half for receiving and half for sending. Frames are copied in and out
  (`XDP_COPY`), which works with every driver, veth included.
- **One thread.** It takes a batch of frames, answers them, and sends. After
  256 passes that find nothing it sleeps in `poll` until a frame arrives, or
  for 10 ms, which is how often the timers are checked.
- **No send buffer.** Every response, head and body, is built once at
  startup, from the route table `serve` uses. A connection queues references
  to those bytes. Sending is copying a slice into a frame, and a
  retransmission is copying it again.
- **No handshake state.** A SYN is answered with a SYN cookie, so a connection
  takes no memory until the client's ACK completes the handshake. After that
  it takes about 300 bytes, where the kernel's sockets take several
  kilobytes before their buffers.
- **The TCP.** Slow start from ten segments, then congestion avoidance.
  Go-back-N on a timeout or three duplicate ACKs. RTT estimates per RFC 6298
  with Karn's rule and a 200 ms floor. A 64 KB receive window, and challenge
  ACKs (RFC 5961) for a SYN on a live connection.
- **Backpressure.** Once a megabyte of responses is queued, a connection stops
  answering until the client acknowledges some of them. The requests it sends
  meanwhile wait in the receive window, which closes as they fill it. A client
  that pipelines faster than it reads is made to wait, rather than growing the
  queue.
- **HTTP/1.1**, parsed with httparse:
  - GET and HEAD, keep-alive and pipelining;
  - encodings and ETags negotiated as `serve` negotiates them;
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
- `CAP_NET_RAW` for the socket;
- `CAP_IPC_LOCK` for the 16 MB of frames, unless the locked-memory limit
  allows that much.

It serves one receive queue, set with `--queue` (0 by default). On a NIC with
several queues, RSS spreads connections across all of them, and the ones that
arrive on other queues reach the kernel, which has nothing on the port and
resets them. Steer the port to one queue first, for example with
`ethtool -L eth0 combined 1`, or with an n-tuple rule:
`ethtool -N eth0 flow-type tcp4 dst-port 80 action 0`.

Packets between processes on one host never pass an XDP hook. The server
can't be reached over loopback, or from a proxy on the same machine.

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
  `AF_XDP` server computes.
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
| 13 B file, keep-alive | 69,676/s | 220,938/s | 2.6 + 12.1 | 0.6 + 3.8 |
| 576 B HTML, too small to compress, keep-alive | 67,726/s | 217,245/s | 2.4 + 12.4 | 0.6 + 3.9 |
| 79 KB JS as 55 B of brotli, keep-alive | 70,184/s | 226,222/s | 2.6 + 11.8 | 0.6 + 3.7 |
| 13 B file, 16 requests pipelined | 306,883/s | 611,323/s | 1.2 + 2.0 | 0.4 + 1.2 |
| 13 B file, a connection per request | 20,333/s | 65,637/s | 3.7 + 45.7 | 1.6 + 13.6 |
| 1 MB file, keep-alive | 974/s | 690/s | 226 + 802 | 216 + 1,220 |

- **Small responses:** three times the requests, at under a third of the CPU.
  Nearly all of the saving is kernel time, which falls from about 12 µs a
  request to 4.
- **A connection per request:** also three times. `serve`'s kernel spends
  46 µs on each connection, accepting it and setting up and tearing down a
  socket. `serve-xdp` answers the SYN with a cookie and has no socket.
- **Pipelining:** twice. `serve` already spreads each syscall over 16
  requests, which leaves less to save.
- **The 1 MB file is slower:** 690 requests a second against 974, at 1.4 ms
  of CPU each against 1.0 ms. Each of its 718 segments is a frame of its own,
  copied and checksummed in software, then copied again by the kernel. `serve`'s
  kernel hands veth 64 KB at a time instead. With that turned off
  (`ethtool -K vsrv gso off`), `serve` spent about 10% more CPU on this file,
  so segmentation offload explains only part of the difference. The rest is
  not yet profiled.

Beyond the throughput runs:
- No run had a socket error or a non-2xx response, and the client's kernel
  checked every checksum.
- With 3% of packets dropped each way by nftables, 30 of 30 downloads of the
  1 MB file came through intact, in 16 s in all.
- One connection pipelined a hundred requests for the 1 MB file and read
  nothing for 3 s. The server stayed at 26 MB resident. All hundred responses
  arrived intact within 0.4 s of the client starting to read.

## What it leaves out

- **IPv4 only, one queue, one core.** One socket and one thread per queue
  would scale it out. The map is already keyed by queue.
- **Copy mode only.** Zero-copy (`XDP_ZEROCOPY`) needs driver support, and
  removes most of what this server spends in the kernel.
- **No TLS.** Plain HTTP only.
- **No window scaling or SACK.** Neither side has more than 64 KB in flight,
  so one connection moves at most 64 KB per round trip: about 26 Mbit/s at
  20 ms. A lost segment is recovered by sending everything after it again.
- **No segmentation offload.** Every 1460-byte segment is built and
  checksummed in software. Received checksums are checked in software too.
- **No `TIME_WAIT`, timestamps, ECN or path MTU discovery.** ICMP goes to the
  kernel, which knows nothing of these connections. The MSS is the client's,
  rounded down to 536, 1220, 1440 or 1460 to fit in the SYN cookie.
- **No `Date` header, and `/_health` has no timestamp.** A response is fixed
  bytes, so anything that changes over time would change it while in flight.
  TechEmpower's plaintext test requires `Date`, so this server would fail it.
- **A reset is accepted anywhere in the window**, rather than only at the
  next sequence number as RFC 5961 asks.
- **Timers are a scan** of every connection every 10 ms. That suits thousands
  of connections, not millions, which would need a timer wheel.
- **No request log, `--dev` reloading or runtime config changes.** Files over
  2 GB are not served.

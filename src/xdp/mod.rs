//! nano-web as a driver: an XDP program steers the server's TCP port past
//! the kernel's TCP stack into `AF_XDP` sockets, one per receive queue, and a
//! TCP built for immutable responses answers it from userspace. Every response
//! is serialised once at startup, so sending is slicing and a retransmission
//! is slicing again: there is no send buffer. Linux only, and an experiment:
//! `docs/xdp.md` says what it measures and what it leaves out.

// Syscalls, the rings the kernel shares with this process, and the UMEM both
// write into. Each `unsafe` block says what it relies on.
#![allow(unsafe_code)]

mod bpf;
mod http;
mod packet;
mod tcp;
mod xsk;

use crate::routes::NanoWeb;
use anyhow::{Context, Result, ensure};
use socket2::{Domain, Protocol, Socket, Type};
use std::ffi::{CStr, CString};
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::PathBuf;
use std::sync::mpsc;
use tracing::{info, warn};

pub struct XdpConfig {
    pub public_dir: PathBuf,
    pub iface: String,
    pub port: u16,
    /// The addresses to answer on, or every IPv4 address the interface has
    /// when empty.
    pub addrs: Vec<Ipv4Addr>,
    /// The one receive queue to serve, or every queue when `None`.
    pub queue: Option<u32>,
    /// Connections held at once, across the queues.
    pub max_connections: usize,
    pub spa_mode: bool,
    pub config_prefix: String,
}

/// Serves `config.public_dir` until the process is killed, with a thread and
/// a socket per receive queue. The kernel detaches the program and closes the
/// sockets when the process exits.
pub fn serve(config: &XdpConfig) -> Result<()> {
    ensure!(
        config.max_connections > 0,
        "--max-connections must be at least 1"
    );
    let iface = config.iface.as_str();
    let routes = NanoWeb::new();
    routes.populate_routes(&config.public_dir, &config.config_prefix)?;
    info!("Routes loaded: {}", routes.route_count());
    // Every response, kept for the life of the process: the stacks send from
    // them. The route table itself is not needed once they are made.
    let site: &'static http::Site = Box::leak(Box::new(http::Site::new(&routes, config.spa_mode)));
    drop(routes);

    let name = CString::new(iface)?;
    // SAFETY: `name` is a valid NUL-terminated string.
    let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if ifindex == 0 {
        return Err(std::io::Error::last_os_error()).context(format!("no interface {iface}"));
    }
    let mss = mss(iface)?;
    let addrs = if config.addrs.is_empty() {
        interface_addrs(iface)?
    } else {
        config.addrs.clone()
    };
    ensure!(
        !addrs.is_empty(),
        "{iface} has no IPv4 address; give the addresses to serve with --addr"
    );
    // The kernel's hold on the port: nothing else on this host can bind it,
    // whose connections would come here instead, and a second server fails
    // here rather than taking the interface from the first.
    let _held = hold(&addrs, config.port)?;

    let queues = queues(iface, config.queue, config.port);
    let per_queue = config.max_connections.div_ceil(queues.len());
    let octets: Vec<[u8; 4]> = addrs.iter().map(Ipv4Addr::octets).collect();
    // Each thread opens its queue's socket, reports it and serves it: the
    // sockets stay on the threads that use them, and nothing arrives on them
    // until the program is attached.
    let (opened, sockets) = mpsc::channel();
    for &queue in &queues {
        let opened = opened.clone();
        let listen = tcp::Listen {
            port: config.port,
            addrs: octets.clone(),
            mss,
            max_connections: per_queue,
        };
        let context = format!("AF_XDP socket on {iface} queue {queue}");
        std::thread::Builder::new()
            .name(format!("xdp-{queue}"))
            .spawn(move || {
                let _exit = ExitOnPanic;
                match xsk::open(ifindex, queue) {
                    Ok((mut rx, mut tx)) => {
                        let _ = opened.send(Ok((queue, tx.fd())));
                        drop(opened);
                        tcp::Stack::new(listen, site).run(&mut rx, &mut tx)
                    }
                    Err(error) => {
                        let _ = opened.send(Err(anyhow::Error::from(error).context(context)));
                    }
                }
            })
            .context("starting a thread")?;
    }
    drop(opened);
    let sockets = sockets.iter().collect::<Result<Vec<_>>>()?;
    let _steering =
        bpf::Steering::attach(ifindex, config.port, &octets, &sockets).context("XDP program")?;
    info!(
        "Serving {:?} on {iface} port {} through AF_XDP: {}, {} queue{}, MSS {mss}",
        config.public_dir,
        config.port,
        addrs
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", "),
        queues.len(),
        if queues.len() == 1 { "" } else { "s" },
    );
    // The threads serve until the process ends.
    loop {
        std::thread::park();
    }
}

/// Ends the process when the thread it lives on panics, which would
/// otherwise leave its queue's connections unanswered while the rest go on.
struct ExitOnPanic;

impl Drop for ExitOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            std::process::exit(101);
        }
    }
}

/// The largest MSS the interface's MTU allows: the MTU less the IPv4 and TCP
/// headers, up to 1460.
fn mss(iface: &str) -> Result<u16> {
    let path = format!("/sys/class/net/{iface}/mtu");
    let mtu: u32 = std::fs::read_to_string(&path)
        .with_context(|| format!("reading {path}"))?
        .trim()
        .parse()
        .with_context(|| format!("reading {path}"))?;
    let mss = mtu.saturating_sub(40).min(u32::from(tcp::MAX_MSS));
    let mss = u16::try_from(mss).expect("at most the largest MSS");
    ensure!(
        mss >= tcp::MIN_MSS,
        "{iface}'s MTU of {mtu} is too small to serve on"
    );
    Ok(mss)
}

/// The queues to serve: the one asked for, or all of them. A NIC spreads
/// connections over its queues, and the kernel refuses the ones that arrive
/// on a queue with no socket, so serving one queue of several says so.
fn queues(iface: &str, queue: Option<u32>, port: u16) -> Vec<u32> {
    let count = std::fs::read_dir(format!("/sys/class/net/{iface}/queues"))
        .map(|dir| {
            dir.filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().starts_with("rx-"))
                .count()
        })
        .ok()
        .and_then(|count| u32::try_from(count).ok())
        .filter(|&count| count > 0)
        .unwrap_or(1);
    match queue {
        Some(queue) => {
            if count > 1 {
                warn!(
                    "{iface} has {count} receive queues and only queue {queue} is served: \
                     connections that arrive on the others are refused. Steer the port to it \
                     with `ethtool -N {iface} flow-type tcp4 dst-port {port} action {queue}`, \
                     or leave out --queue to serve them all"
                );
            }
            vec![queue]
        }
        None => (0..count).collect(),
    }
}

/// The interface's IPv4 addresses.
fn interface_addrs(iface: &str) -> Result<Vec<Ipv4Addr>> {
    let mut list = std::ptr::null_mut();
    // SAFETY: getifaddrs writes a list that is freed below, once.
    if unsafe { libc::getifaddrs(&raw mut list) } != 0 {
        return Err(std::io::Error::last_os_error()).context("listing addresses");
    }
    let mut addrs = Vec::new();
    let mut entry = list;
    while !entry.is_null() {
        // SAFETY: a node of the list getifaddrs gave, not yet freed.
        let ifa = unsafe { &*entry };
        // SAFETY: each node's name is a NUL-terminated string.
        let name = unsafe { CStr::from_ptr(ifa.ifa_name) };
        // SAFETY: a socket address, read only as far as its family says.
        if name.to_bytes() == iface.as_bytes()
            && !ifa.ifa_addr.is_null()
            && i32::from(unsafe { (*ifa.ifa_addr).sa_family }) == libc::AF_INET
        {
            // SAFETY: an `AF_INET` address is a `sockaddr_in`.
            let sin = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
            addrs.push(Ipv4Addr::from(sin.sin_addr.s_addr.to_ne_bytes()));
        }
        entry = ifa.ifa_next;
    }
    // SAFETY: the list getifaddrs gave, freed once and not used after.
    unsafe { libc::freeifaddrs(list) };
    Ok(addrs)
}

/// Binds the port on each address in the kernel, without listening: a
/// connection that reaches the kernel anyway, on a queue with no socket, is
/// refused rather than accepted by a socket nobody reads.
fn hold(addrs: &[Ipv4Addr], port: u16) -> Result<Vec<Socket>> {
    addrs
        .iter()
        .map(|&addr| {
            let address = SocketAddrV4::new(addr, port).into();
            let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
            if let Err(error) = socket.bind(&address) {
                if error.kind() != std::io::ErrorKind::AddrInUse {
                    return Err(error).context(format!("binding port {port} on {addr}"));
                }
                // Connections an earlier server left in TIME_WAIT block a
                // bind, and do not block one with SO_REUSEADDR. A socket that
                // listens on the port still does.
                socket.set_reuse_address(true)?;
                socket
                    .bind(&address)
                    .with_context(|| format!("port {port} on {addr} is taken"))?;
            }
            Ok(socket)
        })
        .collect()
}

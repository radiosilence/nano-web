//! nano-web as a driver, a first cut: an XDP program steers the server's TCP
//! port past the kernel's TCP stack into an `AF_XDP` socket, and a TCP built for
//! immutable responses answers it from userspace. Every response is serialised
//! once at startup, so sending is slicing and a retransmission is slicing
//! again: there is no send buffer. Linux only, one queue, and an experiment:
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
use anyhow::{Context, Result};
use std::ffi::CString;
use std::path::PathBuf;
use tracing::info;

pub struct XdpConfig {
    pub public_dir: PathBuf,
    pub iface: String,
    pub port: u16,
    pub queue: u32,
    pub spa_mode: bool,
    pub config_prefix: String,
}

/// Serves `config.public_dir` on `config.port` of one interface queue, until
/// the process is killed. The kernel detaches the program and closes the
/// socket when it exits.
pub fn serve(config: &XdpConfig) -> Result<()> {
    let routes = NanoWeb::new();
    routes.populate_routes(&config.public_dir, &config.config_prefix)?;
    let site = http::Site::new(&routes, config.spa_mode);
    info!("Routes loaded: {}", routes.route_count());

    let name = CString::new(config.iface.as_str())?;
    // SAFETY: `name` is a valid NUL-terminated string.
    let ifindex = unsafe { libc::if_nametoindex(name.as_ptr()) };
    if ifindex == 0 {
        return Err(std::io::Error::last_os_error())
            .context(format!("no interface {}", config.iface));
    }

    let (mut rx, mut tx) = xsk::open(ifindex, config.queue).context("AF_XDP socket")?;
    let _steering = bpf::Steering::attach(ifindex, config.port, config.queue, tx.fd())
        .context("XDP program")?;
    info!(
        "Serving {:?} on {} queue {} port {} through AF_XDP",
        config.public_dir, config.iface, config.queue, config.port
    );

    tcp::Stack::new(config.port, &site).run(&mut rx, &mut tx)
}

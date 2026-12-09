//! The XDP program that steers the server's packets to its `AF_XDP` socket,
//! loaded with the `bpf` syscall directly. It is twenty-one instructions, so
//! it is written out here rather than compiled: no clang, no BPF linker, no
//! loader library.

use std::ffi::CStr;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

// The parts of `linux/bpf.h` used here.
const BPF_MAP_CREATE: libc::c_long = 0;
const BPF_MAP_UPDATE_ELEM: libc::c_long = 2;
const BPF_PROG_LOAD: libc::c_long = 5;
const BPF_LINK_CREATE: libc::c_long = 28;
const BPF_MAP_TYPE_XSKMAP: u32 = 17;
const BPF_PROG_TYPE_XDP: u32 = 6;
const BPF_XDP: u32 = 37;
const BPF_PSEUDO_MAP_FD: u8 = 1;
const BPF_FUNC_REDIRECT_MAP: i32 = 51;
const XDP_PASS: i32 = 2;

/// The program, attached to an interface while this lives. Dropping it, or
/// the process ending, detaches the program and frees the map.
pub struct Steering {
    _link: OwnedFd,
    _program: OwnedFd,
    _map: OwnedFd,
}

impl Steering {
    /// Redirects IPv4 TCP for `port` arriving on `queue` of `ifindex` to the
    /// `AF_XDP` socket `socket`, and passes everything else to the kernel.
    pub fn attach(ifindex: u32, port: u16, queue: u32, socket: RawFd) -> io::Result<Self> {
        let map = bpf_fd(
            BPF_MAP_CREATE,
            &MapCreate {
                map_type: BPF_MAP_TYPE_XSKMAP,
                key_size: 4,
                value_size: 4,
                max_entries: queue + 1,
                map_flags: 0,
            },
        )?;
        let value = u32::try_from(socket).map_err(io::Error::other)?;
        bpf(
            BPF_MAP_UPDATE_ELEM,
            &MapUpdate {
                map_fd: fd_u32(&map)?,
                key: (&raw const queue) as u64,
                value: (&raw const value) as u64,
                flags: 0,
            },
        )?;
        let program = load(&program(port, map.as_raw_fd()))?;
        let link = bpf_fd(
            BPF_LINK_CREATE,
            &LinkCreate {
                prog_fd: fd_u32(&program)?,
                target_ifindex: ifindex,
                attach_type: BPF_XDP,
                flags: 0,
            },
        )?;
        Ok(Self {
            _link: link,
            _program: program,
            _map: map,
        })
    }
}

/// The program. In C:
///
/// ```c
/// if (data + 38 > data_end) return XDP_PASS;
/// if (eth->h_proto != htons(ETH_P_IP)) return XDP_PASS;
/// if (ip->version_ihl != 0x45 || ip->protocol != IPPROTO_TCP) return XDP_PASS;
/// if (tcp->dest != htons(port)) return XDP_PASS;
/// return bpf_redirect_map(&sockets, ctx->rx_queue_index, XDP_PASS);
/// ```
///
/// Packets with IP options reach the kernel, which has nothing listening on
/// the port and answers with a reset. Fragments, which TCP avoids by setting
/// don't-fragment, are not looked for: the socket's parser drops them.
fn program(port: u16, map: RawFd) -> Vec<Insn> {
    // Jumps count from the next instruction; every one goes to `pass`.
    let pass = 19;
    let to_pass = |at: i16| pass - at - 1;
    let ip = i32::from(u16::from_ne_bytes([0x08, 0x00]));
    let port = i32::from(u16::from_ne_bytes(port.to_be_bytes()));
    vec![
        Insn::load(0x61, 2, 1, 0),            // r2 = ctx->data
        Insn::load(0x61, 3, 1, 4),            // r3 = ctx->data_end
        Insn::new(0xbf, 4, 2, 0, 0),          // r4 = r2
        Insn::new(0x07, 4, 0, 0, 38),         // r4 += 38
        Insn::new(0x2d, 4, 3, to_pass(4), 0), // if r4 > r3 goto pass
        Insn::load(0x69, 5, 2, 12),           // r5 = ethertype
        Insn::new(0x55, 5, 0, to_pass(6), ip),
        Insn::load(0x71, 5, 2, 14), // r5 = version and header length
        Insn::new(0x55, 5, 0, to_pass(8), 0x45),
        Insn::load(0x71, 5, 2, 23), // r5 = protocol
        Insn::new(0x55, 5, 0, to_pass(10), 6),
        Insn::load(0x69, 5, 2, 36), // r5 = destination port
        Insn::new(0x55, 5, 0, to_pass(12), port),
        Insn::load(0x61, 2, 1, 16), // r2 = ctx->rx_queue_index
        Insn::new(0x18, 1, BPF_PSEUDO_MAP_FD, 0, map), // r1 = &sockets
        Insn::new(0, 0, 0, 0, 0),   // (the upper half of that load)
        Insn::new(0xb7, 3, 0, 0, XDP_PASS), // r3 = XDP_PASS, if no socket
        Insn::new(0x85, 0, 0, 0, BPF_FUNC_REDIRECT_MAP),
        Insn::new(0x95, 0, 0, 0, 0),        // return
        Insn::new(0xb7, 0, 0, 0, XDP_PASS), // pass: r0 = XDP_PASS
        Insn::new(0x95, 0, 0, 0, 0),
    ]
}

fn load(insns: &[Insn]) -> io::Result<OwnedFd> {
    let license = c"Dual MIT/GPL";
    let mut attr = ProgLoad {
        prog_type: BPF_PROG_TYPE_XDP,
        insn_cnt: u32::try_from(insns.len()).map_err(io::Error::other)?,
        insns: insns.as_ptr() as u64,
        license: license.as_ptr() as u64,
        log_level: 0,
        log_size: 0,
        log_buf: 0,
        kern_version: 0,
        prog_flags: 0,
        prog_name: *b"nano_web\0\0\0\0\0\0\0\0",
        prog_ifindex: 0,
        expected_attach_type: BPF_XDP,
    };
    bpf_fd(BPF_PROG_LOAD, &attr).or_else(|error| {
        // Load it again with the verifier's log, to say why.
        let mut log = vec![0u8; 1 << 16];
        attr.log_level = 1;
        attr.log_size = u32::try_from(log.len()).map_err(io::Error::other)?;
        attr.log_buf = log.as_mut_ptr() as u64;
        bpf_fd(BPF_PROG_LOAD, &attr).map_err(|_| {
            let log = CStr::from_bytes_until_nul(&log)
                .map_or_else(|_| String::new(), |log| log.to_string_lossy().into_owned());
            io::Error::new(error.kind(), format!("{error}: {log}"))
        })
    })
}

fn fd_u32(fd: &OwnedFd) -> io::Result<u32> {
    u32::try_from(fd.as_raw_fd()).map_err(io::Error::other)
}

fn bpf<T>(cmd: libc::c_long, attr: &T) -> io::Result<libc::c_long> {
    // SAFETY: `attr` is a `bpf_attr` prefix of the size given, and every
    // pointer in it outlives the call.
    let result =
        unsafe { libc::syscall(libc::SYS_bpf, cmd, std::ptr::from_ref(attr), size_of::<T>()) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(result)
}

/// A command that returns a new descriptor.
fn bpf_fd<T>(cmd: libc::c_long, attr: &T) -> io::Result<OwnedFd> {
    let fd = RawFd::try_from(bpf(cmd, attr)?).map_err(io::Error::other)?;
    // SAFETY: a descriptor the kernel just gave us, which nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[repr(C)]
struct Insn {
    code: u8,
    regs: u8,
    off: i16,
    imm: i32,
}

impl Insn {
    const fn new(code: u8, dst: u8, src: u8, off: i16, imm: i32) -> Self {
        Self {
            code,
            regs: (src << 4) | dst,
            off,
            imm,
        }
    }

    const fn load(code: u8, dst: u8, src: u8, off: i16) -> Self {
        Self::new(code, dst, src, off, 0)
    }
}

#[repr(C)]
struct MapCreate {
    map_type: u32,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    map_flags: u32,
}

#[repr(C)]
struct MapUpdate {
    map_fd: u32,
    key: u64,
    value: u64,
    flags: u64,
}

#[repr(C)]
struct ProgLoad {
    prog_type: u32,
    insn_cnt: u32,
    insns: u64,
    license: u64,
    log_level: u32,
    log_size: u32,
    log_buf: u64,
    kern_version: u32,
    prog_flags: u32,
    prog_name: [u8; 16],
    prog_ifindex: u32,
    expected_attach_type: u32,
}

#[repr(C)]
struct LinkCreate {
    prog_fd: u32,
    target_ifindex: u32,
    attach_type: u32,
    flags: u32,
}

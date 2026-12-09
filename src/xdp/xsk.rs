//! An `AF_XDP` socket on one queue: the UMEM its frames live in, and its four
//! rings. The UMEM's first half receives: those frames go to the kernel on the
//! fill ring, come back on the RX ring, and return to the fill ring as soon as
//! they have been read. The second half sends: frames leave a free list for
//! the TX ring and come back on the completion ring once sent.

use std::io;
use std::mem::{size_of, zeroed};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::slice;
use std::sync::atomic::{AtomicU32, Ordering};

/// Bytes per frame: an Ethernet frame at the default MTU, and room to spare.
pub const FRAME_SIZE: usize = 2048;
/// Frames in each half of the UMEM.
const HALF: u32 = 4096;
/// Received frames handled per call, so that sending is never starved.
const BATCH: u32 = 64;

/// A memory mapping, unmapped on drop.
struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

impl Mapping {
    fn new(len: usize, flags: libc::c_int, fd: RawFd, offset: u64) -> io::Result<Self> {
        let offset = libc::off_t::try_from(offset).map_err(io::Error::other)?;
        // SAFETY: a fresh mapping that aliases nothing in this process; the
        // kernel checks the length and offset against the object mapped.
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                flags | libc::MAP_POPULATE,
                fd,
                offset,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let ptr = NonNull::new(ptr.cast()).ok_or_else(|| io::Error::other("mmap gave null"))?;
        Ok(Self { ptr, len })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping is ours and nothing borrows it any more.
        unsafe { libc::munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

/// One of the four rings. Each index has one writer: this process produces
/// into the fill and TX rings and consumes from the RX and completion rings,
/// and the kernel the other way round.
struct Ring<T> {
    producer: NonNull<AtomicU32>,
    consumer: NonNull<AtomicU32>,
    flags: NonNull<AtomicU32>,
    entries: NonNull<T>,
    size: u32,
    _mapping: Mapping,
}

impl<T: Copy> Ring<T> {
    fn map(fd: RawFd, layout: &libc::xdp_ring_offset, size: u32, offset: u64) -> io::Result<Self> {
        let at = |field: u64| usize::try_from(field).map_err(io::Error::other);
        let len = at(layout.desc)? + size as usize * size_of::<T>();
        let mapping = Mapping::new(len, libc::MAP_SHARED, fd, offset)?;
        let base = mapping.ptr;
        // SAFETY: XDP_MMAP_OFFSETS places each field inside the mapping.
        unsafe {
            Ok(Self {
                producer: base.add(at(layout.producer)?).cast(),
                consumer: base.add(at(layout.consumer)?).cast(),
                flags: base.add(at(layout.flags)?).cast(),
                entries: base.add(at(layout.desc)?).cast(),
                size,
                _mapping: mapping,
            })
        }
    }

    fn producer(&self) -> &AtomicU32 {
        // SAFETY: inside the mapping, aligned, and only ever accessed atomically.
        unsafe { self.producer.as_ref() }
    }

    fn consumer(&self) -> &AtomicU32 {
        // SAFETY: as for `producer`.
        unsafe { self.consumer.as_ref() }
    }

    fn slot(&self, index: u32) -> *mut T {
        // SAFETY: `size` is a power of two and the entries array holds `size`.
        unsafe {
            self.entries
                .as_ptr()
                .add((index & (self.size - 1)) as usize)
        }
    }

    /// Entries the kernel has produced that this side has not consumed.
    fn ready(&self) -> u32 {
        let producer = self.producer().load(Ordering::Acquire);
        producer.wrapping_sub(self.consumer().load(Ordering::Relaxed))
    }

    /// Entries this side has produced that the kernel has not consumed.
    fn outstanding(&self) -> u32 {
        let consumer = self.consumer().load(Ordering::Acquire);
        self.producer()
            .load(Ordering::Relaxed)
            .wrapping_sub(consumer)
    }

    /// The `i`th entry past the consumer, which `ready` must cover.
    fn peek(&self, i: u32) -> T {
        let index = self.consumer().load(Ordering::Relaxed).wrapping_add(i);
        // SAFETY: the kernel published this entry and will not write it again
        // until `consume` moves past it.
        unsafe { self.slot(index).read() }
    }

    fn consume(&self, n: u32) {
        let consumer = self.consumer().load(Ordering::Relaxed);
        self.consumer()
            .store(consumer.wrapping_add(n), Ordering::Release);
    }

    /// Writes the `i`th entry past the producer, which the room left by
    /// `outstanding` must cover; `produce` publishes it.
    fn put(&self, i: u32, value: T) {
        let index = self.producer().load(Ordering::Relaxed).wrapping_add(i);
        // SAFETY: the kernel has consumed this slot and reads it again only
        // once `produce` publishes it.
        unsafe { self.slot(index).write(value) };
    }

    fn produce(&self, n: u32) {
        let producer = self.producer().load(Ordering::Relaxed);
        self.producer()
            .store(producer.wrapping_add(n), Ordering::Release);
    }

    fn needs_wakeup(&self) -> bool {
        // SAFETY: as for `producer`.
        let flags = unsafe { self.flags.as_ref() };
        flags.load(Ordering::Relaxed) & libc::XDP_RING_NEED_WAKEUP != 0
    }
}

/// The socket and the UMEM, shared by both halves.
struct Shared {
    fd: OwnedFd,
    umem: Mapping,
}

impl Shared {
    /// The frame at `addr`, an offset into the UMEM.
    fn frame(&self, addr: u64, len: usize) -> *mut u8 {
        let addr = usize::try_from(addr).expect("UMEM offset fits in usize");
        assert!(addr + len <= self.umem.len, "frame outside the UMEM");
        // SAFETY: checked against the mapping's length above.
        unsafe { self.umem.ptr.as_ptr().add(addr) }
    }

    /// Prods the kernel without waiting: `sendto` makes copy mode send, and
    /// `recvfrom` makes it look at the fill ring again.
    fn kick(&self, send: bool) {
        let fd = self.fd.as_raw_fd();
        // SAFETY: zero-length calls with null buffers, which AF_XDP expects.
        unsafe {
            if send {
                libc::sendto(fd, ptr::null(), 0, libc::MSG_DONTWAIT, ptr::null(), 0);
            } else {
                libc::recvfrom(
                    fd,
                    ptr::null_mut(),
                    0,
                    libc::MSG_DONTWAIT,
                    ptr::null_mut(),
                    ptr::null_mut(),
                );
            }
        }
    }
}

pub struct Rx {
    shared: Rc<Shared>,
    ring: Ring<libc::xdp_desc>,
    fill: Ring<u64>,
}

pub struct Tx {
    shared: Rc<Shared>,
    ring: Ring<libc::xdp_desc>,
    completion: Ring<u64>,
    free: Vec<u64>,
    queued: u32,
}

/// Opens a socket on `queue` of interface `ifindex`, in copy mode: veth, the
/// test bed, has no zero-copy support, and a NIC that has it would need the
/// UMEM to stay where the driver mapped it.
pub fn open(ifindex: u32, queue: u32) -> io::Result<(Rx, Tx)> {
    // SAFETY: plain socket(2); the result is checked before use.
    let raw = unsafe { libc::socket(libc::AF_XDP, libc::SOCK_RAW | libc::SOCK_CLOEXEC, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a descriptor we just opened and nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };

    let frames = 2 * HALF as usize;
    let umem = Mapping::new(
        frames * FRAME_SIZE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
        -1,
        0,
    )?;
    let registration = libc::xdp_umem_reg {
        addr: umem.ptr.as_ptr() as u64,
        len: umem.len as u64,
        chunk_size: u32::try_from(FRAME_SIZE).expect("frame size fits in u32"),
        headroom: 0,
        flags: 0,
        tx_metadata_len: 0,
    };
    set(&fd, libc::XDP_UMEM_REG, &registration)?;
    // The fill ring has room for every receiving frame twice over: the kernel
    // publishes what it has taken from the ring lazily, so frames can come
    // back before the ring shows them gone.
    set(&fd, libc::XDP_UMEM_FILL_RING, &(2 * HALF))?;
    set(&fd, libc::XDP_UMEM_COMPLETION_RING, &HALF)?;
    set(&fd, libc::XDP_RX_RING, &HALF)?;
    set(&fd, libc::XDP_TX_RING, &HALF)?;

    // SAFETY: a plain-data struct the kernel fills in.
    let mut offsets: libc::xdp_mmap_offsets = unsafe { zeroed() };
    let mut len = socklen::<libc::xdp_mmap_offsets>();
    // SAFETY: `offsets` is `len` writable bytes.
    let got = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_XDP,
            libc::XDP_MMAP_OFFSETS,
            ptr::from_mut(&mut offsets).cast(),
            &raw mut len,
        )
    };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }

    let raw = fd.as_raw_fd();
    let rx_ring = Ring::map(raw, &offsets.rx, HALF, libc::XDP_PGOFF_RX_RING as u64)?;
    let tx_ring = Ring::map(raw, &offsets.tx, HALF, libc::XDP_PGOFF_TX_RING as u64)?;
    let fill = Ring::map(raw, &offsets.fr, 2 * HALF, libc::XDP_UMEM_PGOFF_FILL_RING)?;
    let completion = Ring::map(raw, &offsets.cr, HALF, libc::XDP_UMEM_PGOFF_COMPLETION_RING)?;

    let frame = |i: u32| u64::from(i) * FRAME_SIZE as u64;
    for i in 0..HALF {
        fill.put(i, frame(i));
    }
    fill.produce(HALF);

    let address = libc::sockaddr_xdp {
        sxdp_family: u16::try_from(libc::AF_XDP).expect("address family fits in u16"),
        sxdp_flags: libc::XDP_COPY | libc::XDP_USE_NEED_WAKEUP,
        sxdp_ifindex: ifindex,
        sxdp_queue_id: queue,
        sxdp_shared_umem_fd: 0,
    };
    // SAFETY: `address` is a sockaddr_xdp of the length given.
    let bound = unsafe {
        libc::bind(
            raw,
            ptr::from_ref(&address).cast(),
            socklen::<libc::sockaddr_xdp>(),
        )
    };
    if bound < 0 {
        return Err(io::Error::last_os_error());
    }

    let shared = Rc::new(Shared { fd, umem });
    let rx = Rx {
        shared: shared.clone(),
        ring: rx_ring,
        fill,
    };
    let tx = Tx {
        shared,
        ring: tx_ring,
        completion,
        free: (HALF..2 * HALF).map(frame).collect(),
        queued: 0,
    };
    Ok((rx, tx))
}

fn socklen<T>() -> libc::socklen_t {
    libc::socklen_t::try_from(size_of::<T>()).expect("struct size fits in socklen_t")
}

fn set<T>(fd: &OwnedFd, name: libc::c_int, value: &T) -> io::Result<()> {
    // SAFETY: `value` is `size_of::<T>()` readable bytes.
    let set = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_XDP,
            name,
            ptr::from_ref(value).cast(),
            socklen::<T>(),
        )
    };
    if set < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

impl Rx {
    /// Hands up to a batch of received frames to `handle`, then gives them
    /// back to the kernel. Returns how many there were.
    pub fn receive(&mut self, mut handle: impl FnMut(&[u8])) -> u32 {
        let n = self.ring.ready().min(BATCH);
        for i in 0..n {
            let desc = self.ring.peek(i);
            let len = desc.len as usize;
            // SAFETY: the kernel wrote this frame before publishing its
            // descriptor and writes it again only once it is back on the fill
            // ring, below.
            let frame = unsafe { slice::from_raw_parts(self.shared.frame(desc.addr, len), len) };
            handle(frame);
            self.fill.put(i, desc.addr);
        }
        if n > 0 {
            self.ring.consume(n);
            self.fill.produce(n);
            if self.fill.needs_wakeup() {
                self.shared.kick(false);
            }
        }
        n
    }

    /// Sleeps until a frame arrives or `timeout_ms` passes.
    pub fn wait(&self, timeout_ms: i32) {
        let mut poll = libc::pollfd {
            fd: self.shared.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        unsafe { libc::poll(&raw mut poll, 1, timeout_ms) };
    }
}

impl super::tcp::Wire for Tx {
    fn send(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> bool {
        Tx::send(self, write)
    }
}

impl Tx {
    pub fn fd(&self) -> RawFd {
        self.shared.fd.as_raw_fd()
    }

    /// Writes a frame with `write`, which returns its length, and queues it
    /// for the next `flush`. False, writing nothing, when no frame is free.
    pub fn send(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> bool {
        if self.queued + self.ring.outstanding() >= self.ring.size {
            return false;
        }
        let Some(addr) = self.free.pop() else {
            return false;
        };
        // SAFETY: a frame on the free list is this process's alone: the kernel
        // gave it back through the completion ring, or never had it.
        let frame =
            unsafe { slice::from_raw_parts_mut(self.shared.frame(addr, FRAME_SIZE), FRAME_SIZE) };
        let len = write(frame);
        let desc = libc::xdp_desc {
            addr,
            len: u32::try_from(len).expect("frame length fits in u32"),
            options: 0,
        };
        self.ring.put(self.queued, desc);
        self.queued += 1;
        true
    }

    /// Publishes what `send` queued and has the kernel send it. Copy mode
    /// sends only from `sendto`, and at most 32 frames a call, so whatever is
    /// still on the ring is kicked again on the next pass.
    pub fn flush(&mut self) {
        if self.queued > 0 {
            self.ring.produce(self.queued);
            self.queued = 0;
        }
        if self.ring.outstanding() > 0 {
            self.shared.kick(true);
        }
    }

    /// Takes back the frames the kernel has finished sending. Returns how many.
    pub fn reap(&mut self) -> u32 {
        let n = self.completion.ready();
        for i in 0..n {
            self.free.push(self.completion.peek(i));
        }
        if n > 0 {
            self.completion.consume(n);
        }
        n
    }
}

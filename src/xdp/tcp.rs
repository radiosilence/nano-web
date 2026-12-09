//! TCP for a server whose every response exists before anyone asks for it.
//!
//! - **No send buffer.** A connection queues `&'static` responses. Everything
//!   unacknowledged is a range of those bytes, so sending is copying a slice
//!   into a frame, and retransmitting is copying it again.
//! - **No handshake state.** A SYN is answered with a SYN cookie, and a
//!   connection exists only once the client's ACK carries a valid one. The
//!   cookie covers the client's initial sequence number, so a connection
//!   starts where the client's data does.
//! - **Little else.** No window scaling, SACK or timestamps, so neither side
//!   has more than 64 KB in flight. Slow start from ten segments, limited
//!   transmit (RFC 3042), the fast retransmit and fast recovery of
//!   RFC 6582, go-back-N after a timeout,
//!   and Karn's RTT estimate with a 200 ms floor. A client's shut window is
//!   probed on a persist timer for as long as the client answers. Segments
//!   that arrive out of order are dropped and asked for again, and there is
//!   no `TIME_WAIT`.
//! - **Bounded.** A connection stops answering once a megabyte of
//!   responses, or 1,024 slices of them, are queued, until the queue drains.
//!   Requests wait in its 16 KB receive window, which closes as they fill it,
//!   so a client that pipelines faster than it reads is made to wait. Past
//!   `max_connections`, new connections are refused. A connection that hears
//!   nothing for two minutes, or takes thirty seconds over a request, is
//!   closed.

use super::http::{MAX_REQUEST, Site};
use super::packet::{self, ACK, FIN, Fields, PSH, RST, SYN, Segment};
use super::xsk::{Rx, Tx};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::time::Instant;
use tracing::info;

/// The MSS values a SYN cookie can carry, by their index in its low four
/// bits: the MTUs of common links less the IPv4 and TCP headers, down to a
/// floor. A client that offers less than the floor is not answered, since
/// every response would go to it a few bytes at a time.
const MSS_TABLE: [u16; 16] = [
    88, 128, 256, 536, 768, 1024, 1220, 1280, 1300, 1360, 1380, 1400, 1410, 1440, 1452, 1460,
];
const MSS_BITS: u32 = 0xf;
/// The largest MSS: a 1500-byte MTU less the IPv4 and TCP headers.
pub const MAX_MSS: u16 = 1460;
/// The smallest MSS a connection can have.
pub const MIN_MSS: u16 = MSS_TABLE[0];
/// The MSS of a client that offers none (RFC 9293, 3.7.1).
const DEFAULT_MSS: u16 = 536;
/// The receive buffer: requests not yet answered, and the start of one still
/// arriving, which can be as long as `MAX_REQUEST`.
const WINDOW: u16 = 16 * 1024;
const _: () = assert!(WINDOW as usize >= 2 * MAX_REQUEST);
const INITIAL_SEGMENTS: u32 = 10;
const INITIAL_RTO_MS: u64 = 1000;
const MIN_RTO_MS: u64 = 200;
const MAX_RTO_MS: u64 = 60_000;
/// Timeouts in a row before a connection is reset.
const MAX_RETRIES: u32 = 8;
/// A connection that hears nothing for this long is closed.
const IDLE_MS: u64 = 120_000;
/// A request that takes longer than this to arrive closes its connection,
/// as `serve`'s header timeout does.
const REQUEST_MS: u64 = 30_000;
/// How often the timers are checked.
const TICK_MS: u64 = 10;
/// How often every connection is checked for having gone quiet.
const IDLE_SCAN_MS: u64 = 1000;
/// Empty passes over the rings before the thread sleeps until a frame comes.
const SPINS: u32 = 256;
/// How long a SYN cookie's time counter lasts; a cookie is good for two.
const COOKIE_PERIOD_MS: u64 = 64_000;
/// Bytes of responses a connection queues before it stops answering.
const QUEUE_BYTES: u32 = 1 << 20;
/// Slices of responses a connection queues before it stops answering. A
/// slice takes 16 bytes, so this bounds the queue's memory when the
/// responses are small.
const QUEUE_SLICES: usize = 1024;
/// What an emptied queue or request buffer may keep of its capacity. Past
/// this, it is given back, so idle connections stay small.
const KEEP_SLICES: usize = 16;
const KEEP_BYTES: usize = 2048;

/// Where and how the stack answers.
pub struct Listen {
    pub port: u16,
    /// The addresses served. A segment to any other is not this server's.
    pub addrs: Vec<[u8; 4]>,
    /// The largest MSS to offer and send: the link's MTU less the headers.
    pub mss: u16,
    pub max_connections: usize,
}

/// Where segments go: the TX ring, or a test's list of frames.
pub trait Wire {
    /// Writes a frame with `write`, which returns its length. False, writing
    /// nothing, when there is no room.
    fn send(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> bool;
}

/// A connection's addresses. The local port is the server's.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    peer: [u8; 4],
    port: u16,
    local: [u8; 4],
}

impl Hash for Key {
    /// Two words, rather than the arrays' lengths and bytes one by one.
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(u64::from(u32::from_ne_bytes(self.peer)) << 16 | u64::from(self.port));
        state.write_u32(u32::from_ne_bytes(self.local));
    }
}

/// `a - b` in sequence space, which wraps.
fn diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b).cast_signed()
}

/// A 32-bit length, which every length here fits in.
fn len32(len: usize) -> u32 {
    u32::try_from(len).expect("length fits in u32")
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "TCP's flags are independent of each other, not states of one machine"
)]
struct Conn {
    /// Tells this connection from an earlier one with the same addresses.
    id: u64,
    peer_mac: [u8; 6],
    local_mac: [u8; 6],
    mss: u32,

    /// The oldest unacknowledged sequence number.
    snd_una: u32,
    /// The next to send; after a timeout, back at `snd_una`.
    snd_nxt: u32,
    /// The highest sent.
    snd_max: u32,
    snd_wnd: u32,
    /// The segment that last set `snd_wnd`, by sequence and acknowledgment
    /// number, so that an older one arriving late does not set it back
    /// (RFC 9293's SND.WL1 and SND.WL2).
    snd_wl1: u32,
    snd_wl2: u32,
    cwnd: u32,
    ssthresh: u32,
    /// `snd_max` when loss recovery last began. Fast recovery lasts until it
    /// is acknowledged, and another starts only once duplicate ACKs come
    /// from there on (RFC 6582).
    recover: u32,
    recovering: bool,
    /// Send the segment at `snd_una` again, without going back to it: the
    /// one a fast retransmit or a partial ACK says was lost.
    rexmit: bool,
    /// Responses not yet acknowledged. `out_seq` is the sequence number of
    /// the first byte, and a FIN follows the last when `fin_queued`.
    out: VecDeque<&'static [u8]>,
    out_seq: u32,
    out_len: u32,
    fin_queued: bool,
    dupacks: u8,
    /// Bytes limited transmit has sent past `cwnd` since the last ACK of
    /// new data, which the flight that sets `ssthresh` leaves out.
    limited: u32,

    rcv_nxt: u32,
    peer_fin: bool,
    /// The start of a request still arriving, or requests not yet answered.
    partial: Vec<u8>,
    /// `partial` holds requests that wait for the queue to drain.
    stalled: bool,
    /// When the request in `partial` started arriving.
    partial_since: Option<u64>,
    ack_due: bool,

    rto: u64,
    rto_at: Option<u64>,
    retries: u32,
    /// When to probe the client's shut window next.
    persist_at: Option<u64>,
    /// Probes since the window last opened; each doubles the wait.
    probes: u32,
    probe_due: bool,
    srtt: Option<u64>,
    rttvar: u64,
    /// The segment being timed for an RTT sample: acknowledged once the ACK
    /// reaches `rtt_seq`.
    rtt_seq: u32,
    rtt_at: Option<u64>,
    seen: u64,
    /// On the stack's list to transmit.
    pending: bool,
    /// On the stack's list of connections with a timer running.
    timed: bool,
}

impl Conn {
    /// A connection from the handshake's ACK.
    fn new(id: u64, seg: &Segment, mss: u32, now: u64) -> Self {
        Self {
            id,
            peer_mac: seg.src_mac,
            local_mac: seg.dst_mac,
            mss,
            snd_una: seg.ack,
            snd_nxt: seg.ack,
            snd_max: seg.ack,
            snd_wnd: u32::from(seg.window),
            snd_wl1: seg.seq,
            snd_wl2: seg.ack,
            cwnd: INITIAL_SEGMENTS * mss,
            ssthresh: u32::MAX,
            recover: seg.ack,
            recovering: false,
            rexmit: false,
            out: VecDeque::new(),
            out_seq: seg.ack,
            out_len: 0,
            fin_queued: false,
            dupacks: 0,
            limited: 0,
            rcv_nxt: seg.seq,
            peer_fin: false,
            partial: Vec::new(),
            stalled: false,
            partial_since: None,
            ack_due: false,
            rto: INITIAL_RTO_MS,
            rto_at: None,
            retries: 0,
            persist_at: None,
            probes: 0,
            probe_due: false,
            srtt: None,
            rttvar: 0,
            rtt_seq: 0,
            rtt_at: None,
            seen: now,
            pending: false,
            timed: false,
        }
    }

    fn fin_seq(&self) -> u32 {
        self.out_seq.wrapping_add(self.out_len)
    }

    fn fin_acked(&self) -> bool {
        self.fin_queued && self.snd_una == self.fin_seq().wrapping_add(1)
    }

    /// Both FINs are sent and acknowledged.
    fn closed(&self) -> bool {
        self.peer_fin && self.fin_acked()
    }

    /// The queue has room for another response.
    fn has_room(&self) -> bool {
        self.out_len < QUEUE_BYTES && self.out.len() < QUEUE_SLICES
    }

    fn timer_running(&self) -> bool {
        self.rto_at.is_some() || self.persist_at.is_some()
    }

    /// Takes in a segment of this connection.
    fn receive(&mut self, seg: &Segment, site: &Site, now: u64) {
        self.seen = now;
        if !self.acknowledge(seg, now) {
            return;
        }
        if self.stalled && !self.fin_queued && self.has_room() {
            // The queue has drained: answer the requests that waited, and
            // tell the client the window has opened.
            self.requests(&[], site, now);
            self.ack_due = true;
        }
        let offset = diff(self.rcv_nxt, seg.seq);
        if offset < 0 {
            // A gap: something before this is missing. Ask for it again.
            if !seg.payload.is_empty() || seg.flags & FIN != 0 {
                self.ack_due = true;
            }
            return;
        }
        let offset = offset.unsigned_abs() as usize;
        let mut fin = seg.flags & FIN != 0;
        if offset < seg.payload.len() {
            let mut data = &seg.payload[offset..];
            let window = usize::from(self.window());
            if data.len() > window {
                // Past the window: dropped, for the client to send again.
                data = &data[..window];
                fin = false;
            }
            self.rcv_nxt = self.rcv_nxt.wrapping_add(len32(data.len()));
            self.ack_due = true;
            if !self.fin_queued && !data.is_empty() {
                self.requests(data, site, now);
            }
        } else if !seg.payload.is_empty() || offset > 0 {
            // Already had all of it, because the ACK of it was lost, or a
            // probe of the window: either way, answer with where things are.
            self.ack_due = true;
        }
        if fin {
            let fin = seg.seq.wrapping_add(len32(seg.payload.len()));
            if fin == self.rcv_nxt && !self.peer_fin {
                self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
                self.peer_fin = true;
                // The client is done asking: finish answering, then close.
                // Requests that wait for room are answered first.
                if !self.stalled {
                    self.finish();
                }
            }
            self.ack_due = true;
        }
    }

    /// The receive window: what `partial` has room for.
    fn window(&self) -> u16 {
        u16::try_from(usize::from(WINDOW).saturating_sub(self.partial.len())).unwrap_or(0)
    }

    /// Handles the ACK a segment carries. False if the segment is to be
    /// dropped, because it acknowledges something never sent.
    fn acknowledge(&mut self, seg: &Segment, now: u64) -> bool {
        let acked = diff(seg.ack, self.snd_una);
        if acked > diff(self.snd_max, self.snd_una) {
            self.ack_due = true;
            return false;
        }
        if acked < 0 {
            return true;
        }
        if acked == 0 {
            let duplicate = seg.payload.is_empty()
                && seg.flags & FIN == 0
                && u32::from(seg.window) == self.snd_wnd
                && self.snd_max != self.snd_una;
            self.update_window(seg);
            if duplicate {
                self.duplicate();
            }
            return true;
        }

        let acked = acked.unsigned_abs();
        self.snd_una = seg.ack;
        self.update_window(seg);
        if diff(self.snd_nxt, self.snd_una) < 0 {
            self.snd_nxt = self.snd_una;
        }
        let mut done = self.snd_una.wrapping_sub(self.out_seq);
        while let Some(&front) = self.out.front() {
            let len = len32(front.len());
            if done < len {
                break;
            }
            done -= len;
            self.out_seq = self.out_seq.wrapping_add(len);
            self.out_len -= len;
            self.out.pop_front();
        }
        if self.out.is_empty() && self.out.capacity() > KEEP_SLICES {
            self.out = VecDeque::new();
        }
        if let Some(at) = self.rtt_at
            && diff(seg.ack, self.rtt_seq) >= 0
        {
            self.sample(now - at);
            self.rtt_at = None;
        }
        if self.recovering {
            if diff(seg.ack, self.recover) >= 0 {
                // Everything sent before the loss has arrived.
                self.recovering = false;
                let flight = self.snd_max.wrapping_sub(self.snd_una);
                self.cwnd = self.ssthresh.min(flight.max(self.mss) + self.mss);
            } else {
                // A partial ACK: the segment after the one resent was lost
                // too. Send it again now, and give back the window this ACK
                // covers.
                self.rexmit = true;
                let regained = if acked >= self.mss { self.mss } else { 0 };
                self.cwnd = (self.cwnd.saturating_sub(acked) + regained).max(self.mss);
            }
        } else {
            self.cwnd = if self.cwnd < self.ssthresh {
                self.cwnd + acked.min(2 * self.mss)
            } else {
                self.cwnd + (self.mss * self.mss / self.cwnd).max(1)
            }
            .min(1 << 20);
        }
        self.dupacks = 0;
        self.limited = 0;
        self.retries = 0;
        self.rto_at = (self.snd_una != self.snd_max).then_some(now + self.rto);
        true
    }

    /// Takes the window a segment advertises, unless a segment from later in
    /// the stream has already set it (RFC 9293, 3.10.7.4).
    fn update_window(&mut self, seg: &Segment) {
        if diff(seg.seq, self.snd_wl1) > 0
            || (seg.seq == self.snd_wl1 && diff(seg.ack, self.snd_wl2) >= 0)
        {
            self.snd_wnd = u32::from(seg.window);
            self.snd_wl1 = seg.seq;
            self.snd_wl2 = seg.ack;
            if self.snd_wnd > 0 {
                self.persist_at = None;
                self.probes = 0;
            }
        }
    }

    /// A duplicate ACK: the client received a segment past a hole.
    fn duplicate(&mut self) {
        self.dupacks = self.dupacks.saturating_add(1);
        if self.recovering {
            // Another segment has left the network, so another may enter.
            self.cwnd = (self.cwnd + self.mss).min(1 << 20);
        } else if self.dupacks == 3 && diff(self.snd_una, self.recover) >= 0 {
            // A segment was lost. Send it again, halve the window, and keep
            // sending new data as further duplicates show segments leaving.
            let flight = self
                .snd_max
                .wrapping_sub(self.snd_una)
                .saturating_sub(self.limited);
            self.ssthresh = (flight / 2).max(2 * self.mss);
            self.cwnd = self.ssthresh + 3 * self.mss;
            self.recover = self.snd_max;
            self.recovering = true;
            self.rexmit = true;
            self.rtt_at = None;
        }
    }

    /// An RTT sample, per RFC 6298.
    fn sample(&mut self, rtt: u64) {
        let srtt = match self.srtt {
            None => {
                self.rttvar = rtt / 2;
                rtt
            }
            Some(srtt) => {
                self.rttvar = (3 * self.rttvar + srtt.abs_diff(rtt)) / 4;
                (7 * srtt + rtt) / 8
            }
        };
        self.srtt = Some(srtt);
        self.rto = (srtt + (4 * self.rttvar).max(1)).clamp(MIN_RTO_MS, MAX_RTO_MS);
    }

    /// Answers the requests in newly received bytes, as far as the queue has
    /// room for their responses.
    fn requests(&mut self, data: &[u8], site: &Site, now: u64) {
        let mut partial = std::mem::take(&mut self.partial);
        let pending = if partial.is_empty() {
            data
        } else {
            partial.extend_from_slice(data);
            &partial
        };
        let room = QUEUE_BYTES.saturating_sub(self.out_len) as usize;
        let slices = QUEUE_SLICES.saturating_sub(self.out.len());
        let answered = site.answer(pending, room, slices, |response| {
            self.out.push_back(response);
            self.out_len += len32(response.len());
        });
        self.stalled = answered.full;
        if answered.close {
            partial.clear();
        } else if partial.is_empty() {
            partial.extend_from_slice(&data[answered.consumed..]);
        } else {
            partial.drain(..answered.consumed);
        }
        if partial.is_empty() && partial.capacity() > KEEP_BYTES {
            partial = Vec::new();
        }
        self.partial = partial;
        self.partial_since = if self.partial.is_empty() || self.stalled {
            None
        } else if answered.consumed > 0 {
            Some(now)
        } else {
            self.partial_since.or(Some(now))
        };
        if answered.close || (self.peer_fin && !self.stalled) {
            // Asked to close, or the client has finished asking and every
            // request it sent has its response.
            self.finish();
        }
    }

    /// Answers nothing more: a FIN follows the responses queued, and
    /// whatever is left of a request is dropped.
    fn finish(&mut self) {
        self.fin_queued = true;
        self.stalled = false;
        self.partial = Vec::new();
        self.partial_since = None;
    }

    /// The retransmission timer went off. False if the connection is to be
    /// given up on.
    fn timeout(&mut self, now: u64) -> bool {
        self.rto_at = None;
        self.rtt_at = None;
        self.recovering = false;
        self.rexmit = false;
        self.dupacks = 0;
        self.limited = 0;
        // Duplicates of what is sent again must not start a fast retransmit.
        self.recover = self.snd_max;
        // Go back: everything unacknowledged is sent again.
        self.snd_nxt = self.snd_una;
        if self.snd_wnd == 0 {
            // Nothing was lost: the client's window is shut, and whatever
            // went past it is sent again once it opens. Probe it until then.
            self.arm_persist(now);
            return true;
        }
        self.retries += 1;
        if self.retries > MAX_RETRIES {
            return false;
        }
        let in_flight = self.snd_max.wrapping_sub(self.snd_una);
        self.ssthresh = (in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        self.rto = (self.rto * 2).min(MAX_RTO_MS);
        self.rto_at = Some(now + self.rto);
        true
    }

    /// Starts the persist timer, unless it is running. The wait starts at
    /// the RTO and doubles with each probe, up to a minute.
    fn arm_persist(&mut self, now: u64) {
        if self.persist_at.is_none() {
            let wait = self.rto.saturating_mul(1 << self.probes.min(16));
            self.persist_at = Some(now + wait.clamp(MIN_RTO_MS, MAX_RTO_MS));
        }
    }

    /// Sends what the windows allow, a retransmission or a window probe if
    /// one is due, and an ACK if one is owed and nothing carried it. False
    /// if the wire is full, with the rest left to send.
    fn transmit(&mut self, key: &Key, port: u16, wire: &mut impl Wire, now: u64) -> bool {
        if self.rexmit && !self.retransmit(key, port, wire) {
            return false;
        }
        if self.probe_due {
            // A byte the client already has, which it answers with its
            // window as it stands.
            let seq = self.snd_una.wrapping_sub(1);
            if !wire.send(|frame| self.write(frame, key, port, seq, ACK, 0)) {
                return false;
            }
            self.probe_due = false;
            self.ack_due = false;
        }
        loop {
            let offset = self.snd_nxt.wrapping_sub(self.out_seq);
            let unsent = self.out_len.saturating_sub(offset);
            let fin_unsent = self.fin_queued && diff(self.snd_nxt, self.fin_seq()) <= 0;
            if unsent == 0 && !fin_unsent {
                break;
            }
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
            // Limited transmit: each of the first two duplicate ACKs lets a
            // new segment out, so that a window too small to bring a third
            // duplicate can still bring one.
            let allowed = if self.recovering || self.snd_nxt != self.snd_max {
                self.cwnd
            } else {
                self.cwnd + u32::from(self.dupacks.min(2)) * self.mss
            };
            let room = self.snd_wnd.min(allowed).saturating_sub(in_flight);
            let len = unsent.min(self.mss).min(room);
            if len == 0 && unsent > 0 {
                if self.snd_wnd == 0 && in_flight == 0 {
                    // The client's window is shut, and no ACK is on its way
                    // to open it: probe it.
                    self.arm_persist(now);
                }
                break;
            }
            let fin = fin_unsent && len == unsent;
            let seq = self.snd_nxt;
            let mut flags = ACK;
            if len > 0 && len == unsent {
                flags |= PSH;
            }
            if fin {
                flags |= FIN;
            }
            if !wire.send(|frame| self.write(frame, key, port, seq, flags, len)) {
                return false;
            }
            if self.rtt_at.is_none() && seq == self.snd_max && len > 0 {
                self.rtt_seq = seq.wrapping_add(len);
                self.rtt_at = Some(now);
            }
            self.snd_nxt = seq.wrapping_add(len + u32::from(fin));
            if diff(self.snd_nxt, self.snd_max) > 0 {
                self.snd_max = self.snd_nxt;
            }
            self.limited = self
                .limited
                .max((in_flight + len).saturating_sub(self.cwnd));
            self.ack_due = false;
            if self.rto_at.is_none() {
                self.rto_at = Some(now + self.rto);
            }
        }
        if self.ack_due {
            if !wire.send(|frame| self.write(frame, key, port, self.snd_nxt, ACK, 0)) {
                return false;
            }
            self.ack_due = false;
        }
        true
    }

    /// Sends the segment at `snd_una` again, leaving `snd_nxt` where it is.
    fn retransmit(&mut self, key: &Key, port: u16, wire: &mut impl Wire) -> bool {
        // An ACK for what is being timed may now be for either copy (Karn).
        self.rtt_at = None;
        let seq = self.snd_una;
        let queued = self.out_len.saturating_sub(seq.wrapping_sub(self.out_seq));
        let len = queued.min(self.snd_max.wrapping_sub(seq)).min(self.mss);
        let fin = self.fin_queued
            && self.snd_max == self.fin_seq().wrapping_add(1)
            && seq.wrapping_add(len) == self.fin_seq();
        if len > 0 || fin {
            let flags = if fin { ACK | FIN } else { ACK };
            if !wire.send(|frame| self.write(frame, key, port, seq, flags, len)) {
                return false;
            }
            let end = seq.wrapping_add(len + u32::from(fin));
            if diff(self.snd_nxt, end) < 0 {
                self.snd_nxt = end;
            }
            self.ack_due = false;
        }
        self.rexmit = false;
        true
    }

    /// Writes a segment from `seq` carrying `len` bytes of the queued
    /// responses.
    fn write(
        &self,
        frame: &mut [u8],
        key: &Key,
        port: u16,
        seq: u32,
        flags: u8,
        len: u32,
    ) -> usize {
        let fields = Fields {
            src_mac: self.local_mac,
            dst_mac: self.peer_mac,
            src_ip: key.local,
            dst_ip: key.peer,
            src_port: port,
            dst_port: key.port,
            seq,
            ack: self.rcv_nxt,
            flags,
            window: self.window(),
            mss: None,
        };
        packet::write(frame, &fields, |payload| {
            let len = len as usize;
            let mut skip = seq.wrapping_sub(self.out_seq) as usize;
            let mut written = 0;
            for chunk in &self.out {
                if written == len {
                    break;
                }
                if skip >= chunk.len() {
                    skip -= chunk.len();
                    continue;
                }
                let take = (chunk.len() - skip).min(len - written);
                payload[written..written + take].copy_from_slice(&chunk[skip..skip + take]);
                written += take;
                skip = 0;
            }
            written
        })
    }
}

#[derive(Default, PartialEq, Clone, Copy)]
struct Counters {
    opened: u64,
    closed: u64,
    reset: u64,
    refused: u64,
    timeouts: u64,
    retransmits: u64,
    probes: u64,
    bad_frames: u64,
    bad_cookies: u64,
    partial_checksums: u64,
}

pub struct Stack<'a> {
    listen: Listen,
    site: &'a Site,
    /// Keyed by addresses and ports the clients choose, so hashed with a
    /// random key.
    conns: HashMap<Key, Conn>,
    /// Connections with something to send, in the order they got it.
    pending: Vec<Key>,
    spare: Vec<Key>,
    /// Connections with a timer running: the ones each tick looks at. An
    /// entry whose connection has since closed, or been replaced by another
    /// with the same addresses, is dropped by the tick that finds it.
    timed: Vec<(Key, u64)>,
    spare_timed: Vec<(Key, u64)>,
    next_id: u64,
    cookies: RandomState,
    start: Instant,
    now: u64,
    next_idle_scan: u64,
    counters: Counters,
}

impl<'a> Stack<'a> {
    pub fn new(listen: Listen, site: &'a Site) -> Self {
        Self {
            listen,
            site,
            conns: HashMap::new(),
            pending: Vec::new(),
            spare: Vec::new(),
            timed: Vec::new(),
            spare_timed: Vec::new(),
            next_id: 0,
            cookies: RandomState::new(),
            start: Instant::now(),
            now: 0,
            next_idle_scan: IDLE_SCAN_MS,
            counters: Counters::default(),
        }
    }

    /// Serves until the process ends: takes in a batch of frames, sends what
    /// they called for, checks the timers, and sleeps in `poll` once the rings
    /// have been empty for a while.
    pub fn run(&mut self, rx: &mut Rx, tx: &mut Tx) -> ! {
        let mut idle = 0;
        let mut next_tick = 0;
        let mut next_report = 10_000;
        let mut reported = Counters::default();
        loop {
            self.now = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
            tx.reap();
            let received = rx.receive(|frame| self.receive(frame, tx));
            self.transmit(tx);
            if self.now >= next_tick {
                self.tick(tx);
                next_tick = self.now + TICK_MS;
            }
            tx.flush();
            if self.now >= next_report {
                if self.counters != reported {
                    let c = self.counters;
                    info!(
                        connections = self.conns.len(),
                        opened = c.opened,
                        closed = c.closed,
                        reset = c.reset,
                        refused = c.refused,
                        timeouts = c.timeouts,
                        retransmits = c.retransmits,
                        probes = c.probes,
                        bad_frames = c.bad_frames,
                        bad_cookies = c.bad_cookies,
                        partial_checksums = c.partial_checksums,
                        "AF_XDP stack"
                    );
                    reported = c;
                }
                next_report = self.now + 10_000;
            }
            if received > 0 || !self.pending.is_empty() {
                idle = 0;
            } else {
                idle += 1;
                if idle >= SPINS {
                    idle = 0;
                    rx.wait(i32::try_from(TICK_MS).unwrap_or(10));
                }
            }
        }
    }

    fn receive(&mut self, frame: &[u8], wire: &mut impl Wire) {
        let Some(seg) = packet::parse(frame) else {
            self.counters.bad_frames += 1;
            return;
        };
        if seg.dst_port != self.listen.port || !self.listen.addrs.contains(&seg.dst_ip) {
            // Not this server's: the XDP program sends only its own here.
            return;
        }
        if seg.partial {
            self.counters.partial_checksums += 1;
        }
        let key = Key {
            peer: seg.src_ip,
            port: seg.src_port,
            local: seg.dst_ip,
        };
        if seg.flags & RST != 0 {
            // RFC 5961: a reset ends the connection only at the next
            // sequence number. Elsewhere in the window it may be forged, so
            // it is answered with a challenge ACK, which the client answers
            // with a reset at the right number if it meant one.
            let Some(conn) = self.conns.get_mut(&key) else {
                return;
            };
            let offset = diff(seg.seq, conn.rcv_nxt);
            if offset == 0 {
                self.conns.remove(&key);
                self.counters.reset += 1;
            } else if offset > 0 && offset < i32::from(conn.window()) {
                conn.ack_due = true;
                queue(&mut self.pending, key, conn);
            }
            return;
        }
        if seg.flags & SYN != 0 {
            if seg.flags & ACK != 0 {
                return;
            }
            if let Some(conn) = self.conns.get_mut(&key) {
                // RFC 5961's challenge ACK: if the client really started
                // again, it answers with a reset, and then its next SYN is
                // answered.
                conn.ack_due = true;
                queue(&mut self.pending, key, conn);
            } else if self.conns.len() >= self.listen.max_connections {
                // Unanswered, as if lost: the client tries again shortly.
                self.counters.refused += 1;
            } else {
                self.syn_ack(&seg, wire);
            }
            return;
        }
        if seg.flags & ACK == 0 {
            return;
        }
        let full = self.conns.len() >= self.listen.max_connections;
        let (site, now) = (self.site, self.now);
        let conn = match self.conns.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some(mss) = check_cookie(&self.cookies, &seg, now) else {
                    self.counters.bad_cookies += 1;
                    self.counters.reset += 1;
                    reset(&seg, wire);
                    return;
                };
                if full {
                    self.counters.refused += 1;
                    self.counters.reset += 1;
                    reset(&seg, wire);
                    return;
                }
                self.counters.opened += 1;
                self.next_id += 1;
                entry.insert(Conn::new(self.next_id, &seg, mss, now))
            }
        };
        let rexmit = conn.rexmit;
        conn.receive(&seg, site, now);
        if conn.rexmit && !rexmit {
            self.counters.retransmits += 1;
        }
        queue(&mut self.pending, key, conn);
    }

    /// Transmits for every connection with something to send. Those the
    /// wire had no room for stay in the queue.
    fn transmit(&mut self, wire: &mut impl Wire) {
        std::mem::swap(&mut self.pending, &mut self.spare);
        for i in 0..self.spare.len() {
            let key = self.spare[i];
            let Some(conn) = self.conns.get_mut(&key) else {
                continue;
            };
            if !conn.transmit(&key, self.listen.port, wire, self.now) {
                self.pending.push(key);
                continue;
            }
            conn.pending = false;
            if conn.closed() {
                self.conns.remove(&key);
                self.counters.closed += 1;
            } else if conn.timer_running() && !conn.timed {
                conn.timed = true;
                self.timed.push((key, conn.id));
            }
        }
        self.spare.clear();
    }

    /// Fires the timers that are due, looking only at the connections that
    /// have one running. Once every `IDLE_SCAN_MS`, it also looks at every
    /// connection, to close those that have heard nothing for `IDLE_MS` or
    /// have taken `REQUEST_MS` over a request.
    fn tick(&mut self, wire: &mut impl Wire) {
        let now = self.now;
        let mut dead = Vec::new();
        std::mem::swap(&mut self.timed, &mut self.spare_timed);
        for i in 0..self.spare_timed.len() {
            let (key, id) = self.spare_timed[i];
            let Some(conn) = self.conns.get_mut(&key).filter(|conn| conn.id == id) else {
                continue;
            };
            if conn.rto_at.is_some_and(|at| now >= at) {
                self.counters.timeouts += 1;
                if !conn.timeout(now) {
                    dead.push(key);
                    continue;
                }
                queue(&mut self.pending, key, conn);
            }
            if conn.persist_at.is_some_and(|at| now >= at) {
                self.counters.probes += 1;
                conn.persist_at = None;
                conn.probes += 1;
                conn.probe_due = true;
                conn.arm_persist(now);
                queue(&mut self.pending, key, conn);
            }
            if conn.timer_running() {
                self.timed.push((key, id));
            } else {
                conn.timed = false;
            }
        }
        self.spare_timed.clear();
        if now >= self.next_idle_scan {
            self.next_idle_scan = now + IDLE_SCAN_MS;
            for (key, conn) in &mut self.conns {
                let idle = now - conn.seen > IDLE_MS;
                let slow = !conn.fin_queued
                    && conn
                        .partial_since
                        .is_some_and(|since| now - since > REQUEST_MS);
                if !idle && !slow {
                    continue;
                }
                if conn.fin_queued || (idle && !conn.out.is_empty()) {
                    // Closing, or with responses still to deliver, and gone
                    // quiet.
                    dead.push(*key);
                } else {
                    // Close after whatever is queued, as a server does with
                    // a connection kept alive too long.
                    conn.finish();
                    conn.seen = now;
                    queue(&mut self.pending, *key, conn);
                }
            }
        }
        for key in dead {
            if let Some(conn) = self.conns.remove(&key) {
                self.counters.reset += 1;
                let fields = Fields {
                    src_mac: conn.local_mac,
                    dst_mac: conn.peer_mac,
                    src_ip: key.local,
                    dst_ip: key.peer,
                    src_port: self.listen.port,
                    dst_port: key.port,
                    seq: conn.snd_nxt,
                    ack: conn.rcv_nxt,
                    flags: RST | ACK,
                    window: 0,
                    mss: None,
                };
                wire.send(|frame| packet::write(frame, &fields, |_| 0));
            }
        }
    }

    fn syn_ack(&mut self, seg: &Segment, wire: &mut impl Wire) {
        let offered = seg.mss.unwrap_or(DEFAULT_MSS).min(self.listen.mss);
        let Some(index) = MSS_TABLE.iter().rposition(|&mss| mss <= offered) else {
            // Unanswered, as if lost.
            self.counters.refused += 1;
            return;
        };
        let index = len32(index);
        let isn = cookie(
            &self.cookies,
            seg,
            seg.seq,
            self.now / COOKIE_PERIOD_MS,
            index,
        );
        let fields = Fields {
            src_mac: seg.dst_mac,
            dst_mac: seg.src_mac,
            src_ip: seg.dst_ip,
            dst_ip: seg.src_ip,
            src_port: seg.dst_port,
            dst_port: seg.src_port,
            seq: isn,
            ack: seg.seq.wrapping_add(1),
            flags: SYN | ACK,
            window: WINDOW,
            mss: Some(self.listen.mss),
        };
        wire.send(|frame| packet::write(frame, &fields, |_| 0));
    }
}

/// Puts a connection on the list to transmit, once.
fn queue(pending: &mut Vec<Key>, key: Key, conn: &mut Conn) {
    if !conn.pending {
        conn.pending = true;
        pending.push(key);
    }
}

/// A SYN cookie: a keyed hash of the connection's addresses, the client's
/// initial sequence number, the time and the MSS, with the MSS's index in
/// the table in the low four bits.
fn cookie(key: &RandomState, seg: &Segment, isn: u32, period: u64, index: u32) -> u32 {
    let hash = key.hash_one((
        seg.src_ip,
        seg.src_port,
        seg.dst_ip,
        seg.dst_port,
        isn,
        period,
        index,
    ));
    ((hash >> 32) as u32 & !MSS_BITS) | index
}

/// The MSS an ACK's cookie carries, if this side made the cookie, in this
/// period or the last, for the SYN that the ACK completes.
fn check_cookie(key: &RandomState, seg: &Segment, now: u64) -> Option<u32> {
    let made = seg.ack.wrapping_sub(1);
    let isn = seg.seq.wrapping_sub(1);
    let index = made & MSS_BITS;
    let period = now / COOKIE_PERIOD_MS;
    [period, period.wrapping_sub(1)]
        .into_iter()
        .any(|period| cookie(key, seg, isn, period, index) == made)
        .then(|| u32::from(MSS_TABLE[index as usize]))
}

/// Answers an ACK for no connection with a reset, at the sequence number
/// the ACK expects.
fn reset(seg: &Segment, wire: &mut impl Wire) {
    let fields = Fields {
        src_mac: seg.dst_mac,
        dst_mac: seg.src_mac,
        src_ip: seg.dst_ip,
        dst_ip: seg.src_ip,
        src_port: seg.dst_port,
        dst_port: seg.src_port,
        seq: seg.ack,
        ack: 0,
        flags: RST,
        window: 0,
        mss: None,
    };
    wire.send(|frame| packet::write(frame, &fields, |_| 0));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::NanoWeb;

    const SERVER: [u8; 4] = [10, 77, 0, 1];
    const OTHER: [u8; 4] = [10, 77, 0, 3];
    const CLIENT: [u8; 4] = [10, 77, 0, 2];
    const PORT: u16 = 80;
    const ISN: u32 = 1000;

    /// The frames the stack sent.
    #[derive(Default)]
    struct Recorder {
        frames: Vec<Vec<u8>>,
    }

    impl Wire for Recorder {
        fn send(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> bool {
            let mut frame = vec![0; 2048];
            let len = write(&mut frame);
            frame.truncate(len);
            self.frames.push(frame);
            true
        }
    }

    /// A segment the stack sent.
    struct Sent {
        src_ip: [u8; 4],
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        mss: Option<u16>,
        payload: Vec<u8>,
    }

    impl Recorder {
        /// The segments sent since the last call.
        fn take(&mut self) -> Vec<Sent> {
            self.frames
                .drain(..)
                .map(|frame| {
                    let seg = packet::parse(&frame).expect("the stack's frames parse");
                    assert!(!seg.partial);
                    Sent {
                        src_ip: seg.src_ip,
                        seq: seg.seq,
                        ack: seg.ack,
                        flags: seg.flags,
                        window: seg.window,
                        mss: seg.mss,
                        payload: seg.payload.to_vec(),
                    }
                })
                .collect()
        }
    }

    /// A site with a short text file and 40 KB that nano-web does not
    /// compress.
    fn site() -> (tempfile::TempDir, Site) {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(dir.path().join("a.txt"), "hello").expect("write");
        let big: Vec<u8> = (0..10_000u32)
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        std::fs::write(dir.path().join("big.bin"), big).expect("write");
        let routes = NanoWeb::new();
        routes.populate_routes(dir.path(), "VITE_").expect("routes");
        let site = Site::new(&routes, false);
        (dir, site)
    }

    fn listen() -> Listen {
        Listen {
            port: PORT,
            addrs: vec![SERVER, OTHER],
            mss: MAX_MSS,
            max_connections: 8,
        }
    }

    fn key(port: u16) -> Key {
        Key {
            peer: CLIENT,
            port,
            local: SERVER,
        }
    }

    /// A frame from the client.
    #[expect(clippy::too_many_arguments, reason = "a segment's fields")]
    fn frame(
        dst: [u8; 4],
        port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
        mss: Option<u16>,
        payload: &[u8],
    ) -> Vec<u8> {
        let fields = Fields {
            src_mac: [2; 6],
            dst_mac: [4; 6],
            src_ip: CLIENT,
            dst_ip: dst,
            src_port: port,
            dst_port: PORT,
            seq,
            ack,
            flags,
            window,
            mss,
        };
        let mut frame = vec![0; 2048];
        let len = packet::write(&mut frame, &fields, |buf| {
            buf[..payload.len()].copy_from_slice(payload);
            payload.len()
        });
        frame.truncate(len);
        frame
    }

    /// Sends a SYN and returns what came back.
    fn syn(stack: &mut Stack, wire: &mut Recorder, port: u16, mss: Option<u16>) -> Vec<Sent> {
        stack.receive(&frame(SERVER, port, ISN, 0, SYN, u16::MAX, mss, &[]), wire);
        wire.take()
    }

    /// A client, keeping its side's sequence numbers.
    struct Client {
        port: u16,
        seq: u32,
        ack: u32,
        window: u16,
    }

    impl Client {
        /// Opens a connection: SYN, SYN-ACK, ACK.
        fn connect(stack: &mut Stack, wire: &mut Recorder, port: u16) -> Self {
            let sent = syn(stack, wire, port, Some(MAX_MSS));
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].flags, SYN | ACK);
            assert_eq!(sent[0].ack, ISN + 1);
            let mut client = Self {
                port,
                seq: ISN + 1,
                ack: sent[0].seq.wrapping_add(1),
                window: u16::MAX,
            };
            client.send(stack, wire, ACK, &[]);
            assert!(
                wire.frames.is_empty(),
                "nothing answers the handshake's ACK"
            );
            client
        }

        /// Sends a segment from where the client is, and lets the stack send
        /// what it calls for.
        fn send(&mut self, stack: &mut Stack, wire: &mut Recorder, flags: u8, payload: &[u8]) {
            let frame = frame(
                SERVER,
                self.port,
                self.seq,
                self.ack,
                flags,
                self.window,
                None,
                payload,
            );
            stack.receive(&frame, wire);
            self.seq = self
                .seq
                .wrapping_add(len32(payload.len()) + u32::from(flags & FIN != 0));
            stack.transmit(wire);
        }

        /// Acknowledges everything before `ack`.
        fn ack(&mut self, stack: &mut Stack, wire: &mut Recorder, ack: u32) {
            self.ack = ack;
            self.send(stack, wire, ACK, &[]);
        }
    }

    /// Moves the stack's clock to `now` and fires its timers.
    fn tick(stack: &mut Stack, wire: &mut Recorder, now: u64) {
        stack.now = now;
        stack.tick(wire);
        stack.transmit(wire);
    }

    const GET_A: &[u8] = b"GET /a.txt HTTP/1.1\r\n\r\n";
    const GET_BIG: &[u8] = b"GET /big.bin HTTP/1.1\r\n\r\n";

    #[test]
    fn a_cookie_opens_a_connection_and_a_request_is_answered() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let sent = syn(&mut stack, &mut wire, 40_000, Some(MAX_MSS));
        assert_eq!(sent[0].mss, Some(MAX_MSS));
        assert_eq!(sent[0].window, WINDOW);
        assert_eq!(stack.conns.len(), 0, "a SYN keeps no state");

        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_A);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].seq, client.ack);
        assert_eq!(sent[0].ack, client.seq);
        assert_eq!(sent[0].flags, ACK | PSH);
        assert!(sent[0].payload.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(sent[0].payload.ends_with(b"\r\n\r\nhello"));

        // Both sides close, and nothing is left.
        let end = sent[0].seq.wrapping_add(len32(sent[0].payload.len()));
        client.ack(&mut stack, &mut wire, end);
        client.send(&mut stack, &mut wire, ACK | FIN, &[]);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].flags, ACK | FIN);
        assert_eq!(sent[0].ack, client.seq);
        client.ack(&mut stack, &mut wire, end + 1);
        assert_eq!(stack.conns.len(), 0);
        assert_eq!(stack.counters.closed, 1);
    }

    #[test]
    fn the_cookie_covers_the_clients_sequence_number_and_carries_the_mss() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let sent = syn(&mut stack, &mut wire, 40_000, Some(1400));
        let cookie = sent[0].seq;

        // The handshake's ACK was lost and the request's first segment
        // too: the second cannot open the connection partway through.
        let late = frame(
            SERVER,
            40_000,
            ISN + 1 + 50,
            cookie + 1,
            ACK,
            1000,
            None,
            b"x",
        );
        stack.receive(&late, &mut wire);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].flags, RST);
        assert_eq!(sent[0].seq, cookie + 1);
        assert_eq!(stack.conns.len(), 0);
        assert_eq!(stack.counters.bad_cookies, 1);

        let ack = frame(SERVER, 40_000, ISN + 1, cookie + 1, ACK, 1000, None, &[]);
        stack.receive(&ack, &mut wire);
        assert_eq!(stack.conns[&key(40_000)].mss, 1400);

        // What a client offers is capped at what the link takes, and read
        // down to the next MSS in the table.
        let mut stack = Stack::new(
            Listen {
                mss: 1410,
                ..listen()
            },
            &site,
        );
        for (offered, expected) in [(Some(1460), 1410), (Some(1405), 1400), (None, 536)] {
            let sent = syn(&mut stack, &mut wire, 40_001, offered);
            assert_eq!(sent[0].mss, Some(1410));
            let ack = frame(
                SERVER,
                40_001,
                ISN + 1,
                sent[0].seq + 1,
                ACK,
                1000,
                None,
                &[],
            );
            stack.receive(&ack, &mut wire);
            assert_eq!(stack.conns[&key(40_001)].mss, expected, "{offered:?}");
            stack.conns.clear();
        }
        // Too small to be worth answering.
        assert_eq!(
            syn(&mut stack, &mut wire, 40_002, Some(MIN_MSS - 1)).len(),
            0
        );
        assert_eq!(stack.counters.refused, 1);
    }

    #[test]
    fn segments_are_no_larger_than_the_mss() {
        let (_dir, site) = site();
        let mut stack = Stack::new(
            Listen {
                mss: 1410,
                ..listen()
            },
            &site,
        );
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_BIG);
        let sent = wire.take();
        assert_eq!(sent.len(), INITIAL_SEGMENTS as usize);
        assert!(sent.iter().all(|seg| seg.payload.len() == 1410));
    }

    #[test]
    fn only_the_served_addresses_are_answered() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let other = frame(OTHER, 40_000, ISN, 0, SYN, u16::MAX, None, &[]);
        stack.receive(&other, &mut wire);
        assert_eq!(wire.take()[0].src_ip, OTHER);
        let elsewhere = frame([10, 77, 0, 9], 40_000, ISN, 0, SYN, u16::MAX, None, &[]);
        stack.receive(&elsewhere, &mut wire);
        assert_eq!(wire.frames.len(), 0);
    }

    #[test]
    fn past_the_cap_new_connections_are_refused() {
        let (_dir, site) = site();
        let mut stack = Stack::new(
            Listen {
                max_connections: 1,
                ..listen()
            },
            &site,
        );
        let mut wire = Recorder::default();
        let first = syn(&mut stack, &mut wire, 40_000, None)[0].seq;
        let second = syn(&mut stack, &mut wire, 40_001, None)[0].seq;
        stack.receive(
            &frame(SERVER, 40_000, ISN + 1, first + 1, ACK, 1000, None, &[]),
            &mut wire,
        );
        assert_eq!(stack.conns.len(), 1);
        stack.receive(
            &frame(SERVER, 40_001, ISN + 1, second + 1, ACK, 1000, None, &[]),
            &mut wire,
        );
        assert_eq!(wire.take()[0].flags, RST);
        assert_eq!(syn(&mut stack, &mut wire, 40_002, None).len(), 0);
        assert_eq!(stack.conns.len(), 1);
        assert_eq!(stack.counters.refused, 2);
    }

    #[test]
    fn a_reset_ends_a_connection_only_at_the_next_sequence_number() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let client = Client::connect(&mut stack, &mut wire, 40_000);
        let reset = |seq| frame(SERVER, 40_000, seq, 0, RST, 0, None, &[]);

        // In the window but not at its start: perhaps forged, so challenged.
        stack.receive(&reset(client.seq + 5), &mut wire);
        stack.transmit(&mut wire);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].flags, sent[0].ack), (ACK, client.seq));
        // Outside it: dropped.
        stack.receive(&reset(client.seq.wrapping_sub(1)), &mut wire);
        stack.receive(&reset(client.seq + 100_000), &mut wire);
        stack.transmit(&mut wire);
        assert_eq!(wire.frames.len(), 0);
        // A SYN for a connection that exists is challenged too.
        stack.receive(
            &frame(SERVER, 40_000, 7, 0, SYN, u16::MAX, None, &[]),
            &mut wire,
        );
        stack.transmit(&mut wire);
        assert_eq!(wire.take()[0].flags, ACK);
        assert_eq!(stack.conns.len(), 1);

        stack.receive(&reset(client.seq), &mut wire);
        assert_eq!(stack.conns.len(), 0);
        assert_eq!(wire.frames.len(), 0);
    }

    #[test]
    fn a_shut_window_is_probed_for_as_long_as_the_client_answers() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.window = 0;
        client.send(&mut stack, &mut wire, ACK | PSH, GET_A);
        // The request is acknowledged, and its response waits.
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].payload.len(), 0);
        assert_eq!(sent[0].ack, client.seq);

        let mut waits = Vec::new();
        let mut now = 0;
        for _ in 0..20 {
            let at = stack.conns[&key(40_000)].persist_at.expect("persist timer");
            waits.push(at - now);
            now = at;
            tick(&mut stack, &mut wire, now);
            let sent = wire.take();
            assert_eq!(sent.len(), 1, "one probe");
            assert_eq!(sent[0].seq, client.ack.wrapping_sub(1));
            assert_eq!(sent[0].payload.len(), 0);
            // The client answers, its window still shut.
            client.ack(&mut stack, &mut wire, client.ack);
            assert_eq!(wire.frames.len(), 0);
        }
        assert_eq!(waits[..4], [1000, 2000, 4000, 8000]);
        assert_eq!(waits[19], MAX_RTO_MS);
        let conn = &stack.conns[&key(40_000)];
        assert_eq!((conn.retries, conn.rto_at), (0, None));

        // Once it opens, the response goes.
        client.window = u16::MAX;
        client.ack(&mut stack, &mut wire, client.ack);
        let sent = wire.take();
        assert!(sent[0].payload.starts_with(b"HTTP/1.1 200 OK\r\n"));
        assert!(stack.conns[&key(40_000)].persist_at.is_none());

        // A window that shuts with data past it in flight is probed too,
        // rather than the data being counted as lost.
        let conn = stack.conns.get_mut(&key(40_000)).expect("connection");
        conn.snd_wnd = 0;
        assert!(conn.timeout(now));
        assert_eq!(conn.retries, 0);
        assert!(conn.persist_at.is_some());
    }

    #[test]
    fn a_lost_segment_is_sent_again_alone_and_recovered_from() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_BIG);
        let first = wire.take();
        assert_eq!(first.len(), INITIAL_SEGMENTS as usize);
        let una = first[0].seq;
        let mss = u32::from(MAX_MSS);

        // The first arrives; slow start sends two more.
        client.ack(&mut stack, &mut wire, una + mss);
        assert_eq!(wire.take().len(), 2);

        // The second was lost. The first two duplicate ACKs each let a new
        // segment out, past the window (limited transmit), and the third
        // sends the lost one again, alone.
        for n in 12..14 {
            client.ack(&mut stack, &mut wire, una + mss);
            let sent = wire.take();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].seq, una + n * mss);
        }
        client.ack(&mut stack, &mut wire, una + mss);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].seq, una + mss);
        assert_eq!(len32(sent[0].payload.len()), mss);
        assert_eq!(stack.counters.retransmits, 1);
        let conn = &stack.conns[&key(40_000)];
        assert!(conn.recovering);
        let recover = conn.recover;
        assert_eq!(recover, una + 14 * mss);
        assert_eq!(conn.snd_nxt, recover, "no going back");

        // The third was lost too: the ACK that the resent one brings is
        // partial, and sends the third again.
        client.ack(&mut stack, &mut wire, una + 2 * mss);
        let sent = wire.take();
        assert_eq!(sent[0].seq, una + 2 * mss);
        assert!(sent.iter().skip(1).all(|seg| seg.seq >= recover));
        assert!(stack.conns[&key(40_000)].recovering);

        // Everything before the loss has arrived. The window was halved from
        // the eleven segments in flight before limited transmit sent two.
        client.ack(&mut stack, &mut wire, recover);
        let conn = &stack.conns[&key(40_000)];
        assert!(!conn.recovering);
        assert!(conn.cwnd <= conn.ssthresh);
        assert_eq!(conn.ssthresh, 11 * mss / 2);
    }

    #[test]
    fn timeouts_go_back_and_give_up_after_eight() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_BIG);
        let una = wire.take()[0].seq;
        // An RTT sample of 10 ms sets the RTO to its floor.
        stack.now = 10;
        client.ack(&mut stack, &mut wire, una + u32::from(MAX_MSS));
        wire.take();
        let una = una + u32::from(MAX_MSS);

        let mut rto = MIN_RTO_MS;
        for _ in 0..MAX_RETRIES {
            let at = stack.conns[&key(40_000)].rto_at.expect("RTO timer");
            assert_eq!(at - stack.now, rto);
            tick(&mut stack, &mut wire, at);
            let sent = wire.take();
            assert_eq!(sent.len(), 1, "the window is one segment");
            assert_eq!(sent[0].seq, una);
            rto *= 2;
        }
        let at = stack.conns[&key(40_000)].rto_at.expect("RTO timer");
        tick(&mut stack, &mut wire, at);
        let sent = wire.take();
        assert_eq!(sent[0].flags, RST | ACK);
        assert_eq!(stack.conns.len(), 0);
        assert_eq!(stack.counters.timeouts, u64::from(MAX_RETRIES) + 1);
    }

    #[test]
    fn idle_connections_and_slow_requests_are_closed() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_A);
        let sent = wire.take();
        let end = sent[0].seq.wrapping_add(len32(sent[0].payload.len()));
        client.ack(&mut stack, &mut wire, end);

        tick(&mut stack, &mut wire, IDLE_MS + IDLE_SCAN_MS);
        let sent = wire.take();
        assert_eq!(sent.len(), 1);
        assert_eq!((sent[0].seq, sent[0].flags), (end, ACK | FIN));
        client.ack(&mut stack, &mut wire, end + 1);
        client.send(&mut stack, &mut wire, ACK | FIN, &[]);
        assert_eq!(stack.conns.len(), 0);
        wire.take();

        // A request that never finishes arriving.
        let mut client = Client::connect(&mut stack, &mut wire, 40_001);
        client.send(&mut stack, &mut wire, ACK, &GET_A[..10]);
        wire.take();
        let since = stack.now;
        tick(&mut stack, &mut wire, since + REQUEST_MS);
        assert_eq!(wire.frames.len(), 0);
        tick(&mut stack, &mut wire, since + REQUEST_MS + IDLE_SCAN_MS);
        let sent = wire.take();
        assert_eq!(sent[0].flags, ACK | FIN);
        assert_eq!(stack.conns[&key(40_001)].partial.len(), 0);
    }

    #[test]
    fn the_timer_list_drops_connections_that_have_gone() {
        let (_dir, site) = site();
        let mut stack = Stack::new(listen(), &site);
        let mut wire = Recorder::default();
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_A);
        wire.take();
        assert_eq!(stack.timed.len(), 1);
        let reset = frame(SERVER, 40_000, client.seq, 0, RST, 0, None, &[]);
        stack.receive(&reset, &mut wire);
        assert_eq!(stack.conns.len(), 0);

        // The same addresses again: a new connection, whose timer is its own.
        let mut client = Client::connect(&mut stack, &mut wire, 40_000);
        client.send(&mut stack, &mut wire, ACK | PSH, GET_A);
        assert_eq!(stack.timed.len(), 2);
        tick(&mut stack, &mut wire, 1);
        assert_eq!(stack.timed.len(), 1);
        assert_eq!(stack.timed[0].1, stack.conns[&key(40_000)].id);
    }

    /// The segment that completes a handshake, for testing a connection
    /// alone.
    fn segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Segment<'_> {
        Segment {
            src_mac: [2; 6],
            dst_mac: [4; 6],
            src_ip: CLIENT,
            dst_ip: SERVER,
            src_port: 40_000,
            dst_port: PORT,
            seq,
            ack,
            flags,
            window: u16::MAX,
            mss: None,
            partial: false,
            payload,
        }
    }

    const SERVER_ISN: u32 = 5000;

    #[test]
    fn windows_from_older_segments_are_ignored() {
        let handshake = segment(ISN + 1, SERVER_ISN + 1, ACK, &[]);
        let mut conn = Conn::new(1, &handshake, 1460, 0);
        let mut later = segment(ISN + 101, SERVER_ISN + 1, ACK, &[]);
        later.window = 5000;
        assert!(conn.acknowledge(&later, 0));
        assert_eq!(conn.snd_wnd, 5000);
        let mut earlier = segment(ISN + 1, SERVER_ISN + 1, ACK, &[]);
        earlier.window = 0;
        assert!(conn.acknowledge(&earlier, 0));
        assert_eq!(conn.snd_wnd, 5000);
    }

    #[test]
    fn a_full_queue_stops_answering_until_it_drains() {
        let dir = tempfile::tempdir().expect("temp dir");
        // 600 KB of a type nano-web does not compress: two responses fill
        // the queue.
        let body: Vec<u8> = (0..150_000u32)
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        std::fs::write(dir.path().join("big.bin"), &body).expect("write");
        let routes = NanoWeb::new();
        routes.populate_routes(dir.path(), "VITE_").expect("routes");
        let site = Site::new(&routes, false);

        let handshake = segment(ISN + 1, SERVER_ISN + 1, ACK, &[]);
        let mut conn = Conn::new(1, &handshake, 1460, 0);
        let three = GET_BIG.repeat(3);
        conn.receive(
            &segment(ISN + 1, SERVER_ISN + 1, ACK | PSH, &three),
            &site,
            0,
        );
        let responses = |conn: &Conn| {
            conn.out
                .iter()
                .filter(|slice| slice.starts_with(b"HTTP/1.1 "))
                .count()
        };
        assert_eq!(responses(&conn), 2);
        assert!(conn.stalled);

        // A request that arrives meanwhile waits too, in the window.
        let window = conn.window();
        let rcv_nxt = conn.rcv_nxt;
        conn.receive(
            &segment(rcv_nxt, SERVER_ISN + 1, ACK | PSH, GET_BIG),
            &site,
            0,
        );
        assert_eq!(conn.rcv_nxt, rcv_nxt.wrapping_add(len32(GET_BIG.len())));
        assert_eq!(
            conn.window(),
            window - u16::try_from(GET_BIG.len()).expect("short")
        );

        // So does the client's FIN: its requests are answered first.
        conn.receive(
            &segment(conn.rcv_nxt, SERVER_ISN + 1, ACK | FIN, &[]),
            &site,
            0,
        );
        assert!(conn.peer_fin && !conn.fin_queued);

        // Once the first response is sent and acknowledged, the third
        // request is answered, the fourth waits, and the client is told the
        // window has opened.
        let first = len32(conn.out[0].len() + conn.out[1].len());
        conn.snd_nxt = conn.snd_una.wrapping_add(first);
        conn.snd_max = conn.snd_nxt;
        conn.ack_due = false;
        conn.receive(&segment(conn.rcv_nxt, conn.snd_max, ACK, &[]), &site, 0);
        assert_eq!(responses(&conn), 2);
        assert!(conn.stalled);
        assert_eq!(conn.partial, GET_BIG);
        assert!(conn.ack_due);
        assert!(!conn.fin_queued);

        // Then the fourth, and the FIN after it.
        let first = len32(conn.out[0].len() + conn.out[1].len());
        conn.snd_nxt = conn.snd_una.wrapping_add(first);
        conn.snd_max = conn.snd_nxt;
        conn.receive(&segment(conn.rcv_nxt, conn.snd_max, ACK, &[]), &site, 0);
        assert!(!conn.stalled && conn.partial.is_empty());
        assert!(conn.fin_queued);
    }

    #[test]
    fn old_and_empty_segments_are_answered() {
        let (_dir, site) = site();
        let handshake = segment(ISN + 1, SERVER_ISN + 1, ACK, &[]);
        let mut conn = Conn::new(1, &handshake, 1460, 0);

        // A pure ACK in order needs no answer.
        conn.receive(&segment(ISN + 1, SERVER_ISN + 1, ACK, &[]), &site, 0);
        assert!(!conn.ack_due);
        // A window probe or keepalive repeats the byte before the next.
        conn.receive(&segment(ISN, SERVER_ISN + 1, ACK, &[]), &site, 0);
        assert!(conn.ack_due);
    }
}

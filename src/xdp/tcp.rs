//! TCP for a server whose every response exists before anyone asks for it.
//!
//! - **No send buffer.** A connection queues `&'static` responses. Everything
//!   unacknowledged is a range of those bytes, so sending is copying a slice
//!   into a frame, and retransmitting is copying it again.
//! - **No handshake state.** A SYN is answered with a SYN cookie, and a
//!   connection exists only once the client's ACK carries a valid one.
//! - **Little else.** No window scaling, SACK or timestamps, so neither side
//!   has more than 64 KB in flight.
//!   Slow start from ten segments, go-back-N on a timeout or three duplicate
//!   ACKs, Karn's RTT estimate with a 200 ms floor. Segments that arrive out
//!   of order are dropped and re-requested, and there is no `TIME_WAIT`.
//! - **Bounded.** Once a megabyte of responses is queued, a connection stops
//!   answering until the queue drains. Requests wait in its receive window,
//!   which closes as they fill it, so a client that pipelines faster than it
//!   reads is made to wait.

use super::http::Site;
use super::packet::{self, ACK, FIN, Fields, PSH, RST, SYN, Segment};
use super::xsk::{Rx, Tx};
use anyhow::Result;
use rustc_hash::FxHashMap;
use std::collections::VecDeque;
use std::hash::{BuildHasher, RandomState};
use std::time::Instant;
use tracing::info;

/// The MSS values a SYN cookie can carry in its low two bits.
const MSS_TABLE: [u16; 4] = [536, 1220, 1440, 1460];
/// The MSS offered: a 1500-byte MTU less the IPv4 and TCP headers.
const OWN_MSS: u16 = 1460;
/// The receive buffer: requests not yet answered, and the start of one still
/// arriving. Without window scaling it can be no larger.
const WINDOW: u16 = u16::MAX;
const INITIAL_SEGMENTS: u32 = 10;
const INITIAL_RTO_MS: u64 = 1000;
const MIN_RTO_MS: u64 = 200;
const MAX_RTO_MS: u64 = 60_000;
/// Timeouts in a row before a connection is reset.
const MAX_RETRIES: u32 = 8;
/// A connection that hears nothing for this long is dropped.
const IDLE_MS: u64 = 120_000;
/// How often the timers are checked.
const TICK_MS: u64 = 10;
/// Empty passes over the rings before the thread sleeps until a frame comes.
const SPINS: u32 = 256;
/// How long a SYN cookie's time counter lasts; a cookie is good for two.
const COOKIE_PERIOD_MS: u64 = 64_000;
/// Bytes of responses a connection queues before it stops answering.
const QUEUE_BYTES: u32 = 1 << 20;

/// A connection's addresses. The local port is the server's.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    peer: [u8; 4],
    port: u16,
    local: [u8; 4],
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
    cwnd: u32,
    ssthresh: u32,
    /// Responses not yet acknowledged. `out_seq` is the sequence number of
    /// the first byte, and a FIN follows the last when `fin_queued`.
    out: VecDeque<&'static [u8]>,
    out_seq: u32,
    out_len: u32,
    fin_queued: bool,
    dupacks: u8,
    /// Send one segment even if the window has no room: a retransmission
    /// after a timeout, or a probe of a closed window.
    probe: bool,

    rcv_nxt: u32,
    peer_fin: bool,
    /// The start of a request still arriving, or requests not yet answered.
    partial: Vec<u8>,
    /// `partial` holds requests that wait for the queue to drain below
    /// `QUEUE_BYTES`.
    stalled: bool,
    ack_due: bool,

    rto: u64,
    rto_at: Option<u64>,
    retries: u32,
    srtt: Option<u64>,
    rttvar: u64,
    /// The segment being timed for an RTT sample: acknowledged once the ACK
    /// reaches `rtt_seq`.
    rtt_seq: u32,
    rtt_at: Option<u64>,
    seen: u64,
    pending: bool,
}

impl Conn {
    /// A connection from the handshake's ACK.
    fn new(seg: &Segment, mss: u32, now: u64) -> Self {
        Self {
            peer_mac: seg.src_mac,
            local_mac: seg.dst_mac,
            mss,
            snd_una: seg.ack,
            snd_nxt: seg.ack,
            snd_max: seg.ack,
            snd_wnd: u32::from(seg.window),
            cwnd: INITIAL_SEGMENTS * mss,
            ssthresh: u32::MAX,
            out: VecDeque::new(),
            out_seq: seg.ack,
            out_len: 0,
            fin_queued: false,
            dupacks: 0,
            probe: false,
            rcv_nxt: seg.seq,
            peer_fin: false,
            partial: Vec::new(),
            stalled: false,
            ack_due: false,
            rto: INITIAL_RTO_MS,
            rto_at: None,
            retries: 0,
            srtt: None,
            rttvar: 0,
            rtt_seq: 0,
            rtt_at: None,
            seen: now,
            pending: false,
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

    /// Takes in a segment of this connection.
    fn receive(&mut self, seg: &Segment, site: &Site, now: u64) {
        self.seen = now;
        if !self.acknowledge(seg, now) {
            return;
        }
        if self.stalled && self.out_len < QUEUE_BYTES {
            // The queue has drained: answer the requests that waited, and
            // tell the client the window has opened.
            self.requests(&[], site);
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
                self.requests(data, site);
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
                self.fin_queued = true;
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
        let window = u32::from(seg.window);
        if acked == 0 {
            let duplicate = seg.payload.is_empty()
                && seg.flags & FIN == 0
                && window == self.snd_wnd
                && self.snd_max != self.snd_una;
            self.snd_wnd = window;
            if duplicate {
                self.dupacks = self.dupacks.saturating_add(1);
                if self.dupacks == 3 {
                    // Three in a row: a segment was lost. Halve the window
                    // and send everything again from the hole.
                    self.ssthresh = (self.snd_max.wrapping_sub(self.snd_una) / 2).max(2 * self.mss);
                    self.cwnd = self.ssthresh;
                    self.snd_nxt = self.snd_una;
                    self.rtt_at = None;
                    self.probe = true;
                }
            }
            return true;
        }

        let acked = acked.unsigned_abs();
        self.snd_una = seg.ack;
        self.snd_wnd = window;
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
        if let Some(at) = self.rtt_at
            && diff(seg.ack, self.rtt_seq) >= 0
        {
            self.sample(now - at);
            self.rtt_at = None;
        }
        self.cwnd = if self.cwnd < self.ssthresh {
            self.cwnd + acked.min(2 * self.mss)
        } else {
            self.cwnd + (self.mss * self.mss / self.cwnd).max(1)
        }
        .min(1 << 20);
        self.dupacks = 0;
        self.retries = 0;
        self.rto_at = (self.snd_una != self.snd_max).then_some(now + self.rto);
        true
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
    fn requests(&mut self, data: &[u8], site: &Site) {
        let mut partial = std::mem::take(&mut self.partial);
        let pending = if partial.is_empty() {
            data
        } else {
            partial.extend_from_slice(data);
            &partial
        };
        let room = QUEUE_BYTES.saturating_sub(self.out_len) as usize;
        let answered = site.answer(pending, room, |response| {
            self.out.push_back(response);
            self.out_len += len32(response.len());
        });
        let unanswered = pending.len() > answered.consumed;
        self.stalled = !answered.close && unanswered && self.out_len >= QUEUE_BYTES;
        if answered.close {
            self.fin_queued = true;
            partial.clear();
        } else if partial.is_empty() {
            partial.extend_from_slice(&data[answered.consumed..]);
        } else {
            partial.drain(..answered.consumed);
        }
        self.partial = partial;
    }

    /// The retransmission timer went off. False if the connection is to be
    /// given up on.
    fn timeout(&mut self, now: u64) -> bool {
        self.retries += 1;
        if self.retries > MAX_RETRIES {
            return false;
        }
        let in_flight = self.snd_max.wrapping_sub(self.snd_una);
        self.ssthresh = (in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        self.snd_nxt = self.snd_una;
        self.rto = (self.rto * 2).min(MAX_RTO_MS);
        self.rto_at = Some(now + self.rto);
        self.rtt_at = None;
        self.dupacks = 0;
        self.probe = true;
        true
    }

    /// Sends what the windows allow, and an ACK if one is owed and nothing
    /// carried it. False if the TX ring is full, with the rest left to send.
    fn transmit(&mut self, key: &Key, port: u16, tx: &mut Tx, now: u64) -> bool {
        loop {
            let offset = self.snd_nxt.wrapping_sub(self.out_seq);
            let unsent = self.out_len.saturating_sub(offset);
            let fin_unsent = self.fin_queued && diff(self.snd_nxt, self.fin_seq()) <= 0;
            if unsent == 0 && !fin_unsent {
                break;
            }
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una);
            let room = if self.probe {
                self.mss
            } else {
                self.snd_wnd.min(self.cwnd).saturating_sub(in_flight)
            };
            let len = unsent.min(self.mss).min(room);
            if len == 0 && unsent > 0 {
                // The window is shut. Make sure the timer will probe it.
                if self.rto_at.is_none() {
                    self.rto_at = Some(now + self.rto);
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
            if !tx.send(|frame| self.write(frame, key, port, seq, flags, len)) {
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
            self.probe = false;
            self.ack_due = false;
            if self.rto_at.is_none() {
                self.rto_at = Some(now + self.rto);
            }
        }
        if self.ack_due {
            if !tx.send(|frame| self.write(frame, key, port, self.snd_nxt, ACK, 0)) {
                return false;
            }
            self.ack_due = false;
        }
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
    timeouts: u64,
    bad_frames: u64,
    bad_cookies: u64,
}

pub struct Stack<'a> {
    port: u16,
    site: &'a Site,
    conns: FxHashMap<Key, Conn>,
    /// Connections with something to send, in the order they got it.
    pending: Vec<Key>,
    spare: Vec<Key>,
    cookies: RandomState,
    start: Instant,
    now: u64,
    counters: Counters,
}

impl<'a> Stack<'a> {
    pub fn new(port: u16, site: &'a Site) -> Self {
        Self {
            port,
            site,
            conns: FxHashMap::default(),
            pending: Vec::new(),
            spare: Vec::new(),
            cookies: RandomState::new(),
            start: Instant::now(),
            now: 0,
            counters: Counters::default(),
        }
    }

    /// Serves until the process ends: takes in a batch of frames, sends what
    /// they called for, checks the timers, and sleeps in `poll` once the rings
    /// have been empty for a while.
    pub fn run(&mut self, rx: &mut Rx, tx: &mut Tx) -> Result<()> {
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
                        timeouts = c.timeouts,
                        bad_frames = c.bad_frames,
                        bad_cookies = c.bad_cookies,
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

    fn receive(&mut self, frame: &[u8], tx: &mut Tx) {
        let Some(seg) = packet::parse(frame) else {
            self.counters.bad_frames += 1;
            return;
        };
        if seg.dst_port != self.port {
            return;
        }
        let key = Key {
            peer: seg.src_ip,
            port: seg.src_port,
            local: seg.dst_ip,
        };
        if seg.flags & RST != 0 {
            if let Some(conn) = self.conns.get(&key)
                && diff(seg.seq, conn.rcv_nxt) >= 0
                && diff(seg.seq, conn.rcv_nxt) < i32::from(WINDOW)
            {
                self.conns.remove(&key);
                self.counters.closed += 1;
            }
            return;
        }
        if seg.flags & SYN != 0 {
            if seg.flags & ACK != 0 {
                return;
            }
            if self.conns.contains_key(&key) {
                // RFC 5961's challenge ACK: if the client really started
                // again, it answers with a reset, and then its next SYN is
                // answered.
                self.mark(key, |conn| conn.ack_due = true);
            } else {
                self.syn_ack(&seg, tx);
            }
            return;
        }
        if seg.flags & ACK == 0 {
            return;
        }
        if !self.conns.contains_key(&key) {
            let Some(mss) = self.check_cookie(&seg) else {
                self.counters.bad_cookies += 1;
                self.reset(&seg, tx);
                return;
            };
            self.conns.insert(key, Conn::new(&seg, mss, self.now));
            self.counters.opened += 1;
        }
        let (site, now) = (self.site, self.now);
        self.mark(key, |conn| conn.receive(&seg, site, now));
    }

    /// Runs `f` on a connection and puts it in the queue to transmit.
    fn mark(&mut self, key: Key, f: impl FnOnce(&mut Conn)) {
        let Some(conn) = self.conns.get_mut(&key) else {
            return;
        };
        f(conn);
        if !conn.pending {
            conn.pending = true;
            self.pending.push(key);
        }
    }

    /// Transmits for every connection with something to send. Those the TX
    /// ring had no room for stay in the queue.
    fn transmit(&mut self, tx: &mut Tx) {
        std::mem::swap(&mut self.pending, &mut self.spare);
        for i in 0..self.spare.len() {
            let key = self.spare[i];
            let Some(conn) = self.conns.get_mut(&key) else {
                continue;
            };
            if !conn.transmit(&key, self.port, tx, self.now) {
                self.pending.push(key);
                continue;
            }
            conn.pending = false;
            if conn.closed() {
                self.conns.remove(&key);
                self.counters.closed += 1;
            }
        }
        self.spare.clear();
    }

    /// Fires the retransmission timers that are due, and drops idle
    /// connections.
    fn tick(&mut self, tx: &mut Tx) {
        let now = self.now;
        let mut dead = Vec::new();
        for (key, conn) in &mut self.conns {
            if now - conn.seen > IDLE_MS {
                dead.push(*key);
            } else if conn.rto_at.is_some_and(|at| now >= at) {
                self.counters.timeouts += 1;
                if conn.timeout(now) {
                    if !conn.pending {
                        conn.pending = true;
                        self.pending.push(*key);
                    }
                } else {
                    dead.push(*key);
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
                    src_port: self.port,
                    dst_port: key.port,
                    seq: conn.snd_nxt,
                    ack: conn.rcv_nxt,
                    flags: RST | ACK,
                    window: 0,
                    mss: None,
                };
                tx.send(|frame| packet::write(frame, &fields, |_| 0));
            }
        }
    }

    /// The cookie for a connection's addresses in one period: the top 30 bits
    /// of a keyed hash, with the MSS index in the bottom two.
    fn cookie(&self, seg: &Segment, period: u64) -> u32 {
        let hash =
            self.cookies
                .hash_one((seg.src_ip, seg.src_port, seg.dst_ip, seg.dst_port, period));
        (hash >> 32) as u32 & !3
    }

    fn syn_ack(&mut self, seg: &Segment, tx: &mut Tx) {
        let offered = seg.mss.unwrap_or(MSS_TABLE[0]);
        let index = MSS_TABLE
            .iter()
            .rposition(|&mss| mss <= offered)
            .unwrap_or(0);
        let isn = self.cookie(seg, self.now / COOKIE_PERIOD_MS) | len32(index);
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
            mss: Some(OWN_MSS),
        };
        tx.send(|frame| packet::write(frame, &fields, |_| 0));
    }

    /// The MSS an ACK's cookie carries, if the cookie is one this side made
    /// in this period or the last.
    fn check_cookie(&self, seg: &Segment) -> Option<u32> {
        let cookie = seg.ack.wrapping_sub(1);
        let period = self.now / COOKIE_PERIOD_MS;
        [period, period.wrapping_sub(1)]
            .into_iter()
            .any(|period| self.cookie(seg, period) == cookie & !3)
            .then(|| u32::from(MSS_TABLE[(cookie & 3) as usize]))
    }

    /// Answers a segment for no connection with a reset, unless it is one.
    fn reset(&mut self, seg: &Segment, tx: &mut Tx) {
        self.counters.reset += 1;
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
        tx.send(|frame| packet::write(frame, &fields, |_| 0));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::NanoWeb;

    const CLIENT_ISN: u32 = 1000;
    const SERVER_ISN: u32 = 5000;

    fn segment(seq: u32, ack: u32, flags: u8, payload: &[u8]) -> Segment<'_> {
        Segment {
            src_mac: [2; 6],
            dst_mac: [4; 6],
            src_ip: [10, 77, 0, 2],
            dst_ip: [10, 77, 0, 1],
            src_port: 40_000,
            dst_port: 80,
            seq,
            ack,
            flags,
            window: u16::MAX,
            mss: None,
            payload,
        }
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
        let request = b"GET /big.bin HTTP/1.1\r\n\r\n";

        let handshake = segment(CLIENT_ISN + 1, SERVER_ISN + 1, ACK, &[]);
        let mut conn = Conn::new(&handshake, 1460, 0);
        let three = request.repeat(3);
        conn.receive(
            &segment(CLIENT_ISN + 1, SERVER_ISN + 1, ACK | PSH, &three),
            &site,
            0,
        );
        assert_eq!(conn.out.len(), 2);
        assert!(conn.stalled);

        // A request that arrives meanwhile waits too, in the window.
        let window = conn.window();
        let rcv_nxt = conn.rcv_nxt;
        conn.receive(
            &segment(rcv_nxt, SERVER_ISN + 1, ACK | PSH, request),
            &site,
            0,
        );
        assert_eq!(conn.rcv_nxt, rcv_nxt.wrapping_add(len32(request.len())));
        assert_eq!(
            conn.window(),
            window - u16::try_from(request.len()).expect("short")
        );
        assert_eq!(conn.out.len(), 2);

        // Once the first response is sent and acknowledged, the third
        // request is answered, the fourth waits, and the client is told the
        // window has opened.
        let first = len32(conn.out[0].len());
        conn.snd_nxt = conn.snd_una.wrapping_add(first);
        conn.snd_max = conn.snd_nxt;
        conn.ack_due = false;
        conn.receive(&segment(conn.rcv_nxt, conn.snd_max, ACK, &[]), &site, 0);
        assert_eq!(conn.out.len(), 2);
        assert!(conn.stalled);
        assert_eq!(conn.partial, request);
        assert!(conn.ack_due);
    }

    #[test]
    fn old_and_empty_segments_are_answered() {
        let dir = tempfile::tempdir().expect("temp dir");
        let routes = NanoWeb::new();
        routes.populate_routes(dir.path(), "VITE_").expect("routes");
        let site = Site::new(&routes, false);
        let handshake = segment(CLIENT_ISN + 1, SERVER_ISN + 1, ACK, &[]);
        let mut conn = Conn::new(&handshake, 1460, 0);

        // A pure ACK in order needs no answer.
        conn.receive(&segment(CLIENT_ISN + 1, SERVER_ISN + 1, ACK, &[]), &site, 0);
        assert!(!conn.ack_due);
        // A window probe or keepalive repeats the byte before the next.
        conn.receive(&segment(CLIENT_ISN, SERVER_ISN + 1, ACK, &[]), &site, 0);
        assert!(conn.ack_due);
    }
}

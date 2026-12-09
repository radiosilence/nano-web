//! Ethernet, IPv4 and TCP headers: reading a received frame, writing a sent
//! one, and the Internet checksum both need. Only what the stack uses: IPv4
//! without options or fragments, and the MSS option.
//!
//! A sender on the same host, through veth or a tap device, leaves its TCP
//! checksum for offload to finish: the field holds the pseudo-header's sum
//! alone, and nothing ever completes it. Such a segment never crossed a
//! wire, so it is taken as it is and marked `partial`.

/// TCP flags.
pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;

const ETH: usize = 14;
const IP: usize = 20;
/// Where the TCP header starts in a frame.
const TCP: usize = ETH + IP;

/// A TCP segment for this host, read from a frame whose checksums hold.
pub struct Segment<'a> {
    pub src_mac: [u8; 6],
    pub dst_mac: [u8; 6],
    pub src_ip: [u8; 4],
    pub dst_ip: [u8; 4],
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    /// The MSS option, which only a SYN carries.
    pub mss: Option<u16>,
    /// The TCP checksum was left for offload to finish, by a sender on this
    /// host, so the payload is unchecked.
    pub partial: bool,
    pub payload: &'a [u8],
}

/// Reads a frame. `None` for anything but an unfragmented IPv4 TCP segment
/// without IP options whose checksums are right, or whose TCP checksum is a
/// partial one.
pub fn parse(frame: &[u8]) -> Option<Segment<'_>> {
    if frame.len() < TCP + 20 || frame[12..14] != [0x08, 0x00] || frame[14] != 0x45 {
        return None;
    }
    // More fragments, or a fragment offset: this is part of a datagram.
    if u16::from_be_bytes([frame[20], frame[21]]) & 0x3fff != 0 || frame[23] != 6 {
        return None;
    }
    let ip_len = usize::from(u16::from_be_bytes([frame[16], frame[17]]));
    if ip_len < IP + 20 || ETH + ip_len > frame.len() {
        return None;
    }
    let tcp = &frame[TCP..ETH + ip_len];
    let header = usize::from(tcp[12] >> 4) * 4;
    if header < 20 || header > tcp.len() {
        return None;
    }
    let src_ip = word(&frame[26..30]);
    let dst_ip = word(&frame[30..34]);
    if fold(sum(&frame[ETH..TCP], 0)) != 0 {
        return None;
    }
    let pseudo = pseudo(src_ip, dst_ip, tcp.len());
    let partial = if fold(sum(tcp, pseudo)) == 0 {
        false
    } else if u16::from_be_bytes([tcp[16], tcp[17]]) == !fold(pseudo) {
        true
    } else {
        return None;
    };
    Some(Segment {
        dst_mac: frame[0..6].try_into().ok()?,
        src_mac: frame[6..12].try_into().ok()?,
        src_ip,
        dst_ip,
        src_port: u16::from_be_bytes([tcp[0], tcp[1]]),
        dst_port: u16::from_be_bytes([tcp[2], tcp[3]]),
        seq: u32::from_be_bytes([tcp[4], tcp[5], tcp[6], tcp[7]]),
        ack: u32::from_be_bytes([tcp[8], tcp[9], tcp[10], tcp[11]]),
        flags: tcp[13],
        window: u16::from_be_bytes([tcp[14], tcp[15]]),
        mss: mss_option(&tcp[20..header]),
        partial,
        payload: &tcp[header..],
    })
}

fn word(bytes: &[u8]) -> [u8; 4] {
    bytes.try_into().expect("four bytes")
}

fn mss_option(mut options: &[u8]) -> Option<u16> {
    while let [kind, rest @ ..] = options {
        match kind {
            0 => return None,
            1 => options = rest,
            _ => {
                let len = usize::from(*rest.first()?);
                if len < 2 || len > options.len() {
                    return None;
                }
                if *kind == 2 && len == 4 {
                    return Some(u16::from_be_bytes([options[2], options[3]]));
                }
                options = &options[len..];
            }
        }
    }
    None
}

/// What a sent segment's headers say; the payload is written separately.
pub struct Fields {
    pub src_mac: [u8; 6],
    pub dst_mac: [u8; 6],
    pub src_ip: [u8; 4],
    pub dst_ip: [u8; 4],
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack: u32,
    pub flags: u8,
    pub window: u16,
    /// Sent as the MSS option; only a SYN-ACK has it.
    pub mss: Option<u16>,
}

/// Writes a segment into `frame`: the headers from `fields`, and a payload
/// that `payload` writes into the slice it is given and returns the length
/// of. Returns the frame's length.
pub fn write(frame: &mut [u8], fields: &Fields, payload: impl FnOnce(&mut [u8]) -> usize) -> usize {
    let header = if fields.mss.is_some() { 24 } else { 20 };
    let len = payload(&mut frame[TCP + header..]);
    let tcp_len = header + len;
    let ip_len = u16::try_from(IP + tcp_len).expect("segment within a frame");

    frame[0..6].copy_from_slice(&fields.dst_mac);
    frame[6..12].copy_from_slice(&fields.src_mac);
    frame[12..14].copy_from_slice(&[0x08, 0x00]);

    let ip = &mut frame[ETH..TCP];
    ip[0] = 0x45;
    ip[1] = 0;
    ip[2..4].copy_from_slice(&ip_len.to_be_bytes());
    // No identification: don't fragment is set, so nothing reassembles it.
    ip[4..6].copy_from_slice(&[0, 0]);
    ip[6..8].copy_from_slice(&[0x40, 0]);
    ip[8] = 64;
    ip[9] = 6;
    ip[10..12].copy_from_slice(&[0, 0]);
    ip[12..16].copy_from_slice(&fields.src_ip);
    ip[16..20].copy_from_slice(&fields.dst_ip);
    let checksum = fold(sum(ip, 0));
    ip[10..12].copy_from_slice(&checksum.to_be_bytes());

    let tcp = &mut frame[TCP..TCP + tcp_len];
    tcp[0..2].copy_from_slice(&fields.src_port.to_be_bytes());
    tcp[2..4].copy_from_slice(&fields.dst_port.to_be_bytes());
    tcp[4..8].copy_from_slice(&fields.seq.to_be_bytes());
    tcp[8..12].copy_from_slice(&fields.ack.to_be_bytes());
    tcp[12] = u8::try_from(header / 4).expect("header length") << 4;
    tcp[13] = fields.flags;
    tcp[14..16].copy_from_slice(&fields.window.to_be_bytes());
    tcp[16..20].copy_from_slice(&[0, 0, 0, 0]);
    if let Some(mss) = fields.mss {
        tcp[20..22].copy_from_slice(&[2, 4]);
        tcp[22..24].copy_from_slice(&mss.to_be_bytes());
    }
    let checksum = fold(sum(tcp, pseudo(fields.src_ip, fields.dst_ip, tcp_len)));
    tcp[16..18].copy_from_slice(&checksum.to_be_bytes());

    TCP + tcp_len
}

/// The TCP pseudo-header's contribution to the checksum.
fn pseudo(src: [u8; 4], dst: [u8; 4], tcp_len: usize) -> u64 {
    let len = u64::try_from(tcp_len).expect("segment length");
    u64::from(u32::from_be_bytes(src)) + u64::from(u32::from_be_bytes(dst)) + (6 << 16) + len
}

/// Adds `data` to a running Internet checksum, four bytes at a time: a
/// 32-bit word folds to the sum of its two 16-bit halves, since 2^16 is 1
/// modulo 0xffff. `data` must start at an even offset into what is summed.
fn sum(data: &[u8], mut acc: u64) -> u64 {
    let (words, rest) = data.as_chunks::<4>();
    for word in words {
        acc += u64::from(u32::from_be_bytes(*word));
    }
    let mut tail = [0; 4];
    tail[..rest.len()].copy_from_slice(rest);
    acc + u64::from(u32::from_be_bytes(tail))
}

/// The checksum of a running sum: folded to 16 bits and complemented. Over
/// data that includes its own checksum, zero when the checksum is right.
fn fold(mut acc: u64) -> u16 {
    while acc >> 16 != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !u16::try_from(acc).expect("folded to 16 bits")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(flags: u8, mss: Option<u16>) -> Fields {
        Fields {
            src_mac: [2, 0, 0, 0, 0, 1],
            dst_mac: [2, 0, 0, 0, 0, 2],
            src_ip: [10, 77, 0, 1],
            dst_ip: [10, 77, 0, 2],
            src_port: 80,
            dst_port: 40_000,
            seq: 0xdead_beef,
            ack: 7,
            flags,
            window: 65_535,
            mss,
        }
    }

    #[test]
    fn written_segments_parse_back() {
        let mut frame = [0; 2048];
        for payload in [&b""[..], b"x", b"odd", b"HTTP/1.1 200 OK\r\n\r\n"] {
            let len = write(&mut frame, &fields(ACK | PSH, None), |out| {
                out[..payload.len()].copy_from_slice(payload);
                payload.len()
            });
            let segment = parse(&frame[..len]).expect("checksums hold");
            assert_eq!(segment.payload, payload);
            assert_eq!((segment.src_port, segment.dst_port), (80, 40_000));
            assert_eq!((segment.seq, segment.ack), (0xdead_beef, 7));
            assert_eq!(segment.src_ip, [10, 77, 0, 1]);
            assert_eq!(segment.dst_mac, [2, 0, 0, 0, 0, 2]);
        }
    }

    #[test]
    fn the_mss_option_round_trips() {
        let mut frame = [0; 128];
        let len = write(&mut frame, &fields(SYN | ACK, Some(1460)), |_| 0);
        let segment = parse(&frame[..len]).expect("checksums hold");
        assert_eq!(segment.mss, Some(1460));
        assert_eq!(segment.flags, SYN | ACK);
    }

    #[test]
    fn a_flipped_bit_fails_the_checksum() {
        let mut frame = [0; 128];
        let len = write(&mut frame, &fields(ACK, None), |out| {
            out[..4].copy_from_slice(b"GET ");
            4
        });
        frame[len - 1] ^= 1;
        assert!(parse(&frame[..len]).is_none());
    }

    #[test]
    fn a_partial_checksum_is_taken_and_marked() {
        let mut frame = [0; 128];
        let fields = fields(ACK, None);
        let len = write(&mut frame, &fields, |out| {
            out[..4].copy_from_slice(b"GET ");
            4
        });
        assert!(!parse(&frame[..len]).expect("checksums hold").partial);
        // What Linux leaves in the field for offload: the pseudo-header's
        // sum, folded and not complemented.
        let partial = !fold(pseudo(fields.src_ip, fields.dst_ip, len - TCP));
        frame[TCP + 16..TCP + 18].copy_from_slice(&partial.to_be_bytes());
        let segment = parse(&frame[..len]).expect("a partial checksum");
        assert!(segment.partial);
        assert_eq!(segment.payload, b"GET ");
        // Anything else in the field is a wrong checksum.
        frame[TCP + 17] ^= 1;
        assert!(parse(&frame[..len]).is_none());
    }

    /// RFC 1071's example: the words 0001 f203 f4f5 f6f7 sum to ddf2.
    #[test]
    fn the_sum_matches_rfc_1071() {
        let data = [0x00, 0x01, 0xf2, 0x03, 0xf4, 0xf5, 0xf6, 0xf7];
        assert_eq!(fold(sum(&data, 0)), !0xddf2);
    }
}

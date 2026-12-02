//! The byte stream between `xtract-target` and the `xtract serial` command.
//!
//! The stream is a sequence of frames. Each frame on the wire is
//! `COBS(body) 0x00`, so a receiver that starts listening mid-stream drops at
//! most one partial frame and resynchronizes on the next `0x00`. A body is:
//!
//! | Bytes | Field |
//! |---|---|
//! | 1 | kind ([`KIND_HEADER`], [`KIND_PC_SAMPLES`], [`KIND_EVENT`]) |
//! | n | payload, little-endian |
//! | 2 | Fletcher-16 of kind and payload, little-endian |
//!
//! Payloads:
//!
//! - [`KIND_HEADER`]: [`Header`], 20 bytes. Sent before the first other
//!   frame and then periodically, so a host that connects late can still
//!   decode.
//! - [`KIND_PC_SAMPLES`]: a `u32` sequence number, a `u32` timestamp, then
//!   one or more `u32` PCs. The sequence number counts sampling interrupts
//!   since the sampler started, so sample `i` of a frame was taken at
//!   interrupt `seq + i`, and a gap in sequence numbers is samples the
//!   target dropped because the link could not keep up. The timestamp is
//!   when the first sample was taken.
//! - [`KIND_EVENT`]: a `u16` sequence number (counting events, so gaps are
//!   dropped events), a `u32` timestamp, a `u8` event ID, a `u8`
//!   [`EventKind`], and for [`EventKind::Instant`] a `u32` value.
//!
//! Timestamps are core clock cycles from a free-running 32-bit counter (on
//! ARMv7-M and later, usually `DWT_CYCCNT`), so they wrap; receivers unwrap
//! them assuming frames arrive less than 2^31 cycles apart. They are valid
//! only when the header has [`FLAG_TIMESTAMPS`].
//!
//! Receivers ignore frames with an unknown kind.
//!
//! This module has no target-specific code; the host decoder uses it too.

#![forbid(unsafe_code)]

/// Frame kind: a [`Header`].
pub const KIND_HEADER: u8 = 0x01;
/// Frame kind: PC samples.
pub const KIND_PC_SAMPLES: u8 = 0x02;
/// Frame kind: an event.
pub const KIND_EVENT: u8 = 0x03;

/// First bytes of a header payload.
pub const MAGIC: [u8; 4] = *b"XTRC";
/// Protocol version this module encodes and decodes.
pub const VERSION: u8 = 2;
/// [`Header::method`]: PC samples from a periodic interrupt, and events.
pub const METHOD_PC_SAMPLING: u8 = 1;
/// [`Header::flags`]: frames carry valid timestamps.
pub const FLAG_TIMESTAMPS: u8 = 1 << 0;

/// Samples per [`KIND_PC_SAMPLES`] frame sent by the target.
pub const SAMPLES_PER_FRAME: usize = 8;
/// Largest body (kind, payload and checksum) a receiver accepts.
pub const MAX_BODY: usize = 64;
/// Largest frame on the wire: a COBS-encoded [`MAX_BODY`] plus the delimiter.
pub const MAX_WIRE: usize = MAX_BODY + MAX_BODY / 254 + 2;

const HEADER_LEN: usize = 20;

/// Describes the target and how it samples. All values are what the target
/// firmware was configured with, not measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// What the stream carries; [`METHOD_PC_SAMPLING`].
    pub method: u8,
    /// [`FLAG_TIMESTAMPS`] if timestamps are valid.
    pub flags: u8,
    /// The core's CPUID register (`0xE000ED00`).
    pub cpuid: u32,
    /// Core clock in Hz.
    pub clock_hz: u32,
    /// Core clock cycles between sampling interrupts; 0 if the target
    /// doesn't sample.
    pub sample_period: u32,
}

impl Header {
    /// Whether the target sends timestamps ([`FLAG_TIMESTAMPS`]).
    pub fn has_timestamps(&self) -> bool {
        self.flags & FLAG_TIMESTAMPS != 0
    }
}

/// What an event marks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// A point in time, with a value.
    Instant = 0,
    /// The start of a span with this event ID.
    Begin = 1,
    /// The end of the most recent span with this event ID.
    End = 2,
}

/// A decoded event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Event {
    /// Counts events (all IDs), wrapping at 2^16.
    pub seq: u16,
    /// The target's 32-bit core cycle count when the event happened.
    pub timestamp: u32,
    /// Chosen by the firmware; `xtract serial --event-name` names it.
    pub id: u8,
    /// A point in time, or the start or end of a span.
    pub kind: EventKind,
    /// The value of an [`EventKind::Instant`]; `None` for spans.
    pub value: Option<u32>,
}

/// A decoded frame body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame<'a> {
    /// Describes the target; repeated about every 128 frames.
    Header(Header),
    /// `pcs` holds little-endian `u32` PCs; see [`Frame::pcs`].
    PcSamples {
        /// The first sample's number, counting sampling interrupts.
        seq: u32,
        /// The core cycle count at the first sample (0 without timestamps).
        timestamp: u32,
        /// The PCs, 4 bytes each.
        pcs: &'a [u8],
    },
    /// A timestamped event.
    Event(Event),
    /// A kind this version doesn't know.
    Unknown {
        /// The frame kind byte.
        kind: u8,
        /// The frame body after the kind byte.
        payload: &'a [u8],
    },
}

impl<'a> Frame<'a> {
    /// The PCs of a [`Frame::PcSamples`]; empty for other frames.
    pub fn pcs(&self) -> impl Iterator<Item = u32> + 'a {
        let bytes: &'a [u8] = match self {
            Frame::PcSamples { pcs, .. } => pcs,
            _ => &[],
        };
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
    }
}

/// Why a frame was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Not valid COBS, or longer than [`MAX_BODY`].
    Encoding,
    /// The checksum didn't match: the frame was corrupted.
    Checksum,
    /// Too short for its kind, or a malformed payload.
    Malformed,
    /// A header for a protocol version this module doesn't speak.
    Version(u8),
}

/// Fletcher-16 checksum (modulo 255). Written without division, which
/// ARMv6-M doesn't have.
pub fn fletcher16(data: &[u8]) -> u16 {
    let (mut a, mut b) = (0u16, 0u16);
    for &byte in data {
        a += u16::from(byte);
        if a >= 255 {
            a -= 255;
        }
        b += a;
        if b >= 255 {
            b -= 255;
        }
    }
    (b << 8) | a
}

/// COBS-encode `input` into `out` (no delimiter). Returns the encoded length.
///
/// # Panics
///
/// If `out` is shorter than `input.len() + input.len() / 254 + 1`.
pub fn cobs_encode(input: &[u8], out: &mut [u8]) -> usize {
    let mut code_at = 0;
    let mut write = 1;
    let mut code = 1u8;
    for &byte in input {
        if byte != 0 {
            out[write] = byte;
            write += 1;
            code += 1;
        }
        if byte == 0 || code == 0xFF {
            out[code_at] = code;
            code_at = write;
            write += 1;
            code = 1;
        }
    }
    out[code_at] = code;
    write
}

/// Decode a COBS block (without its delimiter) in place. Returns the decoded
/// length, or `None` if the block isn't valid COBS.
pub fn cobs_decode(buf: &mut [u8]) -> Option<usize> {
    let (mut read, mut write) = (0, 0);
    while read < buf.len() {
        let code = buf[read];
        if code == 0 {
            return None;
        }
        read += 1;
        for _ in 1..code {
            let byte = *buf.get(read)?;
            if byte == 0 {
                return None;
            }
            buf[write] = byte;
            write += 1;
            read += 1;
        }
        if code != 0xFF && read < buf.len() {
            buf[write] = 0;
            write += 1;
        }
    }
    Some(write)
}

/// Build a frame for the wire (COBS and the trailing `0x00`) into `out`.
/// Returns its length.
///
/// # Panics
///
/// If the body would exceed [`MAX_BODY`].
pub fn encode(kind: u8, payload: &[&[u8]], out: &mut [u8; MAX_WIRE]) -> usize {
    let mut body = [0u8; MAX_BODY];
    body[0] = kind;
    let mut len = 1;
    for part in payload {
        body[len..len + part.len()].copy_from_slice(part);
        len += part.len();
    }
    let sum = fletcher16(&body[..len]);
    body[len..len + 2].copy_from_slice(&sum.to_le_bytes());
    len += 2;
    let n = cobs_encode(&body[..len], out);
    out[n] = 0;
    n + 1
}

/// Build a header frame for the wire. Returns its length.
pub fn encode_header(header: &Header, out: &mut [u8; MAX_WIRE]) -> usize {
    let fixed = [
        MAGIC[0],
        MAGIC[1],
        MAGIC[2],
        MAGIC[3],
        VERSION,
        header.method,
        header.flags,
        0,
    ];
    encode(
        KIND_HEADER,
        &[
            &fixed,
            &header.cpuid.to_le_bytes(),
            &header.clock_hz.to_le_bytes(),
            &header.sample_period.to_le_bytes(),
        ],
        out,
    )
}

/// Build a PC samples frame for the wire. Returns its length.
///
/// # Panics
///
/// If `pcs` has more than [`SAMPLES_PER_FRAME`] entries.
pub fn encode_pc_samples(seq: u32, timestamp: u32, pcs: &[u32], out: &mut [u8; MAX_WIRE]) -> usize {
    assert!(pcs.len() <= SAMPLES_PER_FRAME);
    let mut bytes = [0u8; 4 * SAMPLES_PER_FRAME];
    for (chunk, pc) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(pcs) {
        chunk.copy_from_slice(&pc.to_le_bytes());
    }
    encode(
        KIND_PC_SAMPLES,
        &[
            &seq.to_le_bytes(),
            &timestamp.to_le_bytes(),
            &bytes[..4 * pcs.len()],
        ],
        out,
    )
}

/// Build an event frame for the wire. Returns its length. The value is sent
/// only for [`EventKind::Instant`].
pub fn encode_event(event: &Event, out: &mut [u8; MAX_WIRE]) -> usize {
    let value = match (event.kind, event.value) {
        (EventKind::Instant, value) => &value.unwrap_or(0).to_le_bytes()[..],
        _ => &[],
    };
    encode(
        KIND_EVENT,
        &[
            &event.seq.to_le_bytes(),
            &event.timestamp.to_le_bytes(),
            &[event.id, event.kind as u8],
            value,
        ],
        out,
    )
}

/// Decode one frame: `block` is the bytes between two `0x00` delimiters. It
/// is decoded in place, and the returned frame borrows from it.
pub fn decode(block: &mut [u8]) -> Result<Frame<'_>, FrameError> {
    if block.len() > MAX_BODY + MAX_BODY / 254 + 1 {
        return Err(FrameError::Encoding);
    }
    let len = cobs_decode(block).ok_or(FrameError::Encoding)?;
    let body = &block[..len];
    if body.len() < 3 {
        return Err(FrameError::Malformed);
    }
    let (data, sum) = body.split_at(body.len() - 2);
    if fletcher16(data) != u16::from_le_bytes([sum[0], sum[1]]) {
        return Err(FrameError::Checksum);
    }
    let (kind, payload) = (data[0], &data[1..]);
    let word = |at: usize| u32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
    match kind {
        KIND_HEADER => {
            if payload.len() < HEADER_LEN || payload[..4] != MAGIC {
                return Err(FrameError::Malformed);
            }
            if payload[4] != VERSION {
                return Err(FrameError::Version(payload[4]));
            }
            Ok(Frame::Header(Header {
                method: payload[5],
                flags: payload[6],
                cpuid: word(8),
                clock_hz: word(12),
                sample_period: word(16),
            }))
        }
        KIND_PC_SAMPLES => {
            if payload.len() < 12 || payload.len() % 4 != 0 {
                return Err(FrameError::Malformed);
            }
            Ok(Frame::PcSamples {
                seq: word(0),
                timestamp: word(4),
                pcs: &payload[8..],
            })
        }
        KIND_EVENT => {
            let kind = match payload.get(7) {
                Some(0) => EventKind::Instant,
                Some(1) => EventKind::Begin,
                Some(2) => EventKind::End,
                _ => return Err(FrameError::Malformed),
            };
            let value = match (kind, payload.len()) {
                (EventKind::Instant, 12) => Some(word(8)),
                (EventKind::Begin | EventKind::End, 8) => None,
                _ => return Err(FrameError::Malformed),
            };
            Ok(Frame::Event(Event {
                seq: u16::from_le_bytes([payload[0], payload[1]]),
                timestamp: u32::from_le_bytes(payload[2..6].try_into().unwrap()),
                id: payload[6],
                kind,
                value,
            }))
        }
        kind => Ok(Frame::Unknown { kind, payload }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_cobs(input: &[u8]) {
        let mut out = [0u8; 600];
        let n = cobs_encode(input, &mut out);
        assert!(!out[..n].contains(&0), "encoded data has no zeros");
        assert!(n <= input.len() + input.len() / 254 + 1);
        let len = cobs_decode(&mut out[..n]).unwrap();
        assert_eq!(&out[..len], input);
    }

    #[test]
    fn cobs_roundtrips() {
        roundtrip_cobs(&[]);
        roundtrip_cobs(&[0]);
        roundtrip_cobs(&[0, 0]);
        roundtrip_cobs(&[1, 2, 0, 3]);
        let long: [u8; 300] = core::array::from_fn(|i| (i % 255) as u8 + 1);
        roundtrip_cobs(&long[..253]);
        roundtrip_cobs(&long[..254]);
        roundtrip_cobs(&long[..255]);
        roundtrip_cobs(&long);
        let mixed: [u8; 300] = core::array::from_fn(|i| (i % 7) as u8);
        roundtrip_cobs(&mixed);
    }

    #[test]
    fn cobs_known_vectors() {
        // From the COBS paper / Wikipedia examples.
        let mut out = [0u8; 8];
        let n = cobs_encode(&[0x11, 0x22, 0x00, 0x33], &mut out);
        assert_eq!(&out[..n], &[0x03, 0x11, 0x22, 0x02, 0x33]);
        let n = cobs_encode(&[0x00, 0x00], &mut out);
        assert_eq!(&out[..n], &[0x01, 0x01, 0x01]);
    }

    #[test]
    fn cobs_rejects_bad_blocks() {
        assert_eq!(cobs_decode(&mut [0x00]), None);
        assert_eq!(
            cobs_decode(&mut [0x05, 0x01]),
            None,
            "code runs past the end"
        );
    }

    #[test]
    fn fletcher16_known_vectors() {
        assert_eq!(fletcher16(b"abcde"), 0xC8F0);
        assert_eq!(fletcher16(b"abcdef"), 0x2057);
        assert_eq!(fletcher16(b"abcdefgh"), 0x0627);
        let ones = [0xFFu8; 1000];
        assert_eq!(fletcher16(&ones), 0);
    }

    #[test]
    fn header_roundtrips() {
        let header = Header {
            method: METHOD_PC_SAMPLING,
            flags: FLAG_TIMESTAMPS,
            cpuid: 0x410F_C241,
            clock_hz: 16_000_000,
            sample_period: 16_001,
        };
        let mut wire = [0u8; MAX_WIRE];
        let n = encode_header(&header, &mut wire);
        assert_eq!(wire[n - 1], 0);
        assert!(!wire[..n - 1].contains(&0));
        assert_eq!(decode(&mut wire[..n - 1]), Ok(Frame::Header(header)));
    }

    #[test]
    fn samples_roundtrip() {
        let pcs = [
            0x0800_0100,
            0,
            0x0800_0204,
            0xFFFF_FFFF,
            1,
            2,
            3,
            0x2000_0000,
        ];
        let mut wire = [0u8; MAX_WIRE];
        let n = encode_pc_samples(7, 0xDEAD_BEEF, &pcs, &mut wire);
        let frame = decode(&mut wire[..n - 1]).unwrap();
        assert!(matches!(
            frame,
            Frame::PcSamples {
                seq: 7,
                timestamp: 0xDEAD_BEEF,
                ..
            }
        ));
        assert!(frame.pcs().eq(pcs));
    }

    #[test]
    fn events_roundtrip() {
        let mut wire = [0u8; MAX_WIRE];
        for event in [
            Event {
                seq: 0xFFFF,
                timestamp: 123,
                id: 7,
                kind: EventKind::Instant,
                value: Some(0),
            },
            Event {
                seq: 1,
                timestamp: u32::MAX,
                id: 0,
                kind: EventKind::Begin,
                value: None,
            },
            Event {
                seq: 2,
                timestamp: 5,
                id: 255,
                kind: EventKind::End,
                value: None,
            },
        ] {
            let n = encode_event(&event, &mut wire);
            assert_eq!(decode(&mut wire[..n - 1]), Ok(Frame::Event(event)));
        }
        // A span event with a value, or an unknown kind, is malformed.
        let n = encode(KIND_EVENT, &[&[0; 6], &[1, 1], &[0; 4]], &mut wire);
        assert_eq!(decode(&mut wire[..n - 1]), Err(FrameError::Malformed));
        let n = encode(KIND_EVENT, &[&[0; 6], &[1, 3]], &mut wire);
        assert_eq!(decode(&mut wire[..n - 1]), Err(FrameError::Malformed));
    }

    #[test]
    fn rejects_corruption() {
        let mut wire = [0u8; MAX_WIRE];
        let n = encode_pc_samples(1, 2, &[0x0800_0000], &mut wire);
        for i in 0..n - 1 {
            for bit in 0..8 {
                let mut copy = wire;
                copy[i] ^= 1 << bit;
                if copy[i] == 0 {
                    continue; // would be a delimiter, splitting the frame
                }
                assert!(decode(&mut copy[..n - 1]).is_err(), "byte {i} bit {bit}");
            }
        }
    }

    #[test]
    fn rejects_other_versions_and_passes_unknown_kinds() {
        let mut wire = [0u8; MAX_WIRE];
        let n = encode(KIND_HEADER, &[b"XTRC", &[1, 1, 0, 0], &[0; 12]], &mut wire);
        assert_eq!(decode(&mut wire[..n - 1]), Err(FrameError::Version(1)));
        let n = encode(0x7F, &[&[1, 2, 3]], &mut wire);
        assert_eq!(
            decode(&mut wire[..n - 1]),
            Ok(Frame::Unknown {
                kind: 0x7F,
                payload: &[1, 2, 3]
            })
        );
    }
}

pub fn planted_undocumented() -> u8 {
    // SAFETY: planted to test forbid(unsafe_code).
    unsafe { core::ptr::read_volatile(&0u8) }
}

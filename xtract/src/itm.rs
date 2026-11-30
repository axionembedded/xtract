//! ITM and DWT trace packets, as carried over SWO (Armv7-M Architecture
//! Reference Manual, appendix D4 "Debug ITM and DWT Packet Protocol").
//!
//! [`Decoder`] turns a byte stream into [`Packet`]s, keeping partial packets
//! across calls so it can be fed straight from probe reads. [`Timeline`] then
//! applies local timestamp packets to the packets they cover.

/// ITM base address on Cortex-M.
pub const ITM_BASE: u64 = 0xE000_0000;
/// Stimulus port `n` (0..32).
pub const fn stim(n: u64) -> u64 {
    ITM_BASE + 4 * n
}
/// Trace Enable Register: one bit per stimulus port.
pub const TER: u64 = ITM_BASE + 0xE00;
/// Trace Privilege Register.
pub const TPR: u64 = ITM_BASE + 0xE40;
/// Trace Control Register.
pub const TCR: u64 = ITM_BASE + 0xE80;
/// Lock Access Register.
pub const LAR: u64 = ITM_BASE + 0xFB0;
pub const TCR_ITMENA: u32 = 1 << 0;

/// How a local timestamp relates to the packets it covers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum TimestampRelation {
    Synchronous,
    /// The timestamp was emitted later than the time it records.
    TimestampDelayed,
    /// The packets were emitted later than the time they happened.
    PacketDelayed,
    BothDelayed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum ExceptionAction {
    Entered,
    Exited,
    /// Returned to this exception (or thread mode, number 0) from another.
    Returned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Packet {
    Sync,
    /// The ITM dropped packets because its FIFO was full.
    Overflow,
    /// Time since the previous local timestamp, in timestamp clock ticks.
    LocalTimestamp {
        delta: u32,
        relation: TimestampRelation,
    },
    /// Global timestamp: `high` is false for GTS1 (low bits), true for GTS2.
    GlobalTimestamp {
        high: bool,
        value: u64,
    },
    /// Stimulus port page (software) or other extension information.
    Extension {
        hardware: bool,
        value: u32,
    },
    /// Software write to ITM stimulus port `port`.
    Instrumentation {
        port: u8,
        size: u8,
        payload: u32,
    },
    /// DWT event counter wrap flags (CPI, EXC, SLEEP, LSU, FOLD, CYC).
    EventCounter {
        flags: u8,
    },
    Exception {
        number: u16,
        action: ExceptionAction,
    },
    /// Periodic PC sample; `None` when the core was sleeping.
    PcSample {
        pc: Option<u32>,
    },
    /// DWT data trace (comparator match): PC, address offset or data value.
    DataTrace {
        id: u8,
        size: u8,
        payload: u32,
    },
    /// A hardware source packet this decoder does not interpret.
    Hardware {
        id: u8,
        size: u8,
        payload: u32,
    },
    /// A byte that does not start a valid packet.
    Invalid {
        byte: u8,
    },
}

enum Parse {
    Packet(Packet, usize),
    Incomplete,
}

/// Streaming ITM/DWT packet decoder.
#[derive(Debug)]
pub struct Decoder {
    pending: Vec<u8>,
    synced: bool,
    skipped: u64,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Bytes in the shortest sync packet: five 0x00 then 0x80.
const SYNC_LEN: usize = 6;

/// Offset of the first sync packet (five or more 0x00 bytes then 0x80) in `data`.
///
/// Unlike decoding, this works on a stream that starts mid-packet.
pub fn find_sync(data: &[u8]) -> Option<usize> {
    data.windows(SYNC_LEN)
        .position(|w| w[..SYNC_LEN - 1].iter().all(|&b| b == 0) && w[SYNC_LEN - 1] == 0x80)
}

impl Decoder {
    /// Decode from the first byte. Use when the stream is known to start on a
    /// packet boundary.
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            synced: true,
            skipped: 0,
        }
    }

    /// Discard bytes until the first sync packet.
    ///
    /// A capture that starts mid-packet (or with line noise while the TPIU is
    /// being configured) can decode into plausible but wrong packets until the
    /// decoder happens to realign. Sync packets are the only alignment points.
    pub fn after_sync() -> Self {
        Self {
            synced: false,
            ..Self::new()
        }
    }

    /// Whether decoding has started (always true for [`Decoder::new`]).
    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Bytes discarded while waiting for sync.
    pub fn skipped_bytes(&self) -> u64 {
        self.skipped
    }

    /// Decode `data`, appending complete packets to `out`. Bytes of a packet
    /// that is not yet complete are kept for the next call.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<Packet>) {
        self.pending.extend_from_slice(data);
        if !self.synced {
            match find_sync(&self.pending) {
                Some(start) => {
                    self.skipped += start as u64;
                    self.pending.drain(..start);
                    self.synced = true;
                }
                None => {
                    // Keep a tail that could be the start of a sync packet.
                    let keep = self.pending.len().min(SYNC_LEN - 1);
                    let drop = self.pending.len() - keep;
                    self.skipped += drop as u64;
                    self.pending.drain(..drop);
                    return;
                }
            }
        }
        let mut pos = 0;
        while pos < self.pending.len() {
            match parse(&self.pending[pos..]) {
                Parse::Packet(packet, len) => {
                    out.push(packet);
                    pos += len;
                }
                Parse::Incomplete => break,
            }
        }
        self.pending.drain(..pos);
    }

    /// Bytes held back waiting for the rest of a packet.
    pub fn pending_bytes(&self) -> usize {
        self.pending.len()
    }
}

fn parse(buf: &[u8]) -> Parse {
    let header = buf[0];

    // Source packets: low two bits give the payload size.
    if header & 0x03 != 0 {
        let size = match header & 0x03 {
            1 => 1,
            2 => 2,
            _ => 4,
        };
        let Some(bytes) = buf.get(1..=size) else {
            return Parse::Incomplete;
        };
        let payload = bytes
            .iter()
            .rev()
            .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
        let id = header >> 3;
        let size = size as u8;
        let packet = if header & 0x04 == 0 {
            Packet::Instrumentation {
                port: id,
                size,
                payload,
            }
        } else {
            hardware_packet(id, size, payload)
        };
        return Parse::Packet(packet, 1 + usize::from(size));
    }

    match header {
        0x00 => sync(buf),
        0x70 => Parse::Packet(Packet::Overflow, 1),
        // Local timestamp format 2: 3-bit delta in the header.
        h if h & 0x8F == 0x00 => Parse::Packet(
            Packet::LocalTimestamp {
                delta: u32::from(h >> 4),
                relation: TimestampRelation::Synchronous,
            },
            1,
        ),
        // Local timestamp format 1: up to 4 continuation bytes.
        h if h & 0xCF == 0xC0 => {
            let relation = match (h >> 4) & 0x3 {
                0 => TimestampRelation::Synchronous,
                1 => TimestampRelation::TimestampDelayed,
                2 => TimestampRelation::PacketDelayed,
                _ => TimestampRelation::BothDelayed,
            };
            continuation(buf, 1, 4, |value| Packet::LocalTimestamp {
                delta: value as u32,
                relation,
            })
        }
        0x94 => continuation(buf, 1, 4, |value| Packet::GlobalTimestamp {
            high: false,
            value,
        }),
        0xB4 => continuation(buf, 1, 6, |value| Packet::GlobalTimestamp {
            high: true,
            value,
        }),
        // Extension: 3 bits in the header, more in continuation bytes.
        h if h & 0x0B == 0x08 => {
            let hardware = h & 0x04 != 0;
            let low = u32::from((h >> 4) & 0x7);
            if h & 0x80 == 0 {
                Parse::Packet(
                    Packet::Extension {
                        hardware,
                        value: low,
                    },
                    1,
                )
            } else {
                continuation(buf, 1, 4, |value| Packet::Extension {
                    hardware,
                    value: low | ((value as u32) << 3),
                })
            }
        }
        byte => Parse::Packet(Packet::Invalid { byte }, 1),
    }
}

fn hardware_packet(id: u8, size: u8, payload: u32) -> Packet {
    match (id, size) {
        (0, 1) => Packet::EventCounter {
            flags: payload as u8,
        },
        (1, 2) => {
            let action = match (payload >> 12) & 0x3 {
                1 => ExceptionAction::Entered,
                2 => ExceptionAction::Exited,
                3 => ExceptionAction::Returned,
                _ => return Packet::Hardware { id, size, payload },
            };
            Packet::Exception {
                number: (payload & 0x1FF) as u16,
                action,
            }
        }
        (2, 4) => Packet::PcSample { pc: Some(payload) },
        (2, 1) => Packet::PcSample { pc: None },
        (8..=23, _) => Packet::DataTrace { id, size, payload },
        _ => Packet::Hardware { id, size, payload },
    }
}

/// Sync: at least 47 zero bits then a one, i.e. five or more 0x00 bytes and 0x80.
fn sync(buf: &[u8]) -> Parse {
    let zeros = buf.iter().take_while(|&&b| b == 0).count();
    match buf.get(zeros) {
        None => Parse::Incomplete,
        Some(0x80) if zeros >= 5 => Parse::Packet(Packet::Sync, zeros + 1),
        // Zeros that do not form a sync: report them once and move on.
        Some(_) => Parse::Packet(Packet::Invalid { byte: 0 }, zeros),
    }
}

/// Packet with up to `max` payload bytes after a `header_len`-byte header,
/// 7 bits per byte, least significant first, bit 7 set on all but the last.
fn continuation(
    buf: &[u8],
    header_len: usize,
    max: usize,
    make: impl FnOnce(u64) -> Packet,
) -> Parse {
    let mut value = 0u64;
    for i in 0..max {
        let Some(&byte) = buf.get(header_len + i) else {
            return Parse::Incomplete;
        };
        value |= u64::from(byte & 0x7F) << (7 * i);
        if byte & 0x80 == 0 {
            return Parse::Packet(make(value), header_len + i + 1);
        }
    }
    // Continuation bit set on the last allowed byte: malformed.
    Parse::Packet(Packet::Invalid { byte: buf[0] }, 1)
}

/// A packet with the time it happened, in timestamp clock ticks since the
/// start of the capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Timed {
    pub ticks: u64,
    pub packet: Packet,
}

/// Extra ticks added to every local timestamp delta by [`Timeline::new`].
///
/// Measured on a Cortex-M4 r0p1 (STM32F411) with SysTick reloading every
/// 16000 cycles: the sum of LTS deltas between SysTick entries plus the
/// number of LTS packets in between came to exactly 16000 in 2991 of 2993
/// periods (the other two straddled an overflow). Each LTS packet therefore
/// reports one tick less than elapsed, presumably the cycle spent resetting
/// the counter.
pub const LTS_EXTRA_TICKS: u64 = 1;

/// Assigns times to packets from local timestamps.
///
/// A local timestamp follows the packets it covers and gives the time since
/// the previous one, so packets are held until the next timestamp arrives.
#[derive(Debug)]
pub struct Timeline {
    decoder: Decoder,
    now: u64,
    extra_ticks: u64,
    untimed: Vec<Packet>,
    scratch: Vec<Packet>,
}

impl Default for Timeline {
    fn default() -> Self {
        Self::new()
    }
}

impl Timeline {
    /// Decode from the first byte, adding [`LTS_EXTRA_TICKS`] per timestamp.
    pub fn new() -> Self {
        Self::with_decoder(Decoder::new(), LTS_EXTRA_TICKS)
    }

    /// Decode from the first sync packet, adding [`LTS_EXTRA_TICKS`] per timestamp.
    pub fn after_sync() -> Self {
        Self::with_decoder(Decoder::after_sync(), LTS_EXTRA_TICKS)
    }

    /// Full control: `extra_ticks` is added to every local timestamp delta.
    pub fn with_decoder(decoder: Decoder, extra_ticks: u64) -> Self {
        Self {
            decoder,
            now: 0,
            extra_ticks,
            untimed: Vec::new(),
            scratch: Vec::new(),
        }
    }

    pub fn decoder(&self) -> &Decoder {
        &self.decoder
    }

    /// Decode `data` and append every packet whose time is now known to `out`.
    /// Timestamp packets themselves are consumed.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<Timed>) {
        self.scratch.clear();
        self.decoder.feed(data, &mut self.scratch);
        for packet in self.scratch.drain(..) {
            match packet {
                Packet::LocalTimestamp { delta, .. } => {
                    self.now += u64::from(delta) + self.extra_ticks;
                    let now = self.now;
                    out.extend(
                        self.untimed
                            .drain(..)
                            .map(|packet| Timed { ticks: now, packet }),
                    );
                }
                packet => self.untimed.push(packet),
            }
        }
    }

    /// End of stream: return the packets after the last local timestamp.
    ///
    /// Their time is unknown (only a later timestamp would give it), so they
    /// are not returned as [`Timed`]. Stamping them with the last known time
    /// would make, for example, the final exception entry look early.
    pub fn finish(&mut self) -> Vec<Packet> {
        std::mem::take(&mut self.untimed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> Vec<Packet> {
        let mut out = Vec::new();
        Decoder::new().feed(bytes, &mut out);
        out
    }

    #[test]
    fn decodes_sync_overflow_and_stimulus() {
        let packets = decode(&[
            0x00, 0x00, 0x00, 0x00, 0x00, 0x80, // sync
            0x70, // overflow
            0x01, b'A', // port 0, 1 byte
            0x0B, 0x78, 0x56, 0x34, 0x12, // port 1, 4 bytes
            0x12, 0xCD, 0xAB, // port 2, 2 bytes
        ]);
        assert_eq!(
            packets,
            vec![
                Packet::Sync,
                Packet::Overflow,
                Packet::Instrumentation {
                    port: 0,
                    size: 1,
                    payload: b'A' as u32
                },
                Packet::Instrumentation {
                    port: 1,
                    size: 4,
                    payload: 0x1234_5678
                },
                Packet::Instrumentation {
                    port: 2,
                    size: 2,
                    payload: 0xABCD
                },
            ]
        );
    }

    #[test]
    fn decodes_dwt_hardware_packets() {
        let packets = decode(&[
            0x0E, 0x0F, 0x10, // exception 15 (SysTick) entered
            0x0E, 0x0F, 0x20, // exited
            0x0E, 0x00, 0x30, // returned to thread mode
            0x17, 0x44, 0x29, 0x00, 0x08, // PC sample 0x08002944
            0x15, 0x00, // PC sample while sleeping
            0x05, 0x20, // event counter: CYC wrapped
        ]);
        assert_eq!(
            packets,
            vec![
                Packet::Exception {
                    number: 15,
                    action: ExceptionAction::Entered
                },
                Packet::Exception {
                    number: 15,
                    action: ExceptionAction::Exited
                },
                Packet::Exception {
                    number: 0,
                    action: ExceptionAction::Returned
                },
                Packet::PcSample {
                    pc: Some(0x0800_2944)
                },
                Packet::PcSample { pc: None },
                Packet::EventCounter { flags: 0x20 },
            ]
        );
    }

    #[test]
    fn decodes_timestamps() {
        let packets = decode(&[
            0x30, // LTS2, delta 3
            0xC0, 0x80, 0x01, // LTS1 synchronous, delta 128
            0xF0, 0xFF, 0xFF, 0xFF, 0x7F, // LTS1 both delayed, delta 2^28 - 1
            0x94, 0x05, // GTS1
        ]);
        assert_eq!(
            packets,
            vec![
                Packet::LocalTimestamp {
                    delta: 3,
                    relation: TimestampRelation::Synchronous
                },
                Packet::LocalTimestamp {
                    delta: 128,
                    relation: TimestampRelation::Synchronous
                },
                Packet::LocalTimestamp {
                    delta: 0x0FFF_FFFF,
                    relation: TimestampRelation::BothDelayed
                },
                Packet::GlobalTimestamp {
                    high: false,
                    value: 5
                },
            ]
        );
    }

    #[test]
    fn decodes_extension() {
        // Software extension (stimulus page) 0b101_0001 = 0x51: header carries the
        // low 3 bits (001), one continuation byte carries 0b1010.
        assert_eq!(
            decode(&[0x98, 0x0A]),
            vec![Packet::Extension {
                hardware: false,
                value: 0x51
            }]
        );
        assert_eq!(
            decode(&[0x08]),
            vec![Packet::Extension {
                hardware: false,
                value: 0
            }]
        );
    }

    #[test]
    fn reports_invalid_bytes_and_resyncs() {
        assert_eq!(
            decode(&[0x80, 0x00, 0x00, 0x01, 0x41]),
            vec![
                Packet::Invalid { byte: 0x80 },
                Packet::Invalid { byte: 0x00 },
                Packet::Instrumentation {
                    port: 0,
                    size: 1,
                    payload: 0x41
                },
            ]
        );
    }

    #[test]
    fn keeps_partial_packets_across_feeds() {
        let bytes = [0x0E, 0x0F, 0x10, 0xC0, 0x80, 0x01, 0x0B, 1, 2, 3, 4];
        let whole = decode(&bytes);
        for split in 1..bytes.len() {
            let mut d = Decoder::new();
            let mut out = Vec::new();
            d.feed(&bytes[..split], &mut out);
            d.feed(&bytes[split..], &mut out);
            assert_eq!(out, whole, "split at {split}");
            assert_eq!(d.pending_bytes(), 0);
        }
    }

    #[test]
    fn after_sync_skips_noise_and_partial_packets() {
        // Line noise, then the tail of a 4-byte stimulus packet, then sync.
        let mut bytes = vec![0x55, 0xAA, 0x1B, 0x0E, 0x0E];
        bytes.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0x80, 0x01, b'A']);
        assert_eq!(find_sync(&bytes), Some(6), "last five zeros before 0x80");
        for split in 1..bytes.len() {
            let mut d = Decoder::after_sync();
            let mut out = Vec::new();
            d.feed(&bytes[..split], &mut out);
            d.feed(&bytes[split..], &mut out);
            assert_eq!(
                out,
                vec![
                    Packet::Sync,
                    Packet::Instrumentation {
                        port: 0,
                        size: 1,
                        payload: 0x41
                    }
                ],
                "split at {split}"
            );
            assert_eq!(d.skipped_bytes(), 6);
        }
    }

    #[test]
    fn after_sync_waits_when_no_sync_yet() {
        let mut d = Decoder::after_sync();
        let mut out = Vec::new();
        d.feed(&[0x01, 0x41, 0x01, 0x42], &mut out);
        assert!(out.is_empty());
        assert!(!d.is_synced());
    }

    #[test]
    fn timeline_applies_timestamps_to_preceding_packets() {
        let mut t = Timeline::with_decoder(Decoder::new(), 0);
        let mut out = Vec::new();
        // exception entered, LTS 100, PC sample, LTS 50, then an untimed packet.
        t.feed(
            &[
                0x0E, 0x0F, 0x10, 0xC0, 0x64, 0x17, 0, 0, 0, 8, 0xC0, 0x32, 0x01, b'x',
            ],
            &mut out,
        );
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].ticks, 100);
        assert_eq!(
            out[1],
            Timed {
                ticks: 150,
                packet: Packet::PcSample {
                    pc: Some(0x0800_0000)
                }
            }
        );
        assert_eq!(
            t.finish(),
            vec![Packet::Instrumentation {
                port: 0,
                size: 1,
                payload: u32::from(b'x')
            }]
        );
    }

    #[test]
    fn timeline_adds_extra_ticks_per_timestamp() {
        let mut t = Timeline::new();
        let mut out = Vec::new();
        // Two LTS2 packets of 3 ticks each, each covering one stimulus packet.
        t.feed(&[0x01, b'a', 0x30, 0x01, b'b', 0x30], &mut out);
        let ticks: Vec<_> = out.iter().map(|t| t.ticks).collect();
        assert_eq!(ticks, vec![3 + LTS_EXTRA_TICKS, 6 + 2 * LTS_EXTRA_TICKS]);
    }
}

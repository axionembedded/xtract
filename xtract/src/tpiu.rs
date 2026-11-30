//! TPIU (Trace Port Interface Unit) registers and formatter frame decoding.
//!
//! When the TPIU formatter is on, several trace sources (ETM, ITM) share one
//! stream: data is packed into 16-byte frames that carry 7-bit source IDs.
//! The formatter is required to get ETM data out over SWO, and a parallel
//! trace port always uses it, so [`Deframer`] is the first stage for any ETM
//! capture.
//!
//! Frame layout (CoreSight Architecture Specification, "Trace Formatter"):
//!
//! - Bytes 0, 2, .., 14 are either an ID change (bit 0 = 1, new ID in bits
//!   7:1) or a data byte whose bit 0 is stored in byte 15.
//! - Bytes 1, 3, .., 13 are always data.
//! - Byte 15 bit `k` is the low bit of data byte `2k`; for an ID change it
//!   says whether the change takes effect after the next byte (1) or
//!   immediately (0).
//! - `FF FF FF 7F` (full sync) aligns frames; `FF 7F` (half sync) is padding.
//!
//! Reference: orbuculum's `tpiuDecoder.c` (BSD-3-Clause), checked against the
//! CoreSight specification.

pub const TPIU_BASE: u64 = 0xE004_0000;
/// Supported Parallel Port Sizes.
pub const SSPSR: u64 = TPIU_BASE;
/// Current Parallel Port Size.
pub const CSPSR: u64 = TPIU_BASE + 0x004;
/// Asynchronous Clock Prescaler.
pub const ACPR: u64 = TPIU_BASE + 0x010;
/// Selected Pin Protocol: 0 parallel, 1 SWO Manchester, 2 SWO NRZ (UART).
pub const SPPR: u64 = TPIU_BASE + 0x0F0;
/// Formatter and Flush Status.
pub const FFSR: u64 = TPIU_BASE + 0x300;
/// Formatter and Flush Control. Bit 1 (EnFCont) enables continuous formatting.
pub const FFCR: u64 = TPIU_BASE + 0x304;
/// Formatter Synchronization Counter.
pub const FSCR: u64 = TPIU_BASE + 0x308;

const FRAME_LEN: usize = 16;
/// Trace ID 0 marks padding; 0x7F is reserved.
const NULL_ID: u8 = 0x00;

/// One byte of trace data and the source ID it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceByte {
    pub id: u8,
    pub byte: u8,
}

/// Counters for a [`Deframer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeframerStats {
    pub full_syncs: u64,
    pub half_syncs: u64,
    pub frames: u64,
    /// Bytes discarded before the first full sync.
    pub unsynced_bytes: u64,
}

/// Streaming TPIU formatter frame decoder.
#[derive(Debug, Default)]
pub struct Deframer {
    synced: bool,
    /// Last four bytes received, for full sync detection.
    window: u32,
    frame: [u8; FRAME_LEN],
    len: usize,
    /// First byte of a 16-bit pair, held until its partner arrives so half
    /// syncs (which are 16-bit aligned) can be dropped.
    low: Option<u8>,
    current_id: u8,
    stats: DeframerStats,
}

impl Deframer {
    /// Decoder for a stream that waits for a full sync to align frames, as
    /// over SWO or a trace port.
    pub fn new() -> Self {
        Self::default()
    }

    /// Decoder for data that starts on a frame boundary and may contain no
    /// full syncs, such as the contents of an ETB or TMC trace buffer.
    pub fn frame_aligned() -> Self {
        Self {
            synced: true,
            ..Self::default()
        }
    }

    pub fn stats(&self) -> DeframerStats {
        self.stats
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Feed raw TPIU bytes; appends demultiplexed data bytes to `out`.
    pub fn feed(&mut self, data: &[u8], out: &mut Vec<SourceByte>) {
        for &byte in data {
            self.window = (self.window << 8) | u32::from(byte);
            if self.window == 0xFFFF_FF7F {
                // A full sync realigns frames. Its leading 0xFF bytes have
                // already been taken as frame bytes; drop the partial frame.
                self.synced = true;
                self.stats.full_syncs += 1;
                self.len = 0;
                self.low = None;
                continue;
            }
            if !self.synced {
                self.stats.unsynced_bytes += 1;
                continue;
            }
            let Some(low) = self.low.take() else {
                self.low = Some(byte);
                continue;
            };
            if low == 0xFF && byte == 0x7F {
                self.stats.half_syncs += 1;
                continue;
            }
            self.frame[self.len] = low;
            self.frame[self.len + 1] = byte;
            self.len += 2;
            if self.len == FRAME_LEN {
                self.len = 0;
                self.stats.frames += 1;
                self.unpack(out);
            }
        }
    }

    fn unpack(&mut self, out: &mut Vec<SourceByte>) {
        let aux = self.frame[FRAME_LEN - 1];
        for pair in 0..FRAME_LEN / 2 {
            let i = 2 * pair;
            let first = self.frame[i];
            let aux_bit = (aux >> pair) & 1;
            let mut delayed_id = None;

            if first & 1 == 1 {
                let id = first >> 1;
                if aux_bit == 1 {
                    delayed_id = Some(id);
                } else {
                    self.current_id = id;
                }
            } else {
                self.emit(first | aux_bit, out);
            }

            // Byte 15 is the aux byte, not data.
            if i + 1 < FRAME_LEN - 1 {
                self.emit(self.frame[i + 1], out);
            }
            if let Some(id) = delayed_id {
                self.current_id = id;
            }
        }
    }

    fn emit(&self, byte: u8, out: &mut Vec<SourceByte>) {
        if self.current_id != NULL_ID {
            out.push(SourceByte {
                id: self.current_id,
                byte,
            });
        }
    }
}

/// Split demultiplexed bytes into one stream per source ID.
pub fn split_by_id(bytes: &[SourceByte]) -> std::collections::BTreeMap<u8, Vec<u8>> {
    let mut streams = std::collections::BTreeMap::<u8, Vec<u8>>::new();
    for b in bytes {
        streams.entry(b.id).or_default().push(b.byte);
    }
    streams
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a frame from (id, data) runs, as a formatter would, with every
    /// ID change taking effect immediately.
    fn frame(slots: [Slot; 15]) -> [u8; 16] {
        let mut f = [0u8; 16];
        let mut aux = 0u8;
        for (i, slot) in slots.iter().enumerate() {
            match *slot {
                Slot::Id(id) => {
                    assert!(i % 2 == 0, "ID changes only in even bytes");
                    f[i] = (id << 1) | 1;
                }
                Slot::Data(d) if i % 2 == 0 => {
                    f[i] = d & !1;
                    aux |= (d & 1) << (i / 2);
                }
                Slot::Data(d) => f[i] = d,
            }
        }
        f[15] = aux;
        f
    }

    #[derive(Clone, Copy)]
    enum Slot {
        Id(u8),
        Data(u8),
    }
    use Slot::{Data, Id};

    fn decode(raw: &[u8]) -> (Vec<SourceByte>, Deframer) {
        let mut d = Deframer::new();
        let mut out = Vec::new();
        d.feed(raw, &mut out);
        (out, d)
    }

    #[test]
    fn decodes_frame_with_id_changes_and_odd_low_bits() {
        let f = frame([
            Id(2),
            Data(0x11),
            Data(0x23), // even slot with low bit set: carried in aux
            Data(0x44),
            Id(1),
            Data(0x55),
            Data(0x66),
            Data(0x77),
            Data(0x89),
            Data(0x9A),
            Data(0xAB),
            Data(0xBC),
            Data(0xCD),
            Data(0xDE),
            Data(0xEF),
        ]);
        let mut raw = vec![0xFF, 0xFF, 0xFF, 0x7F];
        raw.extend_from_slice(&f);
        let (out, d) = decode(&raw);
        let ids: Vec<_> = out.iter().map(|b| (b.id, b.byte)).collect();
        assert_eq!(
            ids,
            vec![
                (2, 0x11),
                (2, 0x23),
                (2, 0x44),
                (1, 0x55),
                (1, 0x66),
                (1, 0x77),
                (1, 0x89),
                (1, 0x9A),
                (1, 0xAB),
                (1, 0xBC),
                (1, 0xCD),
                (1, 0xDE),
                (1, 0xEF),
            ]
        );
        assert_eq!(d.stats().frames, 1);
        assert_eq!(d.stats().full_syncs, 1);
    }

    #[test]
    fn delayed_id_change_applies_after_next_byte() {
        let mut f = frame([
            Id(3),
            Data(0x10),
            Id(4), // delayed: 0x20 still belongs to ID 3
            Data(0x20),
            Data(0x30),
            Data(0x40),
            Data(0x50),
            Data(0x60),
            Data(0x70),
            Data(0x80),
            Data(0x90),
            Data(0xA0),
            Data(0xB0),
            Data(0xC0),
            Data(0xD0),
        ]);
        f[15] |= 1 << 1; // aux bit for slot 2: delayed ID change
        let mut raw = vec![0xFF, 0xFF, 0xFF, 0x7F];
        raw.extend_from_slice(&f);
        let (out, _) = decode(&raw);
        assert_eq!(out[1], SourceByte { id: 3, byte: 0x20 });
        assert_eq!(out[2], SourceByte { id: 4, byte: 0x30 });
    }

    #[test]
    fn ignores_data_before_sync_half_syncs_and_null_id() {
        let f = frame([
            Id(0),
            Data(0x01), // padding on null ID
            Id(5),
            Data(0x02),
            Data(0x04),
            Data(0x06),
            Data(0x08),
            Data(0x0A),
            Data(0x0C),
            Data(0x0E),
            Data(0x10),
            Data(0x12),
            Data(0x14),
            Data(0x16),
            Data(0x18),
        ]);
        let mut raw = vec![0x12, 0x34, 0xFF, 0xFF, 0xFF, 0x7F];
        raw.extend_from_slice(&f[..8]);
        raw.extend_from_slice(&[0xFF, 0x7F]); // half sync mid-frame
        raw.extend_from_slice(&f[8..]);
        let (out, d) = decode(&raw);
        assert_eq!(out.len(), 12);
        assert!(out.iter().all(|b| b.id == 5));
        assert_eq!(out[0].byte, 0x02);
        assert_eq!(d.stats().half_syncs, 1);
        assert_eq!(
            d.stats().unsynced_bytes,
            5,
            "bytes before the sync completed"
        );
    }

    #[test]
    fn frame_aligned_decodes_without_sync() {
        let f = frame([
            Id(7),
            Data(0x10),
            Data(0x20),
            Data(0x30),
            Data(0x40),
            Data(0x50),
            Data(0x60),
            Data(0x70),
            Data(0x80),
            Data(0x90),
            Data(0xA0),
            Data(0xB0),
            Data(0xC0),
            Data(0xD0),
            Data(0xE0),
        ]);
        let mut d = Deframer::frame_aligned();
        let mut out = Vec::new();
        d.feed(&f, &mut out);
        assert_eq!(out.len(), 14);
        assert!(out.iter().all(|b| b.id == 7));
    }

    #[test]
    fn split_across_feeds_matches_whole() {
        let f = frame([
            Id(1),
            Data(1),
            Data(2),
            Data(3),
            Data(4),
            Data(5),
            Data(6),
            Data(7),
            Data(8),
            Data(9),
            Data(10),
            Data(11),
            Data(12),
            Data(13),
            Data(14),
        ]);
        let mut raw = vec![0xFF, 0xFF, 0xFF, 0x7F];
        raw.extend_from_slice(&f);
        raw.extend_from_slice(&f);
        let (whole, _) = decode(&raw);
        for split in 1..raw.len() {
            let mut d = Deframer::new();
            let mut out = Vec::new();
            d.feed(&raw[..split], &mut out);
            d.feed(&raw[split..], &mut out);
            assert_eq!(out, whole, "split at {split}");
        }
        assert_eq!(split_by_id(&whole)[&1].len(), 28);
    }
}

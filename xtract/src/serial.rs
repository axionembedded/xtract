//! Decode the PC sample stream that firmware sends over a UART with the
//! `xtract-target` crate, so a target can be profiled without a debug probe.
//!
//! The wire format is defined in [`xtract_target::protocol`]: COBS frames
//! with a Fletcher-16 checksum, carrying a periodic [`Header`] and batches of
//! PC samples numbered by sampling interrupt. [`Decoder`] turns bytes into
//! [`Record`]s; [`SampleCapture::from_records`] turns those into timed
//! [`PcSample`]s for [`crate::profile`] and [`crate::export`].

use crate::sampler::PcSample;
use std::time::Duration;
pub use xtract_target::protocol::{self, Header};
use xtract_target::protocol::{Frame, MAX_WIRE};

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Header(Header),
    /// PCs from consecutive sampling interrupts, the first at number `seq`.
    PcSamples {
        seq: u32,
        pcs: Vec<u32>,
    },
}

/// Counts of what the decoder saw.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames decoded.
    pub frames: u64,
    /// Frames rejected: bad checksum, bad encoding, or malformed.
    pub bad_frames: u64,
    /// Valid frames of a kind this version doesn't know.
    pub unknown_frames: u64,
    /// Bytes before the first frame delimiter, which belong to a frame whose
    /// start was missed.
    pub skipped_bytes: u64,
}

/// Splits a byte stream into frames and decodes them.
#[derive(Debug, Clone, Default)]
pub struct Decoder {
    block: Vec<u8>,
    oversized: bool,
    synced: bool,
    stats: Stats,
}

impl Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Decode `bytes`, appending complete frames to `out`. A frame split
    /// across calls is completed by a later call.
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Record>) {
        for &byte in bytes {
            if !self.synced {
                if byte == 0 {
                    self.synced = true;
                } else {
                    self.stats.skipped_bytes += 1;
                }
                continue;
            }
            if byte != 0 {
                if self.block.len() < MAX_WIRE {
                    self.block.push(byte);
                } else {
                    self.oversized = true;
                }
                continue;
            }
            if self.oversized {
                self.stats.bad_frames += 1;
            } else if !self.block.is_empty() {
                self.decode_block(out);
            }
            self.block.clear();
            self.oversized = false;
        }
    }

    fn decode_block(&mut self, out: &mut Vec<Record>) {
        match protocol::decode(&mut self.block) {
            Ok(Frame::Header(header)) => out.push(Record::Header(header)),
            Ok(frame @ Frame::PcSamples { seq, .. }) => out.push(Record::PcSamples {
                seq,
                pcs: frame.pcs().collect(),
            }),
            Ok(Frame::Unknown { .. }) => self.stats.unknown_frames += 1,
            Err(_) => {
                self.stats.bad_frames += 1;
                return;
            }
        }
        self.stats.frames += 1;
    }
}

/// PC samples from a serial capture, timed by the target's sampling period.
#[derive(Debug, Clone, PartialEq)]
pub struct SampleCapture {
    /// The first header in the capture.
    pub header: Header,
    /// Samples in order. `at` is target time from the first sample:
    /// interrupt number times the sample period.
    pub samples: Vec<PcSample>,
    /// Samples the target dropped because the link couldn't keep up (gaps
    /// in the sequence numbers).
    pub dropped: u64,
    /// Times the sequence numbers went backwards, i.e. the target restarted.
    /// Time keeps running across a restart.
    pub restarts: u32,
}

impl SampleCapture {
    /// Time the samples in `records`. Returns `None` without a header, since
    /// the sample period and clock are unknown.
    pub fn from_records(records: &[Record]) -> Option<Self> {
        let mut header = records.iter().find_map(|r| match r {
            Record::Header(h) => Some(*h),
            Record::PcSamples { .. } => None,
        })?;
        let first = header;
        let mut capture = Self {
            header: first,
            samples: Vec::new(),
            dropped: 0,
            restarts: 0,
        };
        // Time of the next sample, in seconds: f64 keeps the sum exact
        // enough over days of samples, and copes with a restart that
        // changes the period or clock.
        let mut next_at = 0.0f64;
        let mut expected: Option<u32> = None;
        for record in records {
            let (seq, pcs) = match record {
                Record::Header(h) => {
                    header = *h;
                    continue;
                }
                Record::PcSamples { seq, pcs } => (*seq, pcs),
            };
            let period = f64::from(header.sample_period) / f64::from(header.clock_hz.max(1));
            if let Some(expected) = expected {
                let gap = seq.wrapping_sub(expected);
                if gap < 0x8000_0000 {
                    capture.dropped += u64::from(gap);
                    next_at += f64::from(gap) * period;
                } else {
                    capture.restarts += 1;
                }
            }
            for &pc in pcs {
                capture.samples.push(PcSample {
                    pc,
                    at: Duration::from_secs_f64(next_at),
                });
                next_at += period;
            }
            expected = Some(seq.wrapping_add(pcs.len() as u32));
        }
        Some(capture)
    }

    /// Sampling rate the target was configured for, in Hz.
    pub fn sample_hz(&self) -> f64 {
        f64::from(self.header.clock_hz) / f64::from(self.header.sample_period.max(1))
    }

    /// Target time covered by the samples, including dropped ones.
    pub fn span(&self) -> Duration {
        let interval = Duration::from_secs_f64(1.0 / self.sample_hz().max(f64::EPSILON));
        self.samples
            .last()
            .map_or(Duration::ZERO, |s| s.at + interval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xtract_target::protocol::{METHOD_PC_SAMPLING, encode, encode_header, encode_pc_samples};

    const HEADER: Header = Header {
        method: METHOD_PC_SAMPLING,
        cpuid: 0x410F_C241,
        clock_hz: 1_000_000,
        sample_period: 1000,
    };

    fn wire(frames: &[(u32, &[u32])], header_first: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = [0u8; MAX_WIRE];
        if header_first {
            let n = encode_header(&HEADER, &mut buf);
            out.extend_from_slice(&buf[..n]);
        }
        for (seq, pcs) in frames {
            let n = encode_pc_samples(*seq, pcs, &mut buf);
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    #[test]
    fn decodes_byte_by_byte_after_a_partial_frame() {
        let mut bytes = vec![0x55, 0x12, 0x34, 0x00]; // tail of a frame we missed
        bytes.extend(wire(&[(0, &[1, 2]), (2, &[3])], true));
        let mut decoder = Decoder::new();
        let mut records = Vec::new();
        for b in &bytes {
            decoder.feed(std::slice::from_ref(b), &mut records);
        }
        assert_eq!(
            records,
            vec![
                Record::Header(HEADER),
                Record::PcSamples {
                    seq: 0,
                    pcs: vec![1, 2]
                },
                Record::PcSamples {
                    seq: 2,
                    pcs: vec![3]
                },
            ]
        );
        let stats = decoder.stats();
        assert_eq!(
            (stats.frames, stats.bad_frames, stats.skipped_bytes),
            (3, 0, 3)
        );
    }

    #[test]
    fn counts_corrupt_oversized_and_unknown_frames() {
        let mut bytes = vec![0];
        let mut good = wire(&[(0, &[1])], false);
        good[3] ^= 0x40;
        bytes.extend(&good);
        bytes.extend(std::iter::repeat_n(7, 500));
        bytes.push(0);
        let mut buf = [0u8; MAX_WIRE];
        let n = encode(0x42, &[&[1, 2]], &mut buf);
        bytes.extend_from_slice(&buf[..n]);
        let mut decoder = Decoder::new();
        let mut records = Vec::new();
        decoder.feed(&bytes, &mut records);
        assert!(records.is_empty());
        let stats = decoder.stats();
        assert_eq!(
            (stats.frames, stats.bad_frames, stats.unknown_frames),
            (1, 2, 1)
        );
    }

    #[test]
    fn times_samples_and_counts_drops_and_restarts() {
        // Samples before the first header are timed with it too.
        let bytes = [
            wire(&[(0, &[10, 11])], false),
            wire(&[(2, &[12]), (5, &[15, 16])], true),
            wire(&[(0, &[20])], false), // restart
        ]
        .concat();
        let mut records = Vec::new();
        Decoder::new().feed(&[&[0], &bytes[..]].concat(), &mut records);
        let capture = SampleCapture::from_records(&records).unwrap();
        let ms = |s: &PcSample| (s.pc, s.at.as_secs_f64() * 1e3);
        let got: Vec<_> = capture.samples.iter().map(ms).collect();
        let want = [
            (10, 0.0),
            (11, 1.0),
            (12, 2.0),
            (15, 5.0),
            (16, 6.0),
            (20, 7.0),
        ];
        assert_eq!(got.len(), want.len());
        for (g, w) in got.iter().zip(want) {
            assert_eq!(g.0, w.0);
            assert!((g.1 - w.1).abs() < 1e-6, "{g:?} vs {w:?}");
        }
        assert_eq!(capture.dropped, 2);
        assert_eq!(capture.restarts, 1);
        assert_eq!(capture.sample_hz(), 1000.0);
        assert_eq!(capture.span(), Duration::from_millis(8));
    }

    #[test]
    fn needs_a_header() {
        let mut records = Vec::new();
        Decoder::new().feed(
            &[&[0], &wire(&[(0, &[1])], false)[..]].concat(),
            &mut records,
        );
        assert_eq!(records.len(), 1);
        assert!(SampleCapture::from_records(&records).is_none());
    }
}

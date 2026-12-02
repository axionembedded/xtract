//! Decode what firmware sends over a UART with the `xtract-target` crate (PC
//! samples and timestamped events), so a target can be profiled and timed
//! without a debug probe.
//!
//! The wire format is defined in [`xtract_target::protocol`]: COBS frames
//! with a Fletcher-16 checksum, carrying a periodic [`Header`], batches of
//! PC samples numbered by sampling interrupt, and events. [`Decoder`] turns
//! bytes into [`Record`]s; [`SerialCapture::from_records`] times them;
//! [`summarize_events`] gives per-ID counts, intervals and span durations.

use crate::sampler::PcSample;
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::Duration;
pub use xtract_target::protocol::{self, Event, EventKind, Header};
use xtract_target::protocol::{Frame, MAX_WIRE};

/// A decoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    Header(Header),
    /// PCs from consecutive sampling interrupts, the first at number `seq`
    /// and core cycle count `timestamp`.
    PcSamples {
        seq: u32,
        timestamp: u32,
        pcs: Vec<u32>,
    },
    Event(Event),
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
            Ok(frame @ Frame::PcSamples { seq, timestamp, .. }) => out.push(Record::PcSamples {
                seq,
                timestamp,
                pcs: frame.pcs().collect(),
            }),
            Ok(Frame::Event(event)) => out.push(Record::Event(event)),
            Ok(Frame::Unknown { .. }) => self.stats.unknown_frames += 1,
            Err(_) => {
                self.stats.bad_frames += 1;
                return;
            }
        }
        self.stats.frames += 1;
    }
}

/// An event with its time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimedEvent {
    /// Core clock cycles since the start of the capture.
    pub cycles: u64,
    /// `cycles` as time.
    pub at: Duration,
    pub id: u8,
    pub kind: EventKind,
    pub value: Option<u32>,
}

/// Samples and events from a serial capture, on one timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct SerialCapture {
    /// The first header in the capture.
    pub header: Header,
    /// Samples in order. `at` is target time since the start of the capture.
    pub samples: Vec<PcSample>,
    /// Events in order.
    pub events: Vec<TimedEvent>,
    /// Samples the target dropped because the link couldn't keep up (gaps
    /// in the sample sequence numbers).
    pub dropped_samples: u64,
    /// Events the target dropped (gaps in the event sequence numbers).
    pub dropped_events: u64,
    /// Whether the target restarted during the capture (the sample sequence
    /// numbers went backwards). Decoding stops there, because the times
    /// before and after a restart aren't related.
    pub restarted: bool,
}

impl SerialCapture {
    /// Time the samples and events in `records`. Returns `None` without a
    /// header, since the clock and sample period are unknown.
    ///
    /// With timestamps (see [`Header::has_timestamps`]), every frame carries
    /// a 32-bit cycle count, which is unwrapped assuming consecutive frames
    /// are less than 2^31 cycles apart. Without them, samples are timed by
    /// sequence number times the sample period, and events are skipped.
    pub fn from_records(records: &[Record]) -> Option<Self> {
        let header = records.iter().find_map(|r| match r {
            Record::Header(h) => Some(*h),
            _ => None,
        })?;
        let clock = f64::from(header.clock_hz.max(1));
        let period = u64::from(header.sample_period);
        let timestamps = header.has_timestamps();

        // Cycle times, before the origin is known.
        let mut samples: Vec<(u64, u32)> = Vec::new();
        let mut events: Vec<(u64, Event)> = Vec::new();
        let mut capture = Self {
            header,
            samples: Vec::new(),
            events: Vec::new(),
            dropped_samples: 0,
            dropped_events: 0,
            restarted: false,
        };
        let mut unwrapped: Option<u64> = None;
        let mut unwrap = |ts: u32| -> u64 {
            let t = match unwrapped {
                // Headroom below the first value, for small steps back.
                None => u64::from(ts) + (1 << 32),
                Some(last) => {
                    last.wrapping_add_signed(i64::from(ts.wrapping_sub(last as u32) as i32))
                }
            };
            unwrapped = Some(t);
            t
        };
        let mut next_sample_seq: Option<u32> = None;
        let mut next_event_seq: Option<u16> = None;
        let mut seq_cycles = 0u64; // sample time without timestamps
        for record in records {
            match record {
                Record::Header(_) => {}
                Record::PcSamples {
                    seq,
                    timestamp,
                    pcs,
                } => {
                    if let Some(expected) = next_sample_seq {
                        let gap = seq.wrapping_sub(expected);
                        if gap >= 0x8000_0000 {
                            capture.restarted = true;
                            break;
                        }
                        capture.dropped_samples += u64::from(gap);
                        seq_cycles += u64::from(gap) * period;
                    }
                    let first = if timestamps {
                        unwrap(*timestamp)
                    } else {
                        seq_cycles
                    };
                    for (i, &pc) in pcs.iter().enumerate() {
                        samples.push((first + i as u64 * period, pc));
                    }
                    seq_cycles += pcs.len() as u64 * period;
                    next_sample_seq = Some(seq.wrapping_add(pcs.len() as u32));
                }
                Record::Event(event) if timestamps => {
                    if let Some(expected) = next_event_seq {
                        let gap = event.seq.wrapping_sub(expected);
                        if gap < 0x8000 {
                            capture.dropped_events += u64::from(gap);
                        }
                    }
                    next_event_seq = Some(event.seq.wrapping_add(1));
                    events.push((unwrap(event.timestamp), *event));
                }
                Record::Event(_) => {}
            }
        }

        let origin = samples
            .iter()
            .map(|s| s.0)
            .chain(events.iter().map(|e| e.0))
            .min()
            .unwrap_or(0);
        let at = |cycles: u64| Duration::from_secs_f64(cycles as f64 / clock);
        capture.samples = samples
            .into_iter()
            .map(|(t, pc)| PcSample {
                pc,
                at: at(t - origin),
            })
            .collect();
        capture.events = events
            .into_iter()
            .map(|(t, e)| TimedEvent {
                cycles: t - origin,
                at: at(t - origin),
                id: e.id,
                kind: e.kind,
                value: e.value,
            })
            .collect();
        Some(capture)
    }

    /// Sampling rate the target was configured for, in Hz (0 if it doesn't
    /// sample).
    pub fn sample_hz(&self) -> f64 {
        if self.header.sample_period == 0 {
            return 0.0;
        }
        f64::from(self.header.clock_hz) / f64::from(self.header.sample_period)
    }

    /// Target time from the first sample or event to the last.
    pub fn span(&self) -> Duration {
        let last_sample = self.samples.last().map(|s| s.at);
        let last_event = self.events.last().map(|e| e.at);
        last_sample.max(last_event).unwrap_or_default()
    }
}

/// Minimum, mean and maximum of a set of cycle counts.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct CycleStats {
    pub count: u64,
    pub min: u64,
    pub mean: f64,
    pub max: u64,
}

impl CycleStats {
    fn from(values: &[u64]) -> Option<Self> {
        let (&min, &max) = (values.iter().min()?, values.iter().max()?);
        Some(Self {
            count: values.len() as u64,
            min,
            mean: values.iter().sum::<u64>() as f64 / values.len() as f64,
            max,
        })
    }
}

/// What the events with one ID did.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EventSummary {
    pub id: u8,
    /// Instant events.
    pub instants: u64,
    /// Completed spans (a begin followed by an end).
    pub spans: u64,
    /// Cycles between consecutive occurrences (instants, or span begins).
    pub interval: Option<CycleStats>,
    /// Span durations in cycles.
    pub duration: Option<CycleStats>,
    /// The latest instant's value.
    pub last_value: Option<u32>,
    /// Ends without a begin, plus a begin still open at the end.
    pub unmatched: u64,
}

/// Summarize events per ID, in ID order. A span is an [`EventKind::Begin`]
/// and the next [`EventKind::End`] with the same ID.
pub fn summarize_events(events: &[TimedEvent]) -> Vec<EventSummary> {
    #[derive(Default)]
    struct Acc {
        instants: u64,
        starts: Vec<u64>,
        durations: Vec<u64>,
        open: Option<u64>,
        last_value: Option<u32>,
        unmatched: u64,
    }
    let mut by_id: BTreeMap<u8, Acc> = BTreeMap::new();
    for e in events {
        let acc = by_id.entry(e.id).or_default();
        match e.kind {
            EventKind::Instant => {
                acc.instants += 1;
                acc.starts.push(e.cycles);
                acc.last_value = e.value;
            }
            EventKind::Begin => {
                if acc.open.replace(e.cycles).is_some() {
                    acc.unmatched += 1;
                }
                acc.starts.push(e.cycles);
            }
            EventKind::End => match acc.open.take() {
                Some(begin) => acc.durations.push(e.cycles - begin),
                None => acc.unmatched += 1,
            },
        }
    }
    by_id
        .into_iter()
        .map(|(id, acc)| {
            let intervals: Vec<u64> = acc.starts.windows(2).map(|w| w[1] - w[0]).collect();
            EventSummary {
                id,
                instants: acc.instants,
                spans: acc.durations.len() as u64,
                interval: CycleStats::from(&intervals),
                duration: CycleStats::from(&acc.durations),
                last_value: acc.last_value,
                unmatched: acc.unmatched + u64::from(acc.open.is_some()),
            }
        })
        .collect()
}

/// An event as one line of JSON (see [`crate::export::write_json_lines`]).
#[derive(Debug, Clone, Serialize)]
pub struct EventRecord {
    pub stream: &'static str,
    pub cycles: u64,
    pub seconds: f64,
    pub id: u8,
    pub name: String,
    /// `instant`, `begin` or `end`.
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<u32>,
}

impl EventRecord {
    pub fn new(event: &TimedEvent, name: String) -> Self {
        Self {
            stream: "event",
            cycles: event.cycles,
            seconds: event.at.as_secs_f64(),
            id: event.id,
            name,
            kind: kind_name(event.kind),
            value: event.value,
        }
    }
}

/// `instant`, `begin` or `end`.
pub fn kind_name(kind: EventKind) -> &'static str {
    match kind {
        EventKind::Instant => "instant",
        EventKind::Begin => "begin",
        EventKind::End => "end",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xtract_target::protocol::{
        FLAG_TIMESTAMPS, METHOD_PC_SAMPLING, encode, encode_event, encode_header, encode_pc_samples,
    };

    const HEADER: Header = Header {
        method: METHOD_PC_SAMPLING,
        flags: FLAG_TIMESTAMPS,
        cpuid: 0x410F_C241,
        clock_hz: 1_000_000,
        sample_period: 1000,
    };

    enum F<'a> {
        H(Header),
        S(u32, u32, &'a [u32]),
        E(u16, u32, u8, EventKind, Option<u32>),
    }

    fn wire(frames: &[F]) -> Vec<u8> {
        let mut out = vec![0];
        let mut buf = [0u8; MAX_WIRE];
        for f in frames {
            let n = match f {
                F::H(h) => encode_header(h, &mut buf),
                F::S(seq, ts, pcs) => encode_pc_samples(*seq, *ts, pcs, &mut buf),
                F::E(seq, timestamp, id, kind, value) => encode_event(
                    &Event {
                        seq: *seq,
                        timestamp: *timestamp,
                        id: *id,
                        kind: *kind,
                        value: *value,
                    },
                    &mut buf,
                ),
            };
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    fn capture(frames: &[F]) -> SerialCapture {
        let mut records = Vec::new();
        Decoder::new().feed(&wire(frames), &mut records);
        SerialCapture::from_records(&records).unwrap()
    }

    #[test]
    fn decodes_byte_by_byte_after_a_partial_frame() {
        let mut bytes = vec![0x55, 0x12, 0x34]; // tail of a missed frame
        bytes.extend(wire(&[F::H(HEADER), F::S(0, 9, &[1, 2])]));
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
                    timestamp: 9,
                    pcs: vec![1, 2]
                },
            ]
        );
        let stats = decoder.stats();
        assert_eq!(
            (stats.frames, stats.bad_frames, stats.skipped_bytes),
            (2, 0, 3)
        );
    }

    #[test]
    fn counts_corrupt_oversized_and_unknown_frames() {
        let mut bytes = wire(&[F::S(0, 0, &[1])]);
        bytes[4] ^= 0x40;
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
    fn times_samples_and_events_across_counter_wrap() {
        // Timestamps start near the top of the 32-bit counter and wrap. A
        // sample batch can carry an older timestamp than an event sent just
        // before it.
        let base = u32::MAX - 1500;
        let c = capture(&[
            F::E(7, base, 3, EventKind::Instant, Some(42)),
            F::S(0, base.wrapping_add(500), &[10, 11]),
            F::H(HEADER),
            F::E(8, base.wrapping_add(2600), 1, EventKind::Begin, None),
            F::S(5, base.wrapping_add(3500), &[15]), // 3 samples dropped
            F::E(10, base.wrapping_add(2700), 1, EventKind::End, None), // 1 event dropped
        ]);
        let samples: Vec<_> = c.samples.iter().map(|s| (s.pc, s.at.as_micros())).collect();
        assert_eq!(samples, [(10, 500), (11, 1500), (15, 3500)]);
        let events: Vec<_> = c.events.iter().map(|e| (e.id, e.cycles, e.kind)).collect();
        assert_eq!(
            events,
            [
                (3, 0, EventKind::Instant),
                (1, 2600, EventKind::Begin),
                (1, 2700, EventKind::End)
            ]
        );
        assert_eq!(c.events[0].value, Some(42));
        assert_eq!((c.dropped_samples, c.dropped_events), (3, 1));
        assert!(!c.restarted);
        assert_eq!(c.span(), Duration::from_micros(3500));
    }

    #[test]
    fn without_timestamps_samples_use_sequence_numbers_and_events_are_skipped() {
        let header = Header { flags: 0, ..HEADER };
        let c = capture(&[
            F::S(0, 0, &[10, 11]),
            F::H(header),
            F::S(5, 0, &[15]),
            F::E(0, 0, 1, EventKind::Begin, None),
        ]);
        let samples: Vec<_> = c.samples.iter().map(|s| (s.pc, s.at.as_micros())).collect();
        assert_eq!(samples, [(10, 0), (11, 1000), (15, 5000)]);
        assert!(c.events.is_empty());
        assert_eq!(c.dropped_samples, 3);
    }

    #[test]
    fn stops_at_a_restart() {
        let c = capture(&[
            F::H(HEADER),
            F::S(100, 0, &[1]),
            F::S(0, 5, &[2]), // restarted
            F::S(1, 1005, &[3]),
        ]);
        assert!(c.restarted);
        assert_eq!(c.samples.len(), 1);
    }

    #[test]
    fn needs_a_header() {
        let mut records = Vec::new();
        Decoder::new().feed(&wire(&[F::S(0, 0, &[1])]), &mut records);
        assert_eq!(records.len(), 1);
        assert!(SerialCapture::from_records(&records).is_none());
    }

    #[test]
    fn summarizes_spans_and_instants() {
        use EventKind::*;
        let t = |cycles, id, kind, value| TimedEvent {
            cycles,
            at: Duration::ZERO,
            id,
            kind,
            value,
        };
        let summary = summarize_events(&[
            t(0, 0, Begin, None),
            t(30, 0, End, None),
            t(5, 2, Instant, Some(1)),
            t(100, 0, Begin, None),
            t(160, 0, End, None),
            t(1005, 2, Instant, Some(2)),
            t(1100, 0, End, None),   // unmatched
            t(1200, 1, Begin, None), // still open
        ]);
        assert_eq!(summary.len(), 3);
        let heavy = &summary[0];
        assert_eq!((heavy.id, heavy.spans, heavy.unmatched), (0, 2, 1));
        let d = heavy.duration.unwrap();
        assert_eq!((d.min, d.mean, d.max), (30, 45.0, 60));
        assert_eq!(heavy.interval.unwrap().mean, 100.0);
        assert_eq!((summary[1].spans, summary[1].unmatched), (0, 1));
        let tick = &summary[2];
        assert_eq!((tick.instants, tick.last_value), (2, Some(2)));
        assert_eq!(tick.interval.unwrap().min, 1000);
    }
}

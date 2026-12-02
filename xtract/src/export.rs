//! File exports of decoded trace.
//!
//! - [`write_json_lines`]: one JSON object per decoded packet, for scripting
//!   (`jq`, pandas, ...). See [`ItmRecord`] and [`EtmRecord`].
//! - [`Perfetto`]: Chrome trace-event JSON, which <https://ui.perfetto.dev>
//!   (and `chrome://tracing`) open as a zoomable timeline with one track per
//!   kind of event.
//!
//! The PC-sample profile exports (folded stacks, speedscope) are in
//! [`crate::profile`].

use crate::itm::{ExceptionAction, Packet, Timed};
use crate::profile;
use crate::sampler::PcSample;
use crate::serial::{EventKind, TimedEvent};
use crate::swv::exception_name;
use crate::symbols::SymbolTable;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, Write};

/// Write each record as one line of JSON.
pub fn write_json_lines<T: Serialize>(
    records: impl IntoIterator<Item = T>,
    out: &mut impl Write,
) -> io::Result<()> {
    for record in records {
        serde_json::to_writer(&mut *out, &record)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

/// An ITM/DWT packet with its time.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ItmRecord<'a> {
    pub stream: &'static str,
    /// Timestamp clock ticks (core cycles) since capture start.
    pub ticks: u64,
    /// `ticks` converted with the trace clock.
    pub seconds: f64,
    pub packet: &'a Packet,
}

impl<'a> ItmRecord<'a> {
    /// Records for timed packets, with time measured from the first packet.
    pub fn from_timed(packets: &'a [Timed], ticks_per_second: f64) -> impl Iterator<Item = Self> {
        let start = packets.first().map_or(0, |p| p.ticks);
        packets.iter().map(move |t| ItmRecord {
            stream: "itm",
            ticks: t.ticks - start,
            seconds: (t.ticks - start) as f64 / ticks_per_second,
            packet: &t.packet,
        })
    }
}

/// An ETM packet with its position in the stream (ETM packets carry no
/// time unless timestamps or cycle counting are enabled).
#[derive(Debug, Clone, Copy, Serialize)]
pub struct EtmRecord<'a, P: Serialize> {
    pub stream: &'static str,
    pub index: usize,
    pub packet: &'a P,
}

impl<'a, P: Serialize> EtmRecord<'a, P> {
    pub fn from_packets(packets: &'a [P]) -> impl Iterator<Item = Self> {
        packets.iter().enumerate().map(|(index, packet)| EtmRecord {
            stream: "etm",
            index,
            packet,
        })
    }
}

const PID: u32 = 1;
const TID_EXCEPTIONS: u32 = 1;
const TID_PC_SAMPLES: u32 = 2;
const TID_ITM_TEXT: u32 = 3;
const TID_ITM_PORT_BASE: u32 = 100;
const TID_EVENT_BASE: u32 = 1000;

/// Builder for a Chrome trace-event JSON file (Perfetto's legacy JSON format).
///
/// Times are in microseconds from the start of the capture.
#[derive(Debug, Clone)]
pub struct Perfetto {
    process: String,
    events: Vec<Value>,
    tracks: BTreeMap<u32, String>,
}

impl Perfetto {
    /// `process` names the top-level group in the UI (e.g. the firmware).
    pub fn new(process: &str) -> Self {
        Self {
            process: process.to_string(),
            events: Vec::new(),
            tracks: BTreeMap::new(),
        }
    }

    fn track(&mut self, tid: u32, name: &str) {
        self.tracks.entry(tid).or_insert_with(|| name.to_string());
    }

    fn span(&mut self, tid: u32, name: &str, ts: f64, dur: f64, args: Value) {
        self.events.push(json!({
            "ph": "X", "pid": PID, "tid": tid, "name": name,
            "ts": ts, "dur": dur.max(0.0), "args": args,
        }));
    }

    /// A marker on track `tid`, or with `process_wide`, on the process as a
    /// whole. Perfetto puts global-scope (`"g"`) instants on a separate
    /// unnamed track, so process scope is used instead.
    fn instant(&mut self, tid: u32, name: &str, ts: f64, process_wide: bool, args: Value) {
        self.events.push(json!({
            "ph": "i", "pid": PID, "tid": tid, "name": name, "ts": ts,
            "s": if process_wide { "p" } else { "t" }, "args": args,
        }));
    }

    /// Add PC samples as a track showing which function was running: runs of
    /// consecutive samples in the same function become one span.
    pub fn add_pc_samples(
        &mut self,
        samples: &[PcSample],
        symbols: Option<&SymbolTable>,
        track: &str,
    ) {
        if samples.is_empty() {
            return;
        }
        self.track(TID_PC_SAMPLES, track);
        let us = |s: &PcSample| s.at.as_secs_f64() * 1e6;
        // Width of the final span: the mean sample interval.
        let mean = if samples.len() > 1 {
            (us(&samples[samples.len() - 1]) - us(&samples[0])) / (samples.len() - 1) as f64
        } else {
            0.0
        };
        let mut start = 0;
        for i in 1..=samples.len() {
            let label = profile::label(samples[start].pc, symbols);
            let same = i < samples.len() && profile::label(samples[i].pc, symbols) == label;
            if same {
                continue;
            }
            let begin = us(&samples[start]);
            let end = samples.get(i).map_or(us(&samples[i - 1]) + mean, us);
            let count = i - start;
            self.span(
                TID_PC_SAMPLES,
                &label,
                begin,
                end - begin,
                json!({ "samples": count, "first_pc": format!("{:#010x}", samples[start].pc) }),
            );
            start = i;
        }
    }

    /// Add `xtract-target` events, one track per event ID: spans (a begin
    /// and the next end with the same ID) as slices, instants as markers
    /// with their value. `name` names each ID. Times must be from the same
    /// origin as any PC samples added.
    pub fn add_events(&mut self, events: &[TimedEvent], name: impl Fn(u8) -> String) {
        let mut open: BTreeMap<u8, &TimedEvent> = BTreeMap::new();
        for e in events {
            let tid = TID_EVENT_BASE + u32::from(e.id);
            let label = name(e.id);
            self.track(tid, &label);
            let us = |e: &TimedEvent| e.at.as_secs_f64() * 1e6;
            match e.kind {
                EventKind::Instant => self.instant(
                    tid,
                    &label,
                    us(e),
                    false,
                    json!({ "value": e.value, "cycles": e.cycles }),
                ),
                EventKind::Begin => {
                    open.insert(e.id, e);
                }
                EventKind::End => {
                    if let Some(begin) = open.remove(&e.id) {
                        self.span(
                            tid,
                            &label,
                            us(begin),
                            us(e) - us(begin),
                            json!({ "cycles": e.cycles - begin.cycles }),
                        );
                    }
                }
            }
        }
    }

    /// Add ITM/DWT trace: exceptions as nested spans, ITM port 0 as text
    /// lines, other ITM ports as markers with their value, and overflows.
    /// `ticks_per_second` is the timestamp clock (the core clock).
    pub fn add_swv(&mut self, packets: &[Timed], ticks_per_second: f64) {
        let start = packets.first().map_or(0, |p| p.ticks);
        let us = |ticks: u64| (ticks - start) as f64 / ticks_per_second * 1e6;
        let mut active: Vec<(u16, f64)> = Vec::new();
        let mut line = Vec::new();

        for &Timed { ticks, packet } in packets {
            let ts = us(ticks);
            match packet {
                Packet::Exception { number, action } => match action {
                    ExceptionAction::Entered => active.push((number, ts)),
                    ExceptionAction::Exited => {
                        if let Some(pos) = active.iter().rposition(|&(n, _)| n == number) {
                            let (_, begin) = active.remove(pos);
                            self.track(TID_EXCEPTIONS, "Exceptions");
                            self.span(
                                TID_EXCEPTIONS,
                                &exception_name(number),
                                begin,
                                ts - begin,
                                json!({ "number": number }),
                            );
                        }
                    }
                    ExceptionAction::Returned => {}
                },
                Packet::Instrumentation {
                    port: 0,
                    size,
                    payload,
                } => {
                    for &b in &payload.to_le_bytes()[..usize::from(size)] {
                        if b == b'\n' {
                            self.track(TID_ITM_TEXT, "ITM port 0 (text)");
                            let text = String::from_utf8_lossy(&line).into_owned();
                            self.instant(TID_ITM_TEXT, &text, ts, false, json!({}));
                            line.clear();
                        } else {
                            line.push(b);
                        }
                    }
                }
                Packet::Instrumentation { port, payload, .. } => {
                    let tid = TID_ITM_PORT_BASE + u32::from(port);
                    self.track(tid, &format!("ITM port {port}"));
                    self.instant(
                        tid,
                        &payload.to_string(),
                        ts,
                        false,
                        json!({ "value": payload }),
                    );
                }
                Packet::Overflow => {
                    // Exits after this point may belong to entries we never saw.
                    active.clear();
                    self.instant(
                        TID_EXCEPTIONS,
                        "ITM overflow (data lost)",
                        ts,
                        true,
                        json!({}),
                    );
                }
                _ => {}
            }
        }
        for (number, begin) in active {
            self.track(TID_EXCEPTIONS, "Exceptions");
            self.instant(
                TID_EXCEPTIONS,
                &format!("{} (exit not captured)", exception_name(number)),
                begin,
                false,
                json!({ "number": number }),
            );
        }
    }

    pub fn to_json(&self) -> Value {
        let mut events = vec![json!({
            "ph": "M", "pid": PID, "name": "process_name", "args": { "name": self.process },
        })];
        for (tid, name) in &self.tracks {
            events.push(json!({
                "ph": "M", "pid": PID, "tid": tid, "name": "thread_name", "args": { "name": name },
            }));
            events.push(json!({
                "ph": "M", "pid": PID, "tid": tid, "name": "thread_sort_index",
                "args": { "sort_index": tid },
            }));
        }
        events.extend(self.events.iter().cloned());
        json!({ "traceEvents": events, "displayTimeUnit": "ns" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::symbols::Symbol;
    use std::time::Duration;

    fn at(ticks: u64, packet: Packet) -> Timed {
        Timed { ticks, packet }
    }

    fn events_named<'a>(v: &'a Value, name: &str) -> Vec<&'a Value> {
        v["traceEvents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["name"] == name)
            .collect()
    }

    fn has_track(v: &Value, name: &str) -> bool {
        events_named(v, "thread_name")
            .iter()
            .any(|e| e["args"]["name"] == name)
    }

    #[test]
    fn swv_exceptions_become_nested_spans() {
        use ExceptionAction::*;
        let exc = |number, action| Packet::Exception { number, action };
        // 16 ticks per microsecond.
        let packets = [
            at(1000, exc(15, Entered)),
            at(1160, exc(16, Entered)),
            at(1320, exc(16, Exited)),
            at(1640, exc(15, Exited)),
            at(2000, exc(15, Entered)), // never exits
        ];
        let mut p = Perfetto::new("fw");
        p.add_swv(&packets, 16e6);
        let v = p.to_json();
        let systick = events_named(&v, "SysTick");
        assert_eq!(systick.len(), 1);
        assert_eq!(systick[0]["ph"], "X");
        assert_eq!(systick[0]["ts"], 0.0);
        assert_eq!(systick[0]["dur"], 40.0);
        let irq = events_named(&v, "IRQ0");
        assert_eq!(
            (irq[0]["ts"].as_f64(), irq[0]["dur"].as_f64()),
            (Some(10.0), Some(10.0))
        );
        assert_eq!(
            events_named(&v, "SysTick (exit not captured)")[0]["ph"],
            "i"
        );
        assert!(has_track(&v, "Exceptions"));
    }

    #[test]
    fn swv_text_ports_and_overflow() {
        let stim = |port, size, payload| Packet::Instrumentation {
            port,
            size,
            payload,
        };
        let packets = [
            at(0, stim(0, 2, u32::from_le_bytes(*b"hi\0\0"))),
            at(16, stim(0, 1, u32::from(b'\n'))),
            at(32, stim(1, 4, 42)),
            at(48, Packet::Overflow),
        ];
        let mut p = Perfetto::new("fw");
        p.add_swv(&packets, 16e6);
        let v = p.to_json();
        assert_eq!(events_named(&v, "hi")[0]["ts"], 1.0);
        assert_eq!(events_named(&v, "42")[0]["args"]["value"], 42);
        assert!(has_track(&v, "ITM port 1"));
        assert!(has_track(&v, "ITM port 0 (text)"));
        assert_eq!(events_named(&v, "ITM overflow (data lost)")[0]["s"], "p");
    }

    #[test]
    fn pc_samples_merge_runs_of_the_same_function() {
        let table = SymbolTable::new(vec![
            Symbol {
                name: "a".into(),
                address: 0x100,
                size: 0x10,
            },
            Symbol {
                name: "b".into(),
                address: 0x200,
                size: 0x10,
            },
        ]);
        let samples: Vec<_> = [0x100, 0x104, 0x200, 0x100]
            .iter()
            .enumerate()
            .map(|(i, &pc)| PcSample {
                pc,
                at: Duration::from_micros(10 * i as u64),
            })
            .collect();
        let mut p = Perfetto::new("fw");
        p.add_pc_samples(&samples, Some(&table), "PC samples");
        let v = p.to_json();
        let a = events_named(&v, "a");
        assert_eq!(a.len(), 2);
        assert_eq!(
            (a[0]["ts"].as_f64(), a[0]["dur"].as_f64()),
            (Some(0.0), Some(20.0))
        );
        assert_eq!(a[0]["args"]["samples"], 2);
        assert_eq!(a[1]["dur"], 10.0, "last span uses the mean interval");
        assert_eq!(events_named(&v, "b")[0]["dur"], 10.0);
    }

    #[test]
    fn json_lines_are_one_object_per_packet() {
        let packets = [
            at(
                100,
                Packet::Exception {
                    number: 15,
                    action: ExceptionAction::Entered,
                },
            ),
            at(116, Packet::Overflow),
        ];
        let mut out = Vec::new();
        write_json_lines(ItmRecord::from_timed(&packets, 16e6), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["packet"]["type"], "Exception");
        assert_eq!(lines[0]["packet"]["data"]["number"], 15);
        assert_eq!(lines[0]["packet"]["data"]["action"], "Entered");
        assert_eq!(lines[1]["ticks"], 16);
        assert_eq!(lines[1]["seconds"], 1e-6);
        assert_eq!(lines[1]["packet"]["type"], "Overflow");

        let etm = [
            crate::etmv3::Packet::ASync,
            crate::etmv3::Packet::CycleCount(5),
        ];
        let mut out = Vec::new();
        write_json_lines(EtmRecord::from_packets(&etm), &mut out).unwrap();
        let second: Value =
            serde_json::from_str(String::from_utf8(out).unwrap().lines().nth(1).unwrap()).unwrap();
        assert_eq!(
            second,
            json!({"stream": "etm", "index": 1, "packet": {"type": "CycleCount", "data": 5}})
        );
    }
}

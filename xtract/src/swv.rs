//! Summaries of a Serial Wire Viewer (ITM/DWT over SWO) capture.

use crate::itm::{ExceptionAction, Packet, Timed};
use crate::sampler::PcSample;
use std::collections::BTreeMap;
use std::time::Duration;

/// Name of exception number `n` (as reported by DWT exception trace).
pub fn exception_name(n: u16) -> String {
    match n {
        0 => "Thread".into(),
        1 => "Reset".into(),
        2 => "NMI".into(),
        3 => "HardFault".into(),
        4 => "MemManage".into(),
        5 => "BusFault".into(),
        6 => "UsageFault".into(),
        7 => "SecureFault".into(),
        11 => "SVCall".into(),
        12 => "DebugMonitor".into(),
        14 => "PendSV".into(),
        15 => "SysTick".into(),
        n if n >= 16 => format!("IRQ{}", n - 16),
        n => format!("Exception{n}"),
    }
}

/// Intervals between successive events, skipping intervals that span a gap
/// (an ITM overflow, after which events may be missing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Periods {
    last: Option<u64>,
    sum: u64,
    count: u64,
}

impl Periods {
    fn record(&mut self, ticks: u64) {
        if let Some(last) = self.last {
            self.sum += ticks - last;
            self.count += 1;
        }
        self.last = Some(ticks);
    }

    fn gap(&mut self) {
        self.last = None;
    }

    fn mean(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum as f64 / self.count as f64)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExceptionStats {
    pub number: u16,
    pub entries: u64,
    /// Entries with a matching exit; durations cover only these.
    pub completed: u64,
    /// Ticks from entry to exit, including time in nested exceptions.
    pub total_ticks: u64,
    pub max_ticks: u64,
    periods: Periods,
}

impl ExceptionStats {
    pub fn mean_ticks(&self) -> Option<f64> {
        (self.completed > 0).then(|| self.total_ticks as f64 / self.completed as f64)
    }

    /// Mean time between consecutive entries, excluding intervals that span
    /// an ITM overflow.
    pub fn mean_period_ticks(&self) -> Option<f64> {
        self.periods.mean()
    }
}

/// Writes to one ITM stimulus port.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PortStats {
    pub port: u8,
    pub writes: u64,
    pub last_payload: u32,
    periods: Periods,
}

impl PortStats {
    /// Mean time between writes, excluding intervals that span an ITM overflow.
    pub fn mean_period_ticks(&self) -> Option<f64> {
        self.periods.mean()
    }
}

#[derive(Debug, Clone, Default)]
pub struct SwvReport {
    pub packets: u64,
    pub syncs: u64,
    pub overflows: u64,
    pub invalid: u64,
    /// Ticks between the first and last timed packet.
    pub span_ticks: u64,
    pub exceptions: Vec<ExceptionStats>,
    /// Bytes written to stimulus port 0, as text.
    pub text: String,
    /// Other stimulus ports.
    pub ports: Vec<PortStats>,
    /// Hardware PC samples, timed from capture start.
    pub pc_samples: Vec<PcSample>,
    /// PC samples taken while the core was sleeping.
    pub sleep_samples: u64,
}

/// Summarize timed packets. `ticks_per_second` is the timestamp clock (the
/// core clock unless the ITM timestamp prescaler is in use).
pub fn analyze(packets: &[Timed], ticks_per_second: f64) -> SwvReport {
    let mut report = SwvReport::default();
    let mut exceptions: BTreeMap<u16, ExceptionStats> = BTreeMap::new();
    let mut ports: BTreeMap<u8, PortStats> = BTreeMap::new();
    let mut active: Vec<(u16, u64)> = Vec::new();
    let mut text = Vec::new();
    let start = packets.first().map_or(0, |p| p.ticks);
    let to_time = |ticks: u64| Duration::from_secs_f64((ticks - start) as f64 / ticks_per_second);

    for &Timed { ticks, packet } in packets {
        report.packets += 1;
        match packet {
            Packet::Sync => report.syncs += 1,
            Packet::Overflow => {
                report.overflows += 1;
                // Packets were dropped: intervals and open handlers across this point are unknown.
                exceptions.values_mut().for_each(|e| e.periods.gap());
                ports.values_mut().for_each(|p| p.periods.gap());
                active.clear();
            }
            Packet::Invalid { .. } => report.invalid += 1,
            Packet::Exception { number, action } => match action {
                ExceptionAction::Entered => {
                    let stats = exceptions.entry(number).or_insert_with(|| ExceptionStats {
                        number,
                        ..Default::default()
                    });
                    stats.entries += 1;
                    stats.periods.record(ticks);
                    active.push((number, ticks));
                }
                ExceptionAction::Exited => {
                    if let Some(pos) = active.iter().rposition(|&(n, _)| n == number) {
                        let (_, entered) = active.remove(pos);
                        let stats = exceptions.entry(number).or_default();
                        let ticks = ticks - entered;
                        stats.completed += 1;
                        stats.total_ticks += ticks;
                        stats.max_ticks = stats.max_ticks.max(ticks);
                    }
                }
                ExceptionAction::Returned => {}
            },
            Packet::Instrumentation {
                port: 0,
                size,
                payload,
            } => {
                text.extend_from_slice(&payload.to_le_bytes()[..usize::from(size)]);
            }
            Packet::Instrumentation { port, payload, .. } => {
                let stats = ports.entry(port).or_insert_with(|| PortStats {
                    port,
                    ..Default::default()
                });
                stats.writes += 1;
                stats.periods.record(ticks);
                stats.last_payload = payload;
            }
            Packet::PcSample { pc: Some(pc) } => report.pc_samples.push(PcSample {
                pc,
                at: to_time(ticks),
            }),
            Packet::PcSample { pc: None } => report.sleep_samples += 1,
            _ => {}
        }
    }

    report.span_ticks = packets.last().map_or(0, |p| p.ticks - start);
    report.exceptions = exceptions.into_values().collect();
    report.ports = ports.into_values().collect();
    report.text = String::from_utf8_lossy(&text).into_owned();
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ticks: u64, packet: Packet) -> Timed {
        Timed { ticks, packet }
    }

    fn exc(number: u16, action: ExceptionAction) -> Packet {
        Packet::Exception { number, action }
    }

    #[test]
    fn exception_timing_handles_nesting() {
        use ExceptionAction::*;
        let packets = [
            at(1000, exc(15, Entered)),
            at(1100, exc(16, Entered)), // IRQ0 preempts SysTick
            at(1150, exc(16, Exited)),
            at(1200, exc(15, Exited)),
            at(17000, exc(15, Entered)),
            at(17100, exc(15, Exited)),
            at(33000, exc(15, Entered)), // capture ends inside the handler
        ];
        let r = analyze(&packets, 16e6);
        let systick = &r.exceptions[0];
        assert_eq!(exception_name(systick.number), "SysTick");
        assert_eq!((systick.entries, systick.completed), (3, 2));
        assert_eq!(systick.mean_ticks(), Some(150.0));
        assert_eq!(systick.max_ticks, 200);
        assert_eq!(systick.mean_period_ticks(), Some(16000.0));
        assert_eq!(exception_name(r.exceptions[1].number), "IRQ0");
        assert_eq!(r.exceptions[1].mean_ticks(), Some(50.0));
        assert_eq!(r.span_ticks, 32000);
    }

    #[test]
    fn periods_skip_intervals_across_overflow() {
        use ExceptionAction::*;
        let packets = [
            at(0, exc(15, Entered)),
            at(16_000, exc(15, Entered)),
            at(20_000, exc(15, Entered)), // opens a handler that never exits
            at(30_000, Packet::Overflow), // entry at 32_000 lost
            at(48_000, exc(15, Exited)),  // exit of an entry we never saw
            at(64_000, exc(15, Entered)),
            at(80_000, exc(15, Entered)),
        ];
        let r = analyze(&packets, 16e6);
        let systick = &r.exceptions[0];
        // Intervals: 16000, 4000, then a gap, then 16000.
        assert_eq!(systick.mean_period_ticks(), Some(12_000.0));
        assert_eq!(systick.completed, 0, "exit across overflow is not matched");
    }

    #[test]
    fn collects_text_ports_and_pc_samples() {
        let stim = |port, size, payload| Packet::Instrumentation {
            port,
            size,
            payload,
        };
        let packets = [
            at(0, stim(0, 1, u32::from(b'h'))),
            at(0, stim(0, 2, u32::from_le_bytes(*b"i\n\0\0"))),
            at(
                16_000,
                Packet::PcSample {
                    pc: Some(0x0800_0100),
                },
            ),
            at(16_000, Packet::PcSample { pc: None }),
            at(20_000, stim(1, 4, 7)),
            at(30_000, stim(1, 4, 8)),
            at(30_000, Packet::Overflow),
        ];
        let r = analyze(&packets, 16e6);
        assert_eq!(r.text, "hi\n");
        assert_eq!(
            r.pc_samples,
            vec![PcSample {
                pc: 0x0800_0100,
                at: Duration::from_millis(1)
            }]
        );
        assert_eq!(r.sleep_samples, 1);
        assert_eq!(r.ports[0].writes, 2);
        assert_eq!(r.ports[0].last_payload, 8);
        assert_eq!(r.ports[0].mean_period_ticks(), Some(10_000.0));
        assert_eq!(r.overflows, 1);
    }
}

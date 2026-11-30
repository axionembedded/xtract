//! Debug aid: decode a raw SWO capture and print packet statistics.
//!
//! ```sh
//! cargo run -p xtract --example itm_dump -- capture.bin [exception-number]
//! ```
//!
//! Prints a histogram of packet kinds, then the distribution of intervals
//! between entries to the given exception (default 15, SysTick).

use std::collections::BTreeMap;
use xtract::itm::{ExceptionAction, Packet, Timeline};

fn main() {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .expect("usage: itm_dump <capture.bin> [exception]");
    let exception: u16 = args
        .next()
        .map_or(15, |s| s.parse().expect("exception number"));
    let raw = std::fs::read(&path).expect("read capture");

    let mut timeline = Timeline::after_sync();
    let mut packets = Vec::new();
    timeline.feed(&raw, &mut packets);
    let untimed = timeline.finish();
    println!(
        "{} bytes, skipped {} before sync, {} timed packets, {} after the last timestamp",
        raw.len(),
        timeline.decoder().skipped_bytes(),
        packets.len(),
        untimed.len()
    );

    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
    for p in &packets {
        let kind = format!("{:?}", p.packet);
        let kind = kind.split([' ', '(', '{']).next().unwrap_or("").to_string();
        *kinds.entry(kind).or_default() += 1;
    }
    for (kind, n) in &kinds {
        println!("  {kind:<18} {n}");
    }

    let entries: Vec<(usize, u64)> = packets
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            p.packet
                == Packet::Exception {
                    number: exception,
                    action: ExceptionAction::Entered,
                }
        })
        .map(|(i, p)| (i, p.ticks))
        .collect();
    let mut intervals: BTreeMap<u64, u64> = BTreeMap::new();
    for w in entries.windows(2) {
        *intervals.entry(w[1].1 - w[0].1).or_default() += 1;
    }
    let mut common: Vec<_> = intervals.iter().collect();
    common.sort_by(|a, b| b.1.cmp(a.1));
    println!("exception {exception} entry intervals (ticks: count), most common first:");
    for (ticks, n) in common.iter().take(8) {
        println!("  {ticks}: {n}");
    }
    // Show what surrounds the rarest intervals.
    for w in entries.windows(2) {
        let interval = w[1].1 - w[0].1;
        if intervals[&interval] == 1 {
            let kinds: Vec<String> = packets[w[0].0..=w[1].0]
                .iter()
                .filter(|p| !matches!(p.packet, Packet::PcSample { .. } | Packet::Exception { .. }))
                .map(|p| format!("{:?}", p.packet))
                .collect();
            println!("  outlier {interval}: other packets in between: {kinds:?}");
        }
    }
}

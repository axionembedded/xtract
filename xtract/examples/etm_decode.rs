//! Decode an ETMv3 trace file and print packet statistics.
//!
//! ```sh
//! cargo run -p xtract --example etm_decode -- <file> <tpiu|frames|raw> <trace-id> <etmcr> <etmidr> <etmccer>
//! ```
//!
//! - `tpiu`: TPIU stream with full syncs (SWO, trace port capture).
//! - `frames`: frame-aligned formatter data (ETB/TMC buffer dump).
//! - `raw`: unformatted ETM bytes (trace ID ignored).
//!
//! Register values are hex and select the packet format.

use std::collections::BTreeMap;
use xtract::etmv3::{Config, Decoder, Packet};
use xtract::tpiu::{Deframer, split_by_id};

fn hex(s: &str) -> Result<u32, std::num::ParseIntError> {
    u32::from_str_radix(s.trim_start_matches("0x"), 16)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [file, format, id, cr, idr, ccer] = args.as_slice() else {
        return Err(
            "usage: etm_decode <file> <tpiu|frames|raw> <trace-id> <etmcr> <etmidr> <etmccer>"
                .into(),
        );
    };
    let data = std::fs::read(file)?;
    let id = u8::try_from(hex(id)?)?;
    let stream = match format.as_str() {
        "raw" => data,
        "tpiu" | "frames" => {
            let mut d = if format == "tpiu" {
                Deframer::new()
            } else {
                Deframer::frame_aligned()
            };
            let mut bytes = Vec::new();
            d.feed(&data, &mut bytes);
            let streams = split_by_id(&bytes);
            let ids: Vec<_> = streams
                .iter()
                .map(|(i, s)| format!("{i:#04x}:{}", s.len()))
                .collect();
            println!("{:?}; streams {}", d.stats(), ids.join(" "));
            streams.get(&id).cloned().unwrap_or_default()
        }
        other => return Err(format!("unknown format {other}").into()),
    };

    let config = Config::from_registers(hex(cr)?, hex(idr)?, hex(ccer)?);
    let mut decoder = Decoder::new(config);
    let mut packets = Vec::new();
    decoder.feed(&stream, &mut packets);
    println!(
        "{config:?}\n{} bytes on ID {id:#04x}, skipped {} before A-sync, {} packets",
        stream.len(),
        decoder.skipped_bytes(),
        packets.len()
    );
    let mut kinds: BTreeMap<&str, u64> = BTreeMap::new();
    for p in &packets {
        *kinds.entry(p.kind()).or_default() += 1;
    }
    for (k, n) in &kinds {
        println!("  {k:<16} {n}");
    }
    let invalid: Vec<_> = packets
        .iter()
        .enumerate()
        .filter(|(_, p)| matches!(p, Packet::Invalid(_)))
        .take(5)
        .collect();
    for (i, p) in invalid {
        println!(
            "  invalid at packet {i}: {p:?}; previous: {:?}",
            &packets[i.saturating_sub(3)..i]
        );
    }
    for p in packets.iter().take(12) {
        println!("  {p:?}");
    }
    Ok(())
}

//! ETMv3 trace packet decoding for Cortex-M (ETMv3.4/3.5, Thumb only).
//!
//! In ETMv3 every traced instruction produces an atom: E (executed) or N
//! (condition failed), packed into P-header packets. Branch address packets
//! give the target of indirect branches and exceptions, and I-sync packets
//! give a full address to start from. Turning this into an instruction trace
//! needs the program image; this module only decodes packets.
//!
//! Written from the ETM Architecture Specification (IHI 0014) with Arm's
//! OpenCSD ETMv3 packet processor (BSD-3-Clause) as the reference
//! implementation.

/// ETM features that change how packets are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Alternative branch address encoding (ETMIDR bit 20; set on Cortex-M3/M4).
    pub alt_branch: bool,
    /// Cycle-accurate tracing (ETMCR bit 12). Changes P-header formats.
    pub cycle_accurate: bool,
    /// Context ID size in bytes (ETMCR bits 15:14): 0, 1, 2 or 4.
    pub context_id_bytes: u8,
    /// 64-bit timestamps (9-byte packets) rather than 48-bit (7-byte).
    pub timestamp_64: bool,
}

impl Config {
    /// Derive the packet format from the ETM's control (ETMCR), ID (ETMIDR)
    /// and configuration code extension (ETMCCER) registers, as OpenCSD does.
    pub fn from_registers(cr: u32, idr: u32, ccer: u32) -> Self {
        let minor = (idr >> 4) & 0xF;
        Self {
            alt_branch: idr & (1 << 20) != 0 && minor >= 4,
            cycle_accurate: cr & (1 << 12) != 0,
            context_id_bytes: match (cr >> 14) & 0x3 {
                0 => 0,
                1 => 1,
                2 => 2,
                _ => 4,
            },
            timestamp_64: ccer & (1 << 29) != 0,
        }
    }
}

impl Default for Config {
    /// Cortex-M4 ETM as configured by xtract.
    fn default() -> Self {
        Self {
            alt_branch: true,
            cycle_accurate: false,
            context_id_bytes: 0,
            timestamp_64: false,
        }
    }
}

/// Exception information attached to a branch address packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Exception {
    /// Cortex-M exception number (15 = SysTick, 16+n = IRQn).
    pub number: u16,
    /// The instruction before the exception did not complete and is retried.
    pub cancel_previous: bool,
    pub resume: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Packet {
    ASync,
    /// Instruction synchronization: a full address to restart tracing from.
    ISync {
        address: u32,
        thumb: bool,
        /// 0 periodic, 1 trace enabled, 2 restart after overflow, 3 exit from debug.
        reason: u8,
        cycle_count: Option<u32>,
        context_id: Option<u32>,
    },
    /// P-header: `count` atoms, oldest first; bit `i` of `executed` is atom `i`.
    Atoms {
        count: u8,
        executed: u16,
    },
    /// Branch target. `address` merges the packet's low `bits` with the
    /// previous address; `known` is false until an I-sync or a full 32-bit
    /// address has been seen.
    Branch {
        address: u32,
        bits: u8,
        known: bool,
        exception: Option<Exception>,
    },
    ExceptionEntry,
    ExceptionExit,
    Trigger,
    Ignore,
    CycleCount(u32),
    Timestamp(u64),
    ContextId(u32),
    Vmid(u8),
    /// A header byte this decoder does not accept (reserved, or data trace).
    Invalid(u8),
}

impl Packet {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ASync => "A-sync",
            Self::ISync { .. } => "I-sync",
            Self::Atoms { .. } => "P-header",
            Self::Branch { .. } => "Branch",
            Self::ExceptionEntry => "Exception entry",
            Self::ExceptionExit => "Exception exit",
            Self::Trigger => "Trigger",
            Self::Ignore => "Ignore",
            Self::CycleCount(_) => "Cycle count",
            Self::Timestamp(_) => "Timestamp",
            Self::ContextId(_) => "Context ID",
            Self::Vmid(_) => "VMID",
            Self::Invalid(_) => "Invalid",
        }
    }
}

enum Parse {
    Done(Packet, usize),
    Incomplete,
}

/// Streaming ETMv3 decoder. Discards input until the first A-sync.
#[derive(Debug)]
pub struct Decoder {
    config: Config,
    pending: Vec<u8>,
    synced: bool,
    skipped: u64,
    last_address: u32,
    address_known: bool,
}

impl Decoder {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            pending: Vec::new(),
            synced: false,
            skipped: 0,
            last_address: 0,
            address_known: false,
        }
    }

    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Bytes discarded before the first A-sync.
    pub fn skipped_bytes(&self) -> u64 {
        self.skipped
    }

    pub fn feed(&mut self, data: &[u8], out: &mut Vec<Packet>) {
        self.pending.extend_from_slice(data);
        if !self.synced {
            match find_async(&self.pending) {
                Some(start) => {
                    self.skipped += start as u64;
                    self.pending.drain(..start);
                    self.synced = true;
                }
                None => {
                    let keep = self.pending.len().min(ASYNC_LEN - 1);
                    let drop = self.pending.len() - keep;
                    self.skipped += drop as u64;
                    self.pending.drain(..drop);
                    return;
                }
            }
        }
        let mut pos = 0;
        while pos < self.pending.len() {
            match self.parse(pos) {
                Parse::Done(packet, len) => {
                    out.push(packet);
                    pos += len;
                }
                Parse::Incomplete => break,
            }
        }
        self.pending.drain(..pos);
    }

    fn parse(&mut self, pos: usize) -> Parse {
        let buf = &self.pending[pos..];
        let header = buf[0];
        if header & 0x01 == 0x01 {
            return self.branch(pos);
        }
        if header & 0x81 == 0x80 {
            return Parse::Done(p_header(header, self.config.cycle_accurate), 1);
        }
        match header {
            0x00 => match buf.iter().position(|&b| b != 0) {
                None => Parse::Incomplete,
                Some(zeros) if zeros >= 5 && buf[zeros] == 0x80 => {
                    Parse::Done(Packet::ASync, zeros + 1)
                }
                // Zeros that are not an A-sync: report once and resume after them.
                Some(zeros) => Parse::Done(Packet::Invalid(0), zeros),
            },
            0x04 => match continued(buf, 1, 5) {
                Some(len) => Parse::Done(Packet::CycleCount(cycle_count(&buf[1..len])), len),
                None => Parse::Incomplete,
            },
            0x08 => self.isync(pos, false),
            0x70 => self.isync(pos, true),
            0x0C => Parse::Done(Packet::Trigger, 1),
            0x3C => match buf.get(1) {
                Some(&vmid) => Parse::Done(Packet::Vmid(vmid), 2),
                None => Parse::Incomplete,
            },
            0x66 => Parse::Done(Packet::Ignore, 1),
            0x6E => {
                let n = usize::from(self.config.context_id_bytes);
                match buf.get(1..=n) {
                    Some(bytes) => Parse::Done(Packet::ContextId(le(bytes)), 1 + n),
                    None => Parse::Incomplete,
                }
            }
            0x76 => Parse::Done(Packet::ExceptionExit, 1),
            0x7E => Parse::Done(Packet::ExceptionEntry, 1),
            h if h & 0xFB == 0x42 => {
                let ts64 = self.config.timestamp_64;
                match continued(buf, 1, if ts64 { 9 } else { 7 }) {
                    Some(len) => Parse::Done(Packet::Timestamp(timestamp(&buf[1..len], ts64)), len),
                    None => Parse::Incomplete,
                }
            }
            other => Parse::Done(Packet::Invalid(other), 1),
        }
    }

    fn isync(&mut self, pos: usize, with_cycle_count: bool) -> Parse {
        let buf = &self.pending[pos..];
        let mut i = 1;
        let mut cycles = None;
        if with_cycle_count {
            let Some(len) = continued(buf, 1, 5) else {
                return Parse::Incomplete;
            };
            cycles = Some(cycle_count(&buf[1..len]));
            i = len;
        }
        let ctx_len = usize::from(self.config.context_id_bytes);
        let Some(ctx) = buf.get(i..i + ctx_len) else {
            return Parse::Incomplete;
        };
        let context_id = (ctx_len > 0).then(|| le(ctx));
        i += ctx_len;
        let Some(&info) = buf.get(i) else {
            return Parse::Incomplete;
        };
        i += 1;
        let Some(addr) = buf.get(i..i + 4) else {
            return Parse::Incomplete;
        };
        let raw = le(addr);
        i += 4;
        // Load/store in progress: a compressed address follows (branch format).
        if info & 0x80 != 0 {
            match self.branch_len(&buf[i..]) {
                Some(len) => i += len,
                None => return Parse::Incomplete,
            }
        }
        let address = raw & !1;
        self.last_address = address;
        self.address_known = true;
        Parse::Done(
            Packet::ISync {
                address,
                thumb: raw & 1 == 1,
                reason: (info >> 5) & 0x3,
                cycle_count: cycles,
                context_id,
            },
            i,
        )
    }

    /// Length of a branch address packet starting at `buf[0]`, if complete.
    fn branch_len(&self, buf: &[u8]) -> Option<usize> {
        let mut need_exception = false;
        for (i, &b) in buf.iter().enumerate() {
            let cont = b & 0x80 != 0;
            if need_exception {
                if !cont {
                    return Some(i + 1);
                }
                continue;
            }
            if i == 0 {
                if !cont {
                    return Some(1);
                }
                continue;
            }
            // The address ends at the first byte without continuation, or at byte 5.
            let last_addr_byte = !cont || i == 4;
            if last_addr_byte {
                // Exception information follows if bit 6 is set and bit 7 clear
                // (byte 5 with bit 7 set is the deprecated ARM-state format).
                let exception = b & 0xC0 == 0x40 && (self.config.alt_branch || i == 4);
                if exception {
                    need_exception = true;
                } else {
                    return Some(i + 1);
                }
            }
        }
        None
    }

    fn branch(&mut self, pos: usize) -> Parse {
        let Some(len) = self.branch_len(&self.pending[pos..]) else {
            return Parse::Incomplete;
        };
        let bytes = &self.pending[pos..pos + len];
        let (value, bits, exception) = branch_fields(bytes, self.config.alt_branch);
        let mask = if bits >= 32 {
            u32::MAX
        } else {
            (1u32 << bits) - 1
        };
        let address = (self.last_address & !mask) | (value & mask);
        if bits >= 32 {
            self.address_known = true;
        }
        self.last_address = address;
        Parse::Done(
            Packet::Branch {
                address,
                bits,
                known: self.address_known,
                exception,
            },
            len,
        )
    }
}

const ASYNC_LEN: usize = 6;

/// Offset of the first A-sync (five or more 0x00 then 0x80).
pub fn find_async(data: &[u8]) -> Option<usize> {
    data.windows(ASYNC_LEN)
        .position(|w| w[..ASYNC_LEN - 1].iter().all(|&b| b == 0) && w[ASYNC_LEN - 1] == 0x80)
}

/// Total packet length when the payload starting at `start` uses
/// continuation bit 7 and has at most `max` bytes, or `None` if incomplete.
fn continued(buf: &[u8], start: usize, max: usize) -> Option<usize> {
    for i in 0..max {
        let b = *buf.get(start + i)?;
        if b & 0x80 == 0 || i + 1 == max {
            return Some(start + i + 1);
        }
    }
    None
}

fn le(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .rev()
        .fold(0, |acc, &b| (acc << 8) | u32::from(b))
}

fn cycle_count(bytes: &[u8]) -> u32 {
    bytes.iter().enumerate().fold(0, |acc, (i, &b)| {
        let mask = if i == 4 { 0x0F } else { 0x7F };
        acc | (u32::from(b & mask) << (7 * i))
    })
}

fn timestamp(bytes: &[u8], ts64: bool) -> u64 {
    let max = if ts64 { 9 } else { 7 };
    bytes.iter().enumerate().fold(0, |acc, (i, &b)| {
        let mask = if i + 1 == max {
            if ts64 { 0xFF } else { 0x3F }
        } else {
            0x7F
        };
        acc | (u64::from(b & mask) << (7 * i))
    })
}

fn p_header(h: u8, cycle_accurate: bool) -> Packet {
    if !cycle_accurate {
        if h & 0x03 == 0x00 {
            // Format 1: E atoms (bits 5:2) then optionally one N (bit 6).
            let e = (h >> 2) & 0xF;
            let n = (h >> 6) & 1;
            return Packet::Atoms {
                count: e + n,
                executed: (1u16 << e) - 1,
            };
        }
        if h & 0xF3 == 0x82 {
            // Format 2: two atoms; a clear bit means executed.
            let first = u16::from(h & 0x08 == 0);
            let second = u16::from(h & 0x04 == 0);
            return Packet::Atoms {
                count: 2,
                executed: first | (second << 1),
            };
        }
        return Packet::Invalid(h);
    }
    // Cycle-accurate formats (atoms only; per-atom cycle counts not modelled yet).
    match h & 0xA3 {
        0x80 => {
            let e = (h >> 2) & 0x7;
            let n = (h >> 6) & 1;
            if e + n == 0 {
                return Packet::Invalid(h);
            }
            Packet::Atoms {
                count: e + n,
                executed: (1u16 << e) - 1,
            }
        }
        0x82 if h & 0x10 != 0 => Packet::Atoms {
            count: 1,
            executed: u16::from(h & 0x04 == 0),
        },
        0x82 => Packet::Atoms {
            count: 2,
            executed: u16::from(h & 0x08 == 0) | (u16::from(h & 0x04 == 0) << 1),
        },
        0xA0 => {
            let e = (h >> 6) & 1;
            Packet::Atoms {
                count: e,
                executed: u16::from(e),
            }
        }
        _ => Packet::Invalid(h),
    }
}

/// Address value, number of valid low bits, and exception info of a complete
/// branch address packet (Thumb state).
fn branch_fields(bytes: &[u8], alt: bool) -> (u32, u8, Option<Exception>) {
    let mut value = 0u32;
    let mut bits = 0u8;
    let mut exception = None;
    let mut idx = 0;
    let mut cont = true;

    while cont && idx < 4 {
        let b = bytes[idx];
        cont = b & 0x80 != 0;
        let shift = bits;
        let field = if idx == 0 {
            bits += 6;
            (b & 0x7E) >> 1
        } else if alt && !cont {
            if b & 0x40 != 0 {
                exception = Some(exception_fields(&bytes[idx + 1..]));
            }
            bits += 6;
            b & 0x3F
        } else {
            bits += 7;
            b & 0x7F
        };
        value |= u32::from(field) << shift;
        idx += 1;
    }

    if cont {
        // Byte 5: Thumb carries 4 address bits; bit 6 flags exception bytes.
        let b = bytes[idx];
        if b & 0x80 == 0 && b & 0x40 != 0 {
            exception = Some(exception_fields(&bytes[idx + 1..]));
        }
        value |= u32::from(b & 0x0F) << bits;
        bits += 4;
    }

    // Thumb addresses are halfword aligned: packet bits start at address bit 1.
    (value << 1, bits + 1, exception)
}

fn exception_fields(bytes: &[u8]) -> Exception {
    let b0 = bytes[0];
    let mut number = u16::from((b0 >> 1) & 0xF);
    let cancel_previous = b0 & 0x20 != 0;
    let mut resume = 0;
    if b0 & 0x80 != 0 {
        let b1 = bytes[1];
        if b1 & 0x40 != 0 {
            // Info byte 2 directly (byte 1 skipped).
            resume = b1 & 0xF;
        } else {
            number |= u16::from(b1 & 0x1F) << 4;
            if b1 & 0x80 != 0 {
                resume = bytes[2] & 0xF;
            }
        }
    }
    Exception {
        number: number & 0x1FF,
        cancel_previous,
        resume,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASYNC: [u8; 6] = [0, 0, 0, 0, 0, 0x80];

    fn decode(bytes: &[u8]) -> Vec<Packet> {
        let mut d = Decoder::new(Config::default());
        let mut out = Vec::new();
        let mut all = ASYNC.to_vec();
        all.extend_from_slice(bytes);
        d.feed(&all, &mut out);
        assert_eq!(out.first(), Some(&Packet::ASync));
        out.remove(0);
        out
    }

    fn isync(addr: u32) -> Vec<u8> {
        let mut v = vec![0x08, 0x20];
        v.extend_from_slice(&(addr | 1).to_le_bytes());
        v
    }

    #[test]
    fn decodes_isync() {
        assert_eq!(
            decode(&isync(0x0800_0458)),
            vec![Packet::ISync {
                address: 0x0800_0458,
                thumb: true,
                reason: 1,
                cycle_count: None,
                context_id: None,
            }]
        );
    }

    #[test]
    fn decodes_p_headers() {
        assert_eq!(
            decode(&[0x84, 0xBC, 0xC0, 0xC4, 0x82, 0x8E, 0x86]),
            vec![
                Packet::Atoms {
                    count: 1,
                    executed: 0b1
                },
                Packet::Atoms {
                    count: 15,
                    executed: 0x7FFF
                },
                Packet::Atoms {
                    count: 1,
                    executed: 0b0
                },
                Packet::Atoms {
                    count: 2,
                    executed: 0b01
                }, // E then N
                Packet::Atoms {
                    count: 2,
                    executed: 0b11
                },
                Packet::Atoms {
                    count: 2,
                    executed: 0b00
                },
                Packet::Atoms {
                    count: 2,
                    executed: 0b01
                }, // bit2 set: second is N
            ]
        );
    }

    #[test]
    fn decodes_compressed_branch_addresses() {
        let mut bytes = isync(0x0800_1000);
        bytes.push(0x59); // 1 byte: address bits 6:1 = 0x58 >> 1
        bytes.extend_from_slice(&[0xD9, 0x08]); // 2 bytes, alt format: bits 12:1
        let packets = decode(&bytes);
        assert_eq!(
            packets[1],
            Packet::Branch {
                address: 0x0800_1058,
                bits: 7,
                known: true,
                exception: None
            }
        );
        assert_eq!(
            packets[2],
            Packet::Branch {
                address: 0x0800_0458,
                bits: 13,
                known: true,
                exception: None
            }
        );
    }

    #[test]
    fn decodes_full_branch_address_without_isync() {
        // 0x20000100: five bytes, Thumb ISA bits in byte 5.
        let packets = decode(&[0x81, 0x82, 0x80, 0x80, 0x12]);
        assert_eq!(
            packets,
            vec![Packet::Branch {
                address: 0x2000_0100,
                bits: 32,
                known: true,
                exception: None
            }]
        );
    }

    #[test]
    fn decodes_branch_with_exception() {
        let mut bytes = isync(0x0800_1000);
        // Branch to 0x08000458 with exception 15 (SysTick), one exception byte.
        bytes.extend_from_slice(&[0xD9, 0x48, 0x1E]);
        // Branch with IRQ31 (exception 47): two exception bytes.
        bytes.extend_from_slice(&[0xD9, 0x48, 0x9E, 0x02]);
        let packets = decode(&bytes);
        let exc = |p: &Packet| match p {
            Packet::Branch {
                exception, address, ..
            } => (*address, exception.map(|e| e.number)),
            other => panic!("not a branch: {other:?}"),
        };
        assert_eq!(exc(&packets[1]), (0x0800_0458, Some(15)));
        assert_eq!(exc(&packets[2]), (0x0800_0458, Some(47)));
        assert_eq!(packets.len(), 3);
    }

    #[test]
    fn decodes_single_byte_and_payload_packets() {
        assert_eq!(
            decode(&[
                0x76, 0x7E, 0x0C, 0x66, 0x42, 0x85, 0x01, 0x04, 0x05, 0x3C, 0x07
            ]),
            vec![
                Packet::ExceptionExit,
                Packet::ExceptionEntry,
                Packet::Trigger,
                Packet::Ignore,
                Packet::Timestamp(133),
                Packet::CycleCount(5),
                Packet::Vmid(7),
            ]
        );
    }

    #[test]
    fn waits_for_async_and_handles_splits() {
        let mut stream = vec![0x84, 0x59, 0x12]; // junk before sync
        stream.extend_from_slice(&ASYNC);
        stream.extend(isync(0x0800_1000));
        stream.extend_from_slice(&[0xD9, 0x48, 0x9E, 0x02, 0x84, 0x42, 0x85, 0x01]);
        let mut whole = Decoder::new(Config::default());
        let mut expected = Vec::new();
        whole.feed(&stream, &mut expected);
        assert_eq!(whole.skipped_bytes(), 3);
        assert_eq!(expected.len(), 5);
        for split in 1..stream.len() {
            let mut d = Decoder::new(Config::default());
            let mut out = Vec::new();
            d.feed(&stream[..split], &mut out);
            d.feed(&stream[split..], &mut out);
            assert_eq!(out, expected, "split at {split}");
        }
    }

    #[test]
    fn config_from_registers() {
        // Cortex-M4 (STM32F411): ETMv3.5, alternative branch encoding.
        let m4 = Config::from_registers(0x880, 0x4114_F250, 0x1854_1800);
        assert_eq!(m4, Config::default());
        // Cortex-A7 in OpenCSD's TC2 snapshot: cycle accurate, standard
        // branch encoding, 64-bit timestamps.
        let a7 = Config::from_registers(0x1000_1860, 0x410C_F250, 0x3440_08F2);
        assert!(a7.cycle_accurate && !a7.alt_branch && a7.timestamp_64);
        assert_eq!(a7.context_id_bytes, 0);
    }

    #[test]
    fn branch_before_isync_is_not_known() {
        let packets = decode(&[0x59]);
        assert!(matches!(packets[0], Packet::Branch { known: false, .. }));
    }
}

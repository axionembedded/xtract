//! ETMv4 instruction trace packet decoding (ETMv4.0 to 4.6), for Cortex-M7
//! and ARMv8-M cores.
//!
//! ETMv4 differs from ETMv3 in a few ways that matter for decoding:
//!
//! - Atoms are per **P0 element** (branch or other waypoint), not per
//!   instruction: E means the branch was taken, N not taken. Several atom
//!   formats pack up to 24 atoms into one header byte.
//! - Address packets are compressed against the current address (short
//!   packets carry only the low 8 to 17 bits) or refer to one of the last
//!   three addresses (exact match packets). A trace info packet clears that
//!   history to zero, so decoding starts there.
//! - Exceptions are a packet of their own, followed by an address packet with
//!   the preferred return address.
//! - Speculative cores emit commit and cancel packets; on cores that don't
//!   speculate trace, P0 elements are committed in batches (Cortex-M7 does
//!   this).
//! - Which header bytes are valid depends on the trace unit's ID and
//!   configuration registers (cycle counting, conditional tracing, Q
//!   elements, context ID and VMID sizes), so [`Config`] is derived from them.
//!
//! Packet headers (first byte; `0x00` starts an extension packet):
//!
//! | header        | packet                                           |
//! |---------------|--------------------------------------------------|
//! | `00 00..00 80`| A-sync (11 zeros then `0x80`)                    |
//! | `00 03`, `00 05` | discard, overflow                             |
//! | `01`          | trace info                                       |
//! | `02`, `03`    | timestamp (bit 0: cycle count follows)           |
//! | `04`          | trace on                                         |
//! | `05`          | function return (ARMv8-M, ETMv4.2+)              |
//! | `06`, `07`    | exception, exception return                      |
//! | `0C`..`1F`    | cycle count formats 2, 1, 3                      |
//! | `20`..`2C`    | data synchronization markers (data trace only)   |
//! | `2D`..`3F`    | commit, cancel, mispredict                       |
//! | `40`..`6F`    | conditional instruction / result (if enabled)    |
//! | `70`, `71`..`7F` | ignore (ETMv4.3+), event                      |
//! | `80`..`86`    | context, address with context                    |
//! | `88`          | timestamp marker (ETMv4.6+)                      |
//! | `90`..`9E`    | exact match, short and long address              |
//! | `A0`..`AF`    | Q (if supported)                                 |
//! | `C0`..`FF`    | atom formats 1 to 6                              |
//!
//! Turning packets into an instruction trace needs the program image; this
//! module only decodes packets.
//!
//! Written with Arm's OpenCSD ETMv4 instruction trace packet processor
//! (`trc_pkt_proc_etmv4i.cpp`, BSD-3-Clause) as the reference
//! implementation, including its address compression and history handling.
//! ETE-only packets (ETMv5 / Armv9) are not decoded.

/// Trace unit features that change how packets are laid out or which
/// headers are valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Architecture version, `major << 4 | minor` (TRCIDR1): 0x40 is ETMv4.0.
    pub version: u8,
    /// The core is ARMv8-M, so header 0x05 is a function return packet
    /// (ETMv4.2 and later). Not in the ID registers; set it from the core.
    pub armv8m: bool,
    /// Cycle counter width in bits (TRCIDR2.CCSIZE + 12).
    pub cycle_count_bits: u8,
    /// Cycle count packets carry no commit field (TRCIDR0.COMMOPT with
    /// cycle counting support).
    pub commit_opt1: bool,
    /// Maximum speculation depth (TRCIDR8). Used by cycle count format 2.
    pub max_spec_depth: u32,
    /// Context ID size in bytes (TRCIDR2.CIDSIZE): 0 or 4.
    pub context_id_bytes: u8,
    /// VMID size in bytes (TRCIDR2.VMIDSIZE): 0, 1, 2 or 4.
    pub vmid_bytes: u8,
    /// Q elements are supported (TRCIDR0.QSUPP), so headers 0xA0..0xAF are Q packets.
    pub q_elements: bool,
    /// Conditional instruction tracing is supported and enabled.
    pub cond_trace: bool,
    /// Data trace is supported and enabled (data synchronization markers).
    pub data_trace: bool,
    /// Timestamp marker packets are supported (ETMv4.6+, TRCIDR0.TSMARK).
    pub ts_marker: bool,
}

impl Config {
    /// Derive the packet format from the ID registers TRCIDR0, TRCIDR1,
    /// TRCIDR2 and TRCIDR8 and the configuration register TRCCONFIGR, as
    /// OpenCSD's `EtmV4Config` does. [`Config::armv8m`] is left false.
    pub fn from_registers(idr0: u32, idr1: u32, idr2: u32, idr8: u32, configr: u32) -> Self {
        let major = ((idr1 >> 8) & 0xF) as u8;
        let minor = ((idr1 >> 4) & 0xF) as u8;
        let version = (major << 4) | minor;

        let has_cycle_count = idr0 & (1 << 7) != 0;
        let has_cond_trace = idr0 & (1 << 6) != 0;
        let has_data_trace = idr0 & 0x18 == 0x18;
        // TRCCONFIGR.COND: 1, 2, 3 and 7 enable conditional tracing.
        let cond_enabled = matches!((configr >> 8) & 0x7, 1 | 2 | 3 | 7);
        let lsp0 = configr & 0x6 != 0;
        let data_enabled = configr & (0x3 << 16) != 0;

        let vmid_bytes = match (idr2 >> 10) & 0x1F {
            1 => 1,
            2 if version > 0x40 => 2,
            4 if version > 0x40 => 4,
            _ => 0,
        };

        Self {
            version,
            armv8m: false,
            cycle_count_bits: ((idr2 >> 25) & 0xF) as u8 + 12,
            commit_opt1: idr0 & (1 << 29) != 0 && has_cycle_count,
            max_spec_depth: idr8,
            context_id_bytes: if (idr2 >> 5) & 0x1F == 4 { 4 } else { 0 },
            vmid_bytes,
            q_elements: (idr0 >> 15) & 0x3 != 0,
            cond_trace: has_cond_trace && cond_enabled,
            data_trace: has_data_trace && lsp0 && data_enabled,
            ts_marker: version >= 0x46 && idr0 & (1 << 23) != 0,
        }
    }

    fn function_return(&self) -> bool {
        self.armv8m && self.version >= 0x42
    }

    fn ignore_packets(&self) -> bool {
        self.version >= 0x43
    }
}

/// An instruction address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct Address {
    pub value: u64,
    /// Instruction set 1 (T32, Thumb). Always set on Cortex-M; IS0 is A32 or A64.
    pub thumb: bool,
}

/// How an address packet encoded its address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum AddressKind {
    /// The low `bits` bits replaced those of the current address.
    Short {
        bits: u8,
    },
    Long32,
    Long64,
    /// Same as entry `n` (0 = most recent) of the three-address history.
    Match(u8),
}

/// Execution context from a context or address-with-context packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
pub struct Context {
    /// Exception level (0 = unprivileged / thread mode on M-profile, 3 = handler).
    pub el: u8,
    /// AArch64 state (SF).
    pub sixty_four: bool,
    /// Non-secure state.
    pub non_secure: bool,
    /// Realm management extension: NSE bit.
    pub nse: bool,
    pub vmid: Option<u32>,
    pub context_id: Option<u32>,
}

/// One conditional key and result from a conditional result format 1 packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CondKeyResult {
    pub key: u32,
    pub result: u8,
    pub ci: bool,
}

/// Conditional instruction packets (only with conditional tracing enabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum CondInstr {
    /// Format 1: an explicit key.
    Key(u32),
    /// Format 2: the 2-bit conditional element index field.
    Format2(u8),
    /// Format 3: a number of C elements.
    Format3 { count: u8, final_element: bool },
}

/// Conditional result packets (only with conditional tracing enabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum CondResult {
    Format1 {
        first: CondKeyResult,
        second: Option<CondKeyResult>,
    },
    Format2 {
        key_increment: u8,
        token: u8,
    },
    Format3 {
        tokens: u16,
    },
    Format4 {
        token: u8,
    },
}

/// Cortex-M exception number (as in the vector table: 15 SysTick, 16 + n
/// IRQn) for an M-profile ETMv4 exception type, or `None` for types with no
/// vector (debug halt, lazy FP push, lockup) and reserved values.
///
/// ETMv4 encodes IRQ0..7 as types 16..23 but IRQ8 and above as 0x200 + n,
/// because types 0x18..0x1A are taken by debug halt, lazy FP push and lockup.
pub fn cortex_m_exception(etm_type: u16) -> Option<u16> {
    match etm_type {
        0..=0x17 => Some(etm_type),
        0x208..=0x3EF => Some(16 + (etm_type - 0x200)),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "type", content = "data")]
pub enum Packet {
    ASync,
    /// Trace info: decode can start here. Fields absent from the packet are 0.
    /// Clears the address history and makes the next timestamp complete.
    TraceInfo {
        /// INFO section: bit 0 cycle counting, bits 3:1 conditional tracing.
        info: u32,
        p0_key: u32,
        spec_depth: u32,
        cc_threshold: u32,
    },
    /// Trace restarted after a gap (filtering or a buffer restart).
    TraceOn,
    /// `value` merges the packet's low bits with the previous timestamp.
    Timestamp {
        value: u64,
        cycle_count: Option<u32>,
    },
    /// Exception entry; an address packet with the return address follows.
    Exception {
        /// ETMv4 exception type. On M-profile: 1 reset, 2 NMI, 3 HardFault,
        /// .. 11 SVC, 14 PendSV, 15 SysTick, 16..23 IRQ0..7, 0x18 debug
        /// halt, 0x19 lazy FP push, 0x1A lockup, 0x200 + n for IRQn with
        /// n >= 8 (0x208..=0x3EF). See [`cortex_m_exception`].
        number: u16,
        /// Address interpretation: 1 = return address follows, 2 = it
        /// follows and matches the previous one.
        address_interp: u8,
        /// M-profile: an exception was pending (fault pending bit).
        fault_pending: bool,
    },
    ExceptionReturn,
    /// ARMv8-M function return.
    FunctionReturn,
    /// Context change; `None` means unchanged.
    Context(Option<Context>),
    /// Instruction address after merging with the current address or
    /// history. `context` is set for address-with-context packets.
    Address {
        address: Address,
        kind: AddressKind,
        context: Option<Context>,
    },
    /// `count` atoms, oldest first; bit `i` of `executed` is atom `i` (E = 1).
    Atoms {
        count: u8,
        executed: u32,
    },
    /// Cycle count formats 1 to 3. `cycles` includes the trace info
    /// threshold; `None` means unknown (format 1 after an overflow).
    CycleCount {
        format: u8,
        cycles: Option<u32>,
        /// Committed elements, unless [`Config::commit_opt1`].
        commit: Option<u32>,
    },
    /// Number of P0 elements committed.
    Commit(u32),
    /// Cancel formats 1 to 3: `elements` P0 elements cancelled, then
    /// optional atoms.
    Cancel {
        elements: u32,
        mispredict: bool,
        count: u8,
        executed: u32,
    },
    /// The most recent atom was mispredicted; optional atoms follow.
    Mispredict {
        count: u8,
        executed: u32,
    },
    /// Trace was discarded; speculative elements are lost.
    Discard,
    Overflow,
    Event(u8),
    Ignore,
    TimestampMarker,
    /// Q element: `count` instructions without individual trace.
    Q {
        q_type: u8,
        count: Option<u32>,
        address: Option<Address>,
    },
    /// Data synchronization marker (data trace only).
    DataSyncMarker {
        numbered: bool,
        value: u8,
    },
    CondInstr(CondInstr),
    CondResult(CondResult),
    CondFlush,
    /// A header byte that is reserved or not valid for this configuration,
    /// or a malformed extension / A-sync sequence (header 0x00).
    Invalid(u8),
}

impl Packet {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::ASync => "A-sync",
            Self::TraceInfo { .. } => "Trace info",
            Self::TraceOn => "Trace on",
            Self::Timestamp { .. } => "Timestamp",
            Self::Exception { .. } => "Exception",
            Self::ExceptionReturn => "Exception return",
            Self::FunctionReturn => "Function return",
            Self::Context(_) => "Context",
            Self::Address { context: None, .. } => "Address",
            Self::Address { .. } => "Address + context",
            Self::Atoms { .. } => "Atoms",
            Self::CycleCount { .. } => "Cycle count",
            Self::Commit(_) => "Commit",
            Self::Cancel { .. } => "Cancel",
            Self::Mispredict { .. } => "Mispredict",
            Self::Discard => "Discard",
            Self::Overflow => "Overflow",
            Self::Event(_) => "Event",
            Self::Ignore => "Ignore",
            Self::TimestampMarker => "Timestamp marker",
            Self::Q { .. } => "Q",
            Self::DataSyncMarker { .. } => "Data sync marker",
            Self::CondInstr(_) => "Conditional instruction",
            Self::CondResult(_) => "Conditional result",
            Self::CondFlush => "Conditional flush",
            Self::Invalid(_) => "Invalid",
        }
    }
}

/// Streaming ETMv4 decoder. Discards input until the first A-sync.
#[derive(Debug)]
pub struct Decoder {
    config: Config,
    pending: Vec<u8>,
    synced: bool,
    skipped: u64,
    /// Address history, most recent first. Entry 0 is the current address.
    history: [Address; 3],
    /// Last context's SF bit: 32-bit addresses keep the upper half.
    sixty_four: bool,
    timestamp: u64,
    /// A timestamp has been seen since the last trace info.
    timestamp_valid: bool,
    seen_trace_info: bool,
    cc_threshold: u32,
}

impl Decoder {
    pub fn new(config: Config) -> Self {
        Self {
            config,
            pending: Vec::new(),
            synced: false,
            skipped: 0,
            history: [Address::default(); 3],
            sixty_four: false,
            timestamp: 0,
            timestamp_valid: false,
            seen_trace_info: false,
            cc_threshold: 0,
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
        let pending = std::mem::take(&mut self.pending);
        let mut pos = 0;
        while pos < pending.len() {
            match self.parse(&pending[pos..]) {
                Some((packet, len)) => {
                    out.push(packet);
                    pos += len;
                }
                None => break,
            }
        }
        self.pending = pending;
        self.pending.drain(..pos);
    }

    /// Decode the packet at the start of `buf`: the packet and its length, or
    /// `None` if more bytes are needed. Decoder state changes only once the
    /// packet is complete.
    fn parse(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let h = buf[0];
        let c = self.config;
        let one = |p| Some((p, 1));
        match h {
            0x00 => extension(buf),
            0x01 => self.trace_info(buf),
            0x02 | 0x03 => self.timestamp(buf),
            0x04 => one(Packet::TraceOn),
            0x05 if c.function_return() => one(Packet::FunctionReturn),
            0x06 => exception(buf),
            0x07 => one(Packet::ExceptionReturn),
            0x0C..=0x1F => self.cycle_count(buf),
            0x20..=0x27 if c.data_trace => one(Packet::DataSyncMarker {
                numbered: true,
                value: h & 0x7,
            }),
            0x28..=0x2C if c.data_trace => one(Packet::DataSyncMarker {
                numbered: false,
                value: h & 0x7,
            }),
            0x2D..=0x3F => speculation(buf),
            0x40..=0x6F if c.cond_trace => conditional(buf),
            0x70 if c.ignore_packets() => one(Packet::Ignore),
            0x71..=0x7F => one(Packet::Event(h & 0xF)),
            0x80 => one(Packet::Context(None)),
            0x81 => self.context(buf),
            0x82 | 0x83 | 0x85 | 0x86 => self.address_context(buf),
            0x88 if c.ts_marker => one(Packet::TimestampMarker),
            0x90..=0x92 => {
                let address = self.exact_match(h & 0x3);
                one(Packet::Address {
                    address,
                    kind: AddressKind::Match(h & 0x3),
                    context: None,
                })
            }
            0x95 | 0x96 => {
                let (value, bits, len) = short_address(buf, 1, h == 0x96)?;
                let address = self.update_short(value, bits, h == 0x96);
                Some((
                    Packet::Address {
                        address,
                        kind: AddressKind::Short { bits },
                        context: None,
                    },
                    len,
                ))
            }
            0x9A | 0x9B | 0x9D | 0x9E => {
                let wide = h >= 0x9D;
                let thumb = h == 0x9B || h == 0x9E;
                let n = if wide { 8 } else { 4 };
                let bytes = buf.get(1..1 + n)?;
                let address = self.update_long(bytes, thumb);
                let kind = if wide {
                    AddressKind::Long64
                } else {
                    AddressKind::Long32
                };
                Some((
                    Packet::Address {
                        address,
                        kind,
                        context: None,
                    },
                    1 + n,
                ))
            }
            0xA0..=0xAF if c.q_elements => self.q(buf),
            0xC0..=0xFF => one(atoms(h)),
            _ => one(Packet::Invalid(h)),
        }
    }

    fn trace_info(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let present = *buf.get(1)? & 0x1F;
        // Control bytes continue while bit 7 is set; only the first one
        // says which sections are present.
        let mut i = cont_end(buf, 1)?;
        let mut fields = [0u32; 5];
        for (section, field) in fields.iter_mut().enumerate() {
            if present & (1 << section) != 0 {
                let end = cont_end(buf, i)?;
                *field = cont_value(&buf[i..end], 5);
                i = end;
            }
        }
        // Section 4 (commit window) is not used by ETMv4.
        let [info, p0_key, spec_depth, cc_threshold, _] = fields;
        self.history = [Address::default(); 3];
        self.timestamp_valid = false;
        self.seen_trace_info = true;
        self.cc_threshold = cc_threshold;
        Some((
            Packet::TraceInfo {
                info,
                p0_key,
                spec_depth,
                cc_threshold,
            },
            i,
        ))
    }

    fn timestamp(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        // Up to 9 bytes; the 9th has no continuation bit and 8 value bits.
        let mut ts_bytes = 0;
        loop {
            ts_bytes += 1;
            let b = *buf.get(ts_bytes)?;
            if ts_bytes == 9 || b & 0x80 == 0 {
                break;
            }
        }
        let mut end = 1 + ts_bytes;
        let mut cycle_count = None;
        if buf[0] & 1 == 1 {
            let cc_end = cont_end(buf, end)?;
            let mask = (1u32 << self.config.cycle_count_bits) - 1;
            cycle_count = Some(cont_value(&buf[end..cc_end], 3) & mask);
            end = cc_end;
        }
        let value = buf[1..1 + ts_bytes]
            .iter()
            .enumerate()
            .fold(0u64, |acc, (i, &b)| {
                let mask = if i == 8 { 0xFF } else { 0x7F };
                acc | (u64::from(b & mask) << (7 * i))
            });
        // The first timestamp after a trace info is complete: missing high bits are 0.
        let bits = if ts_bytes == 9 || (!self.timestamp_valid && self.seen_trace_info) {
            64
        } else {
            7 * ts_bytes as u32
        };
        let mask = if bits >= 64 {
            u64::MAX
        } else {
            (1u64 << bits) - 1
        };
        self.timestamp = (self.timestamp & !mask) | (value & mask);
        self.timestamp_valid = true;
        Some((
            Packet::Timestamp {
                value: self.timestamp,
                cycle_count,
            },
            end,
        ))
    }

    fn cycle_count(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let h = buf[0];
        let opt1 = self.config.commit_opt1;
        let threshold = self.cc_threshold;
        match h {
            // Format 2: one payload byte, commit in the high nibble.
            0x0C | 0x0D => {
                let b = *buf.get(1)?;
                let commit = (!opt1).then(|| {
                    let offset = if h & 1 == 1 {
                        i64::from(self.config.max_spec_depth) - 15
                    } else {
                        1
                    };
                    (i64::from(b >> 4) + offset) as u32
                });
                Some((
                    Packet::CycleCount {
                        format: 2,
                        cycles: Some(threshold.wrapping_add(u32::from(b & 0xF))),
                        commit,
                    },
                    2,
                ))
            }
            // Format 1: optional commit field, then the count unless bit 0 says unknown.
            0x0E | 0x0F => {
                let mut i = 1;
                let mut commit = None;
                if !opt1 {
                    let end = cont_end(buf, i)?;
                    commit = Some(cont_value(&buf[i..end], 5));
                    i = end;
                }
                let mut cycles = None;
                if h & 1 == 0 {
                    let end = cont_end(buf, i)?;
                    cycles = Some(threshold.wrapping_add(cont_value(&buf[i..end], 3)));
                    i = end;
                }
                Some((
                    Packet::CycleCount {
                        format: 1,
                        cycles,
                        commit,
                    },
                    i,
                ))
            }
            // Format 3: header only.
            _ => Some((
                Packet::CycleCount {
                    format: 3,
                    cycles: Some(threshold.wrapping_add(u32::from(h & 0x3))),
                    commit: (!opt1).then_some(u32::from((h >> 2) & 0x3) + 1),
                },
                1,
            )),
        }
    }

    fn context_fields(&self, buf: &[u8], info_at: usize) -> Option<(Context, usize)> {
        let info = *buf.get(info_at)?;
        let n_vmid = if info & 0x40 != 0 {
            usize::from(self.config.vmid_bytes)
        } else {
            0
        };
        let n_cid = if info & 0x80 != 0 {
            usize::from(self.config.context_id_bytes)
        } else {
            0
        };
        let vmid_at = info_at + 1;
        let cid_at = vmid_at + n_vmid;
        let end = cid_at + n_cid;
        let payload = buf.get(vmid_at..end)?;
        let context = Context {
            el: info & 0x3,
            sixty_four: info & 0x10 != 0,
            non_secure: info & 0x20 != 0,
            nse: info & 0x08 != 0,
            vmid: (n_vmid > 0).then(|| le(&payload[..n_vmid])),
            context_id: (n_cid > 0).then(|| le(&payload[n_vmid..])),
        };
        Some((context, end))
    }

    fn context(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let info = *buf.get(1)?;
        let (context, mut end) = self.context_fields(buf, 1)?;
        // OpenCSD quirk, kept for identical packet boundaries: if the info
        // byte flags a VMID or context ID whose configured size is 0, the
        // packet still takes one more byte.
        if info & 0xC0 != 0 && end == 2 {
            buf.get(2)?;
            end = 3;
        }
        self.sixty_four = context.sixty_four;
        Some((Packet::Context(Some(context)), end))
    }

    fn address_context(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let h = buf[0];
        let wide = h >= 0x85;
        let thumb = h == 0x83 || h == 0x86;
        let n = if wide { 8 } else { 4 };
        let (context, end) = self.context_fields(buf, 1 + n)?;
        // The address uses the previous context's SF, as OpenCSD does.
        let address = self.update_long(&buf[1..1 + n], thumb);
        self.sixty_four = context.sixty_four;
        let kind = if wide {
            AddressKind::Long64
        } else {
            AddressKind::Long32
        };
        Some((
            Packet::Address {
                address,
                kind,
                context: Some(context),
            },
            end,
        ))
    }

    fn q(&mut self, buf: &[u8]) -> Option<(Packet, usize)> {
        let q_type = buf[0] & 0xF;
        let mut i = 1;
        let address = match q_type {
            0x0..=0x2 | 0xC | 0xF => None,
            0x5 | 0x6 => {
                let (value, bits, end) = short_address(buf, 1, q_type == 0x6)?;
                i = end;
                Some(Short(value, bits, q_type == 0x6))
            }
            0xA | 0xB => {
                let bytes = buf.get(1..5)?;
                i = 5;
                Some(Long(bytes, q_type == 0xB))
            }
            _ => return Some((Packet::Invalid(buf[0]), 1)),
        };
        let mut count = None;
        if q_type != 0xF {
            let end = cont_end(buf, i)?;
            count = Some(cont_value(&buf[i..end], 5));
            i = end;
        }
        let address = match (q_type, address) {
            (0x0..=0x2, _) => Some(self.exact_match(q_type)),
            (_, Some(Short(value, bits, thumb))) => Some(self.update_short(value, bits, thumb)),
            (_, Some(Long(bytes, thumb))) => Some(self.update_long(bytes, thumb)),
            _ => None,
        };
        Some((
            Packet::Q {
                q_type,
                count,
                address,
            },
            i,
        ))
    }

    fn push(&mut self, address: Address) -> Address {
        self.history = [address, self.history[0], self.history[1]];
        address
    }

    fn exact_match(&mut self, idx: u8) -> Address {
        let address = self.history[usize::from(idx.min(2))];
        self.push(address)
    }

    fn update_short(&mut self, value: u32, bits: u8, thumb: bool) -> Address {
        let mask = (1u64 << bits) - 1;
        let merged = (self.history[0].value & !mask) | (u64::from(value) & mask);
        self.push(Address {
            value: merged,
            thumb,
        })
    }

    /// 4 or 8 address bytes of a long address packet.
    fn update_long(&mut self, bytes: &[u8], thumb: bool) -> Address {
        // IS0 instructions are word aligned: bytes 0 and 1 carry 7 bits each
        // from bit 2. IS1 is halfword aligned: 7 bits from bit 1, then 8.
        let low = if thumb {
            (u64::from(bytes[0] & 0x7F) << 1) | (u64::from(bytes[1]) << 8)
        } else {
            (u64::from(bytes[0] & 0x7F) << 2) | (u64::from(bytes[1] & 0x7F) << 9)
        };
        let high = bytes[2..]
            .iter()
            .enumerate()
            .fold(0u64, |acc, (i, &b)| acc | (u64::from(b) << (16 + 8 * i)));
        let raw = low | high;
        let value = if bytes.len() == 8 {
            raw
        } else if self.sixty_four {
            (self.history[0].value & !0xFFFF_FFFF) | raw
        } else {
            raw
        };
        self.push(Address { value, thumb })
    }
}

/// A Q packet address, applied once the packet is complete.
enum QAddress<'a> {
    Short(u32, u8, bool),
    Long(&'a [u8], bool),
}
use QAddress::{Long, Short};

const ASYNC_LEN: usize = 12;

/// Offset of the first A-sync (eleven 0x00 then 0x80).
pub fn find_async(data: &[u8]) -> Option<usize> {
    data.windows(ASYNC_LEN)
        .position(|w| w[..ASYNC_LEN - 1].iter().all(|&b| b == 0) && w[ASYNC_LEN - 1] == 0x80)
}

/// Extension packets (header 0x00): A-sync, discard, overflow.
fn extension(buf: &[u8]) -> Option<(Packet, usize)> {
    match *buf.get(1)? {
        0x03 => Some((Packet::Discard, 2)),
        0x05 => Some((Packet::Overflow, 2)),
        0x00 => {
            for i in 2..ASYNC_LEN {
                let b = *buf.get(i)?;
                if i == ASYNC_LEN - 1 {
                    let packet = if b == 0x80 {
                        Packet::ASync
                    } else {
                        Packet::Invalid(0)
                    };
                    return Some((packet, ASYNC_LEN));
                }
                if b != 0 {
                    return Some((Packet::Invalid(0), i + 1));
                }
            }
            unreachable!()
        }
        _ => Some((Packet::Invalid(0), 2)),
    }
}

fn exception(buf: &[u8]) -> Option<(Packet, usize)> {
    let b1 = *buf.get(1)?;
    let mut number = u16::from((b1 >> 1) & 0x1F);
    let mut fault_pending = false;
    let mut len = 2;
    if b1 & 0x80 != 0 {
        let b2 = *buf.get(2)?;
        number |= u16::from(b2 & 0x1F) << 5;
        fault_pending = b2 & 0x20 != 0;
        len = 3;
    }
    Some((
        Packet::Exception {
            number,
            address_interp: ((b1 & 0x40) >> 5) | (b1 & 1),
            fault_pending,
        },
        len,
    ))
}

/// Commit, cancel formats 1 to 3 and mispredict (headers 0x2D..0x3F).
fn speculation(buf: &[u8]) -> Option<(Packet, usize)> {
    let h = buf[0];
    // Atoms carried by mispredict and cancel format 2.
    let (count, executed) = match h & 0x3 {
        1 => (1, 0b1),
        2 => (2, 0b11),
        3 => (1, 0b0),
        _ => (0, 0),
    };
    match h {
        0x2D..=0x2F => {
            let end = cont_end(buf, 1)?;
            let value = cont_value(&buf[1..end], 5);
            let packet = if h == 0x2D {
                Packet::Commit(value)
            } else {
                Packet::Cancel {
                    elements: value,
                    mispredict: h == 0x2F,
                    count: 0,
                    executed: 0,
                }
            };
            Some((packet, end))
        }
        0x30..=0x33 => Some((Packet::Mispredict { count, executed }, 1)),
        0x34..=0x37 => Some((
            Packet::Cancel {
                elements: 1,
                mispredict: false,
                count,
                executed,
            },
            1,
        )),
        _ => Some((
            Packet::Cancel {
                elements: u32::from((h >> 1) & 0x3) + 2,
                mispredict: false,
                count: h & 1,
                executed: u32::from(h & 1),
            },
            1,
        )),
    }
}

/// Conditional instruction and result packets (headers 0x40..0x6F).
fn conditional(buf: &[u8]) -> Option<(Packet, usize)> {
    let h = buf[0];
    let packet = match h {
        0x40..=0x42 => Packet::CondInstr(CondInstr::Format2(h & 0x3)),
        0x43 => Packet::CondFlush,
        0x44..=0x46 => Packet::CondResult(CondResult::Format4 { token: h & 0x3 }),
        0x48..=0x4A | 0x4C..=0x4E => Packet::CondResult(CondResult::Format2 {
            key_increment: if h & 0x4 != 0 { 2 } else { 1 },
            token: h & 0x3,
        }),
        0x50..=0x5F => {
            let b = *buf.get(1)?;
            let tokens = u16::from(b) | (u16::from(h & 0xF) << 8);
            return Some((Packet::CondResult(CondResult::Format3 { tokens }), 2));
        }
        0x68..=0x6B | 0x6E | 0x6F => {
            let p1_end = cont_end(buf, 1)?;
            let first = cond_key_result(&buf[1..p1_end], h & 1 != 0);
            let mut end = p1_end;
            let mut second = None;
            if h & 0xFC != 0x6C {
                end = cont_end(buf, p1_end)?;
                second = Some(cond_key_result(&buf[p1_end..end], h & 2 != 0));
            }
            return Some((
                Packet::CondResult(CondResult::Format1 { first, second }),
                end,
            ));
        }
        0x6C => {
            let end = cont_end(buf, 1)?;
            return Some((
                Packet::CondInstr(CondInstr::Key(cont_value(&buf[1..end], 5))),
                end,
            ));
        }
        0x6D => {
            let b = *buf.get(1)?;
            return Some((
                Packet::CondInstr(CondInstr::Format3 {
                    count: ((b >> 1) & 0x3F) + (b & 1),
                    final_element: b & 1 != 0,
                }),
                2,
            ));
        }
        _ => Packet::Invalid(h),
    };
    Some((packet, 1))
}

/// Key and result of a conditional result format 1 payload: the first byte
/// holds the result (bits 3:0) and key bits 2:0 (bits 6:4); later bytes add 7
/// key bits each.
fn cond_key_result(bytes: &[u8], ci: bool) -> CondKeyResult {
    let mut key = u32::from((bytes[0] >> 4) & 0x7);
    for (i, &b) in bytes.iter().enumerate().take(6).skip(1) {
        key |= u32::from(b & 0x7F) << (3 + 7 * (i - 1));
    }
    CondKeyResult {
        key,
        result: bytes[0] & 0xF,
        ci,
    }
}

/// Atom formats 1 to 6 (headers 0xC0..0xFF).
fn atoms(h: u8) -> Packet {
    let (count, executed) = match h {
        // Format 1: one atom.
        0xF6 | 0xF7 => (1, u32::from(h & 1)),
        // Format 2: two atoms.
        0xD8..=0xDB => (2, u32::from(h & 0x3)),
        // Format 3: three atoms.
        0xF8..=0xFF => (3, u32::from(h & 0x7)),
        // Format 4: four atoms from a fixed set of patterns.
        0xDC..=0xDF => (4, [0xE, 0x0, 0xA, 0x5][usize::from(h & 0x3)]),
        // Format 5: five atoms from a fixed set of patterns.
        0xD5..=0xD7 | 0xF5 => match ((h & 0x20) >> 3) | (h & 0x3) {
            5 => (5, 0x1E),
            1 => (5, 0x00),
            2 => (5, 0x0A),
            _ => (5, 0x15),
        },
        // Format 6: 3 to 23 E atoms, then a final E (bit 5 clear) or N.
        _ => {
            let e = (h & 0x1F) + 3;
            let mut executed = (1u32 << e) - 1;
            if h & 0x20 == 0 {
                executed |= 1 << e;
            }
            (e + 1, executed)
        }
    };
    Packet::Atoms { count, executed }
}

/// Value, number of valid bits, and end index of a short address field at
/// `buf[start..]`: one byte of 7 bits, or two bytes adding 8 more bits.
fn short_address(buf: &[u8], start: usize, thumb: bool) -> Option<(u32, u8, usize)> {
    let shift = if thumb { 1 } else { 2 };
    let b0 = *buf.get(start)?;
    let mut value = u32::from(b0 & 0x7F) << shift;
    let mut bits = 7;
    let mut end = start + 1;
    if b0 & 0x80 != 0 {
        let b1 = *buf.get(start + 1)?;
        value |= u32::from(b1) << (7 + shift);
        bits += 8;
        end += 1;
    }
    Some((value, bits + shift, end))
}

/// End index of a continuation-bit field starting at `buf[start]`, if complete.
fn cont_end(buf: &[u8], start: usize) -> Option<usize> {
    buf.get(start..)?
        .iter()
        .position(|b| b & 0x80 == 0)
        .map(|i| start + i + 1)
}

/// Value of a continuation-bit field: 7 bits per byte, at most `limit` bytes.
fn cont_value(bytes: &[u8], limit: usize) -> u32 {
    let mut value = 0u32;
    for (i, &b) in bytes.iter().take(limit).enumerate() {
        value |= u32::from(b & 0x7F) << (7 * i);
        if b & 0x80 == 0 {
            break;
        }
    }
    value
}

fn le(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .rev()
        .fold(0, |acc, &b| (acc << 8) | u32::from(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASYNC: [u8; 12] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x80];

    /// OpenCSD `decoder/tests/snapshots/v7m_svc_vector/tracebuffer.bin`
    /// (identical in `v8m_svc_vector`): an SVC taken and returned from.
    const SVC_VECTOR: [u8; 43] = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00, 0x04,
        0x83, 0x20, 0x01, 0x00, 0x10, 0x00, 0x06, 0x17, 0x96, 0x25, 0x02, 0x60, 0x83, 0x2A, 0x01,
        0x00, 0x10, 0x03, 0xF7, 0x07, 0x91, 0x81, 0x00, 0xF7, 0x2D, 0x04, 0x00, 0x03,
    ];

    /// OpenCSD `decoder/tests/snapshots/nmi_partial_exec/tracebuffer.bin` (Cortex-M33).
    const NMI_PARTIAL_EXEC: [u8; 44] = [
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x80, 0x01, 0x00, 0x04,
        0x83, 0x20, 0x01, 0x00, 0x10, 0x00, 0x06, 0x05, 0x96, 0x21, 0x83, 0x2A, 0x01, 0x00, 0x10,
        0x03, 0xF7, 0x07, 0x83, 0x20, 0x01, 0x00, 0x10, 0x00, 0xF7, 0x2D, 0x04, 0x00, 0x03,
    ];

    /// Cortex-M7 registers from the `v7m_svc_vector` snapshot's `device2.ini`
    /// (TRCIDR1 reports ETMv4.6, although the device is labelled ETM4.0).
    fn v7m() -> Config {
        Config::from_registers(0x2880_0CA1, 0x4100_F463, 0x0000_1088, 0x10, 0x880)
    }

    /// Cortex-M33 registers from the `v8m_svc_vector` and `nmi_partial_exec` snapshots.
    fn v8m() -> Config {
        Config {
            armv8m: true,
            ..Config::from_registers(0x2000_0CA1, 0x4100_F443, 0x0000_1088, 0x10, 0x880)
        }
    }

    fn decode_with(config: Config, bytes: &[u8]) -> Vec<Packet> {
        let mut d = Decoder::new(config);
        let mut out = Vec::new();
        d.feed(bytes, &mut out);
        assert!(d.pending.is_empty(), "undecoded bytes: {:02x?}", d.pending);
        out
    }

    /// Decode `bytes` after an A-sync and a trace info, which are not returned.
    fn decode(config: Config, bytes: &[u8]) -> Vec<Packet> {
        let mut all = ASYNC.to_vec();
        all.extend_from_slice(&[0x01, 0x00]);
        all.extend_from_slice(bytes);
        let mut out = decode_with(config, &all);
        assert_eq!(out[0], Packet::ASync);
        assert!(matches!(out[1], Packet::TraceInfo { .. }));
        out.drain(..2);
        out
    }

    fn thumb(value: u64) -> Address {
        Address { value, thumb: true }
    }

    fn el(el: u8) -> Option<Context> {
        Some(Context {
            el,
            ..Context::default()
        })
    }

    /// The packet sequence from OpenCSD's `v7m_svc_vector.ppl` and
    /// `v8m_svc_vector.ppl` (identical).
    fn svc_vector_expected() -> Vec<Packet> {
        vec![
            Packet::ASync,
            Packet::TraceInfo {
                info: 0,
                p0_key: 0,
                spec_depth: 0,
                cc_threshold: 0,
            },
            Packet::TraceOn,
            Packet::Address {
                address: thumb(0x1000_0140),
                kind: AddressKind::Long32,
                context: el(0),
            },
            Packet::Exception {
                number: 0x0B, // SVC
                address_interp: 1,
                fault_pending: false,
            },
            Packet::Address {
                address: thumb(0x1000_014A),
                kind: AddressKind::Short { bits: 8 },
                context: None,
            },
            Packet::Timestamp {
                value: 0x60,
                cycle_count: None,
            },
            Packet::Address {
                address: thumb(0x1000_0154),
                kind: AddressKind::Long32,
                context: el(3),
            },
            Packet::Atoms {
                count: 1,
                executed: 1,
            },
            Packet::ExceptionReturn,
            Packet::Address {
                address: thumb(0x1000_014A),
                kind: AddressKind::Match(1),
                context: None,
            },
            Packet::Context(el(0)),
            Packet::Atoms {
                count: 1,
                executed: 1,
            },
            Packet::Commit(4),
            Packet::Discard,
        ]
    }

    #[test]
    fn v7m_svc_vector_matches_opencsd() {
        assert_eq!(decode_with(v7m(), &SVC_VECTOR), svc_vector_expected());
    }

    #[test]
    fn v8m_svc_vector_matches_opencsd() {
        assert_eq!(decode_with(v8m(), &SVC_VECTOR), svc_vector_expected());
    }

    #[test]
    fn nmi_partial_exec_decodes_cleanly() {
        let packets = decode_with(v8m(), &NMI_PARTIAL_EXEC);
        assert!(!packets.iter().any(|p| matches!(p, Packet::Invalid(_))));
        assert_eq!(packets.len(), 13);
        assert_eq!(
            packets[4],
            Packet::Exception {
                number: 2, // NMI
                address_interp: 1,
                fault_pending: false,
            }
        );
        assert_eq!(
            packets[5],
            Packet::Address {
                address: thumb(0x1000_0142),
                kind: AddressKind::Short { bits: 8 },
                context: None,
            }
        );
    }

    #[test]
    fn maps_exception_types_to_cortex_m_numbers() {
        assert_eq!(cortex_m_exception(0x0B), Some(11)); // SVC
        assert_eq!(cortex_m_exception(15), Some(15)); // SysTick
        assert_eq!(cortex_m_exception(23), Some(23)); // IRQ7
        assert_eq!(cortex_m_exception(0x18), None); // debug halt
        assert_eq!(cortex_m_exception(0x208), Some(24)); // IRQ8
        assert_eq!(cortex_m_exception(0x3EF), Some(16 + 0x1EF));
    }

    #[test]
    fn config_from_registers() {
        let c = v7m();
        assert_eq!(c.version, 0x46);
        assert!(c.commit_opt1 && c.ts_marker && !c.q_elements && !c.cond_trace);
        assert!(!c.data_trace && !c.armv8m);
        assert_eq!((c.context_id_bytes, c.vmid_bytes), (4, 4));
        assert_eq!((c.cycle_count_bits, c.max_spec_depth), (12, 16));
        let c = v8m();
        assert_eq!(c.version, 0x44);
        assert!(c.function_return() && !c.ts_marker && c.commit_opt1);
        // ETMv4.0 has no 16- or 32-bit VMIDs.
        let c = Config::from_registers(0x0000_0CA1, 0x4100_F403, 0x0000_1088, 0, 0);
        assert_eq!((c.vmid_bytes, c.commit_opt1), (0, false));
    }

    #[test]
    fn waits_for_async_and_handles_splits() {
        let mut stream = vec![0x12, 0x00, 0x00, 0x80, 0xF7]; // junk before sync
        stream.extend_from_slice(&SVC_VECTOR);
        let mut whole = Decoder::new(v7m());
        let mut expected = Vec::new();
        whole.feed(&stream, &mut expected);
        assert_eq!(whole.skipped_bytes(), 5);
        assert!(whole.is_synced());
        assert_eq!(expected, svc_vector_expected());
        for split in 1..stream.len() {
            let mut d = Decoder::new(v7m());
            let mut out = Vec::new();
            d.feed(&stream[..split], &mut out);
            d.feed(&stream[split..], &mut out);
            assert_eq!(out, expected, "split at {split}");
        }
        // One byte at a time.
        let mut d = Decoder::new(v7m());
        let mut out = Vec::new();
        for b in &stream {
            d.feed(std::slice::from_ref(b), &mut out);
        }
        assert_eq!(out, expected);
    }

    #[test]
    fn extra_leading_zeros_still_sync() {
        let mut stream = vec![0; 20];
        stream.push(0x80);
        stream.push(0x04);
        let mut d = Decoder::new(v7m());
        let mut out = Vec::new();
        d.feed(&stream, &mut out);
        assert_eq!(out, vec![Packet::ASync, Packet::TraceOn]);
        assert_eq!(d.skipped_bytes(), 9);
    }

    #[test]
    fn decodes_atom_formats() {
        let atoms = |count, executed| Packet::Atoms { count, executed };
        assert_eq!(
            decode(
                v7m(),
                &[
                    0xF6, 0xF7, 0xDA, 0xFD, 0xDC, 0xDD, 0xDE, 0xDF, 0xF5, 0xD5, 0xD6, 0xD7, 0xC0,
                    0xE0, 0xD4
                ]
            ),
            vec![
                atoms(1, 0b0),
                atoms(1, 0b1),
                atoms(2, 0b10),
                atoms(3, 0b101),
                atoms(4, 0b1110), // N then EEE
                atoms(4, 0b0000),
                atoms(4, 0b1010),
                atoms(4, 0b0101),
                atoms(5, 0b11110),
                atoms(5, 0b00000),
                atoms(5, 0b01010),
                atoms(5, 0b10101),
                atoms(4, 0b1111),     // EEE + E
                atoms(4, 0b0111),     // EEE + N
                atoms(24, 0xFF_FFFF), // 23 E + E
            ]
        );
    }

    #[test]
    fn decodes_cycle_counts() {
        // Without COMMOPT: commit fields present. Trace info sets CC threshold 0x10.
        let c = Config::from_registers(0x0880_0CA1, 0x4100_F463, 0x0000_1088, 0x10, 0x880);
        assert!(!c.commit_opt1);
        let mut stream = ASYNC.to_vec();
        stream.extend_from_slice(&[0x01, 0x08, 0x10]); // trace info, CYCT section = 0x10
        stream.extend_from_slice(&[0x0E, 0x85, 0x01, 0x03]); // F1: commit 0x85, count 3
        stream.extend_from_slice(&[0x0F, 0x02]); // F1: commit 2, unknown count
        stream.extend_from_slice(&[0x0C, 0x35]); // F2: commit 3 + 1, count 5
        stream.extend_from_slice(&[0x0D, 0x35]); // F2 with F bit: commit 3 + 16 - 15
        stream.extend_from_slice(&[0x1B]); // F3: commit 2 + 1, count 3
        let cc = |format, cycles, commit| Packet::CycleCount {
            format,
            cycles,
            commit,
        };
        assert_eq!(
            decode_with(c, &stream)[2..],
            [
                cc(1, Some(0x13), Some(0x85)),
                cc(1, None, Some(2)),
                cc(2, Some(0x15), Some(4)),
                cc(2, Some(0x15), Some(4)),
                cc(3, Some(0x13), Some(3)),
            ]
        );
        // With COMMOPT (the snapshots' config): no commit fields.
        assert_eq!(
            decode(v7m(), &[0x0E, 0x83, 0x01, 0x0F, 0x0C, 0x35, 0x1B]),
            vec![
                cc(1, Some(0x83), None),
                cc(1, None, None),
                cc(2, Some(5), None),
                cc(3, Some(3), None),
            ]
        );
    }

    #[test]
    fn decodes_speculation_packets() {
        assert_eq!(
            decode(
                v7m(),
                &[
                    0x2D, 0x81, 0x01, 0x2E, 0x02, 0x2F, 0x01, 0x31, 0x33, 0x36, 0x3F
                ]
            ),
            vec![
                Packet::Commit(0x81),
                Packet::Cancel {
                    elements: 2,
                    mispredict: false,
                    count: 0,
                    executed: 0
                },
                Packet::Cancel {
                    elements: 1,
                    mispredict: true,
                    count: 0,
                    executed: 0
                },
                Packet::Mispredict {
                    count: 1,
                    executed: 1
                },
                Packet::Mispredict {
                    count: 1,
                    executed: 0
                },
                Packet::Cancel {
                    elements: 1,
                    mispredict: false,
                    count: 2,
                    executed: 0b11
                },
                Packet::Cancel {
                    elements: 5,
                    mispredict: false,
                    count: 1,
                    executed: 1
                },
            ]
        );
    }

    #[test]
    fn decodes_long_short_and_matched_addresses() {
        let packets = decode(
            v7m(),
            &[
                0x9A, 0x0D, 0x09, 0x00, 0x08, // 32-bit IS0: 0x08001234
                0x95, 0x81, 0x02, // short IS0, two bytes: bits 16:0 = 0x0404
                0x9D, 0x00, 0x08, 0x00, 0x80, 0x00, 0x00, 0xFF, 0xFF, // 64-bit IS0
                0x92, // match entry 2: 0x08001234 again
                0x9B, 0x00, 0x01, 0x00, 0x20, // 32-bit IS1: 0x20000100
            ],
        );
        let addr = |p: &Packet| match p {
            Packet::Address { address, kind, .. } => (address.value, address.thumb, *kind),
            other => panic!("not an address: {other:?}"),
        };
        assert_eq!(addr(&packets[0]), (0x0800_1234, false, AddressKind::Long32));
        assert_eq!(
            addr(&packets[1]),
            (0x0800_0404, false, AddressKind::Short { bits: 17 })
        );
        assert_eq!(
            addr(&packets[2]),
            (0xFFFF_0000_8000_1000, false, AddressKind::Long64)
        );
        assert_eq!(
            addr(&packets[3]),
            (0x0800_1234, false, AddressKind::Match(2))
        );
        assert_eq!(addr(&packets[4]), (0x2000_0100, true, AddressKind::Long32));
    }

    #[test]
    fn sixty_four_bit_context_keeps_upper_address_bits() {
        let packets = decode(
            v7m(),
            &[
                0x9D, 0x00, 0x08, 0x00, 0x80, 0x00, 0x00, 0xFF, 0xFF, // 64-bit
                0x81, 0x10, // context: SF
                0x9B, 0x00, 0x01, 0x00, 0x20, // 32-bit IS1
            ],
        );
        assert!(matches!(
            packets[2],
            Packet::Address {
                address: Address {
                    value: 0xFFFF_0000_2000_0100,
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn decodes_context_with_vmid_and_context_id() {
        let packets = decode(
            v7m(),
            &[
                0x81, 0xE2, 0x01, 0x02, 0x03, 0x04, 0x78, 0x56, 0x34,
                0x12, // EL2, NS, VMID, CID
                0x80, // unchanged
                0x82, 0x40, 0x00, 0x00, 0x10, 0x81, 0x99, 0x00, 0x00, 0x00, // addr IS0 + CID
            ],
        );
        assert_eq!(
            packets,
            vec![
                Packet::Context(Some(Context {
                    el: 2,
                    non_secure: true,
                    vmid: Some(0x0403_0201),
                    context_id: Some(0x1234_5678),
                    ..Context::default()
                })),
                Packet::Context(None),
                Packet::Address {
                    address: Address {
                        value: 0x1000_0100,
                        thumb: false
                    },
                    kind: AddressKind::Long32,
                    context: Some(Context {
                        el: 1,
                        context_id: Some(0x99),
                        ..Context::default()
                    }),
                },
            ]
        );
    }

    #[test]
    fn context_flags_without_configured_size_take_one_byte() {
        let c = Config::from_registers(0x0000_0CA1, 0x4100_F443, 0x0000_0008, 0, 0);
        assert_eq!((c.context_id_bytes, c.vmid_bytes), (0, 0));
        assert_eq!(
            decode(c, &[0x81, 0x80, 0x55, 0x04]),
            vec![Packet::Context(el(0)), Packet::TraceOn]
        );
    }

    #[test]
    fn decodes_timestamps() {
        let packets = decode(
            v7m(),
            &[
                0x02, 0xFF, 0x01, // 0xFF
                0x02, 0x05, // low 7 bits replaced: 0x85
                0x03, 0x10, 0xFF, 0x7F, // with cycle count 0x3FFF, masked to 12 bits
                0x02, 0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0xFF, // 9 bytes
            ],
        );
        let ts = |value, cycle_count| Packet::Timestamp { value, cycle_count };
        assert_eq!(
            packets,
            vec![
                ts(0xFF, None),
                ts(0x85, None),
                ts(0x90, Some(0xFFF)),
                ts(0xFF00_0000_0000_0001, None),
            ]
        );
        // A timestamp after a trace info replaces all bits.
        let mut stream = ASYNC.to_vec();
        stream.extend_from_slice(&[0x01, 0x00, 0x02, 0xFF, 0x01, 0x01, 0x00, 0x02, 0x05]);
        let packets = decode_with(v7m(), &stream);
        assert_eq!(packets[4], ts(0x05, None));
    }

    #[test]
    fn trace_info_sections_and_address_reset() {
        let mut stream = ASYNC.to_vec();
        stream.extend_from_slice(&[0x9B, 0x00, 0x01, 0x00, 0x20]); // 0x20000100
        // Trace info with INFO, KEY, SPEC and CYCT sections, extended control byte.
        stream.extend_from_slice(&[0x01, 0x8F, 0x00, 0x01, 0x82, 0x01, 0x03, 0x20]);
        stream.extend_from_slice(&[0x96, 0x10]); // short IS1 merges with 0 now
        let packets = decode_with(v7m(), &stream);
        assert_eq!(
            packets[2],
            Packet::TraceInfo {
                info: 1,
                p0_key: 0x82,
                spec_depth: 3,
                cc_threshold: 0x20
            }
        );
        assert_eq!(
            packets[3],
            Packet::Address {
                address: thumb(0x20),
                kind: AddressKind::Short { bits: 8 },
                context: None,
            }
        );
    }

    #[test]
    fn config_selects_valid_headers() {
        // 0x05: function return only on ARMv8-M. 0x88: timestamp marker only
        // with ETMv4.6 and TRCIDR0.TSMARK. 0x70: ignore from ETMv4.3.
        let bytes = [
            0x05, 0x88, 0x70, 0x71, 0x7F, 0x08, 0x84, 0x40, 0x21, 0xA0, 0xB0,
        ];
        assert_eq!(
            decode(v7m(), &bytes),
            vec![
                Packet::Invalid(0x05),
                Packet::TimestampMarker,
                Packet::Ignore,
                Packet::Event(1),
                Packet::Event(0xF),
                Packet::Invalid(0x08),
                Packet::Invalid(0x84),
                Packet::Invalid(0x40),
                Packet::Invalid(0x21),
                Packet::Invalid(0xA0),
                Packet::Invalid(0xB0),
            ]
        );
        assert_eq!(
            decode(v8m(), &bytes[..3]),
            vec![
                Packet::FunctionReturn,
                Packet::Invalid(0x88),
                Packet::Ignore
            ]
        );
        let v40 = Config::from_registers(0x0000_0CA1, 0x4100_F403, 0x0000_1088, 0, 0);
        assert_eq!(decode(v40, &[0x70]), vec![Packet::Invalid(0x70)]);
    }

    #[test]
    fn reports_bad_extension_sequences() {
        let mut bytes = vec![0x00, 0x07, 0x04]; // unknown extension
        bytes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x04]); // short A-sync
        bytes.extend_from_slice(&[0; 12]); // A-sync with one zero too many
        bytes.extend_from_slice(&[0x00, 0x05]); // overflow
        assert_eq!(
            decode(v7m(), &bytes),
            vec![
                Packet::Invalid(0),
                Packet::TraceOn,
                Packet::Invalid(0),
                Packet::TraceOn,
                Packet::Invalid(0),
                Packet::Overflow,
            ]
        );
    }

    #[test]
    fn decodes_q_packets() {
        let c = Config::from_registers(0x2801_8CA1, 0x4100_F443, 0x0000_1088, 0, 0);
        assert!(c.q_elements);
        let packets = decode(
            c,
            &[
                0x9B, 0x00, 0x01, 0x00, 0x20, // 0x20000100
                0xA6, 0x10, 0x05, // short IS1 0x20 in bits 7:0 -> 0x20000120, count 5
                0xA0, 0x83, 0x01, // match entry 0, count 0x83
                0xAC, 0x07, // count only
                0xAB, 0x00, 0x02, 0x00, 0x30, 0x01, // long IS1 0x30000200, count 1
                0xAF, // no count, no address
                0xA3, // reserved type
            ],
        );
        let q = |q_type, count, address| Packet::Q {
            q_type,
            count,
            address,
        };
        assert_eq!(
            packets[1..],
            [
                q(6, Some(5), Some(thumb(0x2000_0120))),
                q(0, Some(0x83), Some(thumb(0x2000_0120))),
                q(0xC, Some(7), None),
                q(0xB, Some(1), Some(thumb(0x3000_0200))),
                q(0xF, None, None),
                Packet::Invalid(0xA3),
            ]
        );
    }

    #[test]
    fn decodes_conditional_packets() {
        let c = Config::from_registers(0x2800_0CE1, 0x4100_F443, 0x0000_1088, 0, 0x780);
        assert!(c.cond_trace);
        assert_eq!(
            decode(
                c,
                &[
                    0x41, 0x43, 0x45, 0x4D, 0x5A, 0xBC, 0x6C, 0x85, 0x01, 0x6D, 0x07, 0x69, 0xA5,
                    0x01, 0x32, 0x6E, 0x47, 0x60,
                ]
            ),
            vec![
                Packet::CondInstr(CondInstr::Format2(1)),
                Packet::CondFlush,
                Packet::CondResult(CondResult::Format4 { token: 1 }),
                Packet::CondResult(CondResult::Format2 {
                    key_increment: 2,
                    token: 1
                }),
                Packet::CondResult(CondResult::Format3 { tokens: 0xABC }),
                Packet::CondInstr(CondInstr::Key(0x85)),
                Packet::CondInstr(CondInstr::Format3 {
                    count: 4,
                    final_element: true
                }),
                Packet::CondResult(CondResult::Format1 {
                    first: CondKeyResult {
                        key: 0x0A,
                        result: 5,
                        ci: true
                    },
                    second: Some(CondKeyResult {
                        key: 3,
                        result: 2,
                        ci: false
                    }),
                }),
                Packet::CondResult(CondResult::Format1 {
                    first: CondKeyResult {
                        key: 4,
                        result: 7,
                        ci: false
                    },
                    second: None,
                }),
                Packet::Invalid(0x60),
            ]
        );
    }

    #[test]
    fn decodes_data_sync_markers_when_data_trace_enabled() {
        let c = Config::from_registers(0x0000_0CB9, 0x4100_F443, 0x0000_1088, 0, 0x1_0002);
        assert!(c.data_trace);
        assert_eq!(
            decode(c, &[0x21, 0x2C]),
            vec![
                Packet::DataSyncMarker {
                    numbered: true,
                    value: 1
                },
                Packet::DataSyncMarker {
                    numbered: false,
                    value: 4
                },
            ]
        );
    }

    #[test]
    fn decodes_extended_exception() {
        // IRQ8 on M-profile is type 0x208: low 5 bits 8, high bits 0x10.
        assert_eq!(
            decode(v8m(), &[0x06, 0x91, 0x30]),
            vec![Packet::Exception {
                number: 0x208,
                address_interp: 1,
                fault_pending: true,
            }]
        );
    }
}

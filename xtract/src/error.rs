/// Errors returned by xtract.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A target memory read or write failed.
    #[error("memory access at {address:#010x} failed: {message}")]
    Memory { address: u64, message: String },

    /// An ELF file could not be parsed.
    #[error("ELF error: {0}")]
    Elf(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[cfg(feature = "probe")]
    #[error(transparent)]
    Probe(#[from] probe_rs::Error),

    #[cfg(feature = "probe")]
    #[error(transparent)]
    Arm(#[from] probe_rs::architecture::arm::ArmError),

    #[cfg(feature = "probe")]
    #[error(transparent)]
    DebugProbe(#[from] probe_rs::probe::DebugProbeError),

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;

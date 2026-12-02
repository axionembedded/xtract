//! Interrupt-driven transmit on STM32 USARTs.
//!
//! STM32 USARTs come in two register layouts:
//!
//! - [`Usart::v1`]: F1, F2, F4 and L1 (`SR`, `DR`, `BRR`, `CR1`).
//! - [`Usart::v2`]: F0, F3, F7, G0, G4, H7, L0, L4, L5, U5 and others
//!   (`CR1`, `BRR`, `ISR`, `TDR`). The FIFO on newer parts stays off.
//!
//! The firmware enables the USART's clock, routes its TX pin and enables its
//! interrupt in the NVIC; this module programs the USART itself.

use core::ptr::{read_volatile, write_volatile};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    V1,
    V2,
}

/// A USART used only for transmitting xtract frames.
#[derive(Debug)]
pub struct Usart {
    base: usize,
    layout: Layout,
}

const TXE: u32 = 1 << 7;
const TXEIE: u32 = 1 << 7;
const TE: u32 = 1 << 3;

impl Usart {
    /// A USART with the F1/F2/F4/L1 register layout at `base`.
    pub const fn v1(base: usize) -> Self {
        Self {
            base,
            layout: Layout::V1,
        }
    }

    /// A USART with the newer layout (F0/F3/F7/G0/G4/H7/L0/L4 and others) at
    /// `base`.
    pub const fn v2(base: usize) -> Self {
        Self {
            base,
            layout: Layout::V2,
        }
    }

    fn reg(&self, offset: usize) -> *mut u32 {
        (self.base + offset) as *mut u32
    }

    fn cr1(&self) -> *mut u32 {
        self.reg(match self.layout {
            Layout::V1 => 0x0C,
            Layout::V2 => 0x00,
        })
    }

    fn enable_bit(&self) -> u32 {
        match self.layout {
            Layout::V1 => 1 << 13,
            Layout::V2 => 1 << 0,
        }
    }

    /// Enable the transmitter at `baud`, with 8 data bits, no parity, one
    /// stop bit and 16x oversampling. `kernel_hz` is the USART's clock.
    ///
    /// # Safety
    ///
    /// `base` must be the address of a USART of this layout whose clock is
    /// enabled, and nothing else may be using it.
    pub unsafe fn init(&self, kernel_hz: u32, baud: u32) {
        let brr = self.reg(match self.layout {
            Layout::V1 => 0x08,
            Layout::V2 => 0x0C,
        });
        // SAFETY: the caller guarantees this is an enabled USART we own.
        unsafe {
            write_volatile(self.cr1(), 0);
            write_volatile(brr, (kernel_hz + baud / 2) / baud);
            write_volatile(self.cr1(), self.enable_bit() | TE);
        }
    }

    /// Start transmitting queued bytes if the transmitter is idle. Pass a
    /// function that calls this to [`crate::start`].
    pub fn kick(&self) {
        // SAFETY: setting TXEIE on the USART `init` set up. A racing clear in
        // `on_interrupt` re-checks the queue afterwards, so no byte is stranded.
        unsafe { write_volatile(self.cr1(), read_volatile(self.cr1()) | TXEIE) }
    }

    /// Send the next queued byte. Call from the USART's interrupt handler.
    pub fn on_interrupt(&self) {
        let (status, data) = match self.layout {
            Layout::V1 => (self.reg(0x00), self.reg(0x04)),
            Layout::V2 => (self.reg(0x1C), self.reg(0x28)),
        };
        // SAFETY: registers of the USART `init` set up.
        unsafe {
            if read_volatile(status) & TXE == 0 {
                return;
            }
            match crate::tx_pop() {
                Some(byte) => write_volatile(data, u32::from(byte)),
                None => {
                    write_volatile(self.cr1(), read_volatile(self.cr1()) & !TXEIE);
                    // A frame queued between the pop and the clear would
                    // otherwise wait for the next one.
                    if crate::tx_pending() {
                        self.kick();
                    }
                }
            }
        }
    }
}

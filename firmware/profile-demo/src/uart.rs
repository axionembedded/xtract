//! PC sampling and events over the ST-LINK virtual COM port, with
//! `xtract-target`.
//!
//! TIM2 interrupts every `SAMPLE_PERIOD` cycles and records the interrupted
//! PC; the USART wired to the Nucleo's ST-LINK virtual COM port sends the
//! frames. Read them with `xtract serial --port <tty> --elf <this ELF>`.
//!
//! The sample period is `CPU_HZ / SAMPLE_HZ + 1` cycles: one more than a
//! multiple of the SysTick period, so samples drift through every SysTick
//! phase instead of aliasing with it.

use super::CPU_HZ;
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicU32, Ordering};
use xtract_target::stm32::Usart;

const BAUD: u32 = 115_200;

/// Per-board wiring. Every board here runs from its reset clock with all bus
/// prescalers at 1, so TIM2 and the USART are clocked at `CPU_HZ`.
#[cfg(feature = "f411re")]
mod board {
    pub const SAMPLE_HZ: u32 = 1000;
    pub const TIM2_IRQ: usize = 28;
    pub const UART_IRQ: usize = 38;
    /// USART2: PA2 (AF7) is wired to the ST-LINK VCP.
    pub static UART: super::Usart = super::Usart::v1(0x4000_4400);
    pub const VECTORS: usize = 39;
    pub use xtract_target::cycle_counter::read as timestamp;

    pub unsafe fn enable_clocks_and_pins() {
        const RCC: usize = 0x4002_3800;
        const GPIOA: usize = 0x4002_0000;
        // SAFETY: STM32F411 RCC and GPIOA registers; nothing else uses
        // GPIOA, TIM2 or USART2.
        unsafe {
            super::set_bits(RCC + 0x30, 1 << 0); // AHB1ENR.GPIOAEN
            super::set_bits(RCC + 0x40, (1 << 17) | (1 << 0)); // APB1ENR.USART2EN | TIM2EN
            super::set_field(GPIOA, 2 * 2, 2, 0b10); // MODER2 = alternate
            super::set_field(GPIOA + 0x20, 2 * 4, 4, 7); // AFRL2 = AF7
        }
        xtract_target::cycle_counter::enable();
    }
}

#[cfg(feature = "l031k6")]
mod board {
    /// Lower than the other boards: at 2.1 MHz, every interrupt costs more.
    pub const SAMPLE_HZ: u32 = 500;
    pub const TIM2_IRQ: usize = 15;
    pub const UART_IRQ: usize = 28;
    /// USART2: PA2 (AF4) is wired to the ST-LINK VCP.
    pub static UART: super::Usart = super::Usart::v2(0x4000_4400);
    pub const VECTORS: usize = 29;

    /// Core cycles from SysTick, since ARMv6-M has no cycle counter:
    /// milliseconds times the reload, plus how far SysTick has counted down.
    /// Correct with interrupts masked too, when a SysTick interrupt that has
    /// wrapped the counter is still pending, as long as interrupts aren't
    /// masked for a whole period: a second wrap would be lost.
    pub fn timestamp() -> u32 {
        use core::ptr::read_volatile;
        use core::sync::atomic::Ordering;
        const PERIOD: u32 = super::CPU_HZ / 1000;
        const SYST_CVR: *const u32 = 0xE000_E018 as *const u32;
        const ICSR: *const u32 = 0xE000_ED04 as *const u32;
        const PENDSTSET: u32 = 1 << 26;
        loop {
            let ticks = crate::TICKS.load(Ordering::Relaxed);
            // SAFETY: architected SysTick and SCB registers.
            let (ticks_now, current) = unsafe {
                let current = read_volatile(SYST_CVR);
                if read_volatile(ICSR) & PENDSTSET != 0 {
                    // Wrapped, handler not run yet: count that millisecond and
                    // re-read, since the first read may predate the wrap.
                    (ticks + 1, read_volatile(SYST_CVR))
                } else {
                    (ticks, current)
                }
            };
            if crate::TICKS.load(Ordering::Relaxed) == ticks {
                return ticks_now
                    .wrapping_mul(PERIOD)
                    .wrapping_add(PERIOD - 1 - current);
            }
        }
    }

    pub unsafe fn enable_clocks_and_pins() {
        const RCC: usize = 0x4002_1000;
        const GPIOA: usize = 0x5000_0000;
        // SAFETY: STM32L031 RCC and GPIOA registers; nothing else uses
        // GPIOA, TIM2 or USART2.
        unsafe {
            super::set_bits(RCC + 0x2C, 1 << 0); // IOPENR.GPIOAEN
            super::set_bits(RCC + 0x38, (1 << 17) | (1 << 0)); // APB1ENR.USART2EN | TIM2EN
            super::set_field(GPIOA, 2 * 2, 2, 0b10); // MODER2 = alternate
            super::set_field(GPIOA + 0x20, 2 * 4, 4, 4); // AFRL2 = AF4
        }
    }
}

/// Untested: written from RM0433 and UM2407 without a board, unlike the F411
/// and L031 wiring, which has run.
#[cfg(feature = "h753zi")]
mod board {
    pub const SAMPLE_HZ: u32 = 1000;
    pub const TIM2_IRQ: usize = 28;
    pub const UART_IRQ: usize = 39;
    /// USART3: PD8 (AF7) is wired to the ST-LINK VCP.
    pub static UART: super::Usart = super::Usart::v2(0x4000_4800);
    pub const VECTORS: usize = 40;
    pub use xtract_target::cycle_counter::read as timestamp;

    pub unsafe fn enable_clocks_and_pins() {
        const RCC: usize = 0x5802_4400;
        const GPIOD: usize = 0x5802_0C00;
        // SAFETY: STM32H753 RCC and GPIOD registers; nothing else uses
        // GPIOD, TIM2 or USART3.
        unsafe {
            super::set_bits(RCC + 0xE0, 1 << 3); // AHB4ENR.GPIODEN
            super::set_bits(RCC + 0xE8, (1 << 18) | (1 << 0)); // APB1LENR.USART3EN | TIM2EN
            super::set_field(GPIOD, 8 * 2, 2, 0b10); // MODER8 = alternate
            super::set_field(GPIOD + 0x24, 0, 4, 7); // AFRH8 = AF7
        }
        xtract_target::cycle_counter::enable();
    }
}

const SAMPLE_PERIOD: u32 = CPU_HZ / board::SAMPLE_HZ + 1;

const TIM2: usize = 0x4000_0000;
const TIM2_SR: usize = TIM2 + 0x10;

unsafe fn set_bits(addr: usize, bits: u32) {
    // SAFETY: the caller passes a valid register address.
    unsafe { write_volatile(addr as *mut u32, read_volatile(addr as *const u32) | bits) }
}

unsafe fn set_field(addr: usize, shift: u32, width: u32, value: u32) {
    let mask = ((1 << width) - 1) << shift;
    // SAFETY: the caller passes a valid register address.
    unsafe {
        let old = read_volatile(addr as *const u32);
        write_volatile(addr as *mut u32, (old & !mask) | (value << shift));
    }
}

/// Enable an interrupt in the NVIC at `priority` (0 = highest). Word
/// accesses only, as ARMv6-M requires.
unsafe fn nvic_enable(irq: usize, priority: u8) {
    let ipr = 0xE000_E400 + 4 * (irq / 4);
    // SAFETY: architected NVIC registers.
    unsafe {
        set_field(ipr, 8 * (irq % 4) as u32, 8, u32::from(priority));
        write_volatile((0xE000_E100 + 4 * (irq / 32)) as *mut u32, 1 << (irq % 32));
    }
}

xtract_target::pc_sampler!(XtractSampleTimer, || {
    // SAFETY: TIM2_SR; writing 0 clears the update flag. Reading it back
    // makes sure the write lands before the handler returns, so the
    // interrupt doesn't fire again.
    unsafe {
        write_volatile(TIM2_SR as *mut u32, 0);
        read_volatile(TIM2_SR as *const u32);
    }
});

extern "C" fn xtract_uart() {
    board::UART.on_interrupt();
}

unsafe extern "C" {
    fn DefaultHandler();
    fn XtractSampleTimer();
}

/// The device interrupt vectors (cortex-m-rt's `device` feature leaves them
/// to the application, as a PAC would provide them).
#[unsafe(link_section = ".vector_table.interrupts")]
#[unsafe(no_mangle)]
static __INTERRUPTS: [unsafe extern "C" fn(); board::VECTORS] = {
    let mut vectors = [DefaultHandler as unsafe extern "C" fn(); board::VECTORS];
    vectors[board::TIM2_IRQ] = XtractSampleTimer;
    vectors[board::UART_IRQ] = xtract_uart;
    vectors
};

/// Event IDs (name them on the host with `--event-name 0=work_heavy` and
/// so on).
const SPAN_HEAVY: u8 = 0;
const SPAN_MEDIUM: u8 = 1;
const SPAN_LIGHT: u8 = 2;
const EVENT_SECOND: u8 = 3;
/// Calibration spans: 10, 20 and 30 loop iterations with interrupts masked.
/// The longest, with its two events, must stay under one SysTick period
/// (2097 cycles on the L031, where the events alone take about 1400).
const SPAN_CALIBRATION: [u8; 3] = [4, 5, 6];

/// One loop of work, with spans around each function every 8th time.
pub fn work_with_spans() {
    static LOOPS: AtomicU32 = AtomicU32::new(0);
    let loops = LOOPS.load(Ordering::Relaxed);
    LOOPS.store(loops.wrapping_add(1), Ordering::Relaxed);
    if loops.is_multiple_of(8) {
        xtract_target::span(SPAN_HEAVY, super::work_heavy);
        xtract_target::span(SPAN_MEDIUM, super::work_medium);
        xtract_target::span(SPAN_LIGHT, super::work_light);
        for (i, &id) in SPAN_CALIBRATION.iter().enumerate() {
            masked(|| xtract_target::span(id, || super::busy(10 * (i as u32 + 1))));
        }
    } else {
        super::work_heavy();
        super::work_medium();
        super::work_light();
    }
}

/// Run `f` with interrupts masked. Called from thread mode with interrupts
/// enabled, so it re-enables them unconditionally.
fn masked(f: impl FnOnce()) {
    // SAFETY: masking interrupts briefly; no memory is touched.
    unsafe { core::arch::asm!("cpsid i", options(nostack, preserves_flags)) };
    f();
    // SAFETY: interrupts were enabled before.
    unsafe { core::arch::asm!("cpsie i", options(nostack, preserves_flags)) };
}

/// Called from SysTick with the new tick count.
pub fn on_tick(ticks: u32) {
    // A countdown rather than `ticks % 1000`: ARMv6-M has no divide.
    static UNTIL_EVENT: AtomicU32 = AtomicU32::new(1000);
    let left = UNTIL_EVENT.load(Ordering::Relaxed) - 1;
    if left == 0 {
        xtract_target::event(EVENT_SECOND, ticks);
        UNTIL_EVENT.store(1000, Ordering::Relaxed);
    } else {
        UNTIL_EVENT.store(left, Ordering::Relaxed);
    }
}

/// Start sampling: USART first, then TIM2.
pub fn start() {
    // SAFETY: this firmware owns these peripherals, and sampling isn't
    // running yet.
    unsafe {
        board::enable_clocks_and_pins();
        board::UART.init(CPU_HZ, BAUD);
        xtract_target::start(
            xtract_target::Config {
                clock_hz: CPU_HZ,
                sample_period: SAMPLE_PERIOD,
                timestamp: Some(board::timestamp),
            },
            || board::UART.kick(),
        );
        // The sampler gets the highest priority so it can land in other
        // handlers: SysTick drops below it (SHPR3 bits 31:24) and shows up in
        // the profile. The UART sends at the lowest priority.
        set_field(0xE000_ED20, 24, 8, 0x80);
        nvic_enable(board::UART_IRQ, 0xC0);
        nvic_enable(board::TIM2_IRQ, 0x00);

        write_volatile((TIM2 + 0x28) as *mut u32, 0); // PSC
        write_volatile((TIM2 + 0x2C) as *mut u32, SAMPLE_PERIOD - 1); // ARR
        write_volatile((TIM2 + 0x14) as *mut u32, 1); // EGR.UG: load PSC and ARR
        write_volatile(TIM2_SR as *mut u32, 0);
        write_volatile((TIM2 + 0x0C) as *mut u32, 1); // DIER.UIE
        write_volatile(TIM2 as *mut u32, 1); // CR1.CEN
    }
}

# xtract-target

Firmware-side companion to [xtract](https://github.com/axionembedded/xtract): profile a Cortex-M without a debug probe by streaming PC samples over a UART.

A timer interrupt records the PC it interrupted. The samples go out over a UART in checksummed frames, from a ring buffer that the UART's transmit interrupt drains. On the host, `xtract serial` turns them into a flat profile, speedscope or folded stacks, or a Perfetto timeline.

The crate is `no_std`, has no dependencies, and runs on ARMv6-M and later. It needs no allocator, critical sections or atomics beyond load and store.

## Use

The firmware owns the clocks, pins and interrupt vectors, so it provides the glue:

```rust
use xtract_target::stm32::Usart;

static UART: Usart = Usart::v1(0x4000_4400); // STM32F4 USART2

// The timer's interrupt handler: records the PC, then acknowledges the timer.
xtract_target::pc_sampler!(TIM2, || unsafe {
    core::ptr::write_volatile(0x4000_0010 as *mut u32, 0); // TIM2_SR
});

#[interrupt]
fn USART2() {
    UART.on_interrupt();
}

fn start_sampling() {
    // Enable the USART and timer clocks and route the TX pin, then:
    unsafe { UART.init(16_000_000, 115_200) };
    xtract_target::start(
        xtract_target::Config { clock_hz: 16_000_000, sample_period: 16_001 },
        || UART.kick(),
    );
    // Start the timer with a period of `sample_period` cycles and enable both
    // interrupts: the timer at the highest priority, the UART at the lowest.
}
```

Then, on the host:

```sh
xtract serial --port /dev/ttyACM0 --elf firmware.elf --duration 10
```

`firmware/profile-demo/src/uart.rs` in the xtract repository is a complete example for the NUCLEO-F411RE, NUCLEO-L031K6 and NUCLEO-H753ZI. It needs no PAC.

## Notes

- **Priorities.** The sampler only sees code it can interrupt. Handlers at the same or a higher priority than its timer never appear in the profile.
- **Overhead.** The stream under-reports the sampler's own cost, because the UART interrupts it triggers run in step with it. On an STM32F411 at 16 MHz, sampling at 1 kHz over 115200 baud cost 4.6% of the CPU, as measured by `xtract sample` through a debug probe at the same time. The stream showed almost none of it.
- **Debugger.** A debug probe can stay attached while the UART streams. While the core is halted, no samples are taken, and halted time doesn't appear in the sample timeline.
- **Period.** Choose a sampling period that shares no factors with periodic interrupts, so the two don't alias. For example, use one cycle more than a multiple of the SysTick period.
- **Bandwidth.** At 115200 baud the link carries about 2,000 samples per second. When it can't keep up, whole frames are dropped and the host reports the gap. Sampling never blocks.
- **Other UARTs.** Call `xtract_target::tx_pop` from your transmit interrupt, and pass a `kick` function that enables that interrupt.
- **Wire format.** It's documented in the `protocol` module, which the host decoder also uses.

## License

MIT

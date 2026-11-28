//! Flash access preserves clocks, interrupts, and the previous valid settings page.
use crate::settings::{Backend, DESIGN_ADDRESSES, PAGE_SIZE, Slot};

type Bus =
    embassy_sync::mutex::Mutex<embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex, ()>;
/// Held by the T1S port for each SPI transfer that awaits its DMA. A Flash operation needs
/// SPI3 and its DMA at rest (see `transport_idle`).
pub(crate) fn spi_bus() -> &'static Bus {
    #[cfg(not(test))]
    {
        static BUS: Bus = Bus::new(());
        &BUS
    }
    // Native tests run in parallel threads; one shared lock would make them wait on
    // each other, which one executor never does.
    #[cfg(test)]
    {
        std::thread_local! {static BUS: &'static Bus = Box::leak(Box::new(Bus::new(())));}
        BUS.with(|bus| *bus)
    }
}

/// Waits for the T1S transfer in flight, if any. Call it right before the synchronous
/// settings call: nothing starts a new transfer until the caller awaits again.
pub(crate) async fn spi_quiet() {
    let _turn = Waiting::enter();
    drop(spi_bus().lock().await);
}

/// What the settings task and the reboot wait for before they write: their delay, then the
/// T1S transfer in flight. The write follows at once, with no await in between.
pub(crate) async fn delay_then_spi_quiet(delay: impl core::future::Future<Output = ()>) {
    delay.await;
    spi_quiet().await;
}

/// The bus for one T1S transfer, after any settings operation already waiting for it. The
/// mutex does not queue its waiters: the T1S port, which takes the bus again right after a
/// transfer, would otherwise keep a save waiting as long as it never pauses (a flood, or a
/// frame without transmit credit).
#[cfg(any(test, feature = "t1s"))]
pub(crate) async fn spi_bus_for_t1s() -> embassy_sync::mutex::MutexGuard<
    'static,
    embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex,
    (),
> {
    core::future::poll_fn(|cx| {
        let waiting = Waiting::get();
        waiting.waker.register(cx.waker());
        if waiting.count.load(core::sync::atomic::Ordering::Relaxed) == 0 {
            core::task::Poll::Ready(())
        } else {
            core::task::Poll::Pending
        }
    })
    .await;
    spi_bus().lock().await
}

/// Settings operations inside `spi_quiet`, and the T1S port waiting for them to pass.
struct Waiting {
    count: core::sync::atomic::AtomicU32,
    waker: embassy_sync::waitqueue::AtomicWaker,
}
impl Waiting {
    const fn new() -> Self {
        Self {
            count: core::sync::atomic::AtomicU32::new(0),
            waker: embassy_sync::waitqueue::AtomicWaker::new(),
        }
    }
    fn get() -> &'static Self {
        #[cfg(not(test))]
        {
            static WAITING: Waiting = Waiting::new();
            &WAITING
        }
        #[cfg(test)]
        {
            std::thread_local! {static WAITING: &'static Waiting = Box::leak(Box::new(Waiting::new()));}
            WAITING.with(|waiting| *waiting)
        }
    }
    /// Counted until dropped, even when the waiting operation is cancelled.
    fn enter() -> impl Drop {
        struct Turn;
        impl Drop for Turn {
            fn drop(&mut self) {
                let waiting = Waiting::get();
                let count = waiting.count.load(core::sync::atomic::Ordering::Relaxed);
                waiting
                    .count
                    .store(count - 1, core::sync::atomic::Ordering::Relaxed);
                waiting.waker.wake();
            }
        }
        let waiting = Waiting::get();
        let count = waiting.count.load(core::sync::atomic::Ordering::Relaxed);
        waiting
            .count
            .store(count + 1, core::sync::atomic::Ordering::Relaxed);
        Turn
    }
}

const BUSY: u32 = 3;
const ERROR: u32 = 0x10;
const EHM_STATUS: u32 = 0x80;
const LOCKS: u32 = 0x8080;
const PAGE_PG: u32 = 1 << 16;
const PAGE_ER: u32 = 1 << 17;
const START: u32 = 1 << 6;
const COMMIT: u32 = 1 << 21;
const EHM: u32 = 1 << 24;
const SCK: u32 = 1 << 25;
const COMMANDS: u32 = 0x3f0077;
const HPRE: u32 = 0xf0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadReg {
    Control,
    Status,
    Address,
    Rcc,
    Rcc2,
    TickControl,
    SpiStatus,
    RxDma,
    TxDma,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteReg {
    Control,
    Status,
    Address,
    Rcc,
    Key,
    ModeKey,
}

/// Register, time and memory access for `Flash`: the hardware, or a model in native tests.
pub(crate) trait Io {
    fn read(&mut self, reg: ReadReg) -> u32;
    fn write(&mut self, reg: WriteReg, value: u32);
    fn ticks(&mut self) -> u32;
    fn cached_hclk(&mut self) -> u32;
    fn irq_mask(&mut self) -> u32;
    fn irq_disable(&mut self);
    fn irq_restore(&mut self, mask: u32);
    fn read_word(&mut self, slot: Slot, word: u8) -> u32;
    fn program_word(&mut self, slot: Slot, word: u8, value: u32);
    fn boot_fail_stop(&mut self, info: Info) -> !;
    fn runtime_cs_high(&mut self) -> bool;
    fn runtime_fail_stop(&mut self, info: Info) -> !;
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Fault {
    Poisoned,
    Clock,
    Counter,
    Mode,
    Busy,
    Transport,
    Changed,
    Locks,
    Timeout,
    Protected,
    Verify,
    Restore,
    ReadOnly,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Error {
    pub first: Fault,
    pub poisoned: bool,
}
/// What the last operation left: its last status sample and its error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Info {
    pub status: u32,
    pub error: Option<Error>,
}
impl Info {
    const NEW: Self = Self {
        status: 0,
        error: None,
    };
}
#[derive(Clone, Copy)]
struct Window {
    control: u32,
    rcc: u32,
    rcc2: u32,
    address: u32,
    irq: u32,
    hz: u32,
    tick_control: u32,
}

pub(crate) struct Flash<I: Io> {
    io: I,
    poisoned: bool,
    info: Info,
}
impl<I: Io> Flash<I> {
    #[cfg(test)]
    pub(crate) fn from_test_io(io: I) -> Self {
        Self {
            io,
            poisoned: false,
            info: Info::NEW,
        }
    }
    pub(crate) fn info(&self) -> Info {
        self.info
    }
    #[cfg(test)]
    pub(crate) fn poisoned(&self) -> bool {
        self.poisoned
    }

    fn status(&mut self) -> u32 {
        let status = self.io.read(ReadReg::Status);
        self.info.status = status;
        status
    }
    fn transport_idle(&mut self) -> bool {
        // SPI3 (T1S) uses DMA2 channels 1 (RX) and 2 (TX). The Ethernet MAC is not stopped.
        self.io.read(ReadReg::SpiStatus) & 0x80 == 0
            && self.io.read(ReadReg::RxDma) & 1 == 0
            && self.io.read(ReadReg::TxDma) & 1 == 0
    }
    fn admit(&mut self) -> Result<Window, Fault> {
        let control = self.io.read(ReadReg::Control);
        let rcc = self.io.read(ReadReg::Rcc);
        let rcc2 = self.io.read(ReadReg::Rcc2);
        let hz = hclk(rcc, rcc2);
        if hz == 0 || rcc & HPRE >= 0x80 || self.io.cached_hclk() != hz {
            return Err(Fault::Clock);
        }
        if control & (COMMANDS | EHM) != 0 || self.status() & EHM_STATUS != 0 {
            return Err(Fault::Mode);
        }
        if self.status() & BUSY != 0 {
            return Err(Fault::Busy);
        }
        if !self.transport_idle() {
            return Err(Fault::Transport);
        }
        let tick_control = self.io.read(ReadReg::TickControl);
        // STE=1, HCLK/8, no reload, up, not in INIT. STIE may be either value.
        if tick_control & 0x3d != 1 {
            return Err(Fault::Counter);
        }
        let started = self.io.ticks();
        let mut advanced = false;
        for _ in 0..64 {
            if self.io.ticks() != started {
                advanced = true;
                break;
            }
        }
        if !advanced {
            return Err(Fault::Counter);
        }
        let address = self.io.read(ReadReg::Address);
        let irq = self.io.irq_mask();
        self.io.irq_disable();
        // Interrupts are off now: check that nothing changed since the first sample, before
        // any Flash or clock change.
        let fault = if self.io.read(ReadReg::Control) != control
            || self.io.read(ReadReg::Rcc) != rcc
            || self.io.read(ReadReg::Rcc2) != rcc2
            || self.io.read(ReadReg::Address) != address
            || self.io.read(ReadReg::TickControl) != tick_control
        {
            Some(Fault::Changed)
        } else if self.status() & (BUSY | EHM_STATUS) != 0 {
            Some(Fault::Busy)
        } else if !self.transport_idle() {
            Some(Fault::Transport)
        } else {
            None
        };
        if let Some(fault) = fault {
            self.io.irq_restore(irq);
            return Err(fault);
        }
        Ok(Window {
            control,
            rcc,
            rcc2,
            address,
            irq,
            hz,
            tick_control,
        })
    }
    fn open(&mut self, window: Window) -> Result<u32, Fault> {
        let hz = if window.hz == 144_000_000 {
            self.io.write(WriteReg::Rcc, (window.rcc & !HPRE) | 0x80);
            72_000_000
        } else {
            window.hz
        };
        if hclk(self.io.read(ReadReg::Rcc), self.io.read(ReadReg::Rcc2)) != hz {
            self.poisoned = true;
            return Err(Fault::Clock);
        }
        self.io.write(WriteReg::Key, 0x4567_0123);
        self.io.write(WriteReg::Key, 0xcdef_89ab);
        self.io.write(WriteReg::ModeKey, 0x4567_0123);
        self.io.write(WriteReg::ModeKey, 0xcdef_89ab);
        self.control(0, SCK);
        if self.io.read(ReadReg::Control) & (SCK | LOCKS | EHM | COMMANDS) != 0 {
            return Err(Fault::Locks);
        }
        Ok(hz)
    }
    fn control(&mut self, set: u32, clear: u32) {
        let value = self.io.read(ReadReg::Control);
        self.io.write(WriteReg::Control, (value & !clear) | set);
    }
    #[inline(never)]
    fn wait(&mut self, mask: u32, hz: u32, us: u32) -> Result<(), Fault> {
        let start = self.io.ticks();
        let ticks = (hz / 8 / 1_000_000) * us;
        // Independent iteration cap: even a dead counter cannot loop forever.
        for _ in 0..ticks {
            if self.status() & mask == 0 {
                return Ok(());
            }
            if self.io.ticks().wrapping_sub(start) >= ticks {
                break;
            }
        }
        Err(Fault::Timeout)
    }

    #[inline(never)]
    fn erase_page(&mut self, slot: Slot, hz: u32) -> Result<(), Fault> {
        self.io.write(WriteReg::Status, 0x30);
        self.wait(1, hz, 3000)?;
        self.control(PAGE_ER, 0);
        self.io
            .write(WriteReg::Address, DESIGN_ADDRESSES[slot.index()]);
        self.control(START, 0);
        self.wait(1, hz, 25000)?;
        self.control(0, PAGE_ER | START);
        if self.status() & ERROR != 0 {
            return Err(Fault::Protected);
        }
        Ok(())
    }

    #[inline(never)]
    fn program_page(&mut self, slot: Slot, page: &[u8; PAGE_SIZE], hz: u32) -> Result<(), Fault> {
        // The caller's buffer may be in Flash: copy it to SRAM before PAGE_PG makes the
        // Flash busy.
        let mut words = [0u32; 64];
        for (i, bytes) in page.chunks_exact(4).enumerate() {
            words[i] = u32::from_le_bytes(bytes.try_into().unwrap());
        }
        self.io.write(WriteReg::Status, 0x30);
        self.wait(1, hz, 3000)?;
        self.control(PAGE_PG, 0);
        self.wait(1, hz, 3000)?;
        self.wait(2, hz, 3000)?;
        for (i, value) in words.iter().enumerate() {
            self.io.program_word(slot, i as u8, *value);
            // BSY may remain set throughout buffer loading. Only WRBSY admits
            // the next word; classify WRPERR only after commit completion.
            self.wait(2, hz, 5000)?;
        }
        self.control(COMMIT, 0);
        self.wait(1, hz, 5000)?;
        self.control(0, PAGE_PG | COMMIT);
        if self.status() & ERROR != 0 {
            return Err(Fault::Protected);
        }
        if self.status() & BUSY != 0 {
            return Err(Fault::Busy);
        }
        for (i, value) in words.iter().enumerate() {
            if self.io.read_word(slot, i as u8) != *value {
                return Err(Fault::Verify);
            }
        }
        Ok(())
    }
    fn finish(&mut self, window: Window, result: Result<(), Fault>) -> Result<(), Error> {
        // Clocks, locks and interrupts are restored here, not by a Drop, and not at all once
        // poisoned.
        let mut cleanup = None;
        if !self.poisoned && self.status() & (BUSY | EHM_STATUS) != 0 {
            self.poisoned = true;
            cleanup = Some(Fault::Busy);
        }
        if !self.poisoned {
            self.io.write(WriteReg::Address, window.address); // inert, never launched
            self.io.write(WriteReg::Control, window.control & !LOCKS);
            self.io.write(WriteReg::Control, window.control);
            if self.io.read(ReadReg::Control) != window.control {
                self.poisoned = true;
                cleanup = Some(Fault::Restore);
            }
        }
        if !self.poisoned {
            self.io.write(WriteReg::Rcc, window.rcc);
            if self.io.read(ReadReg::Rcc) != window.rcc
                || self.io.read(ReadReg::Rcc2) != window.rcc2
                || hclk(window.rcc, window.rcc2) != window.hz
                || self.io.cached_hclk() != window.hz
                || self.io.read(ReadReg::TickControl) != window.tick_control
            {
                self.poisoned = true;
                cleanup = Some(Fault::Restore);
            }
        }
        if !self.poisoned {
            self.io.irq_restore(window.irq);
        }
        // The operation's own fault comes first; a failed cleanup reports only alone.
        match result.err().or(cleanup) {
            Some(first) => {
                let error = Error {
                    first,
                    poisoned: self.poisoned,
                };
                self.info.error = Some(error);
                Err(error)
            }
            None => Ok(()),
        }
    }
    fn operate(&mut self, slot: Slot, operation: Operation<'_>) -> Result<(), Error> {
        if self.poisoned {
            return Err(self.info.error.unwrap_or(Error {
                first: Fault::Poisoned,
                poisoned: true,
            }));
        }
        self.info = Info::NEW;
        let window = match self.admit() {
            Ok(window) => window,
            Err(first) => {
                let error = Error {
                    first,
                    poisoned: false,
                };
                self.info.error = Some(error);
                return Err(error);
            }
        };
        let result = match self.open(window) {
            Err(error) => Err(error),
            Ok(_) if self.status() & (BUSY | EHM_STATUS) != 0 => Err(Fault::Busy),
            Ok(_hz) => match operation {
                Operation::Read(page) => {
                    for (i, bytes) in page.chunks_exact_mut(4).enumerate() {
                        bytes.copy_from_slice(&self.io.read_word(slot, i as u8).to_le_bytes());
                    }
                    Ok(())
                }

                Operation::Erase => self.erase_page(slot, _hz),
                Operation::Program(page) => self.program_page(slot, page, _hz),
            },
        };
        self.finish(window, result)
    }
}
enum Operation<'a> {
    Read(&'a mut [u8; PAGE_SIZE]),

    Erase,

    Program(&'a [u8; PAGE_SIZE]),
}
impl<I: Io> Backend for Flash<I> {
    type Error = Error;
    fn read(&mut self, slot: Slot, page: &mut [u8; PAGE_SIZE]) -> Result<(), Error> {
        self.operate(slot, Operation::Read(page))
    }
    fn erase(&mut self, slot: Slot) -> Result<(), Error> {
        self.operate(slot, Operation::Erase)
    }
    fn program(&mut self, slot: Slot, page: &[u8; PAGE_SIZE]) -> Result<(), Error> {
        self.operate(slot, Operation::Program(page))
    }
}

/// Read-only Flash for boot. A poisoned read halts before the Store can try another one.
pub(crate) struct BootReader<I: Io>(Flash<I>);
impl<I: Io> BootReader<I> {
    #[cfg(test)]
    pub(crate) fn from_test_io(io: I) -> Self {
        Self(Flash::from_test_io(io))
    }

    /// Hands the same FLASH owner over for runtime saves, once the T1S device has set CS
    /// high. This is the only way to get a writable one.
    pub(crate) fn into_runtime(self) -> RuntimeFlash<I> {
        RuntimeFlash(self.0)
    }
}
impl<I: Io> Backend for BootReader<I> {
    type Error = Error;
    fn read(&mut self, slot: Slot, page: &mut [u8; PAGE_SIZE]) -> Result<(), Error> {
        let result = self.0.read(slot, page);
        if result.as_ref().is_err_and(|error| error.poisoned) {
            let info = self.0.info();
            self.0.io.boot_fail_stop(info);
        }
        result
    }
    fn erase(&mut self, _: Slot) -> Result<(), Error> {
        Err(Error {
            first: Fault::ReadOnly,
            poisoned: self.0.poisoned,
        })
    }
    fn program(&mut self, _: Slot, _: &[u8; PAGE_SIZE]) -> Result<(), Error> {
        Err(Error {
            first: Fault::ReadOnly,
            poisoned: self.0.poisoned,
        })
    }
}

/// Flash for runtime saves: synchronous, so never cancelled, and halts once poisoned.
pub(crate) struct RuntimeFlash<I: Io>(Flash<I>);
impl<I: Io> RuntimeFlash<I> {
    fn admit_runtime(&mut self) -> Result<(), Error> {
        // Poison first: even a CS read is forbidden once the engine is uncertain.
        if self.0.poisoned {
            self.0.io.runtime_fail_stop(self.0.info());
        }
        // A busy T1S SPI chip select would see the Flash stall mid-transaction. Without
        // a T1S port no SPI transaction exists, and its pin is never driven high.
        if cfg!(feature = "t1s") && !self.0.io.runtime_cs_high() {
            let error = Error {
                first: Fault::Transport,
                poisoned: false,
            };
            self.0.info = Info {
                error: Some(error),
                ..Info::NEW
            };
            return Err(error);
        }
        // CS has one cooperative owner and no interrupt user, and nothing awaits between
        // here and the backend's own SPI/DMA/Flash recheck with interrupts off.
        Ok(())
    }

    fn checked(&mut self, result: Result<(), Error>) -> Result<(), Error> {
        if self.0.poisoned {
            self.0.io.runtime_fail_stop(self.0.info());
        }
        result
    }
}
impl<I: Io> Backend for RuntimeFlash<I> {
    type Error = Error;
    fn read(&mut self, slot: Slot, page: &mut [u8; PAGE_SIZE]) -> Result<(), Error> {
        self.admit_runtime()?;
        let result = self.0.read(slot, page);
        self.checked(result)
    }
    fn erase(&mut self, slot: Slot) -> Result<(), Error> {
        self.admit_runtime()?;
        let result = self.0.erase(slot);
        self.checked(result)
    }
    fn program(&mut self, slot: Slot, page: &[u8; PAGE_SIZE]) -> Result<(), Error> {
        self.admit_runtime()?;
        let result = self.0.program(slot, page);
        self.checked(result)
    }
}

// Deliberately straight-line arithmetic, no ROM factory reads/decoder tables.
fn hclk(cfgr: u32, cfgr2: u32) -> u32 {
    let base = if cfgr & 0xc == 0 {
        8_000_000
    } else if cfgr & 0xc == 8 && cfgr2 & 0x1000f == 0 {
        if cfgr & 0x3f0000 == 0x10000 {
            144_000_000
        } else if cfgr & 0x3f0000 == 0x290000 {
            96_000_000
        } else {
            return 0;
        }
    } else {
        return 0;
    };
    if cfgr & HPRE < 0x80 {
        base
    } else if cfgr & HPRE == 0x80 {
        base / 2
    } else {
        0
    }
}
fn word_address(slot: Slot, word: u8) -> Option<u32> {
    if word >= 64 {
        None
    } else {
        Some(DESIGN_ADDRESSES[slot.index()] + u32::from(word) * 4)
    }
}

#[cfg(target_arch = "riscv32")]
pub(crate) mod hardware {
    use super::*;
    use ch32_hal::{Peri, pac, peripherals};
    /// Owns FLASH; neither Send nor Sync. No HAL flash object is constructed.
    pub(crate) struct Mmio<'d> {
        _flash: Peri<'d, peripherals::FLASH>,
        _same_hart: core::marker::PhantomData<*mut ()>,
    }
    /// Read before the network starts, while Flash and DMA have one caller.
    ///
    /// # Safety
    /// The caller has exclusive use of FLASH and the clocks: no interrupt handler, debugger
    /// or other code touches them, and no UART transmission is in progress. The settings
    /// pages must be reserved before any write. After a poisoned error, never return to the
    /// executor or drop owners: stop in place, without reset.
    pub(crate) unsafe fn boot_reader<'d>(
        flash: Peri<'d, peripherals::FLASH>,
    ) -> BootReader<Mmio<'d>> {
        BootReader(Flash {
            io: Mmio {
                _flash: flash,
                _same_hart: core::marker::PhantomData,
            },
            poisoned: false,
            info: Info::NEW,
        })
    }
    impl Io for Mmio<'_> {
        #[inline(always)]
        fn read(&mut self, reg: ReadReg) -> u32 {
            match reg {
                ReadReg::Control => pac::FLASH.ctlr().read().0,
                ReadReg::Status => pac::FLASH.statr().read().0,
                // The PAC marks ADDR write-only, but it reads back (the WCH SDK reads it).
                // The value is only restored later, never used to start a command.
                ReadReg::Address => unsafe {
                    core::ptr::read_volatile(pac::FLASH.addr().as_ptr().cast::<u32>())
                },
                ReadReg::Rcc => pac::RCC.cfgr0().read().0,
                ReadReg::Rcc2 => pac::RCC.cfgr2().read().0,
                ReadReg::TickControl => pac::SYSTICK.ctlr().read().0,
                ReadReg::SpiStatus => pac::SPI3.statr().read().0,
                ReadReg::RxDma => pac::DMA2.ch(0).cr().read().0,
                ReadReg::TxDma => pac::DMA2.ch(1).cr().read().0,
            }
        }
        #[inline(always)]
        fn write(&mut self, reg: WriteReg, value: u32) {
            match reg {
                WriteReg::Control => pac::FLASH.ctlr().write(|w| w.0 = value),
                WriteReg::Status => pac::FLASH.statr().write(|w| w.0 = value),
                WriteReg::Address => pac::FLASH.addr().write(|w| w.0 = value),
                WriteReg::Rcc => pac::RCC.cfgr0().write(|w| w.0 = value),
                WriteReg::Key => pac::FLASH.keyr().write(|w| w.0 = value),
                WriteReg::ModeKey => pac::FLASH.modekeyr().write(|w| w.0 = value),
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        fn ticks(&mut self) -> u32 {
            pac::SYSTICK.cntl().read()
        }
        fn cached_hclk(&mut self) -> u32 {
            ch32_hal::rcc::clocks().hclk.0
        }
        fn irq_mask(&mut self) -> u32 {
            qingke::register::gintenr::read() as u32 & 0x88
        }
        fn irq_disable(&mut self) {
            unsafe {
                core::arch::asm!("csrc 0x800, {mask}", mask=in(reg)0x88usize, options(nostack));
            }
        }
        fn irq_restore(&mut self, mask: u32) {
            unsafe {
                core::arch::asm!("csrc 0x800, {clear}", "csrs 0x800, {mask}", clear=in(reg)0x88usize, mask=in(reg)mask, options(nostack));
            }
        }

        fn read_word(&mut self, slot: Slot, word: u8) -> u32 {
            let address = word_address(slot, word).expect("closed settings word index");
            unsafe { core::ptr::read_volatile(address as *const u32) }
        }

        fn program_word(&mut self, slot: Slot, word: u8, value: u32) {
            let address = word_address(slot, word).expect("closed settings word index");
            unsafe {
                core::ptr::write_volatile(address as *mut u32, value);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        fn boot_fail_stop(&mut self, info: Info) -> ! {
            crate::settings_boot::halt_backend(info)
        }
        fn runtime_cs_high(&mut self) -> bool {
            // The T1S chip select's output latch (PD2), not a GPIO owner or a pin measurement.
            pac::GPIOD.outdr().read().odr(2)
        }
        fn runtime_fail_stop(&mut self, info: Info) -> ! {
            crate::settings_boot::halt_runtime(info)
        }
    }
}

#[cfg(test)]
#[path = "../../tools/native/src/settings_flash_tests.rs"]
pub(crate) mod tests;

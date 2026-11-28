//! Actual backend algorithm, replacing only registers, raw ticks and page cells.
use super::*;
use crate::settings::{Policy, Record, encode};

use crate::settings::{SaveError, Saved, Store};

// The selected page as a record: its generation and the config the Store kept.
pub(crate) fn saved_record<I: Io>(
    settings: &crate::settings_runtime::RuntimeSettings<I>,
) -> Option<Record> {
    match settings.status().selection {
        crate::settings::Selection::Active { generation, .. } => Some(Record {
            generation,
            policy: settings.saved(),
        }),
        crate::settings::Selection::Defaults(_) => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stall {
    None,
    BeforeLaunch,
    BufferBusy,
    BufferWriteBusy,
    Word(u8),
    Erase,
    Commit,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Engine {
    Idle,
    Ready,
    Buffer,
    Word(u8),
    Erase,
    Commit,
}

pub(crate) struct Registers {
    regs: [u32; 10],

    cs_high: bool,

    irq: u32,
    cached: u32,
    ticks: u32,
    tick_step: u32,
    dead_in_engine: bool,
    phase: Engine,
    polls: usize,
    status_reads: usize,
    stall: Stall,
    writes: Vec<(WriteReg, u32)>,
    data: Vec<(bool, Slot, u8)>,
    pages: [[u8; 256]; 2],
    buffer: [u32; 64],
    buffered: u8,
    target: Slot,
    keys: [u8; 2],
    accept_keys: bool,
    recover_keys_on_restore: bool,
    ignore_clock_enter: bool,
    ignore_clock_restore: bool,
    reject_restore: bool,
    corrupt_verify: bool,
    wrperr: bool,
    protection: bool,
    ignore_erase: bool,
    erase_fill: u8,
    verifying: bool,
    late_busy: Option<ReadReg>,
}
impl Registers {
    fn new(hz: u32, locks: u32, irq: u32) -> Self {
        let mut regs = [0; 10];
        regs[ReadReg::Control as usize] = SCK | locks | 0x1000;
        regs[ReadReg::Rcc as usize] = match hz {
            144_000_000 => 0x1000a,
            96_000_000 => 0x29000a,
            8_000_000 => 0,
            _ => panic!(),
        };
        regs[ReadReg::Address as usize] = 0x0802_f000; // stale address, inert
        regs[ReadReg::TickControl as usize] = 3;
        Self {
            regs,

            cs_high: true,

            irq,
            cached: hz,
            ticks: 0,
            tick_step: 1000,
            dead_in_engine: false,
            phase: Engine::Idle,
            polls: 0,
            status_reads: 0,
            stall: Stall::None,
            writes: vec![],
            data: vec![],
            pages: [[0xff; 256]; 2],
            buffer: [0; 64],
            buffered: 0,
            target: Slot::A,
            keys: [0; 2],
            accept_keys: true,
            recover_keys_on_restore: false,
            ignore_clock_enter: false,
            ignore_clock_restore: false,
            reject_restore: false,
            corrupt_verify: false,
            wrperr: false,
            protection: false,
            ignore_erase: false,
            erase_fill: 255,
            verifying: false,
            late_busy: None,
        }
    }
    fn set(&mut self, reg: ReadReg, value: u32) {
        self.regs[reg as usize] = value;
    }
    fn value(&self, reg: ReadReg) -> u32 {
        self.regs[reg as usize]
    }
    fn safe(&self) {
        assert_eq!(self.irq & 0x88, 0);
        assert!(matches!(
            hclk(self.value(ReadReg::Rcc), self.value(ReadReg::Rcc2)),
            8_000_000 | 72_000_000 | 96_000_000
        ));
        assert_eq!(self.value(ReadReg::Control) & (LOCKS | SCK | EHM), 0);
    }
    fn switch_engine(&mut self, engine: Engine) {
        self.phase = engine;
        self.polls = 0;
    }
    fn status(&mut self) -> u32 {
        self.status_reads += 1;
        self.polls += 1;
        let stuck = match (self.stall, self.phase) {
            (Stall::BeforeLaunch, Engine::Ready) => 1,
            (Stall::BufferBusy, Engine::Buffer) => 1,
            (Stall::BufferWriteBusy, Engine::Buffer) => 2,
            (Stall::Word(a), Engine::Word(b)) if a == b => 3,
            (Stall::Erase, Engine::Erase) => 1,
            (Stall::Commit, Engine::Commit) => 1,
            _ => 0,
        };
        let busy = if stuck != 0 {
            stuck
        } else {
            match self.phase {
                Engine::Erase | Engine::Commit => {
                    if self.polls < 3 {
                        1
                    } else {
                        0
                    }
                }
                Engine::Buffer => {
                    if self.polls < 3 {
                        3
                    } else {
                        0
                    }
                }
                Engine::Word(_) => {
                    if self.polls < 3 {
                        3
                    } else {
                        1
                    }
                } // BSY stays high between words!
                _ => 0,
            }
        };
        self.value(ReadReg::Status) | busy | if self.wrperr { ERROR } else { 0 }
    }
}
impl Io for Registers {
    fn read(&mut self, reg: ReadReg) -> u32 {
        if reg == ReadReg::Status {
            self.status()
        } else {
            self.value(reg)
        }
    }
    fn write(&mut self, reg: WriteReg, value: u32) {
        self.writes.push((reg, value));
        match reg {
            WriteReg::Rcc => {
                if (value & HPRE == 0x80 && self.ignore_clock_enter)
                    || (value & HPRE == 0 && self.ignore_clock_restore)
                {
                    return;
                }
                self.set(ReadReg::Rcc, value);
                if value & HPRE == 0 {
                    self.verifying = false;
                    if self.recover_keys_on_restore {
                        self.accept_keys = true;
                        self.recover_keys_on_restore = false;
                    }
                }
            }
            WriteReg::Address => self.set(ReadReg::Address, value),
            WriteReg::Status => {
                self.set(ReadReg::Status, self.value(ReadReg::Status) & !value);
                self.wrperr = false;
                self.switch_engine(Engine::Ready);
            }
            WriteReg::Key | WriteReg::ModeKey => {
                let index = if reg == WriteReg::Key { 0 } else { 1 };
                if value == 0x4567_0123 {
                    self.keys[index] = 1;
                } else if value == 0xcdef_89ab && self.keys[index] == 1 && self.accept_keys {
                    let mask = if index == 0 { 0x80 } else { 0x8000 };
                    self.set(ReadReg::Control, self.value(ReadReg::Control) & !mask);
                    self.keys[index] = 0;
                }
            }
            WriteReg::Control => {
                let old = self.value(ReadReg::Control);
                if self.reject_restore && value & SCK != 0 {
                    return;
                }
                // Locked SCK cannot be modified; lock writes themselves can close.
                let effective = if old & LOCKS != 0 {
                    (value & !SCK) | (old & SCK)
                } else {
                    value
                };
                self.set(ReadReg::Control, effective);
                if old & PAGE_ER == 0 && effective & PAGE_ER != 0 {
                    self.safe();
                }
                if old & START == 0 && effective & (PAGE_ER | START) == PAGE_ER | START {
                    self.safe();
                    let address = self.value(ReadReg::Address);
                    let index = DESIGN_ADDRESSES
                        .iter()
                        .position(|a| *a == address)
                        .expect("erase outside two slots");

                    if !self.ignore_erase {
                        self.pages[index].fill(self.erase_fill);
                    }
                    self.switch_engine(Engine::Erase);
                    self.wrperr = self.protection;
                }
                if old & PAGE_PG == 0 && effective & PAGE_PG != 0 {
                    self.safe();
                    self.buffered = 0;
                    self.verifying = true;
                    self.switch_engine(Engine::Buffer);
                }
                if old & COMMIT == 0 && effective & COMMIT != 0 {
                    self.safe();
                    assert_eq!(self.buffered, 64);
                    for i in 0..64 {
                        for (j, b) in self.buffer[i].to_le_bytes().iter().enumerate() {
                            self.pages[self.target.index()][i * 4 + j] &= *b;
                        }
                    }
                    self.switch_engine(Engine::Commit);
                }
                if old & (PAGE_ER | PAGE_PG) != 0 && effective & (PAGE_ER | PAGE_PG) == 0 {
                    self.switch_engine(Engine::Idle);
                }
            }
        }
    }
    fn ticks(&mut self) -> u32 {
        if !(self.dead_in_engine && self.phase != Engine::Idle) {
            self.ticks = self.ticks.wrapping_add(self.tick_step);
        }
        self.ticks
    }
    fn cached_hclk(&mut self) -> u32 {
        self.cached
    }
    fn irq_mask(&mut self) -> u32 {
        self.irq & 0x88
    }
    fn irq_disable(&mut self) {
        self.irq &= !0x88;
        if let Some(reg) = self.late_busy.take() {
            self.set(reg, self.value(reg) | 1);
        }
    }
    fn irq_restore(&mut self, mask: u32) {
        self.irq = (self.irq & !0x88) | mask;
    }

    fn read_word(&mut self, slot: Slot, word: u8) -> u32 {
        self.safe();
        assert!(word < 64);
        self.data.push((false, slot, word));

        let i = usize::from(word) * 4;
        let value = u32::from_le_bytes(self.pages[slot.index()][i..i + 4].try_into().unwrap());
        if self.corrupt_verify && self.verifying && self.buffered == 64 && word == 0 {
            value ^ 1
        } else {
            value
        }
    }

    fn program_word(&mut self, slot: Slot, word: u8, value: u32) {
        self.safe();
        assert!(matches!(self.phase, Engine::Buffer | Engine::Word(_)));
        assert_eq!(self.buffered, word);
        assert!(word < 64);
        if word == 0 {
            self.target = slot;
        } else {
            assert_eq!(self.target, slot);
        }
        self.data.push((true, slot, word));

        self.buffer[usize::from(word)] = value;
        self.buffered += 1;
        self.wrperr = self.protection;
        self.switch_engine(Engine::Word(word));
    }
    fn boot_fail_stop(&mut self, info: Info) -> ! {
        // Native-only non-return observation, owner remains in the outer test.
        assert!(info.error.unwrap().poisoned);
        assert_eq!(self.irq & 0x88, 0);
        panic!("terminal boot poison")
    }
    fn runtime_cs_high(&mut self) -> bool {
        self.cs_high
    }
    fn runtime_fail_stop(&mut self, info: Info) -> ! {
        std::panic::panic_any(info)
    }
}
// What reached the engine, read from the model rather than from the driver.
fn programmed(io: &Registers) -> usize {
    io.data.iter().filter(|(program, _, _)| *program).count()
}
fn launched(io: &Registers, command: u32) -> bool {
    io.writes
        .iter()
        .any(|&(reg, value)| reg == WriteReg::Control && value & command != 0)
}
fn fresh() -> Flash<Registers> {
    Flash::from_test_io(Registers::new(144_000_000, LOCKS, 0x1234_0088))
}
fn image() -> [u8; 256] {
    let mut p = [0; 256];
    encode(
        Record {
            generation: 1,
            policy: Policy::DEFAULT,
        },
        &mut p,
    )
    .unwrap();
    p
}

#[test]

fn nominal_real_algorithm_all_clocks_irq_masks_locks_and_two_slot_mapping() {
    for hz in [8_000_000, 96_000_000, 144_000_000] {
        for locks in [0, 0x80, 0x8000, LOCKS] {
            for mask in [0, 8, 0x80, 0x88] {
                for sck in [0, SCK] {
                    let mut io = Registers::new(hz, locks, 0x1234_0000 | mask);
                    io.set(ReadReg::Control, locks | sck | 0x1000);
                    let before = io.regs;
                    let irq = io.irq;
                    let mut flash = Flash::from_test_io(io);
                    let wanted = image();
                    for slot in Slot::ALL {
                        flash.erase(slot).unwrap();
                        flash.program(slot, &wanted).unwrap();
                        let mut read = [0; 256];
                        flash.read(slot, &mut read).unwrap();
                        assert_eq!(read, wanted);
                        assert_eq!(flash.io.regs, before);
                        assert_eq!(flash.io.irq, irq);
                        assert!(!flash.poisoned());
                    }
                    // All 512 possible word indices map only to slots, with no public address API.
                    for slot in Slot::ALL {
                        for word in 0..=255 {
                            assert_eq!(
                                word_address(slot, word),
                                if word < 64 {
                                    Some(DESIGN_ADDRESSES[slot.index()] + u32::from(word) * 4)
                                } else {
                                    None
                                }
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]

fn rejected_admission_never_mutates_flash_or_clock_or_reads_settings() {
    for (reg, value, expected) in [
        (ReadReg::Control, LOCKS | EHM, Fault::Mode),
        (ReadReg::Control, LOCKS | PAGE_PG, Fault::Mode),
        (ReadReg::Status, 1, Fault::Busy),
        (ReadReg::Status, 2, Fault::Busy),
        (ReadReg::Status, EHM_STATUS, Fault::Mode),
        (ReadReg::Rcc, 0x1008a, Fault::Clock),
        (ReadReg::Rcc, 0x12340008, Fault::Clock),
        (ReadReg::Rcc2, 1, Fault::Clock),
        (ReadReg::SpiStatus, 0x80, Fault::Transport),
        (ReadReg::RxDma, 1, Fault::Transport),
        (ReadReg::TxDma, 1, Fault::Transport),
        (ReadReg::TickControl, 0, Fault::Counter),
        (ReadReg::TickControl, 5, Fault::Counter),
        (ReadReg::TickControl, 9, Fault::Counter),
        (ReadReg::TickControl, 17, Fault::Counter),
    ] {
        let mut flash = fresh();
        flash.io.set(reg, value);
        let irq = flash.io.irq;
        assert_eq!(
            flash.read(Slot::A, &mut [0; 256]).unwrap_err().first,
            expected,
            "{reg:?}"
        );
        assert!(flash.io.writes.is_empty());
        assert!(flash.io.data.is_empty());
        assert_eq!(flash.io.irq, irq);
    }
    for late in [
        ReadReg::RxDma,
        ReadReg::TxDma,
        ReadReg::Status,
        ReadReg::Control,
        ReadReg::Rcc,
        ReadReg::Address,
    ] {
        let mut flash = fresh();
        flash.io.late_busy = Some(late);
        let irq = flash.io.irq;
        assert!(flash.erase(Slot::B).is_err());
        assert_eq!(flash.io.irq, irq);
        assert!(flash.io.writes.is_empty());
        assert!(flash.io.data.is_empty());
    }
    let mut flash = fresh();
    flash.io.cached = 96_000_000;
    assert_eq!(flash.erase(Slot::A).unwrap_err().first, Fault::Clock);
    assert!(flash.io.writes.is_empty());
    let mut flash = fresh();
    flash.io.tick_step = 0;
    assert_eq!(flash.erase(Slot::A).unwrap_err().first, Fault::Counter);
    assert!(flash.io.writes.is_empty());
}

#[test]

fn timeouts_are_finite_poisoned_and_never_restore_high_clock_locks_or_irq() {
    for (stall, erase) in [
        (Stall::BeforeLaunch, false),
        (Stall::BeforeLaunch, true),
        (Stall::BufferBusy, false),
        (Stall::BufferWriteBusy, false),
        (Stall::Word(0), false),
        (Stall::Word(63), false),
        (Stall::Erase, true),
        (Stall::Commit, false),
    ] {
        for dead in [false, true] {
            let mut flash = fresh();
            flash.io.stall = stall;
            flash.io.dead_in_engine = dead;
            let error = if erase {
                flash.erase(Slot::B)
            } else {
                flash.program(Slot::B, &image())
            }
            .unwrap_err();
            assert!(error.first == Fault::Timeout, "{stall:?} {error:?}");
            assert!(error.poisoned);
            assert!(flash.poisoned());
            assert_eq!(flash.io.irq & 0x88, 0);
            assert_eq!(flash.io.value(ReadReg::Rcc) & HPRE, 0x80);
            assert_eq!(flash.io.value(ReadReg::Control) & LOCKS, 0);
            assert!(
                flash.io.status_reads < 230_000,
                "bounded even with dead ticks"
            );
            assert_eq!(
                programmed(&flash.io),
                match stall {
                    Stall::Word(n) => usize::from(n) + 1,
                    Stall::Commit => 64,
                    _ => 0,
                }
            );
            assert_eq!(launched(&flash.io, START), stall == Stall::Erase);
            assert_eq!(launched(&flash.io, COMMIT), stall == Stall::Commit);
            let writes = flash.io.writes.len();
            let data = flash.io.data.len();
            assert_eq!(flash.read(Slot::A, &mut [0; 256]), Err(error));
            assert_eq!(flash.io.writes.len(), writes);
            assert_eq!(flash.io.data.len(), data);
            let io = flash.io; // No Flash/Mmio Drop can auto-restore.
            assert_eq!(io.value(ReadReg::Rcc) & HPRE, 0x80);
            assert_eq!(io.irq & 0x88, 0);
        }
    }
}

#[test]

fn clock_unlock_verify_and_restore_faults_preserve_first_failure_and_effects() {
    let mut flash = fresh();
    flash.io.ignore_clock_enter = true;
    let error = flash.erase(Slot::A).unwrap_err();
    assert_eq!(error.first, Fault::Clock);
    assert!(error.poisoned);
    assert_eq!(flash.io.writes.len(), 1);
    assert!(flash.io.data.is_empty());
    assert_eq!(flash.io.irq & 0x88, 0);
    let mut flash = fresh();
    flash.io.accept_keys = false;
    let irq = flash.io.irq;
    let before = flash.io.regs;
    let error = flash.erase(Slot::A).unwrap_err();
    assert_eq!(error.first, Fault::Locks);
    assert!(!error.poisoned);
    assert_eq!(flash.io.regs, before);
    assert_eq!(flash.io.irq, irq);
    assert!(!launched(&flash.io, START));
    let mut flash = fresh();
    flash.io.corrupt_verify = true;
    let before = flash.io.regs;
    let irq = flash.io.irq;
    let error = flash.program(Slot::A, &image()).unwrap_err();
    assert_eq!(error.first, Fault::Verify);
    assert!(!error.poisoned);
    assert_eq!(programmed(&flash.io), 64);
    assert!(launched(&flash.io, COMMIT));
    assert_eq!(flash.io.regs, before);
    assert_eq!(flash.io.irq, irq);
    let mut flash = fresh();
    flash.io.corrupt_verify = true;
    flash.io.reject_restore = true;
    let error = flash.program(Slot::A, &image()).unwrap_err();
    // The failed restore poisons the driver but does not hide the first fault.
    assert_eq!(error.first, Fault::Verify);
    assert!(error.poisoned);
    assert_eq!(flash.io.value(ReadReg::Rcc) & HPRE, 0x80);
    assert_eq!(flash.io.irq & 0x88, 0);
    let mut flash = fresh();
    flash.io.ignore_clock_restore = true;
    assert!(flash.read(Slot::A, &mut [0; 256]).unwrap_err().poisoned);
    assert_eq!(flash.io.irq & 0x88, 0);
}

#[test]

fn protection_is_classified_after_commit_and_erase_errors_are_not_success() {
    let mut flash = fresh();
    flash.io.protection = true;
    let error = flash.program(Slot::B, &image()).unwrap_err();
    assert_eq!(error.first, Fault::Protected);
    assert!(!error.poisoned);
    assert_eq!(programmed(&flash.io), 64);
    assert!(launched(&flash.io, COMMIT));
    assert_eq!(flash.info().status & ERROR, ERROR);
    assert_eq!(flash.io.irq, 0x1234_0088);
    let mut flash = fresh();
    flash.io.protection = true;
    assert_eq!(flash.erase(Slot::A).unwrap_err().first, Fault::Protected);
    assert!(launched(&flash.io, START));
    assert!(!flash.poisoned());
    let mut flash = fresh();
    flash.io.ticks = u32::MAX - 2000;
    flash.io.stall = Stall::Commit;
    assert_eq!(
        flash.program(Slot::A, &image()).unwrap_err().first,
        Fault::Timeout
    );
    assert!(launched(&flash.io, COMMIT));
}

// A save waits for the T1S transfer in flight instead of being refused as busy.
#[test]
fn spi_quiet_waits_for_the_transfer_in_flight() {
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let transfer = spi_bus().try_lock().unwrap();
    let mut quiet = pin!(spi_quiet());
    assert!(quiet.as_mut().poll(&mut cx).is_pending());
    drop(transfer);
    assert!(quiet.as_mut().poll(&mut cx).is_ready());
    assert!(spi_bus().try_lock().is_ok());
}

#[test]

fn store_uses_real_flash_backend_for_alternating_save_and_whole_page_readback() {
    let mut flash = fresh();
    let mut store = Store::new();
    store.load(&mut flash).unwrap();
    assert!(store.unsaved());
    assert_eq!(
        store.save(&mut flash),
        Ok(Saved::Written {
            slot: Slot::A,
            generation: 1
        })
    );
    let old = flash.io.pages[0];
    store.set_policy(Policy::new([4, 0, 1]).unwrap());
    assert_eq!(
        store.save(&mut flash),
        Ok(Saved::Written {
            slot: Slot::B,
            generation: 2
        })
    );
    assert_eq!(flash.io.pages[0], old);
    assert_eq!(store.save(&mut flash), Ok(Saved::Unchanged));
    let mut reboot = Store::new();
    reboot.load(&mut flash).unwrap();
    assert_eq!(reboot.policy(), store.policy());
    store.set_policy(Policy::DEFAULT);
    flash.io.corrupt_verify = true;
    assert!(matches!(
        store.save(&mut flash),
        Err(SaveError::Program(Error {
            first: Fault::Verify,
            ..
        }))
    ));
    assert!(store.unsaved());
    assert!(store.status().needs_rescan);
    println!(
        "native Flash<Registers>={} Info={} Error={} Window={} program words={} (includes fake state; not MCU stack/cost)",
        core::mem::size_of::<Flash<Registers>>(),
        core::mem::size_of::<Info>(),
        core::mem::size_of::<Error>(),
        core::mem::size_of::<Window>(),
        core::mem::size_of::<[u32; 64]>()
    );
}

pub(crate) mod runtime_tests {
    use super::*;
    use crate::{
        settings_boot::Snapshot,
        settings_runtime::{Failure, RuntimeSettings},
    };
    use std::{
        cell::{Cell, RefCell},
        panic::{AssertUnwindSafe, catch_unwind},
        rc::Rc,
    };
    pub(crate) struct SharedIo {
        regs: Rc<RefCell<Registers>>,
        cs: Rc<Cell<bool>>,
        halted: Rc<Cell<bool>>,
        cs_reads: Rc<Cell<usize>>,
        drops: Rc<Cell<usize>>,
        poison_verify: Rc<Cell<bool>>,
    }
    impl Drop for SharedIo {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }
    impl Io for SharedIo {
        fn read(&mut self, r: ReadReg) -> u32 {
            assert!(!self.halted.get());
            self.regs.borrow_mut().read(r)
        }
        fn write(&mut self, r: WriteReg, v: u32) {
            assert!(!self.halted.get());
            self.regs.borrow_mut().write(r, v)
        }
        fn ticks(&mut self) -> u32 {
            self.regs.borrow_mut().ticks()
        }
        fn cached_hclk(&mut self) -> u32 {
            self.regs.borrow_mut().cached_hclk()
        }
        fn irq_mask(&mut self) -> u32 {
            self.regs.borrow_mut().irq_mask()
        }
        fn irq_disable(&mut self) {
            self.regs.borrow_mut().irq_disable()
        }
        fn irq_restore(&mut self, m: u32) {
            assert!(!self.halted.get());
            let mut io = self.regs.borrow_mut();
            io.irq_restore(m);
            if self.poison_verify.get() && io.buffered == 64 {
                // First completed program returns safely. Only the subsequent
                // Store verify-read's clock restore is made uncertain by IO.
                io.ignore_clock_restore = true;
                self.poison_verify.set(false);
            }
        }
        fn read_word(&mut self, s: Slot, w: u8) -> u32 {
            assert!(!self.halted.get());
            self.regs.borrow_mut().read_word(s, w)
        }
        fn program_word(&mut self, s: Slot, w: u8, v: u32) {
            assert!(!self.halted.get());
            self.regs.borrow_mut().program_word(s, w, v)
        }
        fn boot_fail_stop(&mut self, i: Info) -> ! {
            self.runtime_fail_stop(i)
        }
        fn runtime_cs_high(&mut self) -> bool {
            assert!(!self.halted.get());
            self.cs_reads.set(self.cs_reads.get() + 1);
            self.cs.get()
        }
        fn runtime_fail_stop(&mut self, i: Info) -> ! {
            assert!(i.error.unwrap().poisoned);
            self.halted.set(true);
            std::panic::panic_any(i)
        }
    }
    pub(crate) struct Fixture {
        regs: Rc<RefCell<Registers>>,
        cs: Rc<Cell<bool>>,
        halted: Rc<Cell<bool>>,
        cs_reads: Rc<Cell<usize>>,
        drops: Rc<Cell<usize>>,
        poison_verify: Rc<Cell<bool>>,
    }
    impl Fixture {
        pub(crate) fn new() -> Self {
            Self {
                regs: Rc::new(RefCell::new(Registers::new(
                    144_000_000,
                    LOCKS,
                    0x1234_0088,
                ))),
                cs: Rc::new(Cell::new(true)),
                halted: Rc::new(Cell::new(false)),
                cs_reads: Rc::new(Cell::new(0)),
                drops: Rc::new(Cell::new(0)),
                poison_verify: Rc::new(Cell::new(false)),
            }
        }
        pub(crate) fn load(&self) -> RuntimeSettings<SharedIo> {
            let io = SharedIo {
                regs: self.regs.clone(),
                cs: self.cs.clone(),
                halted: self.halted.clone(),
                cs_reads: self.cs_reads.clone(),
                drops: self.drops.clone(),
                poison_verify: self.poison_verify.clone(),
            };
            let mut reader = BootReader(Flash::from_test_io(io));
            let mut store = Store::new();
            let _ = store.load(&mut reader);
            let boot = Snapshot(store.status());
            RuntimeSettings::from_loaded(store, boot, reader.into_runtime())
        }
        pub(crate) fn reference_pages(&self, kind: u8) {
            let mut r = self.regs.borrow_mut();
            r.pages = [[255; 256]; 2];
            if (1..=4).contains(&kind) || kind == 6 {
                for i in 0..2 {
                    encode(
                        Record {
                            generation: if kind == 6 && i == 0 { 9 } else { 7 + i as u32 },
                            policy: Policy::DEFAULT,
                        },
                        &mut r.pages[i],
                    )
                    .unwrap();
                }
                match kind {
                    2 => r.pages[0][68] ^= 1,
                    3 => r.pages[0][4] ^= 1,
                    4 => r.pages[0][8] ^= 1,
                    _ => {}
                }
                if (2..=4).contains(&kind) {
                    r.pages[1] = [255; 256];
                }
            }
            r.set(ReadReg::SpiStatus, if kind == 5 { 128 } else { 0 });
        }
        pub(crate) fn reference_read_error(&self, value: bool) {
            self.regs
                .borrow_mut()
                .set(ReadReg::SpiStatus, if value { 128 } else { 0 });
        }
        pub(crate) fn reference_fault(&self, mode: u8) {
            let mut r = self.regs.borrow_mut();
            r.protection = mode == 1;
            r.ignore_erase = mode == 2;
            r.erase_fill = if mode == 3 { 0x39 } else { 255 };
        }
        pub(crate) fn reference_erase_error(&self, value: bool) {
            self.regs.borrow_mut().protection = value;
        }
        pub(crate) fn erased_slots(&self) -> Vec<Slot> {
            let mut addr = 0;
            let mut result = vec![];
            for &(reg, value) in &self.regs.borrow().writes {
                if reg == WriteReg::Address {
                    addr = value;
                }
                if reg == WriteReg::Control && value & (PAGE_ER | START) == PAGE_ER | START {
                    result.push(if addr == DESIGN_ADDRESSES[0] {
                        Slot::A
                    } else {
                        Slot::B
                    });
                }
            }
            result
        }
        pub(crate) fn poison_runtime_read(&self) {
            self.regs.borrow_mut().ignore_clock_restore = true;
        }
        pub(crate) fn assert_terminal_first_read(&self) {
            assert!(self.halted.get());
            assert_eq!(self.drops.get(), 0);
            assert_eq!(self.cs_reads.get(), 1);
            assert_eq!(self.regs.borrow().irq & 0x88, 0);
            assert_eq!(self.read_count(), 192);
        }
        pub(crate) fn read_count(&self) -> usize {
            self.regs.borrow().data.iter().filter(|v| !v.0).count()
        }
        pub(crate) fn set_spi_busy(&self, busy: bool) {
            self.cs.set(!busy);
        }
        pub(crate) fn program_count(&self) -> usize {
            self.regs.borrow().data.iter().filter(|v| v.0).count()
        }
    }
    struct SaveClock(Cell<u32>);
    impl SaveClock {
        fn sleep(&self, ms: u32) -> impl core::future::Future<Output = ()> + '_ {
            let due = self.0.get().wrapping_add(ms);
            core::future::poll_fn(move |_| {
                if self.0.get().wrapping_sub(due) as i32 >= 0 {
                    core::task::Poll::Ready(())
                } else {
                    core::task::Poll::Pending
                }
            })
        }
    }
    fn poll_saver(task: core::pin::Pin<&mut impl core::future::Future>) {
        use core::task::{Context, Waker};
        assert!(
            task.poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    #[test]
    fn save_task_groups_changes_and_caps_continuous_edits_at_ten_seconds() {
        use core::pin::pin;
        for capped in [false, true] {
            let f = Fixture::new();
            let settings = f.load();
            let time = SaveClock(Cell::new(0));
            let wanted = Policy::with_mirrors([1, 7, 7], [0, 1, 1]).unwrap();
            settings.observe(wanted, 0);
            let mut task = pin!(settings.run_with(|| time.0.get(), |ms| time.sleep(ms)));
            poll_saver(task.as_mut());
            let end = if capped { 10000 } else { 3000 };
            for now in (1000..=if capped { 9000 } else { 1000 }).step_by(1000) {
                time.0.set(now);
                settings.observe_term(if now % 2000 == 0 { 1 } else { 2 }, now);
                poll_saver(task.as_mut());
                assert_eq!(f.program_count(), 0);
            }
            let expected = settings.config();
            assert_eq!(expected.0.len(), 52);
            time.0.set(end - 1);
            poll_saver(task.as_mut());
            assert_eq!(f.program_count(), 0);
            time.0.set(end);
            poll_saver(task.as_mut());
            assert_eq!(f.program_count(), 64);
            assert_eq!(f.load().config(), expected);
            assert_eq!(settings.next_save(end), None);
        }
    }
    // The task's own wait: its delay, then the T1S transfer in flight; nothing is written before.
    #[test]
    fn save_task_waits_for_the_t1s_transfer_in_flight() {
        use core::{
            future::Future,
            pin::pin,
            task::{Context, Poll, Waker},
        };
        let f = Fixture::new();
        let settings = f.load();
        let time = SaveClock(Cell::new(0));
        settings.observe(Policy::with_mirrors([1, 7, 7], [0, 1, 1]).unwrap(), 0);
        let mut task = pin!(settings.run_with(
            || time.0.get(),
            |ms| crate::settings_flash::delay_then_spi_quiet(time.sleep(ms))
        ));
        poll_saver(task.as_mut());
        let mut cx = Context::from_waker(Waker::noop());
        let mut transfer = pin!(crate::settings_flash::spi_bus_for_t1s());
        let Poll::Ready(guard) = transfer.as_mut().poll(&mut cx) else {
            panic!("free bus")
        };
        time.0.set(3000);
        poll_saver(task.as_mut());
        assert_eq!(
            f.program_count(),
            0,
            "the transfer in flight finishes first"
        );
        drop(guard);
        poll_saver(task.as_mut());
        assert_eq!(f.program_count(), 64);
    }
    // The chip select belongs to the T1S port; without it this refusal cannot happen.
    #[cfg(feature = "t1s")]
    #[test]
    fn save_task_stops_after_three_failures_and_new_changes_rearm_it() {
        use core::pin::pin;
        let f = Fixture::new();
        let settings = f.load();
        let time = SaveClock(Cell::new(0));
        settings.observe(Policy::new([2, 1, 1]).unwrap(), 0);
        f.cs.set(false);
        let mut task = pin!(settings.run_with(|| time.0.get(), |ms| time.sleep(ms)));
        poll_saver(task.as_mut());
        for now in [2000, 5000, 8000] {
            time.0.set(now - 1);
            poll_saver(task.as_mut());
            let reads = f.cs_reads.get();
            time.0.set(now);
            poll_saver(task.as_mut());
            assert_eq!(f.cs_reads.get(), reads + 2);
            assert_eq!(f.program_count(), 0);
        }
        assert_eq!(settings.next_save(8000), None);
        let reads = f.cs_reads.get();
        time.0.set(11000);
        poll_saver(task.as_mut());
        assert_eq!(f.cs_reads.get(), reads);
        f.cs.set(true);
        settings.observe_term(2, 11000);
        poll_saver(task.as_mut());
        assert_eq!(f.program_count(), 64);
        assert_eq!(f.load().config(), settings.config());
    }
    #[test]
    fn save_task_rescans_an_uncertain_write_without_erasing_the_valid_candidate() {
        use core::pin::pin;
        let f = Fixture::new();
        let settings = f.load();
        let time = SaveClock(Cell::new(0));
        let wanted = Policy::new([2, 1, 1]).unwrap();
        settings.observe(wanted, 0);
        let mut task = pin!(settings.run_with(|| time.0.get(), |ms| time.sleep(ms)));
        poll_saver(task.as_mut());
        f.regs.borrow_mut().corrupt_verify = true;
        time.0.set(2000);
        poll_saver(task.as_mut());
        assert_eq!(f.program_count(), 64);
        assert!(settings.status().needs_rescan);
        let reads = f.read_count();
        f.regs.borrow_mut().corrupt_verify = false;
        time.0.set(4999);
        poll_saver(task.as_mut());
        assert_eq!(f.read_count(), reads);
        time.0.set(5000);
        poll_saver(task.as_mut());
        assert!(f.read_count() >= reads + 128);
        assert_eq!(f.program_count(), 64);
        assert!(!settings.status().needs_rescan);
        assert_eq!(settings.next_save(5000), None);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!("candidate lost")
        };
        assert_eq!(record.generation, 1);
        assert_eq!(record.policy, wanted);
    }
    #[test]
    fn explicit_save_during_the_task_wait_verifies_before_ack_and_cancels_the_old_timer() {
        use core::pin::pin;
        let f = Fixture::new();
        let settings = f.load();
        let time = SaveClock(Cell::new(0));
        let router = crate::routing::Router::new();
        // A stored MAC exists in every variant; the switch edits do not.
        let crate::mac_config::Command::Set(mac) =
            crate::mac_config::parse(&["set", "02:00:00:00:5a:01"])
        else {
            unreachable!()
        };
        settings.observe_mac(mac, 0);
        let mut task = pin!(settings.run_with(|| time.0.get(), |ms| time.sleep(ms)));
        poll_saver(task.as_mut());
        time.0.set(500);
        let mut parser = crate::management::Parser::new();
        let cmd = b"!config save\n"
            .iter()
            .find_map(|b| parser.push(*b))
            .unwrap();
        let build = crate::management::Build {
            revision: "test",
            dirty: "0",
            date: "2026-11-03",
            time: "00:00:00",
        };
        let reply = crate::management::test_execute(cmd, &router, [2; 6], &build, &settings);
        assert_eq!(reply.bytes(), b"config save ok\r\n");
        assert_eq!(f.program_count(), 64);
        assert_eq!(f.load().config(), settings.config());
        poll_saver(task.as_mut());
        time.0.set(2000);
        poll_saver(task.as_mut());
        assert_eq!(f.program_count(), 64);
        assert_eq!(settings.next_save(2000), None);
    }
    // A variant without T1S never drives PD2: its low latch must not block saves.
    #[cfg(not(feature = "t1s"))]
    #[test]
    fn without_t1s_a_low_chip_select_latch_does_not_block_saves() {
        let f = Fixture::new();
        let r = f.load();
        f.set_spi_busy(true);
        r.observe(Policy::with_mirrors([7; 3], [0; 3]).unwrap(), 0);
        crate::settings_runtime::drive(&r, 2000);
        assert_eq!(f.program_count(), 64);
        assert_eq!(r.next_save(2000), None);
    }
    #[cfg(feature = "t1s")]
    #[test]
    fn with_t1s_a_busy_chip_select_defers_saves() {
        let f = Fixture::new();
        let r = f.load();
        f.set_spi_busy(true);
        r.observe(Policy::with_mirrors([7; 3], [0; 3]).unwrap(), 0);
        crate::settings_runtime::drive(&r, 2000);
        assert_eq!(f.program_count(), 0);
        f.set_spi_busy(false);
        crate::settings_runtime::drive(&r, 5000);
        assert_eq!(f.program_count(), 64);
    }
    #[test]
    fn autosave_does_not_write_boot_defaults_and_retries_transient_spi_busy() {
        let f = Fixture::new();
        let mut r = f.load();
        r.observe(Policy::DEFAULT, 0);
        crate::settings_runtime::drive(&r, 100000);
        assert_eq!(r.next_save(100000), None);
        assert_eq!(f.program_count(), 0);
        let monitor = Policy::with_mirrors([7; 3], [0, 1, 1]).unwrap();
        r.observe(monitor, 100000);
        crate::settings_runtime::drive(&r, 101999);
        assert_eq!(f.program_count(), 0);
        f.regs.borrow_mut().set(ReadReg::SpiStatus, 0x80);
        crate::settings_runtime::drive(&r, 102000);
        assert_eq!(r.next_save(102000), Some(3000));
        f.regs.borrow_mut().set(ReadReg::SpiStatus, 0);
        crate::settings_runtime::drive(&r, 104999);
        assert_eq!(f.program_count(), 0);
        crate::settings_runtime::drive(&r, 105000);
        assert_eq!(f.program_count(), 64);
        assert_eq!(r.next_save(105000), None);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!("not saved")
        };
        assert_eq!(record.policy, monitor);
    }
    #[cfg(switching)]
    #[test]
    fn switch_console_modes_expert_edges_and_saved_mirrors_roundtrip() {
        use crate::management::{self, Build, Parser};
        let f = Fixture::new();
        let mut settings = f.load();
        let mut router = crate::routing::Router::new();
        let build = Build {
            revision: "test",
            dirty: "0",
            date: "2026-11-01",
            time: "00:00:00",
        };
        let mut parser = Parser::new();
        for (line, want) in [
            ("!switch mode\n", "switch mode isolated\r\n"),
            ("!switch mode transparent\n", "switch mode transparent\r\n"),
            ("!switch forward 1 2 0\n", "switch forward 1 2 0 ok\r\n"),
            ("!switch mode\n", "switch mode custom\r\n"),
            ("!switch isolate 1 2 1\n", "switch isolate 1 2 1 ok\r\n"),
            ("!switch mirror 2 0 1\n", "switch mirror 2 0 1 ok\r\n"),
            (
                "!switch mode monitor-passive\n",
                "switch mode monitor-passive\r\n",
            ),
            ("!switch mode invalid\n", "switch mode err name\r\n"),
            ("!switch mirror 1 1 1\n", "switch mirror err arg\r\n"),
            (
                "!switch forward 1 2 1 extra\n",
                "switch forward err arg\r\n",
            ),
        ] {
            let cmd = line.bytes().filter_map(|b| parser.push(b)).next().unwrap();
            assert_eq!(
                management::test_execute(cmd, &router, [2; 6], &build, &mut settings).bytes(),
                want.as_bytes()
            );
        }
        let policy = router.persisted_policy();
        settings.observe(policy, 0);
        // Commands notify at acceptance, on the real clock: wait a full grace period.
        crate::settings_runtime::drive(
            &settings,
            embassy_time::Instant::now().as_millis() as u32 + 2000,
        );
        let reboot = f.load();
        router.apply_boot(reboot.saved());
        assert_eq!(router.mode(), Some(crate::switch::Mode::MonitorPassive));
        assert_eq!(router.masks(), ([1, 7, 7], [0, 1, 1]));
    }
    #[test]
    fn editing_switch_fields_keeps_the_other_forty_six_config_bytes() {
        let f = Fixture::new();
        let config = crate::settings::format::Config(core::array::from_fn(|i| (i * 7) as u8))
            .with_switch([7, 3, 5], [0; 3]);
        let initial = Policy::from_config(config);
        encode(
            Record {
                generation: 7,
                policy: initial,
            },
            &mut f.regs.borrow_mut().pages[0],
        )
        .unwrap();
        let mut r = f.load();
        r.observe(Policy::with_mirrors([1, 7, 7], [0, 1, 1]).unwrap(), 0);
        crate::settings_runtime::drive(&r, 2000);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!("not loaded")
        };
        assert_eq!(
            record.policy.config(),
            config.with_switch([1, 7, 7], [0, 1, 1])
        );
        #[cfg(feature = "t1s")]
        {
            let mut r = f.load();
            r.observe_plca(crate::plca::Config::DEFAULT, 3000);
            crate::settings_runtime::drive(&r, 5000);
            let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
                panic!("not loaded")
            };
            assert_eq!(
                record.policy.config(),
                config
                    .with_switch([1, 7, 7], [0, 1, 1])
                    .with_plca([0, 255, 8, 32, 0, 128])
            );
        }
    }
    #[test]
    fn t1l_autosave_keeps_every_other_2cfg_byte_and_reloads_the_semantic_policy() {
        use crate::settings::Selection;
        let f = Fixture::new();
        let config = crate::settings::format::Config(core::array::from_fn(|i| (i * 7) as u8))
            .with_switch([7, 3, 5], [0; 3])
            .with_t1l([0, 1]);
        encode(
            Record {
                generation: 7,
                policy: Policy::from_config(config),
            },
            &mut f.regs.borrow_mut().pages[0],
        )
        .unwrap();
        let mut runtime = f.load();
        let wanted = crate::t1l_config::Config {
            role: 2,
            ..crate::t1l_config::Config::DEFAULT
        };
        runtime.observe_t1l(wanted, 100);
        crate::settings_runtime::drive(&runtime, 2099);
        assert!(matches!(
            f.load().status().selection,
            Selection::Active { generation: 7, .. }
        ));
        crate::settings_runtime::drive(&runtime, 2100);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!("not saved")
        };
        assert_eq!(record.generation, 8);
        assert_eq!(record.policy.config(), config.with_t1l(wanted.encode()));
        assert_eq!(
            crate::t1l_config::Config::decode(record.policy.config().t1l()),
            Some(wanted)
        );
    }
    #[test]
    fn mac_set_clear_and_term_autosave_preserve_all_other_bytes_and_running_identity() {
        use crate::settings::Selection;
        let f = Fixture::new();
        let config = crate::settings::format::Config(core::array::from_fn(|i| (i * 7) as u8))
            .with_switch([7, 3, 5], [0; 3])
            .with_t1l([0, 1])
            .with_mac([0; 8])
            .with_term(0);
        encode(
            Record {
                generation: 7,
                policy: Policy::from_config(config),
            },
            &mut f.regs.borrow_mut().pages[0],
        )
        .unwrap();
        let factory = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        assert_eq!(crate::mac_control::boot(factory, config.mac()), factory);
        let mut runtime = f.load();
        let crate::mac_config::Command::Set(stored) =
            crate::mac_config::parse(&["set", "02:11:22:33:44:55"])
        else {
            panic!()
        };
        runtime.observe_mac(stored, 100);
        crate::settings_runtime::drive(&runtime, 2099);
        assert_eq!(f.program_count(), 0);
        crate::settings_runtime::drive(&runtime, 2100);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!()
        };
        assert_eq!(record.generation, 8);
        assert_eq!(record.policy.config(), config.with_mac(stored));
        assert_eq!(crate::mac_control::active(factory).effective, factory);
        runtime.observe_mac([0; 8], 3000);
        crate::settings_runtime::drive(&runtime, 5000);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!()
        };
        assert_eq!(record.generation, 9);
        assert_eq!(record.policy.config(), config);
        runtime.observe_term(2, 6000);
        crate::settings_runtime::drive(&runtime, 8000);
        let Some(record) = crate::settings_flash::tests::saved_record(&f.load()) else {
            panic!()
        };
        assert_eq!(record.policy.config(), config.with_term(2));
        assert_eq!(crate::mac_control::active(factory).effective, factory);
    }
    #[test]
    fn runtime_save_rescans_unchanged_and_preserves_hardware_and_generation_errors() {
        let f = Fixture::new();
        let mut r = f.load();
        assert_eq!(
            r.save([2, 1, 0]),
            Ok(Saved::Written {
                slot: Slot::A,
                generation: 1
            })
        );
        let reads = f.regs.borrow().data.len();
        assert_eq!(r.save([2, 1, 0]), Ok(Saved::Unchanged));
        assert_eq!(f.program_count(), 64);
        assert!(f.regs.borrow().data.len() >= reads + 128);
        let reboot = f.load();
        assert_eq!(
            reboot.status().selection,
            crate::settings::Selection::Active {
                slot: Slot::A,
                generation: 1
            }
        );
        assert_eq!(reboot.saved(), Policy::new([2, 1, 0]).unwrap());
        for variant in 0..3 {
            let f = Fixture::new();
            if variant == 1 {
                encode(
                    Record {
                        generation: u32::MAX,
                        policy: Policy::DEFAULT,
                    },
                    &mut f.regs.borrow_mut().pages[0],
                )
                .unwrap();
            }
            let mut r = f.load();
            if variant == 0 {
                f.regs.borrow_mut().protection = true;
            }
            if variant == 2 {
                f.regs.borrow_mut().set(ReadReg::SpiStatus, 0x80);
            }
            let expected = [Failure::Protected, Failure::Generation, Failure::Busy][variant];
            // A policy that differs from every variant's default, so the save must write.
            assert_eq!(r.save([6, 1, 1]), Err(expected));
            assert_eq!(f.program_count(), 0);
            if variant != 0 {
                assert!(
                    !f.regs
                        .borrow()
                        .writes
                        .iter()
                        .any(|(reg, v)| *reg == WriteReg::Control && v & START != 0)
                );
            }
        }
    }
    // The chip select belongs to the T1S port; without it this refusal cannot happen.
    #[cfg(feature = "t1s")]
    #[test]
    fn runtime_refuses_cs_low_even_after_dma_and_spi_are_idle_without_clock_writes() {
        for blocked in 0..4 {
            let f = Fixture::new();
            let mut r = f.load();
            f.regs.borrow_mut().writes.clear();
            match blocked {
                0 => f.cs.set(false),
                1 => f.regs.borrow_mut().set(ReadReg::SpiStatus, 0x80),
                2 => f.regs.borrow_mut().set(ReadReg::RxDma, 1),
                _ => f.regs.borrow_mut().set(ReadReg::TxDma, 1),
            }
            assert_eq!(r.save([2, 1, 1]), Err(Failure::Busy));
            assert!(f.regs.borrow().writes.is_empty());
            assert_eq!(f.program_count(), 0);
        }
    }
    #[test]
    fn runtime_save_scans_an_ambiguous_program_again_before_writing() {
        let f = Fixture::new();
        let mut r = f.load();
        f.regs.borrow_mut().corrupt_verify = true;
        assert_eq!(r.save([2, 1, 1]), Err(Failure::Flash));
        assert!(r.status().needs_rescan);
        let count = f.program_count();
        f.regs.borrow_mut().corrupt_verify = false;
        // The next `config save` scans both pages again, then writes, as the autosave does.
        assert!(r.save([0, 1, 1]).is_ok());
        assert!(!r.status().needs_rescan);
        assert!(f.program_count() > count);
        let mut out = String::new();
        r.write_config(&mut out, [0, 1, 1]).unwrap();
        assert!(out.contains("config.unsaved 0\r\n"));
    }
    #[test]
    fn runtime_poison_read_erase_program_verify_never_reaches_next_operation_or_drop() {
        for stage in 0..5 {
            let f = Fixture::new();
            let mut r = f.load();
            {
                let mut io = f.regs.borrow_mut();
                match stage {
                    0 => io.ignore_clock_restore = true,
                    1 => io.stall = Stall::Erase,
                    2 => io.stall = Stall::Word(7),
                    3 => {
                        io.corrupt_verify = true;
                        io.reject_restore = true;
                    }
                    _ => f.poison_verify.set(true),
                }
            }
            let returned = Cell::new(false);
            let result = catch_unwind(AssertUnwindSafe(|| {
                let _ = r.save([2, 1, 1]);
                returned.set(true);
            }));
            let info = *result.unwrap_err().downcast::<Info>().unwrap();
            assert!(info.error.unwrap().poisoned);
            assert!(!returned.get());
            assert_eq!(f.drops.get(), 0);
            assert_eq!(f.regs.borrow().irq & 0x88, 0);
            if stage == 0 {
                assert_eq!(f.cs_reads.get(), usize::from(cfg!(feature = "t1s")));
                assert_eq!(
                    f.regs.borrow().data.len(),
                    192,
                    "boot A+B then runtime A only, no B"
                );
            }
            if stage == 4 {
                assert_eq!(
                    f.regs.borrow().data.iter().filter(|entry| !entry.0).count(),
                    384,
                    "boot+scan+program verify+Store verify; no operation after that"
                );
            }
            let reads = f.cs_reads.get();
            let writes = f.regs.borrow().writes.len();
            let again = catch_unwind(AssertUnwindSafe(|| {
                let _ = r.rescan([2, 1, 1]);
            }));
            assert!(again.is_err());
            assert_eq!(f.cs_reads.get(), reads);
            assert_eq!(f.regs.borrow().writes.len(), writes);
            assert_eq!(f.drops.get(), 0);
            // Native panic is only the test's terminal observer. Firmware halt
            // never unwinds: keep the native owner too, rather than certify Drop.
            core::mem::forget(r);
        }
    }
    #[cfg(switching)]
    #[test]
    fn parsed_commands_save_verify_ack_reboot_and_readonly_rescan_keep_router_authority() {
        use crate::{
            management::{self, Build, Parser},
            routing::Router,
        };
        let build = Build {
            revision: "0123456789abcdef0123456789abcdef01234567",
            dirty: "1",
            date: "2026-10-29",
            time: "19:00:00",
        };
        let f = Fixture::new();
        let mut settings = f.load();
        let router = Router::from_boot(settings.saved());
        let mut parser = Parser::new();
        let mut run = |raw: &[u8]| {
            let command = raw.iter().filter_map(|b| parser.push(*b)).next().unwrap();
            String::from_utf8(
                management::test_execute(
                    command,
                    &router,
                    [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
                    &build,
                    &mut settings,
                )
                .bytes()
                .to_vec(),
            )
            .unwrap()
        };
        assert_eq!(
            run(b"!switch forward 0 2 0\n"),
            "switch forward 0 2 0 ok\r\n"
        );
        assert_eq!(f.program_count(), 0, "no autosave");
        assert_eq!(run(b"!config save\n"), "config save ok\r\n");
        assert_eq!(f.program_count(), 64);
        let reads = f.regs.borrow().data.len();
        assert_eq!(run(b"!config save\n"), "config save unchanged\r\n");
        assert!(f.regs.borrow().data.len() >= reads + 128);
        let shown = run(b"!config show\n");
        assert!(shown.len() <= 3 * crate::management::RESPONSE_BYTES);
        assert!(shown.contains("config.boot-state blank\r\n"));
        assert!(shown.contains("config.state loaded\r\n"));
        assert!(shown.contains("config.unsaved 0\r\n"));
        assert!(shown.ends_with("config show end\r\n"));
        assert_eq!(
            run(b"!switch forward 1 0 0\n"),
            "switch forward 1 0 0 ok\r\n"
        );
        assert_eq!(run(b"!config rescan\n"), "console err unsupported\r\n");
        assert_eq!(router.policy().0, [3, 2, 5]);
        assert_eq!(f.program_count(), 64);
        for raw in [b"!config save extra\n".as_slice(), b"!config save\0\n"] {
            assert_eq!(run(raw), "console err arg\r\n");
        }
        let reboot = f.load();
        let reboot_router = Router::from_boot(reboot.saved());
        assert_eq!(reboot_router.policy().0, [3, 3, 5]);
        // Entire longest-generation config reply, without a fake Flash state.
        let g = Fixture::new();
        encode(
            Record {
                generation: u32::MAX,
                policy: Policy::DEFAULT,
            },
            &mut g.regs.borrow_mut().pages[0],
        )
        .unwrap();
        let mut gs = g.load();
        let response = management::test_execute(
            management::Command::Config,
            &router,
            [0; 6],
            &build,
            &mut gs,
        );
        assert!(response.bytes().len() <= 3 * crate::management::RESPONSE_BYTES);
        assert!(response.bytes().ends_with(b"config show end\r\n"));
        assert!(
            core::str::from_utf8(response.bytes())
                .unwrap()
                .contains("4294967295")
        );
    }
    #[cfg(switching)]
    #[test]
    fn command_errors_never_ack_or_retry_and_the_next_save_scans_without_applying_storage_policy() {
        use crate::{
            management::{self, Build, Command},
            routing::Router,
        };
        let b = Build {
            revision: "test",
            dirty: "1",
            date: "2026-10-29",
            time: "19:00:00",
        };
        for stage in 1..3 {
            let f = Fixture::new();
            let mut s = f.load();
            let router = Router::from_boot(s.saved());
            assert!(router.set_forward(0, 2, false));
            if stage == 1 {
                f.regs.borrow_mut().protection = true;
            }
            if stage == 2 {
                f.regs.borrow_mut().corrupt_verify = true;
            }
            let reply = management::test_execute(Command::Save, &router, [0; 6], &b, &mut s);
            assert_eq!(
                reply.bytes(),
                if stage < 2 {
                    b"config save err protected\r\n".as_slice()
                } else {
                    b"config save err flash\r\n"
                }
            );
            let count = f.program_count();
            if stage < 2 {
                assert_eq!(count, 0);
            }
            if stage != 0 {
                assert!(s.status().needs_rescan);
                f.regs.borrow_mut().protection = false;
                f.regs.borrow_mut().corrupt_verify = false;
                // The next save scans the pages again, then writes what is still unsaved.
                let reply = management::test_execute(Command::Save, &router, [0; 6], &b, &mut s);
                assert!(
                    matches!(
                        reply.bytes(),
                        b"config save ok\r\n" | b"config save unchanged\r\n"
                    ),
                    "{:?}",
                    reply.bytes()
                );
                assert!(!s.status().needs_rescan);
                assert_eq!(router.policy().0, [3, 3, 5]);
            }
        }
    }
    #[test]
    fn boot_read_error_rescans_on_save_then_invalid_inactive_page_can_be_replaced() {
        let f = Fixture::new();
        f.regs.borrow_mut().set(ReadReg::SpiStatus, 0x80);
        let mut s = f.load();
        assert!(s.status().needs_rescan);
        // The save scans first; the T1S bus is still busy, so nothing is written.
        assert_eq!(s.save([2, 1, 1]), Err(Failure::Busy));
        assert_eq!(f.program_count(), 0);
        f.regs.borrow_mut().set(ReadReg::SpiStatus, 0);
        s.rescan([2, 1, 1]).unwrap();
        assert_eq!(f.program_count(), 0);
        assert!(s.save([2, 1, 1]).is_ok());
        let f = Fixture::new();
        {
            let mut io = f.regs.borrow_mut();
            io.pages[0] = image();
            io.pages[0][4] ^= 1;
            io.pages[1] = image();
        }
        let mut s = f.load();
        let old = f.regs.borrow().pages[1];
        assert!(s.save([2, 1, 1]).is_ok());
        assert_eq!(f.program_count(), 64);
        assert_eq!(f.regs.borrow().pages[1], old);
    }
}

#[test]
fn reduced126_commands_have_closed_scope_and_retained_identity() {
    use crate::management::{Build, Parser, test_execute as execute};
    let router = crate::routing::Router::new();
    #[cfg(switching)]
    let before = router.policy();
    let build = Build {
        revision: "0123456789abcdef0123456789abcdef01234567",
        dirty: "1",
        date: "2026-10-30",
        time: "12:00:00",
    };

    let f = runtime_tests::Fixture::new();
    let mut settings = f.load();
    let mut parser = Parser::new();
    let version = format!(
        "system version 2026-10-30 12:00:00 0123456789abcdef0123456789abcdef01234567 dirty=1 firmware={} api={}\r\n",
        crate::settings::format::FIRMWARE,
        crate::management::CONSOLE_API
    );
    for (line, end) in [
        (
            b"!config show\n".as_slice(),
            b"config show end\r\n".as_slice(),
        ),
        #[cfg(switching)]
        (b"!switch status\n", b"switch status end\r\n"),
        #[cfg(not(switching))]
        (b"!bridge status\n", b"bridge status end\r\n"),
        (b"!system mac\n", b"system mac 02:02:02:02:02:02\r\n"),
        (b"!system version\n", version.as_bytes()),
    ] {
        let c = line.iter().filter_map(|b| parser.push(*b)).next().unwrap();
        let out = execute(c, &router, [2; 6], &build, &mut settings);

        assert!(out.bytes().ends_with(end), "{:?}", out.bytes());
    }
    #[cfg(switching)]
    assert_eq!(before, router.policy());
}

// The T1S port takes the SPI bus again right after each transfer; a save already waiting
// for the bus must get it first, or a port that never pauses keeps it waiting.
#[test]
fn a_waiting_save_takes_the_bus_before_the_next_t1s_transfer() {
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = pin!(super::spi_bus_for_t1s());
    let Poll::Ready(transfer) = first.as_mut().poll(&mut cx) else {
        panic!("free bus")
    };
    let mut save = pin!(super::spi_quiet());
    assert!(
        save.as_mut().poll(&mut cx).is_pending(),
        "a transfer is in flight"
    );
    drop(transfer);
    let mut next = pin!(super::spi_bus_for_t1s());
    assert!(
        next.as_mut().poll(&mut cx).is_pending(),
        "the save goes first"
    );
    assert!(save.as_mut().poll(&mut cx).is_ready());
    assert!(next.as_mut().poll(&mut cx).is_ready());
}

#[test]
fn a_cancelled_save_does_not_hold_the_t1s_port_back() {
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    let mut cx = Context::from_waker(Waker::noop());
    let mut first = pin!(super::spi_bus_for_t1s());
    let Poll::Ready(transfer) = first.as_mut().poll(&mut cx) else {
        panic!("free bus")
    };
    let mut save = Box::pin(super::spi_quiet());
    assert!(save.as_mut().poll(&mut cx).is_pending());
    drop(save);
    drop(transfer);
    assert!(pin!(super::spi_bus_for_t1s()).poll(&mut cx).is_ready());
}

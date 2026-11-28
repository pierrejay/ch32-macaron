//! The NCN26010 counters that tell a user whether the T1S segment is healthy, added up here.
//! The chip clears each one when it is read and otherwise stops it at its maximum, so the
//! console reads them on request and keeps the totals. Only the T1S owner calls `sample`.
use crate::{
    ncn_init::Port,
    plca::{Failure, Kind},
};
use core::cell::Cell;

/// (MMS, address, largest value), in the order of `NAMES`.
const REGISTERS: [(u8, u16, u32); 4] = [
    (1, 0x004e, 0x3ff),  // STFCSERRS: received frames dropped for a bad FCS.
    (2, 0x08f6, 0xffff), // T1SPCSPHYCOL: physical collisions, none expected with PLCA.
    (2, 0x08f5, 0xffff), // T1SPCSRMTJAB: another node transmitted too long.
    (1, 0x0051, 0x3ff),  // STRXOVERFLOW: frames lost because this board read too slowly.
];
pub(crate) const NAMES: [&str; 4] = ["fcs-errors", "collisions", "jabbers", "rx-overflows"];

pub(crate) struct Totals {
    totals: [Cell<u32>; 4],
    /// One bit per counter whose total may miss events, so is a minimum: it was found at its
    /// maximum, a read that cleared it failed, or the chip was reset before it was read.
    at_least: Cell<u8>,
}
impl Totals {
    pub const fn new() -> Self {
        Self {
            totals: [const { Cell::new(0) }; 4],
            at_least: Cell::new(0),
        }
    }
    pub fn get(&self) -> [u32; 4] {
        core::array::from_fn(|i| self.totals[i].get())
    }
    pub fn at_least(&self) -> [bool; 4] {
        core::array::from_fn(|i| self.at_least.get() & (1 << i) != 0)
    }
    /// Once the console `reset` has cleared the chip's counters.
    pub fn clear(&self) {
        for total in &self.totals {
            total.set(0);
        }
        self.at_least.set(0);
    }
    /// The T1S port stopped: its recovery resets the chip, which drops what was not read.
    pub fn chip_reset(&self) {
        self.at_least.set(0b1111);
    }
    fn missed(&self, i: usize) {
        self.at_least.set(self.at_least.get() | 1 << i);
    }
    /// Adds a value read from counter `i`; false if the register cannot hold it.
    fn add(&self, i: usize, value: u32) -> bool {
        let max = REGISTERS[i].2;
        if value > max {
            self.missed(i);
            return false;
        }
        let (total, overflow) = self.totals[i].get().overflowing_add(value);
        self.totals[i].set(if overflow { u32::MAX } else { total });
        if value == max || overflow {
            self.missed(i);
        }
        true
    }
    /// A clearing read made by the console `reset`: kept, in case that reset does not finish.
    pub fn absorb(&self, map: u8, register: u16, value: u32) {
        if let Some(i) = REGISTERS.iter().position(|r| (r.0, r.1) == (map, register)) {
            self.add(i, value);
        }
    }
    /// Reads each counter once and adds it. A read clears the counter even when its reply is
    /// lost, so a failure ends the sample there and the register is not read again.
    pub async fn sample<P: Port>(&self, p: &mut P) -> Result<(), Failure> {
        for (i, &(map, register, _)) in REGISTERS.iter().enumerate() {
            let Ok(value) = p.read(map, register) else {
                self.missed(i);
                return Err(Failure {
                    kind: Kind::Io,
                    partial: true,
                    register,
                });
            };
            if !self.add(i, value) {
                // Bits the register does not have: reported, without stopping the link.
                return Err(Failure {
                    kind: Kind::Readback,
                    partial: false,
                    register,
                });
            }
            embassy_futures::yield_now().await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::task::{Context, Poll, Waker};
    use std::vec::Vec;

    struct Chip {
        reads: Vec<(u8, u16)>,
        value: fn(u16) -> u32,
        broken: Option<u16>,
    }
    impl Port for Chip {
        type Error = ();
        fn read(&mut self, map: u8, address: u16) -> Result<u32, ()> {
            self.reads.push((map, address));
            if self.broken == Some(address) {
                return Err(());
            }
            Ok((self.value)(address))
        }
        fn write(&mut self, _: u8, _: u16, _: u32) -> Result<(), ()> {
            unreachable!("counters are only read")
        }
        fn transient_reply(_: &()) -> bool {
            false
        }
        async fn delay(&mut self, _: u64) {}
        fn now_ms(&self) -> u64 {
            0
        }
        fn reset(&mut self, _: bool) {}
        fn reset_low(&self) -> bool {
            false
        }
    }
    fn chip(value: fn(u16) -> u32, broken: Option<u16>) -> Chip {
        Chip {
            reads: Vec::new(),
            value,
            broken,
        }
    }
    // The sample yields after each register, so a task waiting on the executor runs between.
    fn run<T>(f: impl core::future::Future<Output = T>) -> T {
        let mut f = std::pin::pin!(f);
        loop {
            if let Poll::Ready(v) = f.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
                return v;
            }
        }
    }
    fn counts(address: u16) -> u32 {
        match address {
            0x004e => 3,
            0x08f6 => 2,
            0x08f5 => 1,
            0x0051 => 0x3ff,
            _ => unreachable!(),
        }
    }

    #[test]
    fn each_sample_reads_the_four_counters_once_and_adds_them() {
        let totals = Totals::new();
        let mut p = chip(counts, None);
        assert_eq!(run(totals.sample(&mut p)), Ok(()));
        assert_eq!(run(totals.sample(&mut p)), Ok(()));
        assert_eq!(totals.get(), [6, 4, 2, 0x7fe]);
        assert_eq!(totals.at_least(), [false, false, false, true]);
        let once = [(1, 0x004e), (2, 0x08f6), (2, 0x08f5), (1, 0x0051)];
        assert_eq!(p.reads, [once, once].concat());
        totals.clear();
        assert_eq!((totals.get(), totals.at_least()), ([0; 4], [false; 4]));
    }

    #[test]
    fn a_failed_read_ends_the_sample_there_and_keeps_what_was_read() {
        let totals = Totals::new();
        let mut p = chip(counts, Some(0x08f6));
        let error = run(totals.sample(&mut p)).unwrap_err();
        assert_eq!(
            (error.kind, error.partial, error.register),
            (Kind::Io, true, 0x08f6)
        );
        assert!(error.stops_owner());
        assert_eq!(totals.get(), [3, 0, 0, 0]);
        // The failed read cleared the chip's collisions: that total may miss some.
        assert_eq!(totals.at_least(), [false, true, false, false]);
        assert_eq!(p.reads, [(1, 0x004e), (2, 0x08f6)]);
    }

    #[test]
    fn a_value_wider_than_its_counter_is_reported_without_stopping_the_link() {
        let totals = Totals::new();
        let mut p = chip(|address| if address == 0x004e { 0x400 } else { 0 }, None);
        let error = run(totals.sample(&mut p)).unwrap_err();
        assert_eq!((error.kind, error.register), (Kind::Readback, 0x004e));
        assert!(!error.stops_owner());
        assert_eq!(totals.get(), [0; 4]);
        assert_eq!(totals.at_least(), [true, false, false, false]);
    }

    #[test]
    fn a_reset_keeps_what_it_clears_and_a_chip_reset_marks_every_total() {
        let totals = Totals::new();
        totals.absorb(2, 0x08f6, 7);
        totals.absorb(1, 0x0043, 9); // a counter the user is not shown
        assert_eq!(totals.get(), [0, 7, 0, 0]);
        assert_eq!(totals.at_least(), [false; 4]);
        totals.chip_reset();
        assert_eq!(totals.at_least(), [true; 4]);
    }
}

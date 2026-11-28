//! NCN26010 bring-up with bounded waits, written against `Port` so native tests can inject faults.
use crate::tc6_control::is_ncn26010;

pub(crate) trait Port {
    type Error;
    fn read(&mut self, map: u8, address: u16) -> Result<u32, Self::Error>;
    fn write(&mut self, map: u8, address: u16, value: u32) -> Result<(), Self::Error>;
    fn transient_reply(error: &Self::Error) -> bool;
    async fn delay(&mut self, ms: u64);
    fn now_ms(&self) -> u64;
    fn reset(&mut self, asserted: bool);
    fn reset_low(&self) -> bool;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Io(E),
    WrongId(u32),
    IdentityTimeout,
    ReadyTimeout,
    ResetLine,
    Readback {
        map: u8,
        address: u16,
        expected: u32,
        actual: u32,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Report {
    pub phy: u32,
    pub tweak: u32,
    pub dio: u32,
    pub status_at_reset: u32,
    pub buffer_status: u32,
    pub startup_replies: u32,
    pub reset_samples: u8,
}

async fn identity<P: Port>(port: &mut P, retries: &mut u32) -> Result<u32, Error<P::Error>> {
    let start = port.now_ms();
    while port.now_ms() - start < 1000 {
        match port.read(0, 1) {
            Ok(id) if is_ncn26010(id) => return Ok(id),
            Ok(id) => return Err(Error::WrongId(id)),
            Err(error) if P::transient_reply(&error) => *retries += 1,
            Err(error) => return Err(Error::Io(error)),
        }
        // Early invalid control replies do not trigger another reset pulse.
        port.delay(20).await;
    }
    Err(Error::IdentityTimeout)
}

fn checked_write<P: Port>(
    port: &mut P,
    map: u8,
    address: u16,
    value: u32,
    mask: u32,
) -> Result<(), Error<P::Error>> {
    port.write(map, address, value).map_err(Error::Io)?;
    let actual = port.read(map, address).map_err(Error::Io)?;
    if actual & mask != value & mask {
        return Err(Error::Readback {
            map,
            address,
            expected: value,
            actual,
        });
    }
    Ok(())
}

/// Brings the PHY up with PLCA disabled.
#[cfg(test)]
pub(crate) fn initialize<P: Port>(
    port: &mut P,
) -> impl core::future::Future<Output = Result<Report, Error<P::Error>>> {
    initialize_with(port, &DEFAULT_PLCA)
}

/// Brings the PHY up with the given PLCA registers written before SYNC. The PHY is reset
/// before anything else is read or written: whatever state it was left in (a warm MCU
/// restart, a transfer cut short), it then starts from its defaults. PHYTWEAK and DIO0 are
/// read after the reset and written back; DIO1 drives the board's active-low RX LED
/// (function 7, slow slew, no pull).
pub(crate) fn initialize_with<P: Port>(
    port: &mut P,
    plca: &[u32; 5],
) -> impl core::future::Future<Output = Result<Report, Error<P::Error>>> {
    configure(port, None, plca)
}

pub(crate) const PLCA_REGISTERS: [u16; 5] = [0xca01, 0xca04, 0xca05, 0xca02, 0xca01];
#[cfg(test)]
pub(crate) const DEFAULT_PLCA: [u32; 5] = [0, 24, 128, 0x08ff, 0];

/// Reapplies the board options read by the last successful bring-up instead of reading them
/// again from a PHY that may be failing.
pub(crate) fn reinitialize<P: Port>(
    port: &mut P,
    previous: &Report,
    plca: &[u32; 5],
) -> impl core::future::Future<Output = Result<Report, Error<P::Error>>> {
    configure(port, Some((previous.tweak, previous.dio)), plca)
}

/// `board`: PHYTWEAK and DIO to write back, or None to read them once the reset is over.
async fn configure<P: Port>(
    port: &mut P,
    board: Option<(u32, u32)>,
    plca: &[u32; 5],
) -> Result<Report, Error<P::Error>> {
    let mut retries = 0;
    port.reset(true);
    port.delay(2).await;
    // Sampled at the end of the pulse, not right after the write: the pin needs time to fall.
    let mut reset_samples = u8::from(port.reset_low());
    port.reset(false);
    port.delay(100).await;
    if port.reset_low() {
        return Err(Error::ResetLine);
    }
    reset_samples |= 2;
    let phy = identity(port, &mut retries).await?;
    let start = port.now_ms();
    let status = loop {
        if port.now_ms() - start >= 100 {
            return Err(Error::ReadyTimeout);
        }
        let status = port.read(0, 8).map_err(Error::Io)?;
        if status & (1 << 6) != 0 {
            break status;
        }
        port.delay(5).await;
    };
    // W1C exactly the status just read, never flags seen earlier.
    port.write(0, 8, status).map_err(Error::Io)?;
    let (tweak, dio) = match board {
        Some(board) => board,
        None => (
            port.read(12, 0x1001).map_err(Error::Io)?,
            (port.read(12, 0x0012).map_err(Error::Io)? & 0xff) | 0x8e00,
        ),
    };
    for (map, address, value, mask) in [
        (0, 0x000c, 0x1fa0, 0x1fff),
        (1, 0x0000, 0x0103, 0x003f_0103),
        (12, 0x1001, tweak, 0xffff),
        (0, 0xff00, 0x1000, 0xd000),
        (12, 0x0012, dio, 0xffff),
    ] {
        checked_write(port, map, address, value, mask)?;
    }
    // Disable first, then identity/timers. SYNC is the final configuration write.
    for (&address, &value) in PLCA_REGISTERS
        .iter()
        .zip(plca)
        .take(if plca[4] == 0 { 4 } else { 5 })
    {
        checked_write(port, 4, address, value, 0xffff)?;
    }
    // FTSS bit6 is read-only. All other defined profile bits must match.
    checked_write(port, 0, 4, 0x8c06, 0xffbf)?;
    let buffer_status = port.read(0, 0x000b).map_err(Error::Io)?;
    Ok(Report {
        phy,
        tweak,
        dio,
        status_at_reset: status,
        buffer_status,
        startup_replies: retries,
        reset_samples,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    #[derive(Debug, PartialEq, Eq)]
    enum Fault {
        Reply,
        Dma,
    }
    struct Model {
        registers: BTreeMap<(u8, u16), u32>,
        writes: Vec<(u8, u16, u32)>,
        now: u64,
        asserted: bool,
        pulses: usize,
        early: usize,
        dma_fault: bool,
        ready: bool,
        corrupt: Option<(u8, u16)>,
    }
    impl Model {
        fn new() -> Self {
            Self {
                // PHYTWEAK and DIO as a previous run left them: the reset restores 0x2ca0 and
                // 0x8860, which bring-up must read and write back.
                registers: [
                    ((0, 1), 0xbc0189a1),
                    ((12, 0x1001), 0x1111),
                    ((12, 0x12), 0x00ff),
                    ((0, 0xb), 0x1f00),
                ]
                .into(),
                writes: vec![],
                now: 0,
                asserted: false,
                pulses: 0,
                early: 0,
                dma_fault: false,
                ready: true,
                corrupt: None,
            }
        }
    }
    impl Port for Model {
        type Error = Fault;
        fn read(&mut self, map: u8, address: u16) -> Result<u32, Fault> {
            if self.dma_fault {
                return Err(Fault::Dma);
            }
            if (map, address) == (0, 1) && self.pulses > 0 && self.early != 0 {
                self.early -= 1;
                return Err(Fault::Reply);
            }
            if (map, address) == (0, 8) {
                return Ok(if self.ready { 0x40 } else { 0 });
            }
            let value = *self.registers.get(&(map, address)).unwrap_or(&0);
            Ok(if self.corrupt == Some((map, address)) {
                value ^ 1
            } else {
                value
            })
        }
        fn write(&mut self, map: u8, address: u16, value: u32) -> Result<(), Fault> {
            self.writes.push((map, address, value));
            self.registers.insert((map, address), value);
            Ok(())
        }
        fn transient_reply(error: &Fault) -> bool {
            *error == Fault::Reply
        }
        async fn delay(&mut self, ms: u64) {
            self.now += ms;
        }
        fn now_ms(&self) -> u64 {
            self.now
        }
        fn reset(&mut self, asserted: bool) {
            self.asserted = asserted;
            if asserted {
                self.pulses += 1;
                self.registers.insert((12, 0x1001), 0x2ca0);
                self.registers.insert((12, 0x12), 0x8860);
            }
        }
        fn reset_low(&self) -> bool {
            self.asserted
        }
    }
    fn run<T>(future: impl core::future::Future<Output = T>) -> T {
        use core::task::{Context, Poll, Waker};
        match std::pin::pin!(future)
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("model must not block"),
        }
    }
    #[test]
    fn recovery_resets_same_owner_and_restores_retained_board_and_volatile_plca_before_sync() {
        let mut p = Model::new();
        let address = &p as *const _;
        let report = run(initialize(&mut p)).unwrap();
        p.registers.insert((12, 0x1001), 0);
        p.registers.insert((12, 0x12), 0);
        let wanted = [0, 24, 128, 0x0301, 0x8000];
        p.writes.clear();
        let recovered = run(reinitialize(&mut p, &report, &wanted)).unwrap();
        assert_eq!(&p as *const _, address);
        assert_eq!(p.pulses, 2);
        assert!(!p.asserted);
        assert_eq!((recovered.tweak, recovered.dio), (report.tweak, report.dio));
        assert_eq!(p.registers[&(4, 0xca02)], 0x0301);
        assert_eq!(p.registers[&(4, 0xca01)], 0x8000);
        assert_eq!(p.writes.last(), Some(&(0, 4, 0x8c06)));
        p.dma_fault = true;
        assert!(matches!(
            run(reinitialize(&mut p, &report, &wanted)),
            Err(Error::Io(Fault::Dma))
        ));
        assert!(!p.asserted);
        p.dma_fault = false;
        assert!(run(reinitialize(&mut p, &report, &wanted)).is_ok());
        assert_eq!(&p as *const _, address);
    }
    #[test]
    fn exact_reference_sequence_retains_clock_and_strap_options_and_sync_is_last() {
        let mut p = Model::new();
        let result = run(initialize(&mut p)).unwrap();
        assert_eq!(
            p.writes,
            vec![
                (0, 8, 0x40),
                (0, 0xc, 0x1fa0),
                (1, 0, 0x103),
                (12, 0x1001, 0x2ca0),
                (0, 0xff00, 0x1000),
                (12, 0x12, 0x8e60),
                (4, 0xca01, 0),
                (4, 0xca04, 24),
                (4, 0xca05, 128),
                (4, 0xca02, 0x8ff),
                (0, 4, 0x8c06)
            ]
        );
        assert_eq!(p.pulses, 1);
        assert_eq!(p.now, 102);
        assert!(!p.asserted);
        assert_eq!(result.phy, 0xbc0189a1);
        assert_eq!(result.tweak, 0x2ca0);
        assert_eq!(result.dio, 0x8e60);
        assert_eq!(result.status_at_reset, 0x40);
        assert_eq!(result.buffer_status, 0x1f00);
        assert_eq!(result.reset_samples, 3);
    }
    #[test]
    fn early_replies_are_bounded_without_restarting_reset_interval() {
        let mut p = Model::new();
        p.early = 3;
        assert_eq!(run(initialize(&mut p)).unwrap().startup_replies, 3);
        assert_eq!(p.pulses, 1);
        assert_eq!(p.now, 162);
        let mut p = Model::new();
        p.early = usize::MAX;
        assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::IdentityTimeout);
        assert_eq!(p.pulses, 1);
        assert_eq!(p.now, 1102);
        assert!(p.writes.is_empty());
    }
    #[test]
    fn silent_chip_expires_each_identity_step_and_can_be_retried_without_a_global_timeout() {
        let mut p = Model::new();
        let report = run(initialize(&mut p)).unwrap();
        p.early = usize::MAX;
        for attempt in 1..=2 {
            let start = p.now;
            assert_eq!(
                run(reinitialize(&mut p, &report, &DEFAULT_PLCA)).unwrap_err(),
                Error::IdentityTimeout
            );
            assert_eq!(p.now - start, 1102);
            assert_eq!(p.pulses, 1 + attempt);
            assert!(!p.asserted);
            run(p.delay(100));
            assert_eq!(p.now - start, 1202);
        }
        p.early = 0;
        assert!(run(reinitialize(&mut p, &report, &DEFAULT_PLCA)).is_ok());
        assert_eq!(p.pulses, 4);
    }
    #[test]
    fn failed_readiness_or_config_stops_before_sync_without_retry() {
        let mut p = Model::new();
        p.ready = false;
        assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::ReadyTimeout);
        assert_eq!(p.now, 202);
        assert!(p.writes.is_empty());
        assert_eq!(p.pulses, 1);
        let mut p = Model::new();
        p.corrupt = Some((0, 0xc));
        assert!(matches!(
            run(initialize(&mut p)),
            Err(Error::Readback { .. })
        ));
        assert_eq!(p.writes, vec![(0, 8, 0x40), (0, 0xc, 0x1fa0)]);
        assert_eq!(p.pulses, 1);
    }
    #[test]
    fn the_reset_comes_first_and_a_wrong_part_or_transport_failure_is_never_written() {
        let mut p = Model::new();
        p.registers.insert((0, 1), 0);
        assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::WrongId(0));
        assert_eq!(p.pulses, 1);
        assert!(!p.asserted);
        assert!(p.writes.is_empty());
        let mut p = Model::new();
        p.dma_fault = true;
        assert_eq!(run(initialize(&mut p)).unwrap_err(), Error::Io(Fault::Dma));
        assert_eq!(p.pulses, 1);
        assert!(!p.asserted);
        assert!(p.writes.is_empty());
    }
}

//! Software IEEE 802.3 Clause 22 MDIO frames. MDIO high means the open-drain line is
//! released, as for the read turnaround's Z bit, which gets no clock of its own.
pub trait Io {
    fn data(&mut self, released: bool);
    fn clock(&mut self, high: bool);
    fn sense(&mut self) -> bool;
    fn half_bit(&mut self);
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Address,
    NoTurnaround(u16),
}

fn send_bit(io: &mut impl Io, bit: bool) {
    io.data(bit);
    io.half_bit();
    io.clock(true);
    io.half_bit();
    io.clock(false);
}
fn read_bit(io: &mut impl Io) -> bool {
    io.half_bit();
    io.clock(true);
    io.half_bit();
    io.clock(false);
    io.sense()
}
fn send_num(io: &mut impl Io, value: u32, count: u8) {
    for bit in (0..count).rev() {
        send_bit(io, value & (1 << bit) != 0);
    }
}
fn command(io: &mut impl Io, phy: u8, reg: u8, write: bool) -> Result<(), Error> {
    if phy > 31 || reg > 31 {
        return Err(Error::Address);
    }
    send_num(io, u32::MAX, 32);
    send_num(
        io,
        (if write { 0b0101 } else { 0b0110 }) << 10 | ((phy as u32) << 5) | reg as u32,
        14,
    );
    Ok(())
}

pub fn read(io: &mut impl Io, phy: u8, reg: u8) -> Result<u16, Error> {
    command(io, phy, reg, false)?;
    io.data(true); // Z unclocked, then one clocked TA bit driven by the PHY, as Linux mdio-bitbang.
    let ta_high = read_bit(io);
    let mut value = 0;
    for _ in 0..16 {
        value = (value << 1) | read_bit(io) as u16;
    }
    read_bit(io); // idle clock, even on a missing turnaround
    io.data(true);
    if ta_high {
        Err(Error::NoTurnaround(value))
    } else {
        Ok(value)
    }
}

struct Released<'a, I: Io>(&'a mut I);
impl<I: Io> Drop for Released<'_, I> {
    fn drop(&mut self) {
        self.0.data(true);
    }
}
// The same 64-clock read, yielding every 8 bits so the MAC owner keeps serving frames.
pub async fn read_cooperative(io: &mut impl Io, phy: u8, reg: u8) -> Result<u16, Error> {
    if phy > 31 || reg > 31 {
        return Err(Error::Address);
    }
    // Every suspend point follows a whole bit, with MDC low. A cancelled read
    // releases MDIO with no extra clock.
    let bus = Released(io);
    let header = (0b0110 << 10) | ((phy as u32) << 5) | reg as u32;
    let mut value = 0u16;
    let mut ta_high = false;
    for bit in 0..64 {
        if bit < 32 {
            send_bit(bus.0, true);
        } else if bit < 46 {
            send_bit(bus.0, header & (1 << (45 - bit)) != 0);
        } else {
            if bit == 46 {
                bus.0.data(true);
            }
            let high = read_bit(bus.0);
            if bit == 46 {
                ta_high = high;
            } else if bit < 63 {
                value = (value << 1) | high as u16;
            }
            // bit63 is the same final idle clock, including on TA failure.
        }
        if bit & 7 == 7 {
            embassy_futures::yield_now().await;
        }
    }
    if ta_high {
        Err(Error::NoTurnaround(value))
    } else {
        Ok(value)
    }
}

pub async fn write_cooperative(
    io: &mut impl Io,
    phy: u8,
    reg: u8,
    value: u16,
) -> Result<(), Error> {
    if phy > 31 || reg > 31 {
        return Err(Error::Address);
    }
    let bus = Released(io);
    let header = (0b0101 << 10) | ((phy as u32) << 5) | reg as u32;
    for bit in 0..64 {
        let high = if bit < 32 {
            true
        } else if bit < 46 {
            header & (1 << (45 - bit)) != 0
        } else if bit < 48 {
            bit == 46
        } else {
            value & (1 << (63 - bit)) != 0
        };
        send_bit(bus.0, high);
        if bit & 7 == 7 {
            embassy_futures::yield_now().await;
        }
    }
    Ok(())
}

pub fn write(io: &mut impl Io, phy: u8, reg: u8, value: u16) -> Result<(), Error> {
    command(io, phy, reg, true)?;
    send_num(io, 0b10, 2);
    send_num(io, value as u32, 16);
    io.data(true);
    Ok(())
}

pub fn is_dp83td510e(id1: u16, id2: u16) -> bool {
    id1 == 0x2000 && id2 & 0xffe0 == 0x0180
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    #[derive(Default)]
    struct Model {
        clock: bool,
        released: bool,
        edges: Vec<bool>,
        input: VecDeque<bool>,
        delays: usize,
        samples: usize,
        writes: usize,
    }
    impl Io for Model {
        fn data(&mut self, value: bool) {
            self.writes += 1;
            assert!(!self.clock);
            self.released = value;
        }
        fn clock(&mut self, value: bool) {
            assert_ne!(self.clock, value);
            self.clock = value;
            if value {
                self.edges.push(self.released);
            }
        }
        fn sense(&mut self) -> bool {
            assert!(!self.clock && self.released);
            self.samples += 1;
            self.input.pop_front().expect("unexpected read clock")
        }
        fn half_bit(&mut self) {
            self.delays += 1;
        }
    }
    fn model(value: u16, ta: bool) -> Model {
        let mut input = VecDeque::from([ta]);
        input.extend((0..16).rev().map(|n| value & (1 << n) != 0));
        input.push_back(true);
        Model {
            input,
            ..Default::default()
        }
    }
    fn bits(value: u32, count: usize) -> Vec<bool> {
        (0..count).rev().map(|n| value & (1 << n) != 0).collect()
    }
    #[test]
    fn exact_reference_read_header_turnaround_data_and_idle_are_64_clocks() {
        for (phy, reg, value) in [
            (0, 2, 0x2000),
            (0, 3, 0x0181),
            (31, 31, 0xa55a),
            (7, 19, 0xffff),
        ] {
            let mut io = model(value, false);
            assert_eq!(read(&mut io, phy, reg), Ok(value));
            let mut expected = vec![true; 32];
            expected.extend(bits(0b0110 << 10 | (phy as u32) << 5 | reg as u32, 14));
            expected.extend([true; 18]);
            assert_eq!(io.edges, expected);
            assert_eq!(io.delays, 128);
            assert_eq!(io.samples, 18);
            assert!(io.input.is_empty() && io.released && !io.clock);
        }
    }
    #[test]
    fn missing_phy_still_drains_bounded_reply_and_releases_bus() {
        let mut io = model(0xffff, true);
        assert_eq!(read(&mut io, 0, 2), Err(Error::NoTurnaround(0xffff)));
        assert_eq!(io.edges.len(), 64);
        assert_eq!(io.samples, 18);
        assert!(io.released && !io.clock);
    }
    #[test]
    fn exact_write_vector_never_samples_or_drives_high_push_pull() {
        let mut io = Model::default();
        assert_eq!(write(&mut io, 0, 0, 0x8000), Ok(()));
        let mut expected = vec![true; 32];
        expected.extend(bits(0b0101 << 10, 14));
        expected.extend([true, false]);
        expected.extend(bits(0x8000, 16));
        assert_eq!(io.edges, expected);
        assert_eq!(io.samples, 0);
        assert_eq!(io.delays, 128);
        assert!(io.released && !io.clock);
    }
    #[test]
    fn invalid_address_emits_no_clock_or_data_transition() {
        for (phy, reg) in [(32, 0), (0, 32), (255, 255)] {
            let mut io = Model::default();
            assert_eq!(read(&mut io, phy, reg), Err(Error::Address));
            assert_eq!(write(&mut io, phy, reg, 0), Err(Error::Address));
            assert!(io.edges.is_empty());
            assert_eq!(io.delays, 0);
            assert!(!io.released);
        }
    }
    #[test]
    fn identity_accepts_only_expected_oui_model_and_all_revision_bits() {
        for revision in 0..32 {
            assert!(is_dp83td510e(0x2000, 0x0180 | revision));
        }
        for (a, b) in [
            (0, 0x180),
            (0xffff, 0x180),
            (0x2000, 0x17f),
            (0x2000, 0x1a0),
        ] {
            assert!(!is_dp83td510e(a, b));
        }
    }
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    use std::{cell::Cell, rc::Rc};
    struct Spy {
        model: Model,
        clocks: Rc<Cell<usize>>,
        low: Rc<Cell<bool>>,
        released: Rc<Cell<bool>>,
    }
    impl Io for Spy {
        fn data(&mut self, b: bool) {
            self.model.data(b);
            self.released.set(b);
        }
        fn clock(&mut self, b: bool) {
            self.model.clock(b);
            self.low.set(!b);
            if b {
                self.clocks.set(self.clocks.get() + 1);
            }
        }
        fn sense(&mut self) -> bool {
            self.model.sense()
        }
        fn half_bit(&mut self) {
            self.model.half_bit();
        }
    }
    fn spy(value: u16, ta: bool) -> Spy {
        Spy {
            model: model(value, ta),
            clocks: Rc::new(Cell::new(0)),
            low: Rc::new(Cell::new(true)),
            released: Rc::new(Cell::new(false)),
        }
    }
    fn cooperative(io: &mut Spy, phy: u8, reg: u8) -> Result<u16, Error> {
        let clocks = io.clocks.clone();
        let low = io.low.clone();
        let mut f = pin!(read_cooperative(io, phy, reg));
        let mut cx = Context::from_waker(Waker::noop());
        for n in 1..=8 {
            assert!(f.as_mut().poll(&mut cx).is_pending());
            assert_eq!(clocks.get(), n * 8);
            assert!(low.get());
        }
        let Poll::Ready(v) = f.as_mut().poll(&mut cx) else {
            panic!("finite read did not return")
        };
        v
    }
    #[test]
    fn mdio_coop_all_addresses_preserve_exact_sync_edges_delays_and_samples() {
        for phy in 0..32 {
            for reg in 0..32 {
                for value in [0, 1, 0xa55a, u16::MAX] {
                    let mut old = model(value, false);
                    assert_eq!(read(&mut old, phy, reg), Ok(value));
                    let mut io = spy(value, false);
                    assert_eq!(cooperative(&mut io, phy, reg), Ok(value));
                    assert_eq!(io.model.edges, old.edges);
                    assert_eq!((io.model.delays, io.model.samples), (128, 18));
                    assert!(io.model.input.is_empty());
                    assert!(io.low.get() && io.released.get());
                }
            }
        }
    }
    #[test]
    fn mdio_coop_bit_positions_and_boundaries_preserve_data_without_ta_or_idle_leak() {
        let values = [0, u16::MAX, 0xa55a, 0x5aa5]
            .into_iter()
            .chain((0..16).flat_map(|bit| [1u16 << bit, !(1u16 << bit)]));
        for value in values {
            let mut io = spy(value, false);
            assert_eq!(cooperative(&mut io, 0, 16), Ok(value));
            assert_eq!(io.model.samples, 18);
        }
    }
    #[test]
    fn mdio_coop_cancel_at_every_suspend_releases_low_without_extra_clock_or_retry() {
        for cut in 0..=8 {
            let mut io = spy(0xa55a, false);
            let clocks = io.clocks.clone();
            let low = io.low.clone();
            {
                let mut f = pin!(read_cooperative(&mut io, 0, 16));
                let mut cx = Context::from_waker(Waker::noop());
                for _ in 0..cut {
                    assert!(f.as_mut().poll(&mut cx).is_pending());
                    assert!(low.get());
                }
            }
            assert_eq!(clocks.get(), cut * 8);
            assert!(io.low.get());
            if cut > 0 {
                assert!(io.released.get());
            } else {
                assert!(!io.released.get());
            }
        }
    }
    #[test]
    fn mdio_coop_missing_turnaround_still_drains_exact_reply_and_idle_once() {
        for value in [0, 1, 0xa55a, u16::MAX] {
            let mut io = spy(value, true);
            assert_eq!(
                cooperative(&mut io, 31, 31),
                Err(Error::NoTurnaround(value))
            );
            assert_eq!((io.model.delays, io.model.samples), (128, 18));
            assert!(io.model.input.is_empty() && io.released.get() && io.low.get());
        }
    }
    #[test]
    fn mdio_coop_invalid_address_returns_without_first_io_or_yield() {
        for (phy, reg) in [(32, 0), (0, 32), (255, 255)] {
            let mut io = spy(0, false);
            {
                let mut f = pin!(read_cooperative(&mut io, phy, reg));
                assert_eq!(
                    f.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                    Poll::Ready(Err(Error::Address))
                );
            }
            assert_eq!(
                (io.clocks.get(), io.model.delays, io.model.samples),
                (0, 0, 0)
            );
            assert!(!io.released.get());
        }
    }
    #[test]
    fn mdio_coop_self_wakes_exactly_eight_times_and_returns_on_ninth_poll() {
        use std::{
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
            task::Wake,
        };
        struct Wakes(AtomicUsize);
        impl Wake for Wakes {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let count = Arc::new(Wakes(AtomicUsize::new(0)));
        let w = Waker::from(count.clone());
        let mut cx = Context::from_waker(&w);
        let mut io = spy(1, false);
        {
            let mut f = pin!(read_cooperative(&mut io, 0, 16));
            for n in 1..=8 {
                assert!(f.as_mut().poll(&mut cx).is_pending());
                assert_eq!(count.0.load(Ordering::Relaxed), n);
            }
            assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Ok(1)));
        }
        assert_eq!(io.clocks.get(), 64);
    }
    #[test]
    fn mdio_coop_real_join_allows_ready_engine_progress_before_link_read_finishes() {
        use crate::{
            tc6_frames::Engine,
            tc6_wire::{CHUNK, odd_parity},
        };
        fn case(coop: bool) -> (usize, usize) {
            let mut io = spy(1, false);
            let clocks = io.clocks.clone();
            let done = Cell::new(false);
            let progress = Cell::new(0);
            let mut engine = Engine::new(31);
            let mut slot = crate::frame_pool::test_pool().allocate_tx().unwrap();
            assert!(slot.append(&[7; 128]));
            assert!(engine.queue_slot(slot).is_none());
            let mut reply = [0; CHUNK];
            reply[64..].copy_from_slice(&odd_parity((1 << 29) | (31 << 1)).to_be_bytes());
            let reader = async {
                let v = if coop {
                    read_cooperative(&mut io, 0, 16).await
                } else {
                    read(&mut io, 0, 16)
                };
                assert_eq!(v, Ok(1));
                done.set(true);
            };
            // A canned SPI reply, only to show the engine progresses while the read is
            // under way; not a device timing model.
            let consumer = async {
                core::future::poll_fn(|_| {
                    if clocks.get() < 8 {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                })
                .await;
                let mut request = [0; crate::tc6_frames::BATCH_BYTES];
                let flight = engine.prepare_flight(&mut request).unwrap();
                let n = flight.chunks();
                assert_eq!(n, 2);
                flight
                    .complete(&vec![reply; n].concat(), 0, || 0, |_| panic!("no RX"))
                    .unwrap();
                if !done.get() {
                    progress.set(progress.get() + n);
                }
            };
            {
                let mut both = pin!(embassy_futures::join::join(reader, consumer));
                let mut cx = Context::from_waker(Waker::noop());
                let mut finished = false;
                for _ in 0..12 {
                    if both.as_mut().poll(&mut cx).is_ready() {
                        finished = true;
                        break;
                    }
                }
                assert!(finished);
            }
            assert_eq!(engine.counters().tx_frames, 1);
            (progress.get(), io.clocks.get())
        }
        assert_eq!(case(false), (0, 64));
        assert_eq!(case(true), (2, 64));
    }
    #[test]
    fn cooperative_write_keeps_the_exact_waveform_and_releases_on_cancellation() {
        for value in [0, 0xa55a, u16::MAX] {
            let mut sync = Model::default();
            write(&mut sync, 0, 14, value).unwrap();
            let mut io = spy(0, false);
            {
                let mut f = pin!(write_cooperative(&mut io, 0, 14, value));
                let mut cx = Context::from_waker(Waker::noop());
                for _ in 0..8 {
                    assert!(f.as_mut().poll(&mut cx).is_pending());
                }
                assert_eq!(f.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
            }
            assert_eq!(io.model.edges, sync.edges);
            assert_eq!(io.model.delays, sync.delays);
            assert!(io.low.get() && io.released.get());
        }
        let mut io = spy(0, false);
        let low = io.low.clone();
        {
            let mut f = pin!(write_cooperative(&mut io, 0, 14, 0x55));
            assert!(
                f.as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                    .is_pending()
            );
        }
        assert!(low.get() && io.released.get());
        assert_eq!(io.clocks.get(), 8);
    }
}

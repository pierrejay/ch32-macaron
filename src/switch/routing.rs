//! The router: the forwarding policy behind one lock, and the adapters each port owner
//! calls. Synchronous, single executor.
//! The same router serves the switch and the two-port bridge: only the forwarding
//! policy behind it differs, and the switch alone has modes and an address table.
#[cfg(not(switching))]
use crate::bridge::{Bridge as Forwarding, Counters};
#[cfg(test)]
use crate::frame::Frame;
pub(crate) use crate::port::Decision;
#[cfg(switching)]
use crate::switch::{Counters, Switch as Forwarding};
use crate::{forward::Queue, port::Port};
use core::cell::RefCell;
use embassy_sync::{
    blocking_mutex::{Mutex, raw::NoopRawMutex},
    channel::TrySendError,
};

pub(crate) struct Router {
    forwarding: Mutex<NoopRawMutex, RefCell<Forwarding>>,
}

const _: () = assert!(core::mem::size_of::<Router>() <= 652);

impl Router {
    pub fn reset_counters(&self) {
        self.forwarding.lock(|c| c.borrow_mut().reset_counters());
    }
    pub fn masks(&self) -> ([u8; 3], [u8; 3]) {
        self.forwarding.lock(|c| c.borrow().masks())
    }
    pub fn persisted_policy(&self) -> crate::settings::Policy {
        let (a, m) = self.masks();
        crate::settings::Policy::from_config(
            crate::settings::format::Config::DEFAULT.with_switch(a, m),
        )
    }
    pub fn counters(&self) -> Counters {
        self.forwarding.lock(|c| c.borrow().counters())
    }
    /// Ports currently up, as bits.
    #[cfg(not(switching))]
    pub fn available(&self) -> u8 {
        self.forwarding.lock(|c| c.borrow().available())
    }
    /// Whether frames from `from` may leave by `to`; an edit can close a path while a
    /// USB copy waits for room.
    pub fn allows(&self, from: Port, to: Port) -> bool {
        self.forwarding.lock(|c| c.borrow().allows(from, to))
    }
    pub const fn new() -> Self {
        Self {
            forwarding: Mutex::new(RefCell::new(Forwarding::new())),
        }
    }
    #[cfg(test)]
    pub fn from_boot(boot: crate::settings::Policy) -> Self {
        let mut router = Self::new();
        router.apply_boot(boot);
        router
    }
    pub fn apply_boot(&mut self, policy: crate::settings::Policy) {
        self.forwarding
            .lock(|c| c.borrow_mut().apply_masks(policy.masks(), policy.mirrors()));
    }

    pub fn link(&self, port: Port, up: bool) {
        self.forwarding
            .lock(|cell| cell.borrow_mut().set_available(port, up));
    }
    pub fn physical_carrier(&self) -> bool {
        self.forwarding.lock(|c| c.borrow().physical_carrier())
    }
    pub fn maintain(&self, current: u32, ready: bool, now: u32) {
        self.forwarding.lock(|cell| {
            let mut switch = cell.borrow_mut();
            switch.usb_session(current, ready);
            switch.tick(now);
        });
    }
    #[cfg(test)]
    pub fn decide(
        &self,
        port: Port,
        frame: &Frame,
        epoch: u32,
        current: u32,
        ready: bool,
        now: u64,
    ) -> u8 {
        self.decide_bytes(port, frame.data(), epoch, current, ready, now)
    }
    pub fn decide_bytes(
        &self,
        port: Port,
        bytes: &[u8],
        epoch: u32,
        current: u32,
        ready: bool,
        now: u64,
    ) -> u8 {
        self.forwarding.lock(|cell| {
            let mut switch = cell.borrow_mut();
            switch.usb_session(current, ready);
            switch.tick(now as u32);
            if epoch & 1 == 0 || epoch != current || !ready {
                return 0;
            }
            switch.decide(port, bytes, now as u32)
        })
    }
    #[cfg(test)]
    pub fn observe_discarded(&self, port: Port, frame: &Frame, now: u64) {
        self.observe_discarded_bytes(port, frame.data(), now)
    }
    // Only the T1S owner sees a frame dropped whole (its header alone).
    #[cfg(any(test, feature = "t1s"))]
    pub fn observe_discarded_bytes(&self, port: Port, bytes: &[u8], now: u64) {
        self.forwarding.lock(|cell| {
            let mut switch = cell.borrow_mut();
            switch.tick(now as u32);
            switch.observe_discarded(port, bytes, now as u32);
        });
    }
    /// Called by the actual USB receive owner before any offer/yield. Filtering
    /// completes before cloning, and one selected destination receives one copy.
    pub fn usb_plan(
        &self,
        bytes: &[u8],
        epoch: u32,
        current: u32,
        ready: bool,
        now: u64,
    ) -> Decision {
        self.forwarding.lock(|cell| {
            let mut switch = cell.borrow_mut();
            switch.usb_session(current, ready);
            switch.tick(now as u32);
            if epoch & 1 == 0 || epoch != current || !ready {
                return Decision::default();
            }
            switch.decide_classified(Port::Usb, bytes, now as u32)
        })
    }
}

#[cfg(switching)]
impl Router {
    pub fn set_forward(&self, source: u8, target: u8, on: bool) -> bool {
        let result = self
            .forwarding
            .lock(|cell| cell.borrow_mut().set_forward(source, target, on));
        result
    }
    pub fn set_mode(&self, mode: crate::switch::Mode) {
        self.forwarding.lock(|c| c.borrow_mut().set_mode(mode));
    }
    pub fn mode(&self) -> Option<crate::switch::Mode> {
        self.forwarding.lock(|c| c.borrow().mode())
    }
    pub fn set_isolate(&self, a: u8, b: u8, on: bool) -> bool {
        let result = self
            .forwarding
            .lock(|c| c.borrow_mut().set_isolate(a, b, on));
        result
    }
    pub fn set_mirror(&self, a: u8, b: u8, on: bool) -> bool {
        let result = self
            .forwarding
            .lock(|c| c.borrow_mut().set_mirror(a, b, on));
        result
    }
    pub fn policy(&self) -> ([u8; 3], u8) {
        self.forwarding.lock(|cell| cell.borrow().policy())
    }
    pub fn fdb_snapshot(&self, now: u32) -> crate::fdb::Snapshot {
        self.forwarding.lock(|cell| cell.borrow().fdb_snapshot(now))
    }
    pub fn snapshot(&self) -> (crate::fdb::Counters, crate::switch::Counters) {
        self.forwarding.lock(|cell| {
            let s = cell.borrow();
            (s.fdb_counters(), s.counters())
        })
    }
}

/// Each physical owner finishes routing before it returns its RX buffer.
/// No route decision or switch borrow survives an await.
pub(crate) trait Upstream {
    /// Decision and all best-effort copies finish before any await.
    #[cfg(feature = "t1s")]
    fn submit_slot(
        &self,
        packet: crate::forward::SlotPacket,
        current: u32,
        _ready: bool,
        now: u64,
    ) -> Result<bool, ()> {
        if !self.resolve_bytes(packet.frame.data(), packet.epoch, current, now) {
            return Ok(false);
        }
        self.try_send_slot(packet).map(|()| true).map_err(|_| ())
    }
    #[cfg(any(test, feature = "mac-port"))]
    fn submit_bytes(
        &self,
        bytes: &[u8],
        epoch: u32,
        current: u32,
        _ready: bool,
        now: u64,
    ) -> Result<bool, ()> {
        if !self.resolve_bytes(bytes, epoch, current, now) {
            return Ok(false);
        }
        if self.is_full() {
            return Err(());
        }
        let Some(mut frame) = self.pool().allocate() else {
            return Err(());
        };
        assert!(frame.append(bytes));
        self.try_send_slot(crate::forward::SlotPacket { epoch, frame })
            .map(|()| true)
            .map_err(|_| ())
    }
    fn pool(&self) -> &'static crate::frame_pool::Pool;
    fn resolve_bytes(&self, bytes: &[u8], epoch: u32, current: u32, now: u64) -> bool;
    #[cfg(any(test, feature = "t1s"))]
    fn observe_discarded_bytes(&self, _bytes: &[u8], _now: u64) {}
    fn try_send_slot(
        &self,
        packet: crate::forward::SlotPacket,
    ) -> Result<(), TrySendError<crate::forward::SlotPacket>>;
    #[cfg(any(test, feature = "mac-port"))]
    fn is_full(&self) -> bool;
    fn link(&self, up: bool);
    /// Whether a physical frame of `length` bytes must wait instead of being offered now
    /// (`now` in ms). Only a bridge waits: it keeps a frame its USB queue refuses, and `cx` is
    /// woken when room appears. The owner gives the frame up at its first wake past
    /// RETENTION_MS (its idle timer or the PHY's cadence). The switch offers every frame at once.
    fn hold(
        &self,
        _cx: &mut core::task::Context<'_>,
        _length: usize,
        _session: &crate::usb_session::Session,
        _now: u64,
    ) -> bool {
        false
    }
    /// The owner stopped on a fault: the frame it kept is left to its recovery.
    fn hold_ended(&self, _now: u64) {}
}
// A plain USB queue as the sink, for the owners' tests.
#[cfg(test)]
impl Upstream for Queue {
    #[cfg(any(test, feature = "mac-port"))]
    fn submit_bytes(
        &self,
        bytes: &[u8],
        epoch: u32,
        _current: u32,
        _ready: bool,
        _now: u64,
    ) -> Result<bool, ()> {
        self.try_send_bytes(bytes, epoch).map(|()| true)
    }
    fn pool(&self) -> &'static crate::frame_pool::Pool {
        Queue::pool(self)
    }
    fn resolve_bytes(&self, _: &[u8], _: u32, _: u32, _: u64) -> bool {
        true
    }
    fn observe_discarded_bytes(&self, _: &[u8], _: u64) {}
    fn try_send_slot(
        &self,
        packet: crate::forward::SlotPacket,
    ) -> Result<(), TrySendError<crate::forward::SlotPacket>> {
        Queue::try_send_slot(self, packet)
    }

    #[cfg(any(test, feature = "mac-port"))]
    fn is_full(&self) -> bool {
        Queue::is_full(self)
    }

    fn link(&self, _: bool) {}
}
pub(crate) struct PhysicalSink<'a> {
    pub router: &'a Router,
    pub queue: &'a Queue,
    pub port: Port,
    pub other: Option<&'a dyn crate::forward::Destination>,
}
impl PhysicalSink<'_> {
    fn plan(&self, bytes: &[u8], epoch: u32, current: u32, ready: bool, now: u64) -> Decision {
        self.router.forwarding.lock(|cell| {
            let mut sw = cell.borrow_mut();
            sw.usb_session(current, ready);

            {
                sw.tick(now as u32);
            }
            let mut plan = { sw.decide_classified(self.port, bytes, now as u32) };
            // A frame may span a USB reconnect. Keep its physical destinations,
            // but never offer its old USB copy to the new host session.
            if epoch == 0 || epoch != current || !ready {
                plan.mask &= !Port::Usb.bit();
                plan.mirror &= !Port::Usb.bit();
            }
            plan
        })
    }
    fn usb_admission(&self, plan: Decision, accepted: bool) {
        if (plan.mask | plan.mirror) & Port::Usb.bit() != 0 {
            self.router
                .forwarding
                .lock(|c| c.borrow_mut().usb_admission(self.port, plan, accepted));
        }
    }
    fn other_id(&self) -> Port {
        if self.port == Port::T1s {
            Port::T1l
        } else {
            Port::T1s
        }
    }
    fn send_physical(&self, bytes: &[u8], flood: bool) -> Result<(), ()> {
        let Some(port) = self.other else {
            return Err(());
        };
        let result = crate::usb_ingress::try_send_bytes(
            port,
            bytes,
            crate::forward::PHYSICAL_EPOCH,
            crate::forward::PHYSICAL_EPOCH,
        );
        port.stats().rejected(result, flood);
        if result == crate::forward::Admission::Accepted {
            Ok(())
        } else {
            Err(())
        }
    }
    fn distribute(&self, bytes: &[u8], epoch: u32, plan: Decision) -> Result<bool, ()> {
        let all = plan.mask | plan.mirror;
        if all == 0 {
            return Ok(false);
        }
        // Both copies finish before the caller releases its input slot or DMA descriptor.
        let other = self.other_id().bit();
        let physical = if all & other != 0 {
            self.send_physical(bytes, plan.mask & other != 0 && !plan.known_unicast)
        } else {
            Ok(())
        };
        let usb = if all & Port::Usb.bit() != 0 {
            let result = { self.queue.try_send_bytes(bytes, epoch) };
            self.usb_admission(plan, result.is_ok());
            result
        } else {
            Ok(())
        };
        if (plan.mask & other != 0 && physical.is_err())
            || (plan.mask & Port::Usb.bit() != 0 && usb.is_err())
        {
            Err(())
        } else {
            Ok(true)
        }
    }
}
impl Upstream for PhysicalSink<'_> {
    #[cfg(feature = "t1s")]
    fn submit_slot(
        &self,
        packet: crate::forward::SlotPacket,
        current: u32,
        ready: bool,
        now: u64,
    ) -> Result<bool, ()> {
        let epoch = packet.epoch;
        let plan = self.plan(packet.frame.data(), epoch, current, ready, now);
        self.distribute(packet.frame.data(), epoch, plan)
    }
    #[cfg(any(test, feature = "mac-port"))]
    fn submit_bytes(
        &self,
        bytes: &[u8],
        epoch: u32,
        current: u32,
        ready: bool,
        now: u64,
    ) -> Result<bool, ()> {
        let plan = self.plan(bytes, epoch, current, ready, now);
        self.distribute(bytes, epoch, plan)
    }
    fn pool(&self) -> &'static crate::frame_pool::Pool {
        self.queue.pool()
    }
    fn resolve_bytes(&self, bytes: &[u8], epoch: u32, current: u32, now: u64) -> bool {
        self.router
            .decide_bytes(self.port, bytes, epoch, current, true, now)
            & Port::Usb.bit()
            != 0
    }
    #[cfg(any(test, feature = "t1s"))]
    fn observe_discarded_bytes(&self, bytes: &[u8], now: u64) {
        self.router.observe_discarded_bytes(self.port, bytes, now)
    }
    fn try_send_slot(
        &self,
        packet: crate::forward::SlotPacket,
    ) -> Result<(), TrySendError<crate::forward::SlotPacket>> {
        self.queue.try_send_slot(packet)
    }

    #[cfg(any(test, feature = "mac-port"))]
    fn is_full(&self) -> bool {
        self.queue.is_full()
    }

    fn link(&self, up: bool) {
        self.router.link(self.port, up);
    }

    fn hold(
        &self,
        cx: &mut core::task::Context<'_>,
        length: usize,
        session: &crate::usb_session::Session,
        now: u64,
    ) -> bool {
        // A frame for an open USB session waits for room; without a session it is
        // dropped at once.
        let epoch = session.active();
        let open = epoch & 1 != 0 && epoch == session.current();
        !cfg!(switching) && self.queue.hold(cx, length, open.then_some(epoch), now)
    }
    fn hold_ended(&self, now: u64) {
        self.queue.hold_ended(now)
    }
}

#[cfg(all(test, switching))]
mod mode_tests {
    use super::*;
    use crate::{
        forward::{Destination, PortStats, SlotPacket},
        switch::Mode,
    };
    #[test]

    fn physical_forwarding_without_usb_does_not_open_a_usb_epoch_or_reuse_failed_handles() {
        let router = Router::new();
        let q = Queue::new();
        let stats = PortStats::new();
        let physical = crate::slot_port::Port::<10>::with_capacity(&stats);
        let session = crate::usb_session::Session::new();
        router.set_mode(Mode::Transparent);
        router.link(Port::T1l, true);
        router.link(Port::T1s, true);
        let sink = PhysicalSink {
            router: &router,
            queue: &q,
            port: Port::T1l,
            other: Some(&physical),
        };
        let epoch = crate::forward::PHYSICAL_EPOCH;
        assert_ne!(epoch, 0);
        assert_eq!(session.active(), 0);
        physical.bind_epoch(epoch);
        physical.set_available(true);
        let mut frame = [0; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        assert_eq!(
            sink.submit_bytes(&frame, epoch, session.current(), false, 0),
            Ok(true)
        );
        assert_eq!(physical.take(epoch).unwrap().frame.data(), &frame);
        assert!(q.is_empty());
    }
    #[test]
    fn mac_rx_usb_admissions_count_full_ntbs_once_and_do_not_need_rx_slots() {
        let router = Router::new();
        let queue = Queue::new();
        router.link(Port::T1l, true);
        let sink = PhysicalSink {
            router: &router,
            queue: &queue,
            port: Port::T1l,
            other: None,
        };
        let mut frame = [0; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        for now in 0..64 {
            assert_eq!(sink.submit_bytes(&frame, 3, 3, true, now), Ok(true));
        }
        assert_eq!(sink.submit_bytes(&frame, 3, 3, true, 64), Err(()));
        let c = router.snapshot().1;
        assert_eq!(c.rx, [0, 65, 0]);
        assert_eq!(c.usb_tx, 64);
        assert_eq!(c.usb_refused, 1);
        assert_eq!(c.usb_drop, [0, 0, 0, 1]);
        crate::test_support::drain_usb(&queue);
        let leases: Vec<_> = (0..crate::frame_pool::SLOTS)
            .map(|_| queue.pool().allocate().unwrap())
            .collect();
        assert_eq!(sink.submit_bytes(&frame, 3, 3, true, 65), Ok(true));
        assert_eq!(router.snapshot().1.usb_refused, 1);
        drop(leases);
        let c = router.snapshot().1;
        assert_eq!(c.rx[1], 66);
        assert_eq!(c.usb_tx + c.usb_refused, 66);
        assert_eq!(crate::test_support::drain_usb(&queue)[0].1, frame);
    }
    #[test]
    fn isolated_ports_stay_active_without_usb_and_count_each_discarded_usb_copy() {
        let router = Router::new();
        let queue = Queue::new();
        let stats = PortStats::new();
        let other = crate::slot_port::Port::<10>::with_capacity(&stats);
        let session = crate::usb_session::Session::new();
        router.link(Port::T1l, true);
        router.link(Port::T1s, true);
        let sink = PhysicalSink {
            router: &router,
            queue: &queue,
            port: Port::T1l,
            other: Some(&other),
        };
        let epoch = crate::forward::PHYSICAL_EPOCH;
        assert_ne!(epoch, 0);
        let mut frame = [0u8; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        for now in 0..4 {
            assert_eq!(
                sink.submit_bytes(&frame, epoch, session.current(), false, now),
                Ok(false)
            );
        }
        assert_eq!(router.snapshot().1.usb_off, [4, 0]);
        assert!(queue.is_empty());
        assert_eq!(queue.pool().in_use(), 0);
        assert_eq!(stats.snapshot()[1], 0);
    }
    #[test]
    fn offline_lateral_unicast_stays_independent_and_only_a_configured_usb_copy_is_counted() {
        let router = Router::new();
        router.set_mode(crate::switch::Mode::Transparent);
        let queue = Queue::new();
        let stats = PortStats::new();
        let other = crate::slot_port::Port::<10>::with_capacity(&stats);
        let session = crate::usb_session::Session::new();
        router.link(Port::T1l, true);
        router.link(Port::T1s, true);
        let sink = PhysicalSink {
            router: &router,
            queue: &queue,
            port: Port::T1l,
            other: Some(&other),
        };
        let epoch = crate::forward::PHYSICAL_EPOCH;
        other.bind_epoch(epoch);
        other.set_available(true);
        let mut frame = [0u8; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        assert_eq!(
            sink.submit_bytes(&frame, epoch, session.current(), false, 0),
            Ok(true)
        );
        assert_eq!(other.take(epoch).unwrap().frame.data(), &frame);
        assert_eq!(router.snapshot().1.usb_off, [1, 0]);
        let peer = [2, 0, 0, 0, 0, 2];
        frame[6..12].copy_from_slice(&peer);
        router.observe_discarded_bytes(Port::T1s, &frame, 1);
        frame[..6].copy_from_slice(&peer);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        assert_eq!(
            sink.submit_bytes(&frame, epoch, session.current(), false, 2),
            Ok(true)
        );
        assert!(other.take(epoch).is_some());
        assert_eq!(router.snapshot().1.usb_off, [1, 0]);
        router.set_mode(crate::switch::Mode::Monitor);
        assert_eq!(
            sink.submit_bytes(&frame, epoch, session.current(), false, 3),
            Ok(true)
        );
        assert!(other.take(epoch).is_some());
        assert_eq!(router.snapshot().1.usb_off, [2, 0]);
        assert!(queue.is_empty());
    }
    #[test]
    fn physical_unicast_uses_tx_reserve_and_full_usb_mirror_never_blocks_it() {
        let router = Router::new();
        let q = Queue::new();
        let stats = PortStats::new();
        let physical = crate::slot_port::Port::<10>::with_capacity(&stats);
        physical.bind_epoch(crate::forward::PHYSICAL_EPOCH);
        physical.set_available(true);
        router.link(Port::T1l, true);
        router.link(Port::T1s, true);
        router.maintain(3, true, 0);
        let mut frame = [0u8; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 2]);
        router.decide_bytes(Port::T1s, &frame, 3, 3, true, 0);
        frame[..6].copy_from_slice(&[2, 0, 0, 0, 0, 2]);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        let sink = PhysicalSink {
            router: &router,
            queue: &q,
            port: Port::T1l,
            other: Some(&physical),
        };
        router.set_mode(Mode::Transparent);
        assert_eq!(sink.submit_bytes(&frame, 3, 3, true, 1), Ok(true));
        assert!(q.is_empty());
        assert_eq!(physical.take(3).unwrap().frame.data(), &frame);
        router.set_mode(Mode::Monitor);
        assert_eq!(sink.submit_bytes(&frame, 3, 3, true, 2), Ok(true));
        assert_eq!(crate::test_support::drain_usb(&q)[0].1, frame);
        assert_eq!(physical.take(3).unwrap().frame.data(), &frame);
        assert_eq!(crate::test_support::fill_usb(&q, 3), 64);
        assert_eq!(sink.submit_bytes(&frame, 3, 3, true, 3), Ok(true));
        assert_eq!(physical.take(3).unwrap().frame.data(), &frame);
        assert_eq!(q.len(), 64);
        assert_eq!(stats.snapshot()[2], 0);
        assert_eq!(router.snapshot().1.mirrored, [1, 0]);
        assert_eq!(router.snapshot().1.mirror_drop, [1, 0]);
        assert_eq!(router.snapshot().1.usb_refused, 0);
        crate::test_support::drain_usb(&q);
        assert_eq!(q.pool().in_use(), 0);
        assert_eq!(
            physical.status(3, 3, false),
            crate::forward::Admission::Accepted
        );
    }
}

#[cfg(all(test, switching))]
mod carrier_tests {
    use super::*;
    #[test]
    fn either_physical_port_supplies_carrier_but_usb_never_does() {
        let router = Router::new();
        router.link(Port::Usb, true);
        for (t1l, t1s, expected) in [
            (false, false, false),
            (true, false, true),
            (false, true, true),
            (true, true, true),
            (false, false, false),
        ] {
            router.link(Port::T1l, t1l);
            router.link(Port::T1s, t1s);
            assert_eq!(router.physical_carrier(), expected);
        }
    }
}

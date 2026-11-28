//! A physical port's TX queue. It holds pool leases only: no frame or deadline of its own.
#[cfg(test)]
use crate::forward::Packet;
use crate::{
    forward::{Admission, Destination, PortCounter, PortStats, SlotPacket},
    frame_pool::Pool,
};
use core::{
    cell::Cell,
    future::Future,
    pin::pin,
    task::{Context, Poll},
};
use embassy_sync::{
    blocking_mutex::raw::NoopRawMutex, channel::Channel, signal::Signal,
    waitqueue::GenericAtomicWaker,
};
/// Ten full-size frames carry TCP's initial window; the eleventh place is the broadcast reserve.
pub(crate) const EGRESS_FRAMES: usize = 11;
// The T1L owner copies into its MAC buffer at once; the T1S owner keeps the frame it sends.
const _: () = assert!(crate::frame_pool::TX_SLOTS >= 2 * EGRESS_FRAMES + 1);
// Places only a broadcast may take: under unicast saturation an ARP or DHCP request would
// otherwise find the queue full and the node behind it would go silent.
const BROADCAST_RESERVE: usize = 1;
pub(crate) fn is_broadcast(frame: &[u8]) -> bool {
    frame.get(..6) == Some(&[0xff; 6])
}
pub(crate) struct Storage<const N: usize> {
    queue: Channel<NoopRawMutex, SlotPacket, N>,
    changed: Signal<NoopRawMutex, ()>, // Wakes USB RX when a held unicast can progress.
    // The queue may have room that only a broadcast can use: wake a held unicast on each removal.
    space: GenericAtomicWaker<NoopRawMutex>,
    // The first refusal of a waiting copy since the queue last accepted or sent a frame.
    refused: Cell<Option<u64>>,
    // For test fixtures that fill a queue to its exact capacity.
    #[cfg(test)]
    without_reserve: bool,
}
impl<const N: usize> Storage<N> {
    // A constant keeps the product queues all-zero, so they cost no Flash image.
    // The reserve never takes more than half the queue.
    const RESERVE: usize = if BROADCAST_RESERVE < N / 2 {
        BROADCAST_RESERVE
    } else {
        N / 2
    };
    pub const fn new() -> Self {
        assert!(N > 0);
        Self {
            queue: Channel::new(),
            changed: Signal::new(),
            space: GenericAtomicWaker::new(NoopRawMutex::new()),
            refused: Cell::new(None),
            #[cfg(test)]
            without_reserve: false,
        }
    }
    #[cfg(test)]
    pub fn without_reserve() -> Self {
        Self {
            without_reserve: true,
            ..Self::new()
        }
    }
    fn reserve(&self) -> usize {
        #[cfg(test)]
        if self.without_reserve {
            return 0;
        }
        Self::RESERVE
    }
}
pub(crate) struct Port<'a, const N: usize = 2> {
    storage: &'a Storage<N>,
    pool: &'static Pool,
    stats: &'a PortStats,
    // Accepted source tag: a USB generation or PHYSICAL_EPOCH; zero closes admission.
    epoch: Cell<u32>,
}
impl<'a> Port<'a> {
    #[cfg(test)]
    pub fn new(stats: &'a PortStats) -> Self {
        Self::with_capacity(stats)
    }
}
impl<'a, const N: usize> Port<'a, N> {
    pub const fn with_storage(
        storage: &'a Storage<N>,
        pool: &'static Pool,
        stats: &'a PortStats,
    ) -> Self {
        Self {
            storage,
            pool,
            stats,
            epoch: Cell::new(0),
        }
    }
    #[cfg(test)]
    pub fn with_capacity(stats: &'a PortStats) -> Self {
        Self::with_storage(
            Box::leak(Box::new(Storage::without_reserve())),
            crate::frame_pool::test_pool(),
            stats,
        )
    }
    #[cfg(test)]
    pub fn offer(&self, packet: crate::forward::Packet, current: u32, _now: u64) -> Admission {
        let result =
            crate::usb_ingress::try_send_bytes(self, packet.frame.data(), packet.epoch, current);
        self.stats.rejected(result, true);
        result // Fixture injection uses the production primitive.
    }
    pub fn bind_epoch(&self, epoch: u32) {
        if self.epoch.replace(epoch) != epoch {
            self.storage.changed.signal(());
        }
    }
    pub fn set_available(&self, available: bool) {
        if self.stats.set_available(available) {
            self.storage.changed.signal(());
        }
        if !available {
            while self.storage.queue.try_receive().is_ok() {
                self.stats.bump(PortCounter::Purged);
            }
            self.freed();
        }
    }
    /// A frame left the queue: a waiting copy may enter, and the queue is moving again.
    fn freed(&self) {
        self.storage.refused.set(None);
        self.storage.space.wake();
    }
    #[cfg(any(test, feature = "mac-port"))]
    pub fn is_empty(&self) -> bool {
        self.storage.queue.is_empty()
    }
    pub fn take(&self, epoch: u32) -> Option<SlotPacket> {
        while let Ok(packet) = self.storage.queue.try_receive() {
            self.freed();
            if packet.epoch == crate::forward::PHYSICAL_EPOCH
                || (packet.epoch == epoch && epoch & 1 != 0)
            {
                return Some(packet);
            }
            self.stats.bump(PortCounter::Stale);
        }
        None
    }
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.storage.queue.poll_ready_to_receive(cx)
    }
}
impl<const N: usize> Destination for Port<'_, N> {
    fn pool(&self) -> &'static Pool {
        self.pool
    }
    fn stats(&self) -> &PortStats {
        self.stats
    }
    fn status(&self, epoch: u32, current: u32, broadcast: bool) -> Admission {
        if epoch != current || (epoch & 1 == 0 && epoch != crate::forward::PHYSICAL_EPOCH) {
            Admission::Stale
        } else if (self.epoch.get() != current
            && self.epoch.get() != crate::forward::PHYSICAL_EPOCH)
            || !self.stats.is_available()
        {
            Admission::Unavailable
        } else if self.storage.queue.len() + if broadcast { 0 } else { self.storage.reserve() } >= N
        {
            Admission::Full
        } else {
            Admission::Accepted
        }
    }
    fn offer_slot(&self, packet: SlotPacket, current: u32) -> Result<(), (Admission, SlotPacket)> {
        let status = self.status(packet.epoch, current, is_broadcast(packet.frame.data()));
        if status != Admission::Accepted {
            return Err((status, packet));
        }
        // No await, IRQ producer or other executor can fill the last place here.
        assert!(self.storage.queue.try_send(packet).is_ok());
        self.storage.refused.set(None);
        self.stats.bump(PortCounter::Admitted);
        Ok(())
    }
    fn refused(&self, now: u64) -> u64 {
        let since = self.storage.refused.get().unwrap_or(now);
        self.storage.refused.set(Some(since));
        since
    }
    fn poll_capacity(&self, cx: &mut Context<'_>, epoch: u32, broadcast: bool) -> Poll<()> {
        self.storage.space.register(cx.waker());
        if self.status(epoch, epoch, broadcast) != Admission::Full {
            return Poll::Ready(());
        }
        Poll::Pending
    }
    fn poll_changed(&self, cx: &mut Context<'_>) -> Poll<()> {
        pin!(self.storage.changed.wait()).poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_pool::{SLOTS, TX_SLOTS, test_pool};
    #[test]
    fn usb_reconnect_discards_only_usb_copies_and_keeps_physical_queue_order() {
        use crate::forward::PHYSICAL_EPOCH;
        let stats = PortStats::new();
        let port = Port::<10>::with_capacity(&stats);
        port.bind_epoch(PHYSICAL_EPOCH);
        port.set_available(true);
        for (epoch, byte) in [(3, 1), (PHYSICAL_EPOCH, 2), (3, 3), (PHYSICAL_EPOCH, 4)] {
            assert_eq!(
                crate::usb_ingress::try_send_bytes(&port, &[byte; 60], epoch, epoch),
                Admission::Accepted
            );
        }
        assert_eq!(port.take(5).unwrap().frame.data(), &[2; 60]);
        assert_eq!(port.take(0).unwrap().frame.data(), &[4; 60]);
        assert!(port.take(5).is_none());
        assert_eq!(stats.snapshot()[5], 2);
        assert_eq!(
            crate::usb_ingress::try_send_bytes(&port, &[5; 60], 5, 5),
            Admission::Accepted
        );
        assert_eq!(port.take(5).unwrap().frame.data(), &[5; 60]);
        assert_eq!(
            crate::usb_ingress::try_send_bytes(&port, &[6; 60], PHYSICAL_EPOCH, PHYSICAL_EPOCH),
            Admission::Accepted
        );
        port.set_available(false);
        assert!(port.take(5).is_none());
        assert_eq!(stats.snapshot()[6], 1);
    }
    #[test]
    fn tx_pressure_does_not_consume_rx_reserve_and_handles_are_purged_once() {
        let pool = test_pool();
        let stats = PortStats::new();
        let storage = Storage::<3>::without_reserve();
        let port = Port::with_storage(&storage, pool, &stats);
        port.bind_epoch(3);
        port.set_available(true);
        let offer = |epoch| Packet {
            epoch,
            frame: crate::frame::Frame::copy_from(&[5; 60]).unwrap(),
        };
        assert_eq!(port.offer(offer(3), 3, 0), Admission::Accepted);
        assert_eq!(port.offer(offer(3), 3, 0), Admission::Accepted);
        assert_eq!(port.offer(offer(3), 3, 0), Admission::Accepted);
        assert_eq!(port.offer(offer(3), 3, 0), Admission::Full);
        assert_eq!(pool.copied(), 180);
        let tx: Vec<_> = (3..TX_SLOTS).map(|_| pool.allocate_tx().unwrap()).collect();
        assert!(pool.allocate_tx().is_none());
        let rx: Vec<_> = (0..SLOTS).map(|_| pool.allocate().unwrap()).collect();
        assert!(pool.allocate().is_none());
        drop(tx);
        drop(rx);
        let first = port.take(3).unwrap();
        assert_eq!(first.frame.data(), &[5; 60]);
        drop(first);
        port.set_available(false);
        assert_eq!(pool.in_use(), 0);
        assert_eq!(stats.snapshot()[6], 2);
        port.bind_epoch(5);
        port.set_available(true);
        assert_eq!(port.offer(offer(3), 3, 0), Admission::Unavailable);
        assert!(port.take(5).is_none());
    }
    #[test]
    fn only_a_broadcast_takes_the_reserved_place() {
        use crate::usb_ingress::try_send_bytes;
        let stats = PortStats::new();
        let storage = Storage::<4>::new();
        let port = Port::with_storage(&storage, test_pool(), &stats);
        port.bind_epoch(3);
        port.set_available(true);
        let unicast = [2; 60];
        let mut multicast = [2; 60];
        multicast[..3].copy_from_slice(&[0x01, 0x00, 0x5e]);
        let mut broadcast = [2; 60];
        broadcast[..6].copy_from_slice(&[0xff; 6]);
        for _ in 0..3 {
            assert_eq!(try_send_bytes(&port, &unicast, 3, 3), Admission::Accepted);
        }
        assert_eq!(try_send_bytes(&port, &unicast, 3, 3), Admission::Full);
        assert_eq!(try_send_bytes(&port, &multicast, 3, 3), Admission::Full);
        assert_eq!(try_send_bytes(&port, &broadcast, 3, 3), Admission::Accepted);
        assert_eq!(try_send_bytes(&port, &broadcast, 3, 3), Admission::Full);
        // The reserve is the last place, whoever holds the others.
        assert_eq!(port.take(3).unwrap().frame.data(), &unicast);
        assert_eq!(try_send_bytes(&port, &unicast, 3, 3), Admission::Full);
        assert_eq!(port.take(3).unwrap().frame.data(), &unicast);
        assert_eq!(try_send_bytes(&port, &unicast, 3, 3), Admission::Accepted);
    }
}

#[cfg(test)]
mod event_tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    struct WakeCount(AtomicU32);
    impl std::task::Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    #[test]
    fn actual_handle_channel_wakes_idle_owner_without_a_timer_and_purges_without_replay() {
        let pool = crate::frame_pool::test_pool();
        let stats = PortStats::new();
        let storage = Storage::<3>::without_reserve();
        let port = Port::with_storage(&storage, pool, &stats);
        port.bind_epoch(3);
        port.set_available(true);
        let count = Arc::new(WakeCount(AtomicU32::new(0)));
        let w = std::task::Waker::from(count.clone());
        let mut cx = Context::from_waker(&w);
        assert!(port.poll_ready(&mut cx).is_pending());
        assert_eq!(
            port.offer(
                Packet {
                    epoch: 3,
                    frame: crate::frame::Frame::copy_from(&[9; 60]).unwrap()
                },
                3,
                0
            ),
            Admission::Accepted
        );
        assert!(count.0.load(Ordering::Relaxed) > 0);
        assert!(port.poll_ready(&mut cx).is_ready());
        assert_eq!(port.take(3).unwrap().frame.data(), &[9; 60]);
        assert!(port.poll_ready(&mut cx).is_pending());
        assert_eq!(
            port.offer(
                Packet {
                    epoch: 3,
                    frame: crate::frame::Frame::copy_from(&[8; 60]).unwrap()
                },
                3,
                0
            ),
            Admission::Accepted
        );
        port.bind_epoch(0);
        port.set_available(false);
        assert!(port.take(5).is_none());
        assert_eq!(pool.in_use(), 0);
        assert_eq!(stats.snapshot()[6], 1);
    }
    #[test]
    fn a_held_unicast_sleeps_while_only_the_reserve_is_free_and_wakes_on_removal() {
        let stats = PortStats::new();
        let storage = Storage::<4>::new();
        let port = Port::with_storage(&storage, crate::frame_pool::test_pool(), &stats);
        port.bind_epoch(3);
        port.set_available(true);
        for _ in 0..3 {
            assert_eq!(
                crate::usb_ingress::try_send_bytes(&port, &[2; 60], 3, 3),
                Admission::Accepted
            );
        }
        let count = Arc::new(WakeCount(AtomicU32::new(0)));
        let w = std::task::Waker::from(count.clone());
        let mut cx = Context::from_waker(&w);
        // The queue is not full, but a unicast cannot enter: no busy retry.
        assert!(port.poll_capacity(&mut cx, 3, false).is_pending());
        assert_eq!(count.0.load(Ordering::Relaxed), 0);
        assert!(port.take(3).is_some());
        assert!(count.0.load(Ordering::Relaxed) > 0);
        assert!(port.poll_capacity(&mut cx, 3, false).is_ready());
    }
}

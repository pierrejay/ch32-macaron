use crate::{
    port::Port as Id,
    forward::{Destination, PortStats},
    frame_pool::{Pool, test_pool},
    routing::Router,
    slot_port::{Port, Storage},
    test_support::Time,
    usb_ingress::{self, Releases},
    usb_session::{Session, UsbEvents},
};
use core::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};
use embassy_usb::{Handler, types::InterfaceNumber};
fn poll<F: Future>(f: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}
fn mac(n: u8) -> [u8; 6] {
    [2, 0, 0, 0, 0, n]
}
fn bytes(da: [u8; 6], tag: u8, len: usize) -> Vec<u8> {
    let mut b = vec![tag; len];
    b[..6].copy_from_slice(&da);
    b[6..12].copy_from_slice(&mac(9));
    b
}
fn setup(
    f: impl FnOnce(&Session, &Router, &'static Pool, &Releases, &Time, &Port<'_, 10>, &Port<'_, 10>),
) {
    let session = Session::new();
    let interface = InterfaceNumber(1);
    let mut events = UsbEvents::new(&session, interface, [0x03.into(), 0x84.into()]);

    events.configured(true);
    events.set_alternate_setting(interface, 1);
    let epoch = session.current();
    assert!(session.mark_ready(epoch));

    assert_eq!(session.active(), epoch);
    let pool = test_pool();
    let freed: &'static Releases = Box::leak(Box::new(Releases::new()));
    pool.install_notifier(freed);
    let ss = PortStats::new();
    let ls = PortStats::new();
    let sq = Storage::<10>::without_reserve();
    let lq = Storage::<10>::without_reserve();
    let s = Port::with_storage(&sq, pool, &ss);
    let l = Port::with_storage(&lq, pool, &ls);
    for p in [&s, &l] {
        p.bind_epoch(epoch);
        p.set_available(true);
    }
    let router = Router::new();
    router.maintain(epoch, true, 0);
    for (id, n) in [(Id::T1s, 1), (Id::T1l, 2)] {
        router.link(id, true);
        let mut b = bytes([255; 6], 0, 60);
        b[6..12].copy_from_slice(&mac(n));
        router.decide_bytes(id, &b, epoch, epoch, true, 0);
    }
    f(&session, &router, pool, freed, &Time::new(0), &s, &l);
}
fn fill(port: &Port<'_, 10>, epoch: u32) {
    for _ in 0..10 {
        assert_eq!(
            usb_ingress::try_send_bytes(port, &bytes(mac(1), 7, 60), epoch, epoch),
            crate::forward::Admission::Accepted
        );
    }
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn known_unicast_waits_for_capacity_then_copies_once_without_blocking_the_router_or_other_physical_queue()
 {
    setup(|session, router, pool, freed, time, s, l| {
        let epoch = session.active();
        fill(s, epoch);
        fill(l, epoch);
        let before = pool.copied();
        let frame = bytes(mac(1), 9, 1514);
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        let mut f = pin!(usb_ingress::forward(
            router, session, &frame, epoch, &ports, freed, time
        ));
        assert!(poll(f.as_mut()).is_pending());
        assert_eq!(s.stats().hold_snapshot(), [1, 0, 0, 0]);
        assert_eq!(s.stats().snapshot()[2], 0);
        let _ = router.counters();
        let reserve: Vec<_> = (0..crate::frame_pool::SLOTS).map(|_| pool.allocate().unwrap()).collect();
        assert!(pool.allocate().is_none());
        drop(reserve);
        assert!(l.take(epoch).is_some());
        time.advance(99);
        assert!(poll(f.as_mut()).is_pending());
        drop(s.take(epoch).unwrap());
        assert!(poll(f.as_mut()).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [1, 99, 0, 0]);
        assert_eq!(pool.copied() - before, 1514);
        let mut found = 0;
        while let Some(packet) = s.take(epoch) {
            if packet.frame.data().len() == 1514 {
                assert_eq!(packet.frame.data(), frame);
                found += 1;
            }
        }
        assert_eq!(found, 1);
    });
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn deadline_is_not_refreshed_by_repeated_wakes_and_expiration_unblocks_the_next_port() {
    setup(|session, router, _pool, freed, time, s, l| {
        let epoch = session.active();
        fill(s, epoch);
        let frame = bytes(mac(1), 9, 1514);
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        let mut f = pin!(usb_ingress::forward(
            router, session, &frame, epoch, &ports, freed, time
        ));
        assert!(poll(f.as_mut()).is_pending());
        for now in [20, 40, 60, 99] {
            time.advance(now);
            drop(s.take(epoch).unwrap());
            assert_eq!(
                usb_ingress::try_send_bytes(s, &bytes(mac(1), 7, 60), epoch, epoch),
                crate::forward::Admission::Accepted
            );
            assert!(poll(f.as_mut()).is_pending());
        }
        time.advance(100);
        assert!(poll(f.as_mut()).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [1, 100, 1, 0]);
        assert_eq!(s.stats().snapshot()[2], 0);
        while let Some(p) = s.take(epoch) {
            assert_eq!(p.frame.data().len(), 60);
        }
        let next = bytes(mac(2), 3, 1514);
        assert!(
            poll(
                pin!(usb_ingress::forward(
                    router, session, &next, epoch, &ports, freed, time
                ))
                .as_mut()
            )
            .is_ready()
        );
        assert_eq!(l.take(epoch).unwrap().frame.data(), next);
    });
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn broadcast_multicast_and_unknown_unicast_drop_full_copies_without_holding_the_healthy_port() {
    setup(|session, router, pool, freed, time, s, l| {
        let epoch = session.active();
        fill(s, epoch);
        let before = pool.copied();
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        for da in [[255; 6], [1, 0, 0, 0, 0, 1], mac(99)] {
            let frame = bytes(da, 5, 1514);
            assert!(
                poll(
                    pin!(usb_ingress::forward(
                        router, session, &frame, epoch, &ports, freed, time
                    ))
                    .as_mut()
                )
                .is_ready()
            );
            assert_eq!(l.take(epoch).unwrap().frame.data(), frame);
        }
        assert_eq!(s.stats().hold_snapshot(), [0, 0, 0, 3]);
        assert_eq!(s.stats().snapshot()[2], 3);
        assert_eq!(pool.copied() - before, 3 * 1514);
    });
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn fanout_owns_two_distinct_immobile_slots_and_admits_each_copy_only_once() {
    setup(|session, router, pool, freed, time, s, l| {
        let epoch = session.active();
        let frame = bytes([255; 6], 8, 1514);
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        assert!(
            poll(
                pin!(usb_ingress::forward(
                    router, session, &frame, epoch, &ports, freed, time
                ))
                .as_mut()
            )
            .is_ready()
        );
        let a = s.take(epoch).unwrap();
        let b = l.take(epoch).unwrap();
        assert_ne!(a.frame.data().as_ptr(), b.frame.data().as_ptr());
        assert_eq!(a.frame.data(), frame);
        assert_eq!(b.frame.data(), frame);
        assert_eq!(pool.in_use(), 2);
        assert_eq!(pool.copied(), 3028);
        drop(a);
        drop(b);
        assert_eq!(pool.in_use(), 0);
        assert!(s.take(epoch).is_none());
        assert!(l.take(epoch).is_none());
    });
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn epoch_failure_and_link_loss_cancel_a_hold_without_late_admission_or_expiration() {
    for cause in 0..3 {
        setup(|session, router, pool, freed, time, s, l| {
            let epoch = session.active();
            fill(s, epoch);
            let before = pool.copied();
            let frame = bytes(mac(1), 9, 1514);
            let ports = [
                (Id::T1s, s as &dyn Destination),
                (Id::T1l, l as &dyn Destination),
            ];
            let mut f = pin!(usb_ingress::forward(
                router, session, &frame, epoch, &ports, freed, time
            ));
            assert!(poll(f.as_mut()).is_pending());
            time.advance(13);
            match cause {
                0 => {
                    let mut events =
                        UsbEvents::new(session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
                    events.reset();
                }
                1 => session.report_failure(epoch),
                _ => s.set_available(false),
            }
            assert!(poll(f.as_mut()).is_ready());
            assert_eq!(s.stats().hold_snapshot(), [1, 13, 0, 0]);
            assert_eq!(pool.copied(), before);
            assert_eq!(s.stats().snapshot()[1], 10);
            s.set_available(false);
            assert_eq!(pool.in_use(), 0);
        });
    }
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn tx_pool_exhaustion_waits_for_a_tx_release_and_preserves_all_six_rx_slots() {
    setup(|session, router, pool, freed, time, s, l| {
        let epoch = session.active();
        let mut reserved: Vec<_> = (0..24).map(|_| pool.allocate_tx().unwrap()).collect();
        assert!(pool.allocate_tx().is_none());
        let mut rx: Vec<_> = (0..crate::frame_pool::SLOTS).map(|_| pool.allocate().unwrap()).collect();
        let frame = bytes(mac(1), 9, 1514);
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        let mut f = pin!(usb_ingress::forward(
            router, session, &frame, epoch, &ports, freed, time
        ));
        assert!(poll(f.as_mut()).is_pending());
        drop(rx.pop().unwrap());
        assert!(poll(f.as_mut()).is_pending());
        drop(reserved.pop().unwrap());
        assert!(poll(f.as_mut()).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [1, 0, 0, 0]);
        assert_eq!(s.take(epoch).unwrap().frame.data(), frame);
        drop(reserved);
        drop(rx);
        assert_eq!(pool.in_use(), 0);
    });
}

#[cfg(switching)]
#[test]
fn a_held_copy_is_not_admitted_after_its_path_is_isolated() {
    setup(|session, router, _pool, freed, time, s, l| {
        let epoch = session.active();
        fill(s, epoch);
        let frame = bytes(mac(1), 9, 1514);
        let ports = [(Id::T1s, s as &dyn Destination), (Id::T1l, l as &dyn Destination)];
        let mut f = pin!(usb_ingress::forward(router, session, &frame, epoch, &ports, freed, time));
        assert!(poll(f.as_mut()).is_pending());
        assert!(router.set_isolate(0, 2, true));
        assert_eq!(router.policy().0[0] & 4, 0);
        drop(s.take(epoch).unwrap());
        assert!(poll(f.as_mut()).is_ready());
        let mut late = 0;
        while let Some(p) = s.take(epoch) {
            if p.frame.data() == frame {
                late += 1;
            }
        }
        assert_eq!(late, 0, "the isolated copy stayed out of the queue");
    });
}

// A bridge holds every USB frame for its link, broadcast included, and admits it once
// when room frees.
#[cfg(not(switching))]
#[test]
fn a_bridge_holds_every_usb_frame_until_its_link_has_room() {
    setup(|session, router, _pool, freed, time, s, l| {
        let epoch = session.active();
        let (link, id) = if cfg!(feature = "mac-port") { (l, Id::T1l) } else { (s, Id::T1s) };
        fill(link, epoch);
        let frame = bytes([255; 6], 9, 60);
        let ports = [(id, link as &dyn Destination)];
        let mut f = pin!(usb_ingress::forward(router, session, &frame, epoch, &ports, freed, time));
        assert!(poll(f.as_mut()).is_pending());
        assert_eq!(link.stats().hold_snapshot()[0], 1);
        drop(link.take(epoch).unwrap());
        assert!(poll(f.as_mut()).is_ready());
        let mut queued = Vec::new();
        while let Some(packet) = link.take(epoch) {
            queued.push(packet.frame.data().to_vec());
        }
        assert_eq!(queued.len(), 10);
        assert_eq!(queued.last().unwrap(), &frame);
        assert_eq!(link.stats().snapshot()[2], 0, "a held copy is not a drop");
    });
}

// A port that let a frame expire is not waited for again until it moves: the frames the
// PC sends it are dropped at once, and those for the other port pass without delay.
#[cfg(switching)]
#[test]
fn a_port_that_let_a_frame_expire_is_not_waited_for_until_it_moves() {
    setup(|session, router, _pool, freed, time, s, l| {
        let epoch = session.active();
        fill(s, epoch);
        let ports = [
            (Id::T1s, s as &dyn Destination),
            (Id::T1l, l as &dyn Destination),
        ];
        let send = |frame: &[u8]| {
            poll(pin!(usb_ingress::forward(router, session, frame, epoch, &ports, freed, time)).as_mut())
        };
        let first = bytes(mac(1), 1, 1514);
        let mut f = pin!(usb_ingress::forward(router, session, &first, epoch, &ports, freed, time));
        assert!(poll(f.as_mut()).is_pending());
        time.advance(100);
        assert!(poll(f.as_mut()).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [1, 100, 1, 0]);
        // Still nothing sent by T1S: no wait, a drop counted as a full queue.
        time.advance(150);
        assert!(send(&bytes(mac(1), 2, 1514)).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [1, 100, 1, 0]);
        assert_eq!(s.stats().snapshot()[2], 1);
        assert!(send(&bytes(mac(2), 3, 1514)).is_ready());
        assert_eq!(l.take(epoch).unwrap().frame.data(), bytes(mac(2), 3, 1514));
        // T1S sends one: the next frame takes the place, and the one after waits again.
        drop(s.take(epoch).unwrap());
        assert!(send(&bytes(mac(1), 4, 1514)).is_ready());
        let mut g = pin!(usb_ingress::forward(router, session, &first, epoch, &ports, freed, time));
        assert!(poll(g.as_mut()).is_pending());
        assert_eq!(s.stats().hold_snapshot()[0], 2);
        time.advance(249);
        assert!(poll(g.as_mut()).is_pending());
        drop(s.take(epoch).unwrap());
        assert!(poll(g.as_mut()).is_ready());
        assert_eq!(s.stats().hold_snapshot(), [2, 100, 1, 0]);
    });
}

// A bridge's link that takes nothing for RETENTION_MS: the USB frame is dropped, the next
// ones too, until the link sends again.
#[cfg(not(switching))]
#[test]
fn a_bridge_drops_usb_frames_its_link_has_not_taken_for_retention_ms() {
    setup(|session, router, _pool, freed, time, s, l| {
        let epoch = session.active();
        let (link, id) = if cfg!(feature = "mac-port") { (l, Id::T1l) } else { (s, Id::T1s) };
        fill(link, epoch);
        let ports = [(id, link as &dyn Destination)];
        let frame = bytes(mac(1), 9, 60);
        let mut f = pin!(usb_ingress::forward(router, session, &frame, epoch, &ports, freed, time));
        assert!(poll(f.as_mut()).is_pending());
        time.advance(99);
        assert!(poll(f.as_mut()).is_pending());
        time.advance(100);
        assert!(poll(f.as_mut()).is_ready());
        assert!(
            poll(pin!(usb_ingress::forward(router, session, &frame, epoch, &ports, freed, time)).as_mut())
                .is_ready()
        );
        assert_eq!(link.stats().hold_snapshot(), [1, 100, 1, 0]);
        assert_eq!(link.stats().snapshot()[2], 1);
        drop(link.take(epoch).unwrap());
        assert!(
            poll(pin!(usb_ingress::forward(router, session, &frame, epoch, &ports, freed, time)).as_mut())
                .is_ready()
        );
        assert_eq!(link.stats().snapshot()[1], 11, "admitted once the link moved");
    });
}

// A broadcast waiting in a bridge takes the place reserved for broadcasts once it frees.
#[cfg(not(switching))]
#[test]
fn a_waiting_broadcast_takes_the_reserved_place() {
    setup(|session, router, pool, freed, time, _, _| {
        let epoch = session.active();
        let stats = PortStats::new();
        let storage = Storage::<11>::new();
        let link = Port::with_storage(&storage, pool, &stats);
        link.bind_epoch(epoch);
        link.set_available(true);
        let id = if cfg!(feature = "mac-port") { Id::T1l } else { Id::T1s };
        let ports = [(id, &link as &dyn Destination)];
        let broadcast = bytes([255; 6], 9, 60);
        for _ in 0..11 {
            assert_eq!(
                usb_ingress::try_send_bytes(&link, &broadcast, epoch, epoch),
                crate::forward::Admission::Accepted
            );
        }
        let mut f = pin!(usb_ingress::forward(router, session, &broadcast, epoch, &ports, freed, time));
        assert!(poll(f.as_mut()).is_pending());
        // One place frees: only a broadcast may take it.
        time.advance(10);
        drop(link.take(epoch).unwrap());
        assert!(poll(f.as_mut()).is_ready());
        assert_eq!((stats.holds(), stats.egress_drops()), ([1, 10, 0, 0], 0));
    });
}

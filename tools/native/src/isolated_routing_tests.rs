//! Route decisions and port queue admission under isolation, with the firmware's code.
use crate::{port::Port as Id,forward::{Destination,Packet,Port,PortStats},frame::Frame,routing::Router};
fn mac(n:u8)->[u8;6] {[2,0,0,0,0,n]}
fn frame(da:[u8;6],sa:[u8;6],len:usize)->Frame {let mut b=vec![0x55;len];b[..6].copy_from_slice(&da);b[6..12].copy_from_slice(&sa);Frame::copy_from(&b).unwrap()}
fn router()->Router {let r=Router::new();r.maintain(3,true,0);r.link(Id::T1l,true);r.link(Id::T1s,true);r}
fn s_port(stats:&PortStats)->crate::slot_port::Port<'_,3> {let storage=Box::leak(Box::new(crate::slot_port::Storage::without_reserve()));let p=crate::slot_port::Port::with_storage(storage,crate::frame_pool::test_pool(),stats);p.bind_epoch(3);p}
#[test]
fn isolated_permanently_blocked_s_keeps_healthy_l_progress_and_single_offers() {
    let r = router();
    let ss = PortStats::new();
    let ls = PortStats::new();
    let s = s_port(&ss);
    let l = Port::new(&ls);
    s.set_available(true);
    l.bind_epoch(3);l.set_available(true);
    for n in 0..100 {
        let f = frame([255; 6], mac(9), 128);
        crate::test_support::forward(&r,f.clone(), 3, 3, true, n, &[(Id::T1s, &s), (Id::T1l, &l)]);
        assert_eq!(l.take(3).unwrap().frame, f);
        assert!(l.take(3).is_none());
    }
    assert_eq!(ls.snapshot()[1..3], [100, 0]);
    assert!(ss.snapshot()[2] > 0);
    assert_eq!(ss.snapshot()[1] + ss.snapshot()[2], 100);
    assert_eq!(r.snapshot().0.learn, 1);
}
#[test]
fn isolated_known_l_bypasses_full_s_without_even_an_offer() {
    let r = router();
    let ss = PortStats::new();
    let ls = PortStats::new();
    let s = s_port(&ss);
    let l = Port::new(&ls);
    s.set_available(true);
    l.bind_epoch(3);l.set_available(true);
    for _ in 0..3 {
        assert_eq!(
            crate::test_support::inject(
                &s,
                Packet {
                    epoch: 3,
                    frame: frame(mac(8), mac(9), 1514)
                },
                3,
                0
            ),
            crate::forward::Admission::Accepted
        );
    }
    r.decide(Id::T1l, &frame([255; 6], mac(1), 60), 3, 3, true, 0);
    let before = ss.snapshot();
    for n in [14, 128, 1514] {
        let f = frame(mac(1), mac(9), n);
        crate::test_support::forward(&r,f.clone(), 3, 3, true, 0, &[(Id::T1s, &s), (Id::T1l, &l)]);
        assert_eq!(l.take(3).unwrap().frame, f);
    }
    assert_eq!(ss.snapshot(), before);
}
#[test]
fn isolated_stale_and_failed_usb_cannot_learn_or_create_output() {
    let r = router();
    let s = PortStats::new();
    let p = Port::new(&s);
    p.bind_epoch(3);p.set_available(true);
    let f = frame([255; 6], mac(9), 60);
    crate::test_support::forward(&r,f.clone(), 3, 5, true, 0, &[(Id::T1l, &p)]);
    crate::test_support::forward(&r,f, 5, 5, false, 0, &[(Id::T1l, &p)]);
    assert_eq!(s.snapshot()[1..3], [0, 0]);
    assert_eq!(r.snapshot().0.learn, 0);
}
#[test]
fn isolated_destination_callback_can_borrow_router_after_decision() {
    let r = router();
    let stats=PortStats::new();let inner=Port::new(&stats);inner.bind_epoch(3);inner.set_available(true);
    let p=crate::test_support::Reenter {router:&r,inner:&inner};
    crate::test_support::forward(&r,frame([255; 6], mac(9), 60), 3, 3, true, 0, &[(Id::T1l, &p)]);
}

#[test]
fn isolated_suspend_resume_retires_usb_reachability_and_requires_fresh_ready() {
    use crate::usb_session::{Session, UsbEvents};
    use embassy_usb::{Handler, types::InterfaceNumber};
    let session = Session::new();
    let iface = InterfaceNumber(1);
    let mut events = UsbEvents::new(&session, iface, [0x03.into(), 0x84.into()]);
    events.configured(true);
    events.set_alternate_setting(iface, 1);
    let old = session.current();
    assert!(session.mark_ready(old));
    let r = router();
    r.maintain(old, true, 0);
    r.decide(Id::Usb, &frame([255; 6], mac(9), 60), old, old, true, 0);
    r.decide(Id::T1l, &frame([255; 6], mac(1), 60), old, old, true, 0);
    events.suspended(true);
    let closed = session.current();
    assert_eq!(closed & 1, 0);
    assert_eq!(session.active(), 0);
    r.maintain(closed, false, 1);
    assert_eq!(r.snapshot().0.purged, 1);
    events.suspended(true);
    assert_eq!(session.current(), closed);
    events.suspended(false);
    let fresh = session.current();
    assert_eq!(fresh & 1, 1);
    assert_ne!(fresh, old);
    assert_eq!(session.active(), 0);
    assert!(!session.mark_ready(old));
    assert!(session.mark_ready(fresh));
    events.suspended(false);
    assert_eq!(session.current(), fresh);
    assert_eq!(
        r.decide(Id::Usb, &frame(mac(1), mac(10), 60), fresh, fresh, true, 2),
        Id::T1l.bit()
    );
    events.suspended(true);
    events.reset();
    let reset = session.current();
    events.suspended(false);
    assert_eq!(session.current(), reset);
    assert_eq!(session.active(), 0);
}
#[test]
fn isolated_inactive_observation_keeps_source_filters_and_rejects_usb_or_down_origin() {
    let r = router();
    r.maintain(4, false, 1);
    for sa in [[0; 6], [255; 6], [1, 0, 0, 0, 0, 1]] {
        r.observe_discarded(Id::T1s, &frame(mac(99), sa, 60), 1);
    }
    r.observe_discarded(Id::T1s, &frame([1, 0x80, 0xc2, 0, 0, 1], mac(1), 60), 1);
    r.observe_discarded(Id::Usb, &frame(mac(99), mac(1), 60), 1);
    r.link(Id::T1s, false);
    r.observe_discarded(Id::T1s, &frame(mac(99), mac(1), 60), 1);
    assert_eq!(r.snapshot().0.learn, 0);
    r.link(Id::T1s, true);
    r.observe_discarded(Id::T1s, &frame(mac(99), mac(1), 60), 1);
    assert_eq!(r.snapshot().0.learn, 1);
    let mut s = crate::switch::Switch::new();
    s.set_available(Id::T1s, true);
    for len in [0, 13, 1519] {
        s.observe_discarded(Id::T1s, &[0; 1519][..len], 0);
    }
    assert_eq!(s.fdb_counters().learn, 0);
    assert_eq!(s.counters().invalid, 3);
}

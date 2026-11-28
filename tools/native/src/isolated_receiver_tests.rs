//! Isolation through the real NCM Builder/Receiver, on the endpoint fixture of ncm_batch_tests.
use super::*;
use crate::{
    port::Port as Id,
    forward::{Port, PortStats},
    frame::Frame,
    routing::Router,
};
fn mac(n: u8) -> [u8; 6] {
    [2, 0, 0, 0, 0, n]
}
fn ethernet(da: [u8; 6], sa: [u8; 6], len: usize) -> Vec<u8> {
    let mut b = vec![0x55; len];
    b[..6].copy_from_slice(&da);
    b[6..12].copy_from_slice(&sa);
    b
}
fn batch(frames: &[Vec<u8>]) -> Vec<u8> {
    let (mut raw, _) = ntb(&frames.iter().map(Vec::len).collect::<Vec<_>>(), 0);
    for (i, f) in frames.iter().enumerate() {
        let at = u16::from_le_bytes(raw[20 + 4 * i..22 + 4 * i].try_into().unwrap()) as usize;
        raw[at..at + f.len()].copy_from_slice(f);
    }
    raw
}
// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn isolated_real_receiver_six_cached_frames_select_exact_ports_once() {
    fixture(|rx, _, shared, _, _, _| {
        let r = Router::new();
        r.maintain(3, true, 0);
        r.link(Id::T1l, true);
        r.link(Id::T1s, true);
        r.decide(
            Id::T1l,
            &Frame::copy_from(&ethernet([255; 6], mac(1), 60)).unwrap(),
            3,
            3,
            true,
            0,
        );
        r.decide(
            Id::T1s,
            &Frame::copy_from(&ethernet([255; 6], mac(2), 60)).unwrap(),
            3,
            3,
            true,
            0,
        );
        let ls = PortStats::new();
        let ss = PortStats::new();
        let l = Port::new(&ls);
        let storage=crate::slot_port::Storage::<3>::without_reserve();
        let s=crate::slot_port::Port::with_storage(&storage,crate::frame_pool::test_pool(),&ss);
        s.bind_epoch(3);
        l.bind_epoch(3);l.set_available(true);
        s.set_available(true);
        let frames: Vec<_> = (0..6)
            .map(|i| {
                ethernet(
                    if i % 3 == 0 {
                        mac(1)
                    } else if i % 3 == 1 {
                        mac(2)
                    } else {
                        [255; 6]
                    },
                    mac(9),
                    if i == 3 { 1514 } else { 128 },
                )
            })
            .collect();
        let raw = batch(&frames);
        push(shared, &raw);
        let mut lcount = 0;
        let mut scount = 0;
        for (i, f) in frames.iter().enumerate() {
            let owned = Frame::copy_from(drive(rx.read_packet_ref()).unwrap()).unwrap();
            assert_eq!(owned.data(), f);
            crate::test_support::forward(&r,owned, 3, 3, true, i as u64, &[(Id::T1s, &s), (Id::T1l, &l)]);
            if i % 3 != 1 {
                assert_eq!(l.take(3).unwrap().frame.data(), f);
                lcount += 1;
            } else {
                assert!(l.take(3).is_none());
            }
            if i % 3 != 0 {
                assert_eq!(s.take(3).unwrap().frame.data(), f);
                scount += 1;
            } else {
                assert!(s.take(3).is_none());
            }
            assert_eq!(shared.reads.get(), raw.len().div_ceil(512));
        }
        assert_eq!((lcount, scount), (4, 4));
        assert_eq!(ls.snapshot()[1..3], [4, 0]);
        assert_eq!(ss.snapshot()[1..3], [4, 0]);
    });
}

#[cfg(switching)]
#[test]
fn isolated_real_receiver_session_callbacks_retire_cache_queues_and_old_learning() {
    use crate::usb_session::{Session, UsbEvents};
    use embassy_futures::select::{Either, select};
    for action in [0,1,2,3,4,5,8] {
        fixture(|rx, _, shared, interface, endpoints, _| {
            let session = Session::new();
            let mut events = UsbEvents::new(&session, interface, endpoints);
            events.configured(true);
            events.set_alternate_setting(interface, 1);
            let epoch = session.current();
            assert!(session.mark_ready(epoch));
            let r = Router::new();
            r.maintain(epoch, true, 0);
            r.link(Id::T1l, true);
            r.link(Id::T1s, true);
            let ls = PortStats::new();
            let ss = PortStats::new();
            let l = Port::new(&ls);
            let storage=crate::slot_port::Storage::<3>::without_reserve();
        let s=crate::slot_port::Port::with_storage(&storage,crate::frame_pool::test_pool(),&ss);
        s.bind_epoch(3);
            l.bind_epoch(3);l.set_available(true);
            s.set_available(true);
            let old = ethernet([255; 6], mac(9), 128);
            push(shared, &batch(&vec![old.clone(); 6]));
            let f = Frame::copy_from(drive(rx.read_packet_ref()).unwrap()).unwrap();
            crate::test_support::forward(&r,f, epoch, epoch, true, 0, &[(Id::T1s, &s), (Id::T1l, &l)]);
            let reads = shared.reads.get();
            {
                let mut operation = pin!(select(
                    session.changed(epoch),
                    async {
                        embassy_futures::yield_now().await;
                        drive(rx.read_packet_ref()).unwrap().to_vec()
                    }
                ));
                let mut cx = Context::from_waker(Waker::noop());
                assert!(operation.as_mut().poll(&mut cx).is_pending());
                match action {
                    0 => events.reset(),
                    1 => events.set_alternate_setting(interface, 0),
                    2 => events.configured(false),
                    3 => events.enabled(false),
                    4 => events.suspended(true),
                    5 => events.set_alternate_setting(interface, 1),
                    6 => events.endpoint_stalled(endpoints[0], true),
                    7 => events.endpoint_stalled(endpoints[1], true),
                    _ => session.report_failure(epoch),
                }
                if action == 8 {
                } else {
                    assert!(matches!(
                        operation.as_mut().poll(&mut cx),
                        Poll::Ready(Either::First(()))
                    ));
                }
            }
            // Same post-select retire as production; no queued/cached old item may learn again.
            rx.discard_pending();
            l.set_available(false);
            s.set_available(false);
            r.maintain(session.current(), false, 1);
            assert_eq!(shared.reads.get(), reads);
            assert_eq!(r.snapshot().0.purged, 1);
            events.reset();
            events.configured(true);
            events.set_alternate_setting(interface, 1);
            let fresh = session.current();
            l.bind_epoch(fresh);s.bind_epoch(fresh);
            assert!(session.mark_ready(fresh));
            r.maintain(fresh, true, 2);
            l.bind_epoch(fresh);l.set_available(true);
            s.set_available(true);
            drive(rx.wait_connection()).unwrap();
            assert!(l.take(fresh).is_none());
            assert!(s.take(fresh).is_none());
            let freshframe = ethernet([255; 6], mac(10), 60);
            push(shared, &batch(&[freshframe.clone()]));
            let f = Frame::copy_from(drive(rx.read_packet_ref()).unwrap()).unwrap();
            assert_eq!(f.data(), freshframe);
            crate::test_support::forward(&r,f, fresh, fresh, true, 2, &[(Id::T1s, &s), (Id::T1l, &l)]);
            assert_eq!(l.take(fresh).unwrap().frame.data(), freshframe);
            assert_eq!(s.take(fresh).unwrap().frame.data(), freshframe);
            assert_eq!(r.snapshot().0.learn, 2);
        });
    }
}

#[test]
fn isolated_real_receiver_enabled_suspend_cannot_spin_session_candidate_wait(){
 use crate::usb_session::{Session,UsbEvents};
 fixture(|rx,_,_,interface,endpoints,_| {
  let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);let mut cx=Context::from_waker(Waker::noop());
  {let mut candidate=pin!(session.wait_candidate());assert!(candidate.as_mut().poll(&mut cx).is_pending());events.configured(true);assert!(candidate.as_mut().poll(&mut cx).is_pending());events.set_alternate_setting(interface,1);assert_eq!(candidate.as_mut().poll(&mut cx),Poll::Ready(session.current()));}
  let old=session.current();assert!(session.mark_ready(old));drive(rx.wait_connection()).unwrap();events.suspended(true);assert_eq!(session.current()&1,0);
  // Actual NCM endpoint is still enabled: this alone is not the Session gate.
  {let mut connection=pin!(rx.wait_connection());assert_eq!(connection.as_mut().poll(&mut cx),Poll::Ready(Ok(())));}
  {let mut candidate=pin!(session.wait_candidate());for _ in 0..8{assert!(candidate.as_mut().poll(&mut cx).is_pending());}events.suspended(false);let fresh=session.current();assert_ne!(fresh,old);assert_eq!(candidate.as_mut().poll(&mut cx),Poll::Ready(fresh));}
  let fresh=session.current();assert!(session.mark_ready(fresh));session.report_failure(fresh);
        assert!(!session.mark_ready(fresh), "failed candidate cannot be acknowledged");
  {let mut candidate=pin!(session.wait_candidate());assert!(candidate.as_mut().poll(&mut cx).is_pending());events.reset();assert!(candidate.as_mut().poll(&mut cx).is_pending());events.configured(true);events.set_alternate_setting(interface,1);assert_eq!(candidate.as_mut().poll(&mut cx),Poll::Ready(session.current()));}
 });
}

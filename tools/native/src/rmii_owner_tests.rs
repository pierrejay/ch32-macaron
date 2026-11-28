use crate::test_support::FrameSink as Queue;
use crate::{
    forward::{Packet, Port, PortStats},
    frame::Frame,
    rmii_owner::{self, Error, Hardware},
    usb_session::{Session, UsbEvents},
};
use core::{
    cell::{Cell, RefCell},
    future::{Future, pending},
    pin::pin,
    task::{Context, Poll, Waker},
};
use embassy_usb::{Handler, types::InterfaceNumber};
use std::{collections::VecDeque, rc::Rc};
#[derive(Default)]
struct Wire {
    rx: RefCell<VecDeque<Vec<u8>>>,
    popped: Cell<usize>,
    own: Cell<bool>,
    tx: RefCell<Vec<Vec<u8>>>,
    tx_ready: Cell<bool>,
    // The next transmit finds a MAC reset begun since the probe and not completed.
    reset_unfinished: Cell<bool>,
    maintenance_calls: Cell<usize>,
    error: Cell<Option<u32>>,
    waker: RefCell<Option<Waker>>,
}
struct Mac(Rc<Wire>);
impl Hardware for Mac {
    fn failure(&mut self)->Option<Error> {self.0.maintenance_calls.set(self.0.maintenance_calls.get()+1);self.0.error.get().map(Error::Hardware)}
    fn register(&mut self, cx: &mut Context<'_>) {self.0.waker.replace(Some(cx.waker().clone()));}
    fn receive<T>(&mut self, _: &mut Context<'_>, consume: impl FnOnce(&[u8]) -> T) -> Option<T> {
        let bytes = self.0.rx.borrow_mut().pop_front()?;
        self.0.own.set(false);
        let result = consume(&bytes);
        self.0.popped.set(self.0.popped.get() + 1);
        self.0.own.set(true);
        Some(result)
    }
    fn ready_len(&mut self, _: &mut Context<'_>) -> Option<usize> {
        self.0.rx.borrow().front().map(Vec::len)
    }
    fn tx_ready(&mut self, _: &mut Context<'_>) -> bool {
        self.0.tx_ready.get()
    }
    fn transmit(&mut self, _: &mut Context<'_>, frame: &[u8]) -> bool {
        if !self.0.tx_ready.get() || self.0.reset_unfinished.replace(false) {
            return false;
        }
        self.0.tx.borrow_mut().push(frame.to_vec());
        true
    }
}
fn activate(events: &mut UsbEvents<'_>, session: &Session) {
    events.configured(true);
    events.set_alternate_setting(InterfaceNumber(1), 1);
    assert!(session.mark_ready(session.current()));

    assert_ne!(session.active(), 0);
}
#[test]
fn maintenance_advances_once_for_four_rx_descriptors_per_task_poll() {
    fixture(|session,_| {
        let stats=PortStats::new();let ingress=Port::<2>::new(&stats);let sink=Queue::new();
        let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());
        let link=rmii_owner::Link::new(true);let clocks=Cell::new(0);let publications=Cell::new(0);
        let mut owner=pin!(rmii_owner::run::<4,2>(&mut mac,session,&ingress,&sink,&link,
            || {clocks.set(clocks.get()+1);0}, |_| publications.set(publications.get()+1)));
        let mut cx=Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending()); // Arm the idle MAC and session wakers.
        let base=(wire.maintenance_calls.get(),clocks.get(),publications.get());
        for _ in 0..12 {wire.rx.borrow_mut().push_back(vec![9;60]);}
        for poll in 1..=3 {
            assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert_eq!(wire.popped.get(),4*poll);
            assert_eq!(wire.maintenance_calls.get()-base.0,poll,"sample failure and clear-on-read counters once per budget");
            assert_eq!(clocks.get()-base.1,poll);assert_eq!(publications.get()-base.2,poll);
        }
    });
}

#[test]
fn full_usb_queue_is_drained_and_own_returned_on_the_first_rx_poll() {
    let session = Session::new();
    let mut events = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);

    activate(&mut events, &session);
    let stats = PortStats::new();
    let ingress = Port::new(&stats);
    let queue = Queue::new();
    let wire = Rc::new(Wire::default());
    let mut mac = Mac(wire.clone());
    let counts = Cell::new([0; 4]);
    let link = rmii_owner::Link::new(true);
    let mut owner = pin!(rmii_owner::run::<4, 2>(
        &mut mac,
        &session,
        &ingress,
        &queue,
        &link,
        || 0,
        |c| counts.set(c)
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(owner.as_mut().poll(&mut cx).is_pending());
    for _ in 0..crate::test_support::MOCK_FRAMES {
        assert!(
            queue
                .try_send(Packet {
                    epoch: session.current(),
                    frame: Frame::copy_from(&[9; 60]).unwrap()
                })
                .is_ok()
        );
    }
    let copied_before = queue.pool().copied();
    wire.rx.borrow_mut().push_back(vec![7; 60]);
    assert!(owner.as_mut().poll(&mut cx).is_pending());
    assert_eq!(
        wire.popped.get(),
        1,
        "physical input must Drop immediately without pressure state"
    );
    assert!(wire.own.get(), "descriptor returned before await");
    assert_eq!(counts.get()[3], 1);
    assert_eq!(
        queue.pool().copied(),
        copied_before,
        "full USB cannot justify another payload copy"
    );
}

fn fixture(test: impl FnOnce(&Session, &mut UsbEvents<'_>)) {
    let session = Session::new();
    let mut events = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);

    activate(&mut events, &session);
    test(&session, &mut events);
}
#[test]
fn a_mac_reset_between_the_probe_and_the_copy_loses_the_frame_without_a_panic() {
    fixture(|session, _| {
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let queue = Queue::new();
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let counts = Cell::new([0; 4]);
        let link = rmii_owner::Link::new(true);
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &queue, &link, || 0, |c| counts.set(c)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        for tag in 1..=2 {
            let packet = Packet { epoch: session.current(), frame: Frame::copy_from(&[tag; 60]).unwrap() };
            assert_eq!(ingress.offer(packet, session.current(), 0), crate::forward::Admission::Accepted);
        }
        wire.tx_ready.set(true);
        wire.reset_unfinished.set(true);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(wire.tx.borrow().iter().map(|f| f[0]).collect::<Vec<_>>(), vec![2]);
        assert_eq!(counts.get()[0], 1, "only the frame sent is counted");
    });
}
#[test]
fn tx_waits_in_the_fifo_while_rx_keeps_draining_and_yields_by_four() {
    use crate::forward::Destination;
    fixture(|session, _events| {
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let queue = Queue::new();
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let counts = Cell::new([0; 4]);
        let link = rmii_owner::Link::new(true);
        let mut owner = pin!(rmii_owner::run::<4, 3>(
            &mut mac,
            session,
            &ingress,
            &queue,
            &link,
            || 0,
            |c| counts.set(c)
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        for tag in 1..=3 {
            assert_eq!(
                ingress.offer(
                    Packet {
                        epoch: session.current(),
                        frame: Frame::copy_from(&[tag; 60]).unwrap()
                    },
                    session.current(),
                    0
                ),
                crate::forward::Admission::Accepted
            );
        }
        for _ in 0..20 {
            wire.rx.borrow_mut().push_back(vec![7; 60]);
        }
        for _ in 0..6 {
            let before = wire.popped.get();
            assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert!(wire.popped.get() - before <= 4, "bounded physical quantum");
        }
        assert_eq!(wire.popped.get(), 20);
        assert_eq!(counts.get(), [0, crate::test_support::MOCK_FRAMES as u32, 0, 20-crate::test_support::MOCK_FRAMES as u32]);
        assert!(wire.tx.borrow().is_empty());
        assert_eq!(
            ingress.offer(
                Packet {
                    epoch: session.current(),
                    frame: Frame::copy_from(&[4; 60]).unwrap()
                },
                session.current(),
                0
            ),
            crate::forward::Admission::Full,
            "no private held TX frame"
        );
        wire.tx_ready.set(true);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(
            wire.tx.borrow().iter().map(|f| f[0]).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(counts.get()[0], 3);
        assert!(wire.own.get());
    });
}
#[test]
fn usb_change_retires_only_usb_tx_while_physical_rx_keeps_the_same_mac() {
    use crate::forward::{Destination,PHYSICAL_EPOCH};
    use crate::{routing::{Router,PhysicalSink},port::Port as Id};
    fixture(|session,events| {
        let router=Router::new();let queue=crate::forward::Queue::new();
        let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1l,other:None};
        let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);
        let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());let link = rmii_owner::Link::new(true);
        let counts=Cell::new([0;4]);
        let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,session,&ingress,&sink,&link,||0,|c|counts.set(c)));
        let mut cx=Context::from_waker(Waker::noop());assert!(owner.as_mut().poll(&mut cx).is_pending());
        let old=session.active();
        for tag in [old,PHYSICAL_EPOCH] {
            let mut frame=queue.pool().allocate_tx().unwrap();frame.append(&[7;60]);
            assert!(ingress.offer_slot(crate::forward::SlotPacket {epoch:tag,frame},tag).is_ok());
        }
        events.reset();events.configured(true);events.set_alternate_setting(InterfaceNumber(1),1);assert!(session.mark_ready(session.current()));let current=session.active();assert_ne!(old,current);
        let mut bytes=vec![0;60];bytes[..6].fill(255);bytes[6..12].copy_from_slice(&[2,0,0,0,0,7]);
        wire.rx.borrow_mut().push_back(bytes.clone());wire.tx_ready.set(true);
        for _ in 0..8 {assert!(owner.as_mut().poll(&mut cx).is_pending());}
        assert_eq!(stats.snapshot()[5],1,"only the old USB TX is stale");
        assert_eq!(wire.tx.borrow().len(),1,"physical TX continues on the existing MAC");
        assert_eq!(wire.popped.get(),1);assert!(wire.own.get());assert_eq!(counts.get()[3],0);
        let delivered=crate::test_support::drain_usb(&queue);
        if current!=0 {assert_eq!(delivered,[(current,bytes)]);}else {assert!(delivered.is_empty());}
        assert_eq!(stats.snapshot()[0],1);
    });
}
#[test]
fn invalid_lengths_are_counted_and_dropped_and_the_owner_goes_on() {
    fixture(|session, _| {
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let queue = Queue::new();
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let counts = Cell::new([0; 4]);
        let link = rmii_owner::Link::new(true);
        let mut owner = pin!(rmii_owner::run::<4, 3>(
            &mut mac,
            session,
            &ingress,
            &queue,
            &link,
            || 0,
            |c| counts.set(c)
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        // A runt and a frame longer than MAX_FRAME, as the MAC's 1536-byte buffers allow.
        wire.rx.borrow_mut().push_back(vec![0; 13]);
        wire.rx.borrow_mut().push_back(vec![0; crate::frame::MAX_FRAME + 1]);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(wire.popped.get(), 2);
        assert!(wire.own.get());
        assert_eq!(counts.get(), [0, 0, 2, 0]);
    });
}
#[test]
fn new_generation_is_not_admitted_until_the_physical_barrier_is_bound() {
    use crate::forward::{Admission};
    let stats = PortStats::new();
    let storage = crate::slot_port::Storage::<3>::without_reserve();
    let ingress = Port::with_storage(&storage,crate::frame_pool::test_pool(),&stats);
    ingress.set_available(true);
    let offer = |epoch| Packet {
        epoch,
        frame: Frame::copy_from(&[7; 60]).unwrap(),
    };
    assert_eq!(ingress.offer(offer(3), 3, 0), Admission::Unavailable);
    ingress.bind_epoch(3);
    assert_eq!(ingress.offer(offer(3), 3, 0), Admission::Accepted);
    assert_eq!(
        ingress.offer(offer(7), 7, 0),
        Admission::Unavailable,
        "old ready bit cannot admit the new epoch"
    );
    ingress.bind_epoch(0);
    ingress.set_available(false);
    assert_eq!(stats.snapshot()[6], 1);
    ingress.bind_epoch(7);
    ingress.set_available(true);
    assert_eq!(ingress.offer(offer(7), 7, 0), Admission::Accepted);
    assert!(ingress.take(7).is_some());
}
#[test]
fn each_carrier_publication_wakes_the_idle_owner_which_applies_it_and_checks_the_mac() {
    use std::sync::{Arc,atomic::{AtomicU32,Ordering}};
    struct Wake(AtomicU32);impl std::task::Wake for Wake {fn wake(self:Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}fn wake_by_ref(self:&Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}}
    fixture(|session,_| {
        let queue=Queue::new();let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);
        let link=rmii_owner::Link::new(true);
        let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());
        let count=Arc::new(Wake(AtomicU32::new(0)));let waker=Waker::from(count.clone());let mut cx=Context::from_waker(&waker);
        let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,session,&ingress,&queue,&link,||0,|_|{}));
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(stats.snapshot()[0],1,"carrier up opens the port");
        for (up,open) in [(false,0),(false,0),(true,1)] {
            let (wakes,checks)=(count.0.load(Ordering::Relaxed),wire.maintenance_calls.get());
            link.publish(up);
            assert_eq!(count.0.load(Ordering::Relaxed),wakes+1,"even an unchanged carrier wakes the owner");
            assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert_eq!(stats.snapshot()[0],open);
            assert_eq!(wire.maintenance_calls.get(),checks+1,"a quiet MAC is still checked on the PHY cadence");
        }
    });
}

#[cfg(switching)]
#[test]
fn real_owner_returns_own_learns_before_drop_and_never_builds_an_rx_frame_copy() {
    use crate::forward::Queue;
    use crate::{routing::{Router,PhysicalSink},port::Port as Id};
    for mode in 0..6 {
        fixture(|session,events| {
            let router=Router::new();router.maintain(session.current(),true,0);router.link(Id::T1s,true);
            let queue=Queue::new();let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1l,other:None};
            let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);let counts=Cell::new([0;4]);
            let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());let link = rmii_owner::Link::new(true);
            let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,session,&ingress,&sink,&link,||0,|c|counts.set(c)));
            let mut cx=Context::from_waker(Waker::noop());assert!(owner.as_mut().poll(&mut cx).is_pending());
            if mode==1 {assert_eq!(crate::test_support::fill_usb(&queue,session.current()),64);}
            let mut reserved=vec![];if mode==2 {while let Some(slot)=queue.pool().allocate() {reserved.push(slot);}}
            let mut bytes=vec![5;1514];bytes[..6].fill(255);bytes[6..12].copy_from_slice(&[2,0,0,0,0,2]);
            if mode==3 {
                let mut peer=vec![0;60];peer[..6].fill(255);peer[6..12].copy_from_slice(&[2,0,0,0,0,1]);
                router.decide_bytes(Id::T1s,&peer,session.current(),session.current(),true,0);bytes[..6].copy_from_slice(&[2,0,0,0,0,1]);
            }
            if mode==4 {events.reset();}
            if mode==5 {events.reset();link.publish(false);}
            let copied=queue.pool().copied();crate::frame::reset_copied_bytes();wire.rx.borrow_mut().push_back(bytes.clone());
            for _ in 0..8 {assert!(owner.as_mut().poll(&mut cx).is_pending());if wire.popped.get()==1 {break;}}
            assert_eq!(wire.popped.get(),1);assert!(wire.own.get());assert_eq!(crate::frame::copied_bytes(),0);
            assert_eq!(queue.pool().copied()-copied,0);
            assert_eq!(counts.get()[1],u32::from(mode==0 || mode==2));assert_eq!(counts.get()[3],u32::from(mode==1));
            // A frame received after its port went down (mode 5) is not learned.
            assert_eq!(router.snapshot().0.learn,match mode {3=>2,5=>0,_=>1});
            if mode==0 || mode==2 {assert_eq!(crate::test_support::drain_usb(&queue)[0].1,bytes);}
            drop(reserved);
        });
    }
}

#[cfg(switching)]
#[test]
fn full_usb_cannot_hide_an_invalid_frame_or_a_terminal_mac_fault() {
    use crate::forward::Queue;
    for hardware_fault in [false,true] {
        fixture(|session,_| {
            let queue=Queue::new();let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);let link = rmii_owner::Link::new(true);let counts=Cell::new([0;4]);
            let router=crate::routing::Router::new();router.maintain(session.current(),true,0);let sink=crate::routing::PhysicalSink {router:&router,queue:&queue,port:crate::port::Port::T1l,other:None};
            let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());
            let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,session,&ingress,&sink,&link,||0,|c|counts.set(c)));
            let mut cx=Context::from_waker(Waker::noop());assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert_eq!(crate::test_support::fill_usb(&queue,session.current()),64);
            let mut valid=vec![2;60];valid[..6].fill(255);wire.rx.borrow_mut().extend([valid,vec![3;13]]);
            if hardware_fault {wire.error.set(Some(0x55));}
            if hardware_fault {
                assert_eq!(owner.as_mut().poll(&mut cx),Poll::Ready(Error::Hardware(0x55)));
                assert_eq!(wire.popped.get(),0);assert_eq!(counts.get(),[0;4]);
            } else {
                // The valid frame is dropped for the full USB, the runt counted: neither stops the owner.
                assert!(owner.as_mut().poll(&mut cx).is_pending());
                assert_eq!(wire.popped.get(),2);assert_eq!(counts.get()[3],1);assert_eq!(counts.get()[2],1);
                assert!(wire.own.get());
            }
            assert_eq!(queue.len(),64);
            assert_eq!(router.snapshot().0.learn,u32::from(!hardware_fault));
        });
    }
}

#[test]
fn idle_linear_mac_owner_registers_a_waker_and_rx_needs_no_clock_advance() {
    use std::sync::{Arc,atomic::{AtomicU32,Ordering}};
    struct Wake(AtomicU32);impl std::task::Wake for Wake {fn wake(self:Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}fn wake_by_ref(self:&Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}}
    fixture(|session,_| {
        let queue=Queue::new();let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);let link = rmii_owner::Link::new(true);
        let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());let counts=Cell::new([0;4]);
        let count=Arc::new(Wake(AtomicU32::new(0)));let waker=Waker::from(count.clone());let mut cx=Context::from_waker(&waker);
        let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,session,&ingress,&queue,&link,||0,|c|counts.set(c)));
        assert!(owner.as_mut().poll(&mut cx).is_pending());assert!(wire.waker.borrow().is_some());
        wire.rx.borrow_mut().push_back(vec![7;60]);wire.waker.borrow().as_ref().unwrap().wake_by_ref();assert!(count.0.load(Ordering::Relaxed)>0);
        assert!(owner.as_mut().poll(&mut cx).is_pending());assert_eq!(counts.get()[1],1);assert_eq!(queue.len(),1);assert!(wire.own.get());
    });
}

#[cfg(switching)]
#[test]
fn real_mac_owner_publishes_carrier_and_discards_usb_copies_without_a_session() {
    use crate::forward::Queue;
    use crate::{routing::{Router,PhysicalSink},port::Port as Id};
    let session=Session::new();let router=Router::new();let queue=Queue::new();
    let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1l,other:None};
    let stats=PortStats::new();let ingress=Port::<3>::with_capacity(&stats);
    let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());let link = rmii_owner::Link::new(true);
    let mut owner=pin!(rmii_owner::run::<4,3>(&mut mac,&session,&ingress,&sink,&link,||0,|_|{}));
    let mut cx=Context::from_waker(Waker::noop());assert!(owner.as_mut().poll(&mut cx).is_pending());
    assert_eq!(stats.snapshot()[0],1);assert_eq!(session.active(),0);
    let mut frame=vec![0;60];frame[..6].fill(255);frame[6..12].copy_from_slice(&[2,0,0,0,0,1]);
    wire.rx.borrow_mut().push_back(frame);
    for _ in 0..4 {assert!(owner.as_mut().poll(&mut cx).is_pending());}
    assert_eq!(wire.popped.get(),1);assert!(wire.own.get());assert!(queue.is_empty());
    assert_eq!(router.snapshot().1.usb_off,[1,0]);
}

#[test]
fn four_descriptor_rx_turn_fits_usb_admission_before_the_consumer_runs() {
    use crate::forward::Queue;
    fixture(|session,_events| {
        let router=crate::routing::Router::new();router.link(crate::port::Port::T1l,true);
        let queue=Queue::new();let sink=crate::routing::PhysicalSink {
            router:&router,queue:&queue,port:crate::port::Port::T1l,other:None};
        let stats=PortStats::new();let ingress=Port::new(&stats);
        let wire=Rc::new(Wire::default());let mut mac=Mac(wire.clone());let link = rmii_owner::Link::new(true);
        let mut owner=pin!(rmii_owner::run::<4,2>(&mut mac,session,&ingress,&sink,&link,||0,|_|{}));
        let mut cx=Context::from_waker(Waker::noop());assert!(owner.as_mut().poll(&mut cx).is_pending());
        for tag in 0..8 {let mut frame=vec![0;60];frame[..6].fill(255);
            frame[6..12].copy_from_slice(&[2,0,0,0,0,1]);frame[59]=tag;wire.rx.borrow_mut().push_back(frame);}
        let mut next=0;
        while wire.popped.get()<8 {
            let before=wire.popped.get();assert!(owner.as_mut().poll(&mut cx).is_pending());
            assert_eq!(router.counters().usb_refused,0,"one RX turn must fit an empty USB queue");
            assert!(wire.popped.get()-before<=4,"the owner gives the USB a turn after at most four descriptors");
            for (_,bytes) in crate::test_support::drain_usb(&queue) {assert_eq!(bytes[59],next);next+=1;}
            assert!(wire.own.get());
        }
        assert_eq!(next,8);
    });
}
#[test]
fn frames_queued_through_a_short_mac_recovery_are_sent_when_the_owner_returns() {
    use crate::forward::{Admission, Destination};
    fixture(|session, _| {
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let queue = Queue::new();
        let wire = Rc::new(Wire::default());
        let link = rmii_owner::Link::new(true);
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut mac = Mac(wire.clone());
            let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &queue, &link, || 0, |_| {}));
            assert!(owner.as_mut().poll(&mut cx).is_pending());
            wire.error.set(Some(0x2000));
            assert_eq!(owner.as_mut().poll(&mut cx), Poll::Ready(Error::Hardware(0x2000)));
        }
        // During the recovery the port stays open: frames wait in its queue.
        wire.error.set(None);
        for tag in 1..=2 {
            let packet = Packet { epoch: session.current(), frame: Frame::copy_from(&[tag; 60]).unwrap() };
            assert_eq!(ingress.offer(packet, session.current(), 0), Admission::Accepted);
        }
        wire.tx_ready.set(true);
        let mut mac = Mac(wire.clone());
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &queue, &link, || 0, |_| {}));
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(wire.tx.borrow().iter().map(|f| f[0]).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(stats.snapshot()[6], 0, "nothing purged");
    });
}
#[cfg(not(switching))]
#[test]
fn a_bridge_keeps_a_frame_the_usb_cannot_take_yet_in_its_descriptor() {
    use crate::{port::Port as Id, routing::{PhysicalSink, Router}};
    fixture(|session, _| {
        let router = Router::new();
        let queue = crate::forward::Queue::new();
        let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1l, other: None };
        router.maintain(session.current(), true, 0);
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let link = rmii_owner::Link::new(true);
        let counts = Cell::new([0; 4]);
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &sink, &link, || 0, |c| counts.set(c)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        // Both NTBs full: the USB cannot take another full-size frame for now.
        while queue.try_send_bytes(&[9; 1514], session.active()).is_ok() {}
        let mut frame = vec![0; 1514];
        frame[..6].fill(255);
        wire.rx.borrow_mut().push_back(frame.clone());
        for _ in 0..4 {
            assert!(owner.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!((wire.popped.get(), counts.get()[3]), (0, 0), "kept in its descriptor, not dropped");
        // The sender gives an NTB back: the frame goes to the USB.
        drop(queue.try_take().unwrap());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!((wire.popped.get(), counts.get()[3]), (1, 0));
        let mut found = false;
        while let Some(ntb) = queue.try_take() {
            found |= ntb.as_ref().windows(frame.len()).any(|w| w == frame.as_slice());
        }
        assert!(found);
    });
}
// The USB takes nothing for RETENTION_MS: the frame kept in its descriptor is dropped, and the
// next ones at once until the USB has room again. The MAC sends meanwhile.
#[cfg(not(switching))]
#[test]
fn a_bridge_drops_the_kept_frame_after_retention_ms_and_sends_meanwhile() {
    use crate::{forward::PHYSICAL_EPOCH, port::Port as Id, routing::{PhysicalSink, Router}};
    fixture(|session, _| {
        let router = Router::new();
        let queue = crate::forward::Queue::new();
        let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1l, other: None };
        router.maintain(session.current(), true, 0);
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let wire = Rc::new(Wire::default());
        wire.tx_ready.set(true);
        let mut mac = Mac(wire.clone());
        let link = rmii_owner::Link::new(true);
        let counts = Cell::new([0; 4]);
        let now = Cell::new(0);
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &sink, &link, || now.get(), |c| counts.set(c)));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        while queue.try_send_bytes(&[9; 1514], session.active()).is_ok() {}
        let mut frame = vec![0; 1514];
        frame[..6].fill(255);
        wire.rx.borrow_mut().push_back(frame.clone());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(queue.stats().holds(), [1, 0, 0, 1]);
        // A frame for the wire goes out while the received one waits.
        let send = crate::usb_ingress::try_send_bytes(&ingress, &[5; 60], PHYSICAL_EPOCH, PHYSICAL_EPOCH);
        assert_eq!(send, crate::forward::Admission::Accepted);
        now.set(99);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!((wire.popped.get(), counts.get()[3], wire.tx.borrow().len()), (0, 0, 1));
        now.set(100);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!((wire.popped.get(), counts.get()[3]), (1, 1));
        assert_eq!(queue.stats().holds(), [1, 100, 1, 0]);
        // Still nothing sent by the USB: the next frame is dropped at once.
        wire.rx.borrow_mut().push_back(frame.clone());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!((wire.popped.get(), counts.get()[3]), (2, 2));
        // The USB sends an NTB: frames go to it again.
        drop(queue.try_take().unwrap());
        wire.rx.borrow_mut().push_back(frame.clone());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!((wire.popped.get(), counts.get()[3]), (3, 2));
        assert_eq!(queue.stats().holds(), [1, 100, 1, 0]);
    });
}
// No frame arrives and the USB stays full: the PHY's next publication gives the kept frame
// up once its deadline has passed.
#[cfg(not(switching))]
#[test]
fn a_link_publication_gives_up_the_kept_frame_past_its_deadline() {
    use crate::{port::Port as Id, routing::{PhysicalSink, Router}};
    use std::sync::{Arc, atomic::{AtomicU32, Ordering}};
    struct Wakes(AtomicU32);
    impl std::task::Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    fixture(|session, _| {
        let router = Router::new();
        let queue = crate::forward::Queue::new();
        let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1l, other: None };
        router.maintain(session.current(), true, 0);
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let link = rmii_owner::Link::new(true);
        let now = Cell::new(0);
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &sink, &link, || now.get(), |_| {}));
        let wakes = Arc::new(Wakes(AtomicU32::new(0)));
        let waker = Waker::from(wakes.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        while queue.try_send_bytes(&[9; 1514], session.active()).is_ok() {}
        let mut frame = vec![0; 1514];
        frame[..6].fill(255);
        wire.rx.borrow_mut().push_back(frame);
        for _ in 0..3 {
            assert!(owner.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(queue.stats().holds(), [1, 0, 0, 1]);
        let before = wakes.0.load(Ordering::Relaxed);
        now.set(100);
        assert_eq!(wakes.0.load(Ordering::Relaxed), before, "no timer of its own");
        link.publish(true);
        assert!(wakes.0.load(Ordering::Relaxed) > before, "the publication wakes the owner");
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(wire.popped.get(), 1);
        assert_eq!(queue.stats().holds(), [1, 100, 1, 0]);
    });
}
// A fault stops the owner while a frame waits for the USB: the wait ends with it, since the
// recovery drains the frame.
#[cfg(not(switching))]
#[test]
fn a_fault_ends_the_wait_of_the_frame_kept_for_the_usb() {
    use crate::{port::Port as Id, routing::{PhysicalSink, Router}};
    fixture(|session, _| {
        let router = Router::new();
        let queue = crate::forward::Queue::new();
        let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1l, other: None };
        router.maintain(session.current(), true, 0);
        let stats = PortStats::new();
        let ingress = Port::<3>::with_capacity(&stats);
        let wire = Rc::new(Wire::default());
        let mut mac = Mac(wire.clone());
        let link = rmii_owner::Link::new(true);
        let now = Cell::new(0);
        let mut owner = pin!(rmii_owner::run::<4, 3>(&mut mac, session, &ingress, &sink, &link, || now.get(), |_| {}));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        while queue.try_send_bytes(&[9; 1514], session.active()).is_ok() {}
        let mut frame = vec![0; 1514];
        frame[..6].fill(255);
        wire.rx.borrow_mut().push_back(frame);
        assert!(owner.as_mut().poll(&mut cx).is_pending());
        assert_eq!(queue.stats().holds(), [1, 0, 0, 1]);
        now.set(30);
        wire.error.set(Some(0x2000));
        assert_eq!(owner.as_mut().poll(&mut cx), Poll::Ready(Error::Hardware(0x2000)));
        assert_eq!(queue.stats().holds(), [1, 30, 0, 0]);
    });
}

use crate::tc6_status::Diagnostic;
use crate::test_support::FrameSink as Queue;
use crate::{
    forward::{Destination, Packet, PortStats},
    frame::Frame,
    ncn_init::Port,
    slot_port::{self, Storage},
    tc6_frames::{DataBuffers, Engine, Error as FrameError},
    tc6_owner::{self, Clock, Hardware},
    tc6_wire::{CHUNK, PAYLOAD, odd_parity},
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
fn footer(rca: u8, extra: u32) -> [u8; CHUNK] {
    let mut b = [0; CHUNK];
    b[..60].fill(7);
    b[PAYLOAD..].copy_from_slice(
        &odd_parity((1 << 29) | ((rca as u32) << 24) | (31 << 1) | extra).to_be_bytes(),
    );
    b
}
fn frame(rca: u8, extra: u32) -> [u8; CHUNK] {
    footer(rca, (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8) | extra)
}
struct Wire {
    script: RefCell<VecDeque<[u8; CHUNK]>>,
    sizes: RefCell<Vec<usize>>,
    tx: RefCell<Vec<u32>>,
    irq: Cell<bool>,
    reads: Cell<u32>,
    writes: Cell<u32>,
    fail: Cell<bool>,
    defer: Cell<bool>,
    gate: Cell<bool>,
    status: Cell<u32>,
    now: Cell<u64>,
    boots: Cell<u32>,
    policies: RefCell<Vec<[u32;5]>>,
    init_failures: Cell<u32>,
    init_timeout: Cell<bool>,
    owner_address: Cell<usize>,
}
impl Wire {
    fn new(script: impl IntoIterator<Item = [u8; CHUNK]>) -> Rc<Self> {
        Rc::new(Self {
            script: RefCell::new(script.into_iter().collect()),
            sizes: RefCell::new(vec![]),
            tx: RefCell::new(vec![]),
            irq: Cell::new(false),
            reads: Cell::new(0),
            writes: Cell::new(0),
            fail: Cell::new(false),
            defer: Cell::new(false),
            gate: Cell::new(false),
            status: Cell::new(8),
            now: Cell::new(0),boots:Cell::new(0),policies:RefCell::new(vec![]),
            init_failures:Cell::new(0),init_timeout:Cell::new(false),owner_address:Cell::new(0),
        })
    }
}
struct Hw(Rc<Wire>);
impl Port for Hw {
    type Error = ();
    fn read(&mut self, map: u8, address: u16) -> Result<u32, ()> {
        self.0.reads.set(self.0.reads.get() + 1);
        Ok(if map == 0 {
            self.0.status.get()
        } else {
            match address {
                0xca00 => 0x0a10,
                0xca01 => 0x8000,
                0xca02 => 0x0300,
                0xca03 => 0x8000,
                0xca04 => 24,
                0xca05 => 128,
                _ => 0,
            }
        })
    }
    fn write(&mut self, _: u8, _: u16, _: u32) -> Result<(), ()> {
        self.0.writes.set(self.0.writes.get() + 1);
        Ok(())
    }
    fn transient_reply(_: &()) -> bool {
        false
    }
    async fn delay(&mut self, ms: u64) { embassy_futures::yield_now().await;self.0.now.set(self.0.now.get()+ms); }
    fn now_ms(&self) -> u64 { self.0.now.get() }
    fn reset(&mut self, _: bool) {
        panic!("no runtime reset")
    }
    fn reset_low(&self) -> bool {
        false
    }
}
impl Hardware for Hw {
    fn irq_asserted(&self) -> bool {
        self.0.irq.get()
    }
    async fn wait_irq_low(&mut self) {
        core::future::poll_fn(|_| {
            if self.0.irq.get() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
    async fn exchange(
        &mut self,
        tx: &[u8],
        rx: &mut [u8],
    ) -> Result<(), ()> {
        self.0.sizes.borrow_mut().push(tx.len() / CHUNK);
        for h in tx.chunks_exact(CHUNK) {
            self.0
                .tx
                .borrow_mut()
                .push(u32::from_be_bytes(h[..4].try_into().unwrap()));
        }
        if self.0.defer.replace(false) {
            self.0.gate.set(true);
            core::future::poll_fn(|_| {
                if self.0.gate.get() {
                    Poll::Pending
                } else {
                    Poll::Ready(())
                }
            })
            .await;
        }
        if self.0.fail.get() {
            return Err(());
        }
        for chunk in rx.chunks_exact_mut(CHUNK) {
            chunk.copy_from_slice(
                &self
                    .0
                    .script
                    .borrow_mut()
                    .pop_front()
                    .unwrap_or_else(|| footer(0, 0)),
            );
        }
        Ok(())
    }
}
struct Time(Cell<u64>);
impl Clock for Time {
    fn now_us(&self) -> u64 {
        self.0.set(self.0.get() + 10);
        self.0.get()
    }
    async fn idle(&self) {
        pending::<()>().await;
    }
}
fn ready(session: &Session) {
    let reopening=session.current()!=0;
    let mut h = UsbEvents::new(session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);

    h.configured(true);
    h.set_alternate_setting(InterfaceNumber(1), 1);
    assert!(session.mark_ready(session.current()));

    if false && reopening {assert_eq!(session.active(),0);}else {assert_ne!(session.active(),0);}
}
fn poll<F: Future>(f: core::pin::Pin<&mut F>) -> Poll<F::Output> {
    f.poll(&mut Context::from_waker(Waker::noop()))
}
#[test]
fn whole_returned_lot_drops_full_usb_without_stalling_and_checks_exst_once() {returned_lot(true);}
#[test]
fn whole_returned_lot_fits_empty_usb_queue_without_artificial_drops() {returned_lot(false);}
fn returned_lot(full:bool) {
    use crate::forward::Queue;
    let session = Session::new();
    ready(&session);
    let sink = Queue::new();
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, sink.pool(),&stats);
    let wire = Wire::new([footer(0, 0)]);
    wire.irq.set(true); // The barrier must first observe high IRQ.
    wire.irq.set(false);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, sink.pool());
    let mut buffers = DataBuffers::new();
    let time = Time(Cell::new(0));
    let publications = Cell::new(0);
    #[cfg(feature = "t1s")]
    let control = crate::plca::Control::new();
    let time = Time(Cell::new(0));
    {
        let mut run = pin!(tc6_owner::run(
            &mut hw,
            &mut engine,
            &mut buffers,
            &session,
            &port,
            &sink,
            &time,
            #[cfg(feature = "t1s")]
            &control,
            |_| publications.set(publications.get() + 1)
        ));
        for _ in 0..4 {
            assert!(poll(run.as_mut()).is_pending());
            if stats.snapshot()[0] == 1 {
                break;
            }
        }
        assert_eq!(stats.snapshot()[0], 1);
        if full {assert_eq!(crate::test_support::fill_usb(&sink,session.active()),64);}
        wire.script.borrow_mut().extend(
            [footer(8, 0)]
                .into_iter()
                .chain((0..8).map(|i| frame(7 - i, 1 << 31))),
        );
        wire.irq.set(true);
        for _ in 0..2 {
            assert!(poll(run.as_mut()).is_pending());
        }
        wire.irq.set(false);
    }
    assert_eq!(
        &wire.sizes.borrow()[wire.sizes.borrow().len() - 2..],
        &[1, 8]
    );
    assert_eq!(engine.counters().rx_frames,if full {0}else{8});
    assert_eq!(engine.counters().rx_dropped,if full {8}else{0});
    let queued=if full {64}else{8};
    assert_eq!(sink.len(),queued);assert_eq!(sink.pool().in_use(),0);
    assert_eq!(wire.reads.get(), 1);
    assert_eq!(wire.writes.get(), 1);
    #[cfg(feature = "t1s")]
    assert_eq!(engine.counters().rxboe_isolated_reads, 1);
    assert!(!engine.extended_status());
    assert!(engine.fault().is_none());
    assert_eq!(publications.get() as usize, wire.sizes.borrow().len());
}
#[test]
fn session_change_during_dma_keeps_old_rx_in_its_session_and_finishes_old_tx_once() {
    let session = Session::new();
    ready(&session);
    let old = session.active();
    let sink = Queue::new();
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, sink.pool(),&stats);
    let wire = Wire::new([footer(0, 0)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, sink.pool());
    let mut buffers = DataBuffers::new();
    #[cfg(feature = "t1s")]
    let control = crate::plca::Control::new();
    let time = Time(Cell::new(0));
    {
        let mut run = pin!(tc6_owner::run(
            &mut hw,
            &mut engine,
            &mut buffers,
            &session,
            &port,
            &sink,
            &time,
            #[cfg(feature = "t1s")]
            &control,
            |_| {}
        ));
        for _ in 0..4 {
            assert!(poll(run.as_mut()).is_pending());
            if stats.snapshot()[0] == 1 {
                break;
            }
        }
        assert_eq!(stats.snapshot()[0], 1);
        wire.script.borrow_mut().extend([frame(0, 0), footer(0, 0)]);
        assert_eq!(
            port.offer(
                Packet {
                    epoch: old,
                    frame: Frame::copy_from(&[3; 60]).unwrap()
                },
                old,
                0
            ),
            crate::forward::Admission::Accepted
        );
        wire.defer.set(true);
        assert!(poll(run.as_mut()).is_pending());
        assert!(wire.gate.get());
        let mut h = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        h.reset();
        ready(&session);
        assert_ne!(session.active(), old);
        wire.gate.set(false);
        for _ in 0..5 {
            assert!(poll(run.as_mut()).is_pending());
        }
    }
    assert_eq!(engine.counters().tx_frames, 1);
    assert_eq!(engine.counters().tx_lost, 0);
    // The frame read during the change keeps the session it was read in, so the new host
    // never gets it: the USB sender drops a copy of another session.
    assert_eq!(engine.counters().rx_frames, 1);
    let copy = sink.try_receive().expect("the copy of the old session");
    assert_eq!(copy.epoch, old);
    drop(copy);
    assert!(sink.is_empty());
    assert_eq!(
        wire.tx
            .borrow()
            .iter()
            .filter(|h| **h & (1 << 21) != 0)
            .count(),
        1
    );
    assert_eq!(stats.snapshot()[0], u32::from(session.active()!=0));
    assert_eq!(sink.pool().in_use(), 0);
}
#[test]
fn failed_data_preserves_first_fault_and_frees_tx_once() {
    let session = Session::new();
    ready(&session);
    let sink = Queue::new();
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, sink.pool(),&stats);
    let wire = Wire::new([footer(0, 0)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, sink.pool());
    let mut buffers = DataBuffers::new();
    #[cfg(feature = "t1s")]
    let control = crate::plca::Control::new();
    let time = Time(Cell::new(0));
    {
        let mut run = pin!(tc6_owner::run(
            &mut hw,
            &mut engine,
            &mut buffers,
            &session,
            &port,
            &sink,
            &time,
            #[cfg(feature = "t1s")]
            &control,
            |_| {}
        ));
        for _ in 0..4 {
            assert!(poll(run.as_mut()).is_pending());
            if stats.snapshot()[0] == 1 {
                break;
            }
        }
        assert_eq!(stats.snapshot()[0], 1);
        assert_eq!(
            port.offer(
                Packet {
                    epoch: session.active(),
                    frame: Frame::copy_from(&[3; 60]).unwrap()
                },
                session.active(),
                0
            ),
            crate::forward::Admission::Accepted
        );
        wire.fail.set(true);
        assert_eq!(poll(run.as_mut()), Poll::Ready(Err(Diagnostic { state: 0x44, detail: 0 })));
    }
    assert_eq!(engine.fault(), Some(FrameError::Unsynchronized));
    assert_eq!(engine.counters().tx_lost, 1);
    engine.transport_failed();
    assert_eq!(engine.counters().tx_lost, 1);
    assert_eq!(sink.pool().in_use(), 0);
    assert_eq!(wire.sizes.borrow().last(), Some(&1));
}

#[cfg(feature = "t1s")]
#[test]
fn queued_admin_is_served_after_the_lot_and_ack_even_with_low_irq_and_no_usb() {
    let session = Session::new();
    let sink = Queue::new();
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, sink.pool(),&stats);
    let wire = Wire::new([footer(0, 1 << 31)]);
    wire.irq.set(true);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, sink.pool());
    let mut buffers = DataBuffers::new();
    let control = crate::plca::Control::new();
    control.owner_ready();
    let id = control.submit(crate::plca::Request::Read).unwrap();
    let time = Time(Cell::new(0));
    {
        let mut run = pin!(tc6_owner::run(
            &mut hw,
            &mut engine,
            &mut buffers,
            &session,
            &port,
            &sink,
            &time,
            &control,
            |_| {}
        ));
        // The read yields after each of its six register accesses: the reply
        // comes on the seventh owner turn, before any further data lot.
        let mut reply = pin!(control.completed(id));
        let mut turns = 0;
        let snapshot = loop {
            assert!(poll(run.as_mut()).is_pending());
            turns += 1;
            if let Poll::Ready(result) = poll(reply.as_mut()) {
                break result.expect("request refused");
            }
            assert!(turns < 7, "request stalled");
        };
        assert_eq!(turns, 7);
        assert!(snapshot.config.enabled);
        assert_eq!(snapshot.config.id, 0);
    }
    assert_eq!(wire.sizes.borrow().len(), 1);
    assert_eq!(wire.writes.get(), 1);
    assert_eq!(wire.reads.get(), 7);
    assert_eq!(engine.counters().rxboe_isolated_reads, 1);
    assert!(engine.fault().is_none());
}

#[cfg(switching)]
#[test]
fn physical_sink_learns_before_full_drop_rejects_known_other_port_and_observes_retired_sources_once() {
    use crate::forward::Queue;
    use crate::{routing::{Router,PhysicalSink},port::Port as Id};
    for mode in 0..6 {
        let session=Session::new();ready(&session);let queue=Queue::new();let router=Router::new();router.maintain(session.current(),true,0);router.link(Id::T1s,true);router.link(Id::T1l,true);
        let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1s,other:None};
        let stats=PortStats::new();let storage=Storage::<3>::without_reserve();let port=slot_port::Port::with_storage(&storage,queue.pool(),&stats);
        let wire=Wire::new([footer(0,0)]);let mut hw=Hw(wire.clone());let mut engine=Engine::with_pool(31,queue.pool());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
        #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
        let mut reserved=vec![];
        {
            let mut owner=pin!(tc6_owner::run(&mut hw,&mut engine,&mut buffers,&session,&port,&sink,&time,#[cfg(feature = "t1s")] &control,|_|{}));
            for _ in 0..4 {assert!(poll(owner.as_mut()).is_pending());if stats.snapshot()[0]==1 {break;}}
            if mode==1 || mode==4 {assert_eq!(crate::test_support::fill_usb(&queue,session.current()),64);}
            if mode==5 {while let Some(slot)=queue.pool().allocate() {reserved.push(slot);}}
            let mut c=frame(0,0);c[..6].fill(255);c[6..12].copy_from_slice(&[2,0,0,0,0,2]);
            if mode==2 {let mut p=[0;60];p[..6].fill(255);p[6..12].copy_from_slice(&[2,0,0,0,0,1]);router.decide_bytes(Id::T1l,&p,session.current(),session.current(),true,0);c[..6].copy_from_slice(&[2,0,0,0,0,1]);}
            if mode==3 {router.decide_bytes(Id::T1l,&c[..60],session.current(),session.current(),true,0);let mut h=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);h.reset();}
            wire.script.borrow_mut().push_back(c);wire.irq.set(true);
            for _ in 0..6 {assert!(poll(owner.as_mut()).is_pending());if wire.script.borrow().is_empty() {break;}}
            wire.irq.set(false);
            if mode==4 {
                router.decide_bytes(Id::T1l,&c[..60],session.current(),session.current(),true,0);
                let mut h=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);h.reset();
                for _ in 0..3 {assert!(poll(owner.as_mut()).is_pending());}
            }
        }
        assert_eq!(engine.counters().rx_frames,u32::from(mode==0));assert_eq!(engine.counters().rx_dropped,u32::from(mode==1||mode==4||mode==5));
        assert_eq!(router.snapshot().0.learn,if mode==2 {2}else{1});
        assert!(engine.fault().is_none());assert_eq!(queue.len(),if mode==0 {1}else if mode==1||mode==4 {64}else {0});
        #[cfg(feature = "t1s")] assert_eq!(engine.counters().rx_full_drops,u32::from(mode==1||mode==4||mode==5));
        if mode==3 || mode==4 {

            let mut query=[0;60];query[..6].copy_from_slice(&[2,0,0,0,0,2]);query[6..12].copy_from_slice(&[2,0,0,0,0,9]);
            assert_eq!(router.decide_bytes(Id::Usb,&query,9,9,true,1),if mode==3 {Id::T1s.bit()}else{Id::T1l.bit()});
        }
    }
}

#[cfg(switching)]
#[test]
fn lateral_tc6_assembly_survives_usb_generation_change_without_copying_to_new_usb() {
    use crate::forward::Queue;
    use crate::{routing::{Router,PhysicalSink,Upstream},port::Port as Id,switch::Mode};
    for (reopen,flood,during_dma) in [(false,false,false),(true,false,false),(false,true,false),(true,true,false),(false,false,true),(true,true,true)] {
        let session=Session::new();ready(&session);let queue=Queue::new();let router=Router::new();
        router.set_mode(Mode::Transparent);router.link(Id::T1s,true);router.link(Id::T1l,true);
        let tx_stats=PortStats::new();let other=slot_port::Port::<10>::with_capacity(&tx_stats);
        let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1s,other:Some(&other)};
        other.bind_epoch(crate::forward::PHYSICAL_EPOCH);other.set_available(true);
        let stats=PortStats::new();let ingress=slot_port::Port::<10>::with_capacity(&stats);
        let wire=Wire::new([]);let mut hw=Hw(wire.clone());let mut engine=Engine::with_pool(31,queue.pool());
        let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
        #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
        let mut bytes=[7;128];bytes[..6].copy_from_slice(&[2,0,0,0,0,1]);bytes[6..12].copy_from_slice(&[2,0,0,0,0,2]);
        let mut learned=[0;60];learned[6..12].copy_from_slice(&bytes[..6]);router.observe_discarded_bytes(Id::T1l,&learned,0);
        if flood {bytes[..6].fill(255);}
        {
            let mut run=pin!(tc6_owner::run(&mut hw,&mut engine,&mut buffers,&session,&ingress,&sink,&time,
                #[cfg(feature = "t1s")] &control,|_|{}));
            for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());}
            let mut start=footer(0,(1<<21)|(1<<20));start[..64].copy_from_slice(&bytes[..64]);
            wire.script.borrow_mut().push_back(start);wire.irq.set(true);
            assert!(poll(run.as_mut()).is_pending());assert!(wire.script.borrow().is_empty());
            let mut end=footer(0,(1<<21)|(1<<14)|(63<<8));end[..64].copy_from_slice(&bytes[64..]);
            if during_dma {wire.script.borrow_mut().push_back(end);wire.defer.set(true);assert!(poll(run.as_mut()).is_pending());assert!(wire.gate.get());}
            let mut events=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);events.reset();
            if reopen {ready(&session);}
            other.bind_epoch(crate::forward::PHYSICAL_EPOCH);
            if during_dma {wire.gate.set(false);}else{wire.script.borrow_mut().push_back(end);}
            for _ in 0..8 {assert!(poll(run.as_mut()).is_pending());if wire.script.borrow().is_empty(){wire.irq.set(false);}}
            let packet=other.take(crate::forward::PHYSICAL_EPOCH).expect("USB change discarded a physical frame");
            assert_eq!(packet.frame.data(),&bytes[..124]);assert!(queue.is_empty(),"old assembly leaked to the new USB session");
        }
        assert_eq!(engine.counters().rx_invalid,0);
    }
}

#[test]
fn t1s_waiting_for_credits_keeps_physical_tx_but_retires_old_usb_tx() {
    use crate::forward::Queue;
    use crate::{routing::{Router,PhysicalSink},port::Port as Id,forward::{PHYSICAL_EPOCH,SlotPacket}};
    for physical in [false,true] {
        let session=Session::new();ready(&session);let queue=Queue::new();let router=Router::new();
        let sink=PhysicalSink {router:&router,queue:&queue,port:Id::T1s,other:None};
        let stats=PortStats::new();let port=slot_port::Port::<10>::with_capacity(&stats);
        let mut empty=footer(0,0);empty[64..].copy_from_slice(&odd_parity(1<<29).to_be_bytes());
        let wire=Wire::new([empty]);let mut hw=Hw(wire.clone());let mut engine=Engine::with_pool(0,queue.pool());
        let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
        #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
        {
            let mut run=pin!(tc6_owner::run(&mut hw,&mut engine,&mut buffers,&session,&port,&sink,&time,
                #[cfg(feature = "t1s")] &control,|_|{}));
            assert!(poll(run.as_mut()).is_pending());
            let epoch=if physical {PHYSICAL_EPOCH}else{session.active()};
            let mut frame=queue.pool().allocate_tx().unwrap();frame.append(&[7;60]);
            assert!(port.offer_slot(SlotPacket {epoch,frame},epoch).is_ok());
            wire.script.borrow_mut().push_back(empty);assert!(poll(run.as_mut()).is_pending());
            let mut events=UsbEvents::new(&session,InterfaceNumber(1),[0x03.into(),0x84.into()]);events.reset();
            for _ in 0..5 {assert!(poll(run.as_mut()).is_pending());}
        }
        assert_eq!(engine.counters().tx_frames,u32::from(physical));
        assert_eq!(engine.counters().tx_lost,u32::from(!physical));
    }
}

#[test]
fn permanent_t1s_task_keeps_hardware_after_a_data_fault_instead_of_returning() {
    let session=Session::new();ready(&session);let sink=Queue::new();
    let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
    let port=slot_port::Port::with_storage(&storage,sink.pool(),&stats);
    let wire=Wire::new([]);wire.fail.set(true);let mut hw=Hw(wire.clone());
    let mut engine=Engine::with_pool(31,sink.pool());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
    #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
    let mut run=pin!(crate::tc6_recovery::run(&mut hw,&mut buffers,&session,&port,&sink,&time,
        #[cfg(feature = "t1s")] &control, |_,_,_,_|{}));
    assert!(poll(run.as_mut()).is_pending(),"the permanent task must retain its owner and enter bounded recovery");
}

impl crate::tc6_recovery::Hardware for Hw {
    async fn initialize_in_place(&mut self, previous:Option<&crate::ncn_init::Report>,words:&[u32;5])
        -> Result<crate::ncn_init::Report,Diagnostic>
    {
        assert!(!self.0.gate.get(),"reset while DATA still pending");
        let address=self as *const _ as usize;
        if self.0.owner_address.get()==0 {self.0.owner_address.set(address);}else{assert_eq!(address,self.0.owner_address.get());}
        self.0.boots.set(self.0.boots.get()+1);self.0.policies.borrow_mut().push(*words);
        if self.0.init_timeout.replace(false) {
            embassy_time::Timer::after_millis(1102).await;
            return Err(Diagnostic::new(Diagnostic::INIT_FAILED,2));
        }
        self.0.now.set(self.0.now.get()+102);
        if self.0.init_failures.get()!=0 {self.0.init_failures.set(self.0.init_failures.get()-1);return Err(Diagnostic::new(Diagnostic::INIT_FAILED,3));}
        if previous.is_some() {self.0.fail.set(false);}
        Ok(crate::ncn_init::Report {phy:0xbc0189a1,tweak:0x2ca0,dio:0x8e60,status_at_reset:0x40,
            buffer_status:0x1f00,startup_replies:0,reset_samples:3})
    }
}

#[test]
fn linear_recovery_waits_for_data_cleanup_keeps_first_fault_and_never_replays_tx() {
    use crate::tc6_recovery;
    for (fail_retry,retire_session) in [(false,false),(true,false),(false,true)] {
        let session=Session::new();ready(&session);let epoch=session.active();let sink=Queue::new();
        let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
        let port=slot_port::Port::with_storage(&storage,sink.pool(),&stats);
        let mut completed=sink.pool().allocate().unwrap();completed.append(&[9;60]);
        assert!(sink.try_send_slot(crate::forward::SlotPacket {epoch,frame:completed}).is_ok());
        let wire=Wire::new([]);let mut hw=Hw(wire.clone());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
        let latest=Cell::new((0,0,crate::tc6_frames::Counters::default()));
        #[cfg(feature = "t1s")]let control=crate::plca::Control::new();
        {
            let mut run=pin!(tc6_recovery::run(&mut hw,&mut buffers,&session,&port,&sink,&time,
                #[cfg(feature = "t1s")]&control,|state,detail,engine,_|latest.set((state,detail,engine.counters()))));
            for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());if stats.snapshot()[0]==1 {break;}}
            assert_eq!(stats.snapshot()[0],1);assert_eq!(wire.boots.get(),1);
            let mut tx=sink.pool().allocate_tx().unwrap();tx.append(&[7;1514]);
            assert!(port.offer_slot(crate::forward::SlotPacket {epoch,frame:tx},epoch).is_ok());
            wire.fail.set(true);wire.defer.set(true);assert!(poll(run.as_mut()).is_pending());
            assert!(wire.gate.get());assert_eq!(wire.boots.get(),1);
            #[cfg(feature = "t1s")]
            let id=control.submit(crate::plca::Request::Set(crate::plca::Config {enabled:true,id:0,nodes:3,..crate::plca::Config::DEFAULT})).unwrap();
            if retire_session {session.report_failure(epoch);}
            wire.init_failures.set(u32::from(fail_retry));wire.gate.set(false);
            assert!(poll(run.as_mut()).is_pending());assert_eq!(stats.snapshot()[0],0);
            for _ in 0..12 {assert!(poll(run.as_mut()).is_pending());if wire.boots.get()>=2+u32::from(fail_retry)&&latest.get().0==2 {break;}}
            assert_eq!(wire.boots.get(),2+u32::from(fail_retry));assert_eq!(latest.get().0,2);
            assert_eq!(latest.get().2.tx_lost,1);assert_eq!(latest.get().2.tx_frames,0);assert_eq!(sink.len(),1);
            #[cfg(feature = "t1s")]
            {
                let d=control.recovery.snapshot();assert_eq!(d.first_state,0x44);assert_eq!(d.completed,1);
                assert_eq!(d.attempts,1+u32::from(fail_retry));assert_eq!(d.last_ms,if fail_retry {404}else{202});
                // The request failed: recovery applies the previous configuration, not it.
                assert_eq!(wire.policies.borrow().last(),Some(&crate::plca::Config::DEFAULT.words()));
                let mut reply=pin!(control.completed(id));assert!(matches!(poll(reply.as_mut()),Poll::Ready(Err(e))if e.kind==crate::plca::Kind::Unavailable));
            }
            if !retire_session {
                for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());if stats.snapshot()[0]==1 {break;}}
                let mut fresh=sink.pool().allocate_tx().unwrap();fresh.append(&[5;60]);
                assert!(port.offer_slot(crate::forward::SlotPacket {epoch,frame:fresh},epoch).is_ok());
                for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());if latest.get().2.tx_frames==1 {break;}}
                assert_eq!(latest.get().2.tx_frames,1);
            }else{assert_eq!(session.active(),0);assert_eq!(stats.snapshot()[0],1,"a USB failure does not stop the physical port");}
            let headers=wire.tx.borrow();assert_eq!(headers.iter().filter(|h|*h&(1<<20)!=0).count(),if retire_session {1}else{2});
        }
        let mut packet=pin!(sink.receive());let Poll::Ready(packet)=poll(packet.as_mut())else{panic!()};assert_eq!(packet.frame.data(),&[9;60]);
    }
}

#[test]
fn a_failed_initial_bootstrap_retries_without_exposing_a_false_healthy_port() {
    let session=Session::new();ready(&session);let sink=Queue::new();let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
    let port=slot_port::Port::with_storage(&storage,sink.pool(),&stats);let wire=Wire::new([]);wire.init_failures.set(1);
    let mut hw=Hw(wire.clone());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));let last=Cell::new(0);
    #[cfg(feature = "t1s")]let control=crate::plca::Control::new();
    let mut run=pin!(crate::tc6_recovery::run(&mut hw,&mut buffers,&session,&port,&sink,&time,
        #[cfg(feature = "t1s")]&control,|state,_,_,_|last.set(state)));
    assert!(poll(run.as_mut()).is_pending());assert_eq!(stats.snapshot()[0],0);assert_eq!(wire.boots.get(),1);
    for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());if stats.snapshot()[0]==1 {break;}}
    assert_eq!(wire.boots.get(),2);assert_eq!(last.get(),2);assert_eq!(stats.snapshot()[0],1);
    #[cfg(feature = "t1s")]
    {let s=control.recovery.snapshot();assert_eq!((s.attempts,s.completed,s.first_state,s.first_detail,s.last_ms),(1,1,0x10,3,304));}
}


#[test]
fn bootstrap_and_saved_plca_are_serviced_before_any_usb_configuration() {
    let session=Session::new();let sink=Queue::new();let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
    let port=slot_port::Port::with_storage(&storage,sink.pool(),&stats);let wire=Wire::new([]);
    let mut hw=Hw(wire.clone());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));let last=Cell::new(0);
    #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
    #[cfg(feature = "t1s")] assert!(control.load(crate::plca::Config::from_bytes([1,0,3,24,0,128])));
    let mut run=pin!(crate::tc6_recovery::run(&mut hw,&mut buffers,&session,&port,&sink,&time,
        #[cfg(feature = "t1s")] &control,|state,_,_,_|last.set(state)));
    for _ in 0..4 {assert!(poll(run.as_mut()).is_pending());}
    assert_eq!(session.active(),0);assert_eq!(wire.boots.get(),1);assert_eq!(last.get(),2);
    #[cfg(feature = "t1s")] assert_eq!(wire.policies.borrow()[0],control.desired_words());
}

#[test]
fn watchdog_stays_healthy_during_bootstrap_timeouts_and_recovery_without_usb() {
    use crate::system::{Progress,State};
    let session=Session::new();let sink=Queue::new();let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
    let port=slot_port::Port::with_storage(&storage,sink.pool(),&stats);let wire=Wire::new([]);
    wire.init_timeout.set(true);
    let mut hw=Hw(wire.clone());let mut buffers=DataBuffers::new();let time=Time(Cell::new(0));
    #[cfg(feature = "t1s")] let control=crate::plca::Control::new();
    let start=embassy_time::Instant::now();
    let now=||start.elapsed().as_millis() as u32;
    let heartbeat=Cell::new(Progress {state:State::Starting,last:0});
    let state=Cell::new(0);
    let mut run=pin!(crate::tc6_recovery::run(&mut hw,&mut buffers,&session,&port,&sink,&time,
        #[cfg(feature = "t1s")] &control,|value,_,_,_| {
            heartbeat.set(Progress {state:State::Running,last:now()});state.set(value);
        }));
    for recovering in [false,true] {
        if recovering {wire.irq.set(true);wire.fail.set(true);wire.init_timeout.set(true);}
        let deadline=now()+4000;
        loop {
            assert!(poll(run.as_mut()).is_pending());
            assert!(heartbeat.get().healthy(now()),"watchdog became stale during bounded NCN wait (recovery={recovering})");
            assert!(now()<deadline,"bootstrap stopped retrying");
            if state.get()==2 && wire.boots.get()>=if recovering {4}else{2} {break;}
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(session.active(),0);
    }
    assert_eq!(wire.boots.get(),4);
    #[cfg(feature = "t1s")]
    assert_eq!((control.recovery.snapshot().attempts,control.recovery.snapshot().completed),(3,2));
}
#[cfg(not(switching))]
#[test]
fn a_bridge_keeps_the_frame_its_usb_refuses_and_reads_the_rest_of_the_lot_after_it() {
    use crate::{port::Port as Id, routing::{PhysicalSink, Router}};
    let session = Session::new();
    ready(&session);
    let router = Router::new();
    let queue = crate::forward::Queue::new();
    let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1s, other: None };
    router.link(Id::T1s, true);
    router.maintain(session.current(), true, 0);
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, queue.pool(), &stats);
    let wire = Wire::new([footer(0, 0)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, queue.pool());
    let mut buffers = DataBuffers::new();
    let control = crate::plca::Control::new();
    let time = Time(Cell::new(0));
    {
        let mut run = pin!(tc6_owner::run(&mut hw, &mut engine, &mut buffers, &session, &port, &sink, &time, &control, |_| {}));
        for _ in 0..4 {
            if let Poll::Ready(result) = poll(run.as_mut()) {
                panic!("owner ended: {:?}", result.err().map(|d| (d.state, d.detail)));
            }
        }
        assert_eq!(crate::test_support::fill_usb(&queue, session.active()), 64);
        wire.script.borrow_mut().extend([footer(8, 0)].into_iter().chain((0..8).map(|i| frame(7 - i, 1 << 31))));
        wire.irq.set(true);
        for _ in 0..4 {
            assert!(poll(run.as_mut()).is_pending());
        }
        wire.irq.set(false);
        // The first frame waits for the USB; the other seven stay unread and no exchange follows.
        let exchanges = wire.sizes.borrow().len();
        assert_eq!(&wire.sizes.borrow()[exchanges - 2..], &[1, 8]);
        for _ in 0..4 {
            assert!(poll(run.as_mut()).is_pending());
        }
        assert_eq!(wire.sizes.borrow().len(), exchanges);
        // A console request is still answered, by register accesses alone: no exchange.
        control.owner_ready();
        let id = control.submit(crate::plca::Request::Read).unwrap();
        let mut reply = pin!(control.completed(id));
        let mut turns = 0;
        let snapshot = loop {
            assert!(poll(run.as_mut()).is_pending());
            turns += 1;
            if let Poll::Ready(result) = poll(reply.as_mut()) {
                break result.expect("request refused");
            }
            assert!(turns < 10, "request stalled behind the held frame");
        };
        assert!(snapshot.config.enabled);
        assert_eq!(wire.sizes.borrow().len(), exchanges);
        // The USB sender gives its NTBs back: all eight go, in order, none lost.
        while let Some(ntb) = queue.try_take() {
            drop(ntb);
        }
        for _ in 0..4 {
            if let Poll::Ready(result) = poll(run.as_mut()) {
                panic!("owner ended: {:?}", result.err().map(|d| (d.state, d.detail)));
            }
        }
    }
    assert_eq!((engine.counters().rx_frames, engine.counters().rx_dropped), (8, 0));
    assert_eq!(queue.len(), 8);
    assert!(engine.held_len().is_none() && engine.fault().is_none());
}

// The USB has no room for RETENTION_MS: the held frame and the rest of its lot are dropped,
// the frame waiting for the wire goes out, and frames wait again once the USB has had room.
// The idle timer keeps publishing meanwhile; a session change ends a wait.
#[cfg(not(switching))]
#[test]
fn a_bridge_drops_its_held_frame_after_retention_ms_and_its_output_resumes() {
    use crate::{forward::{PHYSICAL_EPOCH, SlotPacket}, port::Port as Id, routing::{PhysicalSink, Router}};
    struct Manual(Cell<u64>);
    impl Clock for Manual {
        fn now_us(&self) -> u64 {
            self.0.get()
        }
        // The idle timer fires on every turn.
        async fn idle(&self) {
            embassy_futures::yield_now().await
        }
    }
    let session = Session::new();
    ready(&session);
    let router = Router::new();
    let queue = crate::forward::Queue::new();
    let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1s, other: None };
    router.link(Id::T1s, true);
    router.maintain(session.current(), true, 0);
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, queue.pool(), &stats);
    let wire = Wire::new([footer(0, 0)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, queue.pool());
    let mut buffers = DataBuffers::new();
    let control = crate::plca::Control::new();
    let time = Manual(Cell::new(0));
    let publishes = Cell::new(0);
    macro_rules! turns {
        ($run:expr) => {
            for _ in 0..8 {
                if let Poll::Ready(result) = poll($run) {
                    panic!("owner ended: {:?}", result.err().map(|d| (d.state, d.detail)));
                }
            }
        };
    }
    {
        let mut run = pin!(tc6_owner::run(&mut hw, &mut engine, &mut buffers, &session, &port, &sink, &time, &control, |_| publishes.set(publishes.get() + 1)));
        turns!(run.as_mut());
        crate::test_support::fill_usb(&queue, session.active());
        wire.script.borrow_mut().extend([footer(8, 0)].into_iter().chain((0..8).map(|i| frame(7 - i, 0))));
        turns!(run.as_mut());
        assert_eq!(queue.stats().holds(), [1, 0, 0, 1]);
        // A frame for the wire waits behind the hold: nothing is exchanged.
        let mut tx = queue.pool().allocate_tx().unwrap();
        assert!(tx.append(&[5; 60]));
        assert!(port.offer_slot(SlotPacket { epoch: PHYSICAL_EPOCH, frame: tx }, PHYSICAL_EPOCH).is_ok());
        let (exchanges, published) = (wire.sizes.borrow().len(), publishes.get());
        time.0.set(99_999);
        turns!(run.as_mut());
        assert_eq!(wire.sizes.borrow().len(), exchanges);
        assert!(publishes.get() > published, "the idle timer keeps publishing");
        // 100 ms without room: the whole lot is dropped and the frame for the wire goes out.
        time.0.set(100_000);
        turns!(run.as_mut());
        assert!(wire.sizes.borrow().len() > exchanges);
        assert_eq!(queue.stats().holds(), [1, 100, 1, 0]);
        // The USB sends: the next frame goes to it, and one finding it full waits again.
        while let Some(ntb) = queue.try_take() {
            drop(ntb);
        }
        wire.script.borrow_mut().extend([footer(1, 0), frame(0, 0)]);
        turns!(run.as_mut());
        crate::test_support::fill_usb(&queue, session.active());
        wire.script.borrow_mut().extend([footer(1, 0), frame(0, 0)]);
        turns!(run.as_mut());
        assert_eq!(queue.stats().holds(), [2, 100, 1, 1]);
        // A USB reset ends the wait: the frame is not sent to the new session.
        let mut events = UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        events.reset();
        turns!(run.as_mut());
        assert_eq!(queue.stats().holds()[3], 0);
    }
    assert!(engine.held_len().is_none());
    let c = engine.counters();
    assert_eq!((c.rx_frames, c.rx_dropped, c.tx_frames), (1, 8, 1));
}

// TX waiting for credits from the chip: received frames still arrive and the console is
// still answered.
#[test]
fn t1s_waiting_for_credits_still_receives_and_answers_the_console() {
    use crate::forward::SlotPacket;
    let session = Session::new();
    ready(&session);
    let sink = Queue::new();
    let stats = PortStats::new();
    let port = slot_port::Port::<10>::with_capacity(&stats);
    // No TX credit in any footer: the chip takes no chunk of the frame to send.
    let no_credit = |rca: u32, frame: bool| {
        let mut chunk = footer(0, 0);
        let data = if frame { (1 << 21) | (1 << 20) | (1 << 14) | (63 << 8) } else { 0 };
        chunk[64..].copy_from_slice(&odd_parity((1 << 29) | (rca << 24) | data).to_be_bytes());
        chunk
    };
    let wire = Wire::new([no_credit(0, false)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(0, sink.pool());
    let mut buffers = DataBuffers::new();
    let time = Time(Cell::new(0));
    let control = crate::plca::Control::new();
    {
        let mut run = pin!(tc6_owner::run(&mut hw, &mut engine, &mut buffers, &session, &port, &sink, &time, &control, |_| {}));
        assert!(poll(run.as_mut()).is_pending());
        let mut frame = sink.pool().allocate_tx().unwrap();
        assert!(frame.append(&[5; 60]));
        let epoch = session.active();
        assert!(port.offer_slot(SlotPacket { epoch, frame }, epoch).is_ok());
        // Then idle chunks, still without a credit, for the rest of the test.
        let idle = core::iter::repeat_n(no_credit(0, false), 64);
        wire.script.borrow_mut().extend([no_credit(1, false), no_credit(0, true)].into_iter().chain(idle));
        for _ in 0..6 {
            assert!(poll(run.as_mut()).is_pending());
        }
        control.owner_ready();
        let id = control.submit(crate::plca::Request::Read).unwrap();
        let mut reply = pin!(control.completed(id));
        let mut turns = 0;
        loop {
            assert!(poll(run.as_mut()).is_pending());
            if let Poll::Ready(result) = poll(reply.as_mut()) {
                assert!(result.is_ok());
                break;
            }
            turns += 1;
            assert!(turns < 10, "console request stalled behind the TX wait");
        }
    }
    let c = engine.counters();
    assert_eq!((c.rx_frames, c.tx_frames), (1, 0));
    assert!(engine.tx_busy(), "the frame still waits for a credit");
}

// A fault stops the owner while a frame waits for the USB (here a console write that reads
// back wrong): the wait ends with it, since the recovery drops the frame.
#[cfg(not(switching))]
#[test]
fn a_fault_ends_the_wait_of_the_frame_kept_for_the_usb() {
    use crate::{port::Port as Id, routing::{PhysicalSink, Router}};
    let session = Session::new();
    ready(&session);
    let router = Router::new();
    let queue = crate::forward::Queue::new();
    let sink = PhysicalSink { router: &router, queue: &queue, port: Id::T1s, other: None };
    router.link(Id::T1s, true);
    router.maintain(session.current(), true, 0);
    let stats = PortStats::new();
    let storage = Storage::<3>::without_reserve();
    let port = slot_port::Port::with_storage(&storage, queue.pool(), &stats);
    let wire = Wire::new([footer(0, 0)]);
    let mut hw = Hw(wire.clone());
    let mut engine = Engine::with_pool(31, queue.pool());
    let mut buffers = DataBuffers::new();
    let control = crate::plca::Control::new();
    let time = Time(Cell::new(0));
    let mut run = pin!(tc6_owner::run(&mut hw, &mut engine, &mut buffers, &session, &port, &sink, &time, &control, |_| {}));
    for _ in 0..4 {
        assert!(poll(run.as_mut()).is_pending());
    }
    crate::test_support::fill_usb(&queue, session.active());
    wire.script.borrow_mut().extend([footer(2, 0), frame(1, 0), frame(0, 0)]);
    wire.irq.set(true);
    for _ in 0..4 {
        assert!(poll(run.as_mut()).is_pending());
    }
    wire.irq.set(false);
    assert_eq!(queue.stats().holds(), [1, 0, 0, 1]);
    // The chip reads back its own PLCA identity, not the one written.
    control.owner_ready();
    let config = crate::plca::Config::parse(&["en=1", "id=1", "nodes=3"]).unwrap();
    control.submit(crate::plca::Request::Set(config)).unwrap();
    let mut turns = 0;
    let fault = loop {
        if let Poll::Ready(result) = poll(run.as_mut()) {
            break result;
        }
        turns += 1;
        assert!(turns < 10, "the request was not served during the wait");
    };
    assert_eq!(fault.err().map(|d| d.state), Some(Diagnostic::PLCA_FAILED));
    assert_eq!(queue.stats().holds()[2..], [0, 0]);
}

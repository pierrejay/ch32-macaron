//! Real PLCA service + Engine; only the register/clock boundary is simulated.
use crate::{
    ncn_init::Port,
    plca::*,
    tc6_frames::Engine,
    tc6_wire::{CHUNK, odd_parity},
};
use core::{
    future::Future,
    pin::pin,
    task::{Context, Poll, Waker},
};
#[derive(Debug)]
pub(super) struct Bus {
    words: [u32; 6],
    pub(super) hw_words: [u32; 4],
    clock: u64,
    status0: u32,
    pub(super) trace: Vec<(bool, u16, u32)>,
    pub(super) fail: Option<usize>,
    corrupt: Option<usize>,
}
impl Bus {
    pub(super) fn new() -> Self {
        Self {
            words: [0xa10, 0, 0x8ff, 0, 24, 128],
            hw_words: [42, 3, 1, 7],
            clock: 100,
            status0: 0,
            trace: vec![],
            fail: None,
            corrupt: None,
        }
    }
}
impl Port for Bus {
    type Error = ();
    fn read(&mut self, map: u8, r: u16) -> Result<u32, ()> {
        if map == 0 {
            assert_eq!(r,8);self.trace.push((false,r,0));return Ok(self.status0);
        }
        if map == 1 || map == 2 {
            // The wire counters, in the order `t1s counters` reads them.
            let i = match (map, r) {
                (1, 0x4e) => 0,
                (2, 0x08f6) => 1,
                (2, 0x08f5) => 2,
                (1, 0x51) => 3,
                _ => panic!("unbounded READ"),
            };
            let n = self.trace.len();
            self.trace.push((false, r, 0));
            let value = self.hw_words[i];
            self.hw_words[i] = 0; // hardware may clear even when reply fails
            self.clock += 3;
            return if self.fail == Some(n) {
                Err(())
            } else {
                Ok(value)
            };
        }
        assert_eq!(map, 4);
        let n = self.trace.len();
        self.trace.push((false, r, 0));
        if self.fail == Some(n) {
            return Err(());
        }
        let v = self.words[(r - 0xca00) as usize];
        Ok(if self.corrupt == Some(n) { v ^ 1 } else { v })
    }
    fn write(&mut self, map: u8, r: u16, v: u32) -> Result<(), ()> {
        if map == 0 {
            assert_eq!(r,8);self.trace.push((true,r,v));self.status0&=!v;return Ok(());
        }
        assert_eq!(map, 4);
        assert!((0xca01..=0xca05).contains(&r) && r != 0xca03);
        let n = self.trace.len();
        self.trace.push((true, r, v));
        self.words[(r - 0xca00) as usize] = v;
        if self.fail == Some(n) {
            Err(())
        } else {
            Ok(())
        }
    }
    fn transient_reply(_: &()) -> bool {
        false
    }
    async fn delay(&mut self, _: u64) {
        panic!("no retry/delay");
    }
    fn now_ms(&self) -> u64 {
        self.clock
    }
    fn reset(&mut self, _: bool) {
        panic!("no reset");
    }
    fn reset_low(&self) -> bool {
        panic!("no reset access");
    }
}
// PLCA sequences yield once after each register access; the model never waits otherwise.
fn run<T>(f: impl Future<Output = T>) -> T {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..64 {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
    panic!("register model must complete");
}
fn c() -> Config {
    Config {
        enabled: true,
        id: 2,
        nodes: 8,
        totmr: 24,
        bcount: 1,
        btimer: 128,
    }
}
fn request(ctl: &Control, b: &mut Bus, e: &mut Engine, r: Request) -> Result<Snapshot, Failure> {
    let id = ctl.submit(r).unwrap();
    let result = run(service(ctl, b, e));
    let reply = run(ctl.completed(id));
    assert_eq!(result.is_err(), reply.is_err_and(|e| e.stops_owner()));
    reply
}
#[test]
fn plca_apply_enable_last_exact_readback_then_read_no_writes() {
    let ctl = Control::new();
    ctl.owner_ready();
    let mut b = Bus::new();
    let mut e = Engine::new(31);
    assert_eq!(
        request(&ctl, &mut b, &mut e, Request::Set(c())).unwrap().config,
        c()
    );
    assert_eq!(
        b.trace.iter().filter(|x| x.0).copied().collect::<Vec<_>>(),
        vec![
            (true, 0xca01, 0),
            (true, 0xca04, 24),
            (true, 0xca05, 0x180),
            (true, 0xca02, 0x802),
            (true, 0xca01, 0x8000)
        ]
    );
    assert_eq!(b.trace.len(), 22);
    assert_eq!(ctl.last_set(), Some((1, Ok(()))));
    b.trace.clear();
    let s = request(&ctl, &mut b, &mut e, Request::Read).unwrap();
    assert_eq!(s.config, c());
    assert!(!s.pst);
    assert_eq!(b.trace.len(), 6);
    assert!(!b.trace.iter().any(|x| x.0));
    assert_eq!(ctl.last_set(), Some((1, Ok(()))));
    assert_eq!(
        request(&ctl, &mut b, &mut e, Request::Set(Config::DEFAULT))
            .unwrap()
            .config,
        Config::DEFAULT
    );
}
#[test]
fn plca_first_fault_every_transaction_stops_and_partial_is_honest() {
    for fail in 0..22 {
        let ctl = Control::new();
        ctl.owner_ready();
        let mut b = Bus::new();
        b.fail = Some(fail);
        let r = request(&ctl, &mut b, &mut Engine::new(31), Request::Set(c())).unwrap_err();
        assert_eq!(r.kind, Kind::Io);
        assert_eq!(r.partial, fail >= 6);
        assert_eq!(b.trace.len(), fail + 1);
        assert_eq!(ctl.last_set(), Some((1, Err(r))));
        // Runtime closes this owner after a fatal service result; no automatic retry.
        ctl.owner_stopped();
        assert_eq!(
            ctl.submit(Request::Read).unwrap_err().kind,
            Kind::Unavailable
        );
        assert!(run(service(&ctl, &mut b, &mut Engine::new(31))).is_ok());
        assert_eq!(b.trace.len(), fail + 1);
    }
}
#[test]
fn plca_readback_mismatch_map_and_reset_bits_fail_without_following_write() {
    for n in [7, 9, 11, 13, 15, 17, 18, 20, 21] {
        let ctl = Control::new();
        ctl.owner_ready();
        let mut b = Bus::new();
        b.corrupt = Some(n);
        let err = request(&ctl, &mut b, &mut Engine::new(31), Request::Set(c())).unwrap_err();
        assert!(matches!(err.kind, Kind::Readback));
        assert!(err.partial);
        // Later registers may be read for the final full snapshot, but no next write.
        let first_corrupt = n;
        assert!(!b.trace[first_corrupt + 1..].iter().any(|x| x.0));
    }
    for (idx, v) in [(0, 0xa11), (1, 0x4000), (3, 1), (4, 0x100), (5, 0x10000)] {
        let ctl = Control::new();
        ctl.owner_ready();
        let mut b = Bus::new();
        b.words[idx] = v;
        let err = request(&ctl, &mut b, &mut Engine::new(31), Request::Set(c())).unwrap_err();
        assert!(!err.partial);
        assert!(!b.trace.iter().any(|x| x.0));
    }
}
#[test]
fn an_unexpected_value_in_a_read_only_snapshot_is_reported_and_keeps_the_port() {
    let ctl = Control::new();
    ctl.owner_ready();
    let mut b = Bus::new();
    b.words[0] = 0xa11;
    let err = request(&ctl, &mut b, &mut Engine::new(31), Request::Read).unwrap_err();
    assert_eq!((err.kind, err.partial), (Kind::Map, false));
    assert!(!err.stops_owner());
    // The owner is still there: the next request is served.
    b.words[0] = 0xa10;
    assert!(request(&ctl, &mut b, &mut Engine::new(31), Request::Read).is_ok());
}
#[test]
fn plca_safe_boundary_preserves_partial_tx_rx_and_refuses_unavailable_owner() {
    let mut engines = Vec::new();
    let mut tx = Engine::new(31);
    queue(&mut tx,&[7;130]);
    engines.push(tx);
    for end in [false, true] {
        let mut e = Engine::new(31);
        let mut chunk = [3; CHUNK];
        let f = odd_parity(
            (1 << 29)
                | (1 << 21)
                | (1 << 20)
                | if end { (1 << 14) | (63 << 8) } else { 0 }
                | (31 << 1),
        );
        chunk[64..].copy_from_slice(&f.to_be_bytes());
        complete_one(&mut e,chunk);
        engines.push(e);
    }
    for e in &mut engines {
        let ctl = Control::new();
        ctl.owner_ready();
        let mut b = Bus::new();
        let counters=e.counters();let tx=e.tx_busy();let rca=e.rx_available();
        assert_eq!(request(&ctl, &mut b, e, Request::Set(c())).unwrap().config,c());
        assert_eq!(format!("{:?}",e.counters()),format!("{:?}",counters));
        assert_eq!((e.tx_busy(),e.rx_available()),(tx,rca));
    }
}
#[test]
fn plca_invalid_and_busy_requests_have_no_effect() {
    let ctl = Control::new();
    assert_eq!(
        ctl.submit(Request::Read).unwrap_err().kind,
        Kind::Unavailable
    );
    ctl.owner_ready();
    for s in [
        "en=1",
        "en=1 id=255",
        "en=0 nodes=0",
        "en=0 totmr=0",
        "en=1 id=1 bcount=1 btimer=127",
        "en=2",
        "en=0 en=0",
        "en=0 nodes=256",
        "en=0 nope=1",
        "en=0 id=-1",
    ] {
        assert!(
            Config::parse(&s.split_whitespace().collect::<Vec<_>>()).is_none(),
            "{s}"
        );
    }
    assert_eq!(Config::parse(&["en=0"]), Some(Config::DEFAULT));
    // A follower may have an ID above the default node count, which only the coordinator uses.
    assert!(Config::parse(&["en=1", "id=8"]).is_some());
    assert!(
        Config::parse(&[
            "en=1",
            "id=254",
            "nodes=255",
            "totmr=255",
            "bcount=255",
            "btimer=255"
        ])
        .is_some()
    );
    let mut invalid = c();
    invalid.nodes = 0;
    assert_eq!(
        ctl.submit(Request::Set(invalid)).unwrap_err().kind,
        Kind::Arg
    );
    let id = ctl.submit(Request::Read).unwrap();
    assert_eq!(ctl.submit(Request::Set(c())).unwrap_err().kind, Kind::Busy);
    ctl.owner_stopped();
    assert_eq!(run(ctl.completed(id)).unwrap_err().kind, Kind::Unavailable);
}
#[test]
fn plca_cancelled_cdc_wait_retains_one_operation_and_its_result() {
    let ctl = Control::new();
    ctl.owner_ready();
    let id = ctl.submit(Request::Set(c())).unwrap();
    {
        let mut wait = pin!(ctl.completed(id));
        assert!(
            wait.as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
    }
    let mut b = Bus::new();
    run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap();
    assert_eq!(run(ctl.completed(id)).unwrap().config, c());
    assert_eq!(ctl.last_set(), Some((id, Ok(()))));
    let n = b.trace.len();
    run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap();
    assert_eq!(b.trace.len(), n);
}

#[test]
fn counters_read_each_register_once_and_add_it_up() {
    let ctl = Control::new();
    assert_eq!(
        ctl.submit(Request::Counters).unwrap_err().kind,
        Kind::Unavailable
    );
    ctl.owner_ready();
    let mut b = Bus::new();
    for round in 1..=2u32 {
        let id = ctl.submit(Request::Counters).unwrap();
        assert_eq!(ctl.submit(Request::Read).unwrap_err().kind, Kind::Busy);
        b.hw_words = [42, 3, 1, 1023];
        run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap();
        run(ctl.completed_hw(id)).unwrap();
        assert_eq!(
            ctl.counters.get(),
            [42 * round, 3 * round, round, 1023 * round]
        );
        // 1023 is where STRXOVERFLOW stops: that total is a minimum.
        assert_eq!(ctl.counters.at_least(), [false, false, false, true]);
    }
    let once = [
        (false, 0x4e, 0),
        (false, 0x08f6, 0),
        (false, 0x08f5, 0),
        (false, 0x51, 0),
    ];
    assert_eq!(b.trace, [once, once].concat());
    run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap();
    assert_eq!(b.trace.len(), 8, "a served request is not replayed");
}
#[test]
fn counters_stop_at_a_failed_read_and_keep_what_was_read() {
    for fail in 0..4 {
        let ctl = Control::new();
        ctl.owner_ready();
        let id = ctl.submit(Request::Counters).unwrap();
        let mut b = Bus::new();
        b.fail = Some(fail);
        let error = run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap_err();
        assert_eq!(run(ctl.completed_hw(id)), Err(error));
        assert!(error.stops_owner());
        assert_eq!(error.register, [0x4e, 0x08f6, 0x08f5, 0x51][fail]);
        assert_eq!(b.trace.len(), fail + 1);
        let mut kept = [42, 3, 1, 7];
        kept[fail..].fill(0);
        assert_eq!(ctl.counters.get(), kept);
        assert_eq!(
            ctl.submit(Request::Counters).unwrap_err().kind,
            Kind::Unavailable
        );
        run(service(&ctl, &mut b, &mut Engine::new(31))).unwrap();
        assert_eq!(b.trace.len(), fail + 1);
    }
}
#[test]
fn counters_requested_when_the_port_stops_are_never_read() {
    let ctl = Control::new();
    ctl.owner_ready();
    let id = ctl.submit(Request::Counters).unwrap();
    ctl.owner_stopped();
    assert_eq!(
        run(ctl.completed_hw(id)).unwrap_err().kind,
        Kind::Unavailable
    );
    assert_eq!(ctl.counters.get(), [0; 4]);
    // A port that was running is reset by its recovery: unread counts may be gone.
    assert_eq!(ctl.counters.at_least(), [true; 4]);
    // Stopping before the first start (the owner does it at boot) loses nothing.
    let fresh = Control::new();
    fresh.owner_stopped();
    assert_eq!(fresh.counters.at_least(), [false; 4]);
}


#[test]
fn admin_request_remains_queued_until_the_complete_flight_releases_engine() {
    let ctl=Control::new();ctl.owner_ready();let mut b=Bus::new();let mut e=Engine::new(31);
    let id=ctl.submit(Request::Read).unwrap();let mut tx=[0;crate::tc6_frames::BATCH_BYTES];
    let flight=e.prepare_flight(&mut tx).unwrap();
    assert!(b.trace.is_empty()); // Engine is exclusively borrowed by Flight here.
    let mut reply=[0;CHUNK];reply[64..].copy_from_slice(&odd_parity((1<<29)|(31<<1)).to_be_bytes());
    flight.complete(&reply,10,||11,|_|panic!("no RX")).unwrap();
    run(service(&ctl,&mut b,&mut e)).unwrap();assert!(run(ctl.completed(id)).is_ok());assert_eq!(b.trace.len(),6);
}


#[test]
fn plca_after_applied_set_low_irq_cannot_permanently_refuse_admin() {
    let ctl=Control::new();ctl.owner_ready();let mut b=Bus::new();let mut e=Engine::new(31);
    assert_eq!(request(&ctl,&mut b,&mut e,Request::Set(c())).unwrap().config,c());
    b.trace.clear();
    let mut busy=0;
    for _ in 0..4 {
        let id=ctl.submit(Request::Read).unwrap();
        run(service(&ctl,&mut b,&mut e)).unwrap();
        match run(ctl.completed(id)) {
            Ok(s)=>assert_eq!(s.config,c()),
            Err(error)=>{assert_eq!(error.kind,Kind::Busy);busy+=1;}
        }
    }
    assert_eq!(busy,0,"stable low IRQ starves every post-configuration read despite idle SPI");
    assert_eq!(b.trace.len(),24,"four read-only snapshots, no writes or reset");
}

#[test]
fn known_rca_and_queued_tx_do_not_require_full_usb_epoch_drain_for_admin() {
    let ctl=Control::new();ctl.owner_ready();let mut b=Bus::new();let mut e=Engine::new(31);
    let mut reply=[0;CHUNK];reply[64..].copy_from_slice(&odd_parity((1<<29)|(24<<24)|(31<<1)).to_be_bytes());
    complete_one(&mut e,reply);
    queue(&mut e,&[7;130]);
    assert!(e.tx_busy());assert_eq!(e.rx_available(),24);
    let counters=e.counters();
    let id=ctl.submit(Request::Read).unwrap();run(service(&ctl,&mut b,&mut e)).unwrap();
    run(ctl.completed(id)).unwrap();assert_eq!(b.trace.len(),6);
    assert_eq!(format!("{:?}",e.counters()),format!("{:?}",counters));assert_eq!(e.rx_available(),24);assert!(e.tx_busy());
    let id=ctl.submit(Request::Counters).unwrap();run(service(&ctl,&mut b,&mut e)).unwrap();
    run(ctl.completed_hw(id)).unwrap();assert_eq!(b.hw_words,[0;4]);
}

#[test]
fn queued_admin_waits_for_status_ack_then_runs_once_even_with_rxboe_and_low_irq() {
    let ctl=Control::new();ctl.owner_ready();let mut b=Bus::new();let mut e=Engine::new(31);
    let mut reply=[0;CHUNK];reply[64..].copy_from_slice(&odd_parity((1<<31)|(1<<29)|(24<<24)|(31<<1)).to_be_bytes());
    complete_one(&mut e,reply);b.status0=8;
    let id=ctl.submit(Request::Read).unwrap();
    run(service(&ctl,&mut b,&mut e)).unwrap();assert!(b.trace.is_empty());
    assert!(pin!(ctl.completed(id)).poll(&mut Context::from_waker(Waker::noop())).is_pending());
    crate::tc6_status::service(&mut b,&mut e).unwrap();
    assert_eq!(b.trace,[(false,8,0),(true,8,8)]);
    assert!(!e.extended_status());assert_eq!(e.counters().rxboe_isolated_reads,1);
    run(service(&ctl,&mut b,&mut e)).unwrap();run(ctl.completed(id)).unwrap();
    assert_eq!(b.trace.len(),8);assert_eq!(e.rx_available(),24);
    run(service(&ctl,&mut b,&mut e)).unwrap();assert_eq!(b.trace.len(),8);
}

fn complete_one(e:&mut Engine,response:[u8;CHUNK]) {
    let mut request=[0;crate::tc6_frames::BATCH_BYTES];
    let flight=e.prepare_flight(&mut request).unwrap();assert_eq!(flight.chunks(),1);
    flight.complete(&response,10,||11,|_|crate::tc6_frames::Delivery::Sent).unwrap();
}
fn queue(e:&mut Engine,bytes:&[u8]) {
    let mut slot=crate::frame_pool::test_pool().allocate_tx().unwrap();assert!(slot.append(bytes));assert!(e.queue_slot(slot).is_none());
}

#[test]
fn a_set_the_owner_never_applied_leaves_the_configuration_as_it_was() {
    let control=crate::plca::Control::new();control.owner_ready();
    let wanted=crate::plca::Config {enabled:true,id:1,nodes:3,..crate::plca::Config::DEFAULT};
    let before=control.desired_words();
    let _id=control.submit(crate::plca::Request::Set(wanted)).unwrap();
    assert_eq!(control.desired_words(),before);
    control.owner_stopped();
    // A recovery applies the configuration last verified, not the request that failed.
    assert_eq!(control.desired_words(),before);
}

pub(super) struct ResetBus {pub(super) now:u64,pub(super) reads:Vec<(u8,u16)>,pub(super) fail:bool}
impl Port for ResetBus {
    type Error=();
    fn read(&mut self,map:u8,r:u16)->Result<u32,()> {
        self.reads.push((map,r));if self.fail {Err(())}else{Ok(123)}
    }
    fn write(&mut self,_:u8,_:u16,_:u32)->Result<(),()> {panic!("reset reads only")}
    fn now_ms(&self)->u64 {self.now}
    fn transient_reply(_: &())->bool {false}
    async fn delay(&mut self,_:u64) {panic!("DATA must run between counter reads")}
    fn reset(&mut self,_:bool) {panic!("diagnostic reset must not reset the port")}
    fn reset_low(&self)->bool {false}
}
#[test]
fn reset_drains_one_register_per_turn_without_holding_up_data() {
    let c=Control::new();c.owner_ready();let mut b=ResetBus {now:0,reads:vec![],fail:false};let mut e=Engine::new(31);
    let id=c.submit(Request::Reset {since_ms:0}).unwrap();
    for now in 0..=180 {
        let mut reply=[0;CHUNK];reply[64..].copy_from_slice(&odd_parity((1<<29)|(31<<1)).to_be_bytes());
        complete_one(&mut e,reply); // The actual DATA path runs between every drain step.
        b.now=now;run(service(&c,&mut b,&mut e)).unwrap();
        assert_eq!(b.reads.len(),(now/10+1).min(19) as usize);
        if now<180 {assert_eq!(c.submit(Request::Read).unwrap_err().kind,Kind::Busy);}
    }
    assert_eq!(b.reads,COUNTER_REGISTERS);
    assert_eq!(e.counters().rx_chunks,0);
    assert_eq!(run(c.completed_hw(id)),Ok(()));
}

#[test]
fn reset_nonoperational_timeout_stop_and_io_have_one_terminal_reply() {
    let c=Control::new();assert_eq!(c.submit(Request::Reset {since_ms:0}).unwrap_err().kind,Kind::Io);
    c.owner_ready();let mut e=Engine::new(31);let mut b=ResetBus {now:0,reads:vec![],fail:false};
    let id=c.submit(Request::Reset {since_ms:0}).unwrap();run(service(&c,&mut b,&mut e)).unwrap();
    b.now=1001;assert!(run(service(&c,&mut b,&mut e)).is_ok());
    assert_eq!(run(c.completed_hw(id)).unwrap_err().kind,Kind::Io);assert_eq!(b.reads.len(),1);
    let id=c.submit(Request::Reset {since_ms:1001}).unwrap();c.owner_stopped();
    assert_eq!(run(c.completed_hw(id)).unwrap_err().kind,Kind::Io);
    c.owner_ready();b.fail=true;
    let id=c.submit(Request::Reset {since_ms:1001}).unwrap();
    let error=run(service(&c,&mut b,&mut e)).unwrap_err();
    assert!(error.partial && error.fatal());assert_eq!(error.register,0x8f6);
    assert_eq!(run(c.completed_hw(id)),Err(error));
    assert_eq!(c.submit(Request::Read).unwrap_err().kind,Kind::Unavailable);
}
#[test]
fn idle_reset_waits_for_its_step_instead_of_spinning_on_a_queued_request() {
    let c=Control::new();c.owner_ready();let mut e=Engine::new(31);let mut b=ResetBus {now:0,reads:vec![],fail:false};
    c.submit(Request::Reset {since_ms:0}).unwrap();run(service(&c,&mut b,&mut e)).unwrap();
    assert!(!c.has_request(||0));assert!(c.has_request(||10));
    let mut wait=pin!(c.wait_request(0));let mut cx=Context::from_waker(Waker::noop());
    assert!(wait.as_mut().poll(&mut cx).is_pending());
    std::thread::sleep(std::time::Duration::from_millis(15));
    assert!(wait.as_mut().poll(&mut cx).is_ready());assert_eq!(b.reads.len(),1);
}

#[test]
fn counter_totals_clear_only_when_a_reset_drains_every_register() {
    let c = Control::new();
    c.owner_ready();
    let mut e = Engine::new(31);
    let mut b = ResetBus { now: 0, reads: vec![], fail: false };
    run(c.counters.sample(&mut b)).unwrap();
    let id = c.submit(Request::Reset { since_ms: 0 }).unwrap();
    assert_eq!(c.counters.get(), [123; 4], "not before the chip is drained");
    for step in 0..19 {
        b.now = step * 10;
        run(service(&c, &mut b, &mut e)).unwrap();
    }
    assert_eq!(run(c.completed_hw(id)), Ok(()));
    assert_eq!(c.counters.get(), [0; 4]);
    // A reset that runs out of time keeps the totals, plus what its clearing reads found:
    // here its one read, of the collisions.
    run(c.counters.sample(&mut b)).unwrap();
    let id = c.submit(Request::Reset { since_ms: 200 }).unwrap();
    b.now = 200;
    run(service(&c, &mut b, &mut e)).unwrap();
    b.now = 1201;
    run(service(&c, &mut b, &mut e)).unwrap();
    assert_eq!(run(c.completed_hw(id)).unwrap_err().kind, Kind::Io);
    assert_eq!(c.counters.get(), [123, 246, 123, 123]);
}

#[test]
fn reset_counter_cadence_and_deadline_survive_u32_wrap() {
    let start=u32::MAX-5;let c=Control::new();c.owner_ready();let mut e=Engine::new(31);
    let mut b=ResetBus {now:u64::from(start),reads:vec![],fail:false};
    let id=c.submit(Request::Reset {since_ms:start}).unwrap();
    for step in 0..19 {b.now=u64::from(start.wrapping_add(step*10));run(service(&c,&mut b,&mut e)).unwrap();}
    assert_eq!(b.reads,COUNTER_REGISTERS);assert_eq!(run(c.completed_hw(id)),Ok(()));
}

#[test]
fn normal_data_and_ordinary_admin_requests_do_not_read_the_reset_clock() {
    let c=Control::new();assert!(!c.has_request(||panic!("no reset, no clock read")));
    c.owner_ready();c.submit(Request::Read).unwrap();
    assert!(c.has_request(||panic!("an ordinary request needs no reset timer")));
}

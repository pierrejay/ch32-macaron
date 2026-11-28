//! Only the USB hardware boundary is fake: real Builder/classes/control/parser/router/run.
use crate::{
    admin_usb,
    management::Build,
    routing::Router,
    usb_session,
};
use core::{
    future::{Future, poll_fn},
    pin::pin,
    task::{Context, Poll, Waker},
};
use embassy_usb::{
    Builder, Config,
    class::{cdc_acm, cdc_ncm},
    driver::*,
};
use std::{cell::RefCell, collections::VecDeque, rc::Rc};
#[derive(Default)]
struct Hardware {
    events: VecDeque<Event>,
    setup: VecDeque<[u8; 8]>,
    out: VecDeque<Vec<u8>>,
    input: Vec<Vec<u8>>,
    control_input: Vec<u8>,
    enabled: [bool; 32],
    blocked: bool,
    accept_limit:Option<usize>,
    accepted: usize,
    rejected: usize,
}
type Shared = Rc<RefCell<Hardware>>;
struct Fake {
    hw: Shared,
    incoming: u8,
    outgoing: u8,
}
struct Ep {
    hw: Shared,
    info: EndpointInfo,
}
struct BusImpl(Shared);
struct Pipe(Shared);
fn index(ep: EndpointAddress) -> usize {
    usize::from(u8::from(ep) & 15) + if ep.is_in() { 16 } else { 0 }
}
impl Endpoint for Ep {
    fn info(&self) -> &EndpointInfo {
        &self.info
    }
    async fn wait_enabled(&mut self) {
        poll_fn(|_| {
            if self.hw.borrow().enabled[index(self.info.addr)] {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
impl EndpointOut for Ep {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        poll_fn(|_| {
            let mut h = self.hw.borrow_mut();
            if !h.enabled[index(self.info.addr)] {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            if let Some(data) = h.out.pop_front() {
                assert!(data.len() <= buf.len());
                buf[..data.len()].copy_from_slice(&data);
                Poll::Ready(Ok(data.len()))
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
impl EndpointIn for Ep {
    async fn write(&mut self, data: &[u8]) -> Result<(), EndpointError> {
        poll_fn(|_| {
            let mut h = self.hw.borrow_mut();
            if !h.enabled[index(self.info.addr)] {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            if h.blocked || h.accept_limit.is_some_and(|n|h.input.len()>=n) {
                return Poll::Pending;
            }
            h.input.push(data.to_vec());
            Poll::Ready(Ok(()))
        })
        .await
    }
}
impl<'a> Driver<'a> for Fake {
    type EndpointOut = Ep;
    type EndpointIn = Ep;
    type ControlPipe = Pipe;
    type Bus = BusImpl;
    fn alloc_endpoint_out(
        &mut self,
        kind: EndpointType,
        address: Option<EndpointAddress>,
        size: u16,
        interval: u8,
    ) -> Result<Ep, EndpointAllocError> {
        self.outgoing += 1;
        Ok(Ep {
            hw: self.hw.clone(),
            info: EndpointInfo {
                addr: address.unwrap_or(self.outgoing.into()),
                ep_type: kind,
                max_packet_size: size,
                interval_ms: interval,
            },
        })
    }
    fn alloc_endpoint_in(
        &mut self,
        kind: EndpointType,
        address: Option<EndpointAddress>,
        size: u16,
        interval: u8,
    ) -> Result<Ep, EndpointAllocError> {
        self.incoming += 1;
        Ok(Ep {
            hw: self.hw.clone(),
            info: EndpointInfo {
                addr: address.unwrap_or((self.incoming | 128).into()),
                ep_type: kind,
                max_packet_size: size,
                interval_ms: interval,
            },
        })
    }
    fn start(self, _: u16) -> (BusImpl, Pipe) {
        (BusImpl(self.hw.clone()), Pipe(self.hw))
    }
}
impl Bus for BusImpl {
    async fn enable(&mut self) {}
    async fn disable(&mut self) {
        self.0.borrow_mut().enabled.fill(false);
    }
    async fn poll(&mut self) -> Event {
        poll_fn(|_| {
            let mut h = self.0.borrow_mut();
            if let Some(e) = h.events.pop_front() {
                if matches!(e, Event::Reset | Event::PowerRemoved) {
                    h.enabled.fill(false);
                    h.out.clear();
                }
                Poll::Ready(e)
            } else {
                Poll::Pending
            }
        })
        .await
    }
    fn endpoint_set_enabled(&mut self, ep: EndpointAddress, on: bool) {
        self.0.borrow_mut().enabled[index(ep)] = on;
    }
    fn endpoint_set_stalled(&mut self, _: EndpointAddress, _: bool) {}
    fn endpoint_is_stalled(&mut self, _: EndpointAddress) -> bool {
        false
    }
    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }
}
impl ControlPipe for Pipe {
    fn max_packet_size(&self) -> usize {
        64
    }
    async fn setup(&mut self) -> [u8; 8] {
        poll_fn(|_| match self.0.borrow_mut().setup.pop_front() {
            Some(r) => Poll::Ready(r),
            None => Poll::Pending,
        })
        .await
    }
    async fn data_out(&mut self, _: &mut [u8], _: bool, _: bool) -> Result<usize, EndpointError> {
        unreachable!()
    }
    async fn data_in(&mut self, data: &[u8], _: bool, _: bool) -> Result<(), EndpointError> {
        self.0.borrow_mut().control_input.extend_from_slice(data);
        Ok(())
    }
    async fn accept(&mut self) {
        self.0.borrow_mut().accepted += 1;
    }
    async fn reject(&mut self) {
        self.0.borrow_mut().rejected += 1;
    }
    async fn accept_set_address(&mut self, _: u8) {
        self.accept().await;
    }
}
fn configure(h: &Shared) {
    let mut s = h.borrow_mut();
    s.setup.push_back([0, 9, 1, 0, 0, 0, 0, 0]);
    s.setup.push_back([0x21, 0x22, 1, 0, 2, 0, 0, 0]);
}
pub(crate) fn reference_build() -> Build<'static> {
    Build {
        revision: "0123456789abcdef0123456789abcdef01234567",
        dirty: "0",
        date: "2026-10-28",
        time: "22:25:00",
    }
}
pub(crate) fn exercise(scenario: u8) {
    let _ncm = crate::test_support::ncm_class_lock();
    let hw = Rc::new(RefCell::new(Hardware::default()));
    let connection = admin_usb::Connection::new();
    let router = Router::new();
    let session = usb_session::Session::new();
    let mut state_n = cdc_ncm::State::new();
    let mut state_a = cdc_acm::State::new();
    let mut descriptor = [0; 512];
    let mut bos = [0; 256];
    let mut msos = [];
    let mut buffer = [0; 64];
    let mut control = admin_usb::Control::new(&connection);
    let mut events;
    let mut config = Config::new(0xcafe, 0x4018);
    config.product = Some(crate::management::USB_PRODUCT);
    config.manufacturer = Some("Macaron");
    config.serial_number = Some("102030405060");
    config.device_release = 0x0101;
    config.bcd_usb = embassy_usb::UsbVersion::TwoOhOne;
    let mut builder = Builder::new(
        Fake {
            hw: hw.clone(),
            incoming: 0,
            outgoing: 0,
        },
        config,
        &mut descriptor,
        &mut bos,
        &mut msos,
        &mut buffer,
    );
    crate::usb_msos::configure(&mut builder);
    let ncm_name = builder.string();
    let ncm = cdc_ncm::CdcNcmClass::new_with_name(
        &mut builder,
        &mut state_n,
        [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        512,
        Some(ncm_name),
    );
    events = usb_session::UsbEvents::new(&session, ncm.data_interface(), ncm.data_endpoints());
    let acm_name = builder.string();
    let acm = cdc_acm::CdcAcmClass::new_with_name(&mut builder, &mut state_a, 512, Some(acm_name));
    control.set_labels(ncm_name, acm_name);
    builder.handler(&mut events);
    builder.handler(&mut control);
    let mut usb = builder.build();
    let mut device = pin!(usb.run());

    let flash_fixture = crate::settings_flash::tests::runtime_tests::Fixture::new();

    let settings = Box::leak(Box::new(flash_fixture.load()));

    #[cfg(feature = "t1s")]
    let plca = crate::plca::Control::new();
    #[cfg(feature = "t1l")]
    let t1l=crate::t1l_control::Control::new();
    #[cfg(feature = "t1l")]
    t1l.bind_settings(settings);
    #[cfg(feature = "t1s")]
    plca.bind_settings(settings);
    let now_ms=core::cell::Cell::new(1234u32);
    let reboot=crate::reboot::Reboot::new();
    let sleep=|ms| {
        let due=now_ms.get().wrapping_add(ms);let clock=&now_ms;
        poll_fn(move |_| if clock.get().wrapping_sub(due) as i32>=0 {Poll::Ready(())} else {Poll::Pending})
    };
    let mut admin = pin!(embassy_futures::join::join3(admin_usb::run(
        acm,
        &router,
        &connection,
        &session,
        [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        reference_build(),
        #[cfg(feature = "t1s")]
        &plca,
        #[cfg(feature = "t1l")]
        &t1l,
        || now_ms.get(),
        crate::mac_diag::Snapshot::default,

        &*settings,
        &reboot,
    ), settings.run_with(|| now_ms.get(), |ms| {
        let due = now_ms.get().wrapping_add(ms);
        let clock = &now_ms;
        poll_fn(move |_| if clock.get().wrapping_sub(due) as i32 >= 0 { Poll::Ready(()) } else { Poll::Pending })
    }), reboot.run_with(sleep,
        || {
            #[cfg(feature = "t1l")] {t1l.snapshot().pending}
            #[cfg(not(feature = "t1l"))] {false}
        }, || settings.prepare_reboot().is_ok(),
        || crate::system::reboot(), || crate::system::cancel_reboot()
    )));
    let mut cx = Context::from_waker(Waker::noop());
    hw.borrow_mut().events.push_back(Event::PowerDetected);
    configure(&hw);
    assert!(device.as_mut().poll(&mut cx).is_pending());
    assert!(admin.as_mut().poll(&mut cx).is_pending());
    if scenario==67 {
        hw.borrow_mut().out.push_back(b"!config save\n!config status\n!config erase\n!config status\n".to_vec());
        for _ in 0..10 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        let text=String::from_utf8(hw.borrow().input.concat()).unwrap();
        assert!(text.starts_with("config save ok\r\nstat config.state loaded\r\n"));
                assert!(text.contains("stat config.slot 0\r\nstat config.generation 1\r\nconfig status end\r\n"));
        assert!(text.contains("config status end\r\nconfig erase ok\r\nstat config.state blank\r\n"));
        assert!(text.ends_with("stat config.slot 1\r\nstat config.generation 0\r\nconfig status end\r\n"));
        assert_eq!(flash_fixture.erased_slots(),[crate::settings::Slot::A,crate::settings::Slot::B,crate::settings::Slot::A]);
        now_ms.set(10000);for _ in 0..3 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        assert_eq!(flash_fixture.program_count(),64);
        assert_eq!(settings.config(),crate::settings::Policy::DEFAULT.config());
        return;
    }
    if scenario==62 {
        hw.borrow_mut().out.push_back(b"!system reboot\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(hw.borrow().input.concat(),b"system reboot queued\r\n");
        now_ms.set(1284);
        // A stored MAC exists in every variant: it is the edit made during the grace period.
        hw.borrow_mut().out.push_back(b"!config mac set 02:00:00:00:5a:01\n".to_vec());
        for _ in 0..3 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        assert_eq!(flash_fixture.program_count(),0);
        let replies=String::from_utf8(hw.borrow().input.concat()).unwrap();
        assert!(replies.starts_with("system reboot queued\r\nconfig mac factory "),"{replies}");
        assert!(replies.contains("config mac override address=02:00:00:00:5A:01 scope=local\r\n"));
        hw.borrow_mut().setup.push_back([0x21,0x22,0,0,2,0,0,0]);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        now_ms.set(1333); assert!(admin.as_mut().poll(&mut cx).is_pending());
        now_ms.set(1334);
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| { let _=admin.as_mut().poll(&mut cx); }));
        assert_eq!(result.unwrap_err().downcast_ref::<&str>(),Some(&"simulated MCU reset"));
        assert_eq!(flash_fixture.program_count(),64);
        assert_eq!(flash_fixture.load().config(),settings.config());
        assert_eq!(flash_fixture.load().config().0.len(),52);
        assert_eq!(flash_fixture.load().config().mac(),[1,2,0,0,0,0x5a,1,0]);
        return;
    }
    if scenario==61 {
        hw.borrow_mut().out.push_back(b"!switch forward 0 1 0\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(hw.borrow().input.concat(),b"switch forward 0 1 0 ok\r\n");
        assert_eq!(flash_fixture.program_count(),0);
        hw.borrow_mut().setup.push_back([0x21,0x22,0,0,2,0,0,0]);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        now_ms.set(10000);assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(flash_fixture.program_count(),64);
        assert_eq!(flash_fixture.load().config().0.len(),52);
        assert_eq!(flash_fixture.load().config(),settings.config());
        assert_eq!(flash_fixture.load().config().switch().0[0],5);
        return;
    }
    if scenario==60 {
        #[cfg(feature = "t1l")]
        let commands=b"!t1l config\n!t1s plca\n!term on\n!switch status\n!system health\n".as_slice();
        #[cfg(not(feature = "t1l"))]
        let commands=b"!t1s status\n!t1l config\n!mac status\n!switch status\n!system health\n".as_slice();
         let programs=flash_fixture.program_count();
        hw.borrow_mut().out.push_back(commands.to_vec());
        for _ in 0..24 { assert!(admin.as_mut().poll(&mut cx).is_pending()); }
        let text=String::from_utf8(hw.borrow().input.concat()).unwrap();
        #[cfg(feature = "t1l")]
        {
            assert!(text.contains("t1l config end\r\n"),"{text}");
            assert!(text.contains("t1s err unknown\r\nterm err unknown\r\n"),"{text}");
            assert!(!text.contains("stat health.term "));
        }
        #[cfg(not(feature = "t1l"))]
        {
            assert!(text.contains("t1s status end\r\n"),"{text}");
            assert!(text.contains("t1l err unknown\r\nmac err unknown\r\n"),"{text}");
            assert!(!text.contains("stat health.t1l "));
            assert!(!text.contains("stat health.mac "));
        }
        assert_eq!(text.matches("system health end\r\n").count(),1);
         assert_eq!(flash_fixture.program_count(),programs);
        return;
    }
    if scenario==55 {
        hw.borrow_mut().out.push_back(b"!system reboot\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(hw.borrow().input[0],b"system reboot queued\r\n");
         let programs=flash_fixture.program_count();
        now_ms.set(1333);assert!(admin.as_mut().poll(&mut cx).is_pending());
        now_ms.set(1334);hw.borrow_mut().out.push_back(b"!system version\n".to_vec());
        let result=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for _ in 0..4 {let _=admin.as_mut().poll(&mut cx);}
        }));
        let error=result.expect_err("the MCU must reset after its grace period");
        assert_eq!(error.downcast_ref::<&str>(),Some(&"simulated MCU reset"));
         assert_eq!(flash_fixture.program_count(),programs);
        return;
    }
    if scenario==54 {
        hw.borrow_mut().out.push_back(b"!system health\n".to_vec());
        for _ in 0..4 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        let text=String::from_utf8(hw.borrow().input.concat()).unwrap();
        for module in ["system","usb","mac","t1l","term","config"] {
            assert!(text.contains(&format!("stat health.{module} ")),"{text}");
        }
        assert!(text.contains("stat health.mac fault/init-failed\r\n"));
        assert_eq!(text.matches("system health end\r\n").count(),1);return;
    }
    if scenario==52 {
        let lines: &[u8] = b"!t1l status\n!t1l diagnostics\n";
        hw.borrow_mut().input.clear();hw.borrow_mut().out.push_back(lines.to_vec());
        for _ in 0..6 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        let h=hw.borrow();let text=String::from_utf8(h.input.concat()).unwrap();
        for end in ["t1l status end\r\n","t1l diagnostics end\r\n"] {assert_eq!(text.matches(end).count(),1);}
        assert!(text.contains("stat t1l.config.level-vpp 1.0\r\n"));
        assert!(text.contains("stat t1l.diagnostics.mse-raw "));
        assert!(h.input.iter().all(|p|p.len()<=512));return;
    }
    if scenario==51 {
        hw.borrow_mut().input.clear();hw.borrow_mut().out.push_back(b"!system stats\n".to_vec());
        for _ in 0..4 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        let h=hw.borrow();let text=String::from_utf8(h.input.concat()).unwrap();
        assert!(text.contains("stat system.watchdog.timeout-ms 4000\r\n"));
        assert!(text.contains("stat system.fault.present "));
        assert_eq!(text.matches("system stats end\r\n").count(),1);
        assert!(h.input.iter().all(|part|part.len()<=512));return;
    }
    #[cfg(switching)]
    if scenario==49 || scenario==50 {
        use crate::port::Port;
        let mut frame=[255;60];
        for n in 0..32 {frame[6..12].copy_from_slice(&[2,0,0,0,0,n]);router.decide_bytes(Port::Usb,&frame,1,1,true,234);}
        let before=router.snapshot();hw.borrow_mut().input.clear();
        hw.borrow_mut().out.push_back(b"!switch fdb\n!switch forward 0 2 0\n".to_vec());
        if scenario==50 {hw.borrow_mut().accept_limit=Some(1);}
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        if scenario==49 {
            let h=hw.borrow();let text=String::from_utf8(h.input.concat()).unwrap();
            assert_eq!(text.lines().filter(|l|l.starts_with("fdb ")).count(),32);
            assert_eq!(text.matches("switch fdb end age-ms=300000").count(),1);
            assert!(text.contains("02:00:00:00:00:00 0 usb 1"));assert!(h.input.iter().all(|p|p.len()<=512));
            assert_eq!(router.snapshot(),before);return;
        }
        assert_eq!(hw.borrow().input.len(),1);assert_eq!(router.policy().0[0],7,"suffix cannot pass blocked listing");
        assert!(router.set_forward(1,0,false),"snapshot must release router before awaiting USB");
        hw.borrow_mut().setup.push_back([0x21,0x22,0,0,2,0,0,0]);
        hw.borrow_mut().setup.push_back([0x21,0x22,1,0,2,0,0,0]);
        assert!(device.as_mut().poll(&mut cx).is_pending());assert!(admin.as_mut().poll(&mut cx).is_pending());
        hw.borrow_mut().accept_limit=None;hw.borrow_mut().out.push_back(b"!switch status\n".to_vec());
        for _ in 0..4 {assert!(admin.as_mut().poll(&mut cx).is_pending());}
        let text=String::from_utf8(hw.borrow().input.concat()).unwrap();
        assert!(!text.contains("switch fdb end"),"cancelled listing must not resume");
        assert!(text.contains("stat switch.fdb.learned 32"));assert!(text.contains("switch status end"));
        assert_eq!(router.policy().0[0],7,"DTR must retire the old mutation suffix");return;
    }
    #[cfg(feature = "t1s")]
    if scenario==53 {
        plca.owner_ready();let mut engine=crate::tc6_frames::Engine::new(31);
        let mut registers=crate::plca_tests::ResetBus {now:0,reads:vec![],fail:false};
        #[cfg(switching)]
        let before=router.policy();
        hw.borrow_mut().out.push_back(b"!reset\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());assert!(hw.borrow().input.is_empty());
        let since=embassy_time::Instant::now().as_millis();
        for step in 0..19 {
            registers.now=since+step*10;
            assert!(matches!(complete(crate::plca::service(&plca,&mut registers,&mut engine)),Ok(())));
            assert!(admin.as_mut().poll(&mut cx).is_pending());
            assert_eq!(hw.borrow().input.len(),usize::from(step==18));
        }
        assert_eq!(hw.borrow().input[0],b"reset ok\r\n");
        assert_eq!(registers.reads,crate::plca::COUNTER_REGISTERS);
        #[cfg(switching)]
        assert_eq!(router.policy(),before);
        return;
    }
    #[cfg(feature = "t1s")]
    if (40..=43).contains(&scenario) {
        use crate::{plca, tc6_frames::Engine};
        plca.owner_ready();
        let mut registers = crate::plca_tests::Bus::new();
        let mut engine = Engine::new(31);
        hw.borrow_mut().out.push_back(b"!t1s plca set en=1 id=255\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(hw.borrow().input[0], b"t1s err arg\r\n");
        assert!(registers.trace.is_empty());
        hw.borrow_mut().input.clear();
        let set=b"!t1s plca set en=1 id=2 nodes=8 totmr=24 bcount=0 btimer=128\n";
        let mut input=set.to_vec();
        if scenario==41 || scenario==42 { input.extend_from_slice(b"!t1s plca set en=0\n"); }
        hw.borrow_mut().out.push_back(input);
        for _ in 0..3 { assert!(admin.as_mut().poll(&mut cx).is_pending()); }
        assert!(hw.borrow().input.is_empty(), "queued is not an applied ACK");
        assert!(registers.trace.is_empty());
        if scenario==42 {
            hw.borrow_mut().setup.push_back([0x21,0x22,0,0,2,0,0,0]);
            hw.borrow_mut().setup.push_back([0x21,0x22,1,0,2,0,0,0]);
            assert!(device.as_mut().poll(&mut cx).is_pending());
            assert!(admin.as_mut().poll(&mut cx).is_pending());
        }
        if scenario==43 { registers.fail=Some(8); }
        let result=complete(plca::service(&plca,&mut registers,&mut engine));
        assert_eq!(result.is_err(),scenario==43);
        if scenario==41 { hw.borrow_mut().blocked=true; }
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        if scenario==41 {
            assert!(hw.borrow().input.is_empty(), "backpressured ACK");
            hw.borrow_mut().setup.push_back([0x21,0x22,0,0,2,0,0,0]);
            hw.borrow_mut().setup.push_back([0x21,0x22,1,0,2,0,0,0]);
            assert!(device.as_mut().poll(&mut cx).is_pending());
            assert!(admin.as_mut().poll(&mut cx).is_pending());hw.borrow_mut().blocked=false;
        }
        if scenario==40 { assert_eq!(hw.borrow().input[0],b"t1s plca set applied id=1\r\n"); }
        if scenario==43 { assert_eq!(hw.borrow().input[0],b"t1s plca set err io partial=1 register=0xca04\r\n"); }
        let effects=registers.trace.iter().filter(|x|x.0).count();
        assert_eq!(effects,if scenario==43{2}else{5});
        hw.borrow_mut().input.clear();hw.borrow_mut().out.push_back(b"!t1s plca\n".to_vec());
        for _ in 0..3 { assert!(admin.as_mut().poll(&mut cx).is_pending()); }
        if scenario==43 {
            let out=hw.borrow();let text=core::str::from_utf8(out.input.last().unwrap()).unwrap();
            assert!(text.contains("err unavailable"));assert!(text.contains("last-set=io"));assert!(text.contains("last-partial=1"));
        } else {
            assert!(hw.borrow().input.is_empty());
            let _ = complete(plca::service(&plca,&mut registers,&mut engine));
            for _ in 0..3 { assert!(admin.as_mut().poll(&mut cx).is_pending()); }
            let out=hw.borrow();assert_eq!(out.input.len(),1);
            let text=core::str::from_utf8(&out.input[0]).unwrap();
            assert_eq!(text, concat!(
                "t1s plca cfg en 1\r\nt1s plca cfg id 2\r\nt1s plca cfg nodes 8\r\n",
                "t1s plca cfg totmr 24\r\nt1s plca cfg bcount 0\r\nt1s plca cfg btimer 128\r\n",
                "t1s plca 4/0xCA00 PLCIDVER 0x00000A10\r\n",
                "t1s plca 4/0xCA01 PLCACTRL0 0x00008000\r\n",
                "t1s plca 4/0xCA02 PLCACTRL1 0x00000802\r\n",
                "t1s plca 4/0xCA03 PLCASTATUS 0x00000000\r\n",
                "t1s plca 4/0xCA04 PLCATOTMR 0x00000018\r\n",
                "t1s plca 4/0xCA05 PLCABURST 0x00000080\r\n",
                "t1s plca end\r\n"));
            assert!(out.input[0].len()<=512);
        }
        assert_eq!(registers.trace.iter().filter(|x|x.0).count(),effects,"no suffix/replay write");
        println!("PLCA_RECONFIG_WRITES={}",effects);
        return;
    }

    if scenario >= 30 {

    } else if scenario <= 2 || scenario == 5 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {
        hw.borrow_mut()
            .out
            .push_back(b"!switch forward 0 1 ".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [7, 3, 5]);
        match scenario {
            0 => hw.borrow_mut().events.push_back(Event::Reset),
            1 => hw.borrow_mut().setup.push_back([0, 9, 0, 0, 0, 0, 0, 0]),
            5 => {
                hw.borrow_mut().events.push_back(Event::Suspend);
                hw.borrow_mut().events.push_back(Event::Resume);
            }
            _ => {
                hw.borrow_mut().events.push_back(Event::PowerRemoved);
                hw.borrow_mut().events.push_back(Event::PowerDetected);
            }
        }
        assert!(device.as_mut().poll(&mut cx).is_pending());
        if scenario != 5 {
            configure(&hw);
        }
        assert!(device.as_mut().poll(&mut cx).is_pending());
        // Both sides of the reset can run before the application polls: generation still detects it.
        hw.borrow_mut()
            .out
            .push_back(b"0\n!switch forward 2 0 0\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [7, 3, 5]);
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [7, 3, 4]);
        assert!(
            hw.borrow()
                .input
                .iter()
                .any(|r| r == b"0 err arg\r\n")
        );
            }
    } else if scenario == 3 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {
        hw.borrow_mut().blocked = true;
        hw.borrow_mut()
            .out
            .push_back(b"!switch forward 0 1 0\n!switch forward 0 2 0\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [5, 3, 5]);
        // No RefCell borrow survives blocked IN; other tasks can still change/use the router.
        assert!(router.set_forward(1, 0, false));
        assert_eq!(router.policy().0, [5, 2, 5]);
        assert!(hw.borrow().input.is_empty());
        hw.borrow_mut().events.push_back(Event::Reset);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        configure(&hw);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        hw.borrow_mut().blocked = false;
        hw.borrow_mut().out.push_back(b"!config show\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [5, 2, 5]);
        assert_eq!(hw.borrow().input.len(), 4);
        assert!(hw.borrow().input.iter().all(|p|p.len()<=512));
        assert!(hw.borrow().input.concat().ends_with(b"config show end\r\n"));
            }
    } else if scenario == 6 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {
        hw.borrow_mut()
            .out
            .push_back(b"!switch forward 0 1 0\n!switch forward 0 2 0\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [5, 3, 5]);
        assert_eq!(hw.borrow().input.len(), 1);
        assert!(router.set_forward(1, 0, false));
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [1, 2, 5]);
        assert_eq!(hw.borrow().input.len(), 2);
            }
    } else if scenario == 10 || scenario == 11 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {
        let old_packet = if scenario == 10 {
            b"!switch forward 0 1 0\n!switch forward 0 2 0\n".as_slice()
        } else {
            b"!switch forward 0 1 0\n!switch forward 0 2 ".as_slice()
        };
        hw.borrow_mut().out.push_back(old_packet.to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [5, 3, 5]);
        assert_eq!(
            hw.borrow().input,
            [b"switch forward 0 1 0 ok\r\n".to_vec()]
        );
        assert!(router.set_forward(1, 0, false));
        assert_eq!(router.policy().0, [5, 2, 5]);
        hw.borrow_mut()
            .setup
            .push_back([0x21, 0x22, 0, 0, 2, 0, 0, 0]);
        hw.borrow_mut()
            .setup
            .push_back([0x21, 0x22, 1, 0, 2, 0, 0, 0]);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(router.policy().0, [5, 2, 5]);
        assert_eq!(hw.borrow().input.len(), 1); // first ACK stays; no old second ACK
        if scenario == 11 {
            hw.borrow_mut().out.push_back(b"0\n".to_vec());
            assert!(admin.as_mut().poll(&mut cx).is_pending());
            assert_eq!(hw.borrow().input[1], b"0 err arg\r\n");
        }
        hw.borrow_mut().out.push_back(b"!config show\n".to_vec());
        // Resume the preceding yield if the bare suffix just produced its error.
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        if scenario == 11 {
            assert!(admin.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(router.policy().0, [5, 2, 5]);
        assert!(
            hw.borrow()
                .input
                .last()
                .unwrap()
                .ends_with(b"config show end\r\n")
        );
            }
    } else if scenario == 9 {
        hw.borrow_mut().out.push_back(vec![b'x'; 512]);
        hw.borrow_mut().out.push_back(vec![b'x'; 512]);
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        assert_eq!(hw.borrow().out.len(), 1);
        assert!(hw.borrow().input.is_empty());
        #[cfg(switching)]
        assert_eq!(router.policy().0, [7, 3, 5]);
    } else if scenario == 14 {

        {
            flash_fixture.poison_runtime_read();
            hw.borrow_mut().out.push_back(b"!config save\n".to_vec());
            let terminal = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                admin.as_mut().poll(&mut cx)
            }));
            let info = *terminal
                .unwrap_err()
                .downcast::<crate::settings_flash::Info>()
                .unwrap();
            assert!(info.error.unwrap().poisoned);
            assert!(hw.borrow().input.is_empty());
            flash_fixture.assert_terminal_first_read();
            // End the native terminal observation, no subsequent executor poll.
            // ManuallyDrop retains the Flash owner as firmware's non-returning halt does.
            return;
        }
    } else if scenario == 13 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {

        {
            assert!(router.set_forward(0, 2, false));
            hw.borrow_mut().out.push_back(b"!config save\n".to_vec());
            assert!(admin.as_mut().poll(&mut cx).is_pending());
            assert_eq!(hw.borrow().input, [b"config save ok\r\n".to_vec()]);
            assert_eq!(flash_fixture.program_count(), 64);
            assert_eq!(flash_fixture.read_count(), 384);
            hw.borrow_mut().out.push_back(b"!config save\n".to_vec());
            for _ in 0..2 {
                assert!(admin.as_mut().poll(&mut cx).is_pending());
            }
            assert_eq!(
                hw.borrow().input.last().unwrap(),
                b"config save unchanged\r\n"
            );
            assert_eq!(flash_fixture.program_count(), 64);
            assert_eq!(flash_fixture.read_count(), 512);
            let reboot = flash_fixture.load();
            let loaded = Router::from_boot(reboot.saved());
            assert_eq!(loaded.policy().0, [3, 3, 5]);
        }
            }
    } else if scenario == 12 {
        // The switch edits serve as the mutating command here.
        #[cfg(switching)]
        {

        {
            // Real Store/backend commits synchronously while the ACK is blocked.
            assert!(router.set_forward(0, 2, false));
            hw.borrow_mut().blocked = true;
            hw.borrow_mut()
                .out
                .push_back(b"!config save\n!switch forward 0 1 0\n".to_vec());
            assert!(admin.as_mut().poll(&mut cx).is_pending());
            assert_eq!(flash_fixture.program_count(), 64);
            assert_eq!(
                flash_fixture.read_count(),
                384,
                "boot+scan+program verify+Store verify before ACK"
            );
            assert!(hw.borrow().input.is_empty());
            hw.borrow_mut()
                .setup
                .push_back([0x21, 0x22, 0, 0, 2, 0, 0, 0]);
            hw.borrow_mut()
                .setup
                .push_back([0x21, 0x22, 1, 0, 2, 0, 0, 0]);
            assert!(device.as_mut().poll(&mut cx).is_pending());
            assert!(admin.as_mut().poll(&mut cx).is_pending());
            assert_eq!(router.policy().0, [3, 3, 5]);
            hw.borrow_mut().blocked = false;
            hw.borrow_mut().out.push_back(b"!config show\n".to_vec());
            for _ in 0..2 {
                assert!(admin.as_mut().poll(&mut cx).is_pending());
            }
            let h = hw.borrow();
            assert_eq!(h.input.len(), 4);
            assert!(h.input.iter().all(|p|p.len()<=512));
            let bytes=h.input.concat();
            let text = core::str::from_utf8(&bytes).unwrap();
            assert!(text.contains("config.state loaded\r\n"));
            assert!(text.contains("config.unsaved 0\r\n"));
            assert!(text.ends_with("config show end\r\n"));
            assert_eq!(
                flash_fixture.program_count(),
                64,
                "no ACK replay or old suffix mutation"
            );
        }
            }
    } else if scenario == 8 {
        // Descriptor-only case still uses the full real class/handler composition.
        for (name, request, length) in [
            ("MSOS", [0xc0,1,0,0,7,0,178,0],178),
            ("BOS", [0x80,6,0,15,0,0,255,0],40),
            ("DEVICE", [0x80,6,0,1,0,0,18,0],18),
            ("MANUFACTURER", [0x80,6,1,3,9,4,255,0],16),
            ("PRODUCT", [0x80,6,2,3,9,4,255,0],48),
            ("SERIAL", [0x80,6,3,3,9,4,255,0],26),
            ("NCM", [0x80,6,u8::from(ncm_name),3,9,4,255,0],26),
            ("ACM", [0x80,6,u8::from(acm_name),3,9,4,255,0],44),
        ] {
            hw.borrow_mut().setup.push_back(request);
            assert!(device.as_mut().poll(&mut cx).is_pending());
            let mut h=hw.borrow_mut();
            assert_eq!(h.control_input.len(),length);
            println!("{name} {}",h.control_input.iter().map(|b|format!("{b:02x}")).collect::<String>());
            h.control_input.clear();
        }
    } else {
        hw.borrow_mut()
            .out
            .push_back(b"!switch forward 0 1 ".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        hw.borrow_mut()
            .setup
            .push_back([0x21, 0x22, 0, 0, 2, 0, 0, 0]);
        hw.borrow_mut()
            .setup
            .push_back([0x21, 0x22, 1, 0, 2, 0, 0, 0]);
        assert!(device.as_mut().poll(&mut cx).is_pending());
        hw.borrow_mut().out.push_back(b"0\n".to_vec());
        assert!(admin.as_mut().poll(&mut cx).is_pending());
        #[cfg(switching)]
        assert_eq!(router.policy().0, [7, 3, 5]);
    }
    assert_eq!(hw.borrow().rejected, 0);
    hw.borrow_mut()
        .setup
        .push_back([0xc0, 0x61, 0x41, 0x4d, 0, 0, 64, 0]);
    assert!(device.as_mut().poll(&mut cx).is_pending());
    assert!(hw.borrow().control_input.is_empty());
    assert_eq!(hw.borrow().rejected, 1);
    hw.borrow_mut().control_input.clear();
    hw.borrow_mut()
        .setup
        .push_back([0x80, 6, 2, 3, 9, 4, 255, 0]);
    assert!(device.as_mut().poll(&mut cx).is_pending());
    let expected: Vec<u8> = crate::management::USB_PRODUCT
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    assert_eq!(&hw.borrow().control_input[2..], expected);
    assert_eq!(
        usize::from(hw.borrow().control_input[0]),
        expected.len() + 2
    );
}
#[cfg(all(feature = "t1l", feature = "t1s"))]
mod full_ports {
#[test]
fn real_disconnect_does_not_cancel_notified_autosave() { exercise(61); }

use super::*;

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_usb_reset_unconfigure_and_disconnect_discard_partial_lines() {
    for case in [0, 1, 2, 5] {
        exercise(case);
    }
}

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_acm_backpressure_does_not_hold_router_or_replay_after_reset() {
    exercise(3);
}

#[test]
fn real_acm_dtr_boundary_discards_partial_even_when_edges_coalesce() {
    exercise(4);
}

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_acm_immediately_ready_io_yields_between_commands() {
    exercise(6);
}

#[test]
fn real_product_string_fits_existing_control_buffer() {
    exercise(8);
}

#[test]
fn real_acm_unterminated_overflow_yields_without_reply() {
    exercise(9);
}

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_dtr_coalesced_after_ack_discards_full_and_partial_old_packet_suffix() {
    for scenario in [10, 11] {
        exercise(scenario);
    }
}

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_save_lost_ack_keeps_committed_record_discards_buffered_dtr_suffix_and_shows_truth() {
    exercise(12);
}

// A switch edit is the mutating command these scenarios watch.
#[cfg(switching)]
#[test]
fn real_acm_save_ack_only_after_full_verify_then_unchanged_rescans_and_reboot_loads() {
    exercise(13);
}

#[test]
fn real_acm_poison_halts_before_second_read_ack_or_another_executor_poll() {
    exercise(14);
}

#[cfg(feature = "t1s")]
#[test]
fn real_plca_parser_owner_readback_and_applied_ack() { exercise(40); }

#[test]
fn real_t1l_reports_span_acm_packets_without_truncation() {exercise(52);}
#[cfg(feature = "t1s")]
#[test]
fn real_plca_dtr_cancellation_and_lost_ack_never_replays_suffix() { exercise(41); exercise(42); }
#[cfg(feature = "t1s")]
#[test]
fn real_plca_partial_error_is_not_applied_and_survives_reconnect_read() { exercise(43); }



#[cfg(switching)]
#[test]
fn real_fdb_listing_streams_all_rows_and_cancels_without_holding_router_or_replaying_suffix() {exercise(49);exercise(50);}

#[test]
fn real_system_stats_streams_one_owned_snapshot_in_bounded_pages() {exercise(51);}

#[cfg(feature = "t1s")]
#[test]
fn real_global_reset_ack_waits_for_all_eighteen_counter_reads() {
    if crate::test_support::isolated("admin_usb_tests::full_ports::real_global_reset_ack_waits_for_all_eighteen_counter_reads") {return;}
    exercise(53);
}

#[test]
fn real_health_includes_every_available_module_without_bus_io() {exercise(54);}

#[test]
fn real_reboot_acknowledges_before_the_usb_grace_period() {exercise(55);}

}

#[test]
fn real_reboot_final_save_includes_grace_edits_after_acm_disconnect() {exercise(62);}

#[test]
fn real_acm_config_status_stats_and_verified_erase_cancel_autosave() {exercise(67);}


// PLCA sequences yield once after each register access; the model never waits otherwise.
fn complete<T>(f: impl core::future::Future<Output = T>) -> T {
    let mut f = core::pin::pin!(f);
    let mut cx = core::task::Context::from_waker(core::task::Waker::noop());
    for _ in 0..64 {
        if let core::task::Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
    panic!("register model must complete");
}

//! Fake endpoints around the real CDC-NCM Builder/Receiver.
//! No device, host or wire timing is simulated here.
use core::{
    future::{Future, poll_fn},
    pin::pin,
    task::{Context, Poll, Waker},
};
use embassy_usb::{
    Builder, Config, Handler,
    class::cdc_ncm::{CdcNcmClass, Receiver, Sender, State, Notifications},
    types::InterfaceNumber,
};
use embassy_usb_driver::*;
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
};

#[derive(Default)]
struct SharedInner {
    enabled: Cell<bool>,
    notification_hold: Cell<bool>,
    bulk_hold: Cell<bool>,
    bulk_hold_after: Cell<Option<usize>>,
    bulk_cancelled: Cell<u32>,
    notification_attempts: Cell<usize>,
    notification_cancelled: Cell<usize>,
    notification_disabled: Cell<bool>,
    packets: RefCell<VecDeque<Result<Vec<u8>, EndpointError>>>,
    reads: Cell<usize>,
    writes: RefCell<Vec<(u8, Vec<u8>)>>,
    events: RefCell<VecDeque<Event>>,
    setups: RefCell<VecDeque<[u8; 8]>>,
    control_in: RefCell<Vec<Vec<u8>>>,
    control_out: RefCell<VecDeque<Vec<u8>>>,
}
type Shared = Rc<SharedInner>;
struct NotificationAttempt { shared: Shared, finished: bool }
impl Drop for NotificationAttempt {
    fn drop(&mut self) {
        if !self.finished {
            self.shared.notification_cancelled.set(self.shared.notification_cancelled.get()+1);
        }
    }
}
struct BulkAttempt {shared:Shared,finished:bool}
impl Drop for BulkAttempt {fn drop(&mut self) {if !self.finished {self.shared.bulk_cancelled.set(self.shared.bulk_cancelled.get()+1);}}}
struct FakeDriver {
    shared: Shared,
    next_in: usize,
    next_out: usize,
}
struct FakeEndpoint {
    shared: Shared,
    info: EndpointInfo,
}
struct FakeBusControl {
    shared: Shared,
}
impl Endpoint for FakeEndpoint {
    fn info(&self) -> &EndpointInfo {
        &self.info
    }
    async fn wait_enabled(&mut self) {
        poll_fn(|_| {
            if self.shared.enabled.get() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
impl EndpointOut for FakeEndpoint {
    // As on the hardware endpoint, a transfer also ends on a full buffer;
    // the trait's default loop ends only on a short packet.
    async fn read_transfer(&mut self, out: &mut [u8]) -> Result<usize, EndpointError> {
        let mut length = 0;
        while length < out.len() {
            let n = self.read(&mut out[length..]).await?;
            length += n;
            if n < self.info.max_packet_size as usize { break; }
        }
        Ok(length)
    }
    async fn read(&mut self, out: &mut [u8]) -> Result<usize, EndpointError> {
        poll_fn(|_| {
            if !self.shared.enabled.get() {
                return Poll::Ready(Err(EndpointError::Disabled));
            }
            let Some(packet) = self.shared.packets.borrow_mut().pop_front() else {
                return Poll::Pending;
            };
            self.shared.reads.set(self.shared.reads.get() + 1);
            Poll::Ready(packet.and_then(|data| {
                assert!(data.len() <= self.info.max_packet_size as usize);
                if data.len() > out.len() {
                    return Err(EndpointError::BufferOverflow);
                }
                out[..data.len()].copy_from_slice(&data);
                Ok(data.len())
            }))
        })
        .await
    }
}
impl EndpointIn for FakeEndpoint {
    async fn write(&mut self, bytes: &[u8]) -> Result<(), EndpointError> {
        if !self.shared.enabled.get() {
            return Err(EndpointError::Disabled);
        }
        assert!(bytes.len() <= self.info.max_packet_size as usize);
        // Native-only control: default false preserves immediate fixture completion.
        if self.info.ep_type == EndpointType::Interrupt {
            self.shared.notification_attempts.set(self.shared.notification_attempts.get() + 1);
            if self.shared.notification_disabled.get() {
                assert!(self.shared.notification_attempts.get() <= 2,
                    "notification retries spun without returning control to the USB owner");
                return Err(EndpointError::Disabled);
            }
            let mut attempt=NotificationAttempt {shared:self.shared.clone(),finished:false};
            poll_fn(|_| if self.shared.notification_hold.get() { Poll::Pending } else { Poll::Ready(()) }).await;
            attempt.finished=true;
        }
        if self.info.ep_type==EndpointType::Bulk {
            let mut attempt=BulkAttempt {shared:self.shared.clone(),finished:false};
            poll_fn(|_|if self.shared.bulk_hold.get() || self.shared.bulk_hold_after.get().is_some_and(|n|self.shared.writes.borrow().len()>=n) {Poll::Pending}else{Poll::Ready(())}).await;
            attempt.finished=true;
        }
        self.shared
            .writes
            .borrow_mut()
            .push((self.info.addr.into(), bytes.to_vec()));
        Ok(())
    }
}
impl<'d> Driver<'d> for FakeDriver {
    type EndpointOut = FakeEndpoint;
    type EndpointIn = FakeEndpoint;
    type Bus = FakeBusControl;
    type ControlPipe = FakeBusControl;
    fn alloc_endpoint_out(
        &mut self,
        ep_type: EndpointType,
        addr: Option<EndpointAddress>,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> Result<FakeEndpoint, EndpointAllocError> {
        let addr =
            addr.unwrap_or_else(|| EndpointAddress::from_parts(self.next_out, Direction::Out));
        self.next_out += 1;
        Ok(FakeEndpoint {
            shared: self.shared.clone(),
            info: EndpointInfo {
                addr,
                ep_type,
                max_packet_size,
                interval_ms,
            },
        })
    }
    fn alloc_endpoint_in(
        &mut self,
        ep_type: EndpointType,
        addr: Option<EndpointAddress>,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> Result<FakeEndpoint, EndpointAllocError> {
        let addr = addr.unwrap_or_else(|| EndpointAddress::from_parts(self.next_in, Direction::In));
        self.next_in += 1;
        Ok(FakeEndpoint {
            shared: self.shared.clone(),
            info: EndpointInfo {
                addr,
                ep_type,
                max_packet_size,
                interval_ms,
            },
        })
    }
    fn start(self, _: u16) -> (FakeBusControl, FakeBusControl) {
        (
            FakeBusControl {
                shared: self.shared.clone(),
            },
            FakeBusControl {
                shared: self.shared,
            },
        )
    }
}
impl Bus for FakeBusControl {
    async fn enable(&mut self) {
        self.shared.enabled.set(true);
    }
    async fn disable(&mut self) {
        self.shared.enabled.set(false);
    }
    async fn poll(&mut self) -> Event {
        poll_fn(|_| {
            self.shared
                .events
                .borrow_mut()
                .pop_front()
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
    // Intentionally keep the endpoint's externally visible enable state stable:
    // the class must notice callbacks even across a rapid disable/re-enable.
    fn endpoint_set_enabled(&mut self, _: EndpointAddress, _: bool) {}
    fn endpoint_set_stalled(&mut self, _: EndpointAddress, _: bool) {}
    fn endpoint_is_stalled(&mut self, _: EndpointAddress) -> bool {
        false
    }
    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }
}
impl ControlPipe for FakeBusControl {
    fn max_packet_size(&self) -> usize {
        64
    }
    async fn setup(&mut self) -> [u8; 8] {
        poll_fn(|_| {
            self.shared
                .setups
                .borrow_mut()
                .pop_front()
                .map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }
    async fn data_out(&mut self, buf: &mut [u8], _: bool, _: bool) -> Result<usize, EndpointError> {
        let data = self.shared.control_out.borrow_mut().pop_front().expect("control OUT data queued");
        buf[..data.len()].copy_from_slice(&data);
        Ok(data.len())
    }
    async fn data_in(&mut self, bytes: &[u8], _: bool, _: bool) -> Result<(), EndpointError> {
        self.shared.control_in.borrow_mut().push(bytes.to_vec());
        Ok(())
    }
    async fn accept(&mut self) {}
    async fn reject(&mut self) {
        panic!("unexpected rejected native SETUP")
    }
    async fn accept_set_address(&mut self, _: u8) {}
}

fn fixture(
    f: impl FnOnce(
        &mut Receiver<'_, FakeDriver>,
        &mut Sender<'_, FakeDriver>,
        &Shared,
        InterfaceNumber,
        [EndpointAddress; 2],
        &dyn Fn() -> Option<[u32; 5]>,
    ),
) {
    device_fixture(|rx, tx, shared, interface, endpoints, snapshot, _device| {
        f(rx, tx, shared, interface, endpoints, snapshot);
    });
}

fn device_fixture(
    f: impl FnOnce(
        &mut Receiver<'_, FakeDriver>,
        &mut Sender<'_, FakeDriver>,
        &Shared,
        InterfaceNumber,
        [EndpointAddress; 2],
        &dyn Fn() -> Option<[u32; 5]>,
        &mut embassy_usb::UsbDevice<'_, FakeDriver>,
    ),
) {
    notification_fixture(None, |rx,tx,shared,interface,endpoints,snapshot,device,_notifications| {
        f(rx,tx,shared,interface,endpoints,snapshot,device);
    });
}

fn notification_fixture(
    session: Option<&crate::usb_session::Session>,
    f: impl FnOnce(
        &mut Receiver<'_, FakeDriver>,
        &mut Sender<'_, FakeDriver>,
        &Shared,
        InterfaceNumber,
        [EndpointAddress; 2],
        &dyn Fn() -> Option<[u32; 5]>,
        &mut embassy_usb::UsbDevice<'_, FakeDriver>,
        &mut Notifications<'_, FakeDriver>,
    ),
) {
    let _ncm = crate::test_support::ncm_class_lock();
    let shared = Shared::default();
    shared.enabled.set(true);
    let driver = FakeDriver {
        shared: shared.clone(),
        next_in: 1,
        next_out: 1,
    };
    let mut config = Config::new(0x1209, 0x1234);
    config.device_class = 0xef;
    config.device_sub_class = 2;
    config.device_protocol = 1;
    let mut desc = [0; 256];
    let mut bos = [0; 64];
    let mut msos = [0; 64];
    let mut ctrl = [0; 64];
    let mut state = State::new();
    let mut builder = Builder::new(driver, config, &mut desc, &mut bos, &mut msos, &mut ctrl);
    let class = CdcNcmClass::new(
        &mut builder,
        &mut state,
        [0x10, 0x20, 0x30, 0x40, 0x50, 0x60],
        512,
    );
    let interface = class.data_interface();
    let endpoints = class.data_endpoints();

    let snapshot = || {

        {
            None
        }
    };
    let mut sender = core::mem::MaybeUninit::uninit();
    let mut receiver = core::mem::MaybeUninit::uninit();
    let mut notifications = core::mem::MaybeUninit::uninit();
    let sender_address = sender.as_mut_ptr();
    let receiver_address = receiver.as_mut_ptr();
    let (mut sender, mut receiver, mut notifications) = class.split_in_place(&mut sender, &mut receiver, &mut notifications);
    assert_eq!(sender as *mut _, sender_address);
    assert_eq!(receiver as *mut _, receiver_address);
    let observer = session.map(|s| crate::usb_session::UsbEvents::new(s, interface, endpoints));

    let mut observer = observer;
    if let Some(events) = observer.as_mut() { builder.handler(events); }
    let mut device = builder.build();
    f(
        &mut receiver,
        &mut sender,
        &shared,
        interface,
        endpoints,
        &snapshot,
        &mut device,
        &mut notifications,
    );
}
fn drive<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..256 {
        if let Poll::Ready(v) = future.as_mut().poll(&mut cx) {
            return v;
        }
    }
    panic!("native bounded future stayed pending")
}
fn word(data: &mut [u8], at: usize, value: usize) {
    data[at..at + 2].copy_from_slice(&(value as u16).to_le_bytes());
}
fn ntb(lengths: &[usize], tag: u8) -> (Vec<u8>, Vec<Vec<u8>>) {
    let table = 8 + 4 * (lengths.len() + 1);
    let mut data = vec![0; 12 + table];
    data[..6].copy_from_slice(b"NCMH\x0c\0");
    word(&mut data, 10, 12);
    data[12..16].copy_from_slice(b"NCM0");
    word(&mut data, 16, table);
    let mut frames = Vec::new();
    for (i, &len) in lengths.iter().enumerate() {
        while (data.len() + 14) % 4 != 0 {
            data.push(0);
        }
        let start = data.len();
        let bytes: Vec<_> = (0..len)
            .map(|n| tag.wrapping_add((i * 53 + n * 29) as u8))
            .collect();
        data.extend_from_slice(&bytes);
        word(&mut data, 20 + 4 * i, start);
        word(&mut data, 22 + 4 * i, len);
        frames.push(bytes);
    }
    let len = data.len();
    word(&mut data, 8, len);
    (data, frames)
}
fn push(shared: &Shared, bytes: &[u8]) {
    for chunk in bytes.chunks(512) {
        shared.packets.borrow_mut().push_back(Ok(chunk.to_vec()));
    }
    if bytes.len() % 512 == 0 {
        shared.packets.borrow_mut().push_back(Ok(Vec::new()));
    }
}
#[test]
fn ncm_batch_receiver_keeps_six_exact_frames_and_only_reads_one_ntb() {
    fixture(|rx, _, shared, _, _, snapshot| {
        let (bytes, frames) = ntb(&[14, 1514, 128, 512, 60, 994], 7);
        push(shared, &bytes);
        for (i, expected) in frames.iter().enumerate() {
            let mut out = [0xa5; 1514];
            let n = drive(rx.read_packet(&mut out)).unwrap();
            assert_eq!(&out[..n], expected);
            assert!(out[n..].iter().all(|v| *v == 0xa5));
            assert_eq!(shared.reads.get(), bytes.len().div_ceil(512));
            if let Some(s) = snapshot() {
                assert_eq!(s[0], 0);
                assert_eq!(s[3], 1, "cached sibling {i} is not a new USB NTB");
            }
        }
        let (fresh, expected) = ntb(&[60], 91);
        push(shared, &fresh);
        let mut out = [0; 1514];
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], expected[0]);
        if let Some(s) = snapshot() {
            assert_eq!(s[3], 2);
        }
    });
}
#[test]
fn ncm_batch_receiver_exact_9216_and_next_zlp_are_bounded() {
    fixture(|rx, _, shared, _, _, _| {
        let (mut bytes, frames) = ntb(&[1514; 6], 3);
        bytes.resize(9216, 0xcc);
        push(shared, &bytes);
        for expected in frames {
            let mut out = [0; 1514];
            assert_eq!(drive(rx.read_packet(&mut out)), Ok(1514));
            assert_eq!(out.as_slice(), expected);
        }
        assert_eq!(shared.reads.get(), 18); // Stops at maximum, ZLP is still in endpoint queue.
        let (fresh, frames) = ntb(&[14], 90);
        push(shared, &fresh);
        let mut out = [0; 1514];
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
        assert_eq!(shared.reads.get(), 20);
    });
}
#[test]
fn ncm_batch_receiver_rejects_malformed_last_entry_without_exposing_prefix() {
    fixture(|rx, _, shared, _, _, snapshot| {
        let (mut bad, _) = ntb(&[128; 6], 1);
        word(&mut bad, 40, 65534);
        push(shared, &bad);
        let mut out = [0xa5; 1514];
        {
            let mut f = pin!(rx.read_packet(&mut out));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        assert_eq!(out, [0xa5; 1514]);
        if let Some(s) = snapshot() {
            assert_eq!(s[3], 0);
            assert_eq!(s[0], 0);
        }
        let (fresh, frames) = ntb(&[128], 90);
        push(shared, &fresh);
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}
#[test]
fn ncm_batch_receiver_small_output_retires_all_remaining_siblings() {
    fixture(|rx, _, shared, _, _, _| {
        let (bytes, frames) = ntb(&[14, 128, 60], 4);
        push(shared, &bytes);
        let mut out = [0; 1514];
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
        let mut small = [0xa5; 127];
        let reads = shared.reads.get();
        assert_eq!(
            drive(rx.read_packet(&mut small)),
            Err(EndpointError::BufferOverflow)
        );
        assert_eq!(small, [0xa5; 127]);
        assert_eq!(shared.reads.get(), reads);
        let (fresh, frames) = ntb(&[60], 90);
        push(shared, &fresh);
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}
#[test]
fn ncm_batch_receiver_cancellation_drops_partial_metadata_without_reusing_old_offset() {
    fixture(|rx, _, shared, _, _, snapshot| {
        let (bytes, _) = ntb(&[1514; 6], 1);
        shared
            .packets
            .borrow_mut()
            .push_back(Ok(bytes[..512].to_vec()));
        let mut out = [0xa5; 1514];
        {
            let mut f = pin!(rx.read_packet(&mut out));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(f.as_mut().poll(&mut cx).is_pending());
            if let Some(s) = snapshot() {
                assert_eq!(s[0], 0, "whole-transfer completion has not been published");
            }
        }
        assert_eq!(out, [0xa5; 1514]);
        if let Some(s) = snapshot() {
            assert_eq!(s[0], 0);
            assert_eq!(s[3], 0);
        }
        let (fresh, frames) = ntb(&[60], 92);
        push(shared, &fresh);
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}
#[test]
fn ncm_batch_receiver_endpoint_error_during_assembly_publishes_no_prefix() {
    fixture(|rx, _, shared, _, _, snapshot| {
        let (bytes, _) = ntb(&[1514; 6], 1);
        shared
            .packets
            .borrow_mut()
            .extend([Ok(bytes[..512].to_vec()), Err(EndpointError::Disabled)]);
        let mut out = [0xa5; 1514];
        assert_eq!(
            drive(rx.read_packet(&mut out)),
            Err(EndpointError::Disabled)
        );
        assert_eq!(out, [0xa5; 1514]);
        if let Some(s) = snapshot() {
            assert_eq!(s[0], 0);
            assert_eq!(s[3], 0);
        }
        let (fresh, frames) = ntb(&[60], 94);
        push(shared, &fresh);
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}
#[test]
fn ncm_batch_wait_connection_retires_cache_before_waiting_for_enabled() {
    fixture(|rx, _, shared, _, _, _| {
        let (bytes, _) = ntb(&[128; 3], 1);
        push(shared, &bytes);
        let mut out = [0; 1514];
        drive(rx.read_packet(&mut out)).unwrap();
        shared.enabled.set(false);
        {
            let mut f = pin!(rx.wait_connection());
            let mut cx = Context::from_waker(Waker::noop());
            assert!(f.as_mut().poll(&mut cx).is_pending());
        }
        shared.enabled.set(true);
        drive(rx.wait_connection()).unwrap();
        let (fresh, frames) = ntb(&[60], 96);
        push(shared, &fresh);
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}
#[test]
fn startup_rx_admission_does_not_wait_for_host_notification_read() {
    fixture(|rx, _, shared, _, _, _| {
        shared.notification_hold.set(true);
        let mut cx=Context::from_waker(Waker::noop());
        let mut connection=pin!(rx.wait_connection());
        assert!(matches!(connection.as_mut().poll(&mut cx),Poll::Ready(Ok(()))),
            "RX admission is waiting for the host to consume interrupt IN");
    });
}

#[test]
fn startup_notifications_are_independent_cancel_old_control_and_wake_without_rx() {
    use std::sync::{Arc,atomic::{AtomicUsize,Ordering}};
    struct Count(AtomicUsize);
    impl std::task::Wake for Count {
        fn wake(self:Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}
    }
    notification_fixture(None, |rx,_,shared,interface,_,_,device,notifications| {
        let count=Arc::new(Count(AtomicUsize::new(0)));let waker=Waker::from(count.clone());
        let mut notify_cx=Context::from_waker(&waker);
        let mut cx=Context::from_waker(Waker::noop());
        let mut usb=pin!(device.run());let mut notify=pin!(notifications.run());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),0);
        shared.notification_hold.set(true);
        shared.events.borrow_mut().extend([Event::PowerDetected,Event::Reset]);
        setup(shared,0,5,1,0,0);setup(shared,0,9,1,0,0);
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(count.0.load(Ordering::Relaxed)>0,"control did not wake the independent notification owner");
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),1);
        drive(rx.wait_connection()).unwrap();
        let (ntb,frames)=ntb(&[60],23);push(shared,&ntb);
        assert_eq!(drive(rx.read_packet_ref()).unwrap(),frames[0]);
        assert!(shared.writes.borrow().is_empty(),"notification was intentionally never consumed");

        // ALT0 must cancel the old notification even though the fake endpoint
        // remains enabled. ALT1 posts a fresh notification, not the old future.
        setup(shared,1,11,0,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_cancelled.get(),1);
        assert_eq!(shared.notification_attempts.get(),1);
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),2);
        shared.notification_hold.set(false);
        for _ in 0..4 {assert!(notify.as_mut().poll(&mut notify_cx).is_pending());}
        assert_eq!(shared.notification_attempts.get(),3);
        assert_eq!(shared.writes.borrow().len(),2,"one speed/carrier pair per generation");
        assert_eq!(shared.writes.borrow()[0].1[1],0x2a);
        assert_eq!(&shared.writes.borrow()[1].1,&[0xa1,0,0,0,0,0,0,0]);

        shared.events.borrow_mut().push_back(Event::Suspend);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),3);
        shared.events.borrow_mut().push_back(Event::Resume);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),5);
        shared.events.borrow_mut().push_back(Event::Reset);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut notify_cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),5);
    });
}

#[test]
fn startup_notification_disabled_returns_control_instead_of_spinning() {
    notification_fixture(None, |_,_,shared,interface,_,_,device,notifications| {
        let mut cx=Context::from_waker(Waker::noop());
        let mut usb=pin!(device.run());let mut notify=pin!(notifications.run());
        shared.events.borrow_mut().extend([Event::PowerDetected,Event::Reset]);
        setup(shared,0,5,1,0,0);setup(shared,0,9,1,0,0);
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        shared.notification_disabled.set(true);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),1);
        shared.notification_disabled.set(false);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),1,"retry must wait for a new control generation");
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.notification_attempts.get(),3);
        assert_eq!(shared.writes.borrow().len(),2);
    });
}
#[test]
fn notifications_start_disconnected_and_send_speed_before_carrier() {
    notification_fixture(None, |_,_,shared,interface,_,_,device,notifications| {
        let link=notifications.link_state();
        let mut cx=Context::from_waker(Waker::noop());
        let mut usb=pin!(device.run());let mut notify=pin!(notifications.run());
        shared.events.borrow_mut().extend([Event::PowerDetected,Event::Reset]);
        setup(shared,0,5,1,0,0);setup(shared,0,9,1,0,0);
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        {
            let writes=shared.writes.borrow();
            assert_eq!(writes[0].1[1],0x2a,"speed notification must precede carrier");
            assert_eq!(writes.len(),2);
            assert_eq!(writes[1].1,[0xa1,0,0,0,0,0,0,0],"no physical port is up");
        }
        link.set_link(true,10_000_000);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.writes.borrow().len(),4);
        assert_eq!(shared.writes.borrow()[2].1,[0xa1,0x2a,0,0,0,0,8,0,0x80,0x96,0x98,0,0x80,0x96,0x98,0]);
        assert_eq!(shared.writes.borrow()[3].1,[0xa1,0,1,0,0,0,0,0]);
        link.set_link(true,10_000_000);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.writes.borrow().len(),4,"unchanged carrier must not notify");
        link.set_link(false,0);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.writes.borrow().len(),6);
        assert_eq!(shared.writes.borrow()[4].1,shared.writes.borrow()[2].1,"retain last physical speed when down");
        assert_eq!(shared.writes.borrow()[5].1,[0xa1,0,0,0,0,0,0,0]);
        setup(shared,1,11,0,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        link.set_link(true,10_000_000);
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.writes.borrow().len(),6,"ALT0 must remain silent");
        setup(shared,1,11,1,u8::from(interface) as u16,0);
        assert!(usb.as_mut().poll(&mut cx).is_pending());
        assert!(notify.as_mut().poll(&mut cx).is_pending());
        assert_eq!(shared.writes.borrow().len(),8);
        assert_eq!(shared.writes.borrow()[7].1[2],1);
    });
}
#[test]
fn ncm_batch_empty_ntb_work_yields_without_touching_output() {
    fixture(|rx, _, shared, _, _, _| {
        shared
            .packets
            .borrow_mut()
            .extend((0..10).map(|_| Ok(Vec::new())));
        let mut out = [0xa5; 1514];
        {
            let mut f = pin!(rx.read_packet(&mut out));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(f.as_mut().poll(&mut cx).is_pending());
            assert_eq!(shared.reads.get(), 1);
        }
        assert_eq!(out, [0xa5; 1514]);
        assert_eq!(shared.packets.borrow().len(), 9);
    });
}

#[test]
fn ncm_batch_single_frame_in_sender_is_unchanged_even_at_packet_boundary() {
    fixture(|_, tx, shared, _, endpoints, snapshot| {
        for length in [14, 128, 482, 1514] {
            shared.writes.borrow_mut().clear();
            let data = vec![0x61; length];
            drive(tx.write_packet(&data)).unwrap();
            let writes = shared.writes.borrow();
            assert!(writes.iter().all(|(ep, _)| *ep == u8::from(endpoints[1])));
            let bytes: Vec<_> = writes.iter().flat_map(|(_, b)| b.iter().copied()).collect();
            assert_eq!(&bytes[..6], b"NCMH\x0c\0");
            assert_eq!(
                u16::from_le_bytes(bytes[8..10].try_into().unwrap()) as usize,
                length + 30
            );
            assert_eq!(bytes.len(), length + 30);
            assert_eq!(&bytes[30..], data);
            assert_eq!(&bytes[24..30], &[0; 6]);
            if length == 482 {
                assert_eq!(writes.len(), 2);
                assert_eq!(writes[1].1.len(), 0);
            }
        }
        if let Some(s) = snapshot() {
            assert_eq!(s[4], 4);
            assert_eq!(s[1], 0);
            assert_eq!(s[2], 0);
        }
    });
}

#[test]
fn ncm_batch_first_output_error_counts_one_ntb_and_exposes_no_frame() {
    fixture(|rx, _, shared, _, _, snapshot| {
        let (bytes, _) = ntb(&[14, 60, 128], 17);
        push(shared, &bytes);
        let mut out = [0xa5; 13];
        assert_eq!(
            drive(rx.read_packet(&mut out)),
            Err(EndpointError::BufferOverflow)
        );
        assert_eq!(out, [0xa5; 13]);
        if let Some(s) = snapshot() {
            assert_eq!(s[0], 0);
            assert_eq!(s[3], 1);
        }
        let (fresh, frames) = ntb(&[60], 101);
        push(shared, &fresh);
        let mut out = [0; 1514];
        let n = drive(rx.read_packet(&mut out)).unwrap();
        assert_eq!(&out[..n], frames[0]);
    });
}

#[test]
fn ncm_batch_borrowed_frames_become_independent_owned_frames_before_next_ntb() {
    use crate::frame::Frame;
    fixture(|rx, _, shared, _, _, snapshot| {
        let (bytes, frames) = ntb(&[14, 60, 128, 512, 994, 1514], 29);
        push(shared, &bytes);
        let mut owned = Vec::new();
        for expected in &frames {
            let bytes = drive(rx.read_packet_ref()).unwrap();
            owned.push(Frame::copy_from(bytes).unwrap());
            assert_eq!(owned.last().unwrap().data(), expected);
        }
        let (fresh, expected) = ntb(&[1514], 109);
        push(shared, &fresh);
        let fresh = Frame::copy_from(drive(rx.read_packet_ref()).unwrap()).unwrap();
        assert_eq!(fresh.data(), expected[0]);
        for (owned, expected) in owned.iter().zip(&frames) {
            assert_eq!(owned.data(), expected);
        }
        if let Some(s) = snapshot() {
            assert_eq!(s[3], 2);
        }
    });
}

fn setup(shared: &Shared, kind: u8, request: u8, value: u16, index: u16, length: u16) {
    let mut packet = [kind, request, 0, 0, 0, 0, 0, 0];
    packet[2..4].copy_from_slice(&value.to_le_bytes());
    packet[4..6].copy_from_slice(&index.to_le_bytes());
    packet[6..8].copy_from_slice(&length.to_le_bytes());
    shared.setups.borrow_mut().push_back(packet);
}

#[test]
fn ncm_batch_real_class_callbacks_retire_cached_data_without_endpoint_read() {
    device_fixture(|rx, _, shared, interface, endpoints, _, device| {
        {
            let mut run = pin!(device.run_until_suspend());
            let mut cx = Context::from_waker(Waker::noop());
            shared
                .events
                .borrow_mut()
                .extend([Event::PowerDetected, Event::Reset]);
            setup(shared, 0, 5, 1, 0, 0); // SET_ADDRESS
            setup(shared, 0, 9, 1, 0, 0); // SET_CONFIGURATION
            setup(shared, 1, 11, 1, u8::from(interface) as u16, 0);
            assert!(run.as_mut().poll(&mut cx).is_pending());
            drive(rx.wait_connection()).unwrap();
            // Verify the actual Control handler response, not just protocol.rs.
            setup(shared, 0xa1, 0x80, 0, 0, 28);
            setup(shared, 0xa1, 0x85, 0, 0, 4);
            assert!(run.as_mut().poll(&mut cx).is_pending());
            let responses = shared.control_in.borrow();
            assert_eq!(responses.len(), 2);
            let p = &responses[0];
            assert_eq!(p.len(), 28);
            assert_eq!(u32::from_le_bytes(p[4..8].try_into().unwrap()), 4096);
            assert_eq!(u32::from_le_bytes(p[16..20].try_into().unwrap()), 9215);
            assert_eq!(&p[26..], [6, 0]);
            assert_eq!(responses[1], 4096u32.to_le_bytes());
            drop(responses);
            // A host may ask for NTBs as small as 2048 bytes (CDC NCM 1.0, table 6-4). This
            // device-wide size is why the fixture holds `ncm_class_lock`; a bus reset or the data
            // interface's alternate 0 gives the full buffer back (actions 0 and 2 below).
            shared.control_out.borrow_mut().push_back(2048u32.to_le_bytes().to_vec());
            setup(shared, 0x21, 0x86, 0, 0, 4);
            setup(shared, 0xa1, 0x85, 0, 0, 4);
            assert!(run.as_mut().poll(&mut cx).is_pending());
            assert_eq!(shared.control_in.borrow()[2], 2048u32.to_le_bytes());
            use embassy_usb::class::cdc_ncm::{in_ntb_limit, InLimit};
            assert_eq!(in_ntb_limit(), InLimit { bytes: 2048, datagrams: 32 });
            // The 8-byte form (bmNetworkCapabilities bit 5) also bounds the datagrams; its reply
            // is 8 bytes.
            let request = [2048u32.to_le_bytes(), [2, 0, 0, 0]].concat();
            shared.control_out.borrow_mut().push_back(request.clone());
            setup(shared, 0x21, 0x86, 0, 0, 8);
            setup(shared, 0xa1, 0x85, 0, 0, 8);
            assert!(run.as_mut().poll(&mut cx).is_pending());
            assert_eq!(shared.control_in.borrow()[3], request);
            assert_eq!(in_ntb_limit(), InLimit { bytes: 2048, datagrams: 2 });
            // Ordinary SETUP traffic and an unrelated communication-interface
            // alternate must not retire the two validated cached siblings.
            let (warm, expected) = ntb(&[128; 3], 21);
            push(shared, &warm);
            assert_eq!(drive(rx.read_packet_ref()).unwrap(), expected[0]);
            let reads = shared.reads.get();
            setup(shared, 0xa1, 0x80, 0, 0, 28);
            setup(shared, 0x21, 0x43, 0x0f, 0, 0);
            setup(shared, 1, 11, 0, 0, 0);
            for endpoint in endpoints {
                setup(shared, 2, 3, 0, u8::from(endpoint) as u16, 0);
                setup(shared, 2, 1, 0, u8::from(endpoint) as u16, 0);
            }
            assert!(run.as_mut().poll(&mut cx).is_pending());
            assert_eq!(drive(rx.read_packet_ref()).unwrap(), expected[1]);
            assert_eq!(drive(rx.read_packet_ref()).unwrap(), expected[2]);
            assert_eq!(shared.reads.get(), reads);
            assert_eq!(in_ntb_limit(), InLimit { bytes: 2048, datagrams: 2 });
            for action in 0..4 {
                let (bytes, _) = ntb(&[128; 3], 30 + action);
                push(shared, &bytes);
                drive(rx.read_packet_ref()).unwrap();
                // A repeated SET_CONFIGURATION returns the data interface to alternate 0 too
                // (USB 2.0 9.1.1.5), which resets the host's NTB input size.
                if matches!(action, 1 | 2) {
                    shared.control_out.borrow_mut().push_back(2048u32.to_le_bytes().to_vec());
                    setup(shared, 0x21, 0x86, 0, 0, 4);
                    assert!(run.as_mut().poll(&mut cx).is_pending());
                    assert_eq!(in_ntb_limit(), InLimit { bytes: 2048, datagrams: 32 });
                }
                let reads = shared.reads.get();
                match action {
                    0 => shared.events.borrow_mut().push_back(Event::Reset),
                    1 => setup(shared, 0, 9, 1, 0, 0),
                    2 => setup(shared, 1, 11, 0, u8::from(interface) as u16, 0),
                    _ => setup(shared, 1, 11, 1, u8::from(interface) as u16, 0),
                }
                assert!(run.as_mut().poll(&mut cx).is_pending());
                if matches!(action, 0..=2) {
                    assert_eq!(in_ntb_limit(), InLimit::MAX);
                }
                assert!(shared.enabled.get()); // Not an observed endpoint Disabled error.
                assert_eq!(drive(rx.read_packet_ref()), Err(EndpointError::Disabled));
                assert_eq!(shared.reads.get(), reads);
                // Reconfigure/re-enable using the SAME running UsbDevice future.
                setup(shared, 0, 9, 1, 0, 0);
                setup(shared, 1, 11, 1, u8::from(interface) as u16, 0);
                assert!(run.as_mut().poll(&mut cx).is_pending());
                drive(rx.wait_connection()).unwrap();
                let (fresh, frames) = ntb(&[60], 110 + action);
                push(shared, &fresh);
                assert_eq!(drive(rx.read_packet_ref()).unwrap(), frames[0]);
            }
        }
        // Respect UsbDevice's drop contract; no second run over an abandoned loop.
        let (bytes, _) = ntb(&[128; 3], 1);
        push(shared, &bytes);
        drive(rx.read_packet_ref()).unwrap();
        let reads = shared.reads.get();
        drive(device.disable());
        assert_eq!(drive(rx.read_packet_ref()), Err(EndpointError::Disabled));
        assert_eq!(shared.reads.get(), reads);
    });
}

#[test]
fn ncm_batch_real_class_reset_during_pending_assembly_cannot_publish_old_bytes() {
    device_fixture(|rx, _, shared, _, _, snapshot, device| {
        let mut cx = Context::from_waker(Waker::noop());
        {
            let mut run = pin!(device.run_until_suspend());
            let (bytes, _) = ntb(&[1514; 6], 9);
            shared
                .packets
                .borrow_mut()
                .push_back(Ok(bytes[..512].to_vec()));
            {
                let mut read = pin!(rx.read_packet_ref());
                assert!(read.as_mut().poll(&mut cx).is_pending());
                shared.events.borrow_mut().push_back(Event::Reset);
                assert!(run.as_mut().poll(&mut cx).is_pending());
                // A generation wake cancels without waiting for another packet
                // from the retired session (the HAL retires its DMA descriptor).
                let reads_before = shared.reads.get();
                assert_eq!(
                    read.as_mut().poll(&mut cx),
                    Poll::Ready(Err(EndpointError::Disabled))
                );
                assert_eq!(shared.reads.get(), reads_before);
            }
            if let Some(s) = snapshot() {
                assert_eq!(s[0], 0);
                assert_eq!(s[3], 0);
            }
            drive(rx.wait_connection()).unwrap();
            let (fresh, frames) = ntb(&[60], 119);
            push(shared, &fresh);
            assert_eq!(drive(rx.read_packet_ref()).unwrap(), frames[0]);
        }
        drive(device.disable());
    });
}

#[path = "isolated_receiver_tests.rs"]
mod isolated_receiver_tests;

#[test]
fn real_ncm_send_task_cancels_old_in_then_releases_writer_and_queued_leases_on_every_session_cause() {
    use crate::{usb_session::{Session,UsbEvents},forward::{Queue,SlotPacket},ncm_tasks::{self,Traffic}};
    for length in [60,1514] {
    for action in [0,1,2,3,4,7,8] {
        fixture(|_,tx,shared,interface,endpoints,_| {
            let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

            events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();assert!(session.mark_ready(epoch));

            assert_eq!(session.active(),epoch);let queue:&'static Queue=Box::leak(Box::new(Queue::new()));let traffic=Traffic::new();
            let enqueue=|epoch,tag| {let mut frame=queue.pool().allocate().unwrap();assert!(frame.append(&vec![tag;length]));assert!(queue.try_send_slot(SlotPacket {epoch,frame}).is_ok());};
            shared.bulk_hold.set(true);enqueue(epoch,0x11);
            let mut run=pin!(ncm_tasks::send(async |ntb:crate::ntb_egress::Transmission<'static>| tx.write_ntb(ntb.ntb()).await.map(|()|ncm_tasks::SendCompletion::Sent),&session,queue,&traffic));let mut cx=Context::from_waker(Waker::noop());assert!(run.as_mut().poll(&mut cx).is_pending());
            for _ in 0..if length==60 {32}else{2} {enqueue(epoch,0x22);}assert_eq!(queue.pool().in_use(),0);
            match action {0=>events.reset(),1=>events.set_alternate_setting(interface,0),2=>events.configured(false),3=>events.enabled(false),4=>events.configured(true),5=>events.endpoint_stalled(endpoints[0],true),6=>events.endpoint_stalled(endpoints[1],false),7=>events.suspended(true),_=>session.report_failure(epoch)}
            for _ in 0..3 {assert!(run.as_mut().poll(&mut cx).is_pending());}
            assert_eq!(queue.pool().in_use(),0);assert_eq!(shared.bulk_cancelled.get(),1);assert!(shared.writes.borrow().is_empty());assert_eq!(traffic.snapshot()[1],0);

            events.reset();events.configured(true);events.set_alternate_setting(interface,1);let fresh=session.current();assert_ne!(fresh,epoch);assert!(session.mark_ready(fresh));assert_eq!(session.active(),fresh);
            shared.bulk_hold.set(false);enqueue(fresh,0x33);
            for _ in 0..2 {assert!(run.as_mut().poll(&mut cx).is_pending());}
            assert_eq!(traffic.snapshot()[1],length as u32);assert_eq!(queue.pool().in_use(),0);
            let ntb:Vec<_>=shared.writes.borrow().iter().flat_map(|(_,bytes)|bytes.clone()).collect();assert!(ntb.windows(length).any(|bytes|bytes==vec![0x33;length]));
        });
    }
    }
}

// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn known_unicast_full_port_holds_the_real_receiver_ntb_without_counting_a_drop() {
    use crate::{usb_session::{Session,UsbEvents},forward::{Destination,Packet,PortStats},slot_port::{Port,Storage},routing::Router,port::Port as Id,frame::Frame};
    fixture(|rx,_,shared,interface,endpoints,_| {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

        events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();assert!(session.mark_ready(epoch));

        let router=Router::new();router.maintain(epoch,true,0);router.link(Id::T1s,true);
        let mut learned=[0;60];learned[..6].fill(255);learned[6..12].copy_from_slice(&[2,0,0,0,0,1]);router.decide_bytes(Id::T1s,&learned,epoch,epoch,true,0);
        let pool=crate::frame_pool::test_pool();let stats=PortStats::new();let storage=Storage::<3>::without_reserve();let port=Port::with_storage(&storage,pool,&stats);port.bind_epoch(epoch);port.set_available(true);
        for _ in 0..3 {assert_eq!(port.offer(Packet {epoch,frame:Frame::copy_from(&[7;60]).unwrap()},epoch,0),crate::forward::Admission::Accepted);}
        let (mut bytes,_)=ntb(&[60,60],44);
        for i in 0..2 {let at=u16::from_le_bytes(bytes[20+4*i..22+4*i].try_into().unwrap()) as usize;bytes[at..at+6].copy_from_slice(&[2,0,0,0,0,1]);bytes[at+6..at+12].copy_from_slice(&[2,0,0,0,0,9]);}
        push(shared,&bytes);let (next_ntb,_)=ntb(&[60],45);push(shared,&next_ntb);
        let traffic=crate::ncm_tasks::Traffic::new();let ports=[(Id::T1s,&port as &dyn Destination)];
        let time=crate::test_support::Time::new(0);let freed=crate::usb_ingress::Releases::new();
        crate::frame::reset_copied_bytes();
        let mut run=pin!(crate::ncm_tasks::receive(rx,&session,&router,&ports,&traffic,&freed,&time));let mut cx=Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());assert_eq!(shared.reads.get(),1);assert_eq!(crate::frame::copied_bytes(),0);
        assert_eq!(stats.snapshot()[2],0,"known unicast must await capacity, keeping its NTB, rather than Drop");
        for _ in 0..3 {assert!(run.as_mut().poll(&mut cx).is_pending());assert_eq!(shared.reads.get(),1);assert_eq!(shared.packets.borrow().len(),1,"next NTB must remain on the USB side while held");assert_eq!(stats.snapshot()[2],0);}
        drop(port.take(epoch).unwrap());assert!(run.as_mut().poll(&mut cx).is_pending());
        assert_eq!(stats.snapshot()[1],4);assert_eq!(stats.snapshot()[2],0);
    });
}

// Three ports: the address table picks T1S or T1L.
#[cfg(switching)]
#[test]
fn real_receiver_hold_expires_before_healthy_cached_sibling_or_retires_the_ntb_on_every_session_cause() {
    use crate::{usb_session::Session,forward::{Destination,PortStats,Admission},slot_port::{Port,Storage},routing::Router,port::Port as Id,usb_ingress};
    for action in [0,1,2,3,4,5,8,9] {fixture(|rx,_,shared,interface,endpoints,_| {
        let session=Session::new();let mut events=crate::test_support::ready_events(&session,interface,endpoints);let epoch=session.active();
        let router=Router::new();router.maintain(epoch,true,0);
        for (id,n) in [(Id::T1s,1),(Id::T1l,2)] {router.link(id,true);let mut learned=[0;60];learned[..6].fill(255);learned[6..12].copy_from_slice(&[2,0,0,0,0,n]);router.decide_bytes(id,&learned,epoch,epoch,true,0);}
        let pool=crate::frame_pool::test_pool();let freed:&'static usb_ingress::Releases=Box::leak(Box::new(usb_ingress::Releases::new()));pool.install_notifier(freed);
        let ss=PortStats::new();let ls=PortStats::new();let sq=Storage::<10>::without_reserve();let lq=Storage::<10>::without_reserve();let s=Port::with_storage(&sq,pool,&ss);let l=Port::with_storage(&lq,pool,&ls);
        for p in [&s,&l] {p.bind_epoch(epoch);p.set_available(true);}
        for _ in 0..10 {assert_eq!(usb_ingress::try_send_bytes(&s,&[7;60],epoch,epoch),Admission::Accepted);}
        let (mut bytes,_)=ntb(&[1514,1514],9);
        for i in 0..2 {let at=u16::from_le_bytes(bytes[20+4*i..22+4*i].try_into().unwrap()) as usize;bytes[at..at+6].copy_from_slice(&[2,0,0,0,0,i as u8+1]);bytes[at+6..at+12].copy_from_slice(&[2,0,0,0,0,9]);}
        push(shared,&bytes);let traffic=crate::ncm_tasks::Traffic::new();let time=crate::test_support::Time::new(0);let ports=[(Id::T1s,&s as &dyn Destination),(Id::T1l,&l as &dyn Destination)];
        let mut cx=Context::from_waker(Waker::noop());crate::frame::reset_copied_bytes();
        {
            let mut task=pin!(crate::ncm_tasks::receive(rx,&session,&router,&ports,&traffic,freed,&time));
            for _ in 0..4 {assert!(task.as_mut().poll(&mut cx).is_pending());if ss.hold_snapshot()[0]==1 {break;}}
            assert_eq!(ss.hold_snapshot()[0],1);let reads=shared.reads.get();assert!(l.take(epoch).is_none());
            if action==0 {
                time.advance(100);for _ in 0..3 {assert!(task.as_mut().poll(&mut cx).is_pending());}
                assert_eq!(ss.hold_snapshot(),[1,100,1,0]);assert_eq!(l.take(epoch).unwrap().frame.data().len(),1514);assert_eq!(ls.snapshot()[1],1);assert_eq!(shared.reads.get(),reads);
            } else {
                time.advance(13);
                match action {1=>events.reset(),2=>events.set_alternate_setting(interface,0),3=>events.configured(false),4=>events.enabled(false),5=>events.configured(true),6=>events.endpoint_stalled(endpoints[0],true),7=>events.endpoint_stalled(endpoints[1],false),8=>events.suspended(true),_=>session.report_failure(epoch)}
                for _ in 0..4 {assert!(task.as_mut().poll(&mut cx).is_pending());}
                assert_eq!(ss.hold_snapshot(),[1,13,0,0]);assert_eq!(ss.snapshot()[5],1);assert_eq!(shared.reads.get(),reads);assert!(l.take(epoch).is_none());assert_eq!(ls.snapshot()[1],0);
            }
        }
        assert_eq!(crate::frame::copied_bytes(),0);
        if action!=0 {
            let reads=shared.reads.get();let mut next=pin!(rx.read_packet_ref());
            assert!(next.as_mut().poll(&mut cx).is_pending(),"retired cached sibling escaped");assert_eq!(shared.reads.get(),reads);
        }
    });}
}

#[test]
fn real_usb_sender_combines_ready_small_frames_in_one_ntb_without_waiting_for_a_batch() {
    use crate::{usb_session::{Session,UsbEvents},forward::{Queue,SlotPacket},ncm_tasks::{self,Traffic}};
    for lengths in [vec![60;4],vec![60,1514,60,60],vec![60]] {
    fixture(|_,tx,shared,interface,endpoints,_| {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

        events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();assert!(session.mark_ready(epoch));

        let queue:&'static Queue=Box::leak(Box::new(Queue::new()));let traffic=Traffic::new();
        for (i,len) in lengths.iter().enumerate() {let mut frame=queue.pool().allocate().unwrap();assert!(frame.append(&vec![i as u8+1;*len]));assert!(queue.try_send_slot(SlotPacket {epoch,frame}).is_ok());}
        let mut run=pin!(ncm_tasks::send(async |ntb:crate::ntb_egress::Transmission<'static>| tx.write_ntb(ntb.ntb()).await.map(|()|ncm_tasks::SendCompletion::Sent),&session,queue,&traffic));let mut cx=Context::from_waker(Waker::noop());
        for _ in 0..5 {assert!(run.as_mut().poll(&mut cx).is_pending());}
        assert_eq!(traffic.snapshot()[1],lengths.iter().sum::<usize>() as u32);assert_eq!(queue.pool().in_use(),0);
        let writes=shared.writes.borrow();
        let expected=1;
        let mut ntb=Vec::new();let mut frames=Vec::new();let mut blocks=0;
        for (_,bytes) in writes.iter() {
            ntb.extend_from_slice(bytes);
            if bytes.len()<512 {
                for at in (20..152).step_by(4) {let start=u16::from_le_bytes(ntb[at..at+2].try_into().unwrap()) as usize;let length=u16::from_le_bytes(ntb[at+2..at+4].try_into().unwrap()) as usize;if length==0 {break;}frames.push(ntb[start..start+length].to_vec());}
                ntb.clear();blocks+=1;
            }
        }
        assert_eq!(blocks,expected,"ready small frames share a single NTB; large frames keep their direct path");
        assert!(ntb.is_empty());assert_eq!(frames.len(),lengths.len());
        for (i,(frame,len)) in frames.iter().zip(&lengths).enumerate() {assert_eq!(frame,&vec![i as u8+1;*len]);}
    });
    }
}

#[test]
fn completed_in_frees_next_queued_batch_before_another_producer_turn() {
    use crate::{usb_session::{Session,UsbEvents},forward::{Queue,SlotPacket},ncm_tasks::{self,Traffic}};
    fixture(|_,tx,shared,interface,endpoints,_| {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

        events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();assert!(session.mark_ready(epoch));

        let queue:&'static Queue=Box::leak(Box::new(Queue::new()));let traffic=Traffic::new();
        let enqueue=|| {let mut frame=queue.pool().allocate().unwrap();assert!(frame.append(&[3;60]));assert!(queue.try_send_slot(SlotPacket {epoch,frame}).is_ok());};
        for _ in 0..4 {enqueue();}shared.bulk_hold.set(true);
        let mut run=pin!(ncm_tasks::send(async |ntb:crate::ntb_egress::Transmission<'static>| tx.write_ntb(ntb.ntb()).await.map(|()|ncm_tasks::SendCompletion::Sent),&session,queue,&traffic));let mut cx=Context::from_waker(Waker::noop());
        assert!(run.as_mut().poll(&mut cx).is_pending());assert_eq!(queue.pool().in_use(),0);
        for _ in 0..32 {enqueue();}assert!(queue.is_full());
        shared.bulk_hold.set(false);assert!(run.as_mut().poll(&mut cx).is_pending());
        assert!(!queue.is_full(),"the next ready IN is armed directly from the completion");
        assert_eq!(traffic.snapshot()[1],36*60);
        assert_eq!(queue.pool().in_use(),0);
    });
}

#[test]
fn dropping_pending_or_partially_sent_ntb_returns_both_buffers_before_reuse() {
    use crate::{usb_session::{Session,UsbEvents},forward::Queue,ncm_tasks::{self,Traffic}};
    for completed_packets in [0,1] {
        fixture(|_,tx,shared,interface,endpoints,_| {
            let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

            events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();assert!(session.mark_ready(epoch));

            let queue:&'static Queue=Box::leak(Box::new(Queue::new()));let traffic=Traffic::new();queue.try_send_bytes(&[3;1514],epoch).unwrap();
            shared.bulk_hold_after.set(Some(completed_packets));
            let mut run=Box::pin(ncm_tasks::send(async |ntb:crate::ntb_egress::Transmission<'static>| tx.write_ntb(ntb.ntb()).await.map(|()|ncm_tasks::SendCompletion::Sent),&session,queue,&traffic));let mut cx=Context::from_waker(Waker::noop());
            assert!(run.as_mut().poll(&mut cx).is_pending());assert_eq!(queue.resident(),1);
            assert_eq!(shared.writes.borrow().len(),completed_packets);
            queue.try_send_bytes(&[4;1514],epoch).unwrap();assert_eq!(queue.pool().in_use(),0);
            drop(run);assert_eq!(shared.bulk_cancelled.get(),1);assert_eq!(queue.resident(),2);assert_eq!(traffic.snapshot()[1],0);
            queue.purge(0);assert!(queue.is_empty());assert_eq!(queue.resident(),2);
        });
    }
}

#[test]
fn ntb_endpoint_packet_boundaries_follow_the_zlp_rules() {
    use embassy_usb::class::cdc_ncm::{InLimit, TransmitNtb};
    // [1518, 376] fills a 2048-byte NTB exactly: it ends by length at that host size only.
    // [1514, 1514, 912] fills the 4096-byte buffer: a host that asked for 8192 needs a ZLP.
    for (limit,lengths) in [(4096,vec![1514]),(4096,vec![60;32]),(4096,vec![360]),(4096,vec![1514,1514,912]),
                            (2048,vec![1518,376]),(4096,vec![1518,376]),(8192,vec![1514,1514,912])] {
        fixture(|_,tx,shared,_,_,_| {
            let mut ntb=TransmitNtb::new();ntb.reset(17,InLimit {bytes:limit,..InLimit::MAX});
            for n in lengths {assert!(ntb.push(&vec![5;n]));}
            assert!(!ntb.fits(14) || limit==4096);
            drive(tx.write_ntb(&ntb)).unwrap();
            let writes=shared.writes.borrow();let bytes:Vec<_>=writes.iter().flat_map(|(_,b)|b.clone()).collect();
            assert_eq!(bytes,ntb.bytes());
            assert!(bytes.len()<=limit);
            let zlp=bytes.len()<limit && bytes.len()%512==0;
            assert_eq!(writes.len(),bytes.len().div_ceil(512)+usize::from(zlp));
            assert_eq!(writes.last().unwrap().1.is_empty(),zlp);
        });
    }
}

#[test]
fn clear_halt_abort_returns_ntb_without_retiring_session_or_claiming_delivery() {
    use crate::{usb_session::{Session,UsbEvents},forward::Queue,ncm_tasks::{self,Traffic}};
    fixture(|_,_,_,interface,endpoints,_| {
        let session=Session::new();let mut events=UsbEvents::new(&session,interface,endpoints);

        events.configured(true);events.set_alternate_setting(interface,1);let epoch=session.current();
        assert!(session.mark_ready(epoch));

        let queue:&'static Queue=Box::leak(Box::new(Queue::new()));let traffic=Traffic::new();
        queue.try_send_bytes(&[3;1514],epoch).unwrap();
        let mut task=pin!(ncm_tasks::send(async |ntb:crate::ntb_egress::Transmission<'static>| {
            drop(ntb);Ok(ncm_tasks::SendCompletion::Aborted)
        },&session,queue,&traffic));
        let mut cx=Context::from_waker(Waker::noop());assert!(task.as_mut().poll(&mut cx).is_pending());
        assert_eq!(session.current(),epoch);assert!(!session.failed());assert_eq!(session.active(),epoch);
        assert_eq!(queue.resident(),2);assert!(queue.is_empty());assert_eq!(traffic.snapshot()[1],0);
    });
}

#[cfg(switching)]
#[test]
fn real_class_clear_halt_keeps_receive_session_fdb_and_resumes_both_directions() {
    use crate::{usb_session::Session, routing::Router, port::Port as Id,
        forward::{Destination, PortStats}, slot_port::{Port,Storage}, ncm_tasks::Traffic};
    for direction in 0..2 {
        let session=Session::new();
        notification_fixture(Some(&session), |rx,_,shared,interface,endpoints,_,device,_| {
            let mut cx=Context::from_waker(Waker::noop());
            {
                let mut usb=pin!(device.run_until_suspend());
                shared.events.borrow_mut().extend([Event::PowerDetected,Event::Reset]);
                setup(shared,0,5,1,0,0);
                setup(shared,0,9,1,0,0);
                setup(shared,1,11,1,u8::from(interface) as u16,0);
                assert!(usb.as_mut().poll(&mut cx).is_pending());
                let epoch=session.current();
                let router=Router::new();router.maintain(epoch,true,0);router.link(Id::T1s,true);
                let stats=PortStats::new();let storage=Storage::<3>::without_reserve();
                let port=Port::with_storage(&storage,crate::frame_pool::test_pool(),&stats);
                port.bind_epoch(epoch);port.set_available(true);
                let ports=[(Id::T1s,&port as &dyn Destination)];
                let traffic=Traffic::new();let freed=crate::usb_ingress::Releases::new();
                let clock=crate::test_support::Time::new(0);
                let (mut raw,_)=ntb(&[60],17);
                let at=u16::from_le_bytes(raw[20..22].try_into().unwrap()) as usize;
                raw[at..at+6].fill(255);raw[at+6..at+12].copy_from_slice(&[2,0,0,0,0,9]);
                push(shared,&raw);
                let mut receive=pin!(crate::ncm_tasks::receive(rx,&session,&router,&ports,&traffic,&freed,&clock));
                for _ in 0..3 {assert!(receive.as_mut().poll(&mut cx).is_pending());}
                assert_eq!(session.active(),epoch);
                let learned=router.fdb_snapshot(0);assert_eq!(learned.len(),1);
                assert_eq!(learned.entries()[0].mac,[2,0,0,0,0,9]);
                assert_eq!(learned.entries()[0].port,0);
                let purges=router.snapshot().0.purged;
                setup(shared,2,1,0,u8::from(endpoints[direction]) as u16,0);
                assert!(usb.as_mut().poll(&mut cx).is_pending());
                assert!(receive.as_mut().poll(&mut cx).is_pending());
                assert_eq!(session.current(),epoch);
                assert_eq!(session.active(),epoch,"CLEAR_HALT must not poison receive's session");
                assert!(!session.failed());
                router.maintain(session.forwarding_epoch(),session.active()!=0,0);
                assert_eq!(router.snapshot().0.purged,purges);
                assert_eq!(router.fdb_snapshot(0).len(),1);
                assert_eq!(port.take(epoch).unwrap().frame.data(),&raw[at..at+60],"already admitted frames survive CLEAR_HALT");
                raw[at+59]^=1;push(shared,&raw);
                for _ in 0..3 {assert!(receive.as_mut().poll(&mut cx).is_pending());}
                assert_eq!(port.take(epoch).unwrap().frame.data(),&raw[at..at+60]);
                assert_eq!(traffic.snapshot()[0],120);assert_eq!(session.active(),epoch);
            }
            drive(device.disable());
        });
    }
}

#[test]
fn partial_out_clear_discards_the_prefix_before_the_real_ncm_receiver() {
    let (old, _)=ntb(&[1514,1514],11);
    for length in [512,1024,1536,2048,2560] {
        let (next,frames)=ntb(&[60,1514],93);
        let received=crate::usbhs_harness::tests::ntb_after_partial_clear(&old[..length],&next);
        assert_eq!(received,next,"partial old NTB must never be spliced into its successor");
        fixture(|rx,_,shared,_,_,_| {
            push(shared,&received);
            for frame in &frames {
                assert_eq!(drive(rx.read_packet_ref()).unwrap(),frame);
            }
            assert_eq!(shared.reads.get(),received.len().div_ceil(512));
        });
    }
}

#[test]
fn ntbs_started_for_a_2048_byte_host_never_exceed_it() {
    use crate::forward::Queue;
    use embassy_usb::class::cdc_ncm::InLimit;
    let queue = Queue::with_limit(crate::frame_pool::test_pool(), || InLimit { bytes: 2048, ..InLimit::MAX });
    // Two 700-byte frames fill a 2048-byte NTB (4096 would take five): both NTBs are full
    // after four.
    for _ in 0..4 {
        assert!(queue.try_send_bytes(&[7; 700], 1).is_ok());
    }
    assert!(queue.try_send_bytes(&[7; 700], 1).is_err());
    for _ in 0..2 {
        let ntb = queue.try_take().unwrap();
        assert_eq!((ntb.ntb().limit(), ntb.ntb().count()), (2048, 2));
        assert!(ntb.as_ref().len() <= 2048);
    }
}

#[test]
fn a_host_size_above_the_buffer_caps_the_ntb_but_keeps_the_host_end_of_transfer() {
    use embassy_usb::class::cdc_ncm::{InLimit, TransmitNtb};
    // A host asking for 8192 gets NTBs of 4096 at most; one of exactly 4096 bytes is shorter
    // than its 8192-byte read and ends on a packet boundary, so it needs a zero-length packet.
    let mut ntb = TransmitNtb::new();
    ntb.reset(1, InLimit { bytes: 8192, ..InLimit::MAX });
    assert_eq!(ntb.limit(), 8192);
    let mut frames = 0;
    while ntb.fits(1514) {
        assert!(ntb.push(&[7; 1514]));
        frames += 1;
    }
    assert_eq!(frames, 2);
    assert!(ntb.bytes().len() <= 4096);
}

#[test]
fn an_ntb_holds_no_more_datagrams_than_the_host_allows() {
    use embassy_usb::class::cdc_ncm::{InLimit, TransmitNtb};
    // SET_NTB_INPUT_SIZE in its 8-byte form: two datagrams per NTB.
    let mut ntb = TransmitNtb::new();
    ntb.reset(3, InLimit { bytes: 4096, datagrams: 2 });
    assert!(ntb.push(&[1; 60]) && ntb.push(&[2; 60]));
    assert!(!ntb.fits(60) && !ntb.push(&[3; 60]));
    ntb.reset(4, InLimit::MAX);
    assert!((0..32).all(|_| ntb.push(&[4; 60])) && !ntb.fits(60));
}

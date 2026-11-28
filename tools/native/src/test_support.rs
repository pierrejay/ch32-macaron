//! Input fixtures and a controllable clock; all routing/holding is production code.
use crate::{
    forward::{Admission, Destination, Packet},
    frame::Frame,
};
use core::{
    cell::Cell,
    task::{Context, Poll, Waker},
};
use std::cell::RefCell;
pub fn inject(port: &dyn Destination, packet: Packet, current: u32, _now: u64) -> Admission {
    let result =
        crate::usb_ingress::try_send_bytes(port, packet.frame.data(), packet.epoch, current);
    port.stats().rejected(result, true);
    result
}
pub fn offer_each(frame: Frame, epoch: u32, current: u32, now: u64, ports: &[&dyn Destination]) {
    for port in ports {
        inject(
            *port,
            Packet {
                epoch,
                frame: frame.clone(),
            },
            current,
            now,
        );
    }
}
pub struct Time {
    pub now: Cell<u64>,
    wake: RefCell<Option<Waker>>,
}
impl Time {
    pub fn new(now: u64) -> Self {
        Self {
            now: Cell::new(now),
            wake: RefCell::new(None),
        }
    }
    pub fn advance(&self, now: u64) {
        self.now.set(now);
        if let Some(w) = self.wake.borrow().as_ref() {
            w.wake_by_ref();
        }
    }
}
impl crate::usb_ingress::Clock for Time {
    fn now_ms(&self) -> u64 {
        self.now.get()
    }
    async fn until(&self, deadline: u64) {
        core::future::poll_fn(|cx| {
            if self.now.get() >= deadline {
                Poll::Ready(())
            } else {
                self.wake.replace(Some(cx.waker().clone()));
                Poll::Pending
            }
        })
        .await;
    }
}

pub fn forward(
    router: &crate::routing::Router,
    frame: Frame,
    epoch: u32,
    current: u32,
    ready: bool,
    now: u64,
    ports: &[(crate::port::Port, &dyn Destination)],
) {
    use crate::usb_session::{Session, UsbEvents};
    use core::{future::Future, pin::pin};
    use embassy_usb::{Handler, types::InterfaceNumber};
    let session = Session::new();
    let interface = InterfaceNumber(1);
    let mut events = UsbEvents::new(&session, interface, [0x03.into(), 0x84.into()]);

    if current != 0 {
        assert!((2..128).contains(&current));
        events.configured(true);
        if current & 1 != 0 {
            events.set_alternate_setting(interface, 1);
        }
        while session.current() < current {
            if current & 1 != 0 {
                events.set_alternate_setting(interface, 1);
            } else {
                events.configured(false);
            }
        }
    }
    assert_eq!(session.current(), current);
    if ready {
        assert!(session.mark_ready(current));
    }

    let releases = crate::usb_ingress::Releases::new();
    let time = Time::new(now);
    let mut future = pin!(crate::usb_ingress::forward(
        router,
        &session,
        frame.data(),
        epoch,
        ports,
        &releases,
        &time
    ));
    assert!(
        future
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_ready(),
        "fixture expected immediate admission; use the awaited Hold harness for pressure"
    );
}
pub struct Reenter<'a> {
    pub router: &'a crate::routing::Router,
    pub inner: &'a dyn Destination,
}
impl Destination for Reenter<'_> {
    fn pool(&self) -> &'static crate::frame_pool::Pool {
        self.inner.pool()
    }
    fn stats(&self) -> &crate::forward::PortStats {
        self.inner.stats()
    }
    fn status(&self, e: u32, c: u32, broadcast: bool) -> Admission {
        self.inner.status(e, c, broadcast)
    }
    fn offer_slot(
        &self,
        p: crate::forward::SlotPacket,
        c: u32,
    ) -> Result<(), (Admission, crate::forward::SlotPacket)> {
        let _ = self.router.counters();
        self.inner.offer_slot(p, c)
    }
    fn refused(&self, now: u64) -> u64 {
        self.inner.refused(now)
    }
    fn poll_capacity(&self, cx: &mut Context<'_>, epoch: u32, broadcast: bool) -> Poll<()> {
        self.inner.poll_capacity(cx, epoch, broadcast)
    }
    fn poll_changed(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.inner.poll_changed(cx)
    }

}

pub fn ready_events<'a>(
    session: &'a crate::usb_session::Session,
    interface: embassy_usb::types::InterfaceNumber,
    endpoints: [embassy_usb::driver::EndpointAddress; 2],
) -> crate::usb_session::UsbEvents<'a> {
    use embassy_usb::Handler;
    let mut events = crate::usb_session::UsbEvents::new(session, interface, endpoints);

    events.configured(true);
    events.set_alternate_setting(interface, 1);
    assert!(session.mark_ready(session.current()));

    assert_eq!(session.active(), session.current());
    events
}

/// Held by every test that builds the CDC-NCM class: the host's NTB input size is one global in
/// that class, which a bus reset, the data interface's alternate 0 or SET_NTB_INPUT_SIZE change.
pub fn ncm_class_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

// Bounded fake upstream for owner scheduling tests. USB tests use the real NTB queue.
use embassy_sync::{blocking_mutex::raw::NoopRawMutex,channel::Channel};
pub const MOCK_FRAMES:usize=3;
pub struct FrameSink {
    channel: Channel<NoopRawMutex, crate::forward::SlotPacket, MOCK_FRAMES>,
    pool: &'static crate::frame_pool::Pool,
}
impl FrameSink {
    pub const fn with_pool(pool: &'static crate::frame_pool::Pool) -> Self {
        Self { channel: Channel::new(), pool }
    }
    #[cfg(test)] pub fn new() -> Self { Self::with_pool(crate::frame_pool::test_pool()) }
    pub fn pool(&self) -> &'static crate::frame_pool::Pool { self.pool }
    pub fn is_full(&self) -> bool { self.channel.is_full() }
    #[cfg(test)] pub fn is_empty(&self) -> bool { self.channel.is_empty() }
    #[cfg(test)] pub fn len(&self) -> usize { self.channel.len() }
    pub async fn receive(&self) -> crate::forward::SlotPacket { self.channel.receive().await }
    pub fn try_receive(&self) -> Result<crate::forward::SlotPacket, embassy_sync::channel::TryReceiveError> { self.channel.try_receive() }
    pub fn try_send_slot(&self, packet: crate::forward::SlotPacket) -> Result<(), embassy_sync::channel::TrySendError<crate::forward::SlotPacket>> {
        self.channel.try_send(packet)
    }
    // Native owned fixtures only; no production ingress rehydrates a Frame.
    #[cfg(test)]
    pub fn try_send(&self, packet: Packet) -> Result<(), embassy_sync::channel::TrySendError<Packet>> {
        use embassy_sync::channel::TrySendError;
        if self.is_full() { return Err(TrySendError::Full(packet)); }
        let Some(mut slot) = self.pool.allocate() else { return Err(TrySendError::Full(packet)); };
        assert!(slot.append(packet.frame.data()));
        // One synchronous executor: channel capacity cannot change during copy.
        assert!(self.try_send_slot(crate::forward::SlotPacket { epoch: packet.epoch, frame: slot }).is_ok());
        Ok(())
    }
}

impl crate::routing::Upstream for FrameSink {
    fn pool(&self)->&'static crate::frame_pool::Pool {self.pool()}
    fn resolve_bytes(&self,_:&[u8],_:u32,_:u32,_:u64)->bool {true}
    fn try_send_slot(&self,packet:crate::forward::SlotPacket)->Result<(),embassy_sync::channel::TrySendError<crate::forward::SlotPacket>> {self.try_send_slot(packet)}
    fn is_full(&self)->bool {self.is_full()}
    fn link(&self,_:bool) {}
}
pub fn drain_usb(queue:&crate::forward::Queue)->Vec<(u32,Vec<u8>)> {
    let mut out=Vec::new();
    while let Some(b)=queue.try_take() {
        let bytes=b.ntb().bytes();let ndp=u16::from_le_bytes(bytes[10..12].try_into().unwrap()) as usize;
        for i in 0..32 {let at=ndp+8+i*4;
            let start=u16::from_le_bytes(bytes[at..at+2].try_into().unwrap()) as usize;
            let len=u16::from_le_bytes(bytes[at+2..at+4].try_into().unwrap()) as usize;
            if len==0 {break;}out.push((b.epoch(),bytes[start..start+len].to_vec()));
        }
    }
    out
}
pub fn fill_usb(queue:&crate::forward::Queue,epoch:u32)->usize {
    let mut count=0;while queue.try_send_bytes(&[7;60],epoch).is_ok() {count+=1;assert!(count<=64);}
    assert!(count>0);count
}

/// Counter-reset commands touch real module statics. Keep their fixtures away
/// from IRQ tests running concurrently in the parent test process.
pub fn isolated(name:&str)->bool {
    if std::env::var("MACARON_NATIVE_ISOLATED").ok().as_deref()==Some(name) {return false;}
    let output=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact",name,"--test-threads=1"])
        .env("MACARON_NATIVE_ISOLATED",name).output().unwrap();
    let text=String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(),"isolated test failed: {name}\n{text}\n{}",String::from_utf8_lossy(&output.stderr));
    assert!(text.contains("running 1 test\n"),"isolated test did not execute exactly one test: {name}\n{text}");true
}

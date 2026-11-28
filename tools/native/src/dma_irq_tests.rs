//! The production DMA logic with only its register boundary replaced.
#![allow(unexpected_cfgs)]
use core::{future::Future, pin::Pin, sync::atomic::{fence, AtomicBool, AtomicUsize, Ordering}, task::{Context, Poll}};
use embassy_sync::waitqueue::AtomicWaker;
use crate::dma_irq as diagnostics;
static STATE:[ChannelState;2]=[const {ChannelState::NEW};2];
static CR:[AtomicUsize;2]=[const {AtomicUsize::new(0)};2];
static FLAGS:[AtomicUsize;2]=[const {AtomicUsize::new(0)};2];
#[derive(Clone,Copy)] struct Registers;
#[derive(Clone,Copy)] enum DmaInfo {Dma(Registers)}
struct Info {dma:DmaInfo,num:usize}
struct AnyChannel {id:u8}
impl AnyChannel {fn info(&self)->Info {Info {dma:DmaInfo::Dma(Registers),num:self.id as usize}}}
struct FlagRegister;
struct FlagBits;
impl FlagRegister {
    fn read(&self)->FlagBits {FlagBits}
    fn write(&self,f:impl FnOnce(&mut FlagBits)) {f(&mut FlagBits);}
}
impl FlagBits {
    fn teif(&self,n:usize)->bool {FLAGS[n].load(Ordering::Relaxed)&1!=0}
    fn htif(&self,n:usize)->bool {FLAGS[n].load(Ordering::Relaxed)&2!=0}
    fn tcif(&self,n:usize)->bool {FLAGS[n].load(Ordering::Relaxed)&4!=0}
    fn set_teif(&mut self,n:usize,v:bool) {if v {FLAGS[n].fetch_and(!1,Ordering::Relaxed);}}
    fn set_htif(&mut self,n:usize,v:bool) {if v {FLAGS[n].fetch_and(!2,Ordering::Relaxed);}}
    fn set_tcif(&mut self,n:usize,v:bool) {if v {FLAGS[n].fetch_and(!4,Ordering::Relaxed);}}
}
struct ChannelRegister(usize);
struct ControlRegister(usize);
struct ControlBits(usize);
impl Registers {
    fn isr(self)->FlagRegister {FlagRegister}
    fn ifcr(self)->FlagRegister {FlagRegister}
    fn ch(self,n:usize)->ChannelRegister {ChannelRegister(n)}
    fn as_ptr(self)->*const () {core::ptr::null()}
}
impl ChannelRegister {fn cr(self)->ControlRegister {ControlRegister(self.0)}}
impl ControlRegister {
    fn read(self)->ControlBits {ControlBits(CR[self.0].load(Ordering::Relaxed))}
    fn write(self,f:impl FnOnce(&mut ControlBits)) {
        let mut bits=ControlBits(0);f(&mut bits);CR[self.0].store(bits.0,Ordering::Relaxed);
    }
}
impl ControlBits {
    fn en(&self)->bool {self.0&1!=0}
    fn circ(&self)->bool {self.0&2!=0}
    fn htie(&self)->bool {self.0&4!=0}
    fn tcie(&self)->bool {self.0&8!=0}
    fn set_teie(&mut self,v:bool) {if v {self.0|=16;}}
    fn set_tcie(&mut self,v:bool) {if v {self.0|=8;}}
}
struct Transfer<'a> {channel:AnyChannel,borrow:core::marker::PhantomData<&'a mut [u8]>}
impl Transfer<'_> {
    fn new(id:u8)->Self {
        let channel=AnyChannel {id};channel.configure();CR[id as usize].store(1|8|16,Ordering::Relaxed);
        Self {channel,borrow:core::marker::PhantomData}
    }
    fn request_stop(&mut self) {self.channel.request_stop();}
    fn is_running(&mut self)->bool {self.channel.is_running()}
}
include!(concat!(env!("OUT_DIR"),"/dma_irq.rs"));

#[test]
fn teif_never_completes_and_timeout_drops_both_channels_then_next_transfer_succeeds() {
    use embassy_futures::join::join;
    use embassy_time::{with_timeout,Duration};
    use std::{sync::{Arc,atomic::AtomicUsize as Count},task::{Wake,Waker}};
    struct Wakes(Count);
    impl Wake for Wakes {fn wake(self:Arc<Self>) {self.0.fetch_add(1,Ordering::Relaxed);}}
    let wakes=Arc::new(Wakes(Count::new(0)));let waker=Waker::from(wakes.clone());
    let mut cx=Context::from_waker(&waker);
    let errors=diagnostics::error_count();
    for failed in 0..2 {
        let tx=Transfer::new(0);let rx=Transfer::new(1);
        let mut operation=Box::pin(async {with_timeout(Duration::from_millis(50),join(tx,rx)).await});
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        // A controller may stop EN and latch completion alongside its error.
        CR[failed].store(8|16,Ordering::Relaxed);FLAGS[failed].store(1|4,Ordering::Relaxed);
        let before=wakes.0.load(Ordering::Relaxed);
        unsafe {AnyChannel {id:failed as u8}.on_irq();}
        assert_eq!(FLAGS[failed].load(Ordering::Relaxed)&1,0);
        assert_eq!(diagnostics::error_count(),errors+failed as u32+1);
        assert!(wakes.0.load(Ordering::Relaxed)>before);
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        // Even a later completion cannot turn the partial transfer into success.
        unsafe {AnyChannel {id:failed as u8}.on_irq();}
        assert!(operation.as_mut().poll(&mut cx).is_pending());
        std::thread::sleep(std::time::Duration::from_millis(60));
        assert!(matches!(operation.as_mut().poll(&mut cx),Poll::Ready(Err(_))));
        assert!(CR.iter().all(|cr|cr.load(Ordering::Relaxed)&1==0));
        drop(operation);
        let mut next=Box::pin(Transfer::new(failed as u8));
        assert!(next.as_mut().poll(&mut cx).is_pending());
        FLAGS[failed].store(4,Ordering::Relaxed);
        unsafe {AnyChannel {id:failed as u8}.on_irq();}
        assert_eq!(next.as_mut().poll(&mut cx),Poll::Ready(()));
    }
}

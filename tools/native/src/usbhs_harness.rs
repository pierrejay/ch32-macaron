//! Production ControlPipe, Endpoint and ISR against controlled register storage.
//! This adapter tests software sequencing/contracts; it is not a USBHS emulator.
#![allow(dead_code, unexpected_cfgs)]
use std::sync::{Mutex,atomic::{AtomicU32,Ordering::{self,SeqCst}}};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_usb::driver::{EndpointError,EndpointInfo,EndpointAddress,EndpointType,Direction};
use core::{marker::PhantomData,task::Poll};

macro_rules! error { ($($args:tt)*) => {{let _=format_args!($($args)*);}}; }
macro_rules! trace { ($($args:tt)*) => {{let _=format_args!($($args)*);}}; }
#[allow(unused_macros)]
macro_rules! unwrap { ($value:expr) => {$value.unwrap()}; }

pub mod vals {
    #[derive(Clone,Copy,Debug,PartialEq,Eq)] pub enum EpRxResponse { ACK=0,NYET=1,NAK=2,STALL=3 }
    #[derive(Clone,Copy,Debug,PartialEq,Eq)] pub enum EpTxResponse { ACK=0,NAK=2,STALL=3 }
    #[derive(Clone,Copy,Debug,PartialEq,Eq)] pub enum EpTog { DATA0=0,DATA1=1 }
    #[derive(Clone,Copy,PartialEq,Eq)] pub enum UsbToken { OUT=0,SOF=1,IN=2,SETUP=3 }
    impl UsbToken {pub fn to_bits(self)->u8 {self as u8}}
}
use vals::*;
use crate::usb_irq as diagnostics;

#[path="../../../vendor/ch32-hal/src/usbhs/in_transfer.rs"]
mod in_transfer;
static TEST_LOCK:Mutex<()>=Mutex::new(());
static VALUES:[AtomicU32;144]=[const{AtomicU32::new(0)};144];
static WRITES:AtomicU32=AtomicU32::new(0);
static DMA_WRITES:AtomicU32=AtomicU32::new(0);
static EP_EPOCHS:[AtomicU32;16]=[const{AtomicU32::new(0)};16];
static OUT_NYET:AtomicU32=AtomicU32::new(0);
// The bus speed the tests run at; high speed unless a test says otherwise.
static FULL_SPEED:std::sync::atomic::AtomicBool=std::sync::atomic::AtomicBool::new(false);
fn high_speed<T:Instance>()->bool {!FULL_SPEED.load(SeqCst)}
fn endpoint_epoch(index:usize)->u32 {EP_EPOCHS[index].load(SeqCst)}
static TRANSFER_DMA:Mutex<Option<(usize,usize,usize)>>=Mutex::new(None);
static DMA:Mutex<[[u8;512];16]>=Mutex::new([[0;512];16]);
pub static EP_WAKERS:[AtomicWaker;16]=[const {AtomicWaker::new()};16];
static BUS_WAKER:AtomicWaker=AtomicWaker::new();
const EXTI_FLAGS:usize=112;const WAKE_PENDING:usize=113;
struct Exti;
static EXTI:Exti=Exti;
impl Exti {fn intfr(&self)->Reg {Reg(EXTI_FLAGS)}}
fn ack_pending_wakeup() {VALUES[WAKE_PENDING].store(0,SeqCst);}
const FLAGS:usize=0;const ENABLE:usize=1;const STATUS:usize=2;const RXLEN:usize=3;const ADDRESS:usize=4;const CONFIG:usize=5;const RX:usize=16;const TX:usize=32;const TXLEN:usize=48;
#[derive(Clone,Copy)]pub struct Value(u32);
impl From<Value> for u32 {fn from(v:Value)->u32 {v.0}}
impl Value {
    pub fn addr(self)->u8 {(self.0&0x7f) as u8}
    pub fn setup_act(self)->bool {self.0&32!=0}
    pub fn bus_rst(self)->bool {self.0&1!=0}
    pub fn suspend(self)->bool {self.0&4!=0}
    pub fn hst_sof(self)->bool {self.0&8!=0}
    pub fn fifo_ov(self)->bool {self.0&16!=0}
    pub fn tog_ok(self)->bool {self.0&64!=0}
    pub fn transfer(self)->bool {self.0&2!=0}
    pub fn endp(self)->u8 {(self.0&15) as u8}
    pub fn token(self)->UsbToken {match (self.0>>4)&3 {0=>UsbToken::OUT,1=>UsbToken::SOF,2=>UsbToken::IN,_=>UsbToken::SETUP}}
    fn bit(&mut self,bit:u32,on:bool) {self.0=(self.0&!bit)|if on {bit}else{0};}
    pub fn set_bus_rst(&mut self,on:bool) {self.bit(1,on)}
    pub fn set_suspend(&mut self,on:bool) {self.bit(4,on)}
    pub fn set_hst_sof(&mut self,on:bool) {self.bit(8,on)}
    pub fn set_setup_act(&mut self,on:bool) {self.bit(32,on)}
    pub fn set_transfer(&mut self,on:bool) {self.bit(2,on)}
    pub fn set_fifo_ov(&mut self,on:bool) {self.bit(16,on)}
    pub fn set_dev_nak(&mut self,on:bool) {self.bit(128,on)}
    pub fn set_mask_uep_r_res(&mut self,v:EpRxResponse) {self.0=(self.0&!3)|v as u32;}
    pub fn set_mask_uep_t_res(&mut self,v:EpTxResponse) {self.0=(self.0&!3)|v as u32;}
    pub fn set_mask_uep_r_tog(&mut self,v:EpTog) {self.0=(self.0&!24)|((v as u32)<<3);}
    pub fn set_mask_uep_t_tog(&mut self,v:EpTog) {self.0=(self.0&!24)|((v as u32)<<3);}
    pub fn set_r_en(&mut self,i:usize,on:bool) {self.bit(1<<i,on)}
    pub fn set_t_en(&mut self,i:usize,on:bool) {self.bit(1<<(16+i),on)}
    pub fn set_r_tog_auto(&mut self,_on:bool) {}
    pub fn set_t_tog_auto(&mut self,_on:bool) {}
    pub fn mask_uep_r_res(self)->EpRxResponse {match self.0&3 {0=>EpRxResponse::ACK,1=>EpRxResponse::NYET,2=>EpRxResponse::NAK,_=>EpRxResponse::STALL}}
    pub fn mask_uep_t_res(self)->EpTxResponse {match self.0&3 {0=>EpTxResponse::ACK,2=>EpTxResponse::NAK,_=>EpTxResponse::STALL}}
    pub fn mask_uep_r_tog(self)->EpTog {if self.0&8==0 {EpTog::DATA0}else{EpTog::DATA1}}
    pub fn mask_uep_t_tog(self)->EpTog {self.mask_uep_r_tog()}
    pub fn r_en(self,i:usize)->bool {self.0&(1<<i)!=0}
    pub fn t_en(self,i:usize)->bool {self.0&(1<<(16+i))!=0}
    pub fn len(self)->u16 {self.0 as u16}
    pub fn set_len(&mut self,n:u16) {self.0=n as u32;}
    pub fn set_addr(&mut self,n:u8) {self.0=n as u32;}
}
#[derive(Clone,Copy)]pub struct Reg(usize);
impl Reg {
    pub fn write_value(self,n:u32) {VALUES[self.0].store(n,SeqCst);WRITES.fetch_add(1,SeqCst);}
    pub fn read(self)->Value {Value(VALUES[self.0].load(SeqCst))}
    pub fn write(self,f:impl FnOnce(&mut Value)) {
        let mut v=Value(0);f(&mut v);WRITES.fetch_add(1,SeqCst);
        if self.0==FLAGS || self.0==EXTI_FLAGS {VALUES[self.0].fetch_and(!v.0,SeqCst);}else{VALUES[self.0].store(v.0,SeqCst);}
    }
    pub fn modify(self,f:impl FnOnce(&mut Value)) {let mut v=self.read();f(&mut v);WRITES.fetch_add(1,SeqCst);VALUES[self.0].store(v.0,SeqCst);}
}
pub struct LenReg;
impl LenReg {pub fn read(&self)->u16 {VALUES[RXLEN].load(SeqCst) as u16}}
pub struct Registers;
static REGS:Registers=Registers;
impl Registers {
    pub fn int_fg(&self)->Reg {Reg(FLAGS)}
    pub fn int_en(&self)->Reg {Reg(ENABLE)}
    pub fn int_st(&self)->Reg {Reg(STATUS)}
    pub fn ep_rx_ctrl(&self,i:usize)->Reg {Reg(RX+i)}
    pub fn ep_tx_ctrl(&self,i:usize)->Reg {Reg(TX+i)}
    pub fn ep_t_len(&self,i:usize)->Reg {Reg(TXLEN+i)}
    pub fn ep_rx_dma(&self,i:usize)->Reg {Reg(64+i)}
    pub fn ep_tx_dma(&self,i:usize)->Reg {Reg(79+i)}
    pub fn ep_max_len(&self,i:usize)->Reg {Reg(94+i)}
    pub fn ep_config(&self)->Reg {Reg(CONFIG)}
    pub fn ep_type(&self)->Reg {Reg(135)}
    pub fn ep_buf_mod(&self)->Reg {Reg(136)}
    pub fn rx_len(&self)->LenReg {LenReg}
    pub fn dev_ad(&self)->Reg {Reg(ADDRESS)}
}
pub trait Instance {fn regs()->&'static Registers;fn dregs()->&'static Registers;}
pub struct Device;
impl Instance for Device {fn regs()->&'static Registers {&REGS} fn dregs()->&'static Registers {&REGS}}
pub struct Buffer(usize);
impl Buffer {
    pub fn read_volatile(&self,out:&mut[u8]) {out.copy_from_slice(&DMA.lock().unwrap_or_else(|e|e.into_inner())[self.0][..out.len()]);}
    pub fn write_volatile(&mut self,data:&[u8]) {DMA_WRITES.fetch_add(1,SeqCst);DMA.lock().unwrap_or_else(|e|e.into_inner())[self.0][..data.len()].copy_from_slice(data);}
    pub fn addr(&self)->usize {0x20000000+self.0*512}
}
pub struct EndpointData<'d,const SIZE:usize> {pub buffer:Buffer,pub max_packet_size:u16,pub phantom:PhantomData<&'d mut [u8;SIZE]>}
#[path = "../../../vendor/ch32-hal/src/usbhs/out_response.rs"]
mod out_response;
#[path = "../../../vendor/ch32-hal/src/usbhs/out_transfer.rs"]
mod out_transfer;
#[path = "../../../vendor/ch32-hal/src/usbhs/completion.rs"]
mod completion;
fn out_response<T:Instance>(index:usize,enabled:bool,stalled:bool)->EpRxResponse {
    match out_response::response(OUT_NYET.load(SeqCst),index,high_speed::<T>(),enabled,stalled) {
        out_response::Response::Ack=>EpRxResponse::ACK,out_response::Response::Nyet=>EpRxResponse::NYET,
        out_response::Response::Nak=>EpRxResponse::NAK,out_response::Response::Stall=>EpRxResponse::STALL,
    }
}
#[path = "../../../vendor/ch32-hal/src/usbhs/endpoint.rs"]
pub mod endpoint;
#[path = "../../../vendor/ch32-hal/src/usbhs/control.rs"]
mod control;
include!(concat!(env!("OUT_DIR"),"/usbhs_irq.rs"));
type Pipe=control::ControlPipe<'static,Device,64>;
fn fresh_endpoint<D:crate::usb::Dir>(index:usize,direction:Direction)->endpoint::Endpoint<'static,Device,D,512> {
    endpoint::Endpoint::new(EndpointInfo {addr:EndpointAddress::from_parts(index,direction),ep_type:if index==0 {EndpointType::Control}else{EndpointType::Bulk},max_packet_size:if index==0 {64}else{512},interval_ms:0},EndpointData {buffer:Buffer(index),max_packet_size:if index==0 {64}else{512},phantom:PhantomData})
}
fn fresh()->Pipe {
    diagnostics::reset_for_test();

    *TRANSFER_DMA.lock().unwrap()=None;
    critical_section::with(|cs| out_transfer::register(0,0,0,cs));
    for value in &VALUES {value.store(0,SeqCst)}
    for value in &EP_EPOCHS {value.store(0,SeqCst)}
    for index in 0..16 {completion::clear(index);}
    OUT_NYET.store(0,SeqCst);FULL_SPEED.store(false,SeqCst);DMA_WRITES.store(0,SeqCst);DMA.lock().unwrap_or_else(|e|e.into_inner()).fill([0;512]);
    let ep=endpoint::Endpoint::new(EndpointInfo {addr:EndpointAddress::from_parts(0,Direction::Out),ep_type:EndpointType::Control,max_packet_size:64,interval_ms:0},EndpointData {buffer:Buffer(0),max_packet_size:64,phantom:PhantomData});
    WRITES.store(0,SeqCst);Pipe::new(ep)
}

#[cfg(test)]pub(crate) mod tests {
    use super::*;
    use core::{future::Future,pin::pin,task::{Context,Waker}};
    use embassy_usb::driver::ControlPipe;
    const REQUEST:[u8;8]=[0x80,6,0,2,0,0,155,0];
    fn latch(index:usize,token:UsbToken,data:&[u8]) {
        if matches!(token,UsbToken::OUT) {
            if let Some(ptr) = TRANSFER_DMA.lock().unwrap().as_ref().filter(|(ep,_,_)| *ep==index).map(|(_,base,host)| {
                let offset=VALUES[64+index-1].load(SeqCst).wrapping_sub(*base as u32) as usize;
                assert!(offset+data.len()<=9216); (*host+offset) as *mut u8
            }) {
                unsafe {core::ptr::copy_nonoverlapping(data.as_ptr(),ptr,data.len());}
            } else {DMA.lock().unwrap_or_else(|e|e.into_inner())[index][..data.len()].copy_from_slice(data);}
        }
        VALUES[RXLEN].store(data.len() as u32,SeqCst);VALUES[STATUS].store(index as u32|((token as u32)<<4)|64,SeqCst);VALUES[FLAGS].store(2,SeqCst);
    }
    fn complete(index:usize,token:UsbToken,data:&[u8]) {
        latch(index,token,data);unsafe {irq_dispatch::<Device>();}
    }
    fn new_setup() {DMA.lock().unwrap_or_else(|e|e.into_inner())[0][..8].copy_from_slice(&REQUEST);VALUES[FLAGS].store(32,SeqCst);EP_WAKERS[0].wake();}
    #[test]
    #[test]
    #[test]
    #[test]
    fn whole_in_rearms_in_isr_and_publishes_only_at_ntb_end() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);
        VALUES[CONFIG].store(1<<19,SeqCst);VALUES[ENABLE].store(2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());
        let mut write=pin!(input.write_transfer(vec![0xa5;3080],false));
        assert!(write.as_mut().poll(&mut cx).is_pending());
        for packet in 0..7 {
            assert_eq!(REGS.ep_t_len(4).read().0,if packet<6 {512}else{8});
            assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::ACK);
            complete(4,UsbToken::IN,&[]);
            if packet<6 {
                assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::ACK,"the ISR must rearm without a sender poll");
                assert!(!critical_section::with(|cs|completion::take_in(4,cs)));
            }
        }
        assert_eq!(DMA_WRITES.load(SeqCst),0,"IN uses the owned NTB directly");
        assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
    }
    #[test]
    fn whole_in_lengths_zlp_addresses_and_final_wakeup() {
        struct Count(AtomicU32);
        impl std::task::Wake for Count {fn wake(self:std::sync::Arc<Self>) {self.0.fetch_add(1,SeqCst);} }
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());
        for length in [0,1,511,512,513,1024,3080,4096] {
            for zlp in [false,true] {
                if zlp && (length==0 || length%512!=0) {continue;}
                let _pipe=fresh();let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);
                VALUES[CONFIG].store(1<<19,SeqCst);VALUES[ENABLE].store(2,SeqCst);
                let count=std::sync::Arc::new(Count(AtomicU32::new(0)));
                let waker=Waker::from(count.clone());let mut cx=Context::from_waker(&waker);
                // The allocation stays in the future, including the empty packet.
                let mut bytes=vec![0x5a;length.max(4)];bytes.truncate(length);
                let address=bytes.as_ptr() as u32;
                let mut write=pin!(input.write_transfer(bytes,zlp));
                assert!(write.as_mut().poll(&mut cx).is_pending());
                let packets=length.div_ceil(512).max(1)+usize::from(zlp);
                for packet in 0..packets {
                    let offset=packet*512;
                    let n=length.saturating_sub(offset).min(512);
                    assert_eq!(REGS.ep_t_len(4).read().0,n as u32);
                    assert_eq!(VALUES[82].load(SeqCst),address.wrapping_add(if n==0 {0}else{offset as u32}));
                    complete(4,UsbToken::IN,&[]);
                    assert_eq!(count.0.load(SeqCst),u32::from(packet+1==packets));
                }
                assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
                assert_eq!(VALUES[82].load(SeqCst),0x20000800,"permanent packet DMA restored");
                assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::NAK);
                assert_eq!(DMA_WRITES.load(SeqCst),0);
            }
        }
    }
    #[test]
    fn whole_in_cancellation_bus_reset_and_epoch_retire_dma_before_owner_drop() {
        struct Owned(Vec<u8>);
        impl AsRef<[u8]> for Owned {fn as_ref(&self)->&[u8] {&self.0}}
        impl Drop for Owned {fn drop(&mut self) {
            assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::NAK);
            assert_eq!(VALUES[82].load(SeqCst),0x20000800);
        }}
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());
        for mode in 0..4 {
            let _pipe=fresh();let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);
            VALUES[CONFIG].store(1<<19,SeqCst);VALUES[ENABLE].store(2,SeqCst);
            let mut cx=Context::from_waker(Waker::noop());
            {
                let mut write=pin!(input.write_transfer(Owned(vec![0xa5;3080]),false));
                assert!(write.as_mut().poll(&mut cx).is_pending());
                complete(4,UsbToken::IN,&[]);
                match mode {
                    0=>{}, // cancellation while waiting for the next token
                    1=>latch(4,UsbToken::IN,&[]), // late completion must not rearm
                    2=>{VALUES[FLAGS].store(1,SeqCst);unsafe {irq_dispatch::<Device>();}
                        assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));},
                    _=>{critical_section::with(|_|invalidate_endpoint::<Device>(4));
                        assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));},
                }
            }
            assert!(!critical_section::with(|cs|completion::take_in(4,cs)));
            assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::NAK);
            // A new epoch can use the endpoint's ordinary copied-packet API.
            VALUES[FLAGS].store(0,SeqCst);
            let mut next=pin!(input.write(&[9;8]));
            use embassy_usb::driver::EndpointIn;
            assert!(next.as_mut().poll(&mut cx).is_pending());
            complete(4,UsbToken::IN,&[]);
            assert!(matches!(next.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
        }
    }
    #[test]
    fn irq_noise_fifo_overflow_is_disabled_counted_and_acked_without_losing_reset() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        configure_interrupts::<Device>();assert_eq!(VALUES[ENABLE].load(SeqCst),1|2|4|32);
        VALUES[FLAGS].store(16|1,SeqCst);
        let result=std::panic::catch_unwind(||unsafe {irq_dispatch::<Device>();});assert!(result.is_ok());
        assert_eq!(VALUES[FLAGS].load(SeqCst),1);assert_eq!(diagnostics::snapshot(),[1,0,0,0]);
    }
    #[test]
    fn irq_noise_unexpected_tokens_release_transfer_without_completing_or_toggling() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        VALUES[RX+3].store(9,SeqCst);VALUES[TX+3].store(10,SeqCst);
        for token in [UsbToken::SETUP,UsbToken::SOF] {
            latch(3,token,&[]);
            let result=std::panic::catch_unwind(||unsafe {irq_dispatch::<Device>();});assert!(result.is_ok());
            assert!(!REGS.int_fg().read().transfer());
            critical_section::with(|cs| {assert_eq!(completion::take_out(3,cs),None);assert!(!completion::take_in(3,cs));});
            assert_eq!(VALUES[RX+3].load(SeqCst),9);assert_eq!(VALUES[TX+3].load(SeqCst),10);
        }
        assert_eq!(diagnostics::snapshot(),[0,1,1,0]);
    }
    #[test]
    fn irq_noise_wakeup_only_acks_exti20_and_dispatches_the_real_suspend_flag() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        VALUES[EXTI_FLAGS].store((1<<20)|(1<<3),SeqCst);VALUES[WAKE_PENDING].store(1,SeqCst);
        VALUES[FLAGS].store(4,SeqCst);VALUES[ENABLE].store(4,SeqCst);
        let result=std::panic::catch_unwind(||unsafe {wakeup_dispatch::<Device>();});assert!(result.is_ok());
        assert_eq!(VALUES[EXTI_FLAGS].load(SeqCst),1<<3);assert_eq!(VALUES[WAKE_PENDING].load(SeqCst),0);
        assert!(REGS.int_fg().read().suspend(),"bus owner keeps the level transition");
        assert!(!REGS.int_en().read().suspend());assert_eq!(diagnostics::snapshot(),[0,0,0,1]);
    }

    #[test]
    fn whole_ntb_has_one_task_arm_and_no_intermediate_nak() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        out.set_high_speed_nyet().unwrap();
        VALUES[CONFIG].store(1<<2,SeqCst);VALUES[ENABLE].store(2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());
        #[repr(align(4))] struct Aligned([u8;9216]);
        let bytes=&mut Box::leak(Box::new(Aligned([0xa5;9216]))).0;
        VALUES[CONFIG].store(0,SeqCst);
        unsafe {out.set_transfer_buffer(bytes.as_mut_ptr(),bytes.len());}
        *TRANSFER_DMA.lock().unwrap()=Some((3,bytes.as_mut_ptr().addr(),bytes.as_mut_ptr().addr()));
        VALUES[CONFIG].store(1<<2,SeqCst);
        let mut read=pin!(out.read_transfer(bytes));
        assert!(read.as_mut().poll(&mut cx).is_pending());
        let mut task_arms=1;let mut intermediate_naks=0;
        for packet in 0..7 {
            let n=if packet==6 {8}else{512};
            complete(3,UsbToken::OUT,&vec![packet as u8;n]);
            if packet<6 && REGS.ep_rx_ctrl(3).read().mask_uep_r_res()==EpRxResponse::NAK {
                intermediate_naks+=1;
            }
            let before=REGS.ep_rx_ctrl(3).read().mask_uep_r_res();
            let result=read.as_mut().poll(&mut cx);
            if packet==6 {assert!(matches!(result,Poll::Ready(Ok(3080))));}
            else {
                assert!(result.is_pending());
                if before==EpRxResponse::NAK {task_arms+=1;}
            }
        }
        assert_eq!((task_arms,intermediate_naks),(1,0),
            "one initial arm; the ISR must advance all seven packets without task NAK cycles");
    }
    #[test]
    fn at_full_speed_a_bulk_endpoint_takes_64_byte_packets_and_a_whole_ntb() {
        use embassy_usb::driver::{Endpoint,EndpointOut};
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        out.set_high_speed_nyet().unwrap();
        assert_eq!(out.info().max_packet_size,512);
        FULL_SPEED.store(true,SeqCst);
        assert_eq!(out.info().max_packet_size,512,"no host yet: described at high speed");
        VALUES[ADDRESS].store(7,SeqCst);
        assert_eq!(out.info().max_packet_size,64,"the host saw 64-byte bulk endpoints");
        VALUES[CONFIG].store(1<<2,SeqCst);VALUES[ENABLE].store(2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());
        #[repr(align(4))] struct Aligned([u8;9216]);
        let bytes=&mut Box::leak(Box::new(Aligned([0xa5;9216]))).0;
        VALUES[CONFIG].store(0,SeqCst);
        unsafe {out.set_transfer_buffer(bytes.as_mut_ptr(),bytes.len());}
        *TRANSFER_DMA.lock().unwrap()=Some((3,bytes.as_mut_ptr().addr(),bytes.as_mut_ptr().addr()));
        VALUES[CONFIG].store(1<<2,SeqCst);
        let mut read=pin!(out.read_transfer(bytes));
        assert!(read.as_mut().poll(&mut cx).is_pending());
        // A full 64-byte packet continues the NTB; only the short one ends it.
        for packet in 0..4 {
            let n=if packet==3 {8}else{64};
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::ACK,"no NYET at full speed");
            complete(3,UsbToken::OUT,&vec![packet as u8;n]);
            let result=read.as_mut().poll(&mut cx);
            if packet==3 {assert!(matches!(result,Poll::Ready(Ok(200))),"{result:?}");}
            else {assert!(result.is_pending());}
        }
    }
    fn permanent_out() -> (endpoint::Endpoint<'static,Device,crate::usb::Out,512>, &'static mut [u8;9216]) {
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        out.set_high_speed_nyet().unwrap();
        #[repr(align(4))] struct Aligned([u8;9216]);
        let bytes=&mut Box::leak(Box::new(Aligned([0xa5;9216]))).0;
        unsafe {out.set_transfer_buffer(bytes.as_mut_ptr(),bytes.len());}
        *TRANSFER_DMA.lock().unwrap()=Some((3,bytes.as_mut_ptr().addr(),bytes.as_mut_ptr().addr()));
        VALUES[CONFIG].store(1<<2,SeqCst);VALUES[ENABLE].store(2,SeqCst);
        (out,bytes)
    }
    #[test]
    fn ncm_out_keeps_completed_pid_until_next_arm() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let (mut out,bytes)=permanent_out();let mut cx=Context::from_waker(Waker::noop());
        let mut next=EpTog::DATA0;
        for length in [430usize,430,520,0,9216,430] {
            {
                let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
                assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),next);
                let packets=if length==0 {1}else{length.div_ceil(512)};
                for packet in 0..packets {
                    let n=(length-packet*512).min(512);
                    let previous=next;
                    complete(3,UsbToken::OUT,&vec![packet as u8;n]);
                    next=if next==EpTog::DATA0 {EpTog::DATA1}else{EpTog::DATA0};
                    if packet+1==packets {
                        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
                        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),previous,
                            "final NAK must leave the just-used PID in hardware");
                    } else {
                        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),next);
                        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NYET);
                    }
                }
                assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(n)) if n==length));
            }
        }
        set_stalled::<Device>(3.into(),false);
        let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA0);
    }
    #[test]
    fn whole_ntb_duplicate_full_buffer_and_zlp_publish_once_without_polling_rx() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let (mut out,bytes)=permanent_out();let mut cx=Context::from_waker(Waker::noop());
        {
            let mut read=pin!(out.read_transfer(bytes));
            assert!(read.as_mut().poll(&mut cx).is_pending());
            for packet in 0..18 {
                if packet==1 {
                    // Rejected retry: neither DMA address nor toggle advances.
                    let address=VALUES[66].load(SeqCst);let toggle=REGS.ep_rx_ctrl(3).read().0;
                    VALUES[RXLEN].store(512,SeqCst);VALUES[STATUS].store(3,SeqCst);VALUES[FLAGS].store(2,SeqCst);
                    unsafe {irq_dispatch::<Device>();}
                    assert_eq!(VALUES[66].load(SeqCst),address);assert_eq!(REGS.ep_rx_ctrl(3).read().0,toggle);
                }
                complete(3,UsbToken::OUT,&[packet;512]);
                assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),if packet<17 {EpRxResponse::NYET}else{EpRxResponse::NAK});
            }
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(9216))));
        }
        for (packet,chunk) in bytes.chunks_exact(512).enumerate() {assert!(chunk.iter().all(|v|*v==packet as u8));}
        {
            let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[]);
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(0))));
        }
        assert_eq!(critical_section::with(|cs|completion::take_out(3,cs)),None);
    }
    #[test]
    fn whole_ntb_cancel_drains_latched_packet_without_rearming_and_retires_epoch() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let (mut out,bytes)=permanent_out();let mut cx=Context::from_waker(Waker::noop());
        {
            let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[1;512]);
            latch(3,UsbToken::OUT,&[2;512]); // accepted before the task cancelled
        }
        assert_eq!(endpoint_epoch(3),1);
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA0);
        assert_eq!(VALUES[FLAGS].load(SeqCst)&2,0);
        assert_eq!(critical_section::with(|cs|completion::take_out(3,cs)),None);
        {
            let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[9;8]);
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(8))));
        }
        assert_eq!(&bytes[..8],&[9;8]);
        {
            let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[4;512]);
            VALUES[FLAGS].store(1,SeqCst);unsafe {irq_dispatch::<Device>();}
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        }
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
        assert_eq!(critical_section::with(|cs|completion::take_out(3,cs)),None);
    }
    #[test]
    fn startup_out_completion_cannot_block_notification_while_rx_task_is_delayed() {
        use embassy_usb::driver::{EndpointOut,EndpointIn};
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        let mut notification=fresh_endpoint::<crate::usb::In>(2,Direction::In);
        out.set_high_speed_nyet().unwrap();
        VALUES[CONFIG].store((1<<2)|(1<<17),SeqCst);VALUES[ENABLE].store(2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut bytes=[0xa5;512];
        {
            let mut read=pin!(out.read(&mut bytes));
            let mut connected=pin!(notification.write(&[0xa1,0,1,0,0,0,0,0]));
            assert!(read.as_mut().poll(&mut cx).is_pending());
            assert!(connected.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[0x42;17]);
            // Do not poll RX: a completion must release the shared controller
            // in the ISR. This bounded schedule needs no INT_BUSY silicon model.
            // Only deliver the next host completion when its global slot is free.
            if VALUES[FLAGS].load(SeqCst)&2==0 && VALUES[ENABLE].load(SeqCst)&2!=0 {
                complete(2,UsbToken::IN,&[]);
            }
            assert!(matches!(connected.as_mut().poll(&mut cx),Poll::Ready(Ok(()))),
                "OUT completion left in global registers blocks notification until RX is polled");
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(17))));
        }
        assert_eq!(&bytes[..17],&[0x42;17]);assert_eq!(bytes[17],0xa5);
    }
    #[test]
    fn bus_enable_and_clear_halt_keep_out_nak_until_a_read_is_posted() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        out.set_high_speed_nyet().unwrap();
        set_enabled::<Device>(EndpointAddress::from_parts(3,Direction::Out),true);
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
        set_stalled::<Device>(EndpointAddress::from_parts(3,Direction::Out),true);
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::STALL);
        set_stalled::<Device>(EndpointAddress::from_parts(3,Direction::Out),false);
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
        let mut cx=Context::from_waker(Waker::noop());let mut bytes=[0xa5;512];
        let mut read=pin!(out.read(&mut bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
        assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NYET);
    }
    #[test]
    fn cancelled_out_retires_buffer_and_saved_completion_without_replaying_bytes() {
        use embassy_usb::driver::EndpointOut;
        for irq_already_ran in [false,true] {
            let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
            let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
            out.set_high_speed_nyet().unwrap();set_enabled::<Device>(3.into(),true);
            let mut cx=Context::from_waker(Waker::noop());let mut bytes=[0xa5;512];
            let epoch=endpoint_epoch(3);
            {
                let mut read=pin!(out.read(&mut bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
                latch(3,UsbToken::OUT,&[0x41;17]);
                if irq_already_ran {unsafe {irq_dispatch::<Device>();}}
                // Cancellation before RX consumes the accepted bytes.
            }
            assert_ne!(endpoint_epoch(3),epoch);assert_eq!(bytes,[0xa5;512]);
            assert_eq!(VALUES[FLAGS].load(SeqCst)&2,0);
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA1);
            {
                let mut next=pin!(out.read(&mut bytes));assert!(next.as_mut().poll(&mut cx).is_pending());
                complete(3,UsbToken::OUT,&[0x52;9]);assert!(matches!(next.as_mut().poll(&mut cx),Poll::Ready(Ok(9))));
            }
            assert_eq!(&bytes[..9],&[0x52;9]);assert_eq!(bytes[9],0xa5);
        }
    }
    #[test]
    fn clear_halt_preserves_completed_packet_without_rearming_its_buffer() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);set_enabled::<Device>(3.into(),true);
        let mut cx=Context::from_waker(Waker::noop());let mut bytes=[0xa5;512];
        {
            let mut old=pin!(out.read(&mut bytes));assert!(old.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[0x41;17]);set_stalled::<Device>(3.into(),false);
            assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Ok(17))));
        }
        assert_eq!(&bytes[..17],&[0x41;17]);
        let mut next=pin!(out.read(&mut bytes));assert!(next.as_mut().poll(&mut cx).is_pending());
    }
    // Exercise the real endpoint and ISR before passing their bytes to NCM.
    pub(crate) fn ntb_after_partial_clear(prefix: &[u8], next: &[u8]) -> Vec<u8> {
        use embassy_usb::driver::EndpointOut;
        assert!(!prefix.is_empty() && prefix.len() % 512 == 0);
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let (mut out,bytes)=permanent_out();let epoch=endpoint_epoch(3);
        let mut cx=Context::from_waker(Waker::noop());
        let received;
        {
            let mut read=pin!(out.read_transfer(bytes));
            assert!(read.as_mut().poll(&mut cx).is_pending());
            for packet in prefix.chunks(512) {
                complete(3,UsbToken::OUT,packet);
                assert!(read.as_mut().poll(&mut cx).is_pending());
            }
            set_stalled::<Device>(3.into(),false);
            assert_eq!(endpoint_epoch(3),epoch);
            assert!(read.as_mut().poll(&mut cx).is_pending());
            for packet in next.chunks(512) {complete(3,UsbToken::OUT,packet);}
            if next.len()%512==0 {complete(3,UsbToken::OUT,&[]);}
            received=match read.as_mut().poll(&mut cx) {
                Poll::Ready(Ok(n))=>n, other=>panic!("unexpected endpoint result: {other:?}"),
            };
        }
        bytes[..received].to_vec()
    }
    #[test]
    fn clear_halt_restarts_whole_out_without_retiring_the_waiting_reader() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let (mut out,bytes)=permanent_out();let epoch=endpoint_epoch(3);
        let mut cx=Context::from_waker(Waker::noop());
        {
            let mut read=pin!(out.read_transfer(bytes));assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[0x41;512]);
            set_stalled::<Device>(3.into(),true);
            assert!(read.as_mut().poll(&mut cx).is_pending(),"halt keeps the class buffer owned");
            set_stalled::<Device>(3.into(),false);
            assert_eq!(endpoint_epoch(3),epoch,"clear-halt must keep the posted read alive");
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA0);
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NYET);
            assert!(read.as_mut().poll(&mut cx).is_pending());
            complete(3,UsbToken::OUT,&[0x52;8]);
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(8))));
        }
        assert_eq!(&bytes[..8],&[0x52;8]);
    }
    #[test]
    fn clear_halt_in_aborts_dma_before_returning_ownership_and_marks_only_that_error() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);
        VALUES[CONFIG].store(1<<19,SeqCst);VALUES[ENABLE].store(2,SeqCst);
        let restore=REGS.ep_tx_dma(3).read().0;
        let mut cx=Context::from_waker(Waker::noop());
        {
            let mut write=pin!(input.write_transfer(vec![0x11;1024],false));
            assert!(write.as_mut().poll(&mut cx).is_pending());
            complete(4,UsbToken::IN,&[]);
            set_stalled::<Device>(0x84.into(),true);
            assert!(write.as_mut().poll(&mut cx).is_pending(),"halt alone does not return DMA ownership");
            set_stalled::<Device>(0x84.into(),false);
            assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_res(),EpTxResponse::NAK);
            assert_eq!(REGS.ep_tx_ctrl(4).read().mask_uep_t_tog(),EpTog::DATA0);
            assert_eq!(REGS.ep_tx_dma(3).read().0,restore);
            assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        }
        assert!(input.take_clear_halt());assert!(!input.take_clear_halt());
        {
            let mut write=pin!(input.write_transfer(vec![0x22;8],false));
            assert!(write.as_mut().poll(&mut cx).is_pending());complete(4,UsbToken::IN,&[]);
            assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
        }
        assert!(!input.take_clear_halt());
    }
    #[test]
    fn cancelled_notification_retires_old_in_completion_before_buffer_reuse() {
        use embassy_usb::driver::EndpointIn;
        for irq_already_ran in [false,true] {
            let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
            let mut notification=fresh_endpoint::<crate::usb::In>(2,Direction::In);
            set_enabled::<Device>(0x82.into(),true);let mut cx=Context::from_waker(Waker::noop());
            {
                let mut old=pin!(notification.write(&[0x31;8]));assert!(old.as_mut().poll(&mut cx).is_pending());
                latch(2,UsbToken::IN,&[]);if irq_already_ran {unsafe {irq_dispatch::<Device>();}}
            }
            assert_eq!(REGS.ep_tx_ctrl(2).read().mask_uep_t_res(),EpTxResponse::NAK);
            assert_eq!(REGS.ep_tx_ctrl(2).read().mask_uep_t_tog(),EpTog::DATA1);
            assert_eq!(VALUES[FLAGS].load(SeqCst)&2,0);
            let mut fresh=pin!(notification.write(&[0x42;8]));assert!(fresh.as_mut().poll(&mut cx).is_pending());
            assert_eq!(&DMA.lock().unwrap_or_else(|e|e.into_inner())[2][..8],&[0x42;8]);
            complete(2,UsbToken::IN,&[]);assert!(matches!(fresh.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
        }
    }
    #[test]
    fn pending_bus_reset_blocks_connection_wait_and_never_rearms_dma() {
        use embassy_usb::driver::{Endpoint,EndpointIn,EndpointOut};
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);
        let mut input=fresh_endpoint::<crate::usb::In>(2,Direction::In);
        set_enabled::<Device>(3.into(),true);set_enabled::<Device>(0x82.into(),true);
        VALUES[FLAGS].store(1,SeqCst);unsafe {irq_dispatch::<Device>();}
        let mut cx=Context::from_waker(Waker::noop());let mut bytes=[0xa5;512];
        {let mut enabled=pin!(out.wait_enabled());assert!(enabled.as_mut().poll(&mut cx).is_pending());}
        let writes=WRITES.load(SeqCst);let dma_writes=DMA_WRITES.load(SeqCst);
        {let mut read=pin!(out.read(&mut bytes));assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));}
        {let mut write=pin!(input.write(&[0x42;8]));assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));}
        assert_eq!(WRITES.load(SeqCst),writes);assert_eq!(DMA_WRITES.load(SeqCst),dma_writes);
        VALUES[FLAGS].store(0,SeqCst);set_enabled::<Device>(3.into(),true);
        let mut enabled=pin!(out.wait_enabled());assert!(enabled.as_mut().poll(&mut cx).is_ready());
    }
    #[test]
    fn new_setup_aborts_pending_status_and_keeps_request_for_setup() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let mut cx=Context::from_waker(Waker::noop());
        {
            let mut old=pin!(pipe.data_in(&[9;9],true,true));assert!(old.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::IN,&[]);assert!(old.as_mut().poll(&mut cx).is_pending());
            new_setup();assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        }
        assert_eq!(VALUES[FLAGS].load(SeqCst),32);
        let mut next=pin!(pipe.setup());assert!(matches!(next.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));
    }
    #[test]
    fn reset_aborts_status_wait_and_leaves_reset_for_bus_owner() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let mut cx=Context::from_waker(Waker::noop());
        let mut old=pin!(pipe.data_in(&[9;9],true,true));assert!(old.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::IN,&[]);assert!(old.as_mut().poll(&mut cx).is_pending());
        VALUES[FLAGS].store(1,SeqCst);EP_WAKERS[0].wake();
        assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));assert_eq!(VALUES[FLAGS].load(SeqCst),1);
    }
    #[test]
    fn already_pending_setup_prevents_old_data_from_overwriting_dma() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();new_setup();let mut cx=Context::from_waker(Waker::noop());
        let mut old=pin!(pipe.data_in(&[0xaa;64],true,true));assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        assert_eq!(&DMA.lock().unwrap_or_else(|e|e.into_inner())[0][..8],&REQUEST);assert_eq!(DMA_WRITES.load(SeqCst),0);assert_eq!(WRITES.load(SeqCst),0);
    }
    #[test]
    fn pending_setup_prevents_old_out_arm_or_read() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();new_setup();let mut cx=Context::from_waker(Waker::noop());let mut buffer=[0;64];
        let mut old=pin!(pipe.data_out(&mut buffer,true,true));assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        assert_eq!(WRITES.load(SeqCst),0);assert_eq!(DMA_WRITES.load(SeqCst),0);assert_eq!(&DMA.lock().unwrap_or_else(|e|e.into_inner())[0][..8],&REQUEST);
    }
    #[test]
    fn aborted_accept_or_address_change_never_panics_or_changes_address() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();new_setup();VALUES[ADDRESS].store(42,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());
        {let mut old=pin!(pipe.accept());assert!(old.as_mut().poll(&mut cx).is_ready());}
        {let mut old=pin!(pipe.accept_set_address(7));assert!(old.as_mut().poll(&mut cx).is_ready());}
        assert_eq!(VALUES[ADDRESS].load(SeqCst),42);assert_eq!(WRITES.load(SeqCst),0);assert_eq!(VALUES[FLAGS].load(SeqCst),32);
    }
    #[test]
    fn production_irq_preserves_simultaneous_setup_for_aborting_control_owner() {
        use std::sync::Arc;
        struct Count(AtomicU32);impl std::task::Wake for Count {fn wake(self:Arc<Self>) {self.0.fetch_add(1,SeqCst);}}
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let count=Arc::new(Count(AtomicU32::new(0)));
        let waker=Waker::from(count.clone());let mut cx=Context::from_waker(&waker);
        let mut old=pin!(pipe.data_in(&[9;9],true,true));assert!(old.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::IN,&[]);assert!(old.as_mut().poll(&mut cx).is_pending());
        count.0.store(0,SeqCst);VALUES[FLAGS].store(34,SeqCst);VALUES[STATUS].store(0x30,SeqCst);VALUES[ENABLE].store(35,SeqCst);
        unsafe {irq_dispatch::<Device>();}
        assert_eq!(count.0.load(SeqCst),1);assert_eq!(VALUES[FLAGS].load(SeqCst),32);assert_eq!(VALUES[ENABLE].load(SeqCst)&32,0);assert_eq!(VALUES[ENABLE].load(SeqCst)&2,2);
        assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
    }
    #[test]
    fn production_reset_irq_wakes_pending_control_and_bus_without_consuming_events() {
        use std::sync::Arc;
        struct Count(AtomicU32);impl std::task::Wake for Count {fn wake(self:Arc<Self>) {self.0.fetch_add(1,SeqCst);}}
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let ep=Arc::new(Count(AtomicU32::new(0)));let bus=Arc::new(Count(AtomicU32::new(0)));
        let ep_waker=Waker::from(ep.clone());let bus_waker=Waker::from(bus.clone());BUS_WAKER.register(&bus_waker);let mut cx=Context::from_waker(&ep_waker);
        let mut old=pin!(pipe.data_in(&[9;9],true,true));assert!(old.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::IN,&[]);assert!(old.as_mut().poll(&mut cx).is_pending());
        ep.0.store(0,SeqCst);VALUES[FLAGS].store(3,SeqCst);VALUES[STATUS].store(0x30,SeqCst);VALUES[ENABLE].store(35,SeqCst);
        unsafe {irq_dispatch::<Device>();}
        assert_eq!(ep.0.load(SeqCst),1);assert_eq!(bus.0.load(SeqCst),1);assert_eq!(VALUES[FLAGS].load(SeqCst),1);assert_eq!(VALUES[ENABLE].load(SeqCst)&3,0);
        assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
    }
    fn reset_with_deferred_event_releases_irq(event:u32) {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());
        for arrives_after_reset_irq in [false,true] {
            for stale_transfer in [0,2] {
                let _pipe=fresh();
                VALUES[ENABLE].store(1|2|4|32,SeqCst);
                VALUES[FLAGS].store(1,SeqCst);
                if arrives_after_reset_irq {
                    unsafe {irq_dispatch::<Device>();}
                    assert_eq!(VALUES[FLAGS].load(SeqCst)&VALUES[ENABLE].load(SeqCst),0);
                }
                // The reset flag remains pending for Bus::poll. Another source
                // may already be latched, or arrive before that task can run.
                VALUES[FLAGS].fetch_or(event|stale_transfer,SeqCst);
                VALUES[STATUS].store(3|((UsbToken::SETUP as u32)<<4),SeqCst);
                let mut entries=0;
                while VALUES[FLAGS].load(SeqCst)&VALUES[ENABLE].load(SeqCst)!=0 && entries<4 {
                    unsafe {irq_dispatch::<Device>();}
                    entries+=1;
                }
                assert_eq!(VALUES[FLAGS].load(SeqCst)&VALUES[ENABLE].load(SeqCst),0,
                    "IRQ stays asserted while reset is deferred: event={event:#x}, late={arrives_after_reset_irq}, stale_transfer={stale_transfer}");
                assert_eq!(entries,1,"a single dispatch must release the interrupt line");
                // Deferred owners still receive reset/suspend/setup. An old
                // completion must be discarded, not published or interpreted.
                assert_eq!(VALUES[FLAGS].load(SeqCst),1|event);
                assert!(critical_section::with(|cs|completion::take_out(3,cs)).is_none());
                assert!(!critical_section::with(|cs|completion::take_in(3,cs)));
            }
        }
    }
    #[test]
    fn pending_reset_with_suspend_releases_irq_before_bus_task_runs() {
        reset_with_deferred_event_releases_irq(4);
    }
    #[test]
    fn pending_reset_with_setup_releases_irq_before_bus_task_runs() {
        reset_with_deferred_event_releases_irq(32);
    }
    #[test]
    fn pending_reset_with_setup_and_suspend_releases_irq_before_bus_task_runs() {
        reset_with_deferred_event_releases_irq(4|32);
    }
    #[test]
    fn ordinary_status_out_completes_and_clears_only_transfer() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let mut cx=Context::from_waker(Waker::noop());
        let mut transfer=pin!(pipe.data_in(&[9;9],true,true));assert!(transfer.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::IN,&[]);assert!(transfer.as_mut().poll(&mut cx).is_pending());
        complete(0,UsbToken::OUT,&[]);
        assert!(matches!(transfer.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));assert_eq!(VALUES[FLAGS].load(SeqCst),0);
    }
    #[test]
    fn real_endpoint_moves_every_out_extent_and_rearms_nyet_with_manual_toggle() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut endpoint=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);endpoint.set_high_speed_nyet().unwrap();VALUES[CONFIG].store(1<<2,SeqCst);
        VALUES[ENABLE].store(2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut output=[0u8;512];
        for length in 0..=512 {
            let input:Vec<_>=(0..length).map(|i|(i*17+length) as u8).collect();
            let prior=REGS.ep_rx_ctrl(3).read().mask_uep_r_tog();
            {
                let mut read=pin!(endpoint.read(&mut output));assert!(read.as_mut().poll(&mut cx).is_pending());
                assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NYET);
                complete(3,UsbToken::OUT,&input);assert_eq!(VALUES[ENABLE].load(SeqCst)&2,2);
                assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(n)) if n==length));
            }
            assert_eq!(&output[..length],&input);assert_eq!(VALUES[FLAGS].load(SeqCst)&2,0);assert_ne!(VALUES[ENABLE].load(SeqCst)&2,0);
            assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_res(),EpRxResponse::NAK);assert_ne!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),prior);
        }
    }
    #[test]
    fn real_out_does_not_consume_or_toggle_a_rejected_packet() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut endpoint=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);VALUES[CONFIG].store(1<<2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut output=[0xaa;512];
        {
            let mut read=pin!(endpoint.read(&mut output));assert!(read.as_mut().poll(&mut cx).is_pending());
            VALUES[STATUS].store(3,SeqCst);VALUES[FLAGS].store(2,SeqCst);unsafe {irq_dispatch::<Device>();}
            assert!(read.as_mut().poll(&mut cx).is_pending());assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA0);
            complete(3,UsbToken::OUT,&[1,2,3]);assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(3))));
        }
        assert_eq!(&output[..4],&[1,2,3,0xaa]);assert_eq!(REGS.ep_rx_ctrl(3).read().mask_uep_r_tog(),EpTog::DATA1);
    }
    #[test]
    fn real_pending_endpoints_abort_before_touching_dma_after_epoch_retirement() {
        use embassy_usb::driver::{EndpointOut,EndpointIn};
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let _pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);VALUES[CONFIG].store((1<<2)|(1<<19),SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut output=[0xaa;512];
        {
            let mut read=pin!(out.read(&mut output));let mut write=pin!(input.write(&[9;32]));
            assert!(read.as_mut().poll(&mut cx).is_pending());assert!(write.as_mut().poll(&mut cx).is_pending());
            EP_EPOCHS[3].store(1,SeqCst);EP_EPOCHS[4].store(1,SeqCst);let prior=WRITES.load(SeqCst);
            assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
            assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));assert_eq!(WRITES.load(SeqCst),prior);
        }
        assert_eq!(output,[0xaa;512]);
    }
    #[test]
    fn real_control_descriptor_chunks_and_status_complete_in_order() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let mut cx=Context::from_waker(Waker::noop());
        for (index,length) in [64,64,27].into_iter().enumerate() {
            let data:Vec<_>=(0..length).map(|i|(i+index*64) as u8).collect();
            let mut operation=pin!(pipe.data_in(&data,index==0,index==2));assert!(operation.as_mut().poll(&mut cx).is_pending());
            assert_eq!(VALUES[TXLEN].load(SeqCst) as usize,length);assert_eq!(&DMA.lock().unwrap_or_else(|e|e.into_inner())[0][..length],&data);
            assert_eq!(REGS.ep_tx_ctrl(0).read().mask_uep_t_tog(),if index%2==0 {EpTog::DATA1}else{EpTog::DATA0});
            complete(0,UsbToken::IN,&[]);
            if index==2 {
                assert!(operation.as_mut().poll(&mut cx).is_pending());assert_eq!(REGS.ep_rx_ctrl(0).read().mask_uep_r_tog(),EpTog::DATA1);
                complete(0,UsbToken::OUT,&[]);
            }
            assert!(matches!(operation.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));
        }
        new_setup();let mut next=pin!(pipe.setup());assert!(matches!(next.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));
    }
    #[test]
    fn real_in_stage_aborts_on_replacement_setup_without_counting_old_completion() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();let mut cx=Context::from_waker(Waker::noop());
        {
            let mut old=pin!(pipe.data_in(&[7;64],true,false));assert!(old.as_mut().poll(&mut cx).is_pending());
            new_setup();VALUES[FLAGS].store(34,SeqCst);VALUES[STATUS].store(0x30,SeqCst);unsafe {irq_dispatch::<Device>();}
            assert!(matches!(old.as_mut().poll(&mut cx),Poll::Ready(Err(EndpointError::Disabled))));
        }
        assert_eq!(VALUES[FLAGS].load(SeqCst),32);let mut next=pin!(pipe.setup());assert!(matches!(next.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));
    }

    // Register-level premise only: SETUP_ACT does not replace this pending
    // nonzero endpoint's INT_ST/RX_LEN. Silicon reachability is not modeled.
    fn setup_with_pending_transfer() {
        DMA.lock().unwrap_or_else(|e|e.into_inner())[0][..8].copy_from_slice(&REQUEST);
        VALUES[FLAGS].fetch_or(32,SeqCst);
        unsafe {irq_dispatch::<Device>();}
    }
    #[test]
    fn setup_bulk_out_preserves_unconsumed_packet_and_consumes_it_once() {
        use embassy_usb::driver::EndpointOut;
        for length in [0,17,512] {
            let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();
            let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);VALUES[CONFIG].store(1<<2,SeqCst);
            let mut cx=Context::from_waker(Waker::noop());let mut output=[0xa5;512];
            let payload:Vec<u8>=(0..length).map(|i|(i*37+length) as u8).collect();
            {
                let mut read=pin!(out.read(&mut output));assert!(read.as_mut().poll(&mut cx).is_pending());
                latch(3,UsbToken::OUT,&payload);setup_with_pending_transfer();
                assert_eq!(VALUES[FLAGS].load(SeqCst)&34,32);
                {let mut setup=pin!(pipe.setup());assert!(matches!(setup.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));}
                assert_eq!(VALUES[FLAGS].load(SeqCst)&34,0,"ISR must retain the packet outside the global slot");
                unsafe {irq_dispatch::<Device>();}
                assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(n)) if n==length));
            }
            assert_eq!(&output[..length],payload);assert!(output[length..].iter().all(|v|*v==0xa5));
            assert_eq!(VALUES[FLAGS].load(SeqCst)&34,0);
            let mut next=pin!(out.read(&mut output));assert!(next.as_mut().poll(&mut cx).is_pending());
        }
    }
    #[test]
    fn setup_bulk_in_preserves_unconsumed_completion() {
        use embassy_usb::driver::EndpointIn;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();
        let mut input=fresh_endpoint::<crate::usb::In>(4,Direction::In);VALUES[CONFIG].store(1<<19,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut write=pin!(input.write(&[0x81;512]));
        assert!(write.as_mut().poll(&mut cx).is_pending());latch(4,UsbToken::IN,&[]);setup_with_pending_transfer();
        {let mut setup=pin!(pipe.setup());assert!(matches!(setup.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));}
        assert_eq!(VALUES[FLAGS].load(SeqCst)&34,0);
        unsafe {irq_dispatch::<Device>();}
        assert!(matches!(write.as_mut().poll(&mut cx),Poll::Ready(Ok(()))));assert_eq!(VALUES[FLAGS].load(SeqCst)&34,0);
    }
    #[test]
    fn setup_bulk_consumed_before_setup_remains_delivered_once() {
        use embassy_usb::driver::EndpointOut;
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();
        let mut out=fresh_endpoint::<crate::usb::Out>(3,Direction::Out);VALUES[CONFIG].store(1<<2,SeqCst);
        let mut cx=Context::from_waker(Waker::noop());let mut output=[0xa5;512];
        {let mut read=pin!(out.read(&mut output));assert!(read.as_mut().poll(&mut cx).is_pending());complete(3,UsbToken::OUT,&[0x42;512]);assert!(matches!(read.as_mut().poll(&mut cx),Poll::Ready(Ok(512))));}
        new_setup();{let mut setup=pin!(pipe.setup());assert!(matches!(setup.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));}
        assert_eq!(output,[0x42;512]);let mut next=pin!(out.read(&mut output));assert!(next.as_mut().poll(&mut cx).is_pending());
    }
    #[test]
    fn setup_bulk_ep0_completion_is_retired_with_replacement_setup() {
        let _lock=TEST_LOCK.lock().unwrap_or_else(|e|e.into_inner());let mut pipe=fresh();
        let mut cx=Context::from_waker(Waker::noop());VALUES[STATUS].store(0x30,SeqCst);
        VALUES[FLAGS].store(2,SeqCst);setup_with_pending_transfer();
        {let mut setup=pin!(pipe.setup());assert!(matches!(setup.as_mut().poll(&mut cx),Poll::Ready(REQUEST)));}
        assert_eq!(VALUES[FLAGS].load(SeqCst)&34,0);
        let mut next=pin!(pipe.data_in(&[7;9],true,false));assert!(next.as_mut().poll(&mut cx).is_pending());
    }
}

//! Device-mode USBHS with permanent packet buffers and owned whole IN buffers.
//! The ISR retains completions; tasks own bus and control-session transitions.
//! IN and OUT endpoints cannot share an index in this implementation.
//! Isochronous transfers are untested; remote wakeup is unsupported.

use core::future::poll_fn;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU32, Ordering};
use core::task::Poll;

use bitmaps::Bitmap;
use ch32_metapac::usbhs::regs::{EpBufMod, EpConfig, EpType};
use ch32_metapac::usbhs::vals::{EpRxResponse, EpTog, EpTxResponse, SpeedType};
use control::ControlPipe;
use embassy_sync::waitqueue::AtomicWaker;
use embassy_usb_driver::{
    Direction, EndpointAddress, EndpointAllocError, EndpointInfo, EndpointType, Event, Unsupported,
};
use endpoint::Endpoint;

use crate::gpio::{AFType, Speed};
use crate::interrupt::typelevel::Interrupt;
use crate::usb::{Dir, EndpointBufferAllocator, EndpointData, EndpointDataBuffer, In, Out};
use crate::{interrupt, Peri, PeripheralType};

pub mod control;

mod endpoint;
mod out_response;

mod completion;
pub mod diagnostics;
mod out_transfer;
mod in_transfer;

const MAX_NR_EP: usize = 16;
const EP_MAX_PACKET_SIZE: u16 = 64;

const NEW_AW: AtomicWaker = AtomicWaker::new();
static BUS_WAKER: AtomicWaker = NEW_AW;
// Opt-in endpoint roles, configured through the allocated OUT handle before enable.
static OUT_NYET: AtomicU32 = AtomicU32::new(0);
fn out_response<T: Instance>(index: usize, enabled: bool, stalled: bool) -> EpRxResponse {
    use out_response::Response;
    match out_response::response(OUT_NYET.load(Ordering::Acquire), index,
        T::regs().speed_type().read().speed_type()==SpeedType::HIGHSPEED, enabled, stalled) {
        Response::Ack => EpRxResponse::ACK,
        Response::Nyet => EpRxResponse::NYET,
        Response::Nak => EpRxResponse::NAK,
        Response::Stall => EpRxResponse::STALL,
    }
}

static EP_EPOCHS: [AtomicU32; MAX_NR_EP] = [const { AtomicU32::new(0) }; MAX_NR_EP];

/// The speed the host and the controller settled on at the last bus reset: high speed if
/// the host answered the chirp, full speed otherwise (a USB 1.1 port, a full-speed hub).
pub fn high_speed<T: Instance>() -> bool {
    T::regs().speed_type().read().speed_type() == SpeedType::HIGHSPEED
}

fn endpoint_epoch(index: usize) -> u32 {
    EP_EPOCHS[index].load(Ordering::Acquire)
}

// Called by the bus task under a critical section, not from the ISR. Retire a
// completed old transfer before reusing its DMA buffer for a new endpoint epoch.
fn invalidate_endpoint<T: Instance>(index: usize) {
    critical_section::with(|cs| {
        out_transfer::cancel(index, cs);
        in_transfer::cancel::<T>(index, cs);
    });
    EP_EPOCHS[index].store(endpoint_epoch(index).wrapping_add(1), Ordering::Release);
    completion::clear(index);
    let r = T::regs();
    if r.int_fg().read().transfer() && r.int_st().read().endp() as usize == index {
        r.int_fg().write(|w| w.set_transfer(true));
        r.int_en().modify(|w| w.set_transfer(true));
    }
    EP_WAKERS[index].wake();
}
static EP_WAKERS: [AtomicWaker; MAX_NR_EP] = [NEW_AW; MAX_NR_EP];

pub struct InterruptHandler<T: Instance> {
    _phantom: PhantomData<T>,
}

impl<T: Instance> interrupt::typelevel::Handler<T::Interrupt> for InterruptHandler<T> {
    unsafe fn on_interrupt() {
        let r = T::regs();
        let flag = r.int_fg().read();

        // This source is not enabled, but an overflow may be latched with another IRQ;
        // acknowledge it without resetting the device.
        if flag.fifo_ov() {
            diagnostics::fifo_overflow();
            r.int_fg().write(|w| w.set_fifo_ov(true));
        }

        if flag.bus_rst() {

            // The bus/control task owns acknowledgement of this transition.
            r.int_en().modify(|w| {
                w.set_bus_rst(false);
                w.set_transfer(false);
            });
            BUS_WAKER.wake();
            // A control operation can own UsbDevice::run while bus.poll is
            // not polled. Let it abort so the reset owner can run next.
            EP_WAKERS[0].wake();
            // A simultaneous old completion belongs to the retired bus session.
            if flag.transfer() { r.int_fg().write(|w| w.set_transfer(true)); }
            // BUS_RST stays pending until the task handles it. Keep dispatching
            // other latched sources below so none can hold the IRQ asserted
            // and starve that task (also if they arrive after an earlier IRQ).
        };
        if flag.suspend() {

            // The bus/control task owns acknowledgement of this transition.
            r.int_en().modify(|w| w.set_suspend(false));
            BUS_WAKER.wake();
        };
        if flag.setup_act() {
            // The bus/control task owns acknowledgement of this transition.
            r.int_en().modify(|w| {
                w.set_setup_act(false);
            });
            // SETUP retires EP0 first; a completion latched with it is captured below.
            T::dregs().ep_rx_ctrl(0).modify(|w| w.set_mask_uep_r_res(EpRxResponse::NAK));
            T::dregs().ep_tx_ctrl(0).modify(|w| w.set_mask_uep_t_res(EpTxResponse::NAK));
            completion::clear(0);
            EP_WAKERS[0].wake();
        };
        // A completion goes straight to its endpoint's slot, never deferred to a task.
        if flag.transfer() && !flag.bus_rst() { completion::capture::<T>(); }
        if flag.hst_sof() {
            r.int_fg().write(|v| v.set_hst_sof(true));
        }
    }
}

pub struct WakeupInterruptHandler<T: Instance> {
    _phantom: PhantomData<T>,
}

impl<T: Instance> interrupt::typelevel::Handler<T::WakeupInterrupt> for WakeupInterruptHandler<T> {
    unsafe fn on_interrupt() {
        // CH32V307 SDK: USBHS wakeup uses EXTI20, not USBFS's EXTI18.
        // Preserve unrelated EXTI sources and let the bus task inspect the
        // real suspend level.
        crate::pac::EXTI.intfr().write(|w| w.0=1<<20);
        T::WakeupInterrupt::unpend();
        diagnostics::wakeup();
        unsafe { <InterruptHandler<T> as interrupt::typelevel::Handler<T::Interrupt>>::on_interrupt(); }
        BUS_WAKER.wake();
    }
}

pub struct Driver<'d, T: Instance, const NR_EP: usize, const SIZE: usize> {
    phantom: PhantomData<&'d T>,
    allocator: EndpointBufferAllocator<'d, NR_EP, SIZE>,
    allocated: Bitmap<MAX_NR_EP>,
}

impl<'d, T: Instance, const NR_EP: usize, const SIZE: usize> Driver<'d, T, NR_EP, SIZE> {
    pub fn new(
        _peri: Peri<'d, T>,
        _irqs: impl interrupt::typelevel::Binding<T::Interrupt, InterruptHandler<T>>
            + interrupt::typelevel::Binding<T::WakeupInterrupt, WakeupInterruptHandler<T>>
            + 'd,
        dp: Peri<'d, impl DpPin<T, 0>>,
        dm: Peri<'d, impl DmPin<T, 0>>,
        ep_buffer: &'d mut [EndpointDataBuffer<SIZE>; NR_EP],
    ) -> Self {

        assert!(ep_buffer.len() > 0);

        dp.set_as_af_output(AFType::OutputPushPull, Speed::High);
        dm.set_as_af_output(AFType::OutputPushPull, Speed::High);

        T::enable_and_reset();
        OUT_NYET.store(0, Ordering::Release);

        let allocator = EndpointBufferAllocator::new(ep_buffer);

        let r = T::regs();
        let h = T::hregs();

        r.ctrl().write(|w| {
            w.set_clr_all(true);
            w.set_reset_sie(true);
        });

        // Sleep for 10uS from WCH C code
        embassy_time::block_for(embassy_time::Duration::from_micros(10));

        // Following WCH C code.... unclear why clr_all is not also cleared here
        r.ctrl().modify(|w| w.set_reset_sie(false));
        h.ctrl().write(|w| w.set_phy_suspendm(true));

        r.ctrl().write(|w| {
            w.set_int_busy(true);
            w.set_dma_en(true);
            // High speed when the host answers the chirp, full speed otherwise.
            w.set_speed_type(SpeedType::HIGHSPEED);
        });

        r.int_en().write(|w| {
            w.set_dev_nak(false);
            w.set_fifo_ov(false);
            w.set_setup_act(true);
            w.set_suspend(true);
            w.set_bus_rst(true);
            w.set_transfer(true);
        });

        Self {
            phantom: PhantomData,
            allocator,
            allocated: Bitmap::new(),
        }
    }

    fn find_free_ep_address(&self, _dir: Direction) -> Result<u8, EndpointAllocError> {
        // Endpoint 0 is reserved for the control pipe (claimed in start()).
        // Match the Embassy USB drivers by only auto-allocating non-control
        // endpoints from index 1.
        Ok(self.allocated.next_false_index(1).ok_or(EndpointAllocError)? as u8)
    }

    fn alloc_endpoint<D: Dir>(
        &mut self,
        ep_type: EndpointType,
        ep_addr: Option<EndpointAddress>,
        max_packet_size: u16,
        interval_ms: u8,
        dir: Direction,
    ) -> Result<Endpoint<'d, T, D, SIZE>, EndpointAllocError> {
        let addr = match ep_addr {
            Some(addr) => {
                // Use the provided endpoint address
                if addr.direction() != dir {
                    return Err(EndpointAllocError);
                }

                let ep_num = addr.index();
                // Endpoint 0 belongs to the control pipe, which claims it in
                // start(); class endpoint allocation must never hand it out.
                if ep_num == 0 || ep_num >= MAX_NR_EP {
                    return Err(EndpointAllocError);
                }

                // Check if this endpoint is already allocated
                if self.allocated.get(ep_num) {
                    return Err(EndpointAllocError);
                }

                self.allocated.set(ep_num, true);
                addr
            }
            None => {
                // Find a free endpoint address
                let ep_addr = self.find_free_ep_address(dir)?;
                let addr = EndpointAddress::from_parts(ep_addr as usize, dir);

                // Mark as allocated
                self.allocated.set(ep_addr as usize, true);

                addr
            }
        };

        let data = self.allocator.alloc_endpoint(max_packet_size)?;

        Ok(Endpoint::new(
            EndpointInfo {
                addr,
                ep_type,
                max_packet_size,
                interval_ms,
            },
            data,
        ))
    }
}

impl<'d, T: Instance, const NR_EP: usize, const SIZE: usize> embassy_usb_driver::Driver<'d>
    for Driver<'d, T, NR_EP, SIZE>
{
    type EndpointOut = Endpoint<'d, T, Out, SIZE>;
    type EndpointIn = Endpoint<'d, T, In, SIZE>;
    type ControlPipe = ControlPipe<'d, T, SIZE>;
    type Bus = Bus<'d, T>;

    fn alloc_endpoint_out(
        &mut self,
        ep_type: EndpointType,
        ep_addr: Option<EndpointAddress>,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> Result<Self::EndpointOut, EndpointAllocError> {
        self.alloc_endpoint(ep_type, ep_addr, max_packet_size, interval_ms, Direction::Out)
    }

    fn alloc_endpoint_in(
        &mut self,
        ep_type: EndpointType,
        ep_addr: Option<EndpointAddress>,
        max_packet_size: u16,
        interval_ms: u8,
    ) -> Result<Self::EndpointIn, EndpointAllocError> {
        self.alloc_endpoint(ep_type, ep_addr, max_packet_size, interval_ms, Direction::In)
    }

    fn start(mut self, control_max_packet_size: u16) -> (Self::Bus, Self::ControlPipe) {
        let d = T::dregs();

        let ep0_buf = self.allocator.alloc_endpoint(control_max_packet_size).unwrap();
        d.ep0_dma().write_value(ep0_buf.addr() as u32);
        d.ep_max_len(0).write(|w| w.set_len(control_max_packet_size));
        d.ep_rx_ctrl(0).write(|w| w.set_mask_uep_r_res(EpRxResponse::NAK));
        d.ep_tx_ctrl(0).write(|w| w.set_mask_uep_t_res(EpTxResponse::NAK));

        let ep0 = Endpoint::new(
            EndpointInfo {
                // EP0 is the control pipe and has no direction bit in its index.
                addr: EndpointAddress::from_parts(0, Direction::Out),
                ep_type: EndpointType::Control,
                max_packet_size: EP_MAX_PACKET_SIZE,
                interval_ms: 0,
            },
            ep0_buf,
        );

        critical_section::with(|_| {
            T::Interrupt::unpend();
            unsafe { T::Interrupt::enable() };
        });

        (
            Bus {
                _phantom: PhantomData,
                fake_power_on: false,
            },
            ControlPipe::new(ep0),
        )
    }
}

pub struct Bus<'d, T: Instance> {
    _phantom: PhantomData<&'d mut T>,
    fake_power_on: bool,
}

impl<'d, T: Instance> Bus<'d, T> {
    fn bus_reset(&mut self) {
        let regs = T::regs();
        let d = T::dregs();

        // Reset device address
        regs.dev_ad().write(|v| {
            v.set_addr(0);
        });

        // Reset endpoint state on bus reset
        // EP0 get ACK/NAK so it can recieve setup
        d.ep_rx_ctrl(0).write(|v| v.set_mask_uep_r_res(EpRxResponse::ACK));
        d.ep_tx_ctrl(0).write(|v| v.set_mask_uep_t_res(EpTxResponse::NAK));

        // Mark all other EPs as NAK
        for i in 1..=15 {
            d.ep_tx_ctrl(i).write(|v| v.set_mask_uep_t_res(EpTxResponse::NAK));
            d.ep_rx_ctrl(i).write(|v| v.set_mask_uep_r_res(EpRxResponse::NAK));
        }

        // Disable all endpoints [1, 15]
        d.ep_config().write_value(EpConfig::default());
        d.ep_type().write_value(EpType::default());
        d.ep_buf_mod().write_value(EpBufMod::default());

        critical_section::with(|cs| {
            for i in 0..MAX_NR_EP {
                out_transfer::reset_toggle(i, cs);
                invalidate_endpoint::<T>(i);
            }
            regs.int_fg().write(|w| {
                w.set_transfer(true);
                w.set_setup_act(true);
            });
            regs.int_en().modify(|w| {
                w.set_transfer(true);
                w.set_setup_act(true);
            });
        });
    }
}

impl<'d, T: Instance> embassy_usb_driver::Bus for Bus<'d, T> {
    async fn enable(&mut self) {

        critical_section::with(|_| T::regs().ctrl().modify(|v| v.set_dev_pu_en(true)));

    }

    async fn disable(&mut self) {
        critical_section::with(|_| T::regs().ctrl().modify(|v| v.set_dev_pu_en(false)));
        self.bus_reset();
    }

    async fn poll(&mut self) -> Event {

        // TODO: VBUS detection
        if !self.fake_power_on {
            self.fake_power_on = true;

            return Event::PowerDetected;
        }
        poll_fn(|cx| {
            BUS_WAKER.register(cx.waker());

            let r = T::regs();
            let flag = r.int_fg().read();

            if flag.bus_rst() {
                self.bus_reset();
                r.int_fg().write(|w| w.set_bus_rst(true));
                critical_section::with(|_| {
                    r.int_en().modify(|w| w.set_bus_rst(true));
                });

                Poll::Ready(Event::Reset)
            } else if flag.suspend() {
                let mis_st = r.mis_st().read();
                r.int_fg().write(|w| w.set_suspend(true));
                critical_section::with(|_| {
                    r.int_en().modify(|w| w.set_suspend(true));
                });
                if mis_st.suspend() {

                    Poll::Ready(Event::Suspend)
                } else {

                    Poll::Ready(Event::Resume)
                }
            } else {
                Poll::Pending
            }
        })
        .await
    }

    fn endpoint_set_enabled(&mut self, ep_addr: EndpointAddress, enabled: bool) {
        let index = ep_addr.index();

        critical_section::with(|cs| {
            invalidate_endpoint::<T>(index);
            match ep_addr.direction() {
            Direction::Out => {
                out_transfer::reset_toggle(index, cs);
                T::dregs().ep_config().modify(|v| v.set_r_en(index - 1, enabled));
                T::dregs().ep_rx_ctrl(index).write(|v| {
                    v.set_mask_uep_r_tog(EpTog::DATA0);
                    // Configuration grants access; only a posted read arms DMA.
                    // INT_BUSY does not reliably protect delayed OUT processing:
                    // https://github.com/openwch/ch32v307/issues/114
                    v.set_mask_uep_r_res(EpRxResponse::NAK);
                    v.set_r_tog_auto(false);
                });
            }
            Direction::In => {
                T::dregs().ep_config().modify(|v| v.set_t_en(index - 1, enabled));
                T::dregs().ep_tx_ctrl(index).write(|v| {
                    v.set_mask_uep_t_tog(EpTog::DATA0);
                    v.set_mask_uep_t_res(EpTxResponse::NAK);
                    v.set_t_tog_auto(false);
                });
            }
            }
        });
        EP_WAKERS[ep_addr.index()].wake();
    }

    fn endpoint_set_stalled(&mut self, ep_addr: EndpointAddress, stalled: bool) {
        let index = ep_addr.index();
        critical_section::with(|cs| {
            if !stalled && ep_addr.direction() == Direction::Out && index != 0 {
                // CLEAR_FEATURE does not retire the class/session. Keep the
                // posted buffer and start its next transfer at DATA0.
                out_transfer::reset_toggle(index, cs);
                T::dregs().ep_rx_ctrl(index).modify(|v| {
                    v.set_mask_uep_r_res(EpRxResponse::NAK);
                    v.set_mask_uep_r_tog(EpTog::DATA0);
                });
                let r = T::regs();
                if r.int_fg().read().transfer() && r.int_st().read().endp() as usize == index
                    && r.int_st().read().token() == ch32_metapac::usbhs::vals::UsbToken::OUT {
                    r.int_fg().write(|v| v.set_transfer(true));
                }
                if out_transfer::restart::<T>(index, cs) {
                    completion::clear_out(index);
                    // NAK to NYET flips both response bits and 3 means STALL: go through ACK, one bit at a time.
                    T::dregs().ep_rx_ctrl(index).modify(|v| v.set_mask_uep_r_res(EpRxResponse::ACK));
                    T::dregs().ep_rx_ctrl(index).modify(|v| v.set_mask_uep_r_res(out_response::<T>(index, true, false)));
                }
                EP_WAKERS[index].wake();
                return;
            }
            if !stalled {
                // An interrupted IN reports failure without closing the data
                // session. Retire DMA before returning the buffer.
                in_transfer::note_clear(index, cs);
                invalidate_endpoint::<T>(index);
            }
            match ep_addr.direction() {
                Direction::Out => {
                    T::dregs().ep_rx_ctrl(index).modify(|v| {
                    if !stalled && index != 0 {
                        v.set_mask_uep_r_tog(EpTog::DATA0);
                    }
                    v.set_mask_uep_r_res(if stalled { EpRxResponse::STALL } else { EpRxResponse::NAK });
                });
                },
                Direction::In => T::dregs().ep_tx_ctrl(index).modify(|v| {
                    if !stalled && index != 0 {
                        v.set_mask_uep_t_tog(EpTog::DATA0);
                    }
                    v.set_mask_uep_t_res(if stalled { EpTxResponse::STALL } else { EpTxResponse::NAK });
                }),
            }
        });
    }

    fn endpoint_is_stalled(&mut self, ep_addr: EndpointAddress) -> bool {
        let index = ep_addr.index();
        match ep_addr.direction() {
            Direction::Out => T::dregs().ep_rx_ctrl(index).read().mask_uep_r_res() == EpRxResponse::STALL,
            Direction::In => T::dregs().ep_tx_ctrl(index).read().mask_uep_t_res() == EpTxResponse::STALL,
        }
    }

    async fn remote_wakeup(&mut self) -> Result<(), Unsupported> {
        Err(Unsupported)
    }

}

/// USB endpoint.
trait SealedInstance: crate::peripheral::RccPeripheral {
    fn regs() -> crate::pac::usbhs::Usb;
    fn dregs() -> crate::pac::usbhs::Usbd;
    fn hregs() -> crate::pac::usbhs::Usbh;
}

/// UsbHs peripheral instance
#[allow(private_bounds)]
pub trait Instance: SealedInstance + PeripheralType + 'static {
    /// Regular interrupt for this instance
    type Interrupt: interrupt::typelevel::Interrupt;
    /// Wakeup interrupt for this instance
    type WakeupInterrupt: interrupt::typelevel::Interrupt;
}

foreach_peripheral!(
    (usbhs, $inst:ident) => {
        use crate::peripherals;
        impl SealedInstance for peripherals::$inst {
            fn regs() -> crate::pac::usbhs::Usb {
                crate::pac::$inst
            }

            fn dregs() -> crate::pac::usbhs::Usbd {
                unsafe {
                    crate::pac::usbhs::Usbd::from_ptr(crate::pac::$inst.as_ptr())
                }
            }

            fn hregs() -> crate::pac::usbhs::Usbh {
                unsafe {
                    crate::pac::usbhs::Usbh::from_ptr(crate::pac::$inst.as_ptr())
                }
            }
        }

        impl Instance for peripherals::$inst {
            type Interrupt = crate::_generated::peripheral_interrupts::$inst::GLOBAL;
            type WakeupInterrupt = crate::_generated::peripheral_interrupts::$inst::WAKEUP;
        }
    };
);

pin_trait!(DmPin, Instance);
pin_trait!(DpPin, Instance);



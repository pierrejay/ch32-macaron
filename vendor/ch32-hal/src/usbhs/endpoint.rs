use core::future::poll_fn;
use core::marker::PhantomData;
use core::task::Poll;

use ch32_metapac::usbhs::vals::{EpRxResponse, EpTxResponse};
use embassy_usb_driver::{Direction, EndpointError, EndpointIn, EndpointInfo, EndpointOut, EndpointType};

use super::{EndpointData, Instance, EP_WAKERS};
use crate::usb::{Dir, In, Out};

pub struct Endpoint<'d, T: Instance, D: Dir, const SIZE: usize> {
    _phantom: PhantomData<(&'d mut T, D)>,
    // As allocated, for high speed; at full speed a bulk endpoint carries 64-byte packets.
    info: EndpointInfo,
    full_speed: EndpointInfo,
    pub(crate) data: EndpointData<'d, SIZE>,
}

impl<'d, T: Instance, D: Dir, const SIZE: usize> Endpoint<'d, T, D, SIZE> {
    pub(crate) fn new(info: EndpointInfo, data: EndpointData<'d, SIZE>) -> Self {
        let index = info.addr.index();
        T::dregs().ep_max_len(index).write(|v| v.set_len(info.max_packet_size));
        if info.ep_type != EndpointType::Control {
            match info.addr.direction() {
                Direction::Out => {
                    T::dregs().ep_rx_dma(index - 1).write_value(data.buffer.addr() as u32);
                }
                Direction::In => {
                    T::dregs().ep_tx_dma(index - 1).write_value(data.buffer.addr() as u32);
                }
            }
        }
        let mut full_speed = info;
        if info.ep_type == EndpointType::Bulk {
            full_speed.max_packet_size = info.max_packet_size.min(64);
        }
        Self {
            _phantom: PhantomData,
            info,
            full_speed,
            data,
        }
    }

    /// The endpoint as the current bus speed has it. Until a host gives the device an
    /// address the speed is not known (the register reads full speed): the descriptors are
    /// written then, for high speed.
    fn current(&self) -> &EndpointInfo {
        if self.info.ep_type == EndpointType::Bulk
            && T::regs().dev_ad().read().addr() != 0
            && !super::high_speed::<T>()
        {
            &self.full_speed
        } else {
            &self.info
        }
    }

    async fn wait_enabled_internal(&mut self) {
        poll_fn(|ctx| {
            EP_WAKERS[self.info.addr.index() as usize].register(ctx.waker());
            if self.is_enabled() && !self.is_stalled() && !T::regs().int_fg().read().bus_rst() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    }

    fn is_enabled(&self) -> bool {
        match self.info.addr.direction() {
            Direction::Out => T::dregs().ep_config().read().r_en(self.info.addr.index() - 1),
            Direction::In => T::dregs().ep_config().read().t_en(self.info.addr.index() - 1),
        }
    }

    fn is_stalled(&self) -> bool {
        let index = self.info.addr.index();
        match self.info.addr.direction() {
            Direction::Out => {
                let value=T::dregs().ep_rx_ctrl(index).read();
                value.mask_uep_r_res() == EpRxResponse::STALL
            },
            Direction::In => T::dregs().ep_tx_ctrl(index).read().mask_uep_t_res() == EpTxResponse::STALL,
        }
    }

    pub(crate) async fn data_out(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let index = self.info.addr.index();
        let epoch = super::endpoint_epoch(index);
        let mut transfer = TransferGuard::<T>::new(index, Direction::Out, epoch);
        let result = poll_fn(|ctx| {
            EP_WAKERS[index].register(ctx.waker());
            let completed = critical_section::with(|cs| {
                if T::regs().int_fg().read().bus_rst()
                    || (index == 0 && super::control::control_interrupted::<T>())
                    || (index != 0 && (!self.is_enabled()
                        || super::endpoint_epoch(index) != epoch))
                {
                    Err(EndpointError::Disabled)
                } else if self.is_stalled() { Ok(None) }
                else { Ok(super::completion::take_out(index, cs)) }
            });
            match completed {
                Ok(Some(len)) if len <= buf.len() => {
                    // NAK keeps this DMA buffer stable until the next posted
                    // read. Copy outside the critical section: other USB
                    // endpoints must not wait for a whole 512-byte copy.
                    self.data.buffer.read_volatile(&mut buf[..len]);
                    Poll::Ready(Ok(len))
                }
                Ok(Some(_)) => Poll::Ready(Err(EndpointError::BufferOverflow)),
                Ok(None) => Poll::Pending,
                Err(e) => Poll::Ready(Err(e)),
            }
        }).await;
        transfer.finished = true;
        result
    }

    pub(crate) fn data_in_write_buffer(&mut self, data: &[u8]) -> Result<(), EndpointError> {
        let d = T::dregs();
        let index = self.info.addr.index();

        if data.len() > self.data.max_packet_size as usize {
            return Err(EndpointError::BufferOverflow);
        }

        self.data.buffer.write_volatile(data);

        d.ep_t_len(index).write(|v| v.set_len(data.len() as u16));
        Ok(())
    }

    pub(crate) async fn data_in_transfer(&mut self) -> Result<(), EndpointError> {
        let index = self.info.addr.index();
        let epoch = super::endpoint_epoch(index);
        let mut transfer = TransferGuard::<T>::new(index, Direction::In, epoch);
        let result = poll_fn(|ctx| {
            EP_WAKERS[index].register(ctx.waker());
            critical_section::with(|cs| {
                if T::regs().int_fg().read().bus_rst()
                    || (index == 0 && super::control::control_interrupted::<T>())
                    || (index != 0 && (!self.is_enabled()
                        || super::endpoint_epoch(index) != epoch))
                {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                if self.is_stalled() { return Poll::Pending; }
                if super::completion::take_in(index, cs) { Poll::Ready(Ok(())) }
                else { Poll::Pending }
            })
        }).await;
        transfer.finished = true;
        result
    }
}

// Retire DMA ownership before a cancelled future can return its buffer.
struct TransferGuard<T: Instance> {
    index: usize,
    direction: Direction,
    epoch: u32,
    finished: bool,
    _phantom: PhantomData<T>,
}
impl<T: Instance> TransferGuard<T> {
    fn new(index: usize, direction: Direction, epoch: u32) -> Self {
        Self { index, direction, epoch, finished: false, _phantom: PhantomData }
    }
}
impl<T: Instance> Drop for TransferGuard<T> {
    fn drop(&mut self) {
        if self.finished { return; }
        critical_section::with(|cs| {
            if super::endpoint_epoch(self.index) != self.epoch { return; }
            // Retire before draining: an accepted late packet must advance its
            // toggle once, but must never rearm the cancelled transfer.
            // Open question (review of 14/11, not reproduced): a packet accepted at the very
            // moment of the cancel, with the transfer already retired, may leave the software
            // toggle behind, and the next packet would look like a repeat. The console's read
            // is the one cancelled (at a DTR change). Check on the bench before changing this.
            match self.direction {
                Direction::Out => super::out_transfer::cancel(self.index, cs),
                Direction::In => super::in_transfer::cancel::<T>(self.index, cs),
            }
            match self.direction {
                Direction::Out => {
                    T::dregs().ep_rx_ctrl(self.index).modify(|v| v.set_mask_uep_r_res(EpRxResponse::NAK));
                },
                Direction::In => T::dregs().ep_tx_ctrl(self.index).modify(|v| v.set_mask_uep_t_res(EpTxResponse::NAK)),
            }
            let r = T::regs();
            if r.int_fg().read().transfer() && r.int_st().read().endp() as usize == self.index {
                super::completion::capture::<T>();
            }
            super::invalidate_endpoint::<T>(self.index);
        });
    }
}

impl<'d, T: Instance, D: Dir, const SIZE: usize> embassy_usb_driver::Endpoint for Endpoint<'d, T, D, SIZE> {
    fn info(&self) -> &EndpointInfo {
        self.current()
    }

    async fn wait_enabled(&mut self) {
        self.wait_enabled_internal().await
    }
}

impl<'d, T: Instance, const SIZE: usize> Endpoint<'d, T, Out, SIZE> {
    /// Register the NCM receiver's existing permanent, aligned NTB storage.
    /// # Safety
    /// The buffer must remain at this address for the entire controller lifetime,
    /// and only this endpoint's read_transfer may access it while DMA is armed.
    /// Register before enabling the endpoint. There is one such NCM owner.
    pub unsafe fn set_transfer_buffer(&mut self, buffer: *mut u8, capacity: usize) {
        assert!(!self.is_enabled() && self.info.ep_type == EndpointType::Bulk);
        assert!(self.info.max_packet_size == 512 && capacity >= 512 && capacity % 512 == 0);
        assert!(!buffer.is_null() && buffer.addr() % 4 == 0 && self.info.addr.index() != 0);
        critical_section::with(|cs| super::out_transfer::register(self.info.addr.index(), buffer.addr(), capacity, cs));
    }

    /// Opt in this allocated bulk512 OUT endpoint to the HS NYET workaround.
    /// Configure before enabling the bus; EP0, other classes and FS stay ACK.
    pub fn set_high_speed_nyet(&mut self) -> Result<(), embassy_usb_driver::Unsupported> {
        let index = self.info.addr.index();
        if !super::out_response::configurable(index, self.info.ep_type == EndpointType::Bulk,
            self.info.max_packet_size, self.is_enabled()) {
            return Err(embassy_usb_driver::Unsupported);
        }
        critical_section::with(|_| {
            let mask=super::OUT_NYET.load(core::sync::atomic::Ordering::Relaxed);
            super::OUT_NYET.store(mask | (1<<index), core::sync::atomic::Ordering::Release);
        });
        Ok(())
    }
}

impl<'d, T: Instance, const SIZE: usize> EndpointOut for Endpoint<'d, T, Out, SIZE> {
    async fn read_transfer(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        let index = self.info.addr.index();
        if !critical_section::with(|cs| super::out_transfer::matches(index, buf.as_mut_ptr().addr(), buf.len(), cs)) {
            // Other classes retain the driver's packet API and permanent buffer.
            let mut length = 0;
            while length < buf.len() {
                let n = self.read(&mut buf[length..]).await?;
                length += n;
                if n < self.current().max_packet_size as usize { break; }
            }
            return Ok(length);
        }
        if self.is_enabled() && self.is_stalled() { self.wait_enabled_internal().await; }
        let epoch = super::endpoint_epoch(index);
        let mut transfer = TransferGuard::<T>::new(index, Direction::Out, epoch);
        critical_section::with(|cs| {
            if !self.is_enabled() || self.is_stalled() || T::regs().int_fg().read().bus_rst() {
                return Err(EndpointError::Disabled);
            }
            super::out_transfer::begin::<T>(index, epoch, self.current().max_packet_size as usize, cs);
            // NAK to NYET flips both response bits and 3 means STALL: go through ACK, one bit at a time.
            T::dregs().ep_rx_ctrl(index).modify(|v| v.set_mask_uep_r_res(EpRxResponse::ACK));
            T::dregs().ep_rx_ctrl(index).modify(|v| v.set_mask_uep_r_res(super::out_response::<T>(index, true, false)));
            Ok(())
        })?;
        let result = poll_fn(|cx| {
            EP_WAKERS[index].register(cx.waker());
            critical_section::with(|cs| {
                if T::regs().int_fg().read().bus_rst() || !self.is_enabled()
                    || super::endpoint_epoch(index) != epoch {
                    return Poll::Ready(Err(EndpointError::Disabled));
                }
                if self.is_stalled() { return Poll::Pending; }
                match super::completion::take_out(index, cs) {
                    Some(n) if n <= buf.len() => {
                        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
                        Poll::Ready(Ok(n))
                    }
                    Some(_) => Poll::Ready(Err(EndpointError::BufferOverflow)),
                    None => Poll::Pending,
                }
            })
        }).await;
        // On errors the guard still retires the descriptor and any latched IRQ.
        transfer.finished = result.is_ok();
        result
    }

    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, EndpointError> {
        if !self.is_enabled() || self.is_stalled() || T::regs().int_fg().read().bus_rst() {
            error!("read from disabled ep {}", self.info.addr.index());
            return Err(EndpointError::Disabled);
        }

        let d = T::dregs();
        let index = self.info.addr.index();

        // The buffer must be at least as large as the endpoint's max_packet_size
        // to avoid potential buffer overflow when receiving data
        if buf.len() < self.data.max_packet_size as usize {
            return Err(EndpointError::BufferOverflow);
        }

        // Open question (review of 14/11, not reproduced): the transfer path installs the next
        // packet ID while NAKing and arms the response afterwards; this one-packet read arms the
        // response in one write. Whether the controller can take a packet with the old ID in
        // between is unchecked.
        critical_section::with(|cs| {
            super::out_transfer::cancel(index, cs);
            super::out_transfer::packet_posted(index, cs);
            d.ep_rx_dma(index - 1).write_value(self.data.buffer.addr() as u32);
            d.ep_max_len(index).write(|v| v.set_len(self.data.max_packet_size));
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            d.ep_rx_ctrl(index).modify(|v| {
                v.set_mask_uep_r_res(super::out_response::<T>(index, true, false));
            });
        });

        self.data_out(buf).await
    }
}

impl<'d, T: Instance, const SIZE: usize> Endpoint<'d, T, In, SIZE> {
    /// Consume the last whole-transfer cancellation caused by CLEAR_HALT.
    /// This is an endpoint recovery, not a bus/session failure.
    pub fn take_clear_halt(&mut self) -> bool {
        critical_section::with(|cs| super::in_transfer::take_clear(self.info.addr.index(), cs))
    }
    /// Send a whole bulk transfer, rearming packets in the ISR.
    /// The future owns and pins the storage: cancellation retires DMA before
    /// dropping it, and forgetting the future cannot return it to its producer.
    /// The data must be four-byte aligned and remain unchanged through AsRef.
    pub async fn write_transfer<B: AsRef<[u8]> + 'static>(&mut self, buffer: B, zlp: bool) -> Result<(), EndpointError> {
        let buffer = core::pin::pin!(buffer);
        let bytes = buffer.as_ref().get_ref().as_ref();
        let index = self.info.addr.index();
        let packet_size = self.current().max_packet_size as usize;
        if index == 0 || self.info.ep_type != EndpointType::Bulk || bytes.as_ptr().addr() % 4 != 0
            || (zlp && (bytes.is_empty() || bytes.len() % packet_size != 0)) {
            return Err(EndpointError::BufferOverflow);
        }
        if self.is_enabled() && self.is_stalled() { self.wait_enabled_internal().await; }
        let epoch = super::endpoint_epoch(index);
        let mut transfer = TransferGuard::<T>::new(index, Direction::In, epoch);
        critical_section::with(|cs| {
            if !self.is_enabled() || self.is_stalled() || T::regs().int_fg().read().bus_rst() {
                return Err(EndpointError::Disabled);
            }
            if !super::in_transfer::begin::<T>(index, bytes.as_ptr().addr(), bytes.len(), packet_size,
                zlp, self.data.buffer.addr() as u32, cs) {
                return Err(EndpointError::Disabled);
            }
            Ok(())
        })?;
        let result = self.data_in_transfer().await;
        transfer.finished = result.is_ok();
        result
    }
}

impl<'d, T: Instance, const SIZE: usize> EndpointIn for Endpoint<'d, T, In, SIZE> {
    async fn write(&mut self, buf: &[u8]) -> Result<(), EndpointError> {
        if !self.is_enabled() || self.is_stalled() || T::regs().int_fg().read().bus_rst() {
            error!("write to disabled ep {}", self.info.addr.index());
            return Err(EndpointError::Disabled);
        }

        let d = T::dregs();
        let index = self.info.addr.index();

        self.data_in_write_buffer(buf)?;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

        d.ep_tx_ctrl(index).modify(|v| {
            v.set_mask_uep_t_res(EpTxResponse::ACK);
        });

        self.data_in_transfer().await
    }
}

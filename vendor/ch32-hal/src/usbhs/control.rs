use core::future::poll_fn;
use core::marker::PhantomData;
use core::task::Poll;

use ch32_metapac::usbhs::vals::{EpRxResponse, EpTog, EpTxResponse};
use embassy_usb_driver::EndpointError;

use super::endpoint::Endpoint;
use super::{Instance, EP_WAKERS};
use crate::usb::InOut;

pub struct ControlPipe<'d, T: Instance, const SIZE: usize> {
    _phantom: PhantomData<&'d mut T>,
    ep0: Endpoint<'d, T, InOut, SIZE>,
}

// The driver contract permits the host to replace a request at any stage.
// Leave these flags/data intact for setup() or Bus::poll(), which own them.
pub(super) fn control_interrupted<T: Instance>() -> bool {
    let flag = T::regs().int_fg().read();
    flag.setup_act() || flag.bus_rst()
}

impl<'d, T: Instance, const SIZE: usize> ControlPipe<'d, T, SIZE> {
    pub(crate) fn new(ep0: Endpoint<'d, T, InOut, SIZE>) -> Self {
        Self {
            _phantom: PhantomData,
            ep0,
        }
    }
    async fn accept_status(&mut self) -> Result<(), EndpointError> {
        if control_interrupted::<T>() { return Err(EndpointError::Disabled); }

        let d = T::dregs();

        d.ep_t_len(0).write(|w| w.set_len(0));
        d.ep_tx_ctrl(0).modify(|w| {
            // status stage starts with DATA1
            w.set_mask_uep_t_tog(EpTog::DATA1);
            w.set_mask_uep_t_res(EpTxResponse::ACK);
        });

        self.ep0.data_in_transfer().await
    }

}

impl<'d, T: Instance, const SIZE: usize> embassy_usb_driver::ControlPipe for ControlPipe<'d, T, SIZE> {
    fn max_packet_size(&self) -> usize {
        use embassy_usb_driver::Endpoint;

        self.ep0.info().max_packet_size as usize
    }

    async fn setup(&mut self) -> [u8; 8] {

        poll_fn(|ctx| {
            EP_WAKERS[0].register(ctx.waker());
            let r = T::regs();
            let d = T::dregs();

            let flag = r.int_fg().read();

            if flag.setup_act() {
                d.ep_rx_ctrl(0).write(|w| w.set_mask_uep_r_res(EpRxResponse::NAK));
                d.ep_tx_ctrl(0).write(|w| w.set_mask_uep_t_res(EpTxResponse::NAK));

                let mut data: [u8; 8] = [0; 8];
                self.ep0.data.buffer.read_volatile(&mut data[..]);
                super::completion::clear(0);
                // ISR already retired EP0's replaced completion and retained
                // any co-latched nonzero completion. Only acknowledge SETUP:
                // TRANSFER may now belong to a newly completed other endpoint.
                r.int_fg().write(|w| w.set_setup_act(true));
                critical_section::with(|_| {
                    r.int_en().modify(|w| {
                        w.set_setup_act(true);
                        w.set_transfer(true);
                    });
                });

                Poll::Ready(data)
            } else {
                Poll::Pending
            }
        })
        .await
    }

    async fn data_out(&mut self, buf: &mut [u8], first: bool, _last: bool) -> Result<usize, EndpointError> {
        if control_interrupted::<T>() { return Err(EndpointError::Disabled); }

        let d = T::dregs();

        if buf.len() > self.ep0.data.max_packet_size as usize {
            return Err(EndpointError::BufferOverflow);
        }

        if first {
            d.ep_rx_ctrl(0).write(|v| {
                v.set_mask_uep_r_tog(EpTog::DATA1);
                v.set_mask_uep_r_res(EpRxResponse::ACK);
            })
        } else {
            d.ep_rx_ctrl(0).modify(|v| {
                v.set_mask_uep_r_res(EpRxResponse::ACK);
            })
        }

        self.ep0.data_out(buf).await
    }

    async fn data_in(&mut self, data: &[u8], first: bool, last: bool) -> Result<(), EndpointError> {
        if control_interrupted::<T>() { return Err(EndpointError::Disabled); }

        let d = T::dregs();
        self.ep0.data_in_write_buffer(data)?;

        if first {
            d.ep_tx_ctrl(0).write(|v| {
                v.set_mask_uep_t_res(EpTxResponse::ACK);
                v.set_mask_uep_t_tog(EpTog::DATA1);
            })
        } else {
            d.ep_tx_ctrl(0).modify(|v| {
                v.set_mask_uep_t_res(EpTxResponse::ACK);
            });
        }

        self.ep0.data_in_transfer().await?;

        if last {
            if control_interrupted::<T>() { return Err(EndpointError::Disabled); }

            // status stage = recieve, DATA1, ack
            d.ep_rx_ctrl(0).write(|w| {
                w.set_mask_uep_r_tog(EpTog::DATA1);
                w.set_mask_uep_r_res(EpRxResponse::ACK);
            });
            // Status OUT is an ordinary zero-length completion retained by ISR.
            self.ep0.data_out(&mut []).await?;
        }

        Ok(())
    }

    async fn accept(&mut self) {
        // An aborted status has no result in this trait; return to setup().
        let _ = self.accept_status().await;
    }

    async fn reject(&mut self) {
        if control_interrupted::<T>() { return; }

        let d = T::dregs();

        d.ep_tx_ctrl(0).modify(|v| {
            v.set_mask_uep_t_res(EpTxResponse::STALL);
        });
        d.ep_rx_ctrl(0).modify(|v| {
            v.set_mask_uep_r_res(EpRxResponse::STALL);
        });
    }

    async fn accept_set_address(&mut self, addr: u8) {
        let r = T::regs();
        trace!("accepting address: {}", addr);
        if self.accept_status().await.is_ok() {
            r.dev_ad().write(|w| w.set_addr(addr));
        }
    }
}

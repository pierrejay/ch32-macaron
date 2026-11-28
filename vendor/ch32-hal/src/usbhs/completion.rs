//! One completion slot per endpoint/direction; no DMA ownership moves here.
//! ISR rearms whole transfers; only their final packet publishes after NAK.
//! Bus invalidation and task consumption are serialized against the ISR.
use core::sync::atomic::{AtomicU32, Ordering};

static OUT: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];
static IN: [AtomicU32; 16] = [const { AtomicU32::new(0) }; 16];

pub(super) fn clear_out(index: usize) { OUT[index].store(0, Ordering::Release); }
pub(super) fn clear(index: usize) {
    OUT[index].store(0, Ordering::Release);
    IN[index].store(0, Ordering::Release);
}
pub(super) fn publish_out(index: usize, length: usize) {
    // Zero-length packets also need a nonzero completion marker.
    OUT[index].store(length as u32 + 1, Ordering::Release);
}
pub(super) fn publish_in(index: usize) {
    IN[index].store(1, Ordering::Release);
}
pub(super) fn take_out(index: usize, _cs: critical_section::CriticalSection<'_>) -> Option<usize> {
    // The target has atomic loads/stores, but no atomic read-modify-write.
    // The token proves that ISR publication cannot interleave this consumption.
    let value = OUT[index].load(Ordering::Acquire);
    OUT[index].store(0, Ordering::Release);
    value.checked_sub(1).map(|n| n as usize)
}
pub(super) fn take_in(index: usize, _cs: critical_section::CriticalSection<'_>) -> bool {
    let value = IN[index].load(Ordering::Acquire);
    IN[index].store(0, Ordering::Release);
    value != 0
}

// Also used when cancellation drains a completed transfer before invalidating
// its epoch: accepted data advances the toggle exactly once even if discarded.
pub(super) fn capture<T: super::Instance>() {
    use ch32_metapac::usbhs::vals::{EpRxResponse, EpTog, EpTxResponse, UsbToken};
    let r = T::regs();
    let flags = r.int_fg().read();
    let status = r.int_st().read();
    let length = r.rx_len().read() as usize;
    let index = status.endp() as usize;
    if !flags.bus_rst() && !(flags.setup_act() && index == 0) {
        match status.token() {
            UsbToken::OUT => {
                if index == 0 || status.tog_ok() {
                    let transfer = critical_section::with(|cs| super::out_transfer::accepted::<T>(index, length, cs));
                    let (done, total) = transfer.unwrap_or((true, length));
                    T::dregs().ep_rx_ctrl(index).modify(|v| {
                        v.set_mask_uep_r_res(if done { EpRxResponse::NAK }
                            else { super::out_response::<T>(index, true, false) });
                        if transfer.is_none() {
                            v.set_mask_uep_r_tog(if v.mask_uep_r_tog() == EpTog::DATA0 {
                                EpTog::DATA1
                            } else { EpTog::DATA0 });
                        }
                    });
                    if done {
                        critical_section::with(|cs| super::out_transfer::packet_finished(index, cs));
                        publish_out(index, total);
                        super::EP_WAKERS[index].wake();
                    }
                }
                // A rejected toggle neither toggles nor publishes; retain the posted buffer.
            }
            UsbToken::IN => {
                T::dregs().ep_tx_ctrl(index).modify(|v| {
                    v.set_mask_uep_t_res(EpTxResponse::NAK);
                    v.set_mask_uep_t_tog(if v.mask_uep_t_tog() == EpTog::DATA0 {
                        EpTog::DATA1
                    } else { EpTog::DATA0 });
                });
                let done = critical_section::with(|cs| super::in_transfer::accepted::<T>(index, cs)).unwrap_or(true);
                if done {
                    publish_in(index);
                    super::EP_WAKERS[index].wake();
                }
            }
            // These tokens do not complete an endpoint transfer. In particular,
            // a SETUP token without SETUP_ACT cannot supply a control request.
            UsbToken::SETUP => super::diagnostics::unexpected_setup(),
            UsbToken::SOF => super::diagnostics::unexpected_sof(),
        }
    }
    // Release the global slot before any endpoint's consumer task runs.
    r.int_fg().write(|v| v.set_transfer(true));
}

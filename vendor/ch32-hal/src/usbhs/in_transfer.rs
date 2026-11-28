//! One whole bulk IN transfer, owned by the sending future until DMA retires.
//! The ISR advances the address; intermediate packets never wake the sender.
use core::cell::RefCell;
use critical_section::{CriticalSection, Mutex};
use ch32_metapac::usbhs::vals::EpTxResponse;

struct Transfer {
    index: usize,
    buffer: usize,
    length: usize,
    queued: usize,
    packet_size: usize,
    restore: u32,
    epoch: u32,
    zlp: bool,
    active: bool,
    cleared: bool,
}
static TRANSFER: Mutex<RefCell<Transfer>> = Mutex::new(RefCell::new(Transfer {
    index: 0, buffer: 0, length: 0, queued: 0, packet_size: 0,
    restore: 0, epoch: 0, zlp: false, active: false, cleared: false,
}));

fn queue<T: super::Instance>(t: &mut Transfer) {
    let length = (t.length - t.queued).min(t.packet_size);
    // A ZLP must retain a valid DMA address, even at the end of the buffer.
    let address = t.buffer + if length == 0 { 0 } else { t.queued };
    T::dregs().ep_tx_dma(t.index - 1).write_value(address as u32);
    T::dregs().ep_t_len(t.index).write(|v| v.set_len(length as u16));
    t.queued += length;
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    T::dregs().ep_tx_ctrl(t.index).modify(|v| v.set_mask_uep_t_res(EpTxResponse::ACK));
}

pub(super) fn begin<T: super::Instance>(index: usize, buffer: usize, length: usize,
    packet_size: usize, zlp: bool, restore: u32, cs: CriticalSection<'_>) -> bool {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.active { return false; }
    *t = Transfer { index, buffer, length, queued: 0, packet_size, restore,
        epoch: super::endpoint_epoch(index), zlp, active: true, cleared: false };
    queue::<T>(&mut t);
    true
}

pub(super) fn cancel<T: super::Instance>(index: usize, cs: CriticalSection<'_>) {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.active && t.index == index {
        T::dregs().ep_tx_ctrl(index).modify(|v| v.set_mask_uep_t_res(EpTxResponse::NAK));
        t.active = false;
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        T::dregs().ep_tx_dma(index - 1).write_value(t.restore);
    }
}

// The caller has already consumed this packet's toggle and placed NAK.
// None is an ordinary endpoint; false means a packet was rearmed in the ISR.
pub(super) fn accepted<T: super::Instance>(index: usize, cs: CriticalSection<'_>) -> Option<bool> {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if !t.active || t.index != index || t.epoch != super::endpoint_epoch(index) { return None; }
    if t.queued < t.length {
        queue::<T>(&mut t);
        return Some(false);
    }
    if t.zlp {
        t.zlp = false;
        queue::<T>(&mut t);
        return Some(false);
    }
    t.active = false;
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    T::dregs().ep_tx_dma(index - 1).write_value(t.restore);
    Some(true)
}

pub(super) fn note_clear(index: usize, cs: CriticalSection<'_>) {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.index == index { t.cleared = true; }
}
pub(super) fn take_clear(index: usize, cs: CriticalSection<'_>) -> bool {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.index != index { return false; }
    core::mem::take(&mut t.cleared)
}

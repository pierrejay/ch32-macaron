//! One opt-in, permanently allocated NCM transfer buffer. No borrowed caller
//! storage may be registered: cancellation and forgotten futures cannot free DMA.
use core::cell::RefCell;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
static PACKET_POSTED: AtomicU32 = AtomicU32::new(0);
use critical_section::{CriticalSection, Mutex};

struct Transfer {
    index: usize,
    buffer: usize,
    capacity: usize,
    offset: usize,
    epoch: u32,
    active: bool,
    next_data1: bool,
    // 512 at high speed, 64 at full speed: a shorter packet ends the transfer.
    mps: usize,
}
static TRANSFER: Mutex<RefCell<Transfer>> = Mutex::new(RefCell::new(Transfer {
    index: 0, buffer: 0, capacity: 0, offset: 0, epoch: 0, active: false, next_data1: false,
    mps: 512,
}));

pub(super) fn register(index: usize, buffer: usize, capacity: usize, cs: CriticalSection<'_>) {
    *TRANSFER.borrow(cs).borrow_mut() = Transfer {
        index, buffer, capacity, offset: 0, epoch: 0, active: false, next_data1: false, mps: 512,
    };
}
pub(super) fn matches(index: usize, buffer: usize, capacity: usize, cs: CriticalSection<'_>) -> bool {
    let t = TRANSFER.borrow(cs).borrow();
    t.index == index && t.buffer == buffer && t.capacity == capacity
}
pub(super) fn packet_posted(index: usize, _cs: CriticalSection<'_>) {
    PACKET_POSTED.store(PACKET_POSTED.load(Relaxed) | (1 << index), Relaxed);
}
pub(super) fn packet_finished(index: usize, _cs: CriticalSection<'_>) {
    PACKET_POSTED.store(PACKET_POSTED.load(Relaxed) & !(1 << index), Relaxed);
}
pub(super) fn cancel(index: usize, cs: CriticalSection<'_>) {
    packet_finished(index, cs);
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.index == index { t.active = false; }
}
fn queue<T: super::Instance>(t: &Transfer, mps: usize) {
    T::dregs().ep_rx_dma(t.index - 1).write_value((t.buffer + t.offset) as u32);
    T::dregs().ep_max_len(t.index).write(|v| v.set_len((t.capacity - t.offset).min(mps) as u16));
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    // Keep the completed PID while NAKing; install the next one only at arm.
    T::dregs().ep_rx_ctrl(t.index).modify(|v| v.set_mask_uep_r_tog(
        if t.next_data1 { super::EpTog::DATA1 } else { super::EpTog::DATA0 }));
}
pub(super) fn begin<T: super::Instance>(index: usize, epoch: u32, mps: usize, cs: CriticalSection<'_>) {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    assert_eq!(t.index, index);
    t.offset = 0;
    t.epoch = epoch;
    t.active = true;
    t.mps = mps;
    queue::<T>(&t, mps);
}
// ISR or cancellation drainage, always serialized against the task. None means
// ordinary packet endpoint; Some(false, _) means continue without publication.
pub(super) fn accepted<T: super::Instance>(index: usize, length: usize, cs: CriticalSection<'_>) -> Option<(bool, usize)> {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if !t.active || t.index != index || t.epoch != super::endpoint_epoch(index) { return None; }
    t.next_data1 = !t.next_data1;
    let mps = t.mps;
    let remaining = t.capacity - t.offset;
    if length > remaining.min(mps) {
        t.active = false;
        return Some((true, t.capacity + 1)); // bounded overflow completion
    }
    t.offset += length;
    let done = length < mps || t.offset == t.capacity;
    if done { t.active = false; } else { queue::<T>(&t, mps); }
    Some((done, t.offset))
}

pub(super) fn reset_toggle(index: usize, cs: CriticalSection<'_>) {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.index == index {
        t.next_data1 = false;
    }
}


// CLEAR_HALT discards only an unfinished NTB prefix, retaining its DMA owner.
pub(super) fn restart<T: super::Instance>(index: usize, cs: CriticalSection<'_>) -> bool {
    let mut t = TRANSFER.borrow(cs).borrow_mut();
    if t.index == index && t.active && t.epoch == super::endpoint_epoch(index) {
        t.offset = 0;
        queue::<T>(&t, t.mps);
        return true;
    }
    PACKET_POSTED.load(Relaxed) & (1 << index) != 0
}


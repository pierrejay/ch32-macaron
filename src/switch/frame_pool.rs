//! Thirty immobile slots: six physical RX, twenty-four USB TX. One executor;
//! IRQs and DMA never borrow its storage. A lease is the sole payload owner.
use core::{
    cell::{Cell, UnsafeCell},
    mem::MaybeUninit,
};
pub(crate) const SLOTS: usize = 6;
// Both egress queues full plus the frame the T1S owner is sending (checked in slot_port).
pub(crate) const TX_SLOTS: usize = 24;
const TOTAL: usize = SLOTS + TX_SLOTS;
pub(crate) const CAPACITY: usize = crate::frame::MAX_FRAME + 4;
#[repr(C, align(4))]
struct Slot {
    bytes: UnsafeCell<[MaybeUninit<u8>; CAPACITY]>,
    generation: Cell<u32>,
    used: Cell<bool>,
}
const _: () = assert!(core::mem::size_of::<Slot>() == 1532);
pub(crate) trait NotifyFree {
    fn notify(&self);
}
pub(crate) struct Pool {
    notify: Cell<Option<&'static dyn NotifyFree>>,
    slots: [Slot; TOTAL],
    #[cfg(test)]
    copied: Cell<usize>,
    #[cfg(test)]
    append_calls: Cell<usize>,
}
impl Pool {
    pub const fn new() -> Self {
        Self {
            notify: Cell::new(None),
            slots: [const {
                Slot {
                    bytes: UnsafeCell::new([MaybeUninit::uninit(); CAPACITY]),
                    generation: Cell::new(0),
                    used: Cell::new(false),
                }
            }; TOTAL],
            #[cfg(test)]
            copied: Cell::new(0),
            #[cfg(test)]
            append_calls: Cell::new(0),
        }
    }
    pub fn install_notifier(&self, notify: &'static dyn NotifyFree) {
        assert!(self.notify.get().is_none());
        self.notify.set(Some(notify));
    }
    pub fn allocate(&'static self) -> Option<Lease> {
        self.allocate_range(0..SLOTS)
    }
    pub fn allocate_tx(&'static self) -> Option<Lease> {
        self.allocate_range(SLOTS..TOTAL)
    }
    fn allocate_range(&'static self, range: core::ops::Range<usize>) -> Option<Lease> {
        for index in range {
            let slot = &self.slots[index];
            if slot.used.get() {
                continue;
            }
            // A lease is its slot's only owner, so a wrapped generation cannot
            // meet a live lease. Retiring the slot instead would lose it for good.
            let generation = slot.generation.get().wrapping_add(1);
            slot.generation.set(generation);
            slot.used.set(true);
            return Some(Lease {
                pool: self,
                generation,
                index: index as u16,
                len: 0,
            });
        }
        None
    }
    fn valid(&self, index: u16, generation: u32) -> bool {
        self.slots
            .get(usize::from(index))
            .is_some_and(|s| s.used.get() && s.generation.get() == generation)
    }
    #[cfg(test)]
    pub fn in_use(&self) -> usize {
        self.slots.iter().filter(|s| s.used.get()).count()
    }
    #[cfg(test)]
    pub fn append_calls(&self) -> usize {
        self.append_calls.get()
    }
    #[cfg(test)]
    pub fn copied(&self) -> usize {
        self.copied.get()
    }
}
// A `static mut`, since Pool is !Sync; Pool and Lease stay !Sync and !Send.
#[cfg(not(test))]
pub(crate) const fn init() -> &'static Pool {
    static mut POOL: Pool = Pool::new();
    // SAFETY: shared only by this thread executor, never ISR or DMA. Leases
    // select disjoint UnsafeCells; no mutable reference to the entire pool.
    unsafe { &*core::ptr::addr_of!(POOL) }
}
#[cfg(test)]
pub(crate) fn test_pool() -> &'static Pool {
    Box::leak(Box::new(Pool::new()))
}

#[repr(C)]
pub(crate) struct Lease {
    pool: &'static Pool,
    generation: u32,
    index: u16,
    len: u16,
}
impl Lease {
    pub fn data(&self) -> &[u8] {
        assert!(self.pool.valid(self.index, self.generation));
        // Only append initializes bytes; truncate cannot extend this prefix.
        // Each occupied slot has one non-Clone lease. Other leases access
        // disjoint UnsafeCells, never an encompassing mutable pool borrow.
        let slot = &self.pool.slots[usize::from(self.index)];
        unsafe { core::slice::from_raw_parts(slot.bytes.get().cast::<u8>(), usize::from(self.len)) }
    }
    pub fn append(&mut self, bytes: &[u8]) -> bool {
        #[cfg(test)]
        self.pool.append_calls.set(self.pool.append_calls.get() + 1);
        assert!(self.pool.valid(self.index, self.generation));
        let start = usize::from(self.len);
        let n = bytes.len().min(CAPACITY - start);
        let slot = &self.pool.slots[usize::from(self.index)];
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                slot.bytes.get().cast::<u8>().add(start),
                n,
            );
        }
        self.len += n as u16;
        #[cfg(test)]
        self.pool.copied.set(self.pool.copied.get() + n);
        n == bytes.len()
    }
    #[cfg(any(test, feature = "t1s"))]
    pub fn truncate(&mut self, length: usize) {
        assert!(length <= usize::from(self.len));
        self.len = length as u16;
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        assert!(self.pool.valid(self.index, self.generation));
        self.pool.slots[usize::from(self.index)].used.set(false);
        if usize::from(self.index) >= SLOTS
            && let Some(notify) = self.pool.notify.get()
        {
            notify.notify();
        }
    }
}
#[cfg(test)]
impl core::fmt::Debug for Lease {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        self.data().fmt(f)
    }
}
#[cfg(test)]
impl PartialEq<crate::frame::Frame> for Lease {
    fn eq(&self, other: &crate::frame::Frame) -> bool {
        self.data() == other.data()
    }
}
#[cfg(test)]
impl PartialEq for Lease {
    fn eq(&self, other: &Self) -> bool {
        self.data() == other.data()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bounded_saturation_returns_slots_once_and_wraps_generations() {
        let pool = test_pool();
        let mut leases: Vec<_> = (0..SLOTS).map(|_| pool.allocate().unwrap()).collect();
        assert!(pool.allocate().is_none());
        let old = leases.pop().unwrap();
        let index = old.index;
        let generation = old.generation;
        drop(old);
        assert!(!pool.valid(index, generation));
        let fresh = pool.allocate().unwrap();
        assert_eq!(fresh.index, index);
        assert_ne!(fresh.generation, generation);
        assert!(!pool.valid(index, generation));
        drop(fresh);
        drop(leases);
        assert_eq!(pool.in_use(), 0);
        pool.slots[0].generation.set(u32::MAX);
        let wrapped = pool.allocate().unwrap();
        assert_eq!((wrapped.index, wrapped.generation), (0, 0));
        assert!(pool.valid(0, 0));
    }
    #[test]
    fn only_initialized_prefix_is_visible_and_overlength_is_bounded() {
        let pool = test_pool();
        let mut a = pool.allocate().unwrap();
        assert!(a.data().is_empty());
        assert!(a.append(&[0x5a; CAPACITY]));
        assert!(!a.append(&[1]));
        a.truncate(14);
        assert_eq!(a.data(), &[0x5a; 14]);
        let mut b = pool.allocate().unwrap();
        assert!(b.data().is_empty());
        assert!(b.append(&[7; 60]));
        assert_eq!(a.data(), &[0x5a; 14]);
        assert_eq!(pool.copied(), CAPACITY + 60);
    }
}

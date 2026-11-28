//! One reservation, made before construction; no reset, alias or atomic RMW.
use core::{cell::UnsafeCell, mem::MaybeUninit};

pub(crate) struct StaticCell<T> {
    reserved: UnsafeCell<bool>,
    value: UnsafeCell<MaybeUninit<T>>,
}
// SAFETY: critical_section serializes reservation, even for a !Send T. Only
// the reserving context constructs/accesses T; no shared getter is exposed.
unsafe impl<T> Sync for StaticCell<T> {}
impl<T> StaticCell<T> {
    pub const fn new() -> Self {
        Self {
            reserved: UnsafeCell::new(false),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }
    // The one reservation above makes this &mut the only reference ever handed out.
    #[allow(clippy::mut_from_ref)]
    pub fn init_with(&'static self, make: impl FnOnce() -> T) -> &'static mut T {
        critical_section::with(|_| {
            // SAFETY: reservation is accessed only under the critical section.
            let reserved = unsafe { &mut *self.reserved.get() };
            assert!(!*reserved, "StaticCell initialized twice");
            *reserved = true;
        });
        // A panicking/reentrant constructor leaves this cell permanently taken.
        // Construction is outside the critical section: no long IRQ masking.
        unsafe { (*self.value.get()).write(make()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unique_address_and_second_constructor_never_runs() {
        let cell = Box::leak(Box::new(StaticCell::new()));
        let value = cell.init_with(|| [0x5au8; 16]);
        assert_eq!(value.as_ptr(), cell.value.get().cast::<u8>());
        value[0] = 7;
        let called = core::cell::Cell::new(false);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cell.init_with(|| {
                    called.set(true);
                    [0; 16]
                });
            }))
            .is_err()
        );
        assert!(!called.get());
        assert_eq!(value[0], 7);
    }
    #[test]
    fn reservation_precedes_reentrant_constructor_and_survives_panic() {
        let cell = Box::leak(Box::new(StaticCell::<u32>::new()));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cell.init_with(|| *cell.init_with(|| 2));
            }))
            .is_err()
        );
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| cell.init_with(|| 3)))
                .is_err()
        );
    }
}

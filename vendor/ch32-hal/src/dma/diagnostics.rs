//! Transfer error totals, including errors left pending for an owner timeout.
use core::sync::atomic::{AtomicU32, Ordering};
static ERRORS: AtomicU32 = AtomicU32::new(0);

pub(crate) fn record_error() {
    critical_section::with(|_| {
        // The target has no atomic read-modify-write instruction.
        ERRORS.store(ERRORS.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
    });
}

/// Clear the total, preserving each channel's pending error and owner timeout.
pub fn reset_stats() {
    critical_section::with(|_|ERRORS.store(0,Ordering::Relaxed));
}
/// Number of transfer-error interrupts since the last diagnostic reset.
pub fn error_count() -> u32 {
    ERRORS.load(Ordering::Relaxed)
}

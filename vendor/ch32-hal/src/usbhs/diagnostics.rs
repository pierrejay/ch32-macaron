//! Count observed exceptional USB IRQ sources without changing transfer ownership.
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
static COUNTERS: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
fn increment(index: usize) {
    // Cancellation can drain a completion in task context as well as in the ISR.
    critical_section::with(|_| {
        COUNTERS[index].store(COUNTERS[index].load(Relaxed).wrapping_add(1), Relaxed);
    });
}
pub(super) fn fifo_overflow() {
    increment(0);
}
pub(super) fn unexpected_setup() {
    increment(1);
}
pub(super) fn unexpected_sof() {
    increment(2);
}
pub(super) fn wakeup() {
    increment(3);
}
/// Clear diagnostic totals without changing endpoint state or pending completions.
pub fn reset_stats() {
    critical_section::with(|_|for value in &COUNTERS {value.store(0,Relaxed);});
}
/// FIFO overflow, unexpected SETUP, unexpected SOF, wakeup IRQs; cumulative since reset.
pub fn snapshot() -> [u32; 4] {
    critical_section::with(|_| COUNTERS.each_ref().map(|value| value.load(Relaxed)))
}
#[cfg(test)]
pub fn reset_for_test() {
    for value in &COUNTERS {
        value.store(0, Relaxed);
    }
}

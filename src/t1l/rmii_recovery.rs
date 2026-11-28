//! MAC stall detection, and the counters of the T1L PHY's management.
#[cfg(any(test, feature = "t1l"))]
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
// The T1L PHY's events only.
#[cfg(any(test, feature = "t1l"))]
#[repr(usize)]
#[derive(Clone, Copy)]
pub enum Counter {
    MdioErr,
    MdioFfff,
    LinkExpired,
    ProfileBad,
    Repair,
    RepairFail,
    RepairLeft,
    /// 1 while a setting reads wrong and no repair is left to rewrite it.
    Unrepaired,
}
#[cfg(any(test, feature = "t1l"))]
const COUNT: usize = Counter::Unrepaired as usize + 1;
// Software reasons for a MAC reset, not DMASR bits: transmission or reception stopped.
pub const TX_STALLED: u32 = 1 << 29;
/// A frame goes out, or is dropped after 16 collisions, within half a second at 10 Mbit/s.
pub const TX_STALL_MS: u64 = 2000;
/// Whether transmission has made no progress for over `TX_STALL_MS`: `held` is what the MAC
/// owner sees now while the link is up and the transmit ring has no free descriptor (frames
/// handed to the MAC so far, descriptors held), None otherwise; `watch` is what it saw when
/// that last changed, and when.
pub fn tx_stalled(
    watch: &mut Option<((u32, usize), u64)>,
    held: Option<(u32, usize)>,
    now: u64,
) -> bool {
    match (*watch, held) {
        (Some((seen, since)), Some(held)) if seen == held => now.wrapping_sub(since) > TX_STALL_MS,
        _ => {
            *watch = held.map(|held| (held, now));
            false
        }
    }
}
pub const RX_STALLED: u32 = 1 << 28;
/// Whether reception has been stuck for over `TX_STALL_MS`: since the reader last took a frame
/// (`taken`), the MAC dropped frames for want of a receive buffer (`missed` moved) while the
/// reader finds nothing to read (`waiting`). A healthy ring is never so: the buffers the DMA
/// lacks are the frames the reader has to take. A bridge holding a frame is not waiting.
pub fn rx_stalled(
    watch: &mut Option<(u32, u32, u64)>,
    taken: u32,
    missed: u32,
    waiting: bool,
    now: u64,
) -> bool {
    match *watch {
        Some((seen, seen_missed, since)) if seen == taken => {
            waiting && missed != seen_missed && now.wrapping_sub(since) > TX_STALL_MS
        }
        _ => {
            *watch = Some((taken, missed, now));
            false
        }
    }
}
#[cfg(any(test, feature = "t1l"))]
pub struct Counters([AtomicU32; COUNT]);
#[cfg(any(test, feature = "t1l"))]
impl Counters {
    pub const fn new() -> Self {
        Self([const { AtomicU32::new(0) }; COUNT])
    }
    pub fn reset_stats(&self) {
        for (i, cell) in self.0.iter().enumerate() {
            // States, not counts.
            if i != Counter::RepairLeft as usize && i != Counter::Unrepaired as usize {
                cell.store(0, Relaxed);
            }
        }
    }
    pub fn bump(&self, counter: Counter) {
        let i = counter as usize;
        self.0[i].store(self.0[i].load(Relaxed).wrapping_add(1), Relaxed);
    }
    pub fn set(&self, counter: Counter, value: u32) {
        self.0[counter as usize].store(value, Relaxed);
    }
    pub fn snapshot(&self) -> [u32; COUNT] {
        core::array::from_fn(|i| self.0[i].load(Relaxed))
    }
}
#[cfg(any(test, feature = "t1l"))]
pub static STATS: Counters = Counters::new();

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn tx_held_unchanged_over_two_seconds_is_a_stall() {
        let mut watch = None;
        assert!(!tx_stalled(&mut watch, Some((7, 2)), 0));
        assert!(!tx_stalled(&mut watch, Some((7, 2)), 2000));
        assert!(tx_stalled(&mut watch, Some((7, 2)), 2001));
        // A frame handed over, one sent, or nothing held (link down included): wait again.
        for now_held in [Some((8, 2)), Some((7, 1)), None] {
            let mut watch = Some(((7, 2), 0));
            assert!(!tx_stalled(&mut watch, now_held, 2001));
            assert_eq!(watch, now_held.map(|held| (held, 2001)));
        }
    }
    #[test]
    fn no_frame_taken_for_two_seconds_with_buffer_events_and_nothing_to_read_is_a_stall() {
        let mut watch = None;
        assert!(!rx_stalled(&mut watch, 5, 9, true, 0));
        assert!(!rx_stalled(&mut watch, 5, 12, true, 2000));
        assert!(rx_stalled(&mut watch, 5, 12, true, 2001));
        // An idle link, a frame ready (a bridge holding it), or a frame taken: not a stall.
        assert!(!rx_stalled(&mut Some((5, 9, 0)), 5, 9, true, 60_000));
        assert!(!rx_stalled(&mut Some((5, 9, 0)), 5, 12, false, 60_000));
        let mut watch = Some((5, 9, 0));
        assert!(!rx_stalled(&mut watch, 6, 12, true, 60_000));
        assert_eq!(watch, Some((6, 12, 60_000)));
    }
}

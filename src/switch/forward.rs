//! Frame envelopes tagged with their session, per-port admission counters, and the
//! interface of a port's egress queue. Single executor only.
#[cfg(test)]
use crate::frame::Frame;
use core::sync::atomic::Ordering::Relaxed;

#[cfg(test)]
pub(crate) struct Packet {
    pub epoch: u32,
    pub frame: Frame,
}
// All producers/consumers are futures in the single main executor. No IRQ
// accesses these channels; NoopRawMutex must never cross another executor.
pub(crate) struct SlotPacket {
    // Odd USB session generation, or PHYSICAL_EPOCH for a USB-independent copy.
    pub epoch: u32,
    pub frame: crate::frame_pool::Lease,
}
// USB generations are odd. This even tag cannot alias one, and stays valid
// for physical copies while USB disconnects or reconnects.
pub(crate) const PHYSICAL_EPOCH: u32 = 2;
pub(crate) use crate::ntb_egress::Queue;

#[derive(Clone, Copy)]
#[repr(usize)]
pub(crate) enum PortCounter {
    Admitted = 1,
    Full = 2,
    Unavailable = 3,
    Expired = 4,
    Stale = 5,
    Purged = 6,
    HoldStarted = 7,
    HoldExpired = 9,
    FloodFull = 10,
}

/// Policy counters: ready, admitted, full, unavailable, expired, stale, purged.
/// Writers are synchronous calls in this executor; no await or IRQ may interleave
/// their load/store increment. Atomic storage also permits maintenance snapshots.
pub(crate) struct PortStats {
    values: [core::sync::atomic::AtomicU32; 12],
}
impl PortStats {
    // These slots are state/gauges, not counters. Keep the published snapshot order.
    const AVAILABLE: usize = 0;
    const HOLD_MAX_MS: usize = 8;
    const HOLD_ACTIVE: usize = 11;
    pub const fn new() -> Self {
        Self {
            values: [const { core::sync::atomic::AtomicU32::new(0) }; 12],
        }
    }
    pub fn is_available(&self) -> bool {
        self.values[Self::AVAILABLE].load(Relaxed) != 0
    }
    /// Returns whether availability changed, so the queue owner can wake its producer.
    pub fn set_available(&self, available: bool) -> bool {
        let old = self.values[Self::AVAILABLE].load(Relaxed);
        self.values[Self::AVAILABLE].store(available as u32, Relaxed);
        old != available as u32
    }
    // Only the native tests read the whole set; the console reads the holds.
    #[cfg(test)]
    pub fn snapshot(&self) -> [u32; 7] {
        core::array::from_fn(|i| self.values[i].load(Relaxed))
    }
    /// Copies this port could not send: queue full, port down, too old, stale or purged.
    pub fn egress_drops(&self) -> u32 {
        [
            PortCounter::Full,
            PortCounter::Unavailable,
            PortCounter::Expired,
            PortCounter::Stale,
            PortCounter::Purged,
        ]
        .into_iter()
        .fold(0u32, |sum, c| {
            sum.wrapping_add(self.values[c as usize].load(Relaxed))
        })
    }
    #[cfg(test)]
    pub fn hold_snapshot(&self) -> [u32; 4] {
        core::array::from_fn(|i| self.values[i + PortCounter::HoldStarted as usize].load(Relaxed))
    }
    /// For the console: frames that waited for room, the longest wait in ms, the waits given
    /// up after RETENTION_MS, and whether a frame waits now.
    pub fn holds(&self) -> [u32; 4] {
        [
            PortCounter::HoldStarted as usize,
            Self::HOLD_MAX_MS,
            PortCounter::HoldExpired as usize,
            Self::HOLD_ACTIVE,
        ]
        .map(|i| self.values[i].load(Relaxed))
    }
    pub fn rejected(&self, admission: Admission, flood: bool) {
        match admission {
            Admission::Full => {
                self.bump(PortCounter::Full);
                if flood {
                    self.bump(PortCounter::FloodFull);
                }
            }
            Admission::Unavailable => self.bump(PortCounter::Unavailable),
            Admission::Stale => self.bump(PortCounter::Stale),
            Admission::Accepted => {}
        }
    }
    pub fn hold_started(&self) {
        self.bump(PortCounter::HoldStarted);
        self.values[Self::HOLD_ACTIVE].store(1, Relaxed);
    }
    pub fn hold_finished(&self, elapsed: u64) {
        self.values[Self::HOLD_ACTIVE].store(0, Relaxed);
        self.values[Self::HOLD_MAX_MS].store(
            self.values[Self::HOLD_MAX_MS]
                .load(Relaxed)
                .max(elapsed.min(u64::from(u32::MAX)) as u32),
            Relaxed,
        );
    }
    pub fn hold_expired(&self) {
        self.bump(PortCounter::Expired);
        self.bump(PortCounter::HoldExpired);
    }
    pub(crate) fn reset_stats(&self) {
        // Availability is the port's state, not a total: clearing it would make
        // the port refuse frames until its link next changes.
        for cell in &self.values[Self::AVAILABLE + 1..Self::HOLD_ACTIVE] {
            cell.store(0, Relaxed);
        }
        // A producer may still own a held frame while the console clears totals.
        if self.values[Self::HOLD_ACTIVE].load(Relaxed) != 0 {
            self.bump(PortCounter::HoldStarted);
        }
    }
    pub(crate) fn bump(&self, counter: PortCounter) {
        let index = counter as usize;
        self.values[index].store(self.values[index].load(Relaxed).wrapping_add(1), Relaxed);
    }
}
#[cfg(feature = "t1s")]
pub(crate) static T1S_POLICY: PortStats = PortStats::new();
#[cfg(feature = "mac-port")]
pub(crate) static T1L_POLICY: PortStats = PortStats::new();
/// The USB queue's waits: only a bridge keeps a frame the USB refuses, so only the hold
/// counters are used.
pub(crate) static USB_POLICY: PortStats = PortStats::new();
/// The longest a frame waits for room in a full queue, counted from the queue's first refusal
/// since it last moved (took a frame, sent one, or had room). Past that, nothing waits for it
/// until it moves again: what stands behind the waiting frame (the PC's frames for the other
/// port, or a T1S bridge's own output) must not stop for a destination that no longer moves.
pub(crate) const RETENTION_MS: u64 = 100;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Admission {
    Accepted,
    Full,
    Unavailable,
    Stale,
}
pub(crate) trait Destination {
    fn pool(&self) -> &'static crate::frame_pool::Pool;
    fn stats(&self) -> &PortStats;
    /// A broadcast may also take the reserved places.
    fn status(&self, epoch: u32, current: u32, broadcast: bool) -> Admission;
    fn offer_slot(&self, packet: SlotPacket, current: u32) -> Result<(), (Admission, SlotPacket)>;
    /// A waiting copy was refused at `now`: since when this queue has refused, counted from
    /// the last frame it accepted or sent (RETENTION_MS).
    fn refused(&self, now: u64) -> u64;
    /// Ready once a held copy can enter; a broadcast may also take the reserved places.
    fn poll_capacity(
        &self,
        cx: &mut core::task::Context<'_>,
        epoch: u32,
        broadcast: bool,
    ) -> core::task::Poll<()>;
    fn poll_changed(&self, cx: &mut core::task::Context<'_>) -> core::task::Poll<()>;
}
// Only metadata enters the physical queues. Test constructors use this same type.
#[cfg(any(test, feature = "mac-port"))]
pub(crate) use crate::slot_port::Port;

#[cfg(test)]
mod reset_tests {
    use super::*;
    #[test]
    fn resetting_totals_keeps_an_active_hold_owned_and_counted() {
        let s = PortStats::new();
        s.hold_started();
        s.hold_expired();
        s.reset_stats();
        assert_eq!(s.hold_snapshot(), [1, 0, 0, 0]);
        assert_eq!(s.snapshot(), [0; 7]);
        s.hold_finished(12);
        assert_eq!(s.hold_snapshot(), [1, 12, 0, 0]);
        s.reset_stats();
        assert_eq!(s.hold_snapshot(), [0; 4]);
    }
    #[test]
    fn resetting_totals_keeps_the_port_available() {
        let s = PortStats::new();
        s.set_available(true);
        s.rejected(Admission::Full, false);
        s.reset_stats();
        assert!(s.is_available());
        assert_eq!(s.snapshot(), [1, 0, 0, 0, 0, 0, 0]);
    }
}

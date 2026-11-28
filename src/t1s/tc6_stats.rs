//! The T1S state and counters shown by the console, as the owner last published them.
//! Only the T1S task writes; the console copies them on the same executor.
use crate::tc6_frames::Engine;
use core::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub state: u32,
    pub detail: u32,
    pub tx_frames: u32,
    pub tx_lost: u32,
    pub rx_admitted: u32,
    pub drop_invalid: u32,
    pub chunks: u32,
    pub isolated_reads: u32,
    pub policy_rejected: u32,
    pub full_drops: u32,
    pub ready_n: u32,
    pub ready_us: u32,
    pub ready_max_us: u32,
    pub publication_ms: u32,
    /// False until an Engine exists: zeros before then are not healthy counts.
    pub engine: bool,
    pub held: bool,
}
impl Snapshot {
    const EMPTY: Self = Self {
        state: 0,
        detail: 0,
        tx_frames: 0,
        tx_lost: 0,
        rx_admitted: 0,
        drop_invalid: 0,
        chunks: 0,
        isolated_reads: 0,
        policy_rejected: 0,
        full_drops: 0,
        ready_n: 0,
        ready_us: 0,
        ready_max_us: 0,
        publication_ms: 0,
        engine: false,
        held: false,
    };
}
pub(crate) struct Published(Cell<Snapshot>, Cell<Snapshot>);
impl Published {
    pub const fn new() -> Self {
        Self(Cell::new(Snapshot::EMPTY), Cell::new(Snapshot::EMPTY))
    }
    /// State before the Engine exists; `engine` stays false so the port does not look healthy.
    pub fn startup(&self, state: u32, detail: u32, now_ms: u32) {
        let mut s = self.0.get();
        s.state = state;
        s.detail = detail;
        s.publication_ms = now_ms;
        self.0.set(s);
    }
    pub fn publish(&self, engine: &Engine, state: u32, detail: u32, now_ms: u32) {
        let c = engine.counters();
        self.0.set(Snapshot {
            state,
            detail,
            publication_ms: now_ms,
            engine: true,
            tx_frames: c.tx_frames,
            tx_lost: c.tx_lost,
            rx_admitted: c.rx_frames,
            drop_invalid: c.rx_dropped.wrapping_add(c.rx_invalid),
            chunks: c.rx_chunks,
            isolated_reads: c.rxboe_isolated_reads,
            policy_rejected: c.rx_policy_rejected,
            full_drops: c.rx_full_drops,
            ready_n: c.rx_ready_n,
            ready_us: c.rx_ready_us,
            ready_max_us: c.rx_ready_max_us,
            held: false, // Kept in the report format; always false.
        });
    }
    pub fn reset_counters(&self) {
        self.1.set(self.0.get());
    }
    pub fn engine_counters_cleared(&self) {
        self.1.set(Snapshot::EMPTY);
    }
    pub fn snapshot(&self) -> Snapshot {
        let mut s = self.0.get();
        let b = self.1.get();
        // Only this read uses the baseline, never the per-transaction publisher.
        s.tx_frames = s.tx_frames.wrapping_sub(b.tx_frames);
        s.tx_lost = s.tx_lost.wrapping_sub(b.tx_lost);
        s.rx_admitted = s.rx_admitted.wrapping_sub(b.rx_admitted);
        s.drop_invalid = s.drop_invalid.wrapping_sub(b.drop_invalid);
        s.chunks = s.chunks.wrapping_sub(b.chunks);
        s.isolated_reads = s.isolated_reads.wrapping_sub(b.isolated_reads);
        s.policy_rejected = s.policy_rejected.wrapping_sub(b.policy_rejected);
        s.full_drops = s.full_drops.wrapping_sub(b.full_drops);
        s.ready_n = s.ready_n.wrapping_sub(b.ready_n);
        s.ready_us = s.ready_us.wrapping_sub(b.ready_us);
        if b.ready_max_us != 0 {
            s.ready_max_us = 0;
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_flight_publication_counts_one_weighted_interval_without_replaying_a_suffix() {
        use crate::tc6_frames::BATCH_BYTES;
        use crate::tc6_wire::{CHUNK, odd_parity};
        let published = Published::new();
        let mut e = Engine::new(3);
        let mut request = [0; BATCH_BYTES];
        let mut response = [0; CHUNK];
        response[64..].copy_from_slice(&odd_parity((1 << 29) | (2 << 24) | (3 << 1)).to_be_bytes());
        e.prepare_flight(&mut request)
            .unwrap()
            .complete(&response, 10, || 11, |_| panic!())
            .unwrap();
        let pair = [response, response].concat();
        e.prepare_flight(&mut request)
            .unwrap()
            .complete(&pair, 20, || 21, |_| panic!())
            .unwrap();
        published.publish(&e, 2, 0, 22);
        let s = published.snapshot();
        assert_eq!(
            (s.chunks, s.ready_n, s.ready_us, s.ready_max_us),
            (3, 2, 9, 5)
        );
        assert!(!s.held);
        assert_eq!(published.snapshot(), s);
        e.transport_failed();
        published.publish(&e, 0x44, 0, 42);
        assert_eq!(published.snapshot().publication_ms, 42);
        assert_eq!(published.snapshot().ready_n, 2);
    }

    #[test]
    fn t1s_stats_maximum_u32_response_and_startup_fault_are_honest() {
        let p = Published::new();
        assert!(!p.snapshot().engine);
        p.startup(0x10, u32::MAX, 123);
        let startup = p.snapshot();
        assert_eq!(
            (startup.state, startup.detail, startup.publication_ms),
            (0x10, u32::MAX, 123)
        );
        assert!(!startup.engine);
    }
}

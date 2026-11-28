//! TC6 data transactions, one at a time: TX chunks from the owned frame, RX frames
//! reassembled into pool slots (FCS stripped), or dropped when none is free.
use crate::tc6_wire::{CHUNK, PAYLOAD, RxFooter, TxHeader};

use crate::frame::MAX_FRAME;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InFlight,
    // Keep the published diagnostic codes stable; code 1 is unused.
    Parity = 2,
    HeaderBad,
    Unsynchronized,
    Timestamp,
    Offset,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Counters {
    pub tx_accepted_chunks: u32,
    pub tx_frames: u32,
    pub tx_lost: u32,
    pub rx_chunks: u32,
    pub rx_frames: u32,
    pub rx_dropped: u32,
    pub rx_invalid: u32,
    /// RXBOE status reads, not a count of discarded frames.
    pub rxboe_isolated_reads: u32,
    pub parity_bad: u32,
    pub header_bad: u32,
    pub rx_aborted: u32,
    pub rx_policy_rejected: u32,
    /// Physical frames dropped because the USB queue or RX pool was full.
    pub rx_full_drops: u32,
    /// Announced RX slots served by complete timed flights.
    pub rx_ready_n: u32,
    /// Sum of completed eligible service durations, microseconds modulo 2^32.
    pub rx_ready_us: u32,
    /// Maximum amortized microseconds per announced RX slot; saturates at u32::MAX.
    pub rx_ready_max_us: u32,
}

fn bump(n: &mut u32) {
    *n = n.wrapping_add(1);
}

#[derive(Clone, Copy, Default)]
struct TxToken {
    data: bool,
    last: bool,
}

/// Most chunks in one DMA transaction; all of them are built before it starts.
pub const MAX_BATCH: usize = 8;
pub const BATCH_BYTES: usize = CHUNK * MAX_BATCH;

/// DMA borrows these aligned, owner-held bytes until completion or cleanup.
#[repr(C, align(4))]
pub(crate) struct BatchBuffer(pub [u8; BATCH_BYTES]);

pub(crate) enum RxEvent {
    Frame(crate::frame_pool::Lease, u32),
    DroppedHeader([u8; 14]),
}
pub(crate) enum Delivery {
    Sent,
    Rejected,
    Full,
    /// A bridge's USB cannot take the frame yet: the engine keeps it (Engine::release).
    Held(crate::frame_pool::Lease, u32),
}
/// A batch whose chunks are read in order; it stops after a frame the USB refused for now.
#[derive(Clone, Copy)]
struct Batch {
    tokens: [TxToken; MAX_BATCH],
    count: usize,
    next: usize,
    returned_us: u64,
    ready: Option<(u64, u8)>,
}
/// One data transaction in progress. It borrows the Engine, so status and console
/// accesses wait for it. Dropped before `complete`, it fails the engine: no replay.
pub(crate) struct Flight<'a> {
    engine: &'a mut Engine,
    tokens: [TxToken; MAX_BATCH],
    count: usize,
    completed: bool,
    ready: Option<(u64, u8)>,
}
impl Flight<'_> {
    pub fn chunks(&self) -> usize {
        self.count
    }
    /// Read the returned chunks in order. After a frame a bridge's USB refused for now, the
    /// rest waits in `response` until Engine::release; the caller exchanges nothing meanwhile.
    pub fn complete(
        mut self,
        response: &[u8],
        returned_us: u64,
        after: impl FnOnce() -> u64,
        mut emit: impl FnMut(RxEvent) -> Delivery,
    ) -> Result<(), Error> {
        if response.len() != self.count * CHUNK {
            return self.engine.fail(Error::Offset);
        }
        self.completed = true;
        let batch = Batch {
            tokens: self.tokens,
            count: self.count,
            next: 0,
            returned_us,
            ready: self.ready,
        };
        self.engine.read_batch(batch, response, after, &mut emit)
    }
}
impl Drop for Flight<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.engine.transport_failed();
        }
    }
}
pub(crate) struct DataBuffers {
    pub tx: BatchBuffer,
    pub rx: BatchBuffer,
}
impl DataBuffers {
    pub const fn new() -> Self {
        Self {
            tx: BatchBuffer([0; BATCH_BYTES]),
            rx: BatchBuffer([0; BATCH_BYTES]),
        }
    }
}

pub struct Engine {
    tx: Option<crate::frame_pool::Lease>,
    tx_offset: usize,
    credits: u8,
    rx_available: u8,
    last_data: bool,
    exst: bool,
    fault: Option<Error>,
    first_fault: Option<Error>,
    parity_streak: u8,
    header_streak: u8,
    pool: &'static crate::frame_pool::Pool,
    rx: Option<crate::frame_pool::Lease>,
    no_slot: bool,
    drop_header: [u8; 14],
    rx_length: usize,
    receive_epoch: u32,
    rx_epoch: u32,
    in_frame: bool,
    dropping: bool,
    counters: Counters,
    rx_ready_since_us: Option<u64>,
    // A frame a bridge's USB refused for now, and the rest of its batch.
    held: Option<(crate::frame_pool::Lease, u32)>,
    batch: Option<Batch>,
}

impl Engine {
    #[cfg(test)]
    pub fn new(credits: u8) -> Self {
        Self::with_pool(credits, crate::frame_pool::test_pool())
    }

    pub(crate) fn with_pool(credits: u8, pool: &'static crate::frame_pool::Pool) -> Self {
        Self {
            tx: None,
            tx_offset: 0,
            credits: credits.min(31),
            rx_available: 0,
            last_data: false,
            exst: false,
            fault: None,
            first_fault: None,
            parity_streak: 0,
            header_streak: 0,
            pool,
            rx: None,
            no_slot: false,
            drop_header: [0; 14],
            rx_length: 0,
            receive_epoch: 0,
            rx_epoch: 0,
            in_frame: false,
            dropping: false,
            counters: Counters::default(),
            rx_ready_since_us: None,
            held: None,
            batch: None,
        }
    }

    fn read_batch(
        &mut self,
        mut batch: Batch,
        response: &[u8],
        after: impl FnOnce() -> u64,
        emit: &mut impl FnMut(RxEvent) -> Delivery,
    ) -> Result<(), Error> {
        while batch.next < batch.count {
            let chunk = &response[batch.next * CHUNK..(batch.next + 1) * CHUNK];
            batch.next += 1;
            self.consume_token(
                batch.tokens[batch.next - 1],
                chunk.try_into().unwrap(),
                emit,
            )?;
            if self.held.is_some() && batch.next < batch.count {
                self.batch = Some(batch);
                return Ok(());
            }
        }
        // One bad transaction is transient: inspect the whole lot before
        // escalating a streak that survived into a later transaction.
        if self.parity_streak >= 32 {
            return self.fail(Error::Parity);
        }
        if self.header_streak >= (2 * MAX_BATCH) as u8 {
            return self.fail(Error::HeaderBad);
        }
        if let Some((since, slots)) = batch.ready
            && let Some(elapsed) = batch.returned_us.checked_sub(since)
        {
            self.record_ready(elapsed, slots);
        }
        self.invalidate_rx_ready();
        if self.rx_available() != 0 {
            let now = after();
            if now >= batch.returned_us {
                self.rx_ready_since_us = Some(now);
            }
        }
        Ok(())
    }

    pub(crate) fn held_len(&self) -> Option<usize> {
        self.held.as_ref().map(|(frame, _)| frame.data().len())
    }
    /// Offer the kept frame again; once it is taken, read the rest of its batch from
    /// `response`, the buffer the batch came back in, untouched since.
    pub(crate) fn release(
        &mut self,
        response: &[u8],
        after: impl FnOnce() -> u64,
        mut emit: impl FnMut(RxEvent) -> Delivery,
    ) -> Result<(), Error> {
        if let Some((frame, epoch)) = self.held.take() {
            let delivery = emit(RxEvent::Frame(frame, epoch));
            self.delivered(delivery);
        }
        match self.batch.take() {
            Some(batch) if self.held.is_none() => {
                self.read_batch(batch, response, after, &mut emit)
            }
            batch => {
                self.batch = batch;
                Ok(())
            }
        }
    }
    fn delivered(&mut self, delivery: Delivery) {
        match delivery {
            Delivery::Sent => bump(&mut self.counters.rx_frames),
            Delivery::Rejected => {
                bump(&mut self.counters.rx_policy_rejected);
            }
            Delivery::Full => {
                bump(&mut self.counters.rx_dropped);
                bump(&mut self.counters.rx_full_drops);
            }
            Delivery::Held(frame, epoch) => self.held = Some((frame, epoch)),
        }
    }

    pub(crate) fn prepare_flight(
        &mut self,
        request: &mut [u8; BATCH_BYTES],
    ) -> Result<Flight<'_>, Error> {
        self.status_access()?;
        // Nothing is exchanged while a frame waits for the USB: the MAC-PHY keeps its frames
        // meanwhile, so no chunk needs to ask it to (NORX).
        if self.exst || self.batch.is_some() || self.held.is_some() {
            return Err(Error::InFlight);
        }
        let tx_need = self.tx.as_ref().map_or(0, |frame| {
            (frame.data().len() - self.tx_offset).div_ceil(PAYLOAD)
        });
        let rx_need = usize::from(self.rx_available);
        let count = rx_need
            .max(tx_need.min(usize::from(self.credits)))
            .clamp(1, MAX_BATCH);
        let ready = self.rx_ready_since_us.take().and_then(|since| {
            let slots = self.rx_available.min(count as u8);
            (slots != 0).then_some((since, slots))
        });
        let mut tokens = [TxToken::default(); MAX_BATCH];
        // The batch spends from a copy: the cached credits change only with the footers.
        let mut budget = self.credits;
        for (token, chunk) in tokens[..count]
            .iter_mut()
            .zip(request.chunks_exact_mut(CHUNK))
        {
            match self.build_chunk(chunk.try_into().unwrap(), &mut budget) {
                Ok(value) => *token = value,
                Err(error) => {
                    let _ = self.fail(error);
                    return Err(error);
                }
            }
        }
        Ok(Flight {
            engine: self,
            tokens,
            count,
            completed: false,
            ready,
        })
    }
    pub fn counters(&self) -> Counters {
        self.counters
    }
    /// Only diagnostic counters change. Active slots, status and first fault survive.
    pub fn reset_counters(&mut self) {
        self.counters = Counters::default();
        self.invalidate_rx_ready();
    }
    pub fn set_receive_epoch(&mut self, epoch: u32) {
        self.receive_epoch = epoch;
    }
    pub fn first_fault(&self) -> Option<Error> {
        self.first_fault
    }
    /// Called only after a verified physical reset/bootstrap, without a Flight
    /// borrow. Cumulative counters and the first fault survive resynchronization.
    pub(crate) fn restart_after_reset(&mut self, credits: u8) {
        self.reject_tx(true);
        self.abandon_rx();
        if self.held.take().is_some() {
            bump(&mut self.counters.rx_dropped);
        }
        self.batch = None;
        self.tx_offset = 0;
        self.credits = credits.min(31);
        self.rx_available = 0;
        self.last_data = false;
        self.exst = false;
        self.fault = None;
        self.parity_streak = 0;
        self.header_streak = 0;
        self.invalidate_rx_ready();
    }
    pub fn fault(&self) -> Option<Error> {
        self.fault
    }

    pub fn tx_busy(&self) -> bool {
        self.tx.is_some()
    }
    pub fn rx_available(&self) -> u8 {
        self.rx_available
    }
    pub fn extended_status(&self) -> bool {
        self.exst
    }
    pub fn clear_extended_status(&mut self) {
        self.exst = false;
    }
    pub(crate) fn status_access(&self) -> Result<(), Error> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        Ok(())
    }

    /// This profile is store-and-forward: RXBOE discards the frame being
    /// received by the PHY, not an older frame already conveyed over SPI
    /// (OA-TC6 v1.1 7.3.8.4/7.9). Preserve partial RX; its own EV/FD and the
    /// normal footer/length guards still decide delivery. RXBOE itself causes
    /// no reset/replay; the status owner checks the independent fatal bits.
    pub(crate) fn observe_rxboe(&mut self) -> Result<(), Error> {
        self.status_access()?;
        bump(&mut self.counters.rxboe_isolated_reads);
        Ok(())
    }

    pub fn needs_rx_probe(&self) -> bool {
        self.last_data && self.rx_available == 0
    }

    pub(crate) fn queue_slot(
        &mut self,
        frame: crate::frame_pool::Lease,
    ) -> Option<crate::frame_pool::Lease> {
        if self.tx.is_some() || self.fault.is_some() {
            return Some(frame);
        }
        self.tx = Some(frame);
        self.tx_offset = 0;
        None
    }
    fn build_chunk(&mut self, chunk: &mut [u8; CHUNK], budget: &mut u8) -> Result<TxToken, Error> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        chunk.fill(0);
        let mut header = TxHeader::default();
        if let Some(frame) = self.tx.as_ref()
            && *budget != 0
            && self.tx_offset < frame.data().len()
        {
            let remaining = frame.data().len() - self.tx_offset;
            let n = remaining.min(PAYLOAD);
            header.data = true;
            header.start = self.tx_offset == 0;
            header.end = n == remaining;
            header.end_byte = if header.end { (n - 1) as u8 } else { 0 };
            chunk[4..4 + n].copy_from_slice(&frame.data()[self.tx_offset..self.tx_offset + n]);
            self.tx_offset += n;
            *budget -= 1;
        }
        chunk[..4].copy_from_slice(&header.encode().map_err(|_| Error::Offset)?.to_be_bytes());
        Ok(TxToken {
            data: header.data,
            last: header.end,
        })
    }

    fn abort_partial(&mut self) {
        self.rx = None;
        self.rx_length = 0;
        self.in_frame = false;
        self.dropping = false;
        self.no_slot = false;
    }

    fn start_frame(&mut self) {
        self.abort_partial();
        self.in_frame = true;
        self.rx_epoch = self.receive_epoch;
        self.rx = self.pool.allocate();
        self.no_slot = self.rx.is_none();
    }
    fn append_rx(&mut self, bytes: &[u8]) {
        if !self.in_frame || self.dropping {
            return;
        }
        if self.no_slot {
            let offset = self.rx_length.min(14);
            let n = bytes.len().min(14 - offset);
            self.drop_header[offset..offset + n].copy_from_slice(&bytes[..n]);
            self.rx_length = self.rx_length.saturating_add(bytes.len());
            self.dropping = self.rx_length > MAX_FRAME + 4;
        } else {
            let rx = self.rx.as_mut().unwrap();
            self.dropping = !rx.append(bytes);
            self.rx_length = rx.data().len();
        }
    }

    fn abandon_rx(&mut self) {
        if self.in_frame {
            bump(&mut self.counters.rx_aborted);
        }
        self.abort_partial();
    }
    fn reject_tx(&mut self, carried_data: bool) {
        if carried_data && self.tx.take().is_some() {
            self.tx_offset = 0;
            bump(&mut self.counters.tx_lost);
        }
    }
    fn fail(&mut self, error: Error) -> Result<(), Error> {
        self.invalidate_rx_ready();
        self.abandon_rx();
        self.last_data = false;
        self.reject_tx(true);
        self.first_fault.get_or_insert(error);
        let first = *self.fault.get_or_insert(error);
        Err(first)
    }

    /// The MAC-PHY may or may not have taken what was sent: fail until a verified
    /// reset, and never resend that part.
    pub fn transport_failed(&mut self) {
        let _ = self.fail(Error::Unsynchronized);
    }

    fn consume_token(
        &mut self,
        pending: TxToken,
        chunk: &[u8; CHUNK],
        emit: &mut impl FnMut(RxEvent) -> Delivery,
    ) -> Result<(), Error> {
        if let Some(error) = self.fault {
            return Err(error);
        }
        bump(&mut self.counters.rx_chunks);
        let f = RxFooter::decode(u32::from_be_bytes(chunk[PAYLOAD..].try_into().unwrap()));
        if !f.parity_ok {
            bump(&mut self.counters.parity_bad);
            self.parity_streak = self.parity_streak.saturating_add(1);
            // The credits come from an earlier footer that did not count this data chunk.
            // Whether the MAC-PHY took it is unknown: spend one, or the next batch could
            // send more than it has room for.
            if pending.data {
                self.credits = self.credits.saturating_sub(1);
            }
            self.reject_tx(pending.data);
            self.abandon_rx();
            return Ok(()); // unreadable footer confirms neither MOSI nor RX
        }
        self.parity_streak = 0;
        if f.header_bad {
            bump(&mut self.counters.header_bad);
            self.header_streak = self.header_streak.saturating_add(1);
            self.last_data = false;
            self.reject_tx(pending.data);
            self.exst |= f.extended_status;
            self.abandon_rx();
            return Ok(()); // repeated HDRB is not credit/SYNC/RCA telemetry
        }
        self.header_streak = 0;
        if !f.sync {
            return self.fail(Error::Unsynchronized);
        }
        if f.timestamp_added || f.timestamp_parity {
            return self.fail(Error::Timestamp);
        }
        if pending.data && self.tx.is_some() {
            bump(&mut self.counters.tx_accepted_chunks);
            if pending.last {
                self.tx = None;
                self.tx_offset = 0;
                bump(&mut self.counters.tx_frames);
            }
        }
        self.credits = f.tx_credits;
        self.rx_available = f.rx_available;
        self.last_data = f.data;
        self.exst |= f.extended_status;
        if !f.data {
            return Ok(());
        }
        if !f.start || !f.end {
            let start = if f.start {
                if self.in_frame {
                    bump(&mut self.counters.rx_invalid);
                }
                self.start_frame();
                f.start_word as usize * 4
            } else {
                0
            };
            let end = if f.end {
                f.end_byte as usize + 1
            } else {
                PAYLOAD
            };
            self.append_rx(&chunk[start..end]);
            if f.end {
                self.finish_frame(f.frame_drop, emit);
            }
            return Ok(());
        }
        let start = f.start_word as usize * 4;
        let end = f.end_byte as usize;
        if end < start {
            // EV closes the old frame before SV opens the next one; gap bytes are padding.
            self.append_rx(&chunk[..=end]);
            self.finish_frame(f.frame_drop, emit);
            self.start_frame();
            self.append_rx(&chunk[start..PAYLOAD]);
        } else {
            if self.in_frame {
                bump(&mut self.counters.rx_invalid);
            }
            self.start_frame();
            self.append_rx(&chunk[start..=end]);
            self.finish_frame(f.frame_drop, emit);
        }
        Ok(())
    }

    pub(crate) fn invalidate_rx_ready(&mut self) {
        self.rx_ready_since_us = None;
    }

    /// Batched service is amortized over announced RX slots, not DMA returns.
    fn record_ready(&mut self, elapsed: u64, slots: u8) {
        self.counters.rx_ready_n = self.counters.rx_ready_n.wrapping_add(u32::from(slots));
        self.counters.rx_ready_us = self.counters.rx_ready_us.wrapping_add(elapsed as u32);
        let per_chunk = elapsed.div_ceil(u64::from(slots));
        self.counters.rx_ready_max_us = self
            .counters
            .rx_ready_max_us
            .max(per_chunk.min(u64::from(u32::MAX)) as u32);
    }

    fn finish_frame(&mut self, wire_drop: bool, emit: &mut impl FnMut(RxEvent) -> Delivery) {
        if !self.in_frame {
            bump(&mut self.counters.rx_invalid);
        } else if wire_drop || self.dropping {
            bump(&mut self.counters.rx_dropped);
        } else if self.rx_length < 18 {
            bump(&mut self.counters.rx_invalid);
        } else if self.no_slot {
            bump(&mut self.counters.rx_dropped);
            bump(&mut self.counters.rx_full_drops);
            emit(RxEvent::DroppedHeader(self.drop_header));
        } else {
            let mut slot = self.rx.take().unwrap();
            slot.truncate(self.rx_length - 4);
            let delivery = emit(RxEvent::Frame(slot, self.rx_epoch));
            self.delivered(delivery);
        }
        self.abort_partial();
    }

    pub fn retire_usb_tx(&mut self) -> bool {
        let abandon = self.tx.is_some() && self.tx_offset == 0;
        if abandon {
            self.tx = None;
            bump(&mut self.counters.tx_lost);
        }
        abandon
    }
}

#[cfg(test)]
#[path = "tc6_frames_tests.rs"]
mod tests;

#[cfg(test)]
mod counter_reset_tests {
    use super::*;
    #[test]
    fn diagnostic_reset_preserves_partial_rx_tx_credits_status_and_first_fault() {
        let mut e = Engine::new(7);
        let mut frame = crate::frame_pool::test_pool().allocate_tx().unwrap();
        assert!(frame.append(&[9; 130]));
        e.queue_slot(frame);
        e.tx_offset = 64;
        e.rx_available = 12;
        e.start_frame();
        e.append_rx(&[5; 19]);
        e.exst = true;
        e.first_fault = Some(Error::HeaderBad);
        e.counters.rx_chunks = 15;
        e.counters.tx_lost = 3;
        let slot = e.rx.as_ref().unwrap().data().to_vec();
        e.reset_counters();
        assert_eq!(e.counters.rx_chunks, 0);
        assert_eq!(e.counters.tx_lost, 0);
        assert_eq!((e.tx_offset, e.credits, e.rx_available), (64, 7, 12));
        assert!(e.tx_busy() && e.exst && e.in_frame);
        assert_eq!(e.first_fault(), Some(Error::HeaderBad));
        assert_eq!(e.rx.as_ref().unwrap().data(), slot);
    }
}

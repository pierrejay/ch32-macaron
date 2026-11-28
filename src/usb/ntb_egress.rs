//! The USB IN queue: two NTBs, one filled while the other is sent. A synchronous producer
//! never waits for USB and never keeps a buffer.
use core::cell::RefCell;
use embassy_sync::{
    blocking_mutex::{Mutex, raw::NoopRawMutex},
    signal::Signal,
    waitqueue::AtomicWaker,
};
use embassy_usb::class::cdc_ncm::{InLimit, TransmitNtb};

pub(crate) struct Buffer {
    pub ntb: TransmitNtb,
    epoch: u32,
}
impl Buffer {
    pub const fn new() -> Self {
        Self {
            ntb: TransmitNtb::new(),
            epoch: 0,
        }
    }
    fn clear(&mut self) {
        self.ntb.clear();
        self.epoch = 0;
    }
}
struct Buffers {
    filling: Option<&'static mut Buffer>,
    other: Option<&'static mut Buffer>,
    epoch: u32,
    sequence: u16,
    // The host's NTB size, read when an NTB starts.
    limit: fn() -> InLimit,
    // Since when the queue has refused a bridge's frame, from the first refusal after it last
    // had room, and whether that frame still waits (Queue::hold).
    refused: Option<(u64, bool)>,
}
impl Buffers {
    fn purge(&mut self, epoch: u32) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.sequence = 0;
        }
        for slot in [&mut self.filling, &mut self.other] {
            if let Some(b) = slot {
                if b.epoch != epoch {
                    b.clear();
                }
            }
        }
    }
    fn admit(&mut self, bytes: &[u8], epoch: u32) -> bool {
        if epoch & 1 == 0 || !(14..=crate::frame::MAX_FRAME).contains(&bytes.len()) {
            return false;
        }
        self.purge(epoch);
        let Some(b) = self.filling.as_ref() else {
            return false;
        };
        if !b.ntb.fits(bytes.len()) {
            if !self.other.as_ref().is_some_and(|b| b.ntb.is_empty()) {
                return false;
            }
            core::mem::swap(&mut self.filling, &mut self.other);
        }
        let b = self.filling.as_mut().expect("one filling NTB");
        if b.ntb.is_empty() {
            b.epoch = epoch;
            b.ntb.reset(self.sequence, (self.limit)());
            self.sequence = self.sequence.wrapping_add(1);
        }
        let accepted = { b.ntb.push(bytes) };
        accepted
    }
    /// Whether admit() would take a valid frame of `length` bytes for `epoch` now.
    fn room(&self, length: usize, epoch: u32) -> bool {
        if self.epoch != epoch {
            return true; // admit() empties the NTBs of an older session first.
        }
        self.filling.as_ref().is_some_and(|b| b.ntb.fits(length))
            || self.other.as_ref().is_some_and(|b| b.ntb.is_empty())
    }
    fn take(&mut self) -> Option<&'static mut Buffer> {
        // A rotated full NTB is older than the partially filled one.
        if self.other.as_ref().is_some_and(|b| !b.ntb.is_empty()) {
            return self.other.take();
        }
        if !self.filling.as_ref().is_some_and(|b| !b.ntb.is_empty()) {
            return None;
        }
        let out = self.filling.take();
        self.filling = self.other.take();
        out
    }
}
pub(crate) struct Queue {
    buffers: Mutex<NoopRawMutex, RefCell<Buffers>>,
    changed: Signal<NoopRawMutex, ()>,
    // A bridge's physical owner keeping a frame until an NTB comes back (hold).
    space: AtomicWaker,
    pool: &'static crate::frame_pool::Pool,
    stats: &'static crate::forward::PortStats,
}
impl Queue {
    /// `limit` gives the host's NTB bounds (cdc_ncm::in_ntb_limit on the board).
    pub fn with_buffers(
        pool: &'static crate::frame_pool::Pool,
        a: &'static mut Buffer,
        b: &'static mut Buffer,
        limit: fn() -> InLimit,
        stats: &'static crate::forward::PortStats,
    ) -> Self {
        Self {
            buffers: Mutex::new(RefCell::new(Buffers {
                filling: Some(a),
                other: Some(b),
                epoch: 0,
                sequence: 0,
                limit,
                refused: None,
            })),
            changed: Signal::new(),
            space: AtomicWaker::new(),
            pool,
            stats,
        }
    }
    #[cfg(test)]
    pub fn with_pool(pool: &'static crate::frame_pool::Pool) -> Self {
        Self::with_limit(pool, || InLimit::MAX)
    }
    #[cfg(test)]
    pub fn with_limit(pool: &'static crate::frame_pool::Pool, limit: fn() -> InLimit) -> Self {
        Self::with_buffers(
            pool,
            Box::leak(Box::new(Buffer::new())),
            Box::leak(Box::new(Buffer::new())),
            limit,
            Box::leak(Box::new(crate::forward::PortStats::new())),
        )
    }
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_pool(crate::frame_pool::test_pool())
    }
    #[cfg(test)]
    pub fn try_send(
        &self,
        packet: crate::forward::Packet,
    ) -> Result<(), embassy_sync::channel::TrySendError<crate::forward::Packet>> {
        if self
            .try_send_bytes(packet.frame.data(), packet.epoch)
            .is_ok()
        {
            Ok(())
        } else {
            Err(embassy_sync::channel::TrySendError::Full(packet))
        }
    }
    pub fn pool(&self) -> &'static crate::frame_pool::Pool {
        self.pool
    }
    #[cfg(test)]
    pub fn stats(&self) -> &crate::forward::PortStats {
        self.stats
    }
    pub fn purge(&self, epoch: u32) {
        self.buffers.lock(|c| c.borrow_mut().purge(epoch));
    }
    pub fn try_send_bytes(&self, bytes: &[u8], epoch: u32) -> Result<(), ()> {
        let accepted = self.buffers.lock(|c| c.borrow_mut().admit(bytes, epoch));
        if accepted {
            self.changed.signal(());
            Ok(())
        } else {
            Err(())
        }
    }
    pub fn try_send_slot(
        &self,
        packet: crate::forward::SlotPacket,
    ) -> Result<(), embassy_sync::channel::TrySendError<crate::forward::SlotPacket>> {
        if self
            .try_send_bytes(packet.frame.data(), packet.epoch)
            .is_ok()
        {
            Ok(())
        } else {
            Err(embassy_sync::channel::TrySendError::Full(packet))
        }
    }
    /// Whether a bridge's frame of `length` bytes for `epoch` (None: no open session) must
    /// wait: it does not fit now, and the queue first refused it less than RETENTION_MS ago.
    /// Past that, no frame waits until the queue has room again. `cx` is woken when the
    /// sender gives an NTB back; only the bridge's one physical owner calls this.
    pub fn hold(
        &self,
        cx: &mut core::task::Context<'_>,
        length: usize,
        epoch: Option<u32>,
        now: u64,
    ) -> bool {
        self.space.register(cx.waker());
        self.buffers.lock(|c| {
            let mut b = c.borrow_mut();
            let room = epoch.is_none_or(|epoch| b.room(length, epoch));
            let (since, waiting) = match b.refused {
                _ if room => {
                    if let Some((since, true)) = b.refused.take() {
                        self.stats.hold_finished(now.saturating_sub(since));
                    }
                    return false;
                }
                Some(refused) => refused,
                None => (now, false),
            };
            let wait = now.saturating_sub(since) < crate::forward::RETENTION_MS;
            if wait && !waiting {
                self.stats.hold_started();
            } else if waiting && !wait {
                self.stats.hold_finished(now.saturating_sub(since));
                self.stats.hold_expired();
            }
            b.refused = Some((since, wait));
            wait
        })
    }
    /// The owner of the waiting frame stopped on a fault; its recovery drains or drops the
    /// frame, so the wait ends here. The queue still counts as refusing since then.
    pub fn hold_ended(&self, now: u64) {
        self.buffers.lock(|c| {
            let mut b = c.borrow_mut();
            if let Some((since, true)) = b.refused {
                self.stats.hold_finished(now.saturating_sub(since));
                b.refused = Some((since, false));
            }
        })
    }
    #[cfg(any(test, feature = "mac-port"))]
    pub fn is_full(&self) -> bool {
        self.buffers.lock(|c| {
            let s = c.borrow();
            !s.filling.as_ref().is_some_and(|b| b.ntb.fits(14))
                && !s.other.as_ref().is_some_and(|b| b.ntb.is_empty())
        })
    }
    pub fn try_take(&self) -> Option<Transmission<'_>> {
        self.buffers
            .lock(|c| c.borrow_mut().take())
            .map(|buffer| Transmission {
                home: self,
                buffer: Some(buffer),
            })
    }
    pub async fn receive(&self) -> Transmission<'_> {
        loop {
            if let Some(b) = self.try_take() {
                return b;
            }
            self.changed.wait().await;
        }
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.buffers.lock(|c| {
            let s = c.borrow();
            s.filling.as_ref().map_or(0, |b| b.ntb.count())
                + s.other.as_ref().map_or(0, |b| b.ntb.count())
        })
    }
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    #[cfg(test)]
    pub fn resident(&self) -> usize {
        self.buffers.lock(|c| {
            let s = c.borrow();
            usize::from(s.filling.is_some()) + usize::from(s.other.is_some())
        })
    }
}
pub(crate) struct Transmission<'a> {
    home: &'a Queue,
    buffer: Option<&'static mut Buffer>,
}
impl Transmission<'_> {
    pub fn epoch(&self) -> u32 {
        self.buffer.as_ref().expect("owned NTB").epoch
    }
    pub fn ntb(&self) -> &TransmitNtb {
        &self.buffer.as_ref().expect("owned NTB").ntb
    }
}
impl AsRef<[u8]> for Transmission<'_> {
    fn as_ref(&self) -> &[u8] {
        self.ntb().bytes()
    }
}
impl Drop for Transmission<'_> {
    fn drop(&mut self) {
        if let Some(b) = self.buffer.take() {
            b.clear();
            self.home.buffers.lock(|c| {
                let s = &mut *c.borrow_mut();
                if s.filling.is_none() {
                    s.filling = Some(b);
                } else {
                    assert!(s.other.is_none(), "two NTBs returned once");
                    s.other = Some(b);
                }
            });
            self.home.changed.signal(());
            self.home.space.wake();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn word(bytes: &[u8], at: usize) -> usize {
        u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap()) as usize
    }
    #[test]
    fn one_large_frame_and_thirty_two_small_frames_have_the_expected_layout() {
        for lengths in [vec![1514], vec![60; 32]] {
            let q = Queue::new();
            for (i, n) in lengths.iter().enumerate() {
                assert!(q.try_send_bytes(&vec![i as u8 + 1; *n], 3).is_ok());
            }
            let b = q.try_take().unwrap();
            let bytes = b.ntb().bytes();
            assert_eq!(&bytes[..6], b"NCMH\x0c\0");
            assert_eq!(&bytes[12..16], b"NCM0");
            assert_eq!(word(bytes, 8), bytes.len());
            assert_eq!(word(bytes, 10), 12);
            assert_eq!(word(bytes, 16), 140);
            let mut start = 152;
            for (i, n) in lengths.iter().enumerate() {
                assert_eq!(word(bytes, 20 + i * 4), start);
                assert_eq!(word(bytes, 22 + i * 4), *n);
                assert_eq!(&bytes[start..start + n], &vec![i as u8 + 1; *n]);
                start += (n + 3) & !3;
            }
            assert_eq!(word(bytes, 20 + lengths.len() * 4), 0);
            assert_eq!(word(bytes, 22 + lengths.len() * 4), 0);
            assert_eq!(bytes.len(), start);
            assert_eq!(q.resident(), 1);
            drop(b);
            assert_eq!(q.resident(), 2);
        }
    }
    #[test]
    fn full_buffers_refuse_immediately_and_rotate_in_fifo_order() {
        let q = Queue::new();
        for tag in 1..=4 {
            assert!(q.try_send_bytes(&[tag; 1514], 3).is_ok());
        }
        assert!(q.try_send_bytes(&[99; 1514], 3).is_err());
        let first = q.try_take().unwrap();
        assert_eq!(first.ntb().bytes()[152], 1);
        assert_eq!(first.ntb().count(), 2);
        assert!(q.try_send_bytes(&[99; 1514], 3).is_err());
        drop(first);
        assert!(q.try_send_bytes(&[5; 1514], 3).is_ok());
        let second = q.try_take().unwrap();
        assert_eq!(second.ntb().bytes()[152], 3);
        drop(second);
        let third = q.try_take().unwrap();
        assert_eq!(third.ntb().bytes()[152], 5);
        drop(third);
        assert_eq!(q.resident(), 2);
        assert!(q.is_empty());
    }
    #[test]
    fn producer_can_fill_other_ntb_without_touching_the_owned_transfer() {
        let q = Queue::new();
        q.try_send_bytes(&[3; 1514], 3).unwrap();
        let a = q.try_take().unwrap();
        let saved = a.ntb().bytes().to_vec();
        for _ in 0..32 {
            q.try_send_bytes(&[4; 60], 3).unwrap();
        }
        assert!(q.try_send_bytes(&[4; 60], 3).is_err());
        assert_eq!(a.ntb().bytes(), saved);
        let b = q.try_take().unwrap();
        assert!(!core::ptr::eq(a.ntb(), b.ntb()));
        assert_eq!(q.resident(), 0);
        assert!(q.try_send_bytes(&[5; 60], 3).is_err());
        drop(a);
        drop(b);
        assert_eq!(q.resident(), 2);
    }
    #[test]
    fn session_purge_only_touches_resident_buffers_and_both_return_on_cancellation() {
        for reverse in [false, true] {
            let q = Queue::new();
            for _ in 0..64 {
                q.try_send_bytes(&[3; 60], 3).unwrap();
            }
            let a = q.try_take().unwrap();
            let b = q.try_take().unwrap();
            assert_eq!(q.resident(), 0);
            q.purge(5);
            assert_eq!(a.epoch(), 3);
            assert_eq!(b.epoch(), 3);
            if reverse {
                drop(a);
                drop(b);
            } else {
                drop(b);
                drop(a);
            }
            assert_eq!(q.resident(), 2);
            assert!(q.is_empty());
            q.try_send_bytes(&[5; 60], 5).unwrap();
            q.purge(7);
            assert!(q.is_empty());
            q.try_send_bytes(&[7; 60], 7).unwrap();
            let fresh = q.try_take().unwrap();
            assert_eq!(fresh.epoch(), 7);
            assert_eq!(fresh.ntb().bytes()[152], 7);
            drop(fresh);
            assert_eq!(q.resident(), 2);
        }
    }
}

//! One linear MAC owner. A queued TX stays queued until DMA can accept it.
use crate::{forward::Port, routing::Upstream, usb_session::Session};
use core::{
    future::poll_fn,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    task::{Context, Poll},
};
use embassy_futures::select::{Either, select};
use embassy_sync::waitqueue::AtomicWaker;

// Frames per batch, so other port tasks run between receive batches.
pub(crate) const RX_POLL_BUDGET: usize = 4;

// Keep the published counter order shared with rmii_runtime.
const TX_FRAMES: usize = 0;
pub(crate) const RX_FORWARDED: usize = 1;
/// Frames shorter than an Ethernet header or longer than MAX_FRAME, dropped.
const RX_INVALID: usize = 2;
pub(crate) const RX_DROPPED: usize = 3;
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error {
    Hardware(u32),
}

/// Carrier published by the PHY task. Every publication also wakes the MAC owner,
/// so its fault checks keep the PHY's cadence when no frame arrives, and a bridge gives
/// up a frame kept past RETENTION_MS at most one PHY period (250 ms) later.
pub(crate) struct Link {
    up: AtomicBool,
    waker: AtomicWaker,
}
impl Link {
    pub(crate) const fn new(up: bool) -> Self {
        Self {
            up: AtomicBool::new(up),
            waker: AtomicWaker::new(),
        }
    }
    pub(crate) fn get(&self) -> bool {
        self.up.load(Relaxed)
    }
    pub(crate) fn publish(&self, up: bool) {
        self.up.store(up, Relaxed);
        self.waker.wake();
    }
}
pub(crate) trait Hardware {
    fn register(&mut self, cx: &mut Context<'_>);
    fn transmit(&mut self, cx: &mut Context<'_>, frame: &[u8]) -> bool;
    fn receive<R>(&mut self, cx: &mut Context<'_>, consume: impl FnOnce(&[u8]) -> R) -> Option<R>;
    /// The length of the next received frame, which stays in its descriptor.
    fn ready_len(&mut self, cx: &mut Context<'_>) -> Option<usize>;
    fn tx_ready(&mut self, _cx: &mut Context<'_>) -> bool {
        true
    }
    fn tx_blocked(&mut self) {}
    fn set_link(&mut self, _up: bool) {}
    fn failure(&mut self) -> Option<Error> {
        None
    }
}

/// OWN is returned by Hardware::receive before this synchronous call returns.
/// There is no private RX copy, sink retry, or await while a descriptor is owned.
/// A bridge leaves a frame the USB cannot take yet in its descriptor (Upstream::hold); past
/// RETENTION_MS it is dropped at the next MAC event or PHY publication.
fn receive(
    mac: &mut impl Hardware,
    cx: &mut Context<'_>,
    sink: &impl Upstream,
    session: &Session,
    now: u64,
    counts: &mut [u32; 4],
) -> bool {
    // Bridges only: the switch's frame path does without this look-ahead.
    if !cfg!(switching)
        && let Some(length) = mac.ready_len(cx)
        && (14..=crate::frame::MAX_FRAME).contains(&length)
        && sink.hold(cx, length, session, now)
    {
        return false;
    }
    mac.receive(cx, |bytes| {
        // The MAC hands over frames as long as its buffers: one longer than an Ethernet frame,
        // or a runt, comes from the wire and is counted, never forwarded.
        if !(14..=crate::frame::MAX_FRAME).contains(&bytes.len()) {
            counts[RX_INVALID] = counts[RX_INVALID].wrapping_add(1);
        } else {
            deliver_bytes(bytes, sink, session, now, counts);
        }
    })
    .is_some()
}

/// The forwarding policy, applied before OWN goes back to the DMA.
fn deliver_bytes(
    bytes: &[u8],
    sink: &impl Upstream,
    session: &Session,
    now: u64,
    counts: &mut [u32; 4],
) {
    match sink.submit_bytes(
        bytes,
        session.active(),
        session.current(),
        session.active() == session.current(),
        now,
    ) {
        Ok(true) => counts[RX_FORWARDED] = counts[RX_FORWARDED].wrapping_add(1),
        Err(()) => counts[RX_DROPPED] = counts[RX_DROPPED].wrapping_add(1),
        Ok(false) => {}
    }
}

pub(crate) async fn run<const R: usize, const N: usize>(
    mac: &mut impl Hardware,
    session: &Session,
    tx_queue: &Port<'_, N>,
    sink: &impl Upstream,
    link: &Link,
    now: impl Fn() -> u64,
    publish: impl Fn([u32; 4]),
) -> Error {
    assert!(R > 0 && R <= 8);
    let mut sessions = session.subscribe();
    // Apply the initial state below; only later session edits need a wake-up.
    let _ = sessions.try_get();
    let mut counts = [0u32; 4];
    // A physical frame can outlive a USB session; routing retires only its USB copy. At boot
    // or after a MAC recovery, frames already queued are sent.
    tx_queue.bind_epoch(crate::forward::PHYSICAL_EPOCH);
    loop {
        let event = select(
            sessions.changed(),
            poll_fn(|cx| {
                mac.register(cx);
                link.waker.register(cx.waker());
                let up = link.get();
                mac.set_link(up);
                sink.link(up);
                tx_queue.set_available(up);
                if let Some(error) = mac.failure() {
                    return Poll::Ready(Err(error));
                }
                // Maintenance precedes the whole bounded batch; no await or
                // session change splits it.

                let timestamp = { now() };
                // Each pass over the rings, busy or idle, is the MAC owner's progress.
                crate::system::progress(crate::system::Owner::T1lMac, timestamp as u32);
                let mut work = false;
                for _ in 0..RX_POLL_BUDGET {
                    // RX first, even when TX has no descriptor or USB is full.
                    let mut progressed = receive(mac, cx, sink, session, timestamp, &mut counts);
                    if up && mac.tx_ready(cx) {
                        if let Some(pending) = tx_queue.take(session.active()) {
                            // Only this owner claims TX, with no await since the probe. The
                            // driver can still reset the MAC in between (an RX overflow): a
                            // reset that has not completed leaves no descriptor, and the frame
                            // is lost like the ones the reset empties from the ring.
                            if mac.transmit(cx, pending.frame.data()) {
                                counts[TX_FRAMES] = counts[TX_FRAMES].wrapping_add(1);
                            }
                            progressed = true;
                        } else {
                            let _ = tx_queue.poll_ready(cx);
                        }
                    } else if up && !tx_queue.is_empty() {
                        mac.tx_blocked();
                    }
                    work |= progressed;
                    if !progressed {
                        break;
                    }
                }
                if work {
                    Poll::Ready(Ok(()))
                } else {
                    Poll::Pending
                }
            }),
        )
        .await;
        {
            publish(counts);
        }
        if let Either::Second(Err(error)) = event {
            // The MAC reset that follows drops a frame kept in its descriptor.
            sink.hold_ended(now());
            return error;
        }
        // Ready MAC traffic must return to the executor after this budget.
        embassy_futures::yield_now().await;
    }
}

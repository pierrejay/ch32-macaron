//! USB owns its NTB until each selected copy is admitted or explicitly dropped.
use crate::{
    forward::{Admission, Destination, RETENTION_MS, SlotPacket},
    frame_pool::NotifyFree,
    routing::Router,
    usb_session::Session,
};
use core::future::poll_fn;
use embassy_futures::select::{Either3, select, select3};
use embassy_sync::{blocking_mutex::raw::NoopRawMutex, signal::Signal};
pub(crate) struct Releases(Signal<NoopRawMutex, ()>);
impl Releases {
    pub const fn new() -> Self {
        Self(Signal::new())
    }
    pub async fn wait(&self) {
        self.0.wait().await;
    }
}
impl NotifyFree for Releases {
    fn notify(&self) {
        self.0.signal(());
    }
}
pub(crate) trait Clock {
    fn now_ms(&self) -> u64;
    async fn until(&self, deadline: u64);
}
/// Synchronous single-copy primitive; a refusal changes no counter or ownership.
pub(crate) fn try_send_bytes(
    port: &dyn Destination,
    bytes: &[u8],
    epoch: u32,
    current: u32,
) -> Admission {
    let status = port.status(epoch, current, crate::slot_port::is_broadcast(bytes));
    if status != Admission::Accepted {
        return status;
    }
    let Some(mut frame) = port.pool().allocate_tx() else {
        return Admission::Full;
    };
    assert!(frame.append(bytes));
    match port.offer_slot(SlotPacket { epoch, frame }, current) {
        Ok(()) => Admission::Accepted,
        Err((why, _)) => why,
    }
}
pub(crate) async fn forward(
    router: &Router,
    session: &Session,
    bytes: &[u8],
    epoch: u32,
    ports: &[(crate::port::Port, &dyn Destination)],
    freed: &Releases,
    clock: &impl Clock,
) {
    let plan = router.usb_plan(
        bytes,
        epoch,
        session.forwarding_epoch(),
        session.active() == epoch,
        clock.now_ms(),
    );
    // Additional mirrors are attempted once, before any primary Hold.
    for (_, port) in ports.iter().filter(|(id, _)| plan.mirror & id.bit() != 0) {
        let result = try_send_bytes(*port, bytes, epoch, session.forwarding_epoch());
        port.stats().rejected(result, false);
    }
    if plan.mask == 0 {
        return;
    }
    if plan.known_unicast {
        let Some((id, port)) = ports.iter().find(|(id, _)| plan.mask & id.bit() != 0) else {
            return;
        };
        let first = try_send_bytes(*port, bytes, epoch, session.forwarding_epoch());
        if first != Admission::Full {
            port.stats().rejected(first, false);
            return;
        }
        // RETENTION_MS from the port's first refusal since it last moved: nothing at all for
        // a port that let a frame expire and has moved nothing since. Every USB frame behind
        // this one waits with it.
        let started = clock.now_ms();
        let deadline = port.refused(started).saturating_add(RETENTION_MS);
        if deadline <= started {
            port.stats().rejected(Admission::Full, false);
            return;
        }
        port.stats().hold_started();
        // A broadcast (all frames take this path in a bridge) may also use the reserve.
        let broadcast = crate::slot_port::is_broadcast(bytes);
        let outcome = select3(session.invalidated(epoch), clock.until(deadline), async {
            loop {
                // Only a refused copy waits. Queue/link changes and TX-slot
                // release wake RX; its validated NTB remains in place.
                select(poll_fn(|cx| port.poll_changed(cx)), async {
                    if port.status(epoch, session.forwarding_epoch(), broadcast) == Admission::Full
                    {
                        poll_fn(|cx| port.poll_capacity(cx, epoch, broadcast)).await;
                    } else {
                        freed.wait().await;
                    }
                })
                .await;
                // An isolate, forward or mode command may have closed this path while the
                // copy waited: the routing decision is redone here, not reused.
                if !router.allows(crate::port::Port::Usb, *id) {
                    return None;
                }
                let admission = try_send_bytes(*port, bytes, epoch, session.forwarding_epoch());
                if admission != Admission::Full {
                    return Some(admission);
                }
                // Another frame took the place freed: the port refuses again from now.
                port.refused(clock.now_ms());
            }
        })
        .await;
        port.stats()
            .hold_finished(clock.now_ms().saturating_sub(started));
        match outcome {
            Either3::First(()) => port.stats().rejected(Admission::Stale, false),
            Either3::Second(()) => port.stats().hold_expired(),
            Either3::Third(Some(result)) => port.stats().rejected(result, false),
            // A configuration choice, not a loss: no drop is counted.
            Either3::Third(None) => {}
        }
    } else {
        // Reserve both fanout slots before admitting either. Each successful
        // copy then owns one independent slot; no refcount or replay after await.
        let mut copies: [Option<(&dyn Destination, SlotPacket)>; 2] = [None, None];
        for (i, (_, port)) in ports
            .iter()
            .filter(|(id, _)| plan.mask & id.bit() != 0)
            .enumerate()
        {
            assert!(i < 2);
            let status = port.status(
                epoch,
                session.forwarding_epoch(),
                crate::slot_port::is_broadcast(bytes),
            );
            if status != Admission::Accepted {
                port.stats().rejected(status, true);
                continue;
            }
            if let Some(mut frame) = port.pool().allocate_tx() {
                assert!(frame.append(bytes));
                copies[i] = Some((*port, SlotPacket { epoch, frame }));
            } else {
                port.stats().rejected(Admission::Full, true);
            }
        }
        for (port, packet) in copies.into_iter().flatten() {
            if let Err((why, _)) = port.offer_slot(packet, session.forwarding_epoch()) {
                port.stats().rejected(why, true);
            }
        }
    }
}

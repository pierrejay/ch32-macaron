//! The NCM receive and send tasks; the HAL ISR consumes hardware completions.
// `Aborted`: a host clear-halt cancelled the IN transfer in flight; the session stays open.
#[derive(Clone, Copy)]
pub(crate) enum SendCompletion {
    Sent,
    Aborted,
}

use core::sync::atomic::{AtomicU32, Ordering};
pub(crate) struct Traffic([AtomicU32; 3]);
pub(crate) static TRAFFIC: Traffic = Traffic::new();
impl Traffic {
    pub const fn new() -> Self {
        Self([const { AtomicU32::new(0) }; 3])
    }
    pub fn reset_stats(&self) {
        for value in &self.0 {
            value.store(0, Ordering::Relaxed);
        }
    }
    pub fn add(&self, index: usize, count: u32) {
        // One task writes each counter; no atomic RMW or critical section.
        self.0[index].store(
            self.0[index].load(Ordering::Relaxed).wrapping_add(count),
            Ordering::Relaxed,
        );
    }
    #[cfg(test)]
    pub fn snapshot(&self) -> [u32; 3] {
        core::array::from_fn(|i| self.0[i].load(Ordering::Relaxed))
    }
}

#[cfg(any(test, feature = "t1s", feature = "mac-port"))]
pub(crate) async fn receive<'d, D: embassy_usb::driver::Driver<'d>>(
    rx: &mut embassy_usb::class::cdc_ncm::Receiver<'d, D>,
    session: &crate::usb_session::Session,
    router: &crate::routing::Router,
    ports: &[(crate::port::Port, &dyn crate::forward::Destination)],
    traffic: &Traffic,
    freed: &crate::usb_ingress::Releases,
    clock: &impl crate::usb_ingress::Clock,
) -> ! {
    use embassy_futures::select::{Either, select};
    loop {
        let epoch = session.wait_candidate().await;
        if !matches!(
            select(session.invalidated(epoch), rx.wait_connection()).await,
            Either::Second(Ok(()))
        ) {
            continue;
        }
        if !session.mark_ready(epoch) {
            continue;
        }
        traffic.add(2, 1);
        // Each read and each Hold observes invalidation itself. Never cancel
        // the enclosing Hold before it can finish its accounting and release.
        loop {
            let bytes = match select(session.invalidated(epoch), rx.read_packet_ref()).await {
                Either::First(()) => break,
                Either::Second(Ok(bytes)) => bytes,
                Either::Second(Err(_)) => {
                    session.report_failure(epoch);
                    break;
                }
            };
            traffic.add(0, bytes.len() as u32);
            crate::usb_ingress::forward(router, session, bytes, epoch, ports, freed, clock).await;
            if session.active() != epoch {
                break;
            }
            embassy_futures::yield_now().await; // Per datagram, even with more in the NTB.
        }
        rx.discard_pending();
    }
}

#[cfg(any(test, feature = "t1s", feature = "mac-port"))]
pub(crate) async fn send(
    mut write: impl AsyncFnMut(
        crate::ntb_egress::Transmission<'static>,
    ) -> Result<SendCompletion, embassy_usb::driver::EndpointError>,
    session: &crate::usb_session::Session,
    queue: &'static crate::forward::Queue,
    traffic: &Traffic,
) -> ! {
    use embassy_futures::select::{Either, select};
    let mut sessions = session.subscribe();
    loop {
        queue.purge(session.active());
        let transfer = match select(sessions.changed(), queue.receive()).await {
            Either::First(_) => continue,
            Either::Second(buffer) => buffer,
        };
        let epoch = transfer.epoch();
        if epoch != session.active() || epoch == 0 {
            continue;
        }
        let bytes = transfer.ntb().payload_bytes();
        // The writer owns the lease: retiring its DMA precedes returning the NTB.
        completed(session, traffic, epoch, bytes, write(transfer)).await;
    }
}

#[cfg(any(test, feature = "t1s", feature = "mac-port"))]
async fn completed(
    session: &crate::usb_session::Session,
    traffic: &Traffic,
    epoch: u32,
    bytes: usize,
    write: impl core::future::Future<
        Output = Result<SendCompletion, embassy_usb::driver::EndpointError>,
    >,
) {
    use embassy_futures::select::{Either, select};
    match select(session.invalidated(epoch), write).await {
        Either::First(()) => {}
        Either::Second(Ok(SendCompletion::Sent)) => {
            traffic.add(1, bytes as u32);
        }
        Either::Second(Ok(SendCompletion::Aborted)) => {}
        Either::Second(Err(_)) => session.report_failure(epoch),
    }
}

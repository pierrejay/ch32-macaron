//! USB session generations: odd while the NCM data interface is usable, even otherwise.
//! Only the USB control task advances them; RX and TX observe or await invalidation.
use core::sync::atomic::{AtomicU32, Ordering};
use embassy_sync::{
    blocking_mutex::raw::NoopRawMutex,
    watch::{Receiver, Watch},
};
use embassy_usb::{Handler, driver::EndpointAddress, types::InterfaceNumber};

pub(crate) static SESSION: Session = Session::new();

/// Reports are scoped to the generation that produced the USB error. A late
/// error from a cancelled old future must never clear or poison a newer one.
pub(crate) struct EpochFailure(core::sync::atomic::AtomicU32);
impl EpochFailure {
    pub const fn new() -> Self {
        Self(core::sync::atomic::AtomicU32::new(0))
    }
    pub fn report(&self, epoch: u32, current: u32) {
        if epoch & 1 != 0 && epoch == current {
            self.0.store(epoch, Ordering::Relaxed);
        }
    }
    fn clear(&self) {
        self.0.store(0, Ordering::Relaxed);
    }
    pub fn applies(&self, epoch: u32) -> bool {
        epoch & 1 != 0 && self.0.load(Ordering::Relaxed) == epoch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SessionSnapshot {
    pub epoch: u32,
    pub ready: u32,
    pub failed: bool,
}

pub(crate) struct Session {
    epoch: AtomicU32,
    ready: AtomicU32,
    failure: EpochFailure,
    // OUT endpoint clear-halts, and the time of the last one (ms).
    out_clear: AtomicU32,
    out_clear_ms: AtomicU32,

    watch: Watch<NoopRawMutex, SessionSnapshot, 8>,
}
// SAFETY: SESSION is accessed only by the sole thread executor, never an ISR.
// USB Handler callbacks run inside UsbDevice::run. Other Session instances are
// local to that same executor (or to one native test); Watch is not cross-thread.
unsafe impl Sync for Session {}
impl Session {
    pub const fn new() -> Self {
        Self {
            epoch: AtomicU32::new(0),
            ready: AtomicU32::new(0),
            failure: EpochFailure::new(),
            out_clear: AtomicU32::new(0),
            out_clear_ms: AtomicU32::new(0),

            watch: Watch::new(),
        }
    }
    pub fn subscribe(&self) -> Receiver<'_, NoopRawMutex, SessionSnapshot, 8> {
        self.watch
            .receiver()
            .expect("more than eight session consumers")
    }
    fn publish(&self) {
        self.watch.sender().send(SessionSnapshot {
            epoch: self.current(),
            ready: self.active(),
            failed: self.failed(),
        });
    }
    pub fn current(&self) -> u32 {
        self.epoch.load(Ordering::Acquire)
    }
    pub fn out_clear_stats(&self) -> [u32; 2] {
        [
            self.out_clear.load(Ordering::Relaxed),
            self.out_clear_ms.load(Ordering::Relaxed),
        ]
    }
    pub fn reset_stats(&self) {
        self.out_clear.store(0, Ordering::Relaxed);
        self.out_clear_ms.store(0, Ordering::Relaxed);
    }
    fn record_out_clear(&self, now_ms: u32) {
        // A host EPIPE is not visible here. Count its recovery request, without
        // changing the session or claiming to have observed a bus STALL.
        self.out_clear.store(
            self.out_clear.load(Ordering::Relaxed).wrapping_add(1),
            Ordering::Relaxed,
        );
        self.out_clear_ms.store(now_ms, Ordering::Relaxed);
    }
    // Admission can resume after a cooperative yield. A same-generation USB
    // error must retire that copy even though changed() observes only epochs.
    // Readiness is acknowledged separately by the receive task.
    pub fn forwarding_epoch(&self) -> u32 {
        let current = self.current();
        if self.failure.applies(current) {
            0
        } else {
            current
        }
    }
    pub fn report_failure(&self, epoch: u32) {
        self.failure.report(epoch, self.current());
        self.publish();
    }
    // Called from many owners; one shared copy is smaller than inlining it each time.
    #[inline(never)]
    pub fn failed(&self) -> bool {
        self.failure.applies(self.current())
    }
    // RX acknowledges readiness; it cannot write/open the control generation.
    pub fn mark_ready(&self, epoch: u32) -> bool {
        if epoch & 1 == 0 || self.current() != epoch || self.failed() {
            return false;
        }
        self.ready.store(epoch, Ordering::Release);
        self.publish();
        true
    }
    #[inline(never)]
    pub fn active(&self) -> u32 {
        let current = self.current();
        if self.failed() {
            return 0;
        }

        if current & 1 != 0 && self.ready.load(Ordering::Acquire) == current {
            current
        } else {
            0
        }
    }
    fn advance(&self, open: bool) {
        let next = if open {
            self.current().wrapping_add(1) | 1
        } else {
            self.current().wrapping_add(2) & !1
        };
        // Revoke old acknowledgements/errors even when the u32 epoch wraps.
        // This control-owned operation cannot interleave another task.
        self.ready.store(0, Ordering::Release);
        self.failure.clear();
        self.epoch.store(next, Ordering::Release);
        self.publish();
    }
    #[cfg(test)]
    pub async fn wait_ready(&self) -> u32 {
        let mut updates = self.subscribe();
        loop {
            let epoch = self.active();
            if epoch != 0 {
                return epoch;
            }
            updates.changed().await;
        }
    }
    /// Control permits this candidate, but Receiver must still acknowledge its
    /// current connection. Suspend can leave NCM endpoints enabled: waiting on
    /// endpoint enable alone would spin on an even or failed Session generation.
    pub async fn wait_candidate(&self) -> u32 {
        let mut updates = self.subscribe();
        loop {
            let current = self.current();
            if current & 1 != 0 && !self.failed() {
                return current;
            }
            updates.changed().await;
        }
    }
    pub async fn invalidated(&self, epoch: u32) {
        let mut updates = self.subscribe();
        while self.current() == epoch && !self.failed() {
            updates.changed().await;
        }
    }
    #[cfg(test)]
    pub async fn changed(&self, epoch: u32) {
        let mut updates = self.subscribe();
        while self.current() == epoch {
            updates.changed().await;
        }
    }
}

pub(crate) struct UsbEvents<'a> {
    session: &'a Session,
    interface: InterfaceNumber,
    endpoints: [EndpointAddress; 2],
    configured: bool,
    alternate: bool,
    suspended: bool,
}
impl<'a> UsbEvents<'a> {
    pub fn new(
        session: &'a Session,
        interface: InterfaceNumber,
        endpoints: [EndpointAddress; 2],
    ) -> Self {
        Self {
            session,
            interface,
            endpoints,

            configured: false,
            alternate: false,
            suspended: false,
        }
    }

    fn reset_state(&mut self) {
        self.configured = false;
        self.alternate = false;
        self.suspended = false;
        self.update();
    }
    fn update(&self) {
        self.session
            .advance(self.configured && self.alternate && !self.suspended);
    }
}
impl Handler for UsbEvents<'_> {
    fn enabled(&mut self, enabled: bool) {
        if !enabled {
            self.reset_state();
        }
    }
    fn reset(&mut self) {
        self.reset_state();
    }
    fn suspended(&mut self, suspended: bool) {
        if self.suspended == suspended {
            return;
        }

        self.suspended = suspended;
        self.update();
    }
    fn configured(&mut self, configured: bool) {
        self.configured = configured;
        // SET_CONFIGURATION first returns the data interface to alternate 0, so the
        // session stays closed until the host selects alternate 1 again.
        self.update();
    }
    fn set_alternate_setting(&mut self, interface: InterfaceNumber, alternate: u8) {
        if interface == self.interface {
            self.alternate = alternate == 1;
            self.update();
        }
    }
    fn endpoint_stalled(&mut self, address: EndpointAddress, stalled: bool) {
        if self.endpoints.contains(&address) {
            // The endpoint owns halt recovery: neither halt nor clear-halt
            // changes NCM readiness or the FDB generation.
            if !stalled && !address.is_in() {
                self.session
                    .record_out_clear(crate::system::now_ms() as u32);
            }
        }
    }
}

#[cfg(test)]
mod clear_stats_tests {
    use super::*;
    #[test]
    fn out_clear_counts_only_recovery_and_keeps_session_and_last_time() {
        let s = Session::new();
        let epoch = s.current();
        s.record_out_clear(123);
        s.record_out_clear(456);
        assert_eq!(s.out_clear_stats(), [2, 456]);
        assert_eq!(s.current(), epoch);
        let mut events = UsbEvents::new(&s, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        events.endpoint_stalled(0x03.into(), true);
        events.endpoint_stalled(0x84.into(), false);
        events.endpoint_stalled(0x06.into(), false);
        assert_eq!(s.out_clear_stats(), [2, 456]);
        events.endpoint_stalled(0x03.into(), false);
        assert_eq!(s.out_clear_stats()[0], 3);
        assert_eq!(s.current(), epoch);
    }
}

#[cfg(test)]
mod generation_wrap_tests {
    use super::{Ordering, Session};
    #[test]
    fn wrap_revokes_old_ready_ack_and_old_transport_failure_before_reusing_epoch() {
        let session = Session::new();
        session.advance(true);
        assert_eq!(session.current(), 1);
        assert!(session.mark_ready(1));
        session.report_failure(1);
        assert!(session.failed());
        session.epoch.store(u32::MAX, Ordering::Relaxed);
        session.advance(false);
        assert_eq!(session.current(), 0);
        assert!(!session.failed());
        session.advance(true);
        assert_eq!(session.current(), 1);
        assert_eq!(session.ready.load(Ordering::Acquire), 0);
        assert!(!session.failed());
        assert_eq!(session.active(), 0);
        assert!(session.mark_ready(1));

        assert_eq!(session.active(), 1);
    }
}

#[cfg(test)]
mod endpoint_halt_tests {
    use super::*;
    #[test]
    fn clear_halt_preserves_ready_session_in_both_directions() {
        for endpoint in [0x03, 0x84] {
            let session = Session::new();
            let mut events =
                UsbEvents::new(&session, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
            events.configured(true);
            events.set_alternate_setting(InterfaceNumber(1), 1);
            let epoch = session.current();
            assert!(session.mark_ready(epoch));
            let ready = session.ready.load(Ordering::Acquire);
            events.endpoint_stalled(endpoint.into(), false);
            assert_eq!(
                session.current(),
                epoch,
                "clear-halt does not create a new USB session"
            );
            assert_eq!(session.ready.load(Ordering::Acquire), ready);
            events.endpoint_stalled(endpoint.into(), true);
            events.endpoint_stalled(endpoint.into(), false);
            assert_eq!(
                session.current(),
                epoch,
                "endpoint halt never purges the whole switch session"
            );
            assert!(!session.failed());
        }
    }
}

#[cfg(test)]
mod counter_reset_tests {
    use super::*;
    #[test]
    fn clearing_out_recovery_totals_preserves_the_live_session() {
        let s = Session::new();
        let mut events = UsbEvents::new(&s, InterfaceNumber(1), [0x03.into(), 0x84.into()]);
        events.configured(true);
        events.set_alternate_setting(InterfaceNumber(1), 1);
        assert!(s.mark_ready(s.current()));
        s.record_out_clear(123);
        let before = (s.current(), s.active(), s.failed());
        s.reset_stats();
        assert_eq!(s.out_clear_stats(), [0, 0]);
        assert_eq!((s.current(), s.active(), s.failed()), before);
    }
}

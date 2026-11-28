//! The T1S port lifecycle: bring-up, service, and after a fault withdraw, wait, reset and
//! resume. Recovery keeps the same device and never resends a partly sent frame.
use crate::{
    ncn_init::Report,
    routing::Upstream,
    slot_port,
    tc6_frames::{DataBuffers, Engine},
    tc6_owner,
    tc6_status::Diagnostic,
    usb_session::Session,
};
use core::cell::Cell;

pub(crate) trait Hardware: tc6_owner::Hardware {
    async fn initialize_in_place(
        &mut self,
        previous: Option<&Report>,
        plca: &[u32; 5],
    ) -> Result<Report, Diagnostic>;
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub attempts: u32,
    pub completed: u32,
    pub first_state: u32,
    pub first_detail: u32,
    pub last_ms: u32,
    pub max_ms: u32,
    pub tx_lost: u32,
    pub rx_aborted: u32,
    pub parity_bad: u32,
    pub header_bad: u32,
}
pub(crate) struct Published(Cell<Snapshot>);
impl Published {
    pub const fn new() -> Self {
        Self(Cell::new(Snapshot {
            attempts: 0,
            completed: 0,
            first_state: 0,
            first_detail: 0,
            last_ms: 0,
            max_ms: 0,
            tx_lost: 0,
            rx_aborted: 0,
            parity_bad: 0,
            header_bad: 0,
        }))
    }
    pub fn snapshot(&self) -> Snapshot {
        self.0.get()
    }
    fn fault(&self, Diagnostic { state, detail }: Diagnostic) {
        let mut value = self.0.get();
        if value.first_state == 0 {
            value.first_state = state;
            value.first_detail = detail;
        }
        self.0.set(value);
    }
    fn attempt(&self) {
        let mut value = self.0.get();
        value.attempts = value.attempts.wrapping_add(1);
        self.0.set(value);
    }
    fn completed(&self, elapsed: u64) {
        let mut value = self.0.get();
        value.completed = value.completed.wrapping_add(1);
        value.last_ms = elapsed.min(u64::from(u32::MAX)) as u32;
        value.max_ms = value.max_ms.max(value.last_ms);
        self.0.set(value);
    }
    fn traffic(&self, engine: &Engine) {
        let c = engine.counters();
        let mut value = self.0.get();
        value.tx_lost = c.tx_lost;
        value.rx_aborted = c.rx_aborted;
        value.parity_bad = c.parity_bad;
        value.header_bad = c.header_bad;
        self.0.set(value);
    }
}
fn withdraw<const N: usize>(
    tx_queue: &slot_port::Port<'_, N>,
    sink: &impl Upstream,
    control: &crate::plca::Control,
) {
    tx_queue.bind_epoch(0);
    tx_queue.set_available(false);
    sink.link(false);
    control.owner_stopped();
}
fn wanted(control: &crate::plca::Control) -> [u32; 5] {
    control.desired_words()
}

async fn bootstrap(
    hardware: &mut impl Hardware,
    previous: Option<&Report>,
    plca: &[u32; 5],
    mut progress: impl FnMut(),
) -> Result<Report, Diagnostic> {
    // The bring-up timeouts can add up to more than the watchdog allows the owner:
    // report progress meanwhile, without restarting or cancelling the attempt.
    let mut attempt = core::pin::pin!(hardware.initialize_in_place(previous, plca));
    loop {
        match embassy_futures::select::select(attempt.as_mut(), crate::system::after_ms(250)).await
        {
            embassy_futures::select::Either::First(result) => return result,
            embassy_futures::select::Either::Second(()) => progress(),
        }
    }
}

pub(crate) async fn run<const N: usize>(
    hardware: &mut impl Hardware,
    buffers: &mut DataBuffers,
    session: &Session,
    tx_queue: &slot_port::Port<'_, N>,
    sink: &impl Upstream,
    clock: &impl tc6_owner::Clock,
    control: &crate::plca::Control,
    mut publish: impl FnMut(u32, u32, &Engine, Option<&Report>),
) -> ! {
    let diagnostics = &control.recovery;
    let mut engine = Engine::with_pool(0, sink.pool());
    withdraw(tx_queue, sink, control);
    // Bring-up retries every 100 ms with no attempt limit, keeping the same device;
    // each attempt is bounded by its own timeouts.
    let bootstrap_started = hardware.now_ms();
    let mut report = loop {
        publish(Diagnostic::INITIALIZING, 0, &engine, None);
        match bootstrap(hardware, None, &wanted(control), || {
            publish(Diagnostic::INITIALIZING, 0, &engine, None)
        })
        .await
        {
            Ok(report) => break report,
            Err(cause) => {
                diagnostics.fault(cause);
                publish(cause.state, cause.detail, &engine, None);
            }
        }
        diagnostics.attempt();
        hardware.delay(100).await;
    };
    if diagnostics.snapshot().attempts != 0 {
        diagnostics.completed(hardware.now_ms().saturating_sub(bootstrap_started));
    }
    engine.restart_after_reset(((report.buffer_status >> 8) & 255) as u8);
    loop {
        control.apply_deferred_reset(&mut engine);
        diagnostics.traffic(&engine);
        publish(Diagnostic::RUNNING, 0, &engine, Some(&report));
        control.owner_ready();
        sink.link(true);
        let cause = match tc6_owner::run(
            hardware,
            &mut engine,
            buffers,
            session,
            tx_queue,
            sink,
            clock,
            control,
            |engine| {
                diagnostics.traffic(engine);
                publish(Diagnostic::RUNNING, 0, engine, None);
            },
        )
        .await
        {
            Err(cause) => cause,
            Ok(()) => unreachable!("permanent TC6 service returned"),
        };
        // The Flight and its DMA borrow have ended before these operations.
        engine.transport_failed();
        diagnostics.fault(cause);
        diagnostics.traffic(&engine);
        withdraw(tx_queue, sink, control);
        publish(cause.state, cause.detail, &engine, None);
        let started = hardware.now_ms();
        loop {
            diagnostics.attempt();
            publish(Diagnostic::RECOVERING, 0, &engine, None);
            hardware.delay(100).await;
            match bootstrap(hardware, Some(&report), &wanted(control), || {
                publish(Diagnostic::RECOVERING, 0, &engine, None)
            })
            .await
            {
                Ok(fresh) => {
                    report = fresh;
                    break;
                }
                Err(error) => {
                    diagnostics.fault(error);
                    publish(error.state, error.detail, &engine, None);
                }
            }
        }
        engine.restart_after_reset(((report.buffer_status >> 8) & 255) as u8);
        diagnostics.completed(hardware.now_ms().saturating_sub(started));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_cause_and_maximum_response_survive_later_failures() {
        let p = Published::new();
        p.fault(Diagnostic::new(Diagnostic::TRANSFER_FAILED, 7));
        p.attempt();
        p.fault(Diagnostic::new(Diagnostic::INIT_FAILED, 3));
        p.attempt();
        p.completed(404);
        let s = p.snapshot();
        assert_eq!(
            (
                s.first_state,
                s.first_detail,
                s.attempts,
                s.completed,
                s.last_ms
            ),
            (0x44, 7, 2, 1, 404)
        );
        assert_eq!(p.snapshot(), s);
    }
}

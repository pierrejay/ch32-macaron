//! The T1S owner loop: queues TX, runs TC6 data transactions and delivers RX.
//! A USB session change never cancels a transaction in flight.
use crate::{
    forward::SlotPacket,
    ncn_init::Port,
    routing::Upstream,
    slot_port,
    tc6_frames::{DataBuffers, Delivery, Engine, RxEvent},
    tc6_status::Diagnostic,
    usb_session::Session,
};
use core::{
    future::poll_fn,
    task::{Context, Poll, Waker},
};
use embassy_futures::{
    select::{select, select3},
    yield_now,
};

pub(crate) trait Hardware: Port {
    fn irq_asserted(&self) -> bool;
    async fn wait_irq_low(&mut self);
    async fn exchange(&mut self, tx: &[u8], rx: &mut [u8]) -> Result<(), Self::Error>;
}
pub(crate) trait Clock {
    fn now_us(&self) -> u64;
    async fn idle(&self);
}
fn deliver(sink: &impl Upstream, session: &Session, event: RxEvent, now: u64) -> Delivery {
    match event {
        RxEvent::DroppedHeader(header) => {
            // The routing still learns its source; no copy of a dropped frame is made.
            sink.observe_discarded_bytes(&header, now);
            Delivery::Full // Already counted by the assembler.
        }
        RxEvent::Frame(frame, started) => {
            // A bridge keeps a frame its USB cannot take yet (the run loop offers it again).
            let length = frame.data().len();
            if !cfg!(switching)
                && sink.hold(
                    &mut Context::from_waker(Waker::noop()),
                    length,
                    session,
                    now,
                )
            {
                return Delivery::Held(frame, started);
            }
            let usb_epoch = started;
            match sink.submit_slot(
                SlotPacket {
                    epoch: usb_epoch,
                    frame,
                },
                session.current(),
                session.active() == session.current(),
                now,
            ) {
                Ok(true) => Delivery::Sent,
                Ok(false) => Delivery::Rejected,
                Err(()) => Delivery::Full,
            }
        }
    }
}
/// One data transaction. The `Flight` borrow keeps control accesses out until every
/// returned chunk has been processed.
async fn transfer<H: Hardware>(
    hardware: &mut H,
    engine: &mut Engine,
    buffers: &mut DataBuffers,
    session: &Session,
    sink: &impl Upstream,
    clock: &impl Clock,
    control: &crate::plca::Control,
    publish: &mut impl FnMut(&Engine),
) -> Result<(), Diagnostic> {
    engine.set_receive_epoch(session.active());
    let flight = engine
        .prepare_flight(&mut buffers.tx.0)
        .map_err(|e| Diagnostic::new(Diagnostic::PREPARE_FAILED, e as u32))?;
    let n = flight.chunks() * crate::tc6_wire::CHUNK;
    hardware
        .exchange(&buffers.tx.0[..n], &mut buffers.rx.0[..n])
        .await
        .map_err(|_| Diagnostic::new(Diagnostic::TRANSFER_FAILED, 0))?; // Dropping the Flight fails the engine: acceptance is unknown.
    let returned = clock.now_us();
    flight
        .complete(
            &buffers.rx.0[..n],
            returned,
            || clock.now_us(),
            |event| deliver(sink, session, event, crate::system::ms(returned)),
        )
        .map_err(|e| Diagnostic::new(Diagnostic::COMPLETE_FAILED, e as u32))?;
    crate::tc6_status::service(hardware, engine).map_err(|e| e.diagnostic())?;
    serve_console(hardware, engine, control).await?;
    publish(engine);
    yield_now().await; // Yield after each transaction, even if nothing it awaited was pending.
    Ok(())
}

/// The console's queued request, if any. It only accesses registers, so it may also run
/// while a held frame keeps the rest of its batch in the receive buffer.
async fn serve_console<H: Hardware>(
    hardware: &mut H,
    engine: &mut Engine,
    control: &crate::plca::Control,
) -> Result<(), Diagnostic> {
    crate::plca::service(control, hardware, engine)
        .await
        .map_err(|e| {
            engine.transport_failed();
            Diagnostic::new(
                Diagnostic::PLCA_FAILED,
                (u32::from(e.partial) << 16) | e.register as u32,
            )
        })
}

/// Serves the port until a fault, which the caller recovers from.
pub(crate) async fn run<H: Hardware, const N: usize>(
    hardware: &mut H,
    engine: &mut Engine,
    buffers: &mut DataBuffers,
    session: &Session,
    tx_queue: &slot_port::Port<'_, N>,
    sink: &impl Upstream,
    clock: &impl Clock,
    control: &crate::plca::Control,
    publish: impl FnMut(&Engine),
) -> Result<(), Diagnostic> {
    let fault = serve(
        hardware, engine, buffers, session, tx_queue, sink, clock, control, publish,
    )
    .await;
    // The recovery drops a frame kept for the USB: its wait ends here.
    sink.hold_ended(crate::system::ms(clock.now_us()));
    fault
}

async fn serve<H: Hardware, const N: usize>(
    hardware: &mut H,
    engine: &mut Engine,
    buffers: &mut DataBuffers,
    session: &Session,
    tx_queue: &slot_port::Port<'_, N>,
    sink: &impl Upstream,
    clock: &impl Clock,
    control: &crate::plca::Control,
    mut publish: impl FnMut(&Engine),
) -> Result<(), Diagnostic> {
    let mut changes = session.subscribe();
    let mut tx_epoch = 0;
    // Physical ports run independently of USB; only their USB copies carry a session.
    tx_queue.bind_epoch(crate::forward::PHYSICAL_EPOCH);
    tx_queue.set_available(true);
    loop {
        // A frame the USB refused for now (bridges): until it is taken, the rest of its
        // batch stays unread and nothing is exchanged, so the MAC-PHY keeps its frames. A
        // session change or a freed NTB ends the wait; the idle timer keeps the heartbeat
        // and drops the frame once the USB has had no room for RETENTION_MS.
        // Console requests are still served, so no console command waits on the host.
        if let Some(length) = engine.held_len() {
            select3(
                poll_fn(|cx| {
                    let now = crate::system::ms(clock.now_us());
                    if sink.hold(cx, length, session, now) {
                        Poll::Pending
                    } else {
                        Poll::Ready(())
                    }
                }),
                changes.changed(),
                select(
                    clock.idle(),
                    control.wait_request(crate::system::ms(clock.now_us()) as u32),
                ),
            )
            .await;
            let now = crate::system::ms(clock.now_us());
            engine
                .release(
                    &buffers.rx.0,
                    || clock.now_us(),
                    |event| deliver(sink, session, event, now),
                )
                .map_err(|e| Diagnostic::new(Diagnostic::COMPLETE_FAILED, e as u32))?;
            // The chunks just read may ask for a status read, as after a transfer.
            crate::tc6_status::service(hardware, engine).map_err(|e| e.diagnostic())?;
            serve_console(hardware, engine, control).await?;
            publish(engine);
            if engine.held_len().is_some() {
                // A request left queued ends the next wait at once: let the USB run.
                yield_now().await;
                continue;
            }
        }
        if tx_epoch != crate::forward::PHYSICAL_EPOCH && tx_epoch != session.active() {
            engine.retire_usb_tx();
        }
        if !engine.tx_busy()
            && let Some(packet) = tx_queue.take(session.active())
        {
            tx_epoch = packet.epoch;
            assert!(engine.queue_slot(packet.frame).is_none());
        }
        let admin = control.has_request(|| crate::system::ms(clock.now_us()) as u32);
        if !engine.tx_busy()
            && engine.rx_available() == 0
            && !engine.needs_rx_probe()
            && !hardware.irq_asserted()
            && !admin
        {
            select(
                select3(
                    hardware.wait_irq_low(),
                    poll_fn(|cx| tx_queue.poll_ready(cx)),
                    changes.changed(),
                ),
                select(clock.idle(), async {
                    control
                        .wait_request(crate::system::ms(clock.now_us()) as u32)
                        .await;
                }),
            )
            .await;
            if tx_epoch != crate::forward::PHYSICAL_EPOCH && tx_epoch != session.active() {
                engine.retire_usb_tx();
            }
            if !engine.tx_busy()
                && let Some(packet) = tx_queue.take(session.active())
            {
                tx_epoch = packet.epoch;
                assert!(engine.queue_slot(packet.frame).is_none());
            }
        }
        transfer(
            hardware,
            engine,
            buffers,
            session,
            sink,
            clock,
            control,
            &mut publish,
        )
        .await?;
    }
}

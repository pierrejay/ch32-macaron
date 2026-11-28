//! The console over USB ACM. A USB reset, configuration change or suspend ends the
//! connection.
#[path = "response.rs"]
mod response;
use crate::{
    management::{self, Build, Parser},
    routing::Router,
};
use core::{cell::Cell, future::poll_fn, task::Poll};
use embassy_futures::select::{Either3, select, select3};
use embassy_sync::waitqueue::AtomicWaker;
use embassy_usb::{
    Handler,
    class::cdc_acm::{CdcAcmClass, ControlChanged, Sender},
    driver::Driver,
};
use management::{Console, Pages};

/// Separate from NCM's RX/TX waiters. Invalidating an ACM line never changes L2 policy.
pub struct Connection {
    generation: Cell<u32>,
    wake: AtomicWaker,
}
impl Connection {
    pub const fn new() -> Self {
        Self {
            generation: Cell::new(0),
            wake: AtomicWaker::new(),
        }
    }
    fn current(&self) -> u32 {
        self.generation.get()
    }
    fn invalidate(&self) {
        self.generation.set(self.current().wrapping_add(1));
        self.wake.wake();
    }
    async fn changed(&self, old: u32) {
        poll_fn(|cx| {
            self.wake.register(cx.waker());
            if self.current() != old {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await
    }
}
pub struct Control<'a> {
    connection: &'a Connection,
    labels: Option<(
        embassy_usb::types::StringIndex,
        embassy_usb::types::StringIndex,
    )>,
}
impl<'a> Control<'a> {
    pub fn new(connection: &'a Connection) -> Self {
        Self {
            connection,
            labels: None,
        }
    }
    pub fn set_labels(
        &mut self,
        ncm: embassy_usb::types::StringIndex,
        acm: embassy_usb::types::StringIndex,
    ) {
        self.labels = Some((ncm, acm));
    }
}
impl Handler for Control<'_> {
    fn control_in<'a>(
        &'a mut self,
        req: embassy_usb::control::Request,
        _: &'a mut [u8],
    ) -> Option<embassy_usb::control::InResponse<'a>> {
        use embassy_usb::control::{InResponse, Recipient, RequestType};
        // MS OS 2.0 descriptor request: our vendor code, wIndex 7 (MS_OS_20_DESCRIPTOR_INDEX).
        (req.request_type == RequestType::Vendor
            && req.recipient == Recipient::Device
            && req.request == crate::usb_msos::VENDOR_CODE
            && req.index == 7)
            .then_some(InResponse::Accepted(&crate::usb_msos::DESCRIPTOR))
    }

    fn get_string(&mut self, index: embassy_usb::types::StringIndex, _: u16) -> Option<&str> {
        let (ncm, acm) = self.labels?;
        if index == ncm {
            Some("CH32V307 NCM")
        } else if index == acm {
            Some("CH32V307 Diag Console")
        } else {
            None
        }
    }
    fn reset(&mut self) {
        management::usb::STATE.reset(crate::system::now_ms() as u32);
        self.connection.invalidate();
    }
    fn enabled(&mut self, enabled: bool) {
        management::usb::STATE.enabled(enabled);
        if !enabled {
            self.connection.invalidate();
        }
    }
    fn configured(&mut self, configured: bool) {
        management::usb::STATE.configured(configured);
        self.connection.invalidate();
    }
    fn suspended(&mut self, suspended: bool) {
        management::usb::STATE.suspended(suspended, crate::system::now_ms() as u32);
        // The controller may report cable loss as suspend without VBUS sensing.
        if suspended {
            self.connection.invalidate();
        }
    }
}

impl<'a, N: Fn() -> u32, M: Fn() -> crate::mac_diag::Snapshot, I: crate::settings_flash::Io>
    Console<'a, N, M, I>
{
    #[optimize(size)]
    async fn connect<'d, D: Driver<'d>>(
        &mut self,
        rx: &mut embassy_usb::class::cdc_acm::Receiver<'d, D>,
        control: &ControlChanged<'d>,
        connection: &Connection,
    ) -> Option<u32> {
        // A command cut by the previous connection may still finish in its owner.
        // Take that late reply before admitting a new connection.
        #[cfg(feature = "t1s")]
        self.plca.drain().await;
        #[cfg(feature = "t1l")]
        self.t1l.drain().await;
        rx.wait_connection().await;
        let generation = connection.current();
        if !control.dtr() {
            select(connection.changed(generation), control.control_changed()).await;
            return None;
        }
        Some(generation)
    }
    #[optimize(size)]
    async fn receive<'d, D: Driver<'d>>(
        &mut self,
        rx: &mut embassy_usb::class::cdc_acm::Receiver<'d, D>,
        control: &ControlChanged<'d>,
        connection: &Connection,
        generation: u32,
        packet: &mut [u8],
    ) -> Option<usize> {
        // A command that arrives together with a control request (DTR, line coding) may be
        // lost: the control change wins and the read is cancelled. spenetctl never sends right
        // after one; another client could lose that one command.
        match select3(
            connection.changed(generation),
            control.control_changed(),
            rx.read_packet(packet),
        )
        .await
        {
            Either3::Third(Ok(n)) => Some(n),
            _ => None,
        }
    }
    #[optimize(size)]
    async fn reply<'d, D: Driver<'d>>(
        &mut self,
        tx: &mut Sender<'d, D>,
        connection: &Connection,
        control: &ControlChanged<'d>,
        generation: u32,
        command: management::Command,
        pages: Pages,
        response: &mut management::Response,
    ) -> bool {
        for page in 0..pages.count() {
            pages.format(
                page,
                response,
                command,
                self.router,
                self.mac,
                &self.build,
                self.settings,
            );
            if !response::send(tx, control, connection, generation, response.bytes()).await {
                return false;
            }
        }
        true
    }
}
#[optimize(size)]
async fn admit(control: &ControlChanged<'_>, connection: &Connection, generation: u32) -> bool {
    if connection.current() != generation || !control.dtr() {
        return false;
    }
    // A DTR fall and rise coalesced between polls leaves dtr() high: consume the class's
    // change notification before parsing any buffered byte. The ready() arm keeps this to
    // one poll, with no yield between admission and the command's synchronous effects.
    if select(control.control_changed(), core::future::ready(()))
        .await
        .is_first()
    {
        return false;
    }
    true
}
/// Reads/writes are cancellable at USB/control boundaries. A reply cut by a
/// disconnect is not replayed to the next connection.
// Console work is cold and never runs in the frame forwarding path.
#[optimize(size)]
pub async fn run<'d, D: Driver<'d>, I: crate::settings_flash::Io>(
    acm: CdcAcmClass<'d, D>,
    router: &Router,
    connection: &Connection,
    session: &crate::usb_session::Session,
    mac: [u8; 6],
    build: Build<'_>,
    #[cfg(feature = "t1s")] plca: &crate::plca::Control,
    #[cfg(feature = "t1l")] t1l: &crate::t1l_control::Control,
    now_ms: impl Fn() -> u32,
    mac_snapshot: impl Fn() -> crate::mac_diag::Snapshot,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
    reboot: &crate::reboot::Reboot,
) -> ! {
    let mut console = Console {
        router,
        session,
        mac,
        build,
        #[cfg(feature = "t1s")]
        plca,
        #[cfg(feature = "t1l")]
        t1l,
        now_ms: &now_ms,
        mac_snapshot,
        settings,
        reboot,
    };
    let (mut tx, mut rx, control) = acm.split_with_control();
    let mut packet = [0u8; 512];
    let mut parser = Parser::new();
    let mut response: management::Response;
    loop {
        parser.reset();
        let Some(generation) = console.connect(&mut rx, &control, connection).await else {
            continue;
        };
        'connected: loop {
            let Some(n) = console
                .receive(&mut rx, &control, connection, generation, &mut packet)
                .await
            else {
                break;
            };
            for byte in &packet[..n] {
                if !admit(&control, connection, generation).await {
                    break 'connected;
                }
                let Some(command) = parser.push(*byte) else {
                    continue;
                };
                response = management::Response::empty();
                let pages = if let Some(error) = parser.error_reply(command) {
                    response = error;
                    Pages::Ready
                } else {
                    match select3(
                        connection.changed(generation),
                        control.control_changed(),
                        console.execute(command, &mut response),
                    )
                    .await
                    {
                        Either3::Third(reply) => reply,
                        _ => break 'connected,
                    }
                };
                if !console
                    .reply(
                        &mut tx,
                        connection,
                        &control,
                        generation,
                        command,
                        pages,
                        &mut response,
                    )
                    .await
                {
                    break 'connected;
                }
                // No command or router borrow survives this cooperative turn.
                embassy_futures::yield_now().await;
            }
            // Bound partial/overflow input to one USB packet per cooperative turn.
            embassy_futures::yield_now().await;
        }
    }
}

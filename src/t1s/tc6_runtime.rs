//! The T1S task: brings the MAC-PHY up, runs its owner and recovers it in place after a
//! fault, and publishes the state the console reads.
use crate::{
    ncn_device::{Device, Error as InitError},
    routing::Upstream,
    slot_port::Port as TxPort,
    tc6_frames::Engine,
    tc6_status::Diagnostic,
};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use embassy_time::Instant;

static STATE: AtomicU32 = AtomicU32::new(0); // written only by the T1S task
static DETAIL: AtomicU32 = AtomicU32::new(0);
static PHY: AtomicU32 = AtomicU32::new(0);
static TWEAK: AtomicU32 = AtomicU32::new(0);
static DIO: AtomicU32 = AtomicU32::new(0);
static INIT: AtomicU32 = AtomicU32::new(0);

pub(crate) fn identity() -> [u32; 4] {
    [
        PHY.load(Relaxed),
        TWEAK.load(Relaxed),
        DIO.load(Relaxed),
        INIT.load(Relaxed),
    ]
}
// Not inlined: the owner publishes from many places.
#[inline(never)]
fn publish(engine: &Engine, plca: &crate::plca::Control) {
    crate::system::progress(crate::system::Owner::T1s, crate::system::now_ms() as u32);
    plca.stats.publish(
        engine,
        STATE.load(Relaxed),
        DETAIL.load(Relaxed),
        crate::system::now_ms() as u32,
    );
}

fn fault(state: u32, detail: u32) {
    DETAIL.store(detail, Relaxed);
    STATE.store(state, Relaxed);
}

pub(crate) async fn run(
    device: Device,
    buffers: &mut crate::tc6_frames::DataBuffers,
    tx_queue: &TxPort<'_, { crate::slot_port::EGRESS_FRAMES }>,
    egress: &impl Upstream,
    plca: &crate::plca::Control,
) -> ! {
    STATE.store(Diagnostic::INITIALIZING, Relaxed);
    plca.stats
        .startup(Diagnostic::INITIALIZING, 0, crate::system::now_ms() as u32);
    let mut device = device;
    crate::tc6_recovery::run(
        &mut device,
        buffers,
        &crate::usb_session::SESSION,
        tx_queue,
        egress,
        &Clock,
        plca,
        |state, detail, engine, report| {
            fault(state, detail);
            if let Some(report) = report {
                PHY.store(report.phy, Relaxed);
                TWEAK.store(report.tweak, Relaxed);
                DIO.store(report.dio, Relaxed);
                INIT.store(
                    (report.reset_samples as u32) << 24 | (report.startup_replies & 0xffff),
                    Relaxed,
                );
            }
            publish(engine, plca);
        },
    )
    .await
}
impl crate::tc6_recovery::Hardware for Device {
    async fn initialize_in_place(
        &mut self,
        previous: Option<&crate::ncn_init::Report>,
        words: &[u32; 5],
    ) -> Result<crate::ncn_init::Report, Diagnostic> {
        let report = Device::initialize_in_place(self, previous, words)
            .await
            .map_err(|error| match error {
                InitError::Init(error) => Diagnostic::new(
                    Diagnostic::INIT_FAILED,
                    match error {
                        crate::ncn_init::Error::WrongId(id) => id,
                        crate::ncn_init::Error::Readback { map, address, .. } => {
                            ((map as u32) << 16) | address as u32
                        }
                        crate::ncn_init::Error::Io(_) => 1,
                        crate::ncn_init::Error::IdentityTimeout => 2,
                        crate::ncn_init::Error::ReadyTimeout => 3,
                        crate::ncn_init::Error::ResetLine => 4,
                    },
                ),
            })?;
        if report.status_at_reset & 0x40 == 0
            || report.reset_samples != 3
            || self.frequency() != 18_000_000
        {
            return Err(Diagnostic::new(
                Diagnostic::PROFILE_INVALID,
                report.status_at_reset,
            ));
        }
        Ok(report)
    }
}

struct Clock;
impl crate::tc6_owner::Clock for Clock {
    fn now_us(&self) -> u64 {
        Instant::now().as_micros()
    }
    async fn idle(&self) {
        crate::system::after_ms(50).await;
    }
}
impl crate::tc6_owner::Hardware for Device {
    fn irq_asserted(&self) -> bool {
        Device::irq_asserted(self)
    }
    fn wait_irq_low(&mut self) -> impl core::future::Future<Output = ()> {
        Device::wait_irq_low(self)
    }
    fn exchange(
        &mut self,
        tx: &[u8],
        rx: &mut [u8],
    ) -> impl core::future::Future<Output = Result<(), Self::Error>> {
        self.data_batch(tx, rx)
    }
}

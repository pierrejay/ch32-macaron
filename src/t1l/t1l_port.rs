//! The T1L port of a variant: its egress queue, its MAC owner and its PHY task.
use crate::usb_ncm::{Core, Exit, Frames, PortQueue};
use embassy_executor::Spawner;

/// The prepared T1L port; its MAC owner runs in its own task.
pub struct T1l {
    ingress: &'static PortQueue,
    parts: crate::board::RmiiParts,
    mac: [u8; 6],
}

impl T1l {
    /// Loads the saved T1L configuration and gives the settings store to the control.
    pub fn prepare(core: &Core, parts: crate::board::RmiiParts) -> Self {
        let control = crate::t1l_control::control();
        let _ = control.load(core.saved.t1l());
        control.bind_settings(core.settings);
        static mut STORAGE: crate::slot_port::Storage<{ crate::slot_port::EGRESS_FRAMES }> =
            crate::slot_port::Storage::new();
        static mut INGRESS: PortQueue = PortQueue::with_storage(
            unsafe { &*core::ptr::addr_of!(STORAGE) },
            crate::frame_pool::init(),
            &crate::forward::T1L_POLICY,
        );
        // SAFETY: prepared once, before any task; only shared access follows.
        let ingress = unsafe { &*core::ptr::addr_of!(INGRESS) };
        Self {
            ingress,
            parts,
            mac: core.mac,
        }
    }
    /// Where other ports send frames bound for T1L.
    pub fn exit(&self) -> Exit {
        Exit(crate::port::Port::T1l, self.ingress)
    }
    /// The MAC owner, for its port task; it starts the PHY task once both chips
    /// are initialized. `other` is the second physical port, if any.
    pub async fn run(
        self,
        spawner: Spawner,
        frames: Frames,
        other: Option<Exit>,
    ) -> core::convert::Infallible {
        let sink = crate::routing::PhysicalSink {
            router: frames.router,
            queue: frames.queue,
            port: crate::port::Port::T1l,
            other: other.map(|exit| exit.1),
        };
        start(self.parts, self.mac, self.ingress, &sink, spawner).await
    }
}

/// Both chips are set up before either service exists; then the MAC owner serves frames
/// and the PHY task follows the link.
async fn start(
    parts: crate::board::RmiiParts,
    mac: [u8; 6],
    tx_queue: &'static PortQueue,
    egress: &impl crate::routing::Upstream,
    spawner: Spawner,
) -> ! {
    use crate::{dp83::Error as Phy, rmii_device::Error, rmii_runtime as runtime};
    fn code(error: Error) -> (u32, u32) {
        match error {
            Error::AlreadyUsed => (0x12, 0),
            Error::Mac(error) => (0x11, crate::rmii_device::mac_error_code(error)),
            Error::Phy(error) => (
                0x10,
                match error {
                    Phy::WrongId(a, b) => (a as u32) << 16 | b as u32,
                    Phy::Readback { register, .. } | Phy::InvalidRead(register) => match register {
                        crate::dp83::Register::C22(reg) => reg as u32,
                        crate::dp83::Register::Mmd(dev, reg) => (dev as u32) << 16 | reg as u32,
                    },
                    Phy::Io(crate::mdio_c22::Error::NoTurnaround(v)) => 0x10000000 | v as u32,
                    Phy::Io(crate::mdio_c22::Error::Address) | Phy::Address => 1,
                    Phy::ResetTimeout => 2,
                },
            ),
        }
    }
    runtime::starting();
    let control = crate::t1l_control::control();
    let config = control.snapshot().wanted;
    // A PHY start that fails is reported, then tried again (see initialize_config).
    let retrying = |error| {
        let (state, detail) = code(error);
        runtime::retrying(state, detail);
    };
    let (device, report) =
        match crate::rmii_device::Device::initialize_config(parts, mac, config, retrying).await {
            Ok(value) => value,
            Err(error) => {
                let (state, detail) = code(error);
                runtime::failed(state, detail).await
            }
        };
    runtime::booted();
    // The audit's repair budget starts full.
    crate::rmii_recovery::STATS.set(crate::rmii_recovery::Counter::RepairLeft, 3);
    control.booted((report.id1 as u32) << 16 | report.id2 as u32);
    let (mac, bus) = device.into_parts();
    spawner.spawn(phy_task(bus, config).unwrap());
    runtime::serve(mac, tx_queue, egress).await
}

/// Carrier, profile audit and admin PHY commands, beside the MAC owner. A MAC
/// recovery does not interrupt them: MDIO uses its own pins, not the MAC.
#[embassy_executor::task]
async fn phy_task(mut bus: crate::mdio_gpio::Bus, config: crate::t1l_config::Config) -> ! {
    use embassy_time::{Instant, Timer};
    let control = crate::t1l_control::control();
    let mut link_cache = crate::dp83::LinkCache::new();
    let mut profile = crate::dp83::Profile::with_config(crate::system::now_ms(), config);
    let mut observer = crate::t1l_control::Observer::new(crate::system::now_ms());
    let mut carrier_due = crate::system::now_ms();
    let mut up = false;
    loop {
        crate::system::progress(crate::system::Owner::T1lPhy, crate::system::now_ms() as u32);
        let now = crate::system::now_ms();
        if now >= carrier_due {
            carrier_due = now.saturating_add(250);
            let observation = crate::mdio_c22::read_cooperative(&mut bus, 0, 0x10).await;
            up = link_cache.sample(
                crate::system::now_ms(),
                observation,
                &crate::rmii_recovery::STATS,
            );
        }
        // Published every turn: the MAC owner also runs its fault checks on this wake.
        // 10BASE-T1L is always full duplex.
        crate::rmii_runtime::publish_link(up, true);
        control
            .service(&mut bus, &mut profile, &crate::rmii_recovery::STATS)
            .await;
        observer
            .step(
                &mut bus,
                control,
                &mut profile,
                &crate::rmii_recovery::STATS,
                crate::system::now_ms(),
                up,
                link_cache.valid(crate::system::now_ms()),
            )
            .await;
        embassy_futures::select::select(
            Timer::at(Instant::from_millis(carrier_due.min(observer.deadline()))),
            control.wait_request(),
        )
        .await;
    }
}

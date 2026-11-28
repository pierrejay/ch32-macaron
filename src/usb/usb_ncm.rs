//! The parts every variant shares: the USB device and its classes, the router,
//! settings, reboot, the forwarding queues and their tasks. Each variant's main
//! prepares its ports with `t1s_port` / `t1l_port` and runs one task per port.
use crate::static_cell::StaticCell;
use ch32_hal::usb::EndpointDataBuffer512;
use ch32_hal::usbhs::{Driver, InterruptHandler, WakeupInterruptHandler};
use ch32_hal::{bind_interrupts, peripherals};
use embassy_executor::Spawner;
type UsbDriver = Driver<'static, peripherals::USBHS, 7, 512>;
type Acm = cdc_acm::CdcAcmClass<'static, UsbDriver>;
type Settings =
    crate::settings_runtime::RuntimeSettings<crate::settings_flash::hardware::Mmio<'static>>;
/// A physical port's egress queue, fed by USB and the other physical port.
pub(crate) type PortQueue = crate::slot_port::Port<'static, { crate::slot_port::EGRESS_FRAMES }>;

use embassy_usb::class::{cdc_acm, cdc_ncm};
use embassy_usb::{Builder, Config};

bind_interrupts!(struct Irqs {
    USBHS => InterruptHandler<peripherals::USBHS>;
    USBHS_WKUP => WakeupInterruptHandler<peripherals::USBHS>;
});

use crate::ncm_tasks::TRAFFIC;

/// What the variant's ports need from the shared core.
pub struct Core {
    pub(crate) mac: [u8; 6],
    pub(crate) router: &'static crate::routing::Router,
    pub(crate) settings: &'static Settings,
    /// The saved settings the T1L and T1S ports start from; the internal PHY has none.
    #[cfg(any(feature = "t1l", feature = "t1s"))]
    pub(crate) saved: crate::settings::format::Config,
    pub(crate) queue: &'static crate::forward::Queue,
    reboot: &'static crate::reboot::Reboot,
    admin_connection: &'static crate::admin_usb::Connection,
    releases: &'static crate::usb_ingress::Releases,
    acm: Acm,
    rx: &'static mut cdc_ncm::Receiver<'static, UsbDriver>,
}

/// What the port tasks of a variant share.
#[derive(Clone, Copy)]
pub struct Frames {
    pub(crate) router: &'static crate::routing::Router,
    pub(crate) queue: &'static crate::forward::Queue,
}
impl Core {
    pub fn frames(&self) -> Frames {
        Frames {
            router: self.router,
            queue: self.queue,
        }
    }
}

/// Where frames bound for one physical port are queued.
#[derive(Clone, Copy)]
pub struct Exit(
    pub(crate) crate::port::Port,
    pub(crate) &'static dyn crate::forward::Destination,
);
impl Exit {
    fn route(self) -> (crate::port::Port, &'static dyn crate::forward::Destination) {
        (self.0, self.1)
    }
}

/// Settings, router, reboot and USB, with their tasks. The ports come after.
pub fn start(
    spawner: Spawner,
    p: crate::board::UsbParts,
    id: crate::boot::Identity,
    product: crate::boot::Product,
) -> Core {
    let crate::boot::Identity { mac, serial } = id;
    let crate::boot::Product {
        heartbeat,
        settings: boot,
    } = product;
    let saved = boot.policy().config();
    let (_, runtime_settings) = boot.into_runtime();
    let mac = crate::mac_control::boot(mac, saved.mac());
    static mut ROUTER: crate::routing::Router = crate::routing::Router::new();
    // SAFETY: initialize before spawning; only shared synchronous access follows.
    let router = unsafe { &mut *core::ptr::addr_of_mut!(ROUTER) };
    router.apply_boot(crate::settings::Policy::from_config(saved));
    let router: &'static crate::routing::Router = router;
    static SETTINGS: StaticCell<Settings> = StaticCell::new();
    let settings: &'static Settings = SETTINGS.init_with(|| runtime_settings);
    spawner.spawn(save_task(settings).unwrap());
    static REBOOT: StaticCell<crate::reboot::Reboot> = StaticCell::new();
    let reboot: &'static crate::reboot::Reboot = REBOOT.init_with(crate::reboot::Reboot::new);
    spawner.spawn(reboot_task(reboot, settings).unwrap());
    static ADMIN_CONNECTION: StaticCell<crate::admin_usb::Connection> = StaticCell::new();
    let admin_connection: &'static crate::admin_usb::Connection =
        ADMIN_CONNECTION.init_with(crate::admin_usb::Connection::new);

    // SAFETY: start() cannot run twice (the StaticCells above assert), so this is the only
    // reference; the driver and its ISR then use these buffers for DMA.
    static mut EP_BUFFERS: [EndpointDataBuffer512; 7] = [const { EndpointDataBuffer512::new() }; 7];
    let ep_buffers = unsafe { &mut *core::ptr::addr_of_mut!(EP_BUFFERS) };
    let UsbOwners {
        usb,
        acm,
        tx,
        rx,
        notifications,
    } = init_usb(p, ep_buffers, mac, serial, admin_connection);
    let (queue, releases) = init_forwarding();
    spawner.spawn(maintenance_task(heartbeat, router, notifications.link_state()).unwrap());
    spawner.spawn(usb_task(usb).unwrap());
    spawner.spawn(notifications_task(notifications).unwrap());
    spawner.spawn(send_task(tx, queue).unwrap());
    Core {
        mac,
        router,
        settings,
        #[cfg(any(feature = "t1l", feature = "t1s"))]
        saved,
        queue,
        reboot,
        admin_connection,
        releases,
        acm,
        rx,
    }
}

/// The console and USB reception, once every port of the variant is prepared.
pub fn serve(
    spawner: Spawner,
    core: Core,
    #[cfg(feature = "t1s")] t1s: &crate::t1s_port::T1s,
    #[cfg(feature = "mac-port")] mac_port: Exit,
) {
    let Core {
        mac,
        router,
        settings,
        reboot,
        admin_connection,
        releases,
        acm,
        rx,
        ..
    } = core;
    // ACM is only a 56-byte endpoint header, with no payload buffer. Its
    // consuming split API transfers it once into this task's static storage.
    spawner.spawn(
        admin_task(
            acm,
            router,
            admin_connection,
            mac,
            #[cfg(feature = "t1s")]
            t1s.plca,
            settings,
            reboot,
        )
        .unwrap(),
    );
    const EXITS: usize = cfg!(feature = "t1s") as usize + cfg!(feature = "mac-port") as usize;
    static PORTS: StaticCell<
        [(crate::port::Port, &'static dyn crate::forward::Destination); EXITS],
    > = StaticCell::new();
    let ports = PORTS.init_with(|| {
        [
            #[cfg(feature = "t1s")]
            t1s.exit().route(),
            #[cfg(feature = "mac-port")]
            mac_port.route(),
        ]
    });
    spawner.spawn(receive_task(rx, router, releases, ports).unwrap());
}

/// Serves one physical port in its own task: each turn serves it, then yields.
/// The caller pins the owner in its task; passing it by value would store it twice.
///
/// Each port has its own task. One task polling every owner at each wake of any of them cost
/// about a third of the CPU per 64-byte frame. No port is served ahead of another: the T1L
/// receive ring (four descriptors, 270 µs of 64-byte frames) is still served in time with all
/// ports busy because every task gives the executor back within about 100 µs. A task that
/// keeps it longer must yield, or the T1L ring overflows.
pub async fn serve_one<A: core::future::Future<Output = core::convert::Infallible>>(
    mut owner: core::pin::Pin<&mut A>,
) -> ! {
    core::future::poll_fn(|cx| {
        // An owner without work only checks its wake conditions and returns.
        let _ = owner.as_mut().poll(cx);
        core::task::Poll::Pending
    })
    .await
}

struct UsbOwners {
    usb: &'static mut embassy_usb::UsbDevice<'static, UsbDriver>,
    acm: Acm,
    tx: &'static mut cdc_ncm::Sender<'static, UsbDriver>,
    rx: &'static mut cdc_ncm::Receiver<'static, UsbDriver>,
    notifications: &'static mut cdc_ncm::Notifications<'static, UsbDriver>,
}

struct UsbStorage {
    config_descriptor: [u8; 512],
    // The configuration as served at full speed, or as the other speed.
    speed_descriptor: [u8; 512],
    bos_descriptor: [u8; 256],
    control_buffer: [u8; 64],
    ncm_state: cdc_ncm::State<'static>,
    acm_state: cdc_acm::State<'static>,
}
impl UsbStorage {
    const fn new() -> Self {
        Self {
            config_descriptor: [0; 512],
            speed_descriptor: [0; 512],
            bos_descriptor: [0; 256],
            control_buffer: [0; 64],
            ncm_state: cdc_ncm::State::new(),
            acm_state: cdc_acm::State::new(),
        }
    }
}

#[inline(always)]
fn init_usb(
    p: crate::board::UsbParts,
    ep_buffers: &'static mut [EndpointDataBuffer512; 7],
    mac: [u8; 6],
    serial: &'static str,
    admin_connection: &'static crate::admin_usb::Connection,
) -> UsbOwners {
    let driver = Driver::new(p.usb, Irqs, p.dp, p.dm, ep_buffers);
    let mut config = Config::new(0xcafe, 0x4018);
    config.manufacturer = Some("Macaron");
    {
        config.product = Some(crate::management::USB_PRODUCT);
        config.device_release = 0x0101;
        config.bcd_usb = embassy_usb::UsbVersion::TwoOhOne;
    }
    config.serial_number = Some(serial);
    config.device_class = 0xef;
    config.device_sub_class = 2;
    config.device_protocol = 1;
    config.supports_remote_wakeup = false;
    // All fields reach their permanent address before class handlers borrow them.
    static STORAGE: StaticCell<UsbStorage> = StaticCell::new();
    let UsbStorage {
        config_descriptor,
        speed_descriptor,
        bos_descriptor,
        control_buffer,
        ncm_state,
        acm_state,
    } = STORAGE.init_with(UsbStorage::new);

    static ADMIN_CONTROL: StaticCell<crate::admin_usb::Control<'static>> = StaticCell::new();
    let admin_control =
        ADMIN_CONTROL.init_with(|| crate::admin_usb::Control::new(admin_connection));
    static EVENTS: StaticCell<crate::usb_session::UsbEvents<'static>> = StaticCell::new();
    let mut builder = Builder::new(
        driver,
        config,
        config_descriptor,
        bos_descriptor,
        &mut [],
        control_buffer,
    );
    // Behind a USB 1.1 port or a full-speed hub the bus stays at full speed.
    builder.full_speed_fallback(
        ch32_hal::usbhs::high_speed::<peripherals::USBHS>,
        speed_descriptor,
    );
    crate::usb_msos::configure(&mut builder);
    let ncm_name = Some(builder.string());
    let mut ncm = cdc_ncm::CdcNcmClass::new_with_name(&mut builder, ncm_state, mac, 512, ncm_name);
    // NYET prevents false toggle rejection and mixed NTBs on short OUT tails.
    ncm.data_out_endpoint()
        .set_high_speed_nyet()
        .expect("NCM OUT must be disabled bulk512");
    let acm_name = Some(builder.string());
    let acm = cdc_acm::CdcAcmClass::new_with_name(&mut builder, acm_state, 512, acm_name);
    admin_control.set_labels(ncm_name.unwrap(), acm_name.unwrap());
    let observer = crate::usb_session::UsbEvents::new(
        &crate::usb_session::SESSION,
        ncm.data_interface(),
        ncm.data_endpoints(),
    );

    let events = EVENTS.init_with(|| observer);
    builder.handler(events);

    builder.handler(admin_control);
    static USB: StaticCell<embassy_usb::UsbDevice<'static, UsbDriver>> = StaticCell::new();
    let usb = USB.init_with(|| builder.build());
    static mut TX: core::mem::MaybeUninit<cdc_ncm::Sender<'static, UsbDriver>> =
        core::mem::MaybeUninit::uninit();
    static mut RX: core::mem::MaybeUninit<cdc_ncm::Receiver<'static, UsbDriver>> =
        core::mem::MaybeUninit::uninit();
    static mut NOTIFY: core::mem::MaybeUninit<cdc_ncm::Notifications<'static, UsbDriver>> =
        core::mem::MaybeUninit::uninit();
    let (tx, rx, notifications) = unsafe {
        ncm.split_in_place(
            &mut *core::ptr::addr_of_mut!(TX),
            &mut *core::ptr::addr_of_mut!(RX),
            &mut *core::ptr::addr_of_mut!(NOTIFY),
        )
    };
    // RX is already in permanent static storage. DMA owns its aligned NTB only
    // during read_transfer; the receiver exposes frames after ISR completion.
    let (out, buffer, capacity) = rx.transfer_buffer_parts();
    unsafe {
        out.set_transfer_buffer(buffer, capacity);
    }
    UsbOwners {
        usb,
        acm,
        tx,
        rx,
        notifications,
    }
}

#[inline(always)]
fn init_forwarding() -> (
    &'static crate::forward::Queue,
    &'static crate::usb_ingress::Releases,
) {
    static EGRESS: crate::static_cell::StaticCell<crate::forward::Queue> =
        crate::static_cell::StaticCell::new();
    static NTBS: [crate::static_cell::StaticCell<crate::ntb_egress::Buffer>; 2] =
        [const { crate::static_cell::StaticCell::new() }; 2];
    let egress = EGRESS.init_with(|| {
        crate::forward::Queue::with_buffers(
            crate::frame_pool::init(),
            NTBS[0].init_with(crate::ntb_egress::Buffer::new),
            NTBS[1].init_with(crate::ntb_egress::Buffer::new),
            cdc_ncm::in_ntb_limit,
            &crate::forward::USB_POLICY,
        )
    });
    static mut RELEASES: crate::usb_ingress::Releases = crate::usb_ingress::Releases::new();
    let releases = unsafe { &*core::ptr::addr_of!(RELEASES) };
    egress.pool().install_notifier(releases);
    (egress, releases)
}

#[embassy_executor::task]
async fn usb_task(usb: &'static mut embassy_usb::UsbDevice<'static, UsbDriver>) -> ! {
    crate::system::Cold(usb.run()).await
}
#[embassy_executor::task]
async fn notifications_task(
    notifications: &'static mut cdc_ncm::Notifications<'static, UsbDriver>,
) -> ! {
    crate::system::Cold(notifications.run()).await
}
#[embassy_executor::task]
async fn receive_task(
    rx: &'static mut cdc_ncm::Receiver<'static, UsbDriver>,
    router: &'static crate::routing::Router,
    releases: &'static crate::usb_ingress::Releases,
    ports: &'static [(crate::port::Port, &'static dyn crate::forward::Destination)],
) -> ! {
    crate::ncm_tasks::receive(
        rx,
        &crate::usb_session::SESSION,
        router,
        ports,
        &TRAFFIC,
        releases,
        &HoldClock,
    )
    .await
}
#[embassy_executor::task]
async fn send_task(
    tx: &'static mut cdc_ncm::Sender<'static, UsbDriver>,
    egress: &'static crate::forward::Queue,
) -> ! {
    crate::ncm_tasks::send(
        async |ntb: crate::ntb_egress::Transmission<'static>| {
            let (endpoint, zlp) = tx.transfer_endpoint(ntb.as_ref().len(), ntb.ntb().limit());
            let result = endpoint.write_transfer(ntb, zlp).await;
            match result {
                Err(embassy_usb::driver::EndpointError::Disabled) if endpoint.take_clear_halt() => {
                    Ok(crate::ncm_tasks::SendCompletion::Aborted)
                }
                other => other.map(|()| crate::ncm_tasks::SendCompletion::Sent),
            }
        },
        &crate::usb_session::SESSION,
        egress,
        &TRAFFIC,
    )
    .await
}

#[embassy_executor::task]
async fn maintenance_task(
    heartbeat: ch32_hal::gpio::Output<'static>,
    router: &'static crate::routing::Router,
    link: cdc_ncm::LinkState<'static>,
) -> ! {
    crate::system::Cold(crate::boot::maintenance_with(
        |now| {
            router.maintain(
                crate::usb_session::SESSION.current(),
                crate::usb_session::SESSION.active() == crate::usb_session::SESSION.current(),
                now,
            );
            let carrier = router.physical_carrier();
            link.set_link(carrier, if carrier { 10_000_000 } else { 0 });
        },
        heartbeat,
    ))
    .await
}

#[embassy_executor::task]
async fn save_task(settings: &'static Settings) -> ! {
    settings
        .run_with(
            || crate::system::now_ms() as u32,
            |ms| {
                crate::settings_flash::delay_then_spi_quiet(crate::system::after_ms(u64::from(ms)))
            },
        )
        .await
}

#[embassy_executor::task]
async fn reboot_task(reboot: &'static crate::reboot::Reboot, settings: &'static Settings) -> ! {
    reboot
        .run_with(
            // A final save follows this wait.
            |ms| {
                crate::settings_flash::delay_then_spi_quiet(crate::system::after_ms(u64::from(ms)))
            },
            || {
                #[cfg(feature = "t1l")]
                {
                    crate::t1l_control::control().snapshot().pending
                }
                #[cfg(not(feature = "t1l"))]
                {
                    false
                }
            },
            || settings.prepare_reboot().is_ok(),
            || crate::system::reboot(),
            || crate::system::cancel_reboot(),
        )
        .await
}

#[embassy_executor::task]
async fn admin_task(
    acm: Acm,
    router: &'static crate::routing::Router,
    connection: &'static crate::admin_usb::Connection,
    mac: [u8; 6],
    #[cfg(feature = "t1s")] plca: &'static crate::plca::Control,
    settings: &'static Settings,
    reboot: &'static crate::reboot::Reboot,
) -> ! {
    crate::system::Cold(crate::admin_usb::run(
        acm,
        router,
        connection,
        &crate::usb_session::SESSION,
        mac,
        crate::management::Build {
            revision: env!("MACARON_ADMIN_REVISION"),
            dirty: env!("MACARON_ADMIN_DIRTY"),
            date: env!("MACARON_ADMIN_DATE"),
            time: env!("MACARON_ADMIN_TIME"),
        },
        #[cfg(feature = "t1s")]
        plca,
        #[cfg(feature = "t1l")]
        crate::t1l_control::control(),
        || crate::system::now_ms() as u32,
        || {
            #[cfg(feature = "mac-port")]
            {
                crate::rmii_runtime::mac_snapshot()
            }
            #[cfg(not(feature = "mac-port"))]
            {
                crate::mac_diag::Snapshot::default()
            }
        },
        settings,
        reboot,
    ))
    .await
}

struct HoldClock;
impl crate::usb_ingress::Clock for HoldClock {
    fn now_ms(&self) -> u64 {
        crate::system::now_ms()
    }
    async fn until(&self, deadline: u64) {
        embassy_time::Timer::at(embassy_time::Instant::from_millis(deadline)).await;
    }
}

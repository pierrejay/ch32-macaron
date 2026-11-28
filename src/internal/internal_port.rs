//! The internal 10BASE-T port of a variant: its egress queue, and the MAC owner it shares with
//! the T1L port. ch32-hal's MAC driver brings the built-in PHY up and follows its link.
use crate::rmii_runtime as runtime;
use crate::usb_ncm::{Core, Exit, Frames, PortQueue};
use ch32_hal::gpio::{Level, Output, Speed};
use embassy_executor::Spawner;

/// The prepared port; its MAC owner runs in its own task.
pub struct Internal {
    ingress: &'static PortQueue,
    eth: ch32_hal::Peri<'static, ch32_hal::peripherals::ETH>,
    mac: [u8; 6],
    leds: Leds,
}

/// The RJ45's LEDs, lit when their pin is low (see `board::EthLeds`).
struct Leds {
    link: Output<'static>,
    act: Output<'static>,
}

impl Internal {
    pub fn prepare(
        core: &Core,
        eth: ch32_hal::Peri<'static, ch32_hal::peripherals::ETH>,
        leds: crate::board::EthLeds,
    ) -> Self {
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
            eth,
            mac: core.mac,
            // Off until the port is up; they stay off if it never starts.
            leds: Leds {
                link: Output::new(leds.link, Level::High, Speed::Low),
                act: Output::new(leds.act, Level::High, Speed::Low),
            },
        }
    }
    /// Where other ports send frames bound for this one. It takes the MAC port's place.
    pub fn exit(&self) -> Exit {
        Exit(crate::port::Port::T1l, self.ingress)
    }
    /// The MAC owner, for its port task; it starts the link task once the MAC is up.
    /// `other` is the second physical port, if any.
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
        start(self.eth, self.mac, self.leds, self.ingress, &sink, spawner).await
    }
}

/// The MAC with its PHY, then the frame service.
async fn start(
    eth: ch32_hal::Peri<'static, ch32_hal::peripherals::ETH>,
    address: [u8; 6],
    leds: Leds,
    tx_queue: &'static PortQueue,
    egress: &impl crate::routing::Upstream,
    spawner: Spawner,
) -> ! {
    runtime::starting();
    // WCH's driver waits 100 ms before configuring the MAC and its PHY.
    crate::system::after_ms(100).await;
    let mac = match crate::rmii_device::internal10(eth, address) {
        Ok(mac) => mac,
        Err(crate::rmii_device::Error::AlreadyUsed) => runtime::failed(0x12, 0).await,
        Err(crate::rmii_device::Error::Mac(error)) => {
            runtime::failed(0x11, crate::rmii_device::mac_error_code(error)).await
        }
    };
    runtime::booted();
    spawner.spawn(link_task(leds).unwrap());
    runtime::serve(mac, tx_queue, egress).await
}

/// The PHY's link is a management read the MAC owner makes: this task wakes it at that
/// cadence, so the link, the driver's polarity retries and the stall checks go on when no
/// frame arrives. At the same cadence it shows what the owner last published on the RJ45's
/// LEDs, without any work in the frame path: LINK while the link is up; ACT for one tick
/// after a tick with frames, so it blinks at most every other tick under traffic.
#[embassy_executor::task]
async fn link_task(mut leds: Leds) -> ! {
    let mut seen = runtime::wire_frames();
    let mut act = false;
    loop {
        crate::system::progress(crate::system::Owner::T1lPhy, crate::system::now_ms() as u32);
        runtime::wake_owner();
        let up = runtime::link_up();
        let frames = runtime::wire_frames();
        act = up && frames != seen && !act;
        seen = frames;
        leds.link.set_level(Level::from(!up));
        leds.act.set_level(Level::from(!act));
        crate::system::after_ms(runtime::LINK_POLL_MS).await;
    }
}

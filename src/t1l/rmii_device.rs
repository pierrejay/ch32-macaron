//! The MAC port's device: ch32-hal's MAC driver with its DMA storage, which stays with the
//! MAC, started on the external T1L PHY or on the internal 10BASE-T PHY.
#[cfg(feature = "t1l")]
use crate::{board::RmiiParts, dp83, mdio_c22, mdio_gpio::Bus};
use ch32_hal::{
    bind_interrupts,
    eth::{Ethernet, InitError, InterruptHandler, PacketQueue},
    peripherals::ETH,
};
use core::{
    ptr::addr_of_mut,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
    task::Context,
};
use embassy_net_driver::{Driver, RxToken, TxToken};

bind_interrupts!(struct Irqs { ETH => InterruptHandler<ETH>; });
static TAKEN: AtomicBool = AtomicBool::new(false);
pub(crate) const RX_BUFFERS: usize = 4;
static mut PACKETS: PacketQueue<2, RX_BUFFERS> = PacketQueue::new();

/// The T1L PHY is managed by its own task over GPIO MDIO: the MAC driver learns the link from
/// what that task publishes, and never uses its own management bus.
#[cfg(feature = "t1l")]
pub(crate) struct PublishedLink;
#[cfg(feature = "t1l")]
impl ch32_hal::eth::Phy for PublishedLink {
    fn phy_reset(&mut self, _: &mut ch32_hal::eth::Smi) -> Result<(), ch32_hal::eth::SmiError> {
        Ok(())
    }
    fn phy_init(&mut self, _: &mut ch32_hal::eth::Smi) -> Result<(), ch32_hal::eth::SmiError> {
        Ok(())
    }
    fn poll_link(
        &mut self,
        _: &mut ch32_hal::eth::Smi,
        _: &mut Context,
    ) -> Result<bool, ch32_hal::eth::SmiError> {
        Ok(crate::rmii_runtime::link_up())
    }
    // 10BASE-T1L is full duplex at 10 Mbit/s, always.
    fn full_duplex(&mut self, _: &mut ch32_hal::eth::Smi) -> Result<bool, ch32_hal::eth::SmiError> {
        Ok(true)
    }
    fn speed_100m(&mut self, _: &mut ch32_hal::eth::Smi) -> Result<bool, ch32_hal::eth::SmiError> {
        Ok(false)
    }
}
#[cfg(feature = "t1l")]
type MacPhy = PublishedLink;
#[cfg(feature = "10base-t")]
type MacPhy = ch32_hal::eth::InternalPhy;
/// The MAC, owned by its port task for the life of the firmware.
pub(crate) type Mac = Ethernet<'static, ETH, 2, RX_BUFFERS, MacPhy>;

#[derive(Debug)]
pub enum Error {
    AlreadyUsed,
    #[cfg(feature = "t1l")]
    Phy(dp83::Error<mdio_c22::Error>),
    Mac(InitError),
}

/// A start failure's detail for the diagnostics.
pub(crate) fn mac_error_code(error: InitError) -> u32 {
    match error {
        InitError::DmaResetTimeout => 1,
        InitError::Pll3Timeout => 2,
        InitError::Smi(_) => 3,
    }
}

/// The DMA storage, handed out once: it stays with the MAC even after an error.
fn take_queue() -> Result<&'static mut PacketQueue<2, RX_BUFFERS>, Error> {
    // Load/store inside the same-core critical section: no CAS/A extension.
    let first = critical_section::with(|_| {
        if TAKEN.load(Relaxed) {
            false
        } else {
            TAKEN.store(true, Relaxed);
            true
        }
    });
    if !first {
        return Err(Error::AlreadyUsed);
    }
    // SAFETY: only the first caller reaches this; TAKEN is never cleared, including on
    // cancellation, error or Drop, and the queue is permanently consumed by the MAC.
    Ok(unsafe { &mut *addr_of_mut!(PACKETS) })
}

/// The MAC on the internal 10BASE-T PHY, which the driver brings up and follows.
#[cfg(feature = "10base-t")]
pub(crate) fn internal10(
    eth: ch32_hal::Peri<'static, ETH>,
    address: [u8; 6],
) -> Result<Mac, Error> {
    let mut mac = Ethernet::new_internal(eth, Irqs, take_queue()?, address).map_err(Error::Mac)?;
    // A bridge port forwards frames for every destination.
    mac.set_promiscuous(true);
    Ok(mac)
}

#[cfg(feature = "t1l")]
pub struct Device {
    mac: Mac,
    bus: Bus,
}
/// The wait before trying a PHY start again.
#[cfg(feature = "t1l")]
pub(crate) const PHY_RETRY_MS: u64 = 5000;
#[cfg(feature = "t1l")]
impl Device {
    /// A PHY that fails to start (a glitch on MDIO, slow supplies) is tried again every
    /// PHY_RETRY_MS, `failed` hearing each failure: no frame passes before both chips are up,
    /// so a retry risks nothing, and the port must not stay down until the next boot.
    pub async fn initialize_config(
        p: RmiiParts,
        address: [u8; 6],
        config: crate::t1l_config::Config,
        mut failed: impl FnMut(Error),
    ) -> Result<(Self, dp83::Report), Error> {
        use dp83::Port as _;
        let queue = take_queue()?;
        let mut bus = Bus::new(p.mdio);
        let report = loop {
            match dp83::initialize_config(&mut bus, config).await {
                Ok(report) => break report,
                Err(error) => {
                    failed(Error::Phy(error));
                    bus.delay_ms(PHY_RETRY_MS).await;
                    crate::rmii_runtime::starting();
                }
            }
        };
        let mut mac =
            Ethernet::new_rmii_without_smi(p.eth, Irqs, queue, p.pins, PublishedLink, address)
                .map_err(Error::Mac)?;
        // A bridge port forwards frames for every destination.
        mac.set_promiscuous(true);
        Ok((Self { mac, bus }, report))
    }
    /// The MAC stays with the frame owner; MDIO goes to the PHY task.
    pub(crate) fn into_parts(self) -> (Mac, Bus) {
        (self.mac, self.bus)
    }
}

/// A borrow of the permanent MAC, not a new hardware owner or DMA allocation, with what the
/// owner saw of it for the stall checks (`rmii_recovery::tx_stalled`, `rx_stalled`).
pub(crate) struct MacOwner<'a> {
    mac: &'a mut Mac,
    up: bool,
    /// No free transmit descriptor at the last look.
    tx_full: bool,
    sent: u32,
    taken: u32,
    /// Nothing to read at the last look.
    waiting: bool,
    tx_watch: Option<((u32, usize), u64)>,
    rx_watch: Option<(u32, u32, u64)>,
    #[cfg(feature = "10base-t")]
    link_due: u64,
}
impl<'a> MacOwner<'a> {
    pub(crate) fn new(mac: &'a mut Mac) -> Self {
        Self {
            mac,
            up: false,
            tx_full: false,
            sent: 0,
            taken: 0,
            waiting: false,
            tx_watch: None,
            rx_watch: None,
            #[cfg(feature = "10base-t")]
            link_due: 0,
        }
    }
}
impl crate::rmii_owner::Hardware for MacOwner<'_> {
    fn register(&mut self, cx: &mut Context<'_>) {
        // The driver applies the link's duplex and speed to the MAC when it comes up.
        #[cfg(feature = "t1l")]
        let _ = self.mac.link_state(cx);
        // The internal PHY's link is a management read: at the link task's cadence only.
        #[cfg(feature = "10base-t")]
        {
            let now = crate::system::now_ms();
            if now >= self.link_due {
                self.link_due = now + crate::rmii_runtime::LINK_POLL_MS;
                let up = self.mac.link_state(cx) == embassy_net_driver::LinkState::Up;
                // The duplex the driver gave the MAC with this link.
                let full = ch32_hal::pac::ETH.maccr().read().dm();
                crate::rmii_runtime::publish_link(up, full);
            }
        }
    }
    fn tx_ready(&mut self, cx: &mut Context<'_>) -> bool {
        let ready = Driver::transmit(self.mac, cx).is_some();
        self.tx_full = !ready;
        ready
    }
    fn transmit(&mut self, cx: &mut Context<'_>, frame: &[u8]) -> bool {
        let Some(tx) = Driver::transmit(self.mac, cx) else {
            return false;
        };
        tx.consume(frame.len(), |bytes| bytes.copy_from_slice(frame));
        self.sent = self.sent.wrapping_add(1);
        true
    }
    fn receive<R>(&mut self, cx: &mut Context<'_>, consume: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let Some(token) = self.mac.receive_frame(cx) else {
            self.waiting = true;
            return None;
        };
        self.waiting = false;
        self.taken = self.taken.wrapping_add(1);
        Some(token.consume(|bytes| consume(bytes)))
    }
    fn ready_len(&mut self, cx: &mut Context<'_>) -> Option<usize> {
        let len = self.mac.receive_frame(cx).map(|token| token.len());
        // A bridge holding this frame is not waiting for one.
        if len.is_some() {
            self.waiting = false;
        }
        len
    }
    fn set_link(&mut self, up: bool) {
        self.up = up;
    }
    fn failure(&mut self) -> Option<crate::rmii_owner::Error> {
        let stats = self.mac.stats();
        crate::rmii_runtime::publish_mac_stats(stats);
        #[cfg(feature = "10base-t")]
        crate::rmii_runtime::publish_wire(self.taken.wrapping_add(self.sent));
        let now = crate::system::now_ms();
        // Half duplex under collisions can leave the TX DMA waiting for a status the MAC
        // never gives, the ring full and nothing sent: only a MAC reset frees it.
        let held = (self.up && self.tx_full).then_some((self.sent, 2));
        if crate::rmii_recovery::tx_stalled(&mut self.tx_watch, held, now) {
            return Some(crate::rmii_owner::Error::Hardware(
                crate::rmii_recovery::TX_STALLED,
            ));
        }
        // The receive's counterpart: the MAC drops frames for want of a buffer while the
        // reader has nothing to read.
        if crate::rmii_recovery::rx_stalled(
            &mut self.rx_watch,
            self.taken,
            stats.missed_frames,
            self.waiting,
            now,
        ) {
            return Some(crate::rmii_owner::Error::Hardware(
                crate::rmii_recovery::RX_STALLED,
            ));
        }
        None
    }
}

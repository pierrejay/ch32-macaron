//! The MAC port's permanent owner across USB sessions, its stall resets and its counters,
//! whatever the PHY. The port module of the variant brings the PHY up and runs its task.
use crate::{
    forward::Port,
    rmii_device::Mac,
    rmii_owner::{Error as OwnerError, Link},
    routing::Upstream,
};
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

// One writer each: the MAC owner, or the PHY task for LINK and DUPLEX. The console only reads.
static CHIP: AtomicU32 = AtomicU32::new(0);
static STATE: AtomicU32 = AtomicU32::new(0);
static DETAIL: AtomicU32 = AtomicU32::new(0);
static LINK: AtomicU32 = AtomicU32::new(0);
// The duplex the MAC has with that link.
static DUPLEX: AtomicU32 = AtomicU32::new(0);
static TX: AtomicU32 = AtomicU32::new(0);
static RX: AtomicU32 = AtomicU32::new(0);
static INVALID: AtomicU32 = AtomicU32::new(0);
static DROP: AtomicU32 = AtomicU32::new(0);
// From the MAC: frames dropped for want of a buffer, its resets, frames received damaged.
static MISSED: AtomicU32 = AtomicU32::new(0);
static RESETS: AtomicU32 = AtomicU32::new(0);
static DAMAGED: AtomicU32 = AtomicU32::new(0);
static CARRIER: Link = Link::new(false);
// Frames the MAC owner took from the receive ring or sent, whatever routing did with them.
#[cfg(feature = "10base-t")]
static WIRE: AtomicU32 = AtomicU32::new(0);

/// How often the MAC owner reads the internal PHY's link.
#[cfg(feature = "10base-t")]
pub(crate) const LINK_POLL_MS: u64 = 50;

// Values at the last console counter reset; the MAC owner keeps the totals.
static TX_BASE: AtomicU32 = AtomicU32::new(0);
static MISSED_BASE: AtomicU32 = AtomicU32::new(0);
static ERRORS_BASE: AtomicU32 = AtomicU32::new(0);
fn errors() -> u32 {
    INVALID
        .load(Relaxed)
        .wrapping_add(RESETS.load(Relaxed))
        .wrapping_add(DAMAGED.load(Relaxed))
}
/// Frames sent on the wire, frames the MAC dropped for want of a buffer, and errors (frames
/// received damaged or of an invalid length, MAC resets), since the last reset.
pub(crate) fn counts() -> [u32; 3] {
    [
        TX.load(Relaxed).wrapping_sub(TX_BASE.load(Relaxed)),
        MISSED.load(Relaxed).wrapping_sub(MISSED_BASE.load(Relaxed)),
        errors().wrapping_sub(ERRORS_BASE.load(Relaxed)),
    ]
}
pub(crate) fn reset_counts() {
    TX_BASE.store(TX.load(Relaxed), Relaxed);
    MISSED_BASE.store(MISSED.load(Relaxed), Relaxed);
    ERRORS_BASE.store(errors(), Relaxed);
}
pub(crate) fn fault(state: u32, detail: u32) {
    if DETAIL.load(Relaxed) == 0 {
        DETAIL.store(detail, Relaxed);
    }
    STATE.store(state, Relaxed);
}

/// The MAC port is starting: both its owners count as alive until it is up or failed.
pub(crate) fn starting() {
    let now = crate::system::now_ms() as u32;
    crate::system::progress(crate::system::Owner::T1lMac, now);
    crate::system::progress(crate::system::Owner::T1lPhy, now);
    STATE.store(1, Relaxed);
    CHIP.store(
        unsafe { core::ptr::read_volatile(0x1ffff704 as *const u32) },
        Relaxed,
    );
}

/// A PHY start failed and will be tried again: record why, and do not watch the owners
/// while the port waits (`starting` watches them again at the next try).
#[cfg(feature = "t1l")]
pub(crate) fn retrying(state: u32, detail: u32) {
    fault(state, detail);
    crate::system::stopped(crate::system::Owner::T1lMac);
    crate::system::stopped(crate::system::Owner::T1lPhy);
}

/// The port could not start: record why (this cause, not an earlier retried one), stop
/// watching its owners, and stay here.
pub(crate) async fn failed(state: u32, detail: u32) -> ! {
    DETAIL.store(detail, Relaxed);
    STATE.store(state, Relaxed);
    crate::system::stopped(crate::system::Owner::T1lMac);
    crate::system::stopped(crate::system::Owner::T1lPhy);
    core::future::pending().await
}

/// Both chips are up.
pub(crate) fn booted() {
    STATE.store(2, Relaxed);
}

/// The link the PHY side found. Publishing also wakes the MAC owner, so its stall checks
/// keep the PHY's cadence when no frame arrives.
pub(crate) fn publish_link(up: bool, full_duplex: bool) {
    DUPLEX.store(full_duplex as u32, Relaxed);
    LINK.store(up as u32, Relaxed);
    CARRIER.publish(up);
}
/// The link last published, for the MAC driver and the RJ45 LEDs.
pub(crate) fn link_up() -> bool {
    LINK.load(Relaxed) != 0
}
/// Wake the MAC owner without a change: its link read and stall checks are due.
#[cfg(feature = "10base-t")]
pub(crate) fn wake_owner() {
    CARRIER.publish(CARRIER.get());
}

/// Frames received or sent on the wire, for the ACT LED: only a change counts, so a total that
/// restarts after a MAC recovery costs one blink at most.
#[cfg(feature = "10base-t")]
pub(crate) fn publish_wire(frames: u32) {
    WIRE.store(frames, Relaxed);
}
#[cfg(feature = "10base-t")]
pub(crate) fn wire_frames() -> u32 {
    WIRE.load(Relaxed)
}

/// The MAC owner's view of the driver's counts, and of the MAC's damaged-frame counters.
pub(crate) fn publish_mac_stats(stats: ch32_hal::eth::Stats) {
    MISSED.store(stats.missed_frames, Relaxed);
    RESETS.store(stats.resets, Relaxed);
    // The MAC counts frames received with a bad CRC or misaligned (MMCRFCECR, MMCRFAECR),
    // absent from the PAC; its resets clear them, so the total keeps what they had counted.
    static SEEN: AtomicU32 = AtomicU32::new(0);
    let base = ch32_hal::pac::ETH.as_ptr() as usize;
    let now = unsafe {
        core::ptr::read_volatile((base + 0x194) as *const u32)
            .wrapping_add(core::ptr::read_volatile((base + 0x198) as *const u32))
    };
    let seen = SEEN.load(Relaxed);
    let new = if now >= seen { now - seen } else { now };
    SEEN.store(now, Relaxed);
    DAMAGED.store(DAMAGED.load(Relaxed).wrapping_add(new), Relaxed);
}

/// The permanent MAC owner: serve frames, and when traffic stops, have the driver reset the
/// MAC and serve again.
pub(crate) async fn serve(
    mut mac: Mac,
    tx_queue: &Port<'_, { crate::slot_port::EGRESS_FRAMES }>,
    egress: &impl Upstream,
) -> ! {
    loop {
        let base = [
            TX.load(Relaxed),
            RX.load(Relaxed),
            INVALID.load(Relaxed),
            DROP.load(Relaxed),
        ];
        let OwnerError::Hardware(reason) = crate::rmii_owner::run::<
            { crate::rmii_device::RX_BUFFERS },
            { crate::slot_port::EGRESS_FRAMES },
        >(
            &mut crate::rmii_device::MacOwner::new(&mut mac),
            &crate::usb_session::SESSION,
            tx_queue,
            egress,
            &CARRIER,
            || crate::system::now_ms(),
            |[tx, rx, invalid, dropped]| {
                TX.store(base[0].wrapping_add(tx), Relaxed);
                RX.store(base[1].wrapping_add(rx), Relaxed);
                INVALID.store(base[2].wrapping_add(invalid), Relaxed);
                DROP.store(base[3].wrapping_add(dropped), Relaxed);
            },
        )
        .await;
        fault(0x21, reason);
        // The driver resets the MAC and DMA at the owner's next receive: the frames in its
        // rings are lost, the port stays available, its queue waits and the addresses learnt
        // on it stay.
        mac.request_reset();
        STATE.store(2, Relaxed);
    }
}

/// The console reads this cache, never the MAC.
pub fn mac_snapshot() -> crate::mac_diag::Snapshot {
    crate::mac_diag::Snapshot {
        // Started (2), possibly after a reset since (0x2x); a failed start (0x1x) is not.
        initialized: matches!(STATE.load(Relaxed), 2 | 0x20..),
        chip: CHIP.load(Relaxed),
        up: LINK.load(Relaxed) != 0,
        full_duplex: DUPLEX.load(Relaxed) != 0,
    }
}

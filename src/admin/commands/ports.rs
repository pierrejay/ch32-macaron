use super::*;

/// What the product reports for one port. `drop` counts the frames that should
/// have left through this port and did not (queue full, port down, too old,
/// lost in a recovery): each copy is counted once, at its exit port. On the MAC
/// port it also counts the frames received without a free buffer. `errors`
/// counts the port's hardware incidents. `holds` are the frames that waited for room in
/// this port's queue (PortStats::holds).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct PortTotals {
    pub rx: u32,
    pub tx: u32,
    pub drop: u32,
    pub errors: u32,
    pub holds: [u32; 4],
}

/// A port's waits for room: frames that waited, the longest wait, the waits given up after
/// RETENTION_MS, and whether a frame waits now.
pub(crate) fn write_holds(
    out: &mut Response,
    table: &str,
    port: usize,
    holds: [u32; 4],
) -> fmt::Result {
    let [count, longest, expired, now] = holds;
    write!(
        out,
        "stat {table}.port{port}.holds {count}\r\nstat {table}.port{port}.hold-max-ms {longest}\r\nstat {table}.port{port}.hold-expired {expired}\r\nstat {table}.port{port}.holding {now}\r\n"
    )
}

pub(crate) fn port_totals<
    N: Fn() -> u32,
    M: Fn() -> crate::mac_diag::Snapshot,
    I: crate::settings_flash::Io,
>(
    c: &Console<'_, N, M, I>,
) -> [PortTotals; 3] {
    let s = c.router.counters();
    let usb = PortTotals {
        rx: s.rx[0],
        tx: s.usb_tx,
        // Frames refused for a full queue, and datagrams a host packed beyond the NTB count.
        drop: s
            .usb_refused
            .wrapping_add(embassy_usb::class::cdc_ncm::excess_datagrams()),
        // Endpoint halts the host had to clear, and NTBs from it that could not be parsed.
        errors: c.session.out_clear_stats()[0]
            .wrapping_add(embassy_usb::class::cdc_ncm::rejected_ntbs()),
        holds: crate::forward::USB_POLICY.holds(),
    };
    #[cfg(feature = "mac-port")]
    let t1l = {
        let [tx, missed, errors] = crate::rmii_runtime::counts();
        PortTotals {
            rx: s.rx[1],
            tx,
            // Frames the MAC received but had no buffer for count as losses too.
            drop: crate::forward::T1L_POLICY
                .egress_drops()
                .wrapping_add(missed),
            // Frames received damaged (bad CRC, misaligned, too long: a cable, termination or
            // noise to check), and MAC resets.
            errors,
            holds: crate::forward::T1L_POLICY.holds(),
        }
    };
    #[cfg(not(feature = "mac-port"))]
    let t1l = PortTotals::default();
    #[cfg(feature = "t1s")]
    let t1s = {
        let p = c.plca.stats.snapshot();
        PortTotals {
            rx: s.rx[2],
            tx: p.tx_frames,
            drop: crate::forward::T1S_POLICY
                .egress_drops()
                .wrapping_add(p.tx_lost),
            // Interface recoveries after a SPI, parity or chip fault.
            errors: c.plca.recovery.snapshot().attempts,
            holds: crate::forward::T1S_POLICY.holds(),
        }
    };
    #[cfg(not(feature = "t1s"))]
    let t1s = PortTotals::default();
    [usb, t1l, t1s]
}

/// `mac status`: the MAC port's state and the link its PHY gave it.
#[cfg(feature = "mac-port")]
pub(crate) fn mac_status(snapshot: &crate::mac_diag::Snapshot) -> Response {
    let mut out = Response::new();
    let _ = snapshot.status(&mut out);
    out
}

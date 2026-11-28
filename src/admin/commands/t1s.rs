use super::*;
#[inline]
#[optimize(size)]
pub(super) fn parse_command(w: &[W], t: &[&str]) -> Command {
    use Command::*;
    match w {
        [_, W::Status] => T1sStatus,
        [_, W::Status, ..] => Invalid,

        [_, W::Counters] => T1sCounters,
        [_, W::Counters, ..] => Invalid,

        [_, W::Plca] => Plca(crate::plca::Request::Read),

        [_, W::Plca, W::Set, ..] => crate::plca::Config::parse(&t[3..])
            .map(|c| Plca(crate::plca::Request::Set(c)))
            .unwrap_or(Invalid),

        [_, W::Plca, ..] => Invalid,
        _ => Unsupported,
    }
}

// Both reports are merged by the client, so they must publish the same text.
pub(super) fn state_name(state: u32) -> &'static str {
    use crate::tc6_status::Diagnostic as D;
    match state {
        0 => "stopped",
        D::INITIALIZING => "initializing",
        D::RUNNING => "running",
        _ => "recovery",
    }
}

/// Only the already published state and PHY identity; no SPI transaction.
#[optimize(size)]
fn status(state: u32, detail: u32, phy: u32) -> Response {
    use crate::tc6_status::Diagnostic as D;
    let state_name = state_name(state);
    let fault = match (state, detail) {
        (0 | D::INITIALIZING | D::RUNNING, _) => "none",
        (D::FATAL_STATUS, _) => "fatal STATUS0 bits",
        (D::TRANSFER_FAILED, _) => "SPI DMA transfer failed",
        (D::PREPARE_FAILED | D::COMPLETE_FAILED, 2) => "OA-TC6 parity escalation",
        (D::PREPARE_FAILED | D::COMPLETE_FAILED, 3) => "refused transmit headers",
        (D::PREPARE_FAILED | D::COMPLETE_FAILED, 4) => "OA-TC6 sync lost",
        // Published words merge several causes; do not claim a precise one.
        _ => "unknown",
    };
    let mut out = Response::new();
    let _ = write!(
        out,
        "stat t1s.state {state_name}\r\nstat t1s.fault {fault}\r\nstat t1s.phyid 0x{phy:08X}\r\nt1s status end\r\n"
    );
    out
}

/// No router or Flash borrow survives this await. The owner retains an accepted
/// operation when USB cancels this wait; a later READ reports its last outcome.
pub(crate) async fn execute_plca(
    control: &crate::plca::Control,
    request: crate::plca::Request,
    out: &mut Response,
) {
    use crate::plca::Request;
    let submitted = control.submit(request);
    let (id, reply) = match submitted {
        Ok(id) => (id, control.completed(id).await),
        Err(e) => (0, Err(e)),
    };
    let name = if matches!(request, Request::Set(_)) {
        "t1s plca set"
    } else {
        "t1s plca"
    };
    let result = match reply {
        Err(e) => {
            let r = write!(
                out,
                "{} err {} partial={} register=0x{:04x}",
                name,
                e.name(),
                u8::from(e.partial),
                e.register
            );
            let r = r.and_then(|_| {
                if matches!(request, Request::Read) {
                    match control.last_set() {
                        Some((n, last)) => write!(
                            out,
                            " last-set={} last-id={} last-partial={} last-register=0x{:04x}",
                            last.err().map(|e| e.name()).unwrap_or("applied"),
                            n,
                            u8::from(last.is_err_and(|e| e.partial)),
                            last.err().map(|e| e.register).unwrap_or(0)
                        ),
                        None => out.write_str(" last-set=never"),
                    }
                } else {
                    Ok(())
                }
            });
            r.and_then(|_| out.write_str("\r\n"))
        }
        Ok(snapshot) => {
            if matches!(request, Request::Set(_)) {
                write!(out, "t1s plca set applied id={}\r\n", id)
            } else {
                *out = plca_show(control.desired(), snapshot);
                return;
            }
        }
    };
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
}

/// The owner reads the chip's wire counters and adds them to its totals; the reply is the
/// totals since start-up or the last `reset`.
async fn execute_counters(control: &crate::plca::Control, out: &mut Response) {
    let reply = match control.submit(crate::plca::Request::Counters) {
        Ok(id) => control.completed_hw(id).await,
        Err(e) => Err(e),
    };
    *out = counters_report(reply, control.counters.get(), control.counters.at_least());
}

#[cold]
#[inline(never)]
#[optimize(size)]
fn counters_report(
    reply: Result<(), crate::plca::Failure>,
    totals: [u32; 4],
    at_least: [bool; 4],
) -> Response {
    let mut out = Response::new();
    let result = match reply {
        Err(e) => write!(
            out,
            "t1s counters err {} register=0x{:04x}\r\n",
            e.name(),
            e.register
        ),
        Ok(()) => (|| {
            for (name, total) in crate::wire_counters::NAMES.iter().zip(totals) {
                write!(out, "stat t1s.wire.{name} {total}\r\n")?;
            }
            // Counters that stopped at their maximum between two reads: their total is a minimum.
            out.write_str("stat t1s.wire.at-least")?;
            let mut any = false;
            for (name, stopped) in crate::wire_counters::NAMES.iter().zip(at_least) {
                if stopped {
                    out.write_str(if any { "," } else { " " })?;
                    out.write_str(name)?;
                    any = true;
                }
            }
            out.write_str(if any { "\r\n" } else { " none\r\n" })?;
            out.write_str("t1s counters end\r\n")
        })(),
    };
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("t1s counters err response-too-long\r\n");
    }
    out
}

/// Snapshot accepts only these exact register masks, so reconstructing the words
/// preserves every observed bit (the ID is checked).
// This report is requested by the console, never by frame forwarding.
#[cold]
#[inline(never)]
#[optimize(size)]
fn plca_show(desired: crate::plca::Config, snapshot: crate::plca::Snapshot) -> Response {
    let mut out = Response::new();
    let actual = snapshot.config;
    let result = (|| {
        for (name, value) in [
            ("en", u8::from(desired.enabled)),
            ("id", desired.id),
            ("nodes", desired.nodes),
            ("totmr", desired.totmr),
            ("bcount", desired.bcount),
            ("btimer", desired.btimer),
        ] {
            write!(out, "t1s plca cfg {} {}\r\n", name, value)?;
        }
        for (index, (name, value)) in [
            ("PLCIDVER", 0x0a10),
            ("PLCACTRL0", u32::from(actual.enabled) << 15),
            (
                "PLCACTRL1",
                (u32::from(actual.nodes) << 8) | u32::from(actual.id),
            ),
            ("PLCASTATUS", u32::from(snapshot.pst) << 15),
            ("PLCATOTMR", u32::from(actual.totmr)),
            (
                "PLCABURST",
                (u32::from(actual.bcount) << 8) | u32::from(actual.btimer),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            write!(
                out,
                "t1s plca 4/0x{:04X} {} 0x{:08X}\r\n",
                0xca00 + index,
                name,
                value
            )?;
        }
        out.write_str("t1s plca end\r\n")
    })();
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("t1s plca err response-too-long\r\n");
    }
    out
}

#[optimize(size)]
pub(super) async fn execute<
    N: Fn() -> u32,
    M: Fn() -> crate::mac_diag::Snapshot,
    I: crate::settings_flash::Io,
>(
    c: &Console<'_, N, M, I>,
    command: Command,
    out: &mut Response,
) -> Pages {
    match command {
        Command::Plca(request) => execute_plca(c.plca, request, out).await,
        Command::T1sCounters => execute_counters(c.plca, out).await,
        _ => *out = report(c.plca, command),
    }
    Pages::Ready
}

// Keep snapshot formatting outside the asynchronous command dispatcher.
#[inline(never)]
#[optimize(size)]
fn report(plca: &crate::plca::Control, command: Command) -> Response {
    match command {
        Command::T1sStatus => {
            let s = plca.stats.snapshot();
            status(s.state, s.detail, crate::tc6_runtime::identity()[0])
        }
        _ => unreachable!(),
    }
}

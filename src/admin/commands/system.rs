use super::*;

/// The console's version, reported by `system version`: raised when a reply changes in a way an
/// older spenetctl could not read, so spenetctl can tell the user which one to update.
pub(crate) const CONSOLE_API: u32 = 1;

#[inline]
#[optimize(size)]
pub(super) fn parse_command(w: &[W]) -> Command {
    use Command::*;
    match w {
        [W::Reset] => Reset,
        [W::Reset, ..] => Invalid,
        [_, W::Health] => SystemHealth,
        [_, W::Reboot] => SystemReboot,
        [_, W::Reboot, ..] => Invalid,
        [_, W::Clock] => SystemClock,
        [_, W::Clock, ..] => Invalid,
        [_, W::Stats] => SystemStats,
        [_, W::FaultClear] => FaultClear,
        [_, W::Mac] => Mac,
        [_, W::Version] => Version,
        [_, W::Mac | W::Version, ..] => Invalid,
        _ => Unsupported,
    }
}

// This report is requested by the console, never by frame forwarding.
#[cold]
#[inline(never)]
#[optimize(size)]
pub(crate) fn system_stats_page(s: crate::system::Snapshot, page: usize) -> Response {
    let mut out = Response::new();
    let result = if page == 0 {
        write!(out,"stat system.reset.cause {}\r\nstat system.reset.total {}\r\nstat system.reset.watchdog {}\r\nstat system.watchdog.armed {}\r\nstat system.watchdog.timeout-ms {}\r\nstat system.watchdog.init-failed {}\r\nstat system.watchdog.fault {}\r\nstat system.watchdog.stale-owners {}\r\n",
            crate::system::cause_name(s.cause),if s.journal.valid() {s.journal.total}else{0},
            if s.journal.valid() {s.journal.watchdog}else{0},u8::from(s.armed),crate::system::TIMEOUT_MS,
            u8::from(s.init_fault!=0),crate::system::init_fault_name(s.init_fault),s.stale)
            .and_then(|_|write!(out,"stat system.reboot.cancelled {}\r\n",crate::system::reboot_cancelled()))
    } else {
        let present = s.fault.valid();
        let mut result = write!(out, "stat system.fault.present {}\r\n", u8::from(present));
        if present {
            result=result.and_then(|_|write!(out,"stat system.fault.count {}\r\nstat system.fault.kind {}\r\nstat system.fault.mcause 0x{:08X}\r\nstat system.fault.mepc 0x{:08X}\r\nstat system.fault.code {}\r\n",
            s.fault.count,s.fault.name(),s.fault.mcause,s.fault.mepc,s.fault.code));
        }
        result.and_then(|_| out.write_str("system stats end\r\n"))
    };
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
    out
}
#[cfg(test)]
mod system_tests {
    use super::*;
    #[test]
    fn system_replies_fit_two_pages_even_with_maximum_counters() {
        assert_eq!(parse(b"!system stats"), Command::SystemStats);
        assert_eq!(parse(b"!system health"), Command::SystemHealth);
        assert_eq!(parse(b"!system fault-clear"), Command::FaultClear);
        let s = crate::system::Snapshot {
            journal: crate::system::Journal::default().next(4),
            fault: crate::system::Fault::default().next(3, u32::MAX, u32::MAX, u32::MAX),
            cause: 4,
            armed: true,
            init_fault: 3,
            stale: u32::MAX,
        };
        let a = system_stats_page(s, 0);
        let b = system_stats_page(s, 1);
        assert!(a.bytes().len() <= 512 && b.bytes().len() <= 512);
        let text = std::string::String::from_utf8([a.bytes(), b.bytes()].concat()).unwrap();
        assert!(text.contains("stat system.reset.cause watchdog\r\n"));
        assert!(text.contains("stat system.watchdog.timeout-ms 4000\r\n"));
        assert!(text.contains("stat system.fault.mcause 0xFFFFFFFF\r\n"));
        assert!(text.ends_with("system stats end\r\n"));
    }
}

/// Reset reports only. Queue ownership, FDB rows, configuration and faults survive.
pub(crate) fn reset_software(router: &Router, session: &crate::usb_session::Session) {
    router.reset_counters();
    crate::system::reset_stats();
    crate::ncm_tasks::TRAFFIC.reset_stats();
    crate::forward::USB_POLICY.reset_stats();
    #[cfg(feature = "mac-port")]
    crate::forward::T1L_POLICY.reset_stats();
    #[cfg(feature = "t1s")]
    crate::forward::T1S_POLICY.reset_stats();
    #[cfg(feature = "t1l")]
    crate::rmii_recovery::STATS.reset_stats();
    #[cfg(feature = "mac-port")]
    crate::rmii_runtime::reset_counts();
    #[cfg(term_relay)]
    crate::term_control::reset_stats();
    crate::usb_irq::reset_stats();
    crate::dma_irq::reset_stats();
    session.reset_stats();
    embassy_usb::class::cdc_ncm::reset_rejected_ntbs();
}
#[cfg(feature = "t1s")]
pub(crate) async fn execute_reset(
    control: &crate::plca::Control,
    router: &Router,
    session: &crate::usb_session::Session,
    out: &mut Response,
) {
    let request = crate::plca::Request::Reset {
        since_ms: crate::system::now_ms() as u32,
    };
    let submitted = control.submit(request);
    let busy = submitted.is_err_and(|e| e.kind == crate::plca::Kind::Busy);
    if !busy {
        reset_software(router, session);
    }
    let success = match submitted {
        Ok(id) => control.completed_hw(id).await.is_ok(),
        Err(_) => false,
    };
    let _ = out.write_str(if success {
        "reset ok\r\n"
    } else if busy {
        "reset err busy\r\n"
    } else {
        "reset err io\r\n"
    });
}
#[cfg(all(test, feature = "t1s"))]
mod reset_command_tests {
    use super::*;
    use core::{
        future::Future,
        pin::pin,
        task::{Context, Poll, Waker},
    };
    #[test]
    fn unavailable_reset_reports_io_but_clears_the_software_view_without_purging_fdb() {
        if crate::test_support::isolated(
            "management::system::reset_command_tests::unavailable_reset_reports_io_but_clears_the_software_view_without_purging_fdb",
        ) {
            return;
        }
        let c = crate::plca::Control::new();
        let router = Router::new();
        let mut engine = crate::tc6_frames::Engine::new(31);
        engine.observe_rxboe().unwrap();
        c.stats.publish(&engine, 0x44, 9, 10);
        assert_eq!(c.stats.snapshot().isolated_reads, 1);
        let mut bytes = [7; 60];
        bytes[..6].fill(255);
        bytes[6..12].copy_from_slice(&[2, 1, 2, 3, 4, 5]);
        router.link(crate::port::Port::T1l, true);
        router.decide_bytes(crate::port::Port::T1l, &bytes, 3, 3, true, 1);
        #[cfg(switching)]
        assert_eq!(router.fdb_snapshot(1).len(), 1);
        #[cfg(switching)]
        let policy = router.policy();
        let session = crate::usb_session::Session::new();
        let mut reply = Response::empty();
        {
            let mut operation = pin!(execute_reset(&c, &router, &session, &mut reply));
            let mut cx = Context::from_waker(Waker::noop());
            let Poll::Ready(()) = operation.as_mut().poll(&mut cx) else {
                panic!("stopped port must reply")
            };
        }
        assert_eq!(reply.bytes(), b"reset err io\r\n");
        assert_eq!(c.stats.snapshot().isolated_reads, 0);
        assert_eq!(
            (c.stats.snapshot().state, c.stats.snapshot().detail),
            (0x44, 9)
        );
        #[cfg(switching)]
        assert_eq!(router.fdb_snapshot(1).len(), 1);
        #[cfg(switching)]
        assert_eq!(router.policy(), policy);
        c.apply_deferred_reset(&mut engine);
        c.stats.publish(&engine, 2, 0, 11);
        assert_eq!(c.stats.snapshot().isolated_reads, 0);
    }
}

// This report is requested by the console, never by frame forwarding.
#[cold]
#[inline(never)]
#[optimize(size)]
pub(crate) fn system_health(
    #[cfg(feature = "mac-port")] mac: &crate::mac_diag::Snapshot,
    session: &crate::usb_session::Session,
    #[cfg(feature = "t1l")] t1l: &crate::t1l_config::Snapshot,
    #[cfg(feature = "t1s")] t1s: (&crate::tc6_stats::Snapshot, &crate::tc6_recovery::Snapshot),
    config: crate::health::Health,
) -> Response {
    use crate::health::{self, Health};
    let system = crate::system::snapshot(crate::system::now_ms() as u32);
    #[cfg(term_relay)]
    let term = crate::term_control::snapshot();
    #[cfg(term_relay)]
    let term_state = match term.state {
        crate::term::State::Unknown => 0,
        crate::term::State::Off => 1,
        crate::term::State::On => 2,
    };
    let modules = [
        (
            "system",
            Health::system(
                system.armed,
                crate::clock_boot::healthy(),
                system.fault.valid(),
            ),
        ),
        ("usb", Health::usb(true, session.active() != 0)),
        #[cfg(feature = "mac-port")]
        ("mac", Health::mac(mac.initialized, mac.up)),
        #[cfg(feature = "t1s")]
        (
            "t1s",
            Health::t1s(t1s.0.state == 2, t1s.1.first_state != 0, t1s.0.state == 0),
        ),
        #[cfg(feature = "t1l")]
        (
            "t1l",
            Health::t1l(
                t1l.id != 0,
                t1l.failed,
                crate::rmii_recovery::STATS.snapshot()
                    [crate::rmii_recovery::Counter::Unrepaired as usize]
                    != 0,
                t1l.pending,
                t1l.observation.valid,
                t1l.observation.up,
            ),
        ),
        #[cfg(term_relay)]
        ("term", Health::term(term.busy, term_state)),
        ("config", config),
    ];
    let mut out = Response::new();
    let _ = health::write(&mut out, &modules);
    out
}

pub(crate) fn reboot_reply(accepted: bool, blocked: bool) -> Response {
    let mut out = Response::new();
    let _ = out.write_str(if accepted {
        "system reboot queued\r\n"
    } else if blocked {
        "system reboot err busy\r\n"
    } else {
        "system reboot err io\r\n"
    });
    out
}
#[cfg(test)]
mod clock_command_tests {
    use super::*;
    #[test]
    fn clock_report_is_a_real_command_and_rejects_trailing_arguments() {
        assert_ne!(parse(b"!system clock"), Command::Unsupported);
        assert_eq!(parse(b"!system clock extra"), Command::Invalid);
    }
}
#[inline]
#[optimize(size)]
pub(super) fn write_reply(
    command: Command,
    mac: [u8; 6],
    build: &Build<'_>,
    mut out: &mut Response,
) -> fmt::Result {
    use Command::*;
    match command {
        Mac => write!(
            out,
            "system mac {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}\r\n",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        ),
        Reset => out.write_str("reset err transport-required\r\n"),
        SystemReboot => out.write_str("system reboot err transport-required\r\n"),
        SystemClock => crate::clock_boot::snapshot().write(&mut out),
        SystemStats => out.write_str("system stats err transport-required\r\n"),
        SystemHealth => out.write_str("system health err transport-required\r\n"),
        FaultClear => {
            crate::system::clear_fault();
            out.write_str("system fault-clear ok\r\n")
        }
        Version => write!(
            out,
            "system version {} {} {} dirty={} firmware={} api={}\r\n",
            build.date,
            build.time,
            build.revision,
            build.dirty,
            crate::settings::format::FIRMWARE,
            CONSOLE_API
        ),
        _ => unreachable!(),
    }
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
    let response = match command {
        Command::SystemReboot => {
            // The request may save pending settings right away.
            crate::settings_flash::spi_quiet().await;
            #[cfg(feature = "t1l")]
            let blocked = c.t1l.snapshot().pending;
            #[cfg(not(feature = "t1l"))]
            let blocked = false;
            reboot_reply(
                c.reboot
                    .request(blocked, || c.settings.prepare_reboot().is_ok()),
                blocked,
            )
        }
        Command::SystemHealth => system_health(
            #[cfg(feature = "mac-port")]
            &(c.mac_snapshot)(),
            c.session,
            #[cfg(feature = "t1l")]
            &c.t1l.snapshot(),
            #[cfg(feature = "t1s")]
            (&c.plca.stats.snapshot(), &c.plca.recovery.snapshot()),
            c.settings.health(),
        ),
        Command::SystemStats => {
            return Pages::System(crate::system::snapshot((c.now_ms)()));
        }
        Command::Reset => {
            #[cfg(feature = "t1s")]
            execute_reset(c.plca, c.router, c.session, out).await;
            #[cfg(not(feature = "t1s"))]
            {
                reset_software(c.router, c.session);
                let _ = out.write_str("reset ok\r\n");
            }
            return Pages::Ready;
        }
        _ => return Pages::Command,
    };
    *out = response;
    Pages::Ready
}

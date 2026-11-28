use super::*;
#[inline]
#[optimize(size)]
pub(super) fn parse_command(w: &[W], t: &[&str]) -> Command {
    use Command::*;
    match w {
        [_, W::Status] => Switch,

        [_, W::Fdb] => Fdb,

        [_, W::Mode] => Mode(None),
        [_, W::Mode, _] => crate::switch::Mode::parse(t[2])
            .map(|m| Mode(Some(m)))
            .unwrap_or(SwitchError("mode", "name")),
        [_, verb @ (W::Isolate | W::Forward | W::Mirror), _, _, _] => {
            match (t[2].parse::<u8>(), t[3].parse::<u8>(), t[4]) {
                (Ok(a), Ok(b), "0" | "1") if a < 3 && b < 3 && a != b => {
                    SwitchEdit(verb.text(), a, b, t[4] == "1")
                }
                _ => SwitchError(verb.text(), "arg"),
            }
        }
        [
            _,
            verb @ (W::Mode | W::Isolate | W::Forward | W::Mirror),
            ..,
        ] => SwitchError(verb.text(), "arg"),
        [_, W::Status, ..] => Invalid,
        _ => Unsupported,
    }
}

#[cfg(test)]
mod fdb_admin_tests {
    use super::*;
    use crate::{fdb::Fdb, port::Port, routing::Router};
    #[test]
    fn fdb_listing_is_read_only_complete_and_packet_bounded() {
        assert_eq!(parse(b"!switch fdb"), Command::Fdb);
        assert_eq!(parse(b"!switch fdb extra"), Command::Unsupported);
        let mut f = Fdb::new();
        for n in 0..32 {
            f.learn([2, 0, 0, 0, 0, n], Port::T1s, u32::MAX - 1000);
        }
        let before = f.counters();
        let rows = f.snapshot(999);
        assert_eq!(f.counters(), before);
        assert_eq!(rows.len(), 32);
        assert_eq!(rows.entries()[0].age_ms, 2000);
        f.flush_port(Port::T1s);
        assert_eq!(
            rows.len(),
            32,
            "owned snapshot must outlive router mutation"
        );
        let mut text = std::string::String::new();
        for page in 0..fdb_pages(&rows) {
            let r = fdb_page(&rows, page);
            assert!(r.bytes().len() <= 512);
            text.push_str(core::str::from_utf8(r.bytes()).unwrap());
        }
        assert_eq!(text.lines().filter(|l| l.starts_with("fdb ")).count(), 32);
        assert!(text.contains("fdb 02:00:00:00:00:00 2 t1s 2\r\n"));
        assert_eq!(text.matches("switch fdb end age-ms=300000\r\n").count(), 1);
        let empty = f.snapshot(999);
        assert_eq!(fdb_pages(&empty), 1);
        assert_eq!(
            fdb_page(&empty, 0).bytes(),
            b"switch fdb end age-ms=300000\r\n"
        );
    }
    #[test]
    fn flood_excludes_broadcast_and_purges_count_port_down_events() {
        let router = Router::new();
        router.link(Port::T1s, true);
        router.link(Port::T1l, true);
        router.maintain(1, true, 0);
        let mut frame = [0; 60];
        frame[..6].fill(255);
        frame[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1]);
        router.decide_bytes(Port::Usb, &frame, 1, 1, true, 0);
        frame[..6].copy_from_slice(&[2, 0, 0, 0, 0, 9]);
        router.decide_bytes(Port::Usb, &frame, 1, 1, true, 1);
        router.link(Port::T1s, false);
        router.link(Port::T1s, false);
        let before = router.snapshot();
        let response = switch_page(&router, &[PortTotals::default(); 3], 0);
        let text = core::str::from_utf8(response.bytes()).unwrap();
        for field in ["learned 1", "aged 0", "purges 1"] {
            assert!(text.contains(&format!("stat switch.fdb.{}\r\n", field)));
        }
        assert!(text.contains("stat switch.flooded 1\r\n"));
        assert_eq!(router.snapshot(), before);
        router.maintain(3, true, 2);
        assert_eq!(
            router.snapshot().1.purges,
            2,
            "coalesced USB epoch down/up is also one purge"
        );
    }
    #[test]
    fn every_status_page_fits_one_packet_and_the_last_ends_the_report() {
        let router = Router::new();
        let max = PortTotals {
            rx: u32::MAX,
            tx: u32::MAX,
            drop: u32::MAX,
            errors: u32::MAX,
            holds: [u32::MAX; 4],
        };
        let mut text = std::string::String::new();
        for page in 0..SWITCH_PAGES {
            let r = switch_page(&router, &[max; 3], page);
            assert!(
                r.bytes().len() + 4 * 9 <= 512,
                "room for maximum table counters"
            );
            text.push_str(core::str::from_utf8(r.bytes()).unwrap());
        }
        for port in 0..3 {
            for name in [
                "rx",
                "tx",
                "drop",
                "errors",
                "holds",
                "hold-max-ms",
                "hold-expired",
                "holding",
            ] {
                assert!(text.contains(&format!("stat switch.port{port}.{name} 4294967295\r\n")));
            }
        }
        assert!(text.starts_with("stat switch.mode "));
        assert_eq!(text.matches("switch status end\r\n").count(), 1);
        assert!(text.ends_with("switch status end\r\n"));
    }
    #[test]
    fn a_port_with_its_link_up_shows_up_whatever_its_phy() {
        let router = Router::new();
        for port in [Port::Usb, Port::T1l, Port::T1s] {
            router.link(port, true);
        }
        for page in 1..SWITCH_PAGES {
            let r = switch_page(&router, &[PortTotals::default(); 3], page);
            let text = core::str::from_utf8(r.bytes()).unwrap();
            assert!(
                text.contains(&format!("stat switch.port{}.up 1\r\n", page - 1)),
                "{text}"
            );
        }
    }
}

/// Page 0: mode and address table; pages 1 to 3: one port each.
pub(crate) const SWITCH_PAGES: usize = 4;

pub(crate) fn switch_page(router: &Router, totals: &[PortTotals; 3], page: usize) -> Response {
    let mut out = Response::new();
    let (f, c) = router.snapshot();
    let result = if page == 0 {
        write!(
            out,
            "stat switch.mode {}\r\nstat switch.fdb.learned {}\r\nstat switch.fdb.aged {}\r\nstat switch.fdb.purges {}\r\nstat switch.flooded {}\r\n",
            router.mode().map_or("custom", |m| m.name()),
            f.learn,
            f.aged,
            c.purges,
            c.unknown
        )
    } else {
        let port = page - 1;
        let (masks, available) = router.policy();
        #[cfg(not(all(feature = "mac-port", feature = "t1s")))]
        let available = available
            & (1 | if cfg!(feature = "mac-port") { 2 } else { 0 }
                | if cfg!(feature = "t1s") { 4 } else { 0 });
        let t = totals[port];
        write!(
            out,
            "stat switch.port{port}.name {}\r\nstat switch.port{port}.up {}\r\nstat switch.port{port}.egress-allowed 0x{:02x}\r\nstat switch.port{port}.mirror-to 0x{:02x}\r\nstat switch.port{port}.rx {}\r\nstat switch.port{port}.tx {}\r\nstat switch.port{port}.drop {}\r\nstat switch.port{port}.errors {}\r\n",
            port_name(port),
            (available >> port) & 1,
            masks[port],
            router.masks().1[port],
            t.rx,
            t.tx,
            t.drop,
            t.errors
        )
        .and_then(|_| write_holds(&mut out, "switch", port, t.holds))
    };
    let result = if page + 1 == SWITCH_PAGES {
        result.and_then(|_| out.write_str("switch status end\r\n"))
    } else {
        result
    };
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
    out
}

pub(crate) fn fdb_pages(rows: &crate::fdb::Snapshot) -> usize {
    (rows.len() + 7).max(8) / 8
}

pub(crate) fn fdb_page(rows: &crate::fdb::Snapshot, page: usize) -> Response {
    let mut out = Response::new();
    let start = page * 8;
    for row in rows.entries().iter().skip(start).take(8) {
        let [a, b, c, d, e, f] = row.mac;
        let name = port_name(usize::from(row.port));
        let _ = write!(
            out,
            "fdb {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} {} {} {}\r\n",
            a,
            b,
            c,
            d,
            e,
            f,
            row.port,
            name,
            row.age_ms / 1000
        );
    }
    if page + 1 == fdb_pages(rows) {
        let _ = out.write_str("switch fdb end age-ms=300000\r\n");
    }
    out
}
#[inline]
#[optimize(size)]
pub(super) fn write_reply(command: Command, router: &Router, out: &mut Response) -> fmt::Result {
    use Command::*;
    match command {
        Fdb => out.write_str("switch fdb err transport-required\r\n"),

        Switch => out.write_str("switch status err transport-required\r\n"),
        SwitchError(verb, why) => write!(out, "switch {} err {}\r\n", verb, why),

        Mode(mode) => {
            if let Some(mode) = mode {
                router.set_mode(mode);
            }
            write!(
                out,
                "switch mode {}\r\n",
                router.mode().map_or("custom", |m| m.name())
            )
        }

        SwitchEdit(verb, a, b, on) => {
            let okay = match verb {
                "isolate" => router.set_isolate(a, b, on),
                "forward" => router.set_forward(a, b, on),
                "mirror" => router.set_mirror(a, b, on),
                _ => false,
            };
            if okay {
                write!(out, "switch {} {} {} {} ok\r\n", verb, a, b, u8::from(on))
            } else {
                write!(out, "switch {} err arg\r\n", verb)
            }
        }
        _ => unreachable!(),
    }
}

#[optimize(size)]
pub(super) fn pages<
    N: Fn() -> u32,
    M: Fn() -> crate::mac_diag::Snapshot,
    I: crate::settings_flash::Io,
>(
    c: &Console<'_, N, M, I>,
    command: Command,
) -> Pages {
    match command {
        Command::Fdb => Pages::Fdb(c.router.fdb_snapshot((c.now_ms)())),
        _ => Pages::Switch(port_totals(c)),
    }
}

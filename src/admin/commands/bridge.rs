use super::*;

pub(super) fn parse_command(w: &[W]) -> Command {
    match w {
        [_, W::Status] => Command::Bridge,
        [_, W::Status, ..] => Command::Invalid,
        _ => Command::Unsupported,
    }
}

/// USB, then the variant's link.
const PORTS: [usize; 2] = [0, if cfg!(feature = "mac-port") { 1 } else { 2 }];
/// One page per port.
pub(crate) const BRIDGE_PAGES: usize = PORTS.len();

/// One port per page, USB first: whether it is up, what it received, sent and lost, and the
/// frames that waited for room in its queue.
pub(crate) fn bridge_page(router: &Router, totals: &[PortTotals; 3], side: usize) -> Response {
    let mut out = Response::new();
    let id = PORTS[side];
    let t = totals[id];
    let result = write!(
        out,
        "stat bridge.port{side}.name {}\r\nstat bridge.port{side}.up {}\r\nstat bridge.port{side}.rx {}\r\nstat bridge.port{side}.tx {}\r\nstat bridge.port{side}.drop {}\r\nstat bridge.port{side}.errors {}\r\n",
        port_name(id),
        (router.available() >> id) & 1,
        t.rx,
        t.tx,
        t.drop,
        t.errors
    )
    .and_then(|_| write_holds(&mut out, "bridge", side, t.holds));
    let result = if side + 1 == BRIDGE_PAGES {
        result.and_then(|_| out.write_str("bridge status end\r\n"))
    } else {
        result
    };
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
    out
}

pub(super) fn pages<
    N: Fn() -> u32,
    M: Fn() -> crate::mac_diag::Snapshot,
    I: crate::settings_flash::Io,
>(
    c: &Console<'_, N, M, I>,
) -> Pages {
    Pages::Bridge(port_totals(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_port_fits_one_packet_and_the_last_ends_the_report() {
        let router = Router::new();
        let max = PortTotals {
            rx: u32::MAX,
            tx: u32::MAX,
            drop: u32::MAX,
            errors: u32::MAX,
            holds: [u32::MAX; 4],
        };
        let mut text = std::string::String::new();
        for side in 0..BRIDGE_PAGES {
            let r = bridge_page(&router, &[max; 3], side);
            assert!(r.bytes().len() <= 512);
            text.push_str(core::str::from_utf8(r.bytes()).unwrap());
        }
        assert!(text.starts_with("stat bridge.port0.name usb\r\nstat bridge.port0.up 0\r\n"));
        let link = if cfg!(feature = "t1l") {
            "rmii-t1l"
        } else if cfg!(feature = "10base-t") {
            "internal-10"
        } else {
            "t1s"
        };
        assert!(text.contains(&format!("stat bridge.port1.name {link}\r\n")));
        for side in 0..2 {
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
                assert!(text.contains(&format!("stat bridge.port{side}.{name} 4294967295\r\n")));
            }
        }
        assert_eq!(text.matches("bridge status end\r\n").count(), 1);
        assert!(text.ends_with("bridge status end\r\n"));
    }
}

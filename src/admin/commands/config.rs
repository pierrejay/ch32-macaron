use super::*;
#[inline]
#[optimize(size)]
pub(super) fn parse_command(w: &[W], t: &[&str]) -> Command {
    use Command::*;
    match w {
        [_, W::Mac, ..] => ConfigMac(crate::mac_config::parse(&t[2..])),

        [_, W::Show] => Config,

        [_, W::Save] => Save,

        [_, W::Status] => ConfigStatus,
        [_, W::Erase] => ConfigErase,
        [_, verb @ (W::Status | W::Erase), ..] => ConfigError(verb.text()),
        [_, W::Show | W::Save, ..] => Invalid,
        _ => Unsupported,
    }
}
#[inline]
#[optimize(size)]
pub(super) fn write_reply<I: crate::settings_flash::Io>(
    command: Command,
    router: &Router,
    mac: [u8; 6],
    settings: &crate::settings_runtime::RuntimeSettings<I>,
    out: &mut Response,
) -> fmt::Result {
    use Command::*;
    match command {
        ConfigMac(cmd) => {
            let stored = match cmd {
                crate::mac_config::Command::Set(value) => {
                    settings.observe_mac(value, crate::system::now_ms() as u32);
                    settings.config().mac()
                }
                _ => settings.config().mac(),
            };

            match cmd {
                crate::mac_config::Command::Error(why) => write!(out, "config mac err {why}\r\n"),

                _ => crate::mac_control::active(mac).report(stored, out),
            }
        }

        Config => show_page(router, settings, 0, out),

        Save => match settings.save(router.persisted_policy()) {
            Ok(crate::settings::Saved::Written { .. }) => out.write_str("config save ok\r\n"),
            Ok(crate::settings::Saved::Unchanged) => out.write_str("config save unchanged\r\n"),
            Err(error) => write!(out, "config save err {}\r\n", error.reason()),
        },

        ConfigError(verb) => write!(out, "config {} err arg\r\n", verb),
        ConfigStatus => status(settings.report(), out),
        ConfigErase => out.write_str(if settings.erase().is_ok() {
            "config erase ok\r\n"
        } else {
            "config erase err flash\r\n"
        }),
        _ => unreachable!(),
    }
}

#[inline(never)]
#[optimize(size)]
pub(super) fn status(r: crate::settings_runtime::Report, out: &mut Response) -> fmt::Result {
    use crate::settings::{DefaultReason as D, Selection};
    let state = match r.status.selection {
        Selection::Active { .. } => "loaded",
        Selection::Defaults(reason) => match reason {
            D::Blank | D::Unread => "blank",
            D::ReadError => "read-error",
            D::SchemaMismatch => "schema-mismatch",
            D::CompositionMismatch => "composition-mismatch",
            D::Foreign | D::Corrupt => "rejected",
        },
    };
    use crate::health::Health;
    let health = r.status.health(r.unsaved, r.pending, r.exhausted);
    let health = if !matches!(
        health,
        Health::SettingsReadError | Health::StorageUnconfirmed
    ) && r.erased
    {
        Health::RestartRequired
    } else {
        health
    };
    let reason = health.message();
    write!(
        out,
        "stat config.state {}\r\nstat config.reason {}\r\nstat config.pending {}\r\nstat config.unsaved {}\r\nstat config.slot {}\r\nstat config.generation {}\r\nconfig status end\r\n",
        state,
        reason,
        u8::from(r.pending),
        u8::from(r.unsaved),
        r.slot,
        r.generation
    )
}
#[cfg(any(feature = "t1l", feature = "t1s"))]
#[optimize(size)]
pub(super) fn show_complements(
    config: crate::settings::format::Config,
    out: &mut Response,
) -> fmt::Result {
    #[cfg(feature = "t1s")]
    {
        let [enabled, id, nodes, timer, count, burst] = config.plca();
        write!(
            out,
            "stat config.plca.enabled {}\r\nstat config.plca.id {}\r\nstat config.plca.nodes {}\r\nstat config.plca.to-timer {}\r\nstat config.plca.burst-count {}\r\nstat config.plca.burst-timer {}\r\nstat config.term {}\r\n",
            enabled,
            id,
            nodes,
            timer,
            count,
            burst,
            config.term()
        )?;
    }
    #[cfg(feature = "t1l")]
    {
        let c = crate::t1l_config::Config::decode(config.t1l());
        write!(out, "stat config.t1l.valid {}\r\n", u8::from(c.is_some()))?;
        if let Some(c) = c {
            write!(
                out,
                "stat config.t1l.autoneg {}\r\nstat config.t1l.role {}\r\nstat config.t1l.level-vpp {}\r\n",
                u8::from(c.an),
                c.role_name(),
                c.level()
            )?;
        }
    }
    Ok(())
}

#[optimize(size)]
pub(super) fn show_ports(
    config: crate::settings::format::Config,
    out: &mut Response,
) -> fmt::Result {
    // The stored settings' port order, including port kinds no variant builds.
    let names = [
        "usb",
        "rmii-eth",
        "rmii-t1l",
        "rmii-t1s",
        "spi-t1s",
        "spi-t1l",
        "internal-10",
    ];
    for (name, port) in names.into_iter().zip(config.0[..28].chunks_exact(4)) {
        write!(
            out,
            "stat config.{}.egress-mask 0x{:02x}\r\nstat config.{}.mirror-mask 0x{:02x}\r\n",
            name, port[0], name, port[1]
        )?;
    }
    Ok(())
}

/// `config show`: forwarding masks (switch only), port settings, then the stored page.
pub(super) const PAGES: usize = 3 - PAGES_SKIPPED;
const PAGES_SKIPPED: usize = if cfg!(switching) { 0 } else { 1 };

#[inline(never)]
#[optimize(size)]
fn show_page<I: crate::settings_flash::Io>(
    router: &Router,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
    page: usize,
    out: &mut Response,
) -> fmt::Result {
    let (masks, mirrors) = router.masks();
    let config = settings.config().with_switch(masks, mirrors);
    // The forwarding masks belong to the switch: a bridge starts on the next page.
    match page + PAGES_SKIPPED {
        0 => show_ports(config, out),
        #[cfg(any(feature = "t1l", feature = "t1s"))]
        1 => show_complements(config, out),
        // The internal PHY has no settings of its own: its page stays empty.
        #[cfg(not(any(feature = "t1l", feature = "t1s")))]
        1 => Ok(()),
        _ => {
            settings.write_config(out, router.persisted_policy())?;
            out.write_str("config show end\r\n")
        }
    }
}

#[optimize(size)]
pub(crate) fn page<I: crate::settings_flash::Io>(
    router: &Router,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
    page: usize,
) -> Response {
    let mut out = Response::new();
    if show_page(router, settings, page, &mut out).is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
    out
}

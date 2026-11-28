//! The text console: command parsing and dispatch. Commands return bounded replies after
//! releasing any borrowed switch state.
#[path = "commands/config.rs"]
mod config;
#[path = "commands/usb.rs"]
pub(crate) mod usb;

#[cfg(not(switching))]
#[path = "commands/bridge.rs"]
mod bridge;
#[path = "commands/ports.rs"]
mod ports;
#[cfg(switching)]
#[path = "commands/switch.rs"]
mod switch;
#[path = "commands/system.rs"]
mod system;
#[cfg(feature = "t1l")]
#[path = "commands/t1l.rs"]
mod t1l;
#[cfg(feature = "t1s")]
#[path = "commands/t1s.rs"]
mod t1s;
#[cfg(term_relay)]
#[path = "commands/term.rs"]
mod term;

#[cfg(not(switching))]
pub(crate) use bridge::{BRIDGE_PAGES, bridge_page};
pub(crate) use ports::{PortTotals, port_totals, write_holds};
#[cfg(switching)]
pub(crate) use switch::{SWITCH_PAGES, fdb_page, fdb_pages, switch_page};

#[cfg(test)]
pub(crate) use system::CONSOLE_API;
#[cfg(test)]
pub(crate) use system::system_health;
pub(crate) use system::system_stats_page;

#[path = "commands/pages.rs"]
mod pages;
pub(crate) use pages::Pages;

// What the console reads; each peripheral stays owned by its own task.
pub(crate) struct Console<'a, N, M, I: crate::settings_flash::Io> {
    pub(crate) router: &'a Router,
    pub(crate) session: &'a crate::usb_session::Session,
    pub(crate) mac: [u8; 6],
    pub(crate) build: Build<'a>,
    #[cfg(feature = "t1s")]
    pub(crate) plca: &'a crate::plca::Control,
    #[cfg(feature = "t1l")]
    pub(crate) t1l: &'a crate::t1l_control::Control,
    pub(crate) now_ms: N,
    // Read only for the MAC port's reports.
    #[cfg_attr(not(feature = "mac-port"), allow(dead_code))]
    pub(crate) mac_snapshot: M,
    pub(crate) settings: &'a crate::settings_runtime::RuntimeSettings<I>,
    pub(crate) reboot: &'a crate::reboot::Reboot,
}
impl<N: Fn() -> u32, M: Fn() -> crate::mac_diag::Snapshot, I: crate::settings_flash::Io>
    Console<'_, N, M, I>
{
    #[optimize(size)]
    pub(crate) async fn execute(&self, command: Command, out: &mut Response) -> Pages {
        use Command::*;
        match command {
            SystemReboot | SystemHealth | SystemStats | Reset => {
                system::execute(self, command, out).await
            }
            #[cfg(feature = "t1s")]
            T1sStatus | T1sCounters | Plca(_) => t1s::execute(self, command, out).await,
            #[cfg(feature = "mac-port")]
            MacStatus => {
                *out = ports::mac_status(&(self.mac_snapshot)());
                Pages::Ready
            }
            #[cfg(feature = "t1l")]
            T1lSet(config) => {
                t1l::execute_t1l(self.t1l, config, out).await;
                Pages::Ready
            }
            #[cfg(switching)]
            Fdb | Switch => switch::pages(self, command),
            #[cfg(not(switching))]
            Bridge => bridge::pages(self),
            Config => Pages::Config,
            // These touch the Flash when their first page is formatted, in the same turn
            // as this return: let a T1S transfer in flight finish first.
            Save | ConfigErase => {
                crate::settings_flash::spi_quiet().await;
                Pages::Command
            }
            _ => Pages::Command,
        }
    }
}

use crate::routing::Router;
use core::fmt::{self, Write};

pub const LINE_BYTES: usize = 96;
// Reports larger than this are formatted one page at a time.
pub const RESPONSE_BYTES: usize = 768;

pub const USB_PRODUCT: &str = "CH32V307 USB-Eth Bridge";

// The string descriptor (2-byte header and UTF-16) must be strictly shorter than the
// 64-byte control buffer.
const _: () = assert!(USB_PRODUCT.len() * 2 + 2 < 64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    #[cfg(feature = "t1s")]
    Plca(crate::plca::Request),
    #[cfg(feature = "t1s")]
    T1sStatus,
    #[cfg(feature = "t1s")]
    T1sCounters,
    ConfigMac(crate::mac_config::Command),
    #[cfg(term_relay)]
    Term(crate::term::Command),
    UsbStatus,
    UsbError,
    SystemHealth,
    SystemClock,
    SystemReboot,
    Reset,
    SystemStats,
    #[cfg(feature = "t1l")]
    T1lConfig,
    #[cfg(feature = "t1l")]
    T1lStatus,
    #[cfg(feature = "t1l")]
    T1lDiagnostics,
    #[cfg(feature = "t1l")]
    T1lSet(crate::t1l_config::Config),
    #[cfg(feature = "t1l")]
    T1lError(&'static str, &'static str),
    #[cfg(feature = "mac-port")]
    MacStatus,
    FaultClear,

    Mac,
    Version,

    #[cfg(switching)]
    Switch,
    #[cfg(switching)]
    Fdb,
    #[cfg(switching)]
    Mode(Option<crate::switch::Mode>),
    #[cfg(switching)]
    SwitchEdit(&'static str, u8, u8, bool),
    #[cfg(switching)]
    SwitchError(&'static str, &'static str),
    #[cfg(not(switching))]
    Bridge,

    Config,

    Save,

    ConfigStatus,
    ConfigError(&'static str),
    ConfigErase,
    Invalid,
    Unsupported,
}
pub struct Parser {
    bytes: [u8; LINE_BYTES],
    len: usize,
    discard: bool,
    eol: bool,
    completed_len: usize,
}
impl Parser {
    pub const fn new() -> Self {
        Self {
            bytes: [0; LINE_BYTES],
            len: 0,
            discard: false,
            eol: false,
            completed_len: 0,
        }
    }
    /// A transport boundary discards partial commands, never already applied policy.
    pub fn reset(&mut self) {
        self.len = 0;
        self.discard = false;
        self.eol = false;
        self.completed_len = 0;
    }
    /// The completed line remains intact until the reply is sent. No second parse
    /// or copied command buffer is needed to name a rejected command.
    pub fn error_reply(&self, command: Command) -> Option<Response> {
        if !matches!(command, Command::Invalid | Command::Unsupported) {
            return None;
        }
        let mut out = Response::new();
        let line = &self.bytes[..self.completed_len];
        let head = line
            .strip_prefix(b"!")
            .unwrap_or(line)
            .split(|b| b.is_ascii_whitespace())
            .next()
            .unwrap_or(&[]);
        let name = if !head.is_empty()
            && head
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        {
            core::str::from_utf8(head).unwrap_or("?")
        } else {
            "?"
        };
        let code = if matches!(command, Command::Invalid) {
            "arg"
        } else {
            "unknown"
        };
        let _ = write!(out, "{name} err {code}\r\n");
        Some(out)
    }
    pub fn push(&mut self, byte: u8) -> Option<Command> {
        if byte == b'\r' || byte == b'\n' {
            if self.eol {
                return None;
            }
            self.eol = true;
            let command = if self.discard {
                Some(Command::Invalid)
            } else if self.len == 0 {
                None
            } else {
                Some(parse(&self.bytes[..self.len]))
            };
            self.completed_len = self.len;
            self.len = 0;
            self.discard = false;
            return command;
        }
        self.eol = false;
        if self.discard {
            return None;
        }
        if (!byte.is_ascii_graphic() && byte != b' ' && byte != b'\t') || self.len == LINE_BYTES {
            self.discard = true;
            return None;
        }
        self.bytes[self.len] = byte;
        self.len += 1;
        None
    }
}
// Parsing console input is cold and never runs in the frame forwarding path.
#[cold]
#[inline(never)]
#[optimize(size)]
fn parse(line: &[u8]) -> Command {
    use Command::*;
    if line.first() != Some(&b'!') {
        return Invalid;
    }
    let Ok(text) = core::str::from_utf8(&line[1..]) else {
        return Invalid;
    };
    let mut words = text.split_ascii_whitespace();
    let mut tokens = [""; if cfg!(feature = "t1s") { 9 } else { 7 }];
    let mut keys = [W::Other; if cfg!(feature = "t1s") { 9 } else { 7 }];
    let mut count = 0;
    for word in words.by_ref() {
        if count == tokens.len() {
            return Invalid;
        }
        tokens[count] = word;
        keys[count] = W::of(word);
        count += 1;
    }
    let (w, t) = (&keys[..count], &tokens[..count]);
    match w.first() {
        Some(W::Usb) => match w {
            [_, W::Status] => UsbStatus,
            [_, W::Status, ..] => UsbError,
            _ => Unsupported,
        },
        #[cfg(feature = "t1s")]
        Some(W::T1s) => t1s::parse_command(w, t),
        #[cfg(switching)]
        Some(W::Switch) => switch::parse_command(w, t),
        #[cfg(not(switching))]
        Some(W::Bridge) => bridge::parse_command(w),
        #[cfg(feature = "t1l")]
        Some(W::T1l) => t1l::parse_command(w, t),
        #[cfg(feature = "mac-port")]
        Some(W::Mac) => match w {
            [_, W::Status] => MacStatus,
            [_, W::Status, ..] => Invalid,
            _ => Unsupported,
        },
        Some(W::Config) => config::parse_command(w, t),
        #[cfg(term_relay)]
        Some(W::Term) => term::parse_command(t),

        Some(W::System | W::Reset) => system::parse_command(w),
        _ => Unsupported,
    }
}

/// Console keywords. Each token is looked up once; the parsers then compare
/// small numbers instead of strings.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum W {
    Reset,
    System,
    Config,
    Switch,
    Bridge,
    T1s,
    T1l,
    Mac,
    Usb,
    Term,
    Status,
    Stats,
    Health,
    Reboot,
    Clock,
    FaultClear,
    Hang,
    Panic,
    Fault,
    Version,
    Show,
    Save,
    Erase,
    Fdb,
    Queues,
    Mode,
    Isolate,
    Forward,
    Mirror,
    Recovery,
    Counters,
    Plca,
    Diagnostics,
    Inject,
    Sample,
    Margins,
    Set,
    Other,
}
const WORDS: [(&str, W); W::Other as usize] = [
    ("reset", W::Reset),
    ("system", W::System),
    ("config", W::Config),
    ("switch", W::Switch),
    ("bridge", W::Bridge),
    ("t1s", W::T1s),
    ("t1l", W::T1l),
    ("mac", W::Mac),
    ("usb", W::Usb),
    ("term", W::Term),
    ("status", W::Status),
    ("stats", W::Stats),
    ("health", W::Health),
    ("reboot", W::Reboot),
    ("clock", W::Clock),
    ("fault-clear", W::FaultClear),
    ("hang", W::Hang),
    ("panic", W::Panic),
    ("fault", W::Fault),
    ("version", W::Version),
    ("show", W::Show),
    ("save", W::Save),
    ("erase", W::Erase),
    ("fdb", W::Fdb),
    ("queues", W::Queues),
    ("mode", W::Mode),
    ("isolate", W::Isolate),
    ("forward", W::Forward),
    ("mirror", W::Mirror),
    ("recovery", W::Recovery),
    ("counters", W::Counters),
    ("plca", W::Plca),
    ("diagnostics", W::Diagnostics),
    ("inject", W::Inject),
    ("sample", W::Sample),
    ("margins", W::Margins),
    ("set", W::Set),
];
impl W {
    pub(crate) fn of(token: &str) -> Self {
        WORDS
            .iter()
            .find(|(word, _)| *word == token)
            .map_or(W::Other, |&(_, w)| w)
    }
    pub(crate) fn text(self) -> &'static str {
        WORDS
            .iter()
            .find(|&&(_, w)| w == self)
            .map_or("", |&(word, _)| word)
    }
}
#[cfg(test)]
#[test]
fn every_console_keyword_maps_to_its_own_word_and_back() {
    for (index, &(word, w)) in WORDS.iter().enumerate() {
        assert_eq!((W::of(word), w.text()), (w, word));
        assert!(
            WORDS[..index].iter().all(|&(_, other)| other != w),
            "{word}"
        );
    }
    assert_eq!(W::of("status"), W::Status);
    assert_eq!(W::of("fault-clear"), W::FaultClear);
    assert_eq!(W::of("statu"), W::Other);
}

pub struct Build<'a> {
    pub revision: &'a str,
    pub dirty: &'a str,
    pub date: &'a str,
    pub time: &'a str,
}

pub struct Response {
    bytes: [u8; RESPONSE_BYTES],
    len: usize,
}
impl Response {
    pub(crate) fn empty() -> Self {
        Self::new()
    }
    fn new() -> Self {
        Self {
            bytes: [0; RESPONSE_BYTES],
            len: 0,
        }
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

impl Write for Response {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > self.bytes.len() - self.len {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + text.len()].copy_from_slice(text.as_bytes());
        self.len += text.len();
        Ok(())
    }
    // One shared formatting entry for the whole console, not one per write!.
    #[inline(never)]
    fn write_fmt(&mut self, args: fmt::Arguments<'_>) -> fmt::Result {
        fmt::write(self, args)
    }
}
/// A bounded response owns its snapshot. Nothing here is borrowed across USB await.
// Console dispatch is cold and never runs in the frame forwarding path.
#[cold]
#[inline(never)]
#[optimize(size)]
pub(crate) fn execute<I: crate::settings_flash::Io>(
    command: Command,
    router: &Router,
    mac: [u8; 6],
    build: &Build<'_>,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
) -> Response {
    use Command::*;
    let mut out = Response::new();
    let result = match command {
        UsbStatus | UsbError => usb::write_reply(command, &mut out),
        #[cfg(feature = "t1s")]
        Plca(_) | T1sStatus | T1sCounters => out.write_str("console err unsupported\r\n"),

        #[cfg(switching)]
        Switch | Fdb => switch::write_reply(command, router, &mut out),
        #[cfg(not(switching))]
        Bridge => out.write_str("bridge status err transport-required\r\n"),
        #[cfg(switching)]
        Mode(_) | SwitchEdit(..) | SwitchError(..) => {
            switch::write_reply(command, router, &mut out)
        }
        ConfigMac(_) | ConfigStatus | ConfigErase | ConfigError(_) => {
            config::write_reply(command, router, mac, settings, &mut out)
        }

        Config => config::write_reply(command, router, mac, settings, &mut out),

        Save => config::write_reply(command, router, mac, settings, &mut out),
        #[cfg(term_relay)]
        Term(_) => term::write_reply(command, settings, &mut out),
        Mac | Version | Reset | SystemReboot | SystemClock | SystemStats | SystemHealth
        | FaultClear => system::write_reply(command, mac, build, &mut out),
        #[cfg(feature = "t1l")]
        T1lConfig | T1lStatus | T1lDiagnostics | T1lError(..) => {
            t1l::write_reply(command, &mut out)
        }
        #[cfg(feature = "t1l")]
        T1lSet(_) => out.write_str("console err unsupported\r\n"),
        // Formatted by the console from the MAC owner's snapshot.
        #[cfg(feature = "mac-port")]
        MacStatus => out.write_str("console err unsupported\r\n"),

        Invalid => out.write_str("console err arg\r\n"),
        Unsupported => out.write_str("console err unsupported\r\n"),
    };
    // Command effects are synchronous; publish switch edits before their reply.
    #[cfg(switching)]
    if matches!(command, Mode(Some(_)) | SwitchEdit(..)) {
        settings.observe(router.persisted_policy(), crate::system::now_ms() as u32);
    }
    if result.is_err() {
        out.len = 0;
        let _ = out.write_str("console err response-too-long\r\n");
    }
    out
}

#[cfg(test)]
pub(crate) struct TestResponse(Vec<u8>);
#[cfg(test)]
impl TestResponse {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}
// Tests compare the full report across pages; each page still keeps its bound.
#[cfg(test)]
pub(crate) fn test_execute<I: crate::settings_flash::Io>(
    command: Command,
    router: &Router,
    mac: [u8; 6],
    build: &Build<'_>,
    settings: &crate::settings_runtime::RuntimeSettings<I>,
) -> TestResponse {
    let pages = match command {
        Command::Config => Pages::Config,
        // Without the port owners every port total reads zero.
        #[cfg(switching)]
        Command::Switch => Pages::Switch([PortTotals::default(); 3]),
        #[cfg(not(switching))]
        Command::Bridge => Pages::Bridge([PortTotals::default(); 3]),
        _ => {
            return TestResponse(
                execute(command, router, mac, build, settings)
                    .bytes()
                    .to_vec(),
            );
        }
    };
    let mut bytes = Vec::new();
    let mut response = Response::empty();
    for page in 0..pages.count() {
        pages.format(page, &mut response, command, router, mac, build, settings);
        assert!(response.bytes().len() <= RESPONSE_BYTES);
        assert!(!response.bytes().starts_with(b"console err"));
        bytes.extend_from_slice(response.bytes());
    }
    TestResponse(bytes)
}

#[cfg(all(test, switching))]
mod tests {
    use super::*;
    const MAC: [u8; 6] = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
    fn build() -> Build<'static> {
        Build {
            revision: "0123456789abcdef0123456789abcdef01234567",
            dirty: "0",
            date: "2026-10-28",
            time: "22:25:00",
        }
    }
    fn feed(parser: &mut Parser, router: &Router, bytes: &[u8]) -> Vec<Vec<u8>> {
        let fixture = crate::settings_flash::tests::runtime_tests::Fixture::new();
        let mut settings = core::mem::ManuallyDrop::new(fixture.load());
        bytes
            .iter()
            .filter_map(|b| parser.push(*b))
            .map(|c| {
                if c == Command::Config {
                    let mut bytes = Vec::new();
                    let mut response = Response::empty();
                    for page in 0..Pages::Config.count() {
                        Pages::Config.format(
                            page,
                            &mut response,
                            c,
                            router,
                            MAC,
                            &build(),
                            &settings,
                        );
                        assert!(!response.bytes().starts_with(b"console err"));
                        bytes.extend_from_slice(response.bytes());
                    }
                    bytes
                } else {
                    execute(c, router, MAC, &build(), &settings)
                        .bytes()
                        .to_vec()
                }
            })
            .collect()
    }
    #[test]
    fn fragmented_concatenated_and_crlf_commands_apply_in_order() {
        let router = Router::new();
        let mut p = Parser::new();
        assert!(feed(&mut p, &router, b"!switch for").is_empty());
        let out = feed(
            &mut p,
            &router,
            b"ward 0 1 0\r\n!config show\n!switch forward 0 1 1\n",
        );
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], b"switch forward 0 1 0 ok\r\n");
        assert!(
            core::str::from_utf8(&out[1])
                .unwrap()
                .contains("config.usb.egress-mask 0x05")
        );
        assert_eq!(router.policy().0, [7, 3, 5]);
    }
    #[test]
    fn malformed_overflow_nul_and_extra_arguments_have_no_effect() {
        let router = Router::new();
        let mut p = Parser::new();
        for (data, expected) in [
            (
                b"!switch forward 3 2 1\n".as_slice(),
                b"switch forward err arg\r\n".as_slice(),
            ),
            (b"!switch forward 0 1 2\n", b"switch forward err arg\r\n"),
            (
                b"!switch forward 0 1 0 extra\n",
                b"switch forward err arg\r\n",
            ),
            (b"!switch forward 0 1 -1\n", b"switch forward err arg\r\n"),
            (b"!switch forward 0 0 0\n", b"switch forward err arg\r\n"),
            (b"!switch forward 0 1 0\0\n", b"console err arg\r\n"),
            (b"switch forward 0 1 0\n", b"console err arg\r\n"),
            (b"!switch forward 0 1 0\xff\n", b"console err arg\r\n"),
        ] {
            assert_eq!(feed(&mut p, &router, data), [expected.to_vec()]);
            assert_eq!(router.policy().0, [7, 3, 5]);
        }
        let mut long = b"!switch forward 0 1 0".to_vec();
        long.resize(97, b' ');
        long.push(b'\n');
        assert_eq!(
            feed(&mut p, &router, &long),
            [b"console err arg\r\n".to_vec()]
        );
        assert_eq!(router.policy().0, [7, 3, 5]);
        let mut exact = b"!switch forward 0 1 0".to_vec();
        exact.resize(96, b' ');
        exact.extend_from_slice(b"\r\n");
        assert_eq!(
            feed(&mut p, &router, &exact),
            [b"switch forward 0 1 0 ok\r\n".to_vec()]
        );
    }
    #[test]
    fn boundary_discards_partial_command_but_preserves_applied_policy() {
        let router = Router::new();
        let mut p = Parser::new();
        feed(
            &mut p,
            &router,
            b"!switch forward 2 0 0\n!switch forward 0 1 ",
        );
        p.reset();
        assert_eq!(
            feed(&mut p, &router, b"0\n"),
            [b"console err arg\r\n".to_vec()]
        );
        assert_eq!(router.policy().0, [7, 3, 4]);
    }
}

#[cfg(all(test, switching))]
mod policy_tests {
    use crate::{
        forward::{Admission, Destination, Packet, Queue},
        frame::Frame,
        port::Port,
        routing::{PhysicalSink, Router, Upstream},
        switch::Switch,
    };
    use core::cell::Cell;
    const EDGES: [(u8, u8); 4] = [(0, 1), (1, 0), (0, 2), (2, 0)];
    const PORTS: [Port; 3] = [Port::Usb, Port::T1l, Port::T1s];
    fn mac(n: u8) -> [u8; 6] {
        [2, 0, 0, 0, 0, n]
    }
    fn frame(da: [u8; 6], sa: [u8; 6]) -> Frame {
        let mut bytes = [0u8; 60];
        bytes[..6].copy_from_slice(&da);
        bytes[6..12].copy_from_slice(&sa);
        Frame::copy_from(&bytes).unwrap()
    }
    #[test]
    fn every_permission_combination_filters_all_da_classes_and_preserves_isolation() {
        for bits in 0..16 {
            let mut s = Switch::new();
            for p in PORTS {
                s.set_available(p, true);
            }
            for (n, port) in PORTS.iter().enumerate() {
                s.decide(*port, frame([255; 6], mac(n as u8 + 1)).data(), 1);
            }
            let mut masks = [0u8; 3];
            for (n, (from, to)) in EDGES.iter().enumerate() {
                let on = bits & (1 << n) != 0;
                assert!(s.set_forward(*from, *to, on));
                if on {
                    masks[*from as usize] |= 1 << to;
                }
            }
            for (i, ingress) in PORTS.iter().enumerate() {
                for da in [mac(99), [255; 6], [1, 0, 94, 0, 0, 1]] {
                    assert_eq!(
                        s.decide(*ingress, frame(da, mac(20 + i as u8)).data(), 2),
                        masks[i]
                    );
                }
                for (j, _) in PORTS.iter().enumerate() {
                    assert_eq!(
                        s.decide(
                            *ingress,
                            frame(mac(j as u8 + 1), mac(30 + i as u8)).data(),
                            3
                        ),
                        if i == j { 0 } else { masks[i] & (1 << j) }
                    );
                }
            }
            let before = s.policy();
            for pair in [(0, 0), (3, 0), (0, 255)] {
                assert!(!s.set_forward(pair.0, pair.1, true));
                assert_eq!(s.policy(), before);
            }
        }
    }
    #[test]
    fn changes_and_usb_epoch_preserve_policy_and_physical_fdb() {
        let mut s = Switch::new();
        for p in PORTS {
            s.set_available(p, true);
        }
        for (n, p) in PORTS.iter().enumerate() {
            s.decide(*p, frame([255; 6], mac(n as u8 + 1)).data(), 1);
        }
        let old: Vec<_> = s.slots().collect();
        assert!(s.set_forward(0, 2, false));
        assert_eq!(s.slots().collect::<Vec<_>>(), old);
        s.usb_session(2, false);
        s.usb_session(3, true);
        assert_eq!(s.policy().0, [3, 3, 5]);
        let entries: Vec<_> = s.slots().collect();
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|(_, sa, _, _)| *sa != mac(1)));
        assert!(s.set_forward(0, 2, true));
        assert_eq!(s.policy().0, [7, 3, 5]);
        assert_eq!(s.slots().collect::<Vec<_>>(), entries);
    }
    #[test]
    fn real_router_filters_before_offer_and_real_physical_resolve() {
        let router = Router::new();
        let sa = crate::forward::PortStats::new();
        let sb = crate::forward::PortStats::new();
        let a = crate::forward::Port::new(&sa);
        let b = crate::forward::Port::new(&sb);
        for p in [&a, &b] {
            p.bind_epoch(3);
            p.set_available(true);
        }
        router.link(Port::T1l, true);
        router.link(Port::T1s, true);
        router.maintain(3, true, 0);
        router.set_forward(0, 1, false);
        crate::test_support::forward(
            &router,
            frame([255; 6], mac(1)),
            3,
            3,
            true,
            1,
            &[(Port::T1l, &a), (Port::T1s, &b)],
        );
        assert_eq!((sa.snapshot()[1], sb.snapshot()[1]), (0, 1));
        let q = Queue::new();
        let sink = PhysicalSink {
            router: &router,
            queue: &q,
            port: Port::T1l,
            other: None,
        };
        router.set_forward(1, 0, false);
        assert!(!sink.resolve_bytes(frame(mac(1), mac(2)).data(), 3, 3, 2));
        assert!(q.is_empty());
        router.set_forward(1, 0, true);
        assert!(sink.resolve_bytes(frame(mac(1), mac(2)).data(), 3, 3, 3));
        assert!(
            sink.queue
                .try_send(Packet {
                    epoch: 3,
                    frame: frame(mac(1), mac(2))
                })
                .is_ok()
        );
        router.set_forward(1, 0, false);
        assert_eq!(q.len(), 1);
    }
}

#[cfg(test)]
mod console_error_tests {
    use super::*;
    #[test]
    fn rejected_lines_keep_the_command_name_without_a_second_parser() {
        let mut parser = Parser::new();
        for (line, expected) in [
            ("!system version extra\r\n", "system err arg\r\n"),
            ("!system imaginary\n", "system err unknown\r\n"),
            ("!nonesuch\n", "nonesuch err unknown\r\n"),
            ("!unsafe;name\n", "? err unknown\r\n"),
            ("!config rescan extra\n", "config err unknown\r\n"),
        ] {
            let command = line.bytes().filter_map(|b| parser.push(b)).next().unwrap();
            assert_eq!(
                parser.error_reply(command).unwrap().bytes(),
                expected.as_bytes()
            );
        }
        parser.reset();
        assert!(parser.error_reply(Command::Version).is_none());
    }
    #[cfg(not(switching))]
    #[test]
    fn a_bridge_has_bridge_status_and_no_switch_commands() {
        let mut parser = Parser::new();
        let mut parse = |line: &str| line.bytes().filter_map(|b| parser.push(b)).next().unwrap();
        assert_eq!(
            parse(
                "!bridge status
"
            ),
            Command::Bridge
        );
        assert_eq!(
            parse(
                "!bridge status extra
"
            ),
            Command::Invalid
        );
        for line in [
            "!switch status
",
            "!switch mode transparent
",
            "!switch fdb
",
        ] {
            assert_eq!(parse(line), Command::Unsupported);
        }
    }
}

// Port IDs and stored policy keep the same layout in every variant, even without a port.
fn port_name(id: usize) -> &'static str {
    match id {
        0 => "usb",
        1 if cfg!(feature = "t1l") => "rmii-t1l",
        1 if cfg!(feature = "10base-t") => "internal-10",
        2 if cfg!(feature = "t1s") => "t1s",
        _ => "-",
    }
}

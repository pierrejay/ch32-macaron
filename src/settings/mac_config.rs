//! MAC address: the factory one, or a stored override that takes effect at the next boot.
//! The running address never changes.
use core::fmt::{self, Write};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Active {
    pub factory: [u8; 6],
    pub effective: [u8; 6],
    pub settings: bool,
}
fn valid(mac: [u8; 6], global: bool) -> bool {
    mac != [0; 6] && mac != [255; 6] && mac[0] & 1 == 0 && (global || mac[0] & 2 != 0)
}
fn override_mac(stored: [u8; 8]) -> Option<[u8; 6]> {
    (stored[0] == 1 || stored[0] == 2).then(|| stored[1..7].try_into().unwrap())
}
impl Active {
    pub fn resolve(factory: [u8; 6], stored: [u8; 8]) -> Self {
        let selected = override_mac(stored).filter(|mac| valid(*mac, stored[0] == 2));
        Self {
            factory,
            effective: selected.unwrap_or(factory),
            settings: selected.is_some(),
        }
    }
    pub fn source(self) -> &'static str {
        if self.settings { "settings" } else { "factory" }
    }
    pub fn report(self, stored: [u8; 8], out: &mut impl Write) -> fmt::Result {
        out.write_str("config mac factory ")?;
        format(self.factory, out)?;
        out.write_str("\r\nconfig mac effective ")?;
        format(self.effective, out)?;
        write!(
            out,
            "\r\nconfig mac source {}\r\nconfig mac override ",
            self.source()
        )?;
        if let Some(mac) = override_mac(stored) {
            out.write_str("address=")?;
            format(mac, out)?;
            write!(
                out,
                " scope={}\r\n",
                if stored[0] == 2 { "global" } else { "local" }
            )?;
        } else {
            out.write_str("none\r\n")?;
        }
        let next = Self::resolve(self.factory, stored);
        out.write_str("config mac next-boot address=")?;
        format(next.effective, out)?;
        write!(out, " source={}\r\nconfig mac end\r\n", next.source())
    }
}
fn format(mac: [u8; 6], out: &mut impl Write) -> fmt::Result {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for (i, b) in mac.into_iter().enumerate() {
        if i != 0 {
            out.write_char(':')?;
        }
        out.write_char(HEX[(b >> 4) as usize] as char)?;
        out.write_char(HEX[(b & 15) as usize] as char)?;
    }
    Ok(())
}
pub fn parse_mac(text: &str) -> Option<[u8; 6]> {
    let bytes = text.as_bytes();
    if bytes.len() != 17 || !matches!(bytes[2], b':' | b'-') {
        return None;
    }
    let mut mac = [0; 6];
    for (i, b) in mac.iter_mut().enumerate() {
        let n = i * 3;
        let high = (bytes[n] as char).to_digit(16)?;
        let low = (bytes[n + 1] as char).to_digit(16)?;
        if i < 5 && bytes[n + 2] != bytes[2] {
            return None;
        }
        *b = (high * 16 + low) as u8;
    }
    Some(mac)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Show,
    Set([u8; 8]),
    Error(&'static str),
}
pub fn parse(words: &[&str]) -> Command {
    let (text, global) = match words {
        [] => return Command::Show,
        ["clear"] => return Command::Set([0; 8]),
        ["set", mac] => (*mac, false),
        ["set", mac, "global"] => (*mac, true),
        _ => return Command::Error("arg"),
    };
    let Some(mac) = parse_mac(text) else {
        return Command::Error("arg");
    };
    if !valid(mac, global) {
        return Command::Error("invalid");
    }
    let mut stored = [0; 8];
    stored[0] = if global { 2 } else { 1 };
    stored[1..7].copy_from_slice(&mac);
    Command::Set(stored)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn set_clear_does_not_change_the_running_identity_or_factory_serial() {
        let factory = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        let active = Active::resolve(factory, [0; 8]);
        let Command::Set(stored) = parse(&["set", "02:11:22:33:44:55"]) else {
            panic!()
        };
        let mut report = String::new();
        active.report(stored, &mut report).unwrap();
        assert!(report.contains("effective 10:20:30:40:50:60"));
        assert!(report.contains("next-boot address=02:11:22:33:44:55 source=settings"));
        assert_eq!(
            Active::resolve(factory, stored).effective,
            [2, 17, 34, 51, 68, 85]
        );
        let Command::Set(clear) = parse(&["clear"]) else {
            panic!()
        };
        assert_eq!(clear, [0; 8]);
        assert_eq!(Active::resolve(factory, clear), active);
    }
    #[test]
    fn invalid_stored_override_falls_back_but_is_still_reported_honestly() {
        let factory = [0x50, 1, 2, 3, 4, 5];
        let stored = [1, 1, 0, 0, 0, 0, 1, 0];
        let active = Active::resolve(factory, stored);
        assert_eq!(active.effective, factory);
        let mut text = String::new();
        active.report(stored, &mut text).unwrap();
        assert!(text.contains("override address=01:00:00:00:00:01 scope=local"));
        assert!(text.contains("next-boot address=50:01:02:03:04:05 source=factory"));
    }
}

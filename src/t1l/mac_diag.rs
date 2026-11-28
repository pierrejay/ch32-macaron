//! MAC console reports over cached values; formatting never reads a peripheral.
#[cfg(any(test, feature = "mac-port"))]
use core::fmt::{self, Write};

// Without the MAC port the console's snapshot stays empty and unread.
#[cfg_attr(not(feature = "mac-port"), allow(dead_code))]
#[derive(Clone, Copy, Default)]
pub struct Snapshot {
    pub initialized: bool,
    pub chip: u32,
    pub up: bool,
    pub full_duplex: bool,
}
impl Snapshot {
    #[cfg(any(test, feature = "mac-port"))]
    pub fn status(&self, out: &mut impl Write) -> fmt::Result {
        write!(
            out,
            "stat mac.initialized {}\r\nstat mac.chip-id 0x{:08x}\r\nstat mac.link.up {}\r\nstat mac.link.speed {}\r\nstat mac.link.duplex {}\r\n",
            u8::from(self.initialized),
            self.chip,
            u8::from(self.up),
            if self.up { "10M" } else { "unknown" },
            match (self.up, self.full_duplex) {
                (false, _) => "unknown",
                (true, true) => "full",
                (true, false) => "half",
            }
        )?;
        out.write_str("mac status end\r\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn down_link_does_not_advertise_a_default_speed_or_duplex() {
        let mut out = String::new();
        Snapshot::default().status(&mut out).unwrap();
        assert!(out.contains("mac.link.speed unknown\r\nstat mac.link.duplex unknown"));
    }
    #[test]
    fn a_link_reports_the_duplex_its_phy_gave_the_mac() {
        for (full_duplex, text) in [(true, "full"), (false, "half")] {
            let mut out = String::new();
            let snapshot = Snapshot {
                up: true,
                full_duplex,
                ..Snapshot::default()
            };
            snapshot.status(&mut out).unwrap();
            assert!(
                out.contains(&format!("stat mac.link.duplex {text}\r\n")),
                "{out}"
            );
        }
    }
}

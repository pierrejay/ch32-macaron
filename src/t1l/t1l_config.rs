//! T1L configuration (role, autonegotiation, level), its register patches and console reports.
use core::fmt::{self, Write};
pub const ROLES: [&str; 5] = [
    "auto",
    "preferred-master",
    "preferred-slave",
    "forced-master",
    "forced-slave",
];
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub an: bool,
    pub role: u8,
    /// Ask for 2.4 Vpp.
    pub high: bool,
    /// 1.0 Vpp only: the 2.4 Vpp ability is not advertised, so a partner cannot raise it
    /// (an intrinsically safe segment, a power budget). Never with `high`.
    pub only_1v: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseError {
    Arg,
    Invalid,
}
impl Config {
    pub const DEFAULT: Self = Self {
        an: true,
        role: 0,
        high: false,
        only_1v: false,
    };
    pub fn valid(self) -> bool {
        self.role < 5 && (self.an || self.role >= 3) && !(self.high && self.only_1v)
    }
    pub fn decode([role, flags]: [u8; 2]) -> Option<Self> {
        let c = Self {
            an: flags & 1 != 0,
            role,
            high: flags & 2 != 0,
            only_1v: flags & 4 != 0,
        };
        (flags & !7 == 0 && c.valid()).then_some(c)
    }
    pub fn encode(self) -> [u8; 2] {
        [
            self.role,
            u8::from(self.an) | u8::from(self.high) << 1 | u8::from(self.only_1v) << 2,
        ]
    }
    pub fn parse(words: &[&str]) -> Result<Self, ParseError> {
        let mut c = Self::DEFAULT;
        let mut seen = 0;
        for token in words {
            let (key, value) = token.split_once('=').ok_or(ParseError::Arg)?;
            let bit = match key {
                "an" => {
                    let (digits, radix) = value
                        .strip_prefix("0x")
                        .or_else(|| value.strip_prefix("0X"))
                        .map_or((value, 10), |s| (s, 16));
                    if digits.is_empty()
                        || !digits.bytes().all(|b| {
                            if radix == 16 {
                                b.is_ascii_hexdigit()
                            } else {
                                b.is_ascii_digit()
                            }
                        })
                    {
                        return Err(ParseError::Arg);
                    }
                    c.an = match u32::from_str_radix(digits, radix) {
                        Ok(0) => false,
                        Ok(1) => true,
                        _ => return Err(ParseError::Arg),
                    };
                    1
                }
                "role" => {
                    c.role = ROLES
                        .iter()
                        .position(|r| *r == value)
                        .ok_or(ParseError::Arg)? as u8;
                    2
                }
                "level" => {
                    (c.high, c.only_1v) = match value {
                        "1.0" => (false, false),
                        "2.4" => (true, false),
                        "1.0-only" => (false, true),
                        _ => return Err(ParseError::Arg),
                    };
                    4
                }
                _ => return Err(ParseError::Arg),
            };
            if seen & bit != 0 {
                return Err(ParseError::Arg);
            }
            seen |= bit;
        }
        if seen != 7 {
            return Err(ParseError::Arg);
        }
        if !c.valid() {
            return Err(ParseError::Invalid);
        }
        Ok(c)
    }
    pub fn role_name(self) -> &'static str {
        ROLES[self.role as usize]
    }
    pub fn level(self) -> &'static str {
        if self.high {
            "2.4"
        } else if self.only_1v {
            "1.0-only"
        } else {
            "1.0"
        }
    }
    /// The register patches, AN_CONTROL (MMD 7.0x200) last; bits outside each mask, and the
    /// role preference in auto mode, are left as they are.
    pub fn patches(self, restart: bool) -> ([Patch; 7], usize) {
        let mut p = [Patch::ZERO; 7];
        let mut n = 0;
        let master = matches!(self.role, 1 | 3);
        let mut add = |mmd, reg, mask, value| {
            p[n] = Patch {
                mmd,
                reg,
                mask,
                value,
            };
            n += 1;
        };
        if self.role != 0 {
            add(1, 0x834, 0x4000, if master { 0x4000 } else { 0 });
        }
        add(7, 0x202, 0x1000, if self.role >= 3 { 0x1000 } else { 0 });
        let role_mask = if self.role == 0 { 0 } else { 0x10 };
        add(
            7,
            0x203,
            0x4000 | role_mask,
            0x4000 | if master { role_mask } else { 0 },
        );
        let high = if self.high { 0x1000 } else { 0 };
        // The 2.4 Vpp ability, advertised unless the level is 1.0 Vpp only.
        let able = if self.only_1v { 0 } else { 0x2000 };
        add(7, 0x204, 0x3000, able | high);
        // AN_CTRL_10BT1 has its own layout: 15 is the 10BASE-T1L ability, 14 the EEE ability
        // (this PHY has none: EEE stays off), 13 and 12 the 2.4 Vpp ability and request.
        add(7, 0x20e, 0xf000, 0x8000 | able | high);
        if !self.an {
            add(1, 0x8f6, 0x1000, high);
        }
        add(
            7,
            0x200,
            0x1000 | if restart { 0x200 } else { 0 },
            if self.an {
                0x1000 | if restart { 0x200 } else { 0 }
            } else {
                0
            },
        );
        (p, n)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Patch {
    pub mmd: u8,
    pub reg: u16,
    pub mask: u16,
    pub value: u16,
}
impl Patch {
    const ZERO: Self = Self {
        mmd: 0,
        reg: 0,
        mask: 0,
        value: 0,
    };
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Observation {
    pub valid: bool,
    pub up: bool,
    pub an: bool,
    pub complete: bool,
    pub role: u8,
    pub level: Option<bool>,
    pub an_state: u8,
    pub mse: Option<u16>,
    pub mse_raw: u16,
}
impl Observation {
    pub fn invalidate(&mut self) {
        self.valid = false;
        self.an_state = 0;
        self.mse = None;
        self.mse_raw = 0;
    }
    pub fn decode(config: Config, up: bool, words: Option<[u16; 5]>, mse: Option<u16>) -> Self {
        let Some([an, status, vendor, partner, pma]) = words else {
            return Self {
                up,
                ..Self::default()
            };
        };
        let enabled = an & 0x1000 != 0;
        let complete = status & 0x20 != 0;
        Self {
            valid: true,
            up,
            an: enabled,
            complete,
            // A failed master/slave resolution keeps the link down: report it before the carrier.
            role: if vendor & 0x8000 != 0 {
                3
            } else if !up {
                0
            } else if !enabled || config.role >= 3 {
                if matches!(config.role, 1 | 3) { 1 } else { 2 }
            } else {
                0
            },
            // With autonegotiation both ends use 2.4 Vpp when both advertise the ability (ours
            // does unless 1.0 Vpp only) and either one requests it (IEEE 802.3cg 146.6.4).
            level: if !up || enabled && !complete {
                None
            } else if enabled {
                Some(
                    !config.only_1v
                        && partner & 0x2000 != 0
                        && (config.high || partner & 0x1000 != 0),
                )
            } else {
                Some(pma & 0x1000 != 0)
            },
            an_state: ((vendor >> 12) & 7) as u8,
            mse: if up { mse } else { None },
            mse_raw: if up { mse.unwrap_or(0) } else { 0 },
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Snapshot {
    pub wanted: Config,
    pub applied: Config,
    pub pending: bool,
    pub failed: bool,
    pub id: u32,
    pub observation: Observation,
}
impl Snapshot {
    pub const EMPTY: Self = Self {
        wanted: Config::DEFAULT,
        applied: Config::DEFAULT,
        pending: false,
        failed: false,
        id: 0,
        observation: Observation {
            valid: false,
            up: false,
            an: false,
            complete: false,
            role: 0,
            level: None,
            an_state: 0,
            mse: None,
            mse_raw: 0,
        },
    };
    pub fn config(&self, out: &mut impl Write) -> fmt::Result {
        for (prefix, c) in [("config", self.wanted), ("applied", self.applied)] {
            writeln_cr(
                out,
                format_args!("stat t1l.{prefix}.autoneg {}", u8::from(c.an)),
            )?;
            writeln_cr(
                out,
                format_args!("stat t1l.{prefix}.role {}", c.role_name()),
            )?;
            writeln_cr(
                out,
                format_args!("stat t1l.{prefix}.level-vpp {}", c.level()),
            )?;
        }
        write!(
            out,
            "stat t1l.config.pending {}\r\nstat t1l.config.failed {}\r\n",
            u8::from(self.pending),
            u8::from(self.failed)
        )
    }
    pub fn status(&self, out: &mut impl Write) -> fmt::Result {
        let s = self.observation;
        write!(
            out,
            "stat t1l.phy.address 0\r\nstat t1l.phy.id 0x{:08X}\r\n",
            self.id
        )?;
        for (name, v) in [
            ("status.valid", s.valid),
            ("link.up", s.up),
            ("autoneg.enabled", s.an),
            ("autoneg.complete", s.complete),
        ] {
            write!(out, "stat t1l.{name} {}\r\n", u8::from(v))?;
        }
        write!(
            out,
            "stat t1l.role.resolved {}\r\nstat t1l.level.effective-vpp {}\r\n",
            ["unknown", "master", "slave", "resolution-failed"][s.role as usize],
            match s.level {
                None => "unknown",
                Some(false) => "1.0",
                Some(true) => "2.4",
            }
        )?;
        self.config(out)?;
        out.write_str("t1l status end\r\n")
    }
    pub fn diagnostics(&self, out: &mut impl Write) -> fmt::Result {
        let s = self.observation;
        for (name, v) in [
            ("valid", u32::from(s.valid)),
            ("receiver-lock", u32::from(s.valid && s.up)),
            ("an-state", u32::from(s.an_state)),
            ("mse-valid", u32::from(s.mse.is_some())),
            ("mse-raw", u32::from(s.mse_raw)),
        ] {
            write!(out, "stat t1l.diagnostics.{name} {v}\r\n")?;
        }
        out.write_str("t1l diagnostics end\r\n")
    }
}
fn writeln_cr(out: &mut impl Write, args: fmt::Arguments<'_>) -> fmt::Result {
    out.write_fmt(args)?;
    out.write_str("\r\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn autonegotiated_level_is_high_when_both_can_and_either_asks() {
        for wanted_high in [false, true] {
            for partner_able in [false, true] {
                for partner_high in [false, true] {
                    let c = Config {
                        high: wanted_high,
                        ..Config::DEFAULT
                    };
                    let partner = if partner_able { 0x2000 } else { 0 }
                        | if partner_high { 0x1000 } else { 0 };
                    let words = [0x1000, 0x20, 0, partner, 0];
                    let s = Observation::decode(c, true, Some(words), Some(123));
                    assert_eq!(s.level, Some(partner_able && (wanted_high || partner_high)));
                    assert_eq!(s.role, 0);
                    assert_eq!(s.mse, Some(123));
                    let mut w = words;
                    w[1] = 0;
                    assert_eq!(Observation::decode(c, true, Some(w), None).level, None);
                }
            }
        }
        // A failed resolution is shown although it keeps the carrier down.
        let failed = Observation::decode(
            Config::DEFAULT,
            false,
            Some([0x1000, 0, 0x8000, 0, 0]),
            None,
        );
        assert_eq!(failed.role, 3);
        let c = Config {
            an: false,
            role: 3,
            high: true,
            only_1v: false,
        };
        assert_eq!(
            Observation::decode(c, true, Some([0, 0, 0, 0, 0x1000]), None).role,
            1
        );
        assert_eq!(
            Observation::decode(c, true, Some([0, 0, 0x8000, 0, 0x1000]), None).role,
            3
        );
        assert_eq!(
            Observation::decode(c, false, Some([0; 5]), Some(123)).mse,
            None
        );
        assert!(!Observation::decode(c, true, None, Some(123)).valid);
    }
    #[test]
    fn one_volt_only_advertises_no_2_4_vpp_ability_and_resolves_to_1_0() {
        let only = Config::parse(&["an=1", "role=auto", "level=1.0-only"]).unwrap();
        assert!(only.only_1v && !only.high);
        assert_eq!(only.level(), "1.0-only");
        assert_eq!(Config::decode(only.encode()), Some(only));
        let (patches, n) = only.patches(false);
        for p in &patches[..n] {
            if p.mmd == 7 && (p.reg == 0x204 || p.reg == 0x20e) {
                assert_eq!(p.mask & 0x2000, 0x2000);
                assert_eq!(p.value & 0x3000, 0);
            }
        }
        // A partner able and asking for 2.4 Vpp still gets 1.0 Vpp.
        let words = [0x1000, 0x20, 0, 0x3000, 0];
        assert_eq!(
            Observation::decode(only, true, Some(words), None).level,
            Some(false)
        );
        // 2.4 Vpp and 1.0 Vpp only together are refused.
        assert_eq!(Config::decode([0, 0b111]), None);
    }
    #[test]
    fn longest_report_fits_the_admin_reply() {
        let c = Config {
            an: true,
            role: 1,
            high: true,
            only_1v: false,
        };
        let mut s = Snapshot::EMPTY;
        s.wanted = c;
        s.applied = c;
        s.id = u32::MAX;
        s.observation = Observation {
            role: 3,
            ..Observation::default()
        };
        let mut text = String::new();
        s.status(&mut text).unwrap();
        assert!(text.len() <= crate::management::RESPONSE_BYTES);
    }
}

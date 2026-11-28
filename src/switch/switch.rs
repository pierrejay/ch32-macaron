//! Three-port switch policy. No queues, payload ownership, async code or IRQ access.
//! One caller-owned instance; finish a decision before offering any output copy.
use crate::{
    fdb::Fdb,
    port::{Decision, Port},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mode {
    Isolated,
    Transparent,
    Monitor,
    MonitorPassive,
}
impl Mode {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "isolated" => Some(Self::Isolated),
            "transparent" => Some(Self::Transparent),
            "monitor" => Some(Self::Monitor),
            "monitor-passive" => Some(Self::MonitorPassive),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Isolated => "isolated",
            Self::Transparent => "transparent",
            Self::Monitor => "monitor",
            Self::MonitorPassive => "monitor-passive",
        }
    }
    pub fn masks(self) -> ([u8; 3], [u8; 3]) {
        match self {
            Self::Isolated => ([7, 3, 5], [0; 3]),
            Self::Transparent => ([7; 3], [0; 3]),
            Self::Monitor => ([7; 3], [0, 1, 1]),
            Self::MonitorPassive => ([1, 7, 7], [0, 1, 1]),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Counters {
    pub invalid: u32,
    pub pause: u32,
    pub hairpin: u32,
    pub no_egress: u32,
    pub known: u32,
    pub unknown: u32,
    pub broadcast: u32,
    pub multicast: u32,
    pub isolated: u32,
    /// Port-down episodes that flushed the FDB, not removed rows.
    pub purges: u32,
    pub usb_off: [u32; 2],
    pub rx: [u32; 3],
    pub usb_tx: u32,
    pub usb_refused: u32,
    pub usb_drop: [u32; 4],
    pub mirrored: [u32; 2],
    pub mirror_drop: [u32; 2],
}
pub(crate) struct Switch {
    fdb: Fdb,
    counters: Counters,
    usb_epoch: u32,
    last_age: u32,
    available: u8,
    allowed: [u8; 3],
    mirror: [u8; 3],
}
const _: () = assert!(core::mem::size_of::<Switch>() <= 560);
impl Switch {
    pub const fn new() -> Self {
        Self {
            fdb: Fdb::new(),
            counters: Counters {
                invalid: 0,
                pause: 0,
                hairpin: 0,
                no_egress: 0,
                known: 0,
                unknown: 0,
                broadcast: 0,
                multicast: 0,
                isolated: 0,
                purges: 0,
                usb_off: [0; 2],
                rx: [0; 3],
                usb_tx: 0,
                usb_refused: 0,
                usb_drop: [0; 4],
                mirrored: [0; 2],
                mirror_drop: [0; 2],
            },
            usb_epoch: 0,
            last_age: 0,
            available: 0,
            allowed: [7, 3, 5],
            mirror: [0; 3],
        }
    }
    pub fn reset_counters(&mut self) {
        self.counters = Counters::default();
        self.fdb.reset_counters();
    }
    /// Policy is synchronous in the router's executor. Previously admitted
    /// packets and learning are independent; a USB epoch does not reset policy.
    pub fn set_forward(&mut self, source: u8, target: u8, on: bool) -> bool {
        if source >= 3 || target >= 3 || source == target {
            return false;
        }
        let bit = 1 << target;
        if on {
            self.allowed[source as usize] |= bit;
        } else {
            self.allowed[source as usize] &= !bit;
        }
        true
    }
    pub fn set_mirror(&mut self, source: u8, target: u8, on: bool) -> bool {
        if source >= 3 || target >= 3 || source == target {
            return false;
        }
        if on {
            self.mirror[source as usize] |= 1 << target;
        } else {
            self.mirror[source as usize] &= !(1 << target);
        }
        true
    }
    pub fn set_isolate(&mut self, a: u8, b: u8, on: bool) -> bool {
        self.set_forward(a, b, !on) && self.set_forward(b, a, !on)
    }
    pub fn masks(&self) -> ([u8; 3], [u8; 3]) {
        (self.allowed, self.mirror)
    }
    pub fn apply_masks(&mut self, allowed: [u8; 3], mirror: [u8; 3]) {
        self.allowed = allowed;
        self.mirror = mirror;
    }
    pub fn set_mode(&mut self, mode: Mode) {
        let (a, m) = mode.masks();
        self.apply_masks(a, m);
    }
    pub fn mode(&self) -> Option<Mode> {
        [
            Mode::Transparent,
            Mode::Isolated,
            Mode::Monitor,
            Mode::MonitorPassive,
        ]
        .into_iter()
        .find(|mode| {
            let (a, m) = mode.masks();
            self.allowed == a && self.mirror == m
        })
    }
    pub fn policy(&self) -> ([u8; 3], u8) {
        (self.allowed, self.available)
    }
    pub fn allows(&self, from: Port, to: Port) -> bool {
        self.allowed[from as usize] & to.bit() != 0
    }
    /// Durable operational availability, never instantaneous queue/ring capacity.
    pub fn set_available(&mut self, port: Port, up: bool) {
        let bit = port.bit();
        if !up && self.available & bit != 0 {
            self.fdb.flush_port(port);
            self.counters.purges = self.counters.purges.wrapping_add(1);
        }
        if up {
            self.available |= bit;
        } else {
            self.available &= !bit;
        }
    }
    pub fn physical_carrier(&self) -> bool {
        self.available & (Port::T1l.bit() | Port::T1s.bit()) != 0
    }
    /// Real Session snapshot, before decisions. Generation change cannot retain
    /// USB reachability just because its down/up occurred between executor polls.
    /// Physical entries/owners are independent and survive a USB-only transition.
    pub fn usb_session(&mut self, epoch: u32, ready: bool) {
        if epoch != self.usb_epoch {
            // A down and up between two calls leaves set_available nothing to see: count
            // that purge here. A visible down is counted by set_available below, exactly once.
            if ready && epoch & 1 != 0 && self.available & Port::Usb.bit() != 0 {
                self.counters.purges = self.counters.purges.wrapping_add(1);
            }
            self.fdb.flush_port(Port::Usb);
            self.usb_epoch = epoch;
        }
        self.set_available(Port::Usb, ready && epoch & 1 != 0);
    }
    pub fn tick(&mut self, now: u32) {
        if now.wrapping_sub(self.last_age) >= 1000 {
            self.last_age = now;
            self.fdb.age(now);
        }
    }
    /// Reject malformed and pause frames before any policy or learning.
    fn valid_frame(&mut self, bytes: &[u8]) -> bool {
        if !(14..=crate::frame::MAX_FRAME).contains(&bytes.len()) {
            self.counters.invalid = self.counters.invalid.wrapping_add(1);
            return false;
        }
        let da: [u8; 6] = bytes[..6].try_into().unwrap();
        if da == [1, 0x80, 0xc2, 0, 0, 1] {
            self.counters.pause = self.counters.pause.wrapping_add(1);
            return false;
        }
        true
    }
    fn learn_source(&mut self, ingress: Port, bytes: &[u8], now: u32) {
        let sa: [u8; 6] = bytes[6..12].try_into().unwrap();
        if sa[0] & 1 == 0 && sa != [0; 6] {
            self.fdb.learn(sa, ingress, now);
        }
    }
    /// Metadata from an existing owner's validated physical discard. No DA
    /// lookup, output admission, retained payload or USB generation is created.
    pub fn observe_discarded(&mut self, ingress: Port, bytes: &[u8], now: u32) {
        if ingress != Port::Usb
            && self.available & ingress.bit() != 0
            && (self.allowed[ingress as usize] | self.mirror[ingress as usize]) & !ingress.bit() & 7
                != 0
            && self.valid_frame(bytes)
        {
            self.learn_source(ingress, bytes, now);
        }
    }
    /// Returns port bits, independently of admission. The adapter establishes
    /// active generation and resolves each producer-owned item only once.
    pub fn decide(&mut self, ingress: Port, bytes: &[u8], now: u32) -> u8 {
        let plan = self.decide_classified(ingress, bytes, now);
        plan.mask | plan.mirror
    }
    pub fn decide_classified(&mut self, ingress: Port, bytes: &[u8], now: u32) -> Decision {
        self.counters.rx[ingress as usize] = self.counters.rx[ingress as usize].wrapping_add(1);
        if !self.valid_frame(bytes) {
            return Decision::default();
        }
        let source = ingress as usize;
        if (self.allowed[source] | self.mirror[source]) & !ingress.bit() & 7 == 0 {
            self.counters.no_egress = self.counters.no_egress.wrapping_add(1);
            return Decision::default();
        }
        // A frame still in a ring after its port went down is forwarded, not learned: the
        // purge must not be undone, or unicast to that address would stop until it ages out.
        if self.available & ingress.bit() != 0 {
            self.learn_source(ingress, bytes, now);
        }
        let da: [u8; 6] = bytes[..6].try_into().unwrap();
        let reachable = self.available & !ingress.bit();
        let allowed = self.allowed[source];
        let others = reachable & allowed;
        if others != reachable {
            self.counters.isolated = self.counters.isolated.wrapping_add(1);
        }
        let mut usb_targeted = allowed & Port::Usb.bit() != 0;
        // Where a frame may go, destinations and mirror copies alike.
        let mut local = 7;
        let mut known_unicast = false;
        let mut hairpin = false;
        let selected = if da == [255; 6] {
            self.counters.broadcast = self.counters.broadcast.wrapping_add(1);
            others
        } else if da[0] & 1 != 0 {
            self.counters.multicast = self.counters.multicast.wrapping_add(1);
            // LLDP to the nearest bridge must not cross one (IEEE 802.1AB): the two links are
            // not each other's neighbour. The computer, their direct peer through the adapter,
            // still gets it. Tested here, for multicast only: unicast, most of the traffic,
            // must not pay for it.
            if ingress != Port::Usb && da == [1, 0x80, 0xc2, 0, 0, 0x0e] {
                local = Port::Usb.bit();
            }
            others & local
        } else if let Some(port) = self.fdb.lookup(&da, now) {
            usb_targeted = port == Port::Usb && allowed & Port::Usb.bit() != 0;
            known_unicast = true;
            self.counters.known = self.counters.known.wrapping_add(1);
            if port == ingress {
                hairpin = true;
                self.counters.hairpin = self.counters.hairpin.wrapping_add(1);
                0
            } else {
                port.bit() & others
            }
        } else {
            self.counters.unknown = self.counters.unknown.wrapping_add(1);
            others
        };
        if ingress != Port::Usb
            && self.available & Port::Usb.bit() == 0
            && (usb_targeted || self.mirror[source] & Port::Usb.bit() != 0)
        {
            self.counters.usb_off[source - 1] = self.counters.usb_off[source - 1].wrapping_add(1);
        }
        if selected == 0 && !hairpin {
            self.counters.no_egress = self.counters.no_egress.wrapping_add(1);
        }
        Decision {
            mask: selected,
            mirror: self.mirror[source] & reachable & !selected & local,
            known_unicast,
            class: if da == [255; 6] {
                3
            } else if da[0] & 1 != 0 {
                2
            } else if known_unicast {
                0
            } else {
                1
            },
        }
    }
    pub fn usb_admission(&mut self, ingress: Port, plan: Decision, accepted: bool) {
        if accepted {
            self.counters.usb_tx = self.counters.usb_tx.wrapping_add(1);
        }
        if plan.mask & Port::Usb.bit() != 0 {
            if !accepted {
                self.counters.usb_refused = self.counters.usb_refused.wrapping_add(1);
                let n = &mut self.counters.usb_drop[plan.class];
                *n = n.wrapping_add(1);
            }
        } else if plan.mirror & Port::Usb.bit() != 0 {
            let n = if accepted {
                &mut self.counters.mirrored[ingress as usize - 1]
            } else {
                &mut self.counters.mirror_drop[ingress as usize - 1]
            };
            *n = n.wrapping_add(1);
        }
    }
    pub fn counters(&self) -> Counters {
        self.counters
    }
    pub fn fdb_counters(&self) -> crate::fdb::Counters {
        self.fdb.counters()
    }
    pub fn fdb_snapshot(&self, now: u32) -> crate::fdb::Snapshot {
        self.fdb.snapshot(now)
    }
    #[cfg(test)]
    pub fn slots(&self) -> impl Iterator<Item = (usize, [u8; 6], u8, u32)> + '_ {
        self.fdb.slots()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mac(n: u8) -> [u8; 6] {
        [2, 0, 0, 0, 0, n]
    }
    fn frame(da: [u8; 6], sa: [u8; 6]) -> [u8; 14] {
        let mut f = [0; 14];
        f[..6].copy_from_slice(&da);
        f[6..12].copy_from_slice(&sa);
        f
    }
    fn up() -> Switch {
        let mut s = Switch::new();
        s.usb_session(3, true);
        s.set_available(Port::T1l, true);
        s.set_available(Port::T1s, true);
        s
    }
    #[test]
    fn monitor_adds_one_copy_but_passive_usb_does_not_learn_or_inject() {
        let mut s = up();
        s.set_mode(Mode::Monitor);
        s.decide(Port::T1s, &frame([255; 6], mac(2)), 0);
        let p = s.decide_classified(Port::T1l, &frame(mac(2), mac(1)), 1);
        assert_eq!((p.mask, p.mirror), (4, 1));
        let p = s.decide_classified(Port::T1l, &frame([255; 6], mac(1)), 2);
        assert_eq!((p.mask, p.mirror), (5, 0)); // no duplicate mirror for flood
        s.set_mode(Mode::MonitorPassive);
        let learned = s.fdb_counters().learn;
        assert_eq!(s.decide(Port::Usb, &frame(mac(2), mac(9)), 3), 0);
        assert_eq!(s.fdb_counters().learn, learned);
        assert_eq!(s.mode(), Some(Mode::MonitorPassive));
        assert!(s.set_forward(0, 1, true));
        assert_eq!(s.mode(), None);
    }
    #[test]
    fn presets_and_expert_edits_preserve_learning_and_reject_bad_edges() {
        let mut s = up();
        assert_eq!(s.mode(), Some(Mode::Isolated));
        s.decide(Port::T1s, &frame([255; 6], mac(2)), 0);
        let entries: Vec<_> = s.slots().collect();
        for mode in [
            Mode::Isolated,
            Mode::Transparent,
            Mode::Monitor,
            Mode::MonitorPassive,
        ] {
            s.set_mode(mode);
            assert_eq!(s.mode(), Some(mode));
            assert_eq!(s.masks(), mode.masks());
            assert_eq!(s.slots().collect::<Vec<_>>(), entries);
        }
        assert!(s.set_isolate(1, 2, true));
        assert_eq!(s.masks().0, [1, 3, 5]);
        for (a, b) in [(0, 0), (3, 0), (0, 255)] {
            let before = s.masks();
            assert!(!s.set_isolate(a, b, true));
            assert!(!s.set_mirror(a, b, true));
            assert_eq!(s.masks(), before);
        }
    }
    #[test]
    fn layout_and_isolated_unknown_topology() {
        assert_eq!(core::mem::size_of::<Switch>(), 556);
        let mut s = up();
        for (p, mask) in [(Port::Usb, 6), (Port::T1l, 1), (Port::T1s, 1)] {
            assert_eq!(s.decide(p, &frame(mac(9), mac(p as u8)), 0), mask);
        }
    }
    #[test]
    fn learned_usb_unicast_is_not_fanned_out() {
        let mut s = up();
        s.decide(Port::T1l, &frame([255; 6], mac(1)), 0);
        s.decide(Port::T1s, &frame([255; 6], mac(2)), 0);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 0), 2);
        assert_eq!(s.decide(Port::Usb, &frame(mac(2), mac(0)), 0), 4);
    }
    #[test]
    fn known_forbidden_is_not_flooded_to_usb() {
        for (source, destination) in [(Port::T1l, Port::T1s), (Port::T1s, Port::T1l)] {
            let mut s = up();
            s.decide(destination, &frame([255; 6], mac(2)), 0);
            assert_eq!(s.decide(source, &frame(mac(2), mac(1)), 0), 0);
            assert_eq!(s.counters().no_egress, 1);
            assert_eq!(s.fdb_counters().learn, 2); // learn before forbidden DA
        }
    }
    #[test]
    fn source_move_changes_single_egress() {
        let mut s = up();
        s.decide(Port::T1l, &frame(mac(90), mac(1)), 0);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 0), 2);
        s.decide(Port::T1s, &frame(mac(90), mac(1)), 1);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 1), 4);
    }
    #[test]
    fn bad_source_not_learned_but_frame_still_resolves() {
        let mut s = up();
        for bad in [[0; 6], [255; 6], [1, 0, 0, 0, 0, 1]] {
            assert_eq!(s.decide(Port::Usb, &frame(mac(90), bad), 0), 6);
        }
        assert_eq!(s.slots().count(), 0);
    }
    #[test]
    fn own_address_not_special_and_learning_precedes_da_lookup() {
        let mut s = up();
        let own = [0x10, 0x20, 0x30, 0x40, 0x50, 0x60];
        assert_eq!(s.decide(Port::T1l, &frame(own, own), 0), 0);
        assert_eq!(s.counters().hairpin, 1);
        assert_eq!(s.decide(Port::Usb, &frame(own, mac(0)), 0), 2);
        assert_eq!(s.decide(Port::Usb, &frame([0; 6], mac(0)), 0), 6);
    }
    #[test]
    fn pause_filtered_before_learning_but_other_group_addresses_forward() {
        let mut s = up();
        assert_eq!(
            s.decide(Port::Usb, &frame([1, 0x80, 0xc2, 0, 0, 1], mac(0)), 0),
            0
        );
        assert_eq!(s.slots().count(), 0);
        for da in [[255; 6], [1, 0x80, 0xc2, 0, 0, 0], [1, 0, 0x5e, 0, 0, 1]] {
            assert_eq!(s.decide(Port::T1l, &frame(da, mac(1)), 0), 1);
        }
        assert_eq!(s.counters().broadcast, 1);
        assert_eq!(s.counters().multicast, 2);
    }
    #[test]
    fn rejected_bounds_cannot_poison_learning() {
        let mut s = up();
        for n in [0, 13, 1519, 1522] {
            assert_eq!(s.decide(Port::Usb, &[0; 1522][..n], 0), 0);
        }
        assert_eq!(s.slots().count(), 0);
        let mut max = [0; 1518];
        max[..14].copy_from_slice(&frame(mac(9), mac(1)));
        assert_eq!(s.decide(Port::Usb, &max, 0), 6);
        assert_eq!(s.fdb_counters().learn, 1);
    }
    #[test]
    fn physical_down_purges_its_entries_not_the_other_link() {
        let mut s = up();
        s.decide(Port::T1l, &frame([255; 6], mac(1)), 0);
        s.decide(Port::T1s, &frame([255; 6], mac(2)), 0);
        s.set_available(Port::T1l, false);
        assert_eq!(s.fdb_counters().purged, 1);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 1), 4);
        s.set_available(Port::T1l, true);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 1), 6);
        assert_eq!(s.decide(Port::Usb, &frame(mac(2), mac(0)), 1), 4);
    }
    #[test]
    fn nearest_bridge_lldp_reaches_the_computer_but_not_the_other_link() {
        let mut s = up();
        s.set_mode(Mode::Transparent);
        let lldp = [1, 0x80, 0xc2, 0, 0, 0x0e];
        assert_eq!(
            s.decide(Port::T1l, &frame(lldp, mac(1)), 0),
            Port::Usb.bit()
        );
        assert_eq!(
            s.decide(Port::T1s, &frame(lldp, mac(2)), 0),
            Port::Usb.bit()
        );
        // Other multicast still floods, and the computer's own LLDP reaches both links.
        assert_eq!(
            s.decide(Port::T1l, &frame([1, 0, 0x5e, 0, 0, 1], mac(1)), 0),
            5
        );
        assert_eq!(s.decide(Port::Usb, &frame(lldp, mac(9)), 0), 6);
    }
    #[test]
    fn nearest_bridge_lldp_is_not_mirrored_to_the_other_link_either() {
        let mut s = up();
        s.set_mode(Mode::Transparent);
        // A custom copy of T1L's traffic to T1S.
        s.mirror[Port::T1l as usize] |= Port::T1s.bit();
        let p = s.decide_classified(Port::T1l, &frame([1, 0x80, 0xc2, 0, 0, 0x0e], mac(1)), 0);
        assert_eq!((p.mask | p.mirror) & Port::T1s.bit(), 0);
    }
    #[test]
    fn a_frame_left_in_the_ring_of_a_down_port_does_not_relearn_its_source() {
        let mut s = up();
        s.decide(Port::T1l, &frame([255; 6], mac(1)), 0);
        s.set_available(Port::T1l, false);
        let learned = s.fdb_counters().learn;
        assert_ne!(s.decide(Port::T1l, &frame([255; 6], mac(1)), 1), 0);
        assert_eq!(s.fdb_counters().learn, learned);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(0)), 2), 4);
    }
    #[test]
    fn usb_generation_purges_only_host_reachability_even_without_observed_down() {
        let mut s = up();
        s.decide(Port::Usb, &frame(mac(90), mac(0)), 0);
        s.decide(Port::T1l, &frame(mac(90), mac(1)), 0);
        s.usb_session(5, true);
        assert_eq!(s.fdb_counters().purged, 1);
        assert_eq!(s.slots().count(), 1);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), mac(9)), 1), 2);
        s.usb_session(6, false);
        assert_eq!(s.decide(Port::T1l, &frame(mac(0), mac(1)), 1), 0);
        s.usb_session(6, true);
        assert_eq!(s.decide(Port::T1l, &frame(mac(0), mac(1)), 1), 0); // even epoch cannot enable USB
    }
    #[test]
    fn lazy_expiry_then_periodic_age_uses_wrapping_time() {
        let mut s = up();
        let t = u32::MAX - 100;
        s.decide(Port::T1l, &frame([255; 6], mac(1)), t);
        let end = t.wrapping_add(crate::fdb::AGE_MS);
        assert_eq!(s.decide(Port::Usb, &frame(mac(1), [0; 6]), end), 2);
        assert_eq!(
            s.decide(Port::Usb, &frame(mac(1), [0; 6]), end.wrapping_add(1)),
            6
        );
        assert_eq!(s.fdb_counters().aged, 0);
        s.tick(end.wrapping_add(1));
        assert_eq!(s.fdb_counters().aged, 1);
    }
}

//! Two-port bridge: every frame goes to the other port. No address table and no modes:
//! USB and the variant's one link. Same calls as the switch, so the router, the USB
//! receive path and the port owners are shared.
use crate::port::{Decision, Port};

/// The one physical port of this variant.
const LINK: Port = if cfg!(feature = "mac-port") {
    Port::T1l
} else {
    Port::T1s
};

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Counters {
    pub rx: [u32; 3],
    /// Copies the USB queue admitted, and refused.
    pub usb_tx: u32,
    pub usb_refused: u32,
}

pub(crate) struct Bridge {
    counters: Counters,
    available: u8,
    // The switch fields read at boot. The bridge does not use them; a save writes them
    // back unchanged.
    saved: ([u8; 3], [u8; 3]),
}

impl Bridge {
    pub const fn new() -> Self {
        Self {
            counters: Counters {
                rx: [0; 3],
                usb_tx: 0,
                usb_refused: 0,
            },
            available: 0,
            saved: ([0; 3], [0; 3]),
        }
    }
    pub fn reset_counters(&mut self) {
        self.counters = Counters::default();
    }
    pub fn apply_masks(&mut self, allowed: [u8; 3], mirror: [u8; 3]) {
        self.saved = (allowed, mirror);
    }
    pub fn masks(&self) -> ([u8; 3], [u8; 3]) {
        self.saved
    }
    pub fn set_available(&mut self, port: Port, up: bool) {
        if up {
            self.available |= port.bit();
        } else {
            self.available &= !port.bit();
        }
    }
    pub fn available(&self) -> u8 {
        self.available
    }
    pub fn physical_carrier(&self) -> bool {
        self.available & LINK.bit() != 0
    }
    /// USB counts as up for an open, ready host session only.
    pub fn usb_session(&mut self, epoch: u32, ready: bool) {
        self.set_available(Port::Usb, ready && epoch & 1 != 0);
    }
    pub fn tick(&mut self, _now: u32) {}
    #[cfg(any(test, feature = "t1s"))]
    pub fn observe_discarded(&mut self, _ingress: Port, _bytes: &[u8], _now: u32) {}
    pub fn decide(&mut self, ingress: Port, bytes: &[u8], now: u32) -> u8 {
        self.decide_classified(ingress, bytes, now).mask
    }
    pub fn decide_classified(&mut self, ingress: Port, _bytes: &[u8], _now: u32) -> Decision {
        let n = &mut self.counters.rx[ingress as usize];
        *n = n.wrapping_add(1);
        let egress = if ingress == Port::Usb {
            LINK
        } else {
            Port::Usb
        };
        if self.available & egress.bit() == 0 {
            return Decision::default();
        }
        // known_unicast: a USB frame waits for room on the link instead of being dropped,
        // as a known unicast does in the switch.
        Decision {
            mask: egress.bit(),
            mirror: 0,
            known_unicast: true,
            class: 0,
        }
    }
    pub fn usb_admission(&mut self, _ingress: Port, _plan: Decision, accepted: bool) {
        let n = if accepted {
            &mut self.counters.usb_tx
        } else {
            &mut self.counters.usb_refused
        };
        *n = n.wrapping_add(1);
    }
    pub fn allows(&self, _from: Port, _to: Port) -> bool {
        true
    }
    pub fn counters(&self) -> Counters {
        self.counters
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::Router;

    const OTHER: Port = if cfg!(feature = "mac-port") {
        Port::T1s
    } else {
        Port::T1l
    };

    fn frame(da: [u8; 6], sa: [u8; 6]) -> [u8; 60] {
        let mut f = [0; 60];
        f[..6].copy_from_slice(&da);
        f[6..12].copy_from_slice(&sa);
        f
    }

    #[test]
    fn every_frame_crosses_to_the_other_port_without_learning() {
        let router = Router::new();
        router.link(LINK, true);
        router.maintain(1, true, 0);
        let pc = [2, 0, 0, 0, 0, 1];
        // The same address on both sides, then a frame back to it: a switch would
        // learn it on USB and drop the second frame as a hairpin.
        assert_eq!(
            router.decide_bytes(Port::Usb, &frame([255; 6], pc), 1, 1, true, 0),
            LINK.bit()
        );
        let plan = router.usb_plan(&frame(pc, pc), 1, 1, true, 0);
        assert_eq!(
            (plan.mask, plan.mirror, plan.known_unicast),
            (LINK.bit(), 0, true)
        );
        assert_eq!(
            router.decide_bytes(LINK, &frame(pc, [2, 0, 0, 0, 0, 2]), 1, 1, true, 0),
            Port::Usb.bit()
        );
        // The absent port never appears, even when asked about.
        router.link(OTHER, true);
        assert_eq!(
            router.decide_bytes(LINK, &frame([255; 6], pc), 1, 1, true, 0),
            Port::Usb.bit()
        );
        assert_eq!(router.counters().rx[Port::Usb as usize], 2);
        assert_eq!(router.counters().rx[LINK as usize], 2);
    }

    #[test]
    fn a_frame_for_a_down_port_is_dropped() {
        let mut bridge = Bridge::new();
        bridge.usb_session(1, true);
        assert_eq!(bridge.decide(Port::Usb, &frame([255; 6], [2; 6]), 0), 0);
        assert!(!bridge.physical_carrier());
        bridge.set_available(LINK, true);
        // A closed USB session (even generation): the link frame has nowhere to go.
        bridge.usb_session(2, true);
        assert_eq!(bridge.decide(LINK, &frame([255; 6], [2; 6]), 0), 0);
        let c = bridge.counters();
        assert_eq!((c.rx[Port::Usb as usize], c.rx[LINK as usize]), (1, 1));
    }

    #[test]
    fn stored_switch_fields_are_ignored_and_saved_back_unchanged() {
        let mut router = Router::new();
        let monitor_passive = ([1, 7, 7], [0, 1, 1]);
        router.apply_boot(crate::settings::Policy::from_config(
            crate::settings::format::Config::DEFAULT
                .with_switch(monitor_passive.0, monitor_passive.1),
        ));
        assert_eq!(router.masks(), monitor_passive);
        // A monitor-passive switch would refuse USB ingress; the bridge forwards it.
        router.link(LINK, true);
        router.maintain(1, true, 0);
        assert_eq!(
            router
                .usb_plan(&frame([255; 6], [2; 6]), 1, 1, true, 0)
                .mask,
            LINK.bit()
        );
    }
}

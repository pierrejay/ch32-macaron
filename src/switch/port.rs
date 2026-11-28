//! The ports a frame can enter or leave by, in every variant, and where one frame goes.

/// Fixed IDs, the same in every variant whichever ports it builds. Masks use them as bit
/// positions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Port {
    Usb = 0,
    T1l = 1,
    T1s = 2,
}
impl Port {
    pub fn bit(self) -> u8 {
        1 << self as u8
    }
}

/// Where one frame goes: its primary ports, its mirror copies, and whether a known
/// destination lets a USB copy wait for room (`usb_ingress::forward`). Ports are bits.
#[derive(Clone, Copy, Default)]
pub(crate) struct Decision {
    pub mask: u8,
    pub mirror: u8,
    pub known_unicast: bool,
    // Only the switch counts its USB drops by frame class.
    #[cfg_attr(not(switching), allow(dead_code))]
    pub class: usize,
}

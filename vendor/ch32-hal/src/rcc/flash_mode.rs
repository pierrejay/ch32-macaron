//! FLASH_CTLR value for V3 clock setup, also used by the application's startup check.
//! Free of register access, so native tests run it.
pub fn standard_handoff_allowed(control: u32, status: u32) -> bool {
    control & (0x0100_0000 | 0x003f_0077) == 0 && status & 0x83 == 0
}

#[inline(always)]
pub(super) fn initial_control(control: u32, status: u32, sys_hz: u32) -> Option<u32> {
    #[cfg(feature = "flash-standard-mode")]
    if !standard_handoff_allowed(control, status) {
        return None;
    }
    #[cfg(not(feature = "flash-standard-mode"))]
    let _ = status;
    let mut next = control & !(1 << 25);
    if sys_hz <= 72_000_000 {
        next |= 1 << 25;
    }
    #[cfg(not(feature = "flash-standard-mode"))]
    {
        next |= 1 << 24;
    }
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_gate_rejects_inherited_mode_commands_and_busy_not_locks() {
        for bit in 0..32 {
            let value = 1 << bit;
            assert_eq!(standard_handoff_allowed(value, 0), value & 0x013f_0077 == 0);
            assert_eq!(standard_handoff_allowed(0, value), value & 0x83 == 0);
        }
        assert!(standard_handoff_allowed(0x0200_8080, 0x30));
    }
    #[test]
    fn actual_rcc_control_decision_preserves_every_other_bit() {
        for control in [0, 0x8080, 0x0200_8080, 0x0100_0000, u32::MAX] {
            for status in [0, 1, 2, 0x80, 0x30] {
                for hz in [8_000_000, 72_000_000, 96_000_000, 144_000_000] {
                    let result = initial_control(control, status, hz);
                    if cfg!(feature = "flash-standard-mode")
                        && !standard_handoff_allowed(control, status)
                    {
                        assert_eq!(result, None);
                        continue;
                    }
                    let expected = (control & !(1 << 25))
                        | if hz <= 72_000_000 { 1 << 25 } else { 0 }
                        | if cfg!(feature = "flash-standard-mode") {
                            0
                        } else {
                            1 << 24
                        };
                    assert_eq!(result, Some(expected));
                }
            }
        }
    }
}

//! The configuration descriptor at each USB speed. It is written for high speed; at full
//! speed a bulk endpoint carries at most 64-byte packets. Interrupt intervals stay valid at
//! both speeds. Standalone, so the native tests compile it as is.

const ENDPOINT: u8 = 5;
const BULK: u8 = 0b10;

/// `config` written to `out` as `descriptor_type` (CONFIGURATION or OTHER_SPEED_CONFIGURATION)
/// for a full-speed or a high-speed bus. None if `out` is too small.
pub(crate) fn variant(config: &[u8], full_speed: bool, descriptor_type: u8, out: &mut [u8]) -> Option<usize> {
    let out = out.get_mut(..config.len())?;
    out.copy_from_slice(config);
    *out.get_mut(1)? = descriptor_type;
    let mut at = 0;
    while at + 1 < out.len() && out[at] != 0 {
        let length = usize::from(out[at]);
        if full_speed && out[at + 1] == ENDPOINT && length >= 7 && at + 7 <= out.len() && out[at + 3] & 0b11 == BULK {
            let size = u16::from_le_bytes([out[at + 4], out[at + 5]]).min(64);
            out[at + 4..at + 6].copy_from_slice(&size.to_le_bytes());
        }
        at += length;
    }
    Some(config.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    // A configuration header, an interrupt IN endpoint and two bulk endpoints of 512 bytes.
    const CONFIG: [u8; 30] = [
        9, 2, 30, 0, 1, 1, 0, 0x80, 50, //
        7, ENDPOINT, 0x82, 3, 64, 0, 8, //
        7, ENDPOINT, 0x03, BULK, 0x00, 0x02, 0, //
        7, ENDPOINT, 0x84, BULK, 0x00, 0x02, 0,
    ];

    #[test]
    fn full_speed_caps_bulk_packets_and_keeps_the_rest() {
        let mut out = [0; 64];
        assert_eq!(variant(&CONFIG, true, 2, &mut out), Some(30));
        let mut expected = CONFIG;
        expected[20..22].copy_from_slice(&64u16.to_le_bytes());
        expected[27..29].copy_from_slice(&64u16.to_le_bytes());
        assert_eq!(out[..30], expected);
    }

    #[test]
    fn the_other_speed_copy_only_changes_its_type_at_high_speed() {
        let mut out = [0; 64];
        assert_eq!(variant(&CONFIG, false, 7, &mut out), Some(30));
        let mut expected = CONFIG;
        expected[1] = 7;
        assert_eq!(out[..30], expected);
    }

    #[test]
    fn a_short_buffer_or_a_truncated_descriptor_is_not_overrun() {
        assert_eq!(variant(&CONFIG, true, 2, &mut [0; 29]), None);
        // A last descriptor claiming more bytes than remain is left alone; the others change.
        let mut truncated = CONFIG;
        truncated[23] = 9;
        let mut out = [0; 64];
        assert_eq!(variant(&truncated[..28], true, 2, &mut out), Some(28));
        let mut expected = truncated;
        expected[20..22].copy_from_slice(&64u16.to_le_bytes());
        assert_eq!(out[..28], expected[..28]);
    }
}

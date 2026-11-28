//! NCM class request payloads and notifications for the NTB16 format.
use super::ntb16::{InLimit, MAX_IN_DATAGRAMS, MAX_IN_NTB, MAX_OUT_DATAGRAMS, OUT_NTB_ADVERTISED};

pub const FORMAT: [u8; 2] = [0, 0];
// bmNetworkCapabilities: SET_ETHERNET_PACKET_FILTER (accepted, not applied: every frame goes
// to the host) and the 8-byte form of GET/SET_NTB_INPUT_SIZE.
const ETH_FILTER: u8 = 1 << 0;
const NTB_INPUT_SIZE: u8 = 1 << 5;
pub const NETWORK_CAPABILITIES: u8 = ETH_FILTER | NTB_INPUT_SIZE;
// The smallest NTB a host may ask the device to send (CDC NCM 1.0, table 6-4).
const MIN_INPUT_SIZE: u32 = 2048;

pub fn parameters() -> [u8; 28] {
    let mut data = [0u8; 28];
    data[..4].copy_from_slice(&[28, 0, 1, 0]); // size, NTB16 only
    for start in [4, 16] {
        data[start..start + 4].copy_from_slice(
            &(if start == 4 { MAX_IN_NTB } else { OUT_NTB_ADVERTISED } as u32).to_le_bytes(),
        );
        // Payload divisor. IN, 1: a datagram may start anywhere. Readers
        // of the spec count the payload from the frame start or from after its Ethernet
        // header, and no offset satisfies both with 4. OUT, 4: Linux and Windows align their
        // datagrams to it; the parser takes any start anyway.
        let divisor: u16 = if start == 4 { 1 } else { 4 };
        data[start + 4..start + 6].copy_from_slice(&divisor.to_le_bytes());
        data[start + 8..start + 10].copy_from_slice(&4u16.to_le_bytes()); // NDP alignment
    }
    data[26..28].copy_from_slice(&(MAX_OUT_DATAGRAMS as u16).to_le_bytes()); // bounded OUT slices
    data
}

/// The host's SET_NTB_INPUT_SIZE: the size, 2048 to 65535, kept as asked (NTBs are capped at
/// the device's buffer when built, but the host's transfers end at its own size); the 8-byte
/// form also gives the datagram count, where 0 or more than the device's own means the
/// device's own. The 4-byte form gives the size alone.
pub fn input_size(value: u16, length: u16, data: &[u8]) -> Option<InLimit> {
    if value != 0 || !matches!(length, 4 | 8) || data.len() != usize::from(length) {
        return None;
    }
    let size = u32::from_le_bytes(data[..4].try_into().unwrap());
    let datagrams = data.get(4..6).map_or(0, |d| usize::from(u16::from_le_bytes([d[0], d[1]])));
    (MIN_INPUT_SIZE..=65535).contains(&size).then(|| InLimit {
        bytes: size as usize,
        datagrams: if (1..=MAX_IN_DATAGRAMS).contains(&datagrams) { datagrams } else { MAX_IN_DATAGRAMS },
    })
}

/// GET_NTB_INPUT_SIZE in its 8-byte form; the stack cuts it to the host's wLength, which
/// gives the 4-byte form to a host asking for less.
pub fn input_size_reply(limit: InLimit) -> [u8; 8] {
    let mut data = [0u8; 8];
    data[..4].copy_from_slice(&(limit.bytes as u32).to_le_bytes());
    data[4..6].copy_from_slice(&(limit.datagrams as u16).to_le_bytes());
    data
}

pub fn connection_notification(comm_interface: u8,up:bool) -> [u8; 8] {
    [0xa1, 0, u8::from(up), 0, comm_interface, 0, 0, 0]
}
pub fn speed_notification(comm_interface:u8,speed_bps:u32)->[u8;16] {
    let mut packet=[0xa1,0x2a,0,0,comm_interface,0,8,0,0,0,0,0,0,0,0,0];
    packet[8..12].copy_from_slice(&speed_bps.to_le_bytes());
    packet[12..16].copy_from_slice(&speed_bps.to_le_bytes());packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_bounds_match_six_out_and_thirty_two_in_contract() {
        assert_eq!(FORMAT, [0, 0]);
        let data = parameters();
        assert_eq!(&data[..4], &[28, 0, 1, 0]);
        for start in [4, 16] {
            assert_eq!(
                &data[start..start + 4],
                &(if start == 4 { 4096u32 } else { 9215u32 }).to_le_bytes()
            );
            let divisor = if start == 4 { 1 } else { 4 };
            assert_eq!(&data[start + 4..start + 10], &[divisor, 0, 0, 0, 4, 0]);
        }
        assert_eq!(&data[14..16], &[0, 0]); // unused IN count
        assert_eq!(&data[26..], &[6, 0]);
    }

    #[test]
    fn input_sizes_from_2048_are_accepted_as_asked() {
        let limit = |bytes, datagrams| Some(InLimit { bytes, datagrams });
        for size in [2048u32, 3000, 4096, 8192, 65535] {
            assert_eq!(input_size(0, 4, &size.to_le_bytes()), limit(size as usize, 32));
        }
        for size in [0u32, 2047, 65536, u32::MAX] {
            assert_eq!(input_size(0, 4, &size.to_le_bytes()), None);
            assert_eq!(input_size(0, 8, &[size.to_le_bytes(), [5, 0, 0, 0]].concat()), None);
        }
        for length in 0..=9 {
            if length != 4 && length != 8 {
                assert_eq!(input_size(0, length as u16, &vec![0; length]), None);
            }
        }
        let size = 4096u32.to_le_bytes();
        assert_eq!(input_size(1, 4, &size), None);
        assert_eq!(input_size(0, 4, &size[..3]), None);
        assert_eq!(input_size(0, 8, &size), None);
    }

    #[test]
    fn the_eight_byte_form_also_bounds_the_datagrams() {
        // 0, or more than the device sends, means the device's own count.
        for (count, datagrams) in [(0u16, 32), (1, 1), (5, 5), (32, 32), (33, 32), (u16::MAX, 32)] {
            let data = [8192u32.to_le_bytes(), [count.to_le_bytes(), [0, 0]].concat().try_into().unwrap()].concat();
            assert_eq!(input_size(0, 8, &data), Some(InLimit { bytes: 8192, datagrams }));
        }
        assert_eq!(NETWORK_CAPABILITIES, 0x21);
        assert_eq!(input_size_reply(InLimit { bytes: 2048, datagrams: 5 }), [0, 8, 0, 0, 5, 0, 0, 0]);
        assert_eq!(input_size_reply(InLimit::MAX), [0, 16, 0, 0, 32, 0, 0, 0]);
    }

    #[test]
    fn notification_names_the_communication_interface() {
        assert_eq!(connection_notification(0,true), [0xa1, 0, 1, 0, 0, 0, 0, 0]);
        assert_eq!(connection_notification(2,false), [0xa1, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(speed_notification(2,10_000_000),[0xa1,0x2a,0,0,2,0,8,0,0x80,0x96,0x98,0,0x80,0x96,0x98,0]);
    }
}

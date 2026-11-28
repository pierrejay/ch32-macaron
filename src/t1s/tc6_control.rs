//! OPEN Alliance TC6 control transactions, one register each.
//! Wire words are big-endian; the first MISO word is ignored, then echo/value.
pub const PHY_ID: u32 = 0xbc01_89a1;
pub const PHY_ID_MASK: u32 = 0xffff_fff0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    MemoryMap,
    Parity,
    HeaderBad,
    Echo,
    ValueEcho,
}

pub fn read_one(memory_map: u8, address: u16) -> Result<[u8; 12], Error> {
    if memory_map > 15 {
        return Err(Error::MemoryMap);
    }
    let mut header = ((memory_map as u32) << 24) | ((address as u32) << 8);
    if header.count_ones().is_multiple_of(2) {
        header |= 1;
    }
    let mut request = [0; 12];
    request[..4].copy_from_slice(&header.to_be_bytes());
    Ok(request)
}

pub fn write_one(memory_map: u8, address: u16, value: u32) -> Result<[u8; 12], Error> {
    let mut request = read_one(memory_map, address)?;
    let header = u32::from_be_bytes(request[..4].try_into().unwrap()) ^ (1 << 29) ^ 1;
    request[..4].copy_from_slice(&header.to_be_bytes());
    request[4..8].copy_from_slice(&value.to_be_bytes());
    Ok(request)
}

pub fn write_reply(request: &[u8; 12], response: &[u8; 12]) -> Result<(), Error> {
    let value = reply_one(request, response)?;
    if value != u32::from_be_bytes(request[4..8].try_into().unwrap()) {
        return Err(Error::ValueEcho);
    }
    Ok(())
}

pub fn reply_one(request: &[u8; 12], response: &[u8; 12]) -> Result<u32, Error> {
    let echo = u32::from_be_bytes(response[4..8].try_into().unwrap());
    if echo & (1 << 30) != 0 {
        return Err(Error::HeaderBad);
    }
    if echo.count_ones().is_multiple_of(2) {
        return Err(Error::Parity);
    }
    if response[4..8] != request[..4] {
        return Err(Error::Echo);
    }
    Ok(u32::from_be_bytes(response[8..12].try_into().unwrap()))
}

pub fn is_ncn26010(identity: u32) -> bool {
    identity & PHY_ID_MASK == PHY_ID & PHY_ID_MASK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_reference_phyid_read_and_reply() {
        let request = read_one(0, 1).unwrap();
        assert_eq!(request, [0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        let response = [0x55, 0xaa, 0xff, 0, 0, 0, 1, 0, 0xbc, 1, 0x89, 0xa1];
        assert_eq!(reply_one(&request, &response), Ok(PHY_ID));
        assert!(is_ncn26010(PHY_ID));
        assert!(is_ncn26010(PHY_ID + 1));
        assert!(!is_ncn26010(0));
        assert!(!is_ncn26010(u32::MAX));
    }

    #[test]
    fn exact_write_vector_and_all_value_echo_bit_errors() {
        let request = write_one(1, 0, 0x103).unwrap();
        assert_eq!(request, [0x21, 0, 0, 1, 0, 0, 1, 3, 0, 0, 0, 0]);
        let mut response = [0; 12];
        response[4..8].copy_from_slice(&request[..4]);
        response[8..].copy_from_slice(&request[4..8]);
        assert_eq!(write_reply(&request, &response), Ok(()));
        for bit in 0..32 {
            let mut corrupt = response;
            corrupt[8..].copy_from_slice(&(0x103u32 ^ (1 << bit)).to_be_bytes());
            assert_eq!(write_reply(&request, &corrupt), Err(Error::ValueEcho));
        }
        assert_eq!(write_one(16, 0, 0), Err(Error::MemoryMap));
    }

    #[test]
    fn every_memory_map_address_boundary_preserves_fields_and_odd_parity() {
        for mms in 0..16 {
            for address in [0, 1, 255, 256, 32768, 65535] {
                let req = read_one(mms, address).unwrap();
                let word = u32::from_be_bytes(req[..4].try_into().unwrap());
                assert_eq!((word >> 24) & 15, mms as u32);
                assert_eq!((word >> 8) & 65535, address as u32);
                assert_eq!(word >> 28, 0);
                assert_eq!(word & 0xfe, 0);
                assert_eq!(word.count_ones() % 2, 1);
                assert_eq!(&req[4..], &[0; 8]);
                let write = write_one(mms, address, 0xdead_beef).unwrap();
                let w = u32::from_be_bytes(write[..4].try_into().unwrap());
                assert_eq!(w >> 28, 2);
                assert_eq!(w.count_ones() % 2, 1);
                assert_eq!((w >> 24) & 15, mms as u32);
                assert_eq!((w >> 8) & 65535, address as u32);
                assert_eq!(&write[4..8], &0xdead_beefu32.to_be_bytes());
                assert_eq!(&write[8..], &[0; 4]);
            }
        }
        assert_eq!(read_one(16, 1), Err(Error::MemoryMap));
    }

    #[test]
    fn every_single_bit_echo_corruption_is_rejected() {
        let req = read_one(0, 1).unwrap();
        let echo = u32::from_be_bytes(req[..4].try_into().unwrap());
        for bit in 0..32 {
            let mut resp = [0; 12];
            resp[4..8].copy_from_slice(&(echo ^ (1 << bit)).to_be_bytes());
            assert!(reply_one(&req, &resp).is_err(), "bit={bit}");
        }
    }

    #[test]
    fn even_bit_echo_change_cannot_hide_behind_good_parity() {
        let req = read_one(0, 1).unwrap();
        let mut resp = [0; 12];
        resp[4..8].copy_from_slice(&(0x100u32 ^ 0x300).to_be_bytes());
        assert_eq!(reply_one(&req, &resp), Err(Error::Echo));
        resp[4..8].copy_from_slice(&0x4000_0101u32.to_be_bytes());
        assert_eq!(reply_one(&req, &resp), Err(Error::HeaderBad));
    }
}

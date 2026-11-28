//! OA-TC6 64-byte chunk words for the NCN profile (SEQ0, no timestamps).
pub const PAYLOAD: usize = 64;
pub const CHUNK: usize = 68;

pub fn odd_parity(word: u32) -> u32 {
    let base = word & !1;
    base | u32::from(base.count_ones().is_multiple_of(2))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TxHeader {
    pub no_rx: bool,
    pub data: bool,
    pub start: bool,
    pub end: bool,
    pub start_word: u8,
    pub end_byte: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffsetError;

impl TxHeader {
    pub fn encode(self) -> Result<u32, OffsetError> {
        if self.start_word > 15 || self.end_byte > 63 {
            return Err(OffsetError);
        }
        Ok(odd_parity(
            (1 << 31)
                | ((self.no_rx as u32) << 29)
                | ((self.data as u32) << 21)
                | ((self.start as u32) << 20)
                | ((self.start_word as u32) << 16)
                | ((self.end as u32) << 14)
                | ((self.end_byte as u32) << 8),
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxFooter {
    pub parity_ok: bool,
    pub extended_status: bool,
    pub header_bad: bool,
    pub sync: bool,
    pub rx_available: u8,
    pub data: bool,
    pub start: bool,
    pub start_word: u8,
    pub frame_drop: bool,
    pub end: bool,
    pub end_byte: u8,
    pub timestamp_added: bool,
    pub timestamp_parity: bool,
    pub tx_credits: u8,
}

impl RxFooter {
    pub fn decode(word: u32) -> Self {
        Self {
            parity_ok: word.count_ones() % 2 == 1,
            extended_status: word & (1 << 31) != 0,
            header_bad: word & (1 << 30) != 0,
            sync: word & (1 << 29) != 0,
            rx_available: ((word >> 24) & 31) as u8,
            data: word & (1 << 21) != 0,
            start: word & (1 << 20) != 0,
            start_word: ((word >> 16) & 15) as u8,
            frame_drop: word & (1 << 15) != 0,
            end: word & (1 << 14) != 0,
            end_byte: ((word >> 8) & 63) as u8,
            timestamp_added: word & (1 << 7) != 0,
            timestamp_parity: word & (1 << 6) != 0,
            tx_credits: ((word >> 1) & 31) as u8,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_empty_blocked_and_complete_frame_headers() {
        assert_eq!(TxHeader::default().encode(), Ok(0x8000_0000));
        assert_eq!(
            TxHeader {
                no_rx: true,
                ..Default::default()
            }
            .encode(),
            Ok(0xa000_0001)
        );
        assert_eq!(
            TxHeader {
                data: true,
                start: true,
                end: true,
                end_byte: 63,
                ..Default::default()
            }
            .encode(),
            Ok(0x8030_7f01)
        );
    }

    #[test]
    fn every_legal_offset_has_odd_parity_and_no_unrequested_fields() {
        for start in 0..16 {
            for end in 0..64 {
                let word = TxHeader {
                    data: true,
                    start: true,
                    end: true,
                    start_word: start,
                    end_byte: end,
                    no_rx: false,
                }
                .encode()
                .unwrap();
                assert_eq!(word.count_ones() % 2, 1);
                assert_eq!((word >> 16) & 15, start as u32);
                assert_eq!((word >> 8) & 63, end as u32);
                assert_eq!(word & ((1 << 30) | (3 << 22) | (3 << 6)), 0);
            }
        }
        assert_eq!(
            TxHeader {
                start_word: 16,
                ..Default::default()
            }
            .encode(),
            Err(OffsetError)
        );
        assert_eq!(
            TxHeader {
                end_byte: 64,
                ..Default::default()
            }
            .encode(),
            Err(OffsetError)
        );
    }

    #[test]
    fn reference_footer_fields_and_ev_fd_are_distinct() {
        let footer = RxFooter::decode(0x2533_6819);
        assert!(footer.parity_ok && footer.sync && footer.data && footer.start && footer.end);
        assert_eq!(
            (
                footer.rx_available,
                footer.tx_credits,
                footer.start_word,
                footer.end_byte
            ),
            (5, 12, 3, 40)
        );
        assert!(
            !footer.header_bad
                && !footer.extended_status
                && !footer.frame_drop
                && !footer.timestamp_added
                && !footer.timestamp_parity
        );
        let fault = RxFooter::decode(0xc000_8000);
        assert!(fault.parity_ok && fault.header_bad && fault.extended_status && fault.frame_drop);
        assert!(!fault.sync && !fault.end);
        assert_eq!(RxFooter::decode(31).tx_credits, 15);
    }

    #[test]
    fn all_single_bit_footer_corruptions_fail_parity() {
        for bit in 0..32 {
            assert!(!RxFooter::decode(0x2533_6819 ^ (1 << bit)).parity_ok);
        }
        assert!(!RxFooter::decode(0).parity_ok);
        assert!(!RxFooter::decode(u32::MAX).parity_ok);
    }
}

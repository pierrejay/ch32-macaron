//! NTB16 without CRC. An OUT NTB delivers up to six frames, the count advertised to the host
//! (more are counted, not delivered); its NTH, NDP and every slice are validated before any
//! datagram is published. `TransmitNtb` builds IN NTBs.
pub const MAX_IN_NTB: usize = 4096;
pub const MAX_IN_DATAGRAMS:usize=32;
pub const MAX_OUT_NTB: usize = 9216;
/// dwNtbOutMaxSize: one byte short of the buffer. Windows pads a transfer that is a multiple
/// of the packet size with one byte; a full 9216-byte NTB would then arrive as two transfers.
pub const OUT_NTB_ADVERTISED: usize = MAX_OUT_NTB - 1;
pub const MAX_OUT_DATAGRAMS: usize = 6;
// Datagrams beyond MAX_OUT_DATAGRAMS are counted, not delivered, up to this many in one NTB.
const MAX_TABLE_DATAGRAMS: usize = 32;
// A full-size VLAN-tagged frame without its FCS.
pub const MAX_FRAME: usize = 1518;
pub const OUT_HEADER_LEN: usize = 30;
pub(super) const MAX_IN_PACKET: usize = 512;

/// What the device may send in one IN NTB, as the host last set it (SET_NTB_INPUT_SIZE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InLimit {
    /// Largest NTB, in bytes.
    pub bytes: usize,
    /// Most datagrams in one NTB.
    pub datagrams: usize,
}
impl InLimit {
    /// The device's own bounds, until the host asks for less.
    pub const MAX: Self = Self { bytes: MAX_IN_NTB, datagrams: MAX_IN_DATAGRAMS };
    // One word, so a reader never sees half of a host request.
    pub(super) const fn packed(self) -> u32 {
        (self.datagrams as u32) << 16 | self.bytes as u32
    }
    pub(super) const fn unpacked(word: u32) -> Self {
        Self { bytes: (word & 0xffff) as usize, datagrams: (word >> 16) as usize }
    }
}

/// Construct exactly the first USB packet of a one-frame NTB.
pub(super) fn first_packet<'a>(
    storage: &'a mut [core::mem::MaybeUninit<u8>; MAX_IN_PACKET],
    data: &[u8], seq: u16, max_packet: usize,
) -> Result<&'a [u8], Error> {
    if !(OUT_HEADER_LEN..=MAX_IN_PACKET).contains(&max_packet) {
        return Err(Error::Datagram);
    }
    let header = encode_header(data.len(), seq)?;
    let payload = data.len().min(max_packet - OUT_HEADER_LEN);
    let length = OUT_HEADER_LEN + payload;
    // Header encoding includes the required protocol zeros. Both ranges are
    // written before the initialized packet prefix is exposed to the sender.
    unsafe {
        let dst = storage.as_mut_ptr().cast::<u8>();
        core::ptr::copy_nonoverlapping(header.as_ptr(), dst, OUT_HEADER_LEN);
        core::ptr::copy_nonoverlapping(data.as_ptr(), dst.add(OUT_HEADER_LEN), payload);
        Ok(core::slice::from_raw_parts(dst, length))
    }
}

#[cfg(test)]
mod first_packet_tests {
    use super::*;
    use core::mem::MaybeUninit;

    #[test]
    fn first_ntb_packet_does_not_zero_unused_storage_and_initializes_every_sent_byte() {
        for length in [14, 30, 34, 128, 482, 483, 1514] {
            let data = vec![0x39; length];
            for mps in [30, 31, 32, 64, 512] {
                let mut storage = [MaybeUninit::new(0xa5); MAX_IN_PACKET];
                let packet = first_packet(&mut storage, &data, 17, mps).unwrap();
                let sent = OUT_HEADER_LEN + length.min(mps - OUT_HEADER_LEN);
                assert_eq!(packet.len(), sent);
                assert_eq!(&packet[..OUT_HEADER_LEN], &encode_header(length, 17).unwrap());
                assert_eq!(&packet[OUT_HEADER_LEN..], &data[..sent - OUT_HEADER_LEN]);
                // All bytes started initialized, and the unused tail must
                // retain that initialization: never read truly undefined data.
                assert!(storage[sent..].iter().all(|b| unsafe { b.assume_init() } == 0xa5), "no blanket NTB zero");
            }
        }
    }

    #[test]
    fn invalid_first_packet_never_changes_storage() {
        for (length, mps) in [(13, 512), (1519, 512), (60, 29), (60, 513)] {
            let mut storage = [MaybeUninit::new(0xa5); MAX_IN_PACKET];
            assert!(first_packet(&mut storage, &vec![0x39; length], 0, mps).is_err());
            assert!(storage.iter().all(|b| unsafe { b.assume_init() } == 0xa5));
        }
    }
}
const NTH: &[u8; 4] = b"NCMH";
const NDP: &[u8; 4] = b"NCM0";

// Six maximum frames, pointer table/terminator and worst payload alignment fit.
const _: () = assert!(
    12 + 8 + 4 * (MAX_OUT_DATAGRAMS + 1) + MAX_OUT_DATAGRAMS * (MAX_FRAME + 3) <= MAX_OUT_NTB
);

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Header,
    PointerTable,
    Datagram,
    TooManyDatagrams,
    #[cfg(test)]
    OutputTooSmall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Datagram {
    start: u16,
    end: u16,
}

/// Validated offsets into ONE retained NTB, in original NDP order.
#[derive(Debug, PartialEq, Eq)]
pub struct Datagrams {
    entries: [Datagram; MAX_OUT_DATAGRAMS],
    count: u8,
    // Valid datagrams beyond the count the host was told, dropped.
    excess: u8,
}

impl Datagrams {
    pub const EMPTY: Self = Self {
        entries: [Datagram { start: 0, end: 0 }; MAX_OUT_DATAGRAMS],
        count: 0,
        excess: 0,
    };

    pub fn len(&self) -> usize {
        self.count as usize
    }

    /// Valid datagrams after the first MAX_OUT_DATAGRAMS, not delivered.
    pub fn excess(&self) -> usize {
        self.excess as usize
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn range(&self, index: usize) -> Option<core::ops::Range<usize>> {
        if index >= self.len() {
            return None;
        }
        let entry = self.entries[index];
        Some(usize::from(entry.start)..usize::from(entry.end))
    }

    // Test helper; the firmware copies through Receiver::read_packet.
    #[cfg(test)]
    /// Copy only the selected validated slice; no output mutation on error.
    pub fn copy(&self, index: usize, ntb: &[u8], output: &mut [u8]) -> Result<usize, Error> {
        let data = ntb
            .get(self.range(index).ok_or(Error::Datagram)?)
            .ok_or(Error::Datagram)?;
        if output.len() < data.len() {
            return Err(Error::OutputTooSmall);
        }
        output[..data.len()].copy_from_slice(data);
        Ok(data.len())
    }
}

fn word(data: &[u8], at: usize) -> usize {
    u16::from_le_bytes([data[at], data[at + 1]]) as usize
}

pub fn parse(ntb: &[u8]) -> Result<Datagrams, Error> {
    if ntb.len() < 12 || ntb.len() > MAX_OUT_NTB || &ntb[..4] != NTH || word(ntb, 4) != 12 {
        return Err(Error::Header);
    }
    // A zero block length means a short transfer, below the advertised size, ends the NTB
    // (NCM 1.0, 3.2.1).
    let block = match word(ntb, 8) {
        0 if ntb.len() < OUT_NTB_ADVERTISED => ntb.len(),
        0 => return Err(Error::Header),
        length => length,
    };
    if !(12..=ntb.len()).contains(&block) {
        return Err(Error::Header);
    }
    let ndp = word(ntb, 10);
    if ndp == 0 {
        return Ok(Datagrams::EMPTY);
    }
    if ndp < 12 || !ndp.is_multiple_of(4) || ndp + 12 > block || &ntb[ndp..ndp + 4] != NDP {
        return Err(Error::PointerTable);
    }
    let table_len = word(ntb, ndp + 4);
    if table_len < 12
        || !table_len.is_multiple_of(4)
        || ndp + table_len > block
        || word(ntb, ndp + 6) != 0
    {
        return Err(Error::PointerTable);
    }
    let table_end = ndp + table_len;
    let mut result = Datagrams::EMPTY;
    let mut terminated = false;
    let first = ndp + 8;
    for at in (first..table_end).step_by(4) {
        let index = word(ntb, at);
        let length = word(ntb, at + 2);
        if index == 0 && length == 0 {
            // What follows the terminator is not a datagram (the C firmware ignored it too).
            terminated = true;
            break;
        }
        // Any start is taken: the alignment the device advertises is
        // a hint, and hosts read the spec differently.
        if index < 12 || !(14..=MAX_FRAME).contains(&length) {
            return Err(Error::Datagram);
        }
        let end = index + length;
        if end > block || (index < table_end && end > ndp) {
            return Err(Error::Datagram);
        }
        if (at - first) / 4 >= MAX_TABLE_DATAGRAMS {
            return Err(Error::TooManyDatagrams);
        }
        if result.len() == MAX_OUT_DATAGRAMS {
            // A host that packs more than it was told: deliver the first ones and count the
            // rest, rather than lose the whole NTB. The rest is never read: only its bounds
            // are checked.
            result.excess += 1;
            continue;
        }
        // Delivered datagrams must not share bytes. They are compared with the entries already
        // kept here, not read again from the table: this runs for every datagram, and with
        // 64-byte frames the frame path has no time to spare.
        for previous in &result.entries[..result.len()] {
            if index < usize::from(previous.end) && end > usize::from(previous.start) {
                return Err(Error::Datagram);
            }
        }
        let slot = result.len();
        result.entries[slot] = Datagram {
            start: index as u16,
            end: end as u16,
        };
        result.count += 1;
    }
    if !terminated {
        return Err(Error::PointerTable);
    }
    Ok(result)
}

/// Align the Ethernet payload (after its 14-byte header), not its MAC header,
/// to four bytes. NTH+NDP use 28 bytes plus two pad.
pub fn encode_header(length: usize, sequence: u16) -> Result<[u8; OUT_HEADER_LEN], Error> {
    if !(14..=MAX_FRAME).contains(&length) {
        return Err(Error::Datagram);
    }
    let mut header = [0u8; OUT_HEADER_LEN];
    header[..4].copy_from_slice(NTH);
    header[4..6].copy_from_slice(&12u16.to_le_bytes());
    header[6..8].copy_from_slice(&sequence.to_le_bytes());
    header[8..10].copy_from_slice(&((OUT_HEADER_LEN + length) as u16).to_le_bytes());
    header[10..12].copy_from_slice(&12u16.to_le_bytes());
    header[12..16].copy_from_slice(NDP);
    header[16..18].copy_from_slice(&16u16.to_le_bytes());
    header[20..22].copy_from_slice(&(OUT_HEADER_LEN as u16).to_le_bytes());
    header[22..24].copy_from_slice(&(length as u16).to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(ntb: &[u8], output: &mut [u8]) -> Result<Option<usize>, Error> {
        let slices = parse(ntb)?;
        if slices.len() == 0 {
            return Ok(None);
        }
        slices.copy(0, ntb, output).map(Some)
    }

    fn put(ntb: &mut [u8], offset: usize, value: usize) {
        ntb[offset..offset + 2].copy_from_slice(&(value as u16).to_le_bytes());
    }

    fn valid(length: usize) -> Vec<u8> {
        let mut ntb = vec![0; OUT_HEADER_LEN + length];
        ntb[..4].copy_from_slice(NTH);
        put(&mut ntb, 4, 12);
        let block = ntb.len();
        put(&mut ntb, 8, block);
        put(&mut ntb, 10, 12);
        ntb[12..16].copy_from_slice(NDP);
        put(&mut ntb, 16, 16);
        put(&mut ntb, 20, OUT_HEADER_LEN);
        put(&mut ntb, 22, length);
        for (i, byte) in ntb[OUT_HEADER_LEN..].iter_mut().enumerate() {
            *byte = (i * 17) as u8;
        }
        ntb
    }

    #[test]
    fn exact_frame_boundaries() {
        for n in [14, 60, 64, 482, 512, 994, 1514] {
            let ntb = valid(n);
            let mut out = [0xa5; MAX_FRAME];
            assert_eq!(decode(&ntb, &mut out), Ok(Some(n)));
            assert_eq!(&out[..n], &ntb[OUT_HEADER_LEN..]);
            assert!(out[n..].iter().all(|b| *b == 0xa5));
        }
    }

    #[test]
    fn encoded_headers_match_advertised_profile_and_roundtrip() {
        for length in [14, 60, 482, 994, 1514, 1518] {
            let header = encode_header(length, 65535).unwrap();
            assert_eq!(word(&header, 6), 65535);
            assert_eq!((word(&header, 20) + 14) % 4, 0);
            assert_eq!(word(&header, 8), OUT_HEADER_LEN + length);
            assert_eq!(&header[24..], &[0; 6]);
            let mut ntb = header.to_vec();
            ntb.extend((0..length).map(|i| (i * 17) as u8));
            let mut output = [0; MAX_FRAME];
            assert_eq!(decode(&ntb, &mut output), Ok(Some(length)));
            assert_eq!(&output[..length], &ntb[OUT_HEADER_LEN..]);
        }
        for length in [0, 13, 1519, usize::MAX] {
            assert_eq!(encode_header(length, 0), Err(Error::Datagram));
        }
    }

    #[test]
    fn undersized_destination_never_changes_output() {
        let mut out = [0xa5; 63];
        assert_eq!(decode(&valid(64), &mut out), Err(Error::OutputTooSmall));
        assert_eq!(out, [0xa5; 63]);
    }

    #[test]
    fn every_truncation_is_rejected_before_copy() {
        let ntb = valid(64);
        for end in 0..ntb.len() {
            let mut out = [0xa5; MAX_FRAME];
            assert!(decode(&ntb[..end], &mut out).is_err(), "end={end}");
            assert_eq!(out, [0xa5; MAX_FRAME]);
        }
    }

    #[test]
    fn invalid_headers_pointers_lengths_and_overlap_never_copy() {
        for (offset, value) in [
            (4, 11),
            (8, 11),
            (8, 65535),
            (10, 8),
            (10, 13),
            (10, 65532),
            (16, 11),
            (16, 13),
            (16, 65532),
            (18, 12),
            (20, 0),
            (20, 8),
            (20, 12),
            (20, 65532),
            (22, 0),
            (22, 13),
            (22, 65535),
            (24, 28),
            (26, 14),
        ] {
            let mut ntb = valid(64);
            put(&mut ntb, offset, value);
            let mut out = [0xa5; MAX_FRAME];
            assert!(
                decode(&ntb, &mut out).is_err(),
                "offset={offset}, value={value}"
            );
            assert_eq!(out, [0xa5; MAX_FRAME]);
        }
    }

    #[test]
    fn missing_terminator_and_unadvertised_fcs_are_rejected() {
        let mut ntb = valid(64);
        put(&mut ntb, 16, 12);
        assert_eq!(decode(&ntb, &mut [0; MAX_FRAME]), Err(Error::PointerTable));
        let mut ntb = valid(64);
        ntb[15] = b'1';
        assert_eq!(decode(&ntb, &mut [0; MAX_FRAME]), Err(Error::PointerTable));
    }

    #[test]
    fn overlapping_datagrams_are_rejected_before_any_copy() {
        let mut ntb = valid(68);
        put(&mut ntb, 16, 20);
        put(&mut ntb, 20, 34);
        put(&mut ntb, 22, 64);
        put(&mut ntb, 24, 34);
        put(&mut ntb, 26, 14);
        ntb[28..32].fill(0);
        let mut out = [0xa5; MAX_FRAME];
        assert_eq!(decode(&ntb, &mut out), Err(Error::Datagram));
        assert_eq!(out, [0xa5; MAX_FRAME]);
    }

    #[test]
    fn empty_ntbs_and_usb_tail_padding_do_not_escape_bounds() {
        let mut ntb = valid(64);
        put(&mut ntb, 10, 0);
        assert_eq!(decode(&ntb, &mut []), Ok(None));
        let mut ntb = valid(64);
        ntb[20..28].fill(0);
        assert_eq!(decode(&ntb, &mut []), Ok(None));
        let mut ntb = valid(64);
        ntb.extend_from_slice(&[0xff; 7]);
        let mut out = [0; MAX_FRAME];
        assert_eq!(decode(&ntb, &mut out), Ok(Some(64)));
    }

    #[test]
    fn systematic_single_byte_mutations_never_panic_or_modify_on_error() {
        let good = valid(64);
        for at in 0..OUT_HEADER_LEN {
            for value in 0..=255 {
                let mut ntb = good.clone();
                ntb[at] = value;
                let mut out = [0xa5; 63];
                if decode(&ntb, &mut out).is_err() {
                    assert_eq!(out, [0xa5; 63]);
                }
            }
        }
    }
    fn batch(lengths: &[usize]) -> (Vec<u8>, Vec<Vec<u8>>) {
        let table_len = 8 + 4 * (lengths.len() + 1);
        let mut bytes = vec![0; 12 + table_len];
        bytes[..4].copy_from_slice(NTH);
        put(&mut bytes, 4, 12);
        put(&mut bytes, 10, 12);
        bytes[12..16].copy_from_slice(NDP);
        put(&mut bytes, 16, table_len);
        let mut frames = Vec::new();
        for (i, &length) in lengths.iter().enumerate() {
            while (bytes.len() + 14) % 4 != 0 {
                bytes.push(0xcc);
            }
            let start = bytes.len();
            let data: Vec<_> = (0..length).map(|n| (i * 53 + n * 29) as u8).collect();
            bytes.extend_from_slice(&data);
            put(&mut bytes, 20 + 4 * i, start);
            put(&mut bytes, 22 + 4 * i, length);
            frames.push(data);
        }
        let block = bytes.len();
        put(&mut bytes, 8, block);
        (bytes, frames)
    }

    #[test]
    fn batching_one_through_six_and_six_maximum_frames_are_exact() {
        for count in 1..=6 {
            for length in [14, 60, 128, 512, 1514] {
                let (bytes, frames) = batch(&vec![length; count]);
                assert!(bytes.len() <= MAX_OUT_NTB);
                let parsed = parse(&bytes).unwrap();
                assert_eq!(parsed.len(), count);
                for (i, frame) in frames.iter().enumerate() {
                    let mut out = [0xa5; MAX_FRAME + 8];
                    assert_eq!(parsed.copy(i, &bytes, &mut out), Ok(length));
                    assert_eq!(&out[..length], frame);
                    assert!(out[length..].iter().all(|b| *b == 0xa5));
                }
            }
        }
        assert!(core::mem::size_of::<Datagrams>() <= 28);
    }

    #[test]
    fn batching_mixed_sizes_and_ndp_order_not_physical_order_are_preserved() {
        let (mut bytes, frames) = batch(&[14, 1514, 128, 512, 60, 994]);
        let first = bytes[20..24].to_vec();
        let last = bytes[40..44].to_vec();
        bytes[20..24].copy_from_slice(&last);
        bytes[40..44].copy_from_slice(&first);
        let parsed = parse(&bytes).unwrap();
        for (slot, expected) in [5, 1, 2, 3, 4, 0].into_iter().enumerate() {
            let mut out = [0; MAX_FRAME];
            let n = parsed.copy(slot, &bytes, &mut out).unwrap();
            assert_eq!(&out[..n], frames[expected]);
        }
    }

    #[test]
    fn a_seventh_datagram_is_counted_not_delivered_and_an_oversized_ntb_is_rejected() {
        let (bytes, _) = batch(&[14; 7]);
        let parsed = parse(&bytes).unwrap();
        assert_eq!((parsed.len(), parsed.excess()), (MAX_OUT_DATAGRAMS, 1));
        // A counted entry is never read: overlapping a delivered one does not refuse the NTB,
        // but its bounds are still checked.
        let mut overlapping = bytes.clone();
        let first_start = word(&overlapping, 20);
        put(&mut overlapping, 44, first_start);
        assert_eq!(parse(&overlapping).unwrap().excess(), 1);
        let mut outside = bytes.clone();
        put(&mut outside, 44, 8);
        assert_eq!(parse(&outside), Err(Error::Datagram));
        let (bytes, _) = batch(&[14; MAX_TABLE_DATAGRAMS]);
        assert_eq!(parse(&bytes).unwrap().excess(), MAX_TABLE_DATAGRAMS - MAX_OUT_DATAGRAMS);
        let (bytes, _) = batch(&[14; MAX_TABLE_DATAGRAMS + 1]);
        assert_eq!(parse(&bytes), Err(Error::TooManyDatagrams));
        let (mut bytes, _) = batch(&[128]);
        bytes.resize(MAX_OUT_NTB + 1, 0);
        assert_eq!(parse(&bytes), Err(Error::Header));
    }

    #[test]
    fn batching_every_truncation_of_six_maximum_frames_is_rejected() {
        let (bytes, _) = batch(&[MAX_FRAME; 6]);
        for end in 0..bytes.len() {
            assert!(parse(&bytes[..end]).is_err(), "end={end}");
        }
    }

    #[test]
    fn entries_after_the_terminator_are_ignored_and_a_zero_block_length_uses_the_transfer() {
        // Six entries at 20..44: zero the fifth, and the sixth follows the terminator.
        let (mut bytes, _) = batch(&[128; 6]);
        put(&mut bytes, 36, 0);
        put(&mut bytes, 38, 0);
        assert_eq!(parse(&bytes).unwrap().len(), 4);
        let (mut bytes, frames) = batch(&[128, 200]);
        put(&mut bytes, 8, 0);
        let parsed = parse(&bytes).unwrap();
        let mut out = [0; MAX_FRAME];
        assert_eq!(parsed.copy(1, &bytes, &mut out), Ok(frames[1].len()));
        // Only a transfer shorter than the advertised size may leave the length out.
        bytes.resize(OUT_NTB_ADVERTISED, 0);
        assert_eq!(parse(&bytes), Err(Error::Header));
    }

    #[test]
    fn batching_invalid_sixth_or_terminator_cannot_publish_valid_prefix() {
        let (valid, _) = batch(&[128; 6]);
        for (offset, value) in [
            (40, 0),
            (40, 65534),
            (40, 13),
            (42, 0),
            (42, 1515),
            (44, 30),
            (46, 14),
            (18, 12),
            (16, 32),
        ] {
            let mut bad = valid.clone();
            put(&mut bad, offset, value);
            assert!(parse(&bad).is_err(), "offset={offset}/value={value}");
        }
        // Valid sixth bounds but same bytes as first: pairwise overlap.
        let mut bad = valid;
        let first_start = word(&bad, 20);
        put(&mut bad, 40, first_start);
        assert_eq!(parse(&bad), Err(Error::Datagram));
    }

    #[test]
    fn batching_copy_bounds_never_mutate_the_destination_on_error() {
        let (bytes, _) = batch(&[14, 1514]);
        let parsed = parse(&bytes).unwrap();
        let mut out = [0x5a; 13];
        for index in [0, 1, 2, usize::MAX] {
            assert!(parsed.copy(index, &bytes, &mut out).is_err());
            assert_eq!(out, [0x5a; 13]);
        }
        let mut out = [0x5a; MAX_FRAME];
        assert!(parsed.copy(1, &bytes[..40], &mut out).is_err());
        assert_eq!(out, [0x5a; MAX_FRAME]);
    }

    #[test]
    fn batching_exact_capacity_padding_and_empty_layout_are_bounded() {
        let (mut bytes, frames) = batch(&[MAX_FRAME; 6]);
        bytes.resize(MAX_OUT_NTB, 0xab); // USB tail beyond wBlockLength, ignored.
        let parsed = parse(&bytes).unwrap();
        let mut out = [0; MAX_FRAME];
        assert_eq!(parsed.copy(5, &bytes, &mut out), Ok(MAX_FRAME));
        assert_eq!(out.as_slice(), frames[5]);
        let (empty, _) = batch(&[]);
        assert_eq!(parse(&empty).unwrap().len(), 0);
        assert_eq!(
            Datagrams::EMPTY.copy(0, &empty, &mut out),
            Err(Error::Datagram)
        );
    }

    #[test]
    fn a_datagram_may_start_at_any_offset() {
        for pad in 0..4 {
            let (mut bytes, frames) = batch(&[60]);
            let start = word(&bytes, 20);
            bytes.splice(start..start, core::iter::repeat_n(0xcc, pad));
            put(&mut bytes, 20, start + pad);
            let block = bytes.len();
            put(&mut bytes, 8, block);
            let parsed = parse(&bytes).unwrap();
            let mut out = [0; MAX_FRAME];
            assert_eq!(parsed.copy(0, &bytes, &mut out), Ok(60), "pad={pad}");
            assert_eq!(&out[..60], frames[0].as_slice());
        }
    }
}

/// IN NTB layout: NTH16, one fixed NDP16 table, then four-byte-aligned frames.
#[repr(C, align(4))]
pub struct TransmitNtb {
    storage:[u8;MAX_IN_NTB],
    length:usize,
    count:usize,
    payload:usize,
    // The host's bounds when this NTB was started (SET_NTB_INPUT_SIZE), capped at the device's.
    limit:InLimit,
    // The host's size uncapped: its transfer ends there, or at a short or zero-length packet.
    window:usize,
}
impl TransmitNtb {
    /// Bytes before the first frame: NTH16, NDP16 and its pointer table with the null entry.
    pub const HEADER:usize=12+8+4*(MAX_IN_DATAGRAMS+1);
    /// An NTB that takes no frame until `reset` starts it.
    pub const fn new()->Self {Self {storage:[0;MAX_IN_NTB],length:0,count:0,payload:0,limit:InLimit::MAX,window:MAX_IN_NTB}}
    /// Drops the frames; the NTB takes none until `reset`.
    pub fn clear(&mut self) {self.length=0;self.count=0;self.payload=0;}
    /// Whether the NTB holds no frame.
    pub fn is_empty(&self)->bool {self.count==0}
    /// Frames in the NTB.
    pub fn count(&self)->usize {self.count}
    /// Frame bytes in the NTB, without headers or padding.
    pub fn payload_bytes(&self)->usize {self.payload}
    /// The host's NTB size this NTB was started with, as asked: a transfer shorter than it
    /// that ends on a packet boundary needs a zero-length packet.
    pub fn limit(&self)->usize {self.window}
    /// Whether a frame of `length` bytes (14 to `MAX_FRAME`) still fits within the host's bounds.
    pub fn fits(&self,length:usize)->bool {
        (14..=MAX_FRAME).contains(&length) && self.count<self.limit.datagrams
            && self.length.max(Self::HEADER)+((length+3)&!3)<=self.limit.bytes
    }
    /// Start an NTB within the host's bounds (2048 bytes at least), capped at the device's.
    pub fn reset(&mut self,sequence:u16,limit:InLimit) {
        self.clear();self.length=Self::HEADER;
        self.limit=InLimit {bytes:limit.bytes.min(MAX_IN_NTB),datagrams:limit.datagrams.min(MAX_IN_DATAGRAMS)};
        self.window=limit.bytes;
        let h=&mut self.storage[..Self::HEADER];h.fill(0);
        h[..4].copy_from_slice(NTH);h[4..6].copy_from_slice(&12u16.to_le_bytes());
        h[6..8].copy_from_slice(&sequence.to_le_bytes());h[8..10].copy_from_slice(&(Self::HEADER as u16).to_le_bytes());h[10..12].copy_from_slice(&12u16.to_le_bytes());
        h[12..16].copy_from_slice(NDP);h[16..18].copy_from_slice(&((Self::HEADER-12) as u16).to_le_bytes());
    }
    /// Appends a frame, padded to four bytes; false if it does not fit or the NTB is not started.
    pub fn push(&mut self,frame:&[u8])->bool {
        if !self.fits(frame.len()) || self.length==0 {return false;}
        let start=self.length;let end=start+frame.len();let padded=start+((frame.len()+3)&!3);
        self.storage[start..end].copy_from_slice(frame);self.storage[end..padded].fill(0);
        let entry=20+self.count*4;
        self.storage[entry..entry+2].copy_from_slice(&(start as u16).to_le_bytes());
        self.storage[entry+2..entry+4].copy_from_slice(&(frame.len() as u16).to_le_bytes());
        self.length=padded;self.count+=1;self.payload+=frame.len();
        self.storage[8..10].copy_from_slice(&(self.length as u16).to_le_bytes());true
    }
    /// The NTB as sent: headers, frames and padding.
    pub fn bytes(&self)->&[u8] {&self.storage[..self.length]}
}

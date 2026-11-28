//! The settings codec and store on an in-memory page backend; page selection and saving
//! are the firmware's code.
use crate::settings::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    Io,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cut {
    None,
    BeforeErase,
    AfterErase,
    Word(usize),
    VerifyRead,
    AfterVerify,
    Mismatch,
    WrongPolicy,
    WrongGeneration,
}
#[derive(Clone)]
struct Memory {
    pages: [[u8; PAGE_SIZE]; 2],
    calls: Vec<(&'static str, Slot)>,
    reads: usize,
    fail_read: Option<usize>,
    cut: Cut,
    programmed: bool,
}
impl Memory {
    fn blank() -> Self {
        Self {
            pages: [[0xff; PAGE_SIZE]; 2],
            calls: Vec::new(),
            reads: 0,
            fail_read: None,
            cut: Cut::None,
            programmed: false,
        }
    }
    fn reboot(&self) -> Self {
        Self {
            pages: self.pages,
            ..Self::blank()
        }
    }
    fn reset_calls(&mut self) {
        self.calls.clear();
        self.reads = 0;
        self.programmed = false;
    }
    fn mutations(&self) -> Vec<(&'static str, Slot)> {
        self.calls
            .iter()
            .copied()
            .filter(|(op, _)| *op != "read")
            .collect()
    }
}
impl Backend for Memory {
    type Error = Fault;
    fn read(&mut self, slot: Slot, page: &mut [u8; PAGE_SIZE]) -> Result<(), Fault> {
        self.calls.push(("read", slot));
        self.reads += 1;
        if self.fail_read == Some(self.reads)
            || self.fail_read == Some(0)
            || (self.programmed && self.cut == Cut::VerifyRead)
        {
            return Err(Fault::Io);
        }
        page.copy_from_slice(&self.pages[slot.index()]);
        if self.programmed && self.cut == Cut::AfterVerify {
            return Err(Fault::Io);
        }
        Ok(())
    }
    fn erase(&mut self, slot: Slot) -> Result<(), Fault> {
        self.calls.push(("erase", slot));
        if self.cut == Cut::BeforeErase {
            return Err(Fault::Io);
        }
        self.pages[slot.index()].fill(0xff);
        if self.cut == Cut::AfterErase {
            return Err(Fault::Io);
        }
        Ok(())
    }
    fn program(&mut self, slot: Slot, page: &[u8; PAGE_SIZE]) -> Result<(), Fault> {
        self.calls.push(("program", slot));
        self.programmed = true;
        for n in 0..=PAGE_SIZE / 4 {
            if self.cut == Cut::Word(n) {
                return Err(Fault::Io);
            }
            if n == PAGE_SIZE / 4 {
                break;
            }
            for i in n * 4..n * 4 + 4 {
                assert_eq!(
                    self.pages[slot.index()][i] & page[i],
                    page[i],
                    "program needs erase"
                );
                self.pages[slot.index()][i] &= page[i];
            }
        }
        if self.cut == Cut::Mismatch {
            self.pages[slot.index()][255] = 0;
        }
        if matches!(self.cut, Cut::WrongPolicy | Cut::WrongGeneration) {
            let PageState::Valid(mut record) = decode(&self.pages[slot.index()]) else {
                panic!()
            };
            if self.cut == Cut::WrongPolicy {
                record.policy = policy(0);
            } else {
                record.generation += 1;
            }
            encode(record, &mut self.pages[slot.index()]).unwrap();
        }
        Ok(())
    }
}
fn policy(bits: u8) -> Policy {
    Policy::new([
        ((bits & 1) << 1) | ((bits & 2) << 1),
        (bits >> 2) & 1,
        (bits >> 3) & 1,
    ])
    .unwrap()
}
fn record(generation: u32, policy: Policy) -> Record {
    Record { generation, policy }
}
fn page(generation: u32, policy: Policy) -> [u8; PAGE_SIZE] {
    let mut page = [0; PAGE_SIZE];
    encode(record(generation, policy), &mut page).unwrap();
    page
}
fn loaded(memory: &mut Memory) -> Store {
    let mut store = Store::new();
    store.load(memory).unwrap();
    memory.reset_calls();
    store
}
// The composition name the variant stores its settings under, written out here rather than
// taken from the code.
const COMPOSITION_NAME: &[u8] = if !cfg!(switching) {
    if cfg!(feature = "t1s") {
        b"bridge_spi_t1s"
    } else if cfg!(feature = "10base-t") {
        b"bridge_internal"
    } else {
        b"bridge_rmii_t1l"
    }
} else if cfg!(feature = "10base-t") {
    b"switch_internal_t1s"
} else {
    b"switch_t1l_t1s"
};
fn re_crc(page: &mut [u8; PAGE_SIZE]) {
    let mut input=(52u32 | 9<<16).to_le_bytes().to_vec();
    input.extend_from_slice(COMPOSITION_NAME);input.extend_from_slice(&page[..68]);
    page[68..72].copy_from_slice(&crc32(&input).to_le_bytes());
}

#[test]
fn crc_and_exact_little_endian_golden_page() {
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(crc32(b""), 0);
    let page = page(1, Policy::DEFAULT);
    assert_eq!(&page[..8], b"2CFG\x09\0\0\0");
    assert_eq!(&page[8..12], &crc32(COMPOSITION_NAME).to_le_bytes());
    #[cfg(all(switching, not(feature = "10base-t")))]
    assert_eq!(&page[8..12], b"\xf8\xdd\x5b\x6e");
    assert_eq!(&page[12..16], b"\x01\0\0\0");
    assert_eq!(&page[16..68],&Policy::DEFAULT.config().0);
    assert!(page[72..].iter().all(|b|*b==0xff));
    assert_eq!(decode(&page),PageState::Valid(record(1,Policy::DEFAULT)));
    assert_eq!(DESIGN_ADDRESSES,[0x0802_f000,0x0802_f100]);
    assert_eq!(
        encode(record(0, Policy::DEFAULT), &mut [0; PAGE_SIZE]),
        Err(())
    );
}

#[test]
fn old_policy_constructor_stays_restricted_but_the_config_preserves_unapplied_fields() {
    for a in 0..=255u8 {
        for b in 0..=3u8 {
            for c in 0..=3u8 {
                assert_eq!(
                    Policy::new([a, b, c]).is_some(),
                    a & !6 == 0 && b & !1 == 0 && c & !1 == 0
                );
            }
        }
    }
    let mut distinct = Vec::new();
    for bits in 0..16 {
        let p = policy(bits);
        distinct.push(p);
        assert_eq!(decode(&page(42, p)), PageState::Valid(record(42, p)));
        let mut m = Memory::blank();
        let mut store = loaded(&mut m);
        store.set_policy(p);
        assert_eq!(
            store.save(&mut m),
            Ok(Saved::Written {
                slot: Slot::A,
                generation: 1
            })
        );
        assert_eq!(loaded(&mut m.reboot()).policy(), p);
    }
    distinct.sort_by_key(|p| p.masks());
    distinct.dedup();
    assert_eq!(distinct.len(), 16);
    // Any stored config byte is accepted on load; fields are checked when applied.
    for offset in 16..68 {
        let mut p=page(42,Policy::DEFAULT);p[offset]=0x80;re_crc(&mut p);
        assert!(matches!(decode(&p),PageState::Valid(_)));
    }
}

#[test]
fn page_classification_including_blank_words_and_ignored_tail_padding() {
    assert_eq!(decode(&[0xff; PAGE_SIZE]), PageState::Blank);
    assert_eq!(decode(&[0; PAGE_SIZE]), PageState::Blank);
    for offset in 0..PAGE_SIZE {
        let mut p = page(1, Policy::DEFAULT);
        p[offset] ^= 0x80;
        assert_eq!(
            decode(&p),
            if offset < 4 {
                PageState::Foreign
            } else if offset < 12 {
                if offset>=8 {PageState::CompositionMismatch}else{PageState::SchemaMismatch}
            } else if offset<72 {
                PageState::Corrupt
            } else {PageState::Valid(record(1,Policy::DEFAULT))}
        );
    }
    let mut p = page(1, Policy::DEFAULT);
    p[12..16].fill(0);
    re_crc(&mut p);
    assert_eq!(decode(&p), PageState::Valid(record(0,Policy::DEFAULT)));
}

#[test]
fn blank_defaults_are_unsaved_and_alternation_preserves_previous_active() {
    let mut m = Memory::blank();
    let mut store = loaded(&mut m);
    assert_eq!(
        store.status().selection,
        Selection::Defaults(DefaultReason::Blank)
    );
    assert_eq!(store.policy(), Policy::DEFAULT);
    assert!(store.unsaved());
    for n in 1..=5 {
        store.set_policy(policy(n));
        let target = if n % 2 == 1 { Slot::A } else { Slot::B };
        let old_other = m.pages[target.other_for_test().index()];
        assert_eq!(
            store.save(&mut m),
            Ok(Saved::Written {
                slot: target,
                generation: u32::from(n)
            })
        );
        assert_eq!(m.pages[target.other_for_test().index()], old_other);
        assert_eq!(m.mutations(), vec![("erase", target), ("program", target)]);
        assert_eq!(
            m.calls,
            vec![
                ("read", Slot::A),
                ("read", Slot::B),
                ("erase", target),
                ("program", target),
                ("read", target)
            ]
        );
        assert!(!store.unsaved());
        m.reset_calls();
    }
    assert_eq!(store.save(&mut m), Ok(Saved::Unchanged));
    assert_eq!(m.calls, vec![("read", Slot::A), ("read", Slot::B)]);
    // External loss is observed by the next save, never mistaken for unchanged.
    m.pages = [[0xff; PAGE_SIZE]; 2];
    m.reset_calls();
    assert_eq!(
        store.save(&mut m),
        Ok(Saved::Written {
            slot: Slot::A,
            generation: 1
        })
    );
}
trait Other {
    fn other_for_test(self) -> Self;
}
impl Other for Slot {
    fn other_for_test(self) -> Self {
        if self == Slot::A { Slot::B } else { Slot::A }
    }
}

#[test]
fn generations_equal_conflicting_ordered_and_max_without_wrap() {
    for (a, b, expected) in [
        (2, 3, Slot::B),
        (9, 3, Slot::A),
        (5, 5, Slot::A),
        (u32::MAX, 1, Slot::A),
    ] {
        let mut m = Memory::blank();
        m.pages = [page(a, policy(1)), page(b, policy(1))];
        let store = loaded(&mut m);
        assert_eq!(
            store.status().selection,
            Selection::Active {
                slot: expected,
                generation: a.max(b)
            }
        );
        assert_eq!(store.saved(), policy(1));
    }
    let mut m = Memory::blank();
    m.pages = [page(8, policy(1)), page(8, policy(2))];
    let mut store = loaded(&mut m);
    assert_eq!(store.policy(),policy(1));assert!(!store.unsaved());
    assert_eq!(store.save(&mut m),Ok(Saved::Unchanged));assert!(m.mutations().is_empty());
    m.pages = [page(u32::MAX, policy(1)), page(1, policy(2))];
    store.rescan(&mut m).unwrap();
    store.set_policy(policy(1));
    assert_eq!(store.save(&mut m), Ok(Saved::Unchanged));
    store.set_policy(policy(2));
    assert_eq!(store.save(&mut m), Err(SaveError::GenerationExhausted));
    assert!(m.mutations().is_empty());
}

#[test]
fn rejected_images_are_replaced_only_in_the_inactive_slot() {
    let mut foreign = [0xff; PAGE_SIZE];
    foreign[..4].copy_from_slice(b"NOPE");
    let mut schema = page(1, policy(0));
    schema[4..8].copy_from_slice(&2u32.to_le_bytes());
    let mut composition = page(1, policy(0));
    composition[8] ^= 1;
    let mut incomplete = [0xff; PAGE_SIZE];
    incomplete[..4].copy_from_slice(b"JUNK");
    for protected in [foreign, schema, composition, incomplete] {
        for slot in Slot::ALL {
            let mut m = Memory::blank();
            m.pages[slot.index()] = protected;
            let other = slot.other_for_test();
            m.pages[other.index()] = page(7, policy(2));
            let mut store = loaded(&mut m);
            assert_eq!(store.policy(), policy(2));
            let active=m.pages[other.index()];
            assert_eq!(store.save(&mut m),Ok(Saved::Unchanged));assert!(m.mutations().is_empty());
            store.set_policy(policy(4));
            assert_eq!(store.save(&mut m),Ok(Saved::Written {slot,generation:8}));
            assert_eq!(m.pages[other.index()],active);
            assert_eq!(loaded(&mut m.reboot()).policy(),policy(4));
        }
    }
    let mut m = Memory::blank();
    m.pages[0] = page(8, policy(0));
    m.pages[0][20] ^= 1;
    let mut store = loaded(&mut m);
    assert_eq!(
        store.status().selection,
        Selection::Defaults(DefaultReason::Corrupt)
    );
    assert_eq!(
        store.save(&mut m),
        Ok(Saved::Written {
            slot: Slot::A,
            generation: 1
        })
    );
}

// With no page of its own, a firmware's first save keeps the newest page of the firmware
// it replaced, so that one finds its last settings when it comes back.
#[test]
fn a_first_save_keeps_the_newest_page_of_another_firmware() {
    let other = |generation| {
        let mut page = page(generation, policy(1));
        page[8] ^= 1;
        page
    };
    let mut schema = page(1, policy(0));
    schema[4..8].copy_from_slice(&2u32.to_le_bytes());
    let blank = [0xff; PAGE_SIZE];
    for (pages, target) in [
        ([other(5), other(4)], Slot::B),
        ([other(4), other(5)], Slot::A),
        ([other(1), blank], Slot::B),
        ([blank, other(1)], Slot::A),
        ([schema, other(3)], Slot::A),
        ([other(3), schema], Slot::B),
    ] {
        let mut m = Memory::blank();
        m.pages = pages;
        let mut store = loaded(&mut m);
        assert!(matches!(store.status().selection, Selection::Defaults(_)));
        assert_eq!(store.policy(), Policy::DEFAULT);
        store.set_policy(policy(2));
        assert_eq!(
            store.save(&mut m),
            Ok(Saved::Written {
                slot: target,
                generation: 1
            })
        );
        let kept = target.other_for_test();
        assert_eq!(m.pages[kept.index()], pages[kept.index()]);
        assert_eq!(loaded(&mut m.reboot()).policy(), policy(2));
    }
}

#[test]
fn any_scan_read_error_blocks_all_mutations_and_preserves_first_error() {
    for failed in [1, 2] {
        let mut m = Memory::blank();
        m.pages[0] = page(1, policy(2));
        m.fail_read = Some(failed);
        let mut store = Store::new();
        assert_eq!(
            store.load(&mut m),
            Err(ReadError {
                slot: Slot::ALL[failed - 1],
                source: Fault::Io
            })
        );
        assert_eq!(m.reads, 2);
        assert_eq!(store.policy(), Policy::DEFAULT);
        assert!(store.unsaved());
        assert_eq!(
            store.status().selection,
            Selection::Defaults(DefaultReason::ReadError)
        );
        assert_eq!(store.save(&mut m), Err(SaveError::RescanRequired));
        assert!(m.mutations().is_empty());
        m.fail_read = None;
        store.rescan(&mut m).unwrap();
        assert_eq!(store.policy(), Policy::DEFAULT); // rescan doesn't apply stored policy
        m.reset_calls();
        m.fail_read = Some(failed);
        assert!(matches!(store.save(&mut m), Err(SaveError::Read(_))));
        assert!(m.mutations().is_empty());
        assert!(store.unsaved());
    }
    let mut m = Memory::blank();
    m.fail_read = Some(0);
    let mut store = Store::new();
    assert_eq!(
        store.load(&mut m),
        Err(ReadError {
            slot: Slot::A,
            source: Fault::Io
        })
    );
    assert_eq!(store.status().pages, [PageKind::ReadError; 2]);
    assert_eq!(m.calls, vec![("read", Slot::A), ("read", Slot::B)]);
    assert_eq!(store.save(&mut m), Err(SaveError::RescanRequired));
    assert!(m.mutations().is_empty());
}

#[test]
fn readback_valid_but_wrong_policy_or_generation_never_confirms_success() {
    for cut in [Cut::WrongPolicy, Cut::WrongGeneration] {
        let mut m = Memory::blank();
        m.pages[0] = page(7, policy(3));
        let old = m.pages[0];
        let mut store = loaded(&mut m);
        store.set_policy(policy(12));
        m.cut = cut;
        assert_eq!(store.save(&mut m), Err(SaveError::VerifyMismatch));
        assert!(matches!(decode(&m.pages[1]), PageState::Valid(_)));
        assert_eq!(store.policy(), policy(12));
        assert!(store.unsaved());
        assert_eq!(
            store.status().selection,
            Selection::Active {
                slot: Slot::A,
                generation: 7
            }
        );
        assert_eq!(store.saved(), policy(3));
        assert_eq!(m.pages[0], old);
        assert!(store.status().needs_rescan);
        let calls = m.calls.len();
        assert_eq!(store.save(&mut m), Err(SaveError::RescanRequired));
        assert_eq!(m.calls.len(), calls);
    }
}

#[test]
fn failure_paths_keep_volatile_and_require_explicit_rescan_without_retry() {
    for cut in [
        Cut::BeforeErase,
        Cut::AfterErase,
        Cut::Word(0),
        Cut::Word(5),
        Cut::Word(64),
        Cut::VerifyRead,
        Cut::AfterVerify,
        Cut::Mismatch,
    ] {
        let mut m = Memory::blank();
        m.pages[0] = page(7, policy(3));
        let mut store = loaded(&mut m);
        store.set_policy(policy(12));
        m.cut = cut;
        let before_active = m.pages[0];
        let error = store.save(&mut m).unwrap_err();
        assert!(matches!(
            (cut, error),
            (
                Cut::BeforeErase | Cut::AfterErase,
                SaveError::Erase(Fault::Io)
            ) | (Cut::Word(_), SaveError::Program(Fault::Io))
                | (
                    Cut::VerifyRead | Cut::AfterVerify,
                    SaveError::VerifyRead(Fault::Io)
                )
                | (Cut::Mismatch, SaveError::VerifyMismatch)
        ));
        assert_eq!(m.pages[0], before_active);
        assert_eq!(store.policy(), policy(12));
        assert!(store.unsaved());
        assert!(store.status().needs_rescan);
        assert_eq!(
            store.status().selection,
            Selection::Active {
                slot: Slot::A,
                generation: 7
            }
        );
        assert_eq!(store.saved(), policy(3));
        let calls = m.calls.len();
        assert_eq!(store.save(&mut m), Err(SaveError::RescanRequired));
        assert_eq!(m.calls.len(), calls);
        m.cut = Cut::None;
        store.rescan(&mut m).unwrap();
        assert_eq!(store.policy(), policy(12));
        m.reset_calls();
        let result = store.save(&mut m).unwrap();
        if matches!(cut, Cut::Word(64) | Cut::VerifyRead | Cut::AfterVerify | Cut::Mismatch) {
            assert_eq!(result, Saved::Unchanged);
            assert!(m.mutations().is_empty());
        } else {
            assert!(matches!(result, Saved::Written { .. }));
        }
        assert!(!store.unsaved());
    }
}

#[test]
fn power_cut_at_every_word_and_erase_verify_boundaries_reboots_old_or_new_only() {
    let cuts = [
        Cut::BeforeErase,
        Cut::AfterErase,
        Cut::VerifyRead,
        Cut::AfterVerify,
    ]
    .into_iter()
    .chain((0..=64).map(Cut::Word));
    for cut in cuts {
        for first_save in [false, true] {
            let old = policy(3);
            let new = policy(12);
            let mut m = Memory::blank();
            if !first_save {
                m.pages = [page(7, old), page(6, policy(1))];
            }
            let mut store = loaded(&mut m);
            store.set_policy(new);
            m.cut = cut;
            let original_active = m.pages[0];
            assert!(store.save(&mut m).is_err(), "a cut cannot ACK {cut:?}");
            assert!(store.unsaved());
            assert!(store.status().needs_rescan);
            let target = if first_save { Slot::A } else { Slot::B };
            assert!(m.mutations().iter().all(|(_, slot)| *slot == target));
            if !first_save {
                assert_eq!(m.pages[0], original_active);
            }
            let reboot = loaded(&mut m.reboot());
            match reboot.status().selection {
                Selection::Active { generation, .. } => {
                    let saved = record(generation, reboot.saved());
                    assert!(
                        saved == record(if first_save { 1 } else { 8 }, new)
                            || (!first_save && saved == record(7, old)),
                        "{cut:?}"
                    );
                    assert_eq!(reboot.policy(), saved.policy);
                }
                Selection::Defaults(_) => {
                    assert!(first_save);
                    assert_eq!(reboot.policy(), Policy::DEFAULT);
                    assert!(reboot.unsaved());
                }
            }
        }
    }
}

#[test]
fn memory_sizes_and_unscanned_store_are_explicit() {
    let mut store = Store::new();
    let mut m = Memory::blank();
    assert_eq!(store.save(&mut m), Err(SaveError::RescanRequired));
    assert!(m.calls.is_empty());
    assert!(store.unsaved());
    println!(
        "native sizes: Policy={} Record={} PageState={} Selection={} Status={} Store={} page={} (no MCU stack claim)",
        core::mem::size_of::<Policy>(),
        core::mem::size_of::<Record>(),
        core::mem::size_of::<PageState>(),
        core::mem::size_of::<Selection>(),
        core::mem::size_of::<Status>(),
        core::mem::size_of::<Store>(),
        PAGE_SIZE
    );
}

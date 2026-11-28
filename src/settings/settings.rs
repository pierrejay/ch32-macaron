//! Settings in two alternating Flash pages: a save writes the page not in use, so the
//! previous settings survive a failed write. Every config byte is kept, used or not.
#[path = "stored_format.rs"]
pub(crate) mod format;
pub(crate) const PAGE_SIZE: usize = 256;
pub(crate) const RECORD_SIZE: usize = 72;
pub(crate) const DESIGN_ADDRESSES: [u32; 2] = format::ADDRESSES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy(format::Config);
impl Policy {
    pub const DEFAULT: Self = Self(format::Config::DEFAULT);
    // Only USB to either physical port and back; named modes use `with_mirrors` for the
    // full three-port policy.
    #[cfg(test)]
    pub fn new(masks: [u8; 3]) -> Option<Self> {
        (masks[0] & !6 == 0 && masks[1] & !1 == 0 && masks[2] & !1 == 0)
            .then_some(Self(format::Config::DEFAULT.with_switch(masks, [0; 3])))
    }
    pub fn with_mirrors(masks: [u8; 3], mirrors: [u8; 3]) -> Option<Self> {
        (masks.iter().all(|m| m & !7 == 0)
            && mirrors
                .iter()
                .enumerate()
                .all(|(i, m)| m & !(7 & !(1 << i)) == 0))
        .then_some(Self(format::Config::DEFAULT.with_switch(masks, mirrors)))
    }
    pub fn from_config(config: format::Config) -> Self {
        Self(config)
    }
    pub fn masks(self) -> [u8; 3] {
        self.0.switch().0
    }
    pub fn mirrors(self) -> [u8; 3] {
        self.0.switch().1
    }
    pub fn config(self) -> format::Config {
        self.0
    }
    pub fn with_switch(self, masks: [u8; 3], mirrors: [u8; 3]) -> Self {
        Self(self.0.with_switch(masks, mirrors))
    }
}
impl TryFrom<[u8; 3]> for Policy {
    type Error = ();
    fn try_from(masks: [u8; 3]) -> Result<Self, ()> {
        Self::with_mirrors(masks, [0; 3]).ok_or(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    A,
    B,
}
impl Slot {
    pub const ALL: [Self; 2] = [Self::A, Self::B];
    pub fn index(self) -> usize {
        match self {
            Self::A => 0,
            Self::B => 1,
        }
    }
    fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    pub generation: u32,
    pub policy: Policy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageState {
    Unread,
    ReadError,
    Blank,
    Foreign,
    SchemaMismatch,
    CompositionMismatch,
    Corrupt,
    Valid(Record),
}
// PageState without the record, so the cached status holds no 52-byte config per slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageKind {
    Unread,
    ReadError,
    Blank,
    Foreign,
    SchemaMismatch,
    CompositionMismatch,
    Corrupt,
    Valid,
}
impl PageKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Unread => "unacquired",
            Self::ReadError => "read-error",
            Self::Blank => "blank",
            Self::Foreign => "foreign",
            Self::SchemaMismatch => "schema-mismatch",
            Self::CompositionMismatch => "composition-mismatch",
            Self::Corrupt => "corrupt",
            Self::Valid => "valid",
        }
    }
}
impl PageState {
    fn kind(self) -> PageKind {
        match self {
            Self::Unread => PageKind::Unread,
            Self::ReadError => PageKind::ReadError,
            Self::Blank => PageKind::Blank,
            Self::Foreign => PageKind::Foreign,
            Self::SchemaMismatch => PageKind::SchemaMismatch,
            Self::CompositionMismatch => PageKind::CompositionMismatch,
            Self::Corrupt => PageKind::Corrupt,
            Self::Valid(_) => PageKind::Valid,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefaultReason {
    Unread,
    ReadError,
    Blank,
    Foreign,
    SchemaMismatch,
    CompositionMismatch,
    Corrupt,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Selection {
    Defaults(DefaultReason),
    // The selected config itself stays once, in the Store.
    Active { slot: Slot, generation: u32 },
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Status {
    pub pages: [PageKind; 2],
    pub selection: Selection,
    /// Writes wait for a successful scan to establish which slot is current.
    /// A failed write may have completed despite its reported error.
    pub needs_rescan: bool,
}

impl Status {
    pub fn health(self, unsaved: bool, pending: bool, exhausted: bool) -> crate::health::Health {
        use crate::health::Health as H;
        use DefaultReason::*;
        let reason = match self.selection {
            Selection::Defaults(reason) => Some(reason),
            _ => None,
        };
        if reason == Some(ReadError) {
            H::SettingsReadError
        } else if self.needs_rescan && !pending {
            H::StorageUnconfirmed
        } else if unsaved && exhausted {
            H::SettingsUnsaved
        } else {
            match reason {
                Some(SchemaMismatch) => H::VersionMismatch,
                Some(CompositionMismatch) => H::CompositionMismatch,
                Some(Corrupt | Foreign) => H::StoredRejected,
                _ if pending => H::AutosavePending,
                _ if unsaved => H::Defaults,
                _ => H::Saved,
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn crc32(bytes: &[u8]) -> u32 {
    format::crc32(bytes)
}
pub(crate) fn encode(record: Record, page: &mut [u8; PAGE_SIZE]) -> Result<(), ()> {
    if record.generation == 0 {
        return Err(());
    }
    format::encode(
        format::Image {
            generation: record.generation,
            config: record.policy.0,
        },
        page,
    );
    Ok(())
}
pub(crate) fn decode(page: &[u8; PAGE_SIZE]) -> PageState {
    let (state, image) = format::decode(page);
    match state {
        format::Load::Loaded => {
            let image = image.unwrap();
            PageState::Valid(Record {
                generation: image.generation,
                policy: Policy(image.config),
            })
        }
        format::Load::Blank => PageState::Blank,
        format::Load::SchemaMismatch => PageState::SchemaMismatch,
        format::Load::CompositionMismatch => PageState::CompositionMismatch,
        format::Load::Rejected => {
            if page[..4] == *b"2CFG" {
                PageState::Corrupt
            } else {
                PageState::Foreign
            }
        }
    }
}
fn select(pages: [PageState; 2]) -> (Selection, Policy) {
    use PageState::*;
    let defaults = |reason| (Selection::Defaults(reason), Policy::DEFAULT);
    let (slot, record) = match pages {
        [ReadError, _] | [_, ReadError] => return defaults(DefaultReason::ReadError),
        [Unread, _] | [_, Unread] => return defaults(DefaultReason::Unread),
        [Valid(a), Valid(b)] if b.generation > a.generation => (Slot::B, b),
        [Valid(a), _] => (Slot::A, a),
        [_, Valid(b)] => (Slot::B, b),
        _ => {
            return defaults(
                if let Some(reason) = pages.iter().rev().find_map(|page| match page {
                    SchemaMismatch => Some(DefaultReason::SchemaMismatch),
                    CompositionMismatch => Some(DefaultReason::CompositionMismatch),
                    _ => None,
                }) {
                    reason
                } else if pages.contains(&Foreign) {
                    DefaultReason::Foreign
                } else if pages.contains(&Corrupt) {
                    DefaultReason::Corrupt
                } else {
                    DefaultReason::Blank
                },
            );
        }
    };
    (
        Selection::Active {
            slot,
            generation: record.generation,
        },
        record.policy,
    )
}

/// Reads and writes address only the two settings pages.
/// A failed write may have changed its target; the previous page stays intact.
pub(crate) trait Backend {
    type Error;
    fn read(&mut self, slot: Slot, page: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error>;
    fn erase(&mut self, slot: Slot) -> Result<(), Self::Error>;
    fn program(&mut self, slot: Slot, page: &[u8; PAGE_SIZE]) -> Result<(), Self::Error>;
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReadError<E> {
    pub slot: Slot,
    pub source: E,
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SaveError<E> {
    RescanRequired,
    Read(ReadError<E>),
    GenerationExhausted,
    Erase(E),
    Program(E),
    VerifyRead(E),
    VerifyMismatch,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Saved {
    Unchanged,
    Written { slot: Slot, generation: u32 },
}

pub(crate) struct Store {
    volatile: Policy,
    saved: Policy,
    status: Status,
    /// Where a save goes when no page is this firmware's, set by each scan.
    first: Slot,
}
impl Store {
    pub const fn new() -> Self {
        Self {
            volatile: Policy::DEFAULT,
            saved: Policy::DEFAULT,
            status: Status {
                pages: [PageKind::Unread; 2],
                selection: Selection::Defaults(DefaultReason::Unread),
                needs_rescan: true,
            },
            first: Slot::A,
        }
    }
    #[inline(never)]
    pub fn policy(&self) -> Policy {
        self.volatile
    }
    pub fn set_policy(&mut self, policy: Policy) {
        self.volatile = policy;
    }
    pub const fn status(&self) -> Status {
        self.status
    }
    /// What boot applies: the selected page's config, or the defaults.
    pub fn saved(&self) -> Policy {
        self.saved
    }
    pub fn unsaved(&self) -> bool {
        self.status.needs_rescan
            || !matches!(self.status.selection, Selection::Active { .. })
            || self.saved != self.volatile
    }
    /// Scans both pages and makes the selected config the live one, as boot does.
    /// `rescan` alone never overwrites live edits.
    pub fn load<B: Backend>(&mut self, backend: &mut B) -> Result<(), ReadError<B::Error>> {
        let result = self.rescan(backend);
        self.volatile = self.saved;
        result
    }
    /// One copy for the boot reader and the runtime flash: a cold indirect call instead
    /// of a second specialization of the same scan.
    #[inline(never)]
    pub fn rescan<E>(&mut self, backend: &mut dyn Backend<Error = E>) -> Result<(), ReadError<E>> {
        let mut page = [0; PAGE_SIZE];
        let mut first = None;
        let mut pages = [PageState::Unread; 2];
        let mut others = [None; 2];
        for slot in Slot::ALL {
            pages[slot.index()] = match backend.read(slot, &mut page) {
                Ok(()) => {
                    others[slot.index()] = format::other_generation(&page);
                    decode(&page)
                }
                Err(source) => {
                    if first.is_none() {
                        first = Some(ReadError { slot, source });
                    }
                    PageState::ReadError
                }
            };
        }
        let (selection, saved) = select(pages);
        // With no page of our own, the first save spares the newest page another firmware
        // left, so that it finds its last settings when it comes back.
        self.first = match others {
            [Some(a), Some(b)] if b < a => Slot::B,
            [Some(_), None] => Slot::B,
            _ => Slot::A,
        };
        self.status = Status {
            pages: pages.map(PageState::kind),
            selection,
            needs_rescan: first.is_some(),
        };
        self.saved = saved;
        match first {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    /// Erase the newest page last. Unknown storage must be scanned first.
    pub fn erase<B: Backend>(&mut self, backend: &mut B) -> Result<(), SaveError<B::Error>> {
        if self.status.needs_rescan {
            self.rescan(backend).map_err(SaveError::Read)?;
        }
        let active = match self.status.selection {
            Selection::Active { slot, .. } => slot,
            _ => Slot::B,
        };
        self.status.needs_rescan = true;
        for slot in [active.other(), active] {
            backend.erase(slot).map_err(SaveError::Erase)?;
        }
        let mut page = [0; PAGE_SIZE];
        for slot in Slot::ALL {
            if let Err(error) = backend.read(slot, &mut page) {
                self.status.selection = Selection::Defaults(DefaultReason::ReadError);
                return Err(SaveError::VerifyRead(error));
            }
            // Only a blank page counts: a page another firmware wrote would load again under it.
            let state = decode(&page);
            if !matches!(state, PageState::Blank) {
                return Err(SaveError::VerifyMismatch);
            }
            self.status.pages[slot.index()] = state.kind();
        }
        self.status.selection = Selection::Defaults(DefaultReason::Blank);
        self.saved = Policy::DEFAULT;
        self.status.needs_rescan = false;
        // A stored MAC is next-boot intent; keep all running settings unchanged.
        self.volatile = Policy::from_config(self.volatile.config().with_mac([0; 8]));
        Ok(())
    }
    pub fn save<B: Backend>(&mut self, backend: &mut B) -> Result<Saved, SaveError<B::Error>> {
        if self.status.needs_rescan {
            return Err(SaveError::RescanRequired);
        }
        // Reconfirm both pages for THIS save, including the Unchanged path.
        self.rescan(backend).map_err(SaveError::Read)?;
        let (target, generation) = match self.status.selection {
            Selection::Active { .. } if self.saved == self.volatile => {
                return Ok(Saved::Unchanged);
            }
            Selection::Active { slot, generation } => (
                slot.other(),
                generation
                    .checked_add(1)
                    .ok_or(SaveError::GenerationExhausted)?,
            ),
            Selection::Defaults(_) => (self.first, 1),
        };
        let record = Record {
            generation,
            policy: self.volatile,
        };
        let mut page = [0; PAGE_SIZE];
        // Generation and policy were validated above/by their constructors.
        encode(record, &mut page).unwrap();
        self.status.needs_rescan = true; // before ANY possibly effective mutation
        backend.erase(target).map_err(SaveError::Erase)?;
        backend.program(target, &page).map_err(SaveError::Program)?;
        backend
            .read(target, &mut page)
            .map_err(SaveError::VerifyRead)?;
        if decode(&page) != PageState::Valid(record)
            || page[RECORD_SIZE..].iter().any(|b| *b != 0xff)
        {
            return Err(SaveError::VerifyMismatch);
        }
        self.status.pages[target.index()] = PageKind::Valid;
        self.status.selection = Selection::Active {
            slot: target,
            generation,
        };
        self.saved = record.policy;
        self.status.needs_rescan = false;
        Ok(Saved::Written {
            slot: target,
            generation,
        })
    }
}

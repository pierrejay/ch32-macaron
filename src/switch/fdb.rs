//! Fixed 32-entry forwarding database (FDB). Only the router uses it, never an IRQ.
pub(crate) const ENTRIES: usize = 32;
pub(crate) const AGE_MS: u32 = 300_000;
const NONE: u8 = u8::MAX;

use crate::port::Port;
fn port(value: u8) -> Option<Port> {
    match value {
        0 => Some(Port::Usb),
        1 => Some(Port::T1l),
        2 => Some(Port::T1s),
        _ => None,
    }
}
#[derive(Clone, Copy)]
#[repr(C)]
struct Entry {
    mac: [u8; 6],
    port: u8, // NONE means invalid. Only typed Port values can be learned.
    next: u8,
    seen: u32,
}
impl Entry {
    const EMPTY: Self = Self {
        mac: [0; 6],
        port: NONE,
        next: NONE,
        seen: 0,
    };
    fn valid(&self) -> bool {
        self.port != NONE
    }
}
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Counters {
    pub learn: u32,
    pub hit: u32,
    pub miss: u32,
    pub evict: u32,
    pub aged: u32,
    pub purged: u32,
}
/// Owned diagnostic rows; capturing them neither looks up nor ages the table.
#[derive(Clone, Copy)]
pub(crate) struct Record {
    pub mac: [u8; 6],
    pub port: u8,
    pub age_ms: u32,
}
pub(crate) struct Snapshot {
    rows: [Record; ENTRIES],
    len: usize,
}
impl Snapshot {
    pub fn entries(&self) -> &[Record] {
        &self.rows[..self.len]
    }
    pub fn len(&self) -> usize {
        self.len
    }
}
pub(crate) struct Fdb {
    entries: [Entry; ENTRIES],
    buckets: [u8; ENTRIES],
    counters: Counters,
}
const _: () = assert!(core::mem::size_of::<Entry>() == 12);
const _: () = assert!(core::mem::size_of::<Fdb>() == 440);
impl Fdb {
    pub const fn new() -> Self {
        Self {
            entries: [Entry::EMPTY; ENTRIES],
            buckets: [NONE; ENTRIES],
            counters: Counters {
                learn: 0,
                hit: 0,
                miss: 0,
                evict: 0,
                aged: 0,
                purged: 0,
            },
        }
    }
    fn hash(mac: &[u8; 6]) -> usize {
        let mut hash = 2_166_136_261u32;
        for byte in mac {
            hash = (hash ^ u32::from(*byte)).wrapping_mul(16_777_619);
        }
        ((hash ^ (hash >> 16)) & (ENTRIES as u32 - 1)) as usize
    }
    fn find(&self, mac: &[u8; 6]) -> Option<usize> {
        let mut index = self.buckets[Self::hash(mac)];
        for _ in 0..ENTRIES {
            let entry = self.entries.get(usize::from(index))?;
            if entry.valid() && entry.mac == *mac {
                return Some(usize::from(index));
            }
            index = entry.next;
        }
        None
    }
    fn unlink(&mut self, index: usize) {
        let bucket = Self::hash(&self.entries[index].mac);
        let successor = self.entries[index].next;
        let mut current = self.buckets[bucket];
        if usize::from(current) == index {
            self.buckets[bucket] = successor;
        } else {
            for _ in 0..ENTRIES {
                let Some(entry) = self.entries.get_mut(usize::from(current)) else {
                    break;
                };
                if usize::from(entry.next) == index {
                    entry.next = successor;
                    break;
                }
                current = entry.next;
            }
        }
        self.entries[index].next = NONE;
    }
    fn link(&mut self, index: usize) {
        let bucket = Self::hash(&self.entries[index].mac);
        self.entries[index].next = self.buckets[bucket];
        self.buckets[bucket] = index as u8;
    }
    /// Filtering of zero/group SA belongs to the frame policy, not this table.
    pub fn learn(&mut self, mac: [u8; 6], port: Port, now: u32) {
        if let Some(index) = self.find(&mac) {
            let entry = &mut self.entries[index];
            entry.port = port as u8;
            entry.seen = now;
            return;
        }
        let mut free = None;
        let mut oldest = 0;
        let mut age = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            if !entry.valid() {
                free = Some(index);
                break;
            }
            let elapsed = now.wrapping_sub(entry.seen);
            if elapsed >= age {
                age = elapsed;
                oldest = index;
            }
        }
        let index = if let Some(index) = free {
            index
        } else {
            self.unlink(oldest);
            self.counters.evict = self.counters.evict.wrapping_add(1);
            oldest
        };
        self.entries[index] = Entry {
            mac,
            port: port as u8,
            next: NONE,
            seen: now,
        };
        self.link(index);
        self.counters.learn = self.counters.learn.wrapping_add(1);
    }
    pub fn lookup(&mut self, mac: &[u8; 6], now: u32) -> Option<Port> {
        let port = self.find(mac).and_then(|index| {
            let entry = &self.entries[index];
            if now.wrapping_sub(entry.seen) > AGE_MS {
                None
            } else {
                port(entry.port)
            }
        });
        if port.is_some() {
            self.counters.hit = self.counters.hit.wrapping_add(1);
        } else {
            self.counters.miss = self.counters.miss.wrapping_add(1);
        }
        port
    }
    pub fn age(&mut self, now: u32) {
        for index in 0..ENTRIES {
            if self.entries[index].valid() && now.wrapping_sub(self.entries[index].seen) > AGE_MS {
                self.unlink(index);
                self.entries[index].port = NONE;
                self.counters.aged = self.counters.aged.wrapping_add(1);
            }
        }
    }
    pub fn flush_port(&mut self, port: Port) {
        for index in 0..ENTRIES {
            if self.entries[index].port == port as u8 {
                self.unlink(index);
                self.entries[index].port = NONE;
                self.counters.purged = self.counters.purged.wrapping_add(1);
            }
        }
    }
    #[cfg(test)]
    pub fn clear(&mut self) {
        for entry in &mut self.entries {
            entry.port = NONE;
            entry.next = NONE;
        }
        self.buckets.fill(NONE);
    }
    pub fn reset_counters(&mut self) {
        self.counters = Counters::default();
    }
    pub fn counters(&self) -> Counters {
        self.counters
    }
    #[cfg(test)]
    fn size(&self) -> usize {
        self.entries.iter().filter(|e| e.valid()).count()
    }
    pub fn snapshot(&self, now: u32) -> Snapshot {
        let mut result = Snapshot {
            rows: [Record {
                mac: [0; 6],
                port: 0,
                age_ms: 0,
            }; ENTRIES],
            len: 0,
        };
        for e in &self.entries {
            if e.valid() {
                result.rows[result.len] = Record {
                    mac: e.mac,
                    port: e.port,
                    age_ms: now.wrapping_sub(e.seen),
                };
                result.len += 1;
            }
        }
        result
    }
    // Tests observe the actual slot order, not a model of it.
    #[cfg(test)]
    pub(crate) fn slots(&self) -> impl Iterator<Item = (usize, [u8; 6], u8, u32)> + '_ {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.valid())
            .map(|(i, e)| (i, e.mac, e.port, e.seen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn mac(n: u8) -> [u8; 6] {
        [2, 0, 0, 0, 0, n]
    }
    #[test]
    fn layout_and_port_ids() {
        assert_eq!(core::mem::size_of::<Fdb>(), 440);
        assert_eq!(
            [Port::Usb.bit(), Port::T1l.bit(), Port::T1s.bit()],
            [1, 2, 4]
        );
    }
    #[test]
    fn refresh_move_and_expired_refresh_are_not_new_learning() {
        let mut f = Fdb::new();
        f.learn(mac(1), Port::Usb, 0);
        f.learn(mac(1), Port::Usb, 10);
        f.learn(mac(1), Port::T1s, AGE_MS + 11);
        assert_eq!(f.lookup(&mac(1), AGE_MS + 11), Some(Port::T1s));
        assert_eq!(f.counters().learn, 1);
        assert_eq!(f.size(), 1);
    }
    #[test]
    fn expiry_equality_lookup_does_not_refresh_or_remove() {
        let mut f = Fdb::new();
        f.learn(mac(1), Port::T1l, 10);
        assert_eq!(f.lookup(&mac(1), AGE_MS + 10), Some(Port::T1l));
        assert_eq!(f.lookup(&mac(1), AGE_MS + 11), None);
        assert_eq!(f.size(), 1);
        assert_eq!(f.counters().aged, 0);
        f.age(AGE_MS + 10);
        assert_eq!(f.size(), 1);
        f.age(AGE_MS + 11);
        assert_eq!(f.size(), 0);
        assert_eq!(f.counters().aged, 1);
    }
    #[test]
    fn wrap_expiry_and_oldest() {
        let mut f = Fdb::new();
        let start = u32::MAX - 100;
        for n in 0..32 {
            f.learn(mac(n), Port::T1l, start.wrapping_add(u32::from(n)));
        }
        f.learn(mac(99), Port::T1s, 100);
        assert_eq!(f.lookup(&mac(0), 100), None);
        assert_eq!(f.lookup(&mac(1), 100), Some(Port::T1l));
        assert_eq!(f.lookup(&mac(99), 100 + AGE_MS), Some(Port::T1s));
        f.age(101 + AGE_MS);
        assert_eq!(f.size(), 0);
    }
    #[test]
    fn equal_age_evicts_highest_slot_and_reuses_first_free() {
        let mut f = Fdb::new();
        for n in 0..32 {
            f.learn(mac(n), Port::T1l, 20);
        }
        f.learn(mac(99), Port::Usb, 21);
        assert_eq!(f.entries[31].mac, mac(99));
        assert_eq!(f.counters().evict, 1);
        f.learn(mac(4), Port::T1s, 21);
        f.learn(mac(12), Port::T1s, 21);
        f.flush_port(Port::T1s);
        f.learn(mac(98), Port::Usb, 22);
        assert_eq!(f.entries[4].mac, mac(98));
        assert!(!f.entries[12].valid());
    }
    #[test]
    fn purge_keeps_other_ports_and_hash_chains_usable() {
        let mut f = Fdb::new();
        for n in 0..32 {
            f.learn(mac(n), if n % 2 == 0 { Port::Usb } else { Port::T1l }, 0);
        }
        f.flush_port(Port::Usb);
        assert_eq!(f.size(), 16);
        assert_eq!(f.counters().purged, 16);
        for n in 0..32 {
            assert_eq!(
                f.lookup(&mac(n), 0),
                if n % 2 == 0 { None } else { Some(Port::T1l) }
            );
        }
        for n in 32..48 {
            f.learn(mac(n), Port::T1s, 1);
        }
        assert_eq!(f.size(), 32);
        for n in 32..48 {
            assert_eq!(f.lookup(&mac(n), 1), Some(Port::T1s));
        }
    }
    #[test]
    fn clear_and_counter_reset_have_distinct_lifetimes() {
        let mut f = Fdb::new();
        f.learn(mac(1), Port::Usb, 0);
        f.clear();
        assert_eq!(f.size(), 0);
        assert_eq!(f.counters().learn, 1);
        f.learn(mac(2), Port::T1l, 1);
        f.reset_counters();
        assert_eq!(f.counters(), Counters::default());
        assert_eq!(f.size(), 1);
        assert_eq!(f.lookup(&mac(2), 1), Some(Port::T1l));
    }
    #[test]
    fn semantic_counters_wrap_without_debug_panics() {
        let mut f = Fdb::new();
        f.counters.learn = u32::MAX;
        f.learn(mac(1), Port::Usb, 0);
        assert_eq!(f.counters.learn, 0);
        f.counters.hit = u32::MAX;
        assert_eq!(f.lookup(&mac(1), 0), Some(Port::Usb));
        assert_eq!(f.counters.hit, 0);
        f.counters.miss = u32::MAX;
        assert_eq!(f.lookup(&mac(2), 0), None);
        assert_eq!(f.counters.miss, 0);
    }
    #[test]
    fn corrupt_chain_cycle_and_bad_index_are_bounded() {
        let mut f = Fdb::new();
        f.learn(mac(1), Port::Usb, 0);
        let bucket = Fdb::hash(&mac(1));
        f.entries[0].next = 0;
        let other = (0..=255)
            .map(|n| [2, 0, 0, 0, n, 2])
            .find(|m| Fdb::hash(m) == bucket)
            .unwrap();
        assert!(f.find(&other).is_none());
        f.unlink(1);
        f.buckets[bucket] = 250;
        assert!(f.find(&mac(1)).is_none());
    }
    #[test]
    fn low_level_table_does_not_hide_source_policy() {
        let mut f = Fdb::new();
        for m in [[0; 6], [255; 6], [1, 0, 0, 0, 0, 1]] {
            f.learn(m, Port::Usb, 0);
            assert_eq!(f.lookup(&m, 0), Some(Port::Usb));
        }
        assert_eq!(f.size(), 3);
        assert_eq!(f.slots().count(), 3); // switch filters these SAs before learn
    }
}

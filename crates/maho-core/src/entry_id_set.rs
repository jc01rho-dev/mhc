//! Port of senpi packages/coding-agent/src/core/session-entry-id-set.ts (senpi#7775, senpi#7784).
//!
//! A set of ids a long session accumulates by the hundred thousand, kept as sorted 53-bit hashes (8 bytes each)
//! instead of strings: the ids a session's file holds but its mirror does not, and the delivery tickets whose custody
//! closed. A hash collision only makes an id count as present, with odds of about one in 2^53 per id held: a fresh
//! entry id then counts as taken, a label target as present, and an unknown ticket as closed (either refuses the send).

const FNV_OFFSET_HIGH: u32 = 0x811c_9dc5;
const FNV_OFFSET_LOW: u32 = 0x050c_5d1f;
const FNV_PRIME: u32 = 0x0100_0193;

/// senpi `hash53`: 53 bits, so the value survives an `f64` exactly and a port reading the same file agrees.
fn hash53(id: &str) -> u64 {
    let mut high = FNV_OFFSET_HIGH;
    let mut low = FNV_OFFSET_LOW;
    for unit in id.encode_utf16() {
        let code = u32::from(unit);
        high = (high ^ code).wrapping_mul(FNV_PRIME);
        low = (low ^ code).wrapping_mul(FNV_PRIME);
    }
    u64::from(high) * (1 << 21) + u64::from(low >> 11)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EntryIdSet {
    hashes: Vec<u64>,
}

impl EntryIdSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has(&self, id: &str) -> bool {
        self.find(hash53(id)).0
    }

    pub fn add(&mut self, id: &str) {
        let hash = hash53(id);
        let (found, at) = self.find(hash);
        if !found {
            self.hashes.insert(at, hash);
        }
    }

    pub fn delete(&mut self, id: &str) {
        let (found, at) = self.find(hash53(id));
        if found {
            self.hashes.remove(at);
        }
    }

    pub fn add_all<'a>(&mut self, ids: impl IntoIterator<Item = &'a str>) {
        let mut added: Vec<u64> = ids.into_iter().map(hash53).collect();
        if added.is_empty() {
            return;
        }
        self.hashes.append(&mut added);
        self.hashes.sort_unstable();
        self.hashes.dedup();
    }

    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    pub fn clear(&mut self) {
        self.hashes.clear();
    }

    /// Whether `hash` is held, and the index it sits at or would be inserted at.
    fn find(&self, hash: u64) -> (bool, usize) {
        match self.hashes.binary_search(&hash) {
            Ok(at) => (true, at),
            Err(at) => (false, at),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holds_sorted_hashes_and_answers_membership() {
        let mut set = EntryIdSet::new();
        assert!(set.is_empty());
        for id in ["a", "b", "c"] {
            set.add(id);
        }
        assert_eq!(set.len(), 3);
        assert!(set.hashes.windows(2).all(|pair| pair[0] < pair[1]));
        for id in ["a", "b", "c"] {
            assert!(set.has(id), "{id} is held");
        }
        assert!(!set.has("d"));
        set.add("a");
        assert_eq!(set.len(), 3, "an id is held once");
        set.delete("b");
        assert!(!set.has("b"));
        assert_eq!(set.len(), 2);
        set.delete("b");
        assert_eq!(set.len(), 2, "deleting an absent id changes nothing");
    }

    #[test]
    fn add_all_merges_and_a_copy_is_independent() {
        let mut set = EntryIdSet::new();
        set.add_all(["a", "c"]);
        set.add_all(["b", "c"]);
        assert_eq!(set.len(), 3);
        assert!(set.hashes.windows(2).all(|pair| pair[0] < pair[1]));
        let mut copy = set.clone();
        copy.clear();
        assert!(copy.is_empty());
        assert_eq!(set.len(), 3, "a copy does not share its storage");
    }

    /// The value must stay below 2^53 so a port reading the same file agrees, and distinct ids must not collide.
    #[test]
    fn hashes_are_53_bit_and_distinct() {
        assert!(hash53("anything") < 1 << 53);
        assert!(hash53("") < 1 << 53);
        let ids: Vec<String> = (0..1000).map(|n| format!("entry-{n}")).collect();
        let mut hashes: Vec<u64> = ids.iter().map(|id| hash53(id)).collect();
        hashes.sort_unstable();
        hashes.dedup();
        assert_eq!(hashes.len(), ids.len(), "no collision across 1000 ids");
    }
}

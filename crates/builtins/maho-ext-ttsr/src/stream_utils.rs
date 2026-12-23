#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScalarEntry {
    pub value: Vec<u16>,
    pub start_offset: usize,
    pub width: usize,
}
#[derive(Default)]
pub struct ScalarScanner {
    offset: usize,
    pending_high: Option<u16>,
}
impl ScalarScanner {
    pub fn push(&mut self, delta: &[u16]) -> Vec<ScalarEntry> {
        let mut input = Vec::new();
        if let Some(high) = self.pending_high.take() {
            input.push(high);
            self.offset -= 1;
        }
        input.extend_from_slice(delta);
        let mut entries = Vec::new();
        let mut i = 0;
        while i < input.len() {
            let code = input[i];
            if (0xd800..=0xdbff).contains(&code) {
                if i + 1 >= input.len() {
                    self.pending_high = Some(code);
                    self.offset += 1;
                    break;
                }
                if (0xdc00..=0xdfff).contains(&input[i + 1]) {
                    entries.push(ScalarEntry {
                        value: input[i..i + 2].to_vec(),
                        start_offset: self.offset,
                        width: 2,
                    });
                    self.offset += 2;
                    i += 2;
                    continue;
                }
            }
            entries.push(ScalarEntry {
                value: vec![code],
                start_offset: self.offset,
                width: 1,
            });
            self.offset += 1;
            i += 1;
        }
        entries
    }
    pub const fn has_pending_surrogate(&self) -> bool {
        self.pending_high.is_some()
    }
    pub const fn offset(&self) -> usize {
        self.offset
    }
}
/// The newest `capacity` entries in a circular buffer allocated once, so a push never moves the
/// older entries (senpi `FixedRing` after d695078b77).
pub struct FixedRing<T> {
    capacity: usize,
    slots: Vec<Option<T>>,
    /// Slot the next push writes; the newest entry sits in the slot before it.
    head: usize,
    size: usize,
}
impl<T> FixedRing<T> {
    pub fn new(capacity: usize) -> Self {
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(None);
        }
        Self {
            capacity,
            slots,
            head: 0,
            size: 0,
        }
    }
    pub fn push(&mut self, entry: T) {
        if self.capacity == 0 {
            return;
        }
        let slot = self.head;
        self.slots[slot] = Some(entry);
        self.head = if slot + 1 < self.capacity {
            slot + 1
        } else {
            0
        };
        if self.size < self.capacity {
            self.size += 1;
        }
    }
    pub fn get_back(&self, offset: usize) -> Option<&T> {
        let slot = self.slot_back(offset)?;
        self.slots.get(slot).and_then(|entry| entry.as_ref())
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn to_array(&self) -> Vec<T>
    where
        T: Clone,
    {
        (0..self.size)
            .rev()
            .filter_map(|back| self.get_back(back).cloned())
            .collect()
    }
    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.head = 0;
        self.size = 0;
    }
    /// Slot of the entry `offset` places back from the newest, or `None` when the ring holds no
    /// such entry.
    fn slot_back(&self, offset: usize) -> Option<usize> {
        if self.capacity == 0 || offset >= self.size {
            return None;
        }
        let behind = offset + 1;
        Some(if self.head >= behind {
            self.head - behind
        } else {
            self.head + self.capacity - behind
        })
    }
}
/// Code point of a scanned scalar's UTF-16 units; `-1` when the entry holds no unit at all.
pub const NO_SCALAR: i32 = -1;
/// A `FixedRing` of scanned scalars that also keeps every scalar's code point in a parallel
/// array, so a hot loop compares integers instead of vectors (senpi `ScalarRing`).
///
/// Equal code points mean equal values: a surrogate pair decodes above 0xFFFF, and a single code
/// unit, a lone surrogate included, decodes to itself.
pub struct ScalarRing {
    ring: FixedRing<ScalarEntry>,
    codes: Vec<i32>,
}
impl ScalarRing {
    pub fn new(capacity: usize) -> Self {
        Self {
            ring: FixedRing::new(capacity),
            codes: vec![NO_SCALAR; capacity],
        }
    }
    pub fn push(&mut self, entry: ScalarEntry) {
        let code = scalar_code(Some(&entry));
        self.ring.push(entry);
        if let Some(slot) = self.ring.slot_back(0)
            && let Some(stored) = self.codes.get_mut(slot)
        {
            *stored = code;
        }
    }
    pub fn get_back(&self, offset: usize) -> Option<&ScalarEntry> {
        self.ring.get_back(offset)
    }
    pub fn size(&self) -> usize {
        self.ring.size()
    }
    pub fn to_array(&self) -> Vec<ScalarEntry> {
        self.ring.to_array()
    }
    pub fn clear(&mut self) {
        self.ring.clear();
        for code in &mut self.codes {
            *code = NO_SCALAR;
        }
    }
    /// Code point of the scalar `offset` places back from the newest, or `NO_SCALAR` when the ring
    /// holds no such scalar.
    pub fn code_back(&self, offset: usize) -> i32 {
        match self.ring.slot_back(offset) {
            Some(slot) => self.codes.get(slot).copied().unwrap_or(NO_SCALAR),
            None => NO_SCALAR,
        }
    }
}
/// Code point of the newest scalar in `entry`, or `NO_SCALAR` when it holds no code unit.
pub fn scalar_code(entry: Option<&ScalarEntry>) -> i32 {
    let Some(entry) = entry else {
        return NO_SCALAR;
    };
    let mut units = entry.value.iter().copied();
    let Some(first) = units.next() else {
        return NO_SCALAR;
    };
    if (0xd800..=0xdbff).contains(&first)
        && let Some(low) = units.next()
        && (0xdc00..=0xdfff).contains(&low)
    {
        return (i32::from(first - 0xd800) << 10) + i32::from(low - 0xdc00) + 0x10000;
    }
    i32::from(first)
}
pub const fn is_ascii_whitespace(code: u16) -> bool {
    code == 32 || (code >= 9 && code <= 13)
}
pub struct CharCode;
impl CharCode {
    pub const TAB: u16 = 9;
    pub const LINE_FEED: u16 = 10;
    pub const VERTICAL_TAB: u16 = 11;
    pub const FORM_FEED: u16 = 12;
    pub const CARRIAGE_RETURN: u16 = 13;
    pub const SPACE: u16 = 32;
    pub const LESS_THAN: u16 = 60;
    pub const LEFT_BRACKET: u16 = 91;
    pub const BACKSLASH: u16 = 92;
    pub const RIGHT_BRACKET: u16 = 93;
    pub const UNDERSCORE: u16 = 95;
    pub const PIPE: u16 = 124;
}
#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// senpi `lcg` from `test/ttsr/collapse-test-inputs.ts`.
    fn lcg(seed: u32) -> impl FnMut() -> u32 {
        let mut state = seed;
        move || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state
        }
    }

    /// The shift-based ring the preallocated buffer replaced, kept as the reference.
    struct ReferenceRing<T> {
        capacity: usize,
        entries: VecDeque<T>,
    }
    impl<T> ReferenceRing<T> {
        fn new(capacity: usize) -> Self {
            Self {
                capacity,
                entries: VecDeque::new(),
            }
        }
        fn push(&mut self, entry: T) {
            self.entries.push_back(entry);
            if self.entries.len() > self.capacity {
                self.entries.pop_front();
            }
        }
        fn get_back(&self, offset: usize) -> Option<&T> {
            let len = self.entries.len();
            len.checked_sub(offset.checked_add(1)?)
                .and_then(|index| self.entries.get(index))
        }
        fn size(&self) -> usize {
            self.entries.len()
        }
        fn to_array(&self) -> Vec<T>
        where
            T: Clone,
        {
            self.entries.iter().cloned().collect()
        }
        fn clear(&mut self) {
            self.entries.clear();
        }
    }

    fn ring_divergence(capacity: usize, seed: u32) -> Option<String> {
        let mut next = lcg(seed);
        let mut reference: ReferenceRing<i32> = ReferenceRing::new(capacity);
        let mut ring: FixedRing<i32> = FixedRing::new(capacity);
        let offsets: Vec<usize> = (0..=capacity + 2).collect();
        for step in 0..(3 * capacity + 64) {
            let roll = (next() >> 16) % 512;
            if roll == 0 || step == capacity + 1 {
                reference.clear();
                ring.clear();
            } else {
                let value = if roll == 1 { -1 } else { step as i32 };
                reference.push(value);
                ring.push(value);
            }
            if ring.size() != reference.size() {
                return Some(format!(
                    "step {step}: size {} instead of {}",
                    ring.size(),
                    reference.size()
                ));
            }
            for offset in &offsets {
                let expected = reference.get_back(*offset);
                if ring.get_back(*offset) != expected {
                    return Some(format!(
                        "step {step}: get_back({offset}) is {:?} instead of {expected:?}",
                        ring.get_back(*offset)
                    ));
                }
            }
            if ring.to_array() != reference.to_array() {
                return Some(format!(
                    "step {step}: to_array is {:?} instead of {:?}",
                    ring.to_array(),
                    reference.to_array()
                ));
            }
        }
        None
    }

    /// Code point of `entry` read on its own, apart from [`scalar_code`].
    fn reference_code(entry: Option<&ScalarEntry>) -> i32 {
        let Some(entry) = entry else {
            return NO_SCALAR;
        };
        match char::decode_utf16(entry.value.iter().copied()).next() {
            Some(Ok(character)) => i32::try_from(u32::from(character)).unwrap_or(NO_SCALAR),
            _ => entry
                .value
                .first()
                .map_or(NO_SCALAR, |unit| i32::from(*unit)),
        }
    }

    fn ring_content_divergence(
        ring: &ScalarRing,
        reference: &ReferenceRing<ScalarEntry>,
        max_back: usize,
    ) -> Option<String> {
        if ring.size() != reference.size() {
            return Some(format!(
                "size {} instead of {}",
                ring.size(),
                reference.size()
            ));
        }
        for back in 0..=max_back {
            let entry = reference.get_back(back);
            if ring.get_back(back) != entry {
                return Some(format!("get_back({back}) holds a different scalar"));
            }
            let expected = reference_code(entry);
            if ring.code_back(back) != expected {
                return Some(format!(
                    "code_back({back}) is {} instead of {expected}",
                    ring.code_back(back)
                ));
            }
        }
        None
    }
    #[test]
    fn ring_matches_the_shift_based_ring_it_replaced() {
        let failures: Vec<String> = [0, 1, 2, 3, 12, 16, 32, 64, 512]
            .into_iter()
            .filter_map(|capacity| {
                ring_divergence(capacity, 100 + capacity as u32)
                    .map(|divergence| format!("capacity {capacity}: {divergence}"))
            })
            .collect();
        assert!(failures.is_empty(), "{failures:#?}");
    }
    #[test]
    fn code_back_keeps_every_code_point_beside_its_scalar_across_wraps_and_clears() {
        let alphabet = [
            'a',
            '\u{e9}',
            '\u{754c}',
            '\u{1f600}',
            '\u{1f601}',
            '\u{1d49c}',
            ' ',
            '\u{301}',
            '\u{200d}',
            '\n',
        ];
        let mut units: Vec<u16> = Vec::new();
        let mut next = lcg(17);
        for _ in 0..600 {
            let pick = (next() >> 16) % 13;
            match pick {
                0..=9 => {
                    let character = alphabet[pick as usize];
                    let mut buffer = [0u16; 2];
                    units.extend_from_slice(character.encode_utf16(&mut buffer));
                }
                // A lone surrogate beside its pair: code points stay distinct.
                10 => units.push(0xd83d),
                _ => units.push(0xdc00),
            }
        }
        let mut ring = ScalarRing::new(5);
        let mut reference: ReferenceRing<ScalarEntry> = ReferenceRing::new(5);
        let mut failures: Vec<String> = Vec::new();
        for (index, entry) in ScalarScanner::default()
            .push(&units)
            .into_iter()
            .enumerate()
        {
            if index % 37 == 36 {
                ring.clear();
                reference.clear();
            }
            ring.push(entry.clone());
            reference.push(entry);
            if let Some(divergence) = ring_content_divergence(&ring, &reference, 6) {
                failures.push(format!("scalar {index}: {divergence}"));
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
    #[test]
    fn equal_code_points_mean_equal_scalar_values() {
        let mut units: Vec<u16> = Vec::new();
        let mut next = lcg(23);
        for _ in 0..400 {
            match (next() >> 16) % 4 {
                0 => units.push(0x61 + ((next() >> 16) % 26) as u16),
                1 => {
                    units.push(0xd83d);
                    units.push(0xde00 + ((next() >> 16) % 64) as u16);
                }
                2 => units.push(0xd800 + ((next() >> 16) % 0x800) as u16),
                _ => units.push(0xdc00 + ((next() >> 16) % 0x400) as u16),
            }
        }
        let entries = ScalarScanner::default().push(&units);
        let mut failures: Vec<String> = Vec::new();
        for (left_index, left) in entries.iter().enumerate().take(120) {
            for right in entries.iter().skip(left_index + 1).take(40) {
                let same_code = scalar_code(Some(left)) == scalar_code(Some(right));
                if same_code != (left.value == right.value) {
                    failures.push(format!(
                        "{:?} and {:?} share their code point: {same_code}",
                        left.value, right.value
                    ));
                }
            }
        }
        assert!(failures.is_empty(), "{failures:#?}");
    }
    #[test]
    fn ascii_scalars_have_cumulative_offsets() {
        let mut scanner = ScalarScanner::default();
        let result = scanner.push(&[97, 98, 99]);
        assert_eq!(
            result.iter().map(|e| e.start_offset).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(result.iter().all(|e| e.width == 1));
    }
    #[test]
    fn split_surrogates_join_across_deltas() {
        let mut scanner = ScalarScanner::default();
        let first = scanner.push(&[120, 0xd83d]);
        let second = scanner.push(&[0xde00, 121]);
        assert_eq!(first.len(), 1);
        assert_eq!(
            second[0],
            ScalarEntry {
                value: vec![0xd83d, 0xde00],
                start_offset: 1,
                width: 2
            }
        );
        assert_eq!(second[1].start_offset, 3);
    }
    #[test]
    fn isolated_high_then_low_join() {
        let mut scanner = ScalarScanner::default();
        let first = scanner.push(&[0xd83c]);
        let second = scanner.push(&[0xdf0a]);
        assert!(first.is_empty());
        assert_eq!(second[0].value, [0xd83c, 0xdf0a]);
        assert_eq!(second[0].start_offset, 0);
    }
    #[test]
    fn cjk_scalars_have_single_unit_width() {
        let mut scanner = ScalarScanner::default();
        let result = scanner.push(&[0x754c, 97, 0x754c]);
        assert_eq!(
            result.iter().map(|e| e.start_offset).collect::<Vec<_>>(),
            [0, 1, 2]
        );
        assert!(result.iter().all(|e| e.width == 1));
    }
    #[test]
    fn pending_surrogate_state_clears_after_pair() {
        let mut scanner = ScalarScanner::default();
        scanner.push(&[0xd83d]);
        let before = scanner.has_pending_surrogate();
        scanner.push(&[0xde00]);
        let after = scanner.has_pending_surrogate();
        assert_eq!((before, after), (true, false));
    }
    #[test]
    fn ring_keeps_latest_entries_in_order() {
        let mut ring = FixedRing::new(3);
        for n in 1..=5 {
            ring.push(n);
        }
        assert_eq!(ring.to_array(), [3, 4, 5]);
        assert_eq!(ring.size(), 3);
    }
    #[test]
    fn ring_reads_backwards_with_absent_out_of_bounds() {
        let mut ring = FixedRing::new(4);
        for s in ["a", "b", "c"] {
            ring.push(s);
        }
        let result = [
            ring.get_back(0),
            ring.get_back(1),
            ring.get_back(2),
            ring.get_back(3),
        ];
        assert_eq!(result, [Some(&"c"), Some(&"b"), Some(&"a"), None]);
    }
    #[test]
    fn ring_preserves_payloads_after_eviction() {
        let mut ring = FixedRing::new(2);
        for entry in [(1, 10), (2, 20), (3, 30)] {
            ring.push(entry);
        }
        assert_eq!(ring.get_back(0), Some(&(3, 30)));
        assert_eq!(ring.get_back(1), Some(&(2, 20)));
    }
    #[test]
    fn ascii_whitespace_is_accepted() {
        let result = [32, 9, 10, 13, 12, 11].map(is_ascii_whitespace);
        assert!(result.into_iter().all(|v| v));
    }
    #[test]
    fn non_ascii_whitespace_is_rejected() {
        let result = [97, 48, 33, 0xa0, 0x3000].map(is_ascii_whitespace);
        assert!(result.into_iter().all(|v| !v));
    }
}

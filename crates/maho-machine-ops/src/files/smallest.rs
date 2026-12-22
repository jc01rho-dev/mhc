//! The `limit` smallest values of a stream (senpi `files/smallest.ts`), holding at most `limit` of them at any
//! time in a bounded max-heap: what a sorted, limited listing needs so its answer does not depend on the order
//! the stream came in (omo-relay-daemon#1508).

use std::collections::BinaryHeap;

pub struct Smallest<T> {
    limit: usize,
    heap: BinaryHeap<T>,
    seen: usize,
}

impl<T: Ord> Smallest<T> {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::new(),
            seen: 0,
        }
    }

    pub fn offer(&mut self, value: T) {
        self.seen += 1;
        if self.limit == 0 {
            return;
        }
        if self.heap.len() < self.limit {
            self.heap.push(value);
        } else if let Some(mut largest) = self.heap.peek_mut()
            && value < *largest
        {
            *largest = value;
        }
    }

    /// How many values were offered.
    pub fn seen(&self) -> usize {
        self.seen
    }

    /// How many values are held now; never more than the limit.
    pub fn held(&self) -> usize {
        self.heap.len()
    }

    /// The held values, ascending.
    pub fn into_sorted(self) -> Vec<T> {
        self.heap.into_sorted_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::Smallest;

    fn names() -> Vec<String> {
        (0..10_001).map(|index| format!("{index:05}.ts")).collect()
    }

    fn shuffled(seed: u64) -> Vec<String> {
        let mut out = names();
        let mut state = seed;
        for index in (1..out.len()).rev() {
            state = (state * 1_103_515_245 + 12_345) % 2_147_483_648;
            let other = usize::try_from(state % (index as u64 + 1)).expect("index fits usize");
            out.swap(index, other);
        }
        out
    }

    #[test]
    fn ten_thousand_and_one_paths_in_any_order_with_limit_two_answer_the_two_smallest() {
        let forward = names();
        let reversed: Vec<String> = forward.iter().rev().cloned().collect();
        for order in [forward, reversed, shuffled(1), shuffled(2), shuffled(3)] {
            let mut pick = Smallest::new(2);
            for name in order {
                pick.offer(name);
            }
            assert_eq!(pick.seen(), 10_001);
            assert!(pick.held() <= 2);
            assert_eq!(pick.into_sorted(), ["00000.ts", "00001.ts"]);
        }
    }

    #[test]
    fn limit_zero_holds_nothing_and_still_counts() {
        let mut pick = Smallest::new(0);
        pick.offer("a");
        assert_eq!(pick.seen(), 1);
        assert!(pick.into_sorted().is_empty());
    }
}

//! senpi `modes/rpc/compact-ready-keys.ts`: the overlay keys a compaction pass may fold, in key order.
//!
//! Immutable AVL roots keep a round's iteration stable across page-read awaits: a round walks the root it began
//! with, so keys that become ready or leave the set while it reads pages are seen by the next pass (senpi#4734).
use crate::compact_index_tree::{CompactIndexTree, IndexNode, IndexRoot};
use std::sync::Arc;

pub struct CompactReadyKeys {
    tree: CompactIndexTree<bool>,
    root: IndexRoot<bool>,
}

impl Default for CompactReadyKeys {
    fn default() -> Self {
        Self {
            tree: CompactIndexTree::new(|_: &bool, _: i64, _: i64| Ok(())),
            root: None,
        }
    }
}

impl CompactReadyKeys {
    pub fn has(&self, key: &str) -> bool {
        self.tree.get(&self.root, key) == Some(&true)
    }

    pub fn add(&mut self, key: &str) {
        if !self.has(key) {
            self.replace(key, Some(true));
        }
    }

    pub fn delete(&mut self, key: &str) {
        if self.has(key) {
            self.replace(key, None);
        }
    }

    /// The keys as they stand now, in key order; later changes to the set never reach this round.
    pub fn round(&self) -> ReadyKeysRound {
        let mut round = ReadyKeysRound { stack: Vec::new() };
        round.descend(self.root.clone());
        round
    }

    fn replace(&mut self, key: &str, value: Option<bool>) {
        // The set holds its root exactly once and retains nothing per value, so neither step can fail.
        let next = self
            .tree
            .set(&self.root, key, value)
            .expect("a ready-key tree that retains nothing builds every root");
        self.tree
            .adjust(&self.root, -1, 0)
            .expect("the ready-key set holds its previous root once");
        self.root = next;
    }
}

/// One pass over the keys a [`CompactReadyKeys::round`] began with, in key order.
pub struct ReadyKeysRound {
    stack: Vec<Arc<IndexNode<bool>>>,
}

impl ReadyKeysRound {
    fn descend(&mut self, mut node: IndexRoot<bool>) {
        while let Some(current) = node {
            node = current.left.clone();
            self.stack.push(current);
        }
    }
}

impl Iterator for ReadyKeysRound {
    type Item = String;

    fn next(&mut self) -> Option<String> {
        let node = self.stack.pop()?;
        self.descend(node.right.clone());
        Some(node.key.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // senpi 4575-compaction-ready-selection (#4734): a round is the key-ordered set as it began.
    #[test]
    fn takes_a_key_ordered_ready_snapshot_that_ignores_later_insertions() {
        let mut ready = CompactReadyKeys::default();
        for key in ["d", "a", "c"] {
            ready.add(key);
        }
        let mut round = ready.round();
        assert_eq!(round.next().as_deref(), Some("a"));
        ready.delete("c");
        ready.add("b");
        assert_eq!(round.collect::<Vec<_>>(), ["c", "d"]);
        assert!(!ready.has("c"));
        assert_eq!(ready.round().collect::<Vec<_>>(), ["a", "b", "d"]);
    }
}

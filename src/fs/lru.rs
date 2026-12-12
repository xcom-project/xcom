//! Byte accounting in least-recently-used order. Pure: the owner deletes
//! what it evicts.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

pub struct Lru<K> {
    order: BTreeMap<u64, K>,
    slots: HashMap<K, Slot>,
    total: u64,
    clock: u64,
}

#[derive(Clone, Copy)]
struct Slot {
    tick: u64,
    bytes: u64,
}

impl<K: Clone + Eq + Hash> Default for Lru<K> {
    fn default() -> Self {
        Lru {
            order: BTreeMap::new(),
            slots: HashMap::new(),
            total: 0,
            clock: 0,
        }
    }
}

impl<K: Clone + Eq + Hash> Lru<K> {
    /// Records `key` at `bytes` and makes it the newest.
    pub fn set(&mut self, key: K, bytes: u64) {
        let old = self.unlink(&key).unwrap_or(0);
        self.total = self.total - old + bytes;
        self.link(key, bytes);
    }

    /// Adds `bytes` to `key` (new at zero) and makes it the newest.
    pub fn add(&mut self, key: K, bytes: u64) {
        let old = self.slots.get(&key).map_or(0, |s| s.bytes);
        self.set(key, old + bytes);
    }

    /// Makes `key` the newest, if it is known.
    pub fn touch(&mut self, key: &K) {
        if let Some(bytes) = self.unlink(key) {
            self.link(key.clone(), bytes);
        }
    }

    /// Forgets `key`; returns its bytes.
    pub fn remove(&mut self, key: &K) -> Option<u64> {
        let bytes = self.unlink(key)?;
        self.total -= bytes;
        Some(bytes)
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Keys from the oldest to the newest.
    pub fn oldest_first(&self) -> Vec<K> {
        self.order.values().cloned().collect()
    }

    fn link(&mut self, key: K, bytes: u64) {
        self.clock += 1;
        let tick = self.clock;
        self.order.insert(tick, key.clone());
        self.slots.insert(key, Slot { tick, bytes });
    }

    /// Takes `key` out of the order, leaving `total` as it was.
    fn unlink(&mut self, key: &K) -> Option<u64> {
        let slot = self.slots.remove(key)?;
        self.order.remove(&slot.tick);
        Some(slot.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_oldest_comes_first_and_a_touch_makes_it_newest() {
        let mut lru = Lru::default();
        lru.set("a", 10);
        lru.set("b", 20);
        lru.add("c", 5);
        lru.add("c", 5);
        assert_eq!(lru.total(), 40);
        lru.touch(&"a");
        assert_eq!(lru.oldest_first(), ["b", "c", "a"]);
        assert_eq!(lru.remove(&"b"), Some(20));
        assert_eq!(lru.total(), 20);
        lru.set("a", 1);
        assert_eq!(lru.total(), 11);
        assert_eq!(lru.remove(&"zz"), None);
    }
}

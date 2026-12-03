//! Segment cache for lazy videos: least recently used entries go first once the bytes held
//! exceed the capacity. Keys are content hashes, so an entry stays valid across reloads.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use bytes::Bytes;

#[derive(Debug, Default)]
struct Inner {
    capacity: usize,
    used: usize,
    tick: u64,
    entries: HashMap<String, (Bytes, u64)>,
    order: BTreeMap<u64, String>,
    evictions: u64,
}

impl Inner {
    fn evict_to(&mut self, capacity: usize) {
        while self.used > capacity {
            let Some((_, key)) = self.order.pop_first() else {
                break;
            };
            if let Some((data, _)) = self.entries.remove(&key) {
                self.used -= data.len();
                self.evictions += 1;
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct SegmentCache {
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheStats {
    pub capacity: usize,
    pub used: usize,
    pub entries: usize,
    pub evictions: u64,
}

impl SegmentCache {
    pub fn new(capacity: usize) -> Self {
        let c = Self::default();
        c.set_capacity(capacity);
        c
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves consistent data (no partial updates); go on.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn get(&self, key: &str) -> Option<Bytes> {
        let mut g = self.lock();
        g.tick += 1;
        let tick = g.tick;
        let (data, old) = {
            let e = g.entries.get_mut(key)?;
            let old = std::mem::replace(&mut e.1, tick);
            (e.0.clone(), old)
        };
        g.order.remove(&old);
        g.order.insert(tick, key.to_string());
        Some(data)
    }

    /// Stores `data` unless it alone is larger than the capacity; evicts as needed.
    pub fn insert(&self, key: &str, data: Bytes) {
        let mut g = self.lock();
        if data.len() > g.capacity || g.entries.contains_key(key) {
            return;
        }
        let capacity = g.capacity;
        g.evict_to(capacity - data.len());
        g.tick += 1;
        let tick = g.tick;
        g.used += data.len();
        g.entries.insert(key.to_string(), (data, tick));
        g.order.insert(tick, key.to_string());
    }

    pub fn set_capacity(&self, capacity: usize) {
        let mut g = self.lock();
        g.capacity = capacity;
        g.evict_to(capacity);
    }

    pub fn stats(&self) -> CacheStats {
        let g = self.lock();
        CacheStats {
            capacity: g.capacity,
            used: g.used,
            entries: g.entries.len(),
            evictions: g.evictions,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(n: usize) -> Bytes {
        Bytes::from(vec![0u8; n])
    }

    #[test]
    fn evicts_least_recently_used_within_capacity() {
        let c = SegmentCache::new(100);
        c.insert("a", b(40));
        c.insert("b", b(40));
        assert!(c.get("a").is_some()); // b is now the oldest
        c.insert("c", b(40));
        assert!(c.get("b").is_none());
        assert!(c.get("a").is_some() && c.get("c").is_some());
        let s = c.stats();
        assert_eq!((s.used, s.entries, s.evictions), (80, 2, 1));
        assert!(s.used <= s.capacity);
    }

    #[test]
    fn oversized_entry_is_not_cached() {
        let c = SegmentCache::new(10);
        c.insert("big", b(11));
        assert!(c.get("big").is_none());
        assert_eq!(c.stats().used, 0);
    }

    #[test]
    fn shrinking_capacity_evicts() {
        let c = SegmentCache::new(100);
        for k in ["a", "b", "c"] {
            c.insert(k, b(30));
        }
        c.set_capacity(40);
        let s = c.stats();
        assert_eq!((s.used, s.entries), (30, 1));
        assert!(c.get("c").is_some());
        c.set_capacity(0);
        assert_eq!(c.stats().used, 0);
    }

    #[test]
    fn many_inserts_stay_bounded() {
        let c = SegmentCache::new(1000);
        for i in 0..10_000 {
            c.insert(&i.to_string(), b(1 + i % 97));
            assert!(c.stats().used <= 1000);
        }
        let s = c.stats();
        assert_eq!(s.entries, c.lock().order.len());
    }
}

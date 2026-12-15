/*
 * seseragi
 * cache.rs
 *
 * Created by Kimiharu Miyakoshi on 2026/12/03.
 * Copyright © 2003-2026 Chronosystem Co., Ltd.
 * SPDX-License-Identifier: MIT OR Apache-2.0
 */

//! Segment cache for lazy videos, bounded by bytes.
//!
//! Frequency-aware in the TinyLFU way: a small counter per key (also for keys not cached) is
//! bumped on every lookup and halved periodically, so popular segments survive a burst of
//! one-off requests. The victim is the entry with the lowest count; among equally cold entries
//! the highest bitrate goes first (it frees the most and is the cheapest for players to step
//! down from), then the least recently used. A newcomer colder than the victim is not admitted.
//! Keys are content hashes, so an entry stays valid across reloads.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;

use bytes::Bytes;

const MAX_COUNT: u8 = 15;

#[derive(Debug)]
struct Entry {
    data: Bytes,
    bandwidth: u64,
    tick: u64,
    count: u8,
}

type Rank = (u8, Reverse<u64>, u64, String);

#[derive(Debug, Default)]
struct Inner {
    capacity: usize,
    used: usize,
    tick: u64,
    entries: HashMap<String, Entry>,
    order: BTreeSet<Rank>,
    counts: HashMap<String, u8>,
    since_aging: u64,
    evictions: u64,
    rejected: u64,
}

impl Inner {
    fn rank(key: &str, e: &Entry) -> Rank {
        (e.count, Reverse(e.bandwidth), e.tick, key.to_string())
    }

    /// Counts one lookup of `key`; halves every count now and then so old popularity fades.
    fn touch(&mut self, key: &str) -> u8 {
        let window = 10 * (self.entries.len().max(64) as u64);
        self.since_aging += 1;
        if self.since_aging > window || self.counts.len() as u64 > window {
            self.since_aging = 0;
            self.counts.retain(|_, c| {
                *c /= 2;
                *c > 0
            });
            let entries = &mut self.entries;
            let counts = &self.counts;
            self.order.clear();
            for (k, e) in entries.iter_mut() {
                e.count = counts.get(k).copied().unwrap_or(0);
                self.order.insert(Self::rank(k, e));
            }
        }
        let c = self.counts.entry(key.to_string()).or_default();
        *c = (*c + 1).min(MAX_COUNT);
        *c
    }

    fn remove_first(&mut self) -> bool {
        let Some((_, _, _, key)) = self.order.pop_first() else {
            return false;
        };
        if let Some(e) = self.entries.remove(&key) {
            self.used -= e.data.len();
            self.evictions += 1;
        }
        true
    }

    fn evict_to(&mut self, capacity: usize) {
        while self.used > capacity && self.remove_first() {}
    }
}

#[derive(Debug, Default)]
pub struct SegmentCache {
    inner: Mutex<Inner>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    pub capacity: usize,
    pub used: usize,
    pub entries: usize,
    pub evictions: u64,
    /// Newcomers turned away because they were colder than what they would replace.
    pub rejected: u64,
}

impl SegmentCache {
    pub fn new(capacity: usize) -> Self {
        let c = Self::default();
        c.set_capacity(capacity);
        c
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // Every update leaves the data consistent, so a poisoned lock is still usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Looks `key` up and counts the lookup, hit or miss.
    pub fn get(&self, key: &str) -> Option<Bytes> {
        let mut g = self.lock();
        let count = g.touch(key);
        g.tick += 1;
        let tick = g.tick;
        let e = g.entries.get_mut(key)?;
        let old = Inner::rank(key, e);
        e.count = count;
        e.tick = tick;
        let new = Inner::rank(key, e);
        let data = e.data.clone();
        g.order.remove(&old);
        g.order.insert(new);
        Some(data)
    }

    /// Stores `data` (of a rendition with `bandwidth` bits/s) if it fits and is not colder than
    /// what it would push out.
    pub fn insert(&self, key: &str, data: Bytes, bandwidth: u64) {
        let mut g = self.lock();
        if data.len() > g.capacity || g.entries.contains_key(key) {
            return;
        }
        let count = g.counts.get(key).copied().unwrap_or(0);
        let need = g.used + data.len();
        if need > g.capacity
            && let Some((victim, ..)) = g.order.first()
            && *victim > count
        {
            g.rejected += 1;
            return;
        }
        let capacity = g.capacity;
        g.evict_to(capacity - data.len());
        g.tick += 1;
        let e = Entry {
            bandwidth,
            tick: g.tick,
            count,
            data,
        };
        g.used += e.data.len();
        g.order.insert(Inner::rank(key, &e));
        g.entries.insert(key.to_string(), e);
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
            rejected: g.rejected,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b(n: usize) -> Bytes {
        Bytes::from(vec![0u8; n])
    }

    /// A miss as the server does it: look up, then insert.
    fn fetch(c: &SegmentCache, key: &str, n: usize, bw: u64) -> bool {
        if c.get(key).is_some() {
            return true;
        }
        c.insert(key, b(n), bw);
        false
    }

    fn has(c: &SegmentCache, key: &str) -> bool {
        c.lock().entries.contains_key(key)
    }

    #[test]
    fn stays_within_capacity() {
        let c = SegmentCache::new(1000);
        for i in 0..10_000 {
            fetch(&c, &(i % 300).to_string(), 1 + i % 97, (i % 5) as u64);
            assert!(c.stats().used <= 1000);
        }
        let g = c.lock();
        assert_eq!(g.order.len(), g.entries.len());
        assert_eq!(g.used, g.entries.values().map(|e| e.data.len()).sum::<usize>());
    }

    #[test]
    fn popular_entries_survive_a_scan() {
        let c = SegmentCache::new(100);
        for _ in 0..5 {
            fetch(&c, "hot", 40, 1);
        }
        // A long run of one-off segments.
        for i in 0..50 {
            fetch(&c, &format!("scan{i}"), 30, 1);
        }
        assert!(has(&c, "hot"));
        assert!(c.stats().evictions > 0);
    }

    #[test]
    fn cold_high_bitrate_goes_first() {
        let c = SegmentCache::new(100);
        fetch(&c, "lo", 30, 1_000_000);
        fetch(&c, "hi", 30, 8_000_000);
        fetch(&c, "mid", 30, 3_000_000);
        fetch(&c, "new", 30, 1_000_000);
        assert!(!has(&c, "hi"));
        assert!(has(&c, "lo") && has(&c, "mid") && has(&c, "new"));
        // Frequency outranks bitrate: a warm 1080p segment stays.
        let c = SegmentCache::new(100);
        fetch(&c, "hi", 30, 8_000_000);
        fetch(&c, "hi", 30, 8_000_000);
        fetch(&c, "lo", 30, 1_000_000);
        fetch(&c, "lo2", 30, 1_000_000);
        fetch(&c, "new", 30, 1_000_000);
        assert!(has(&c, "hi") && !has(&c, "lo"));
    }

    #[test]
    fn colder_newcomer_is_not_admitted() {
        let c = SegmentCache::new(60);
        for _ in 0..3 {
            fetch(&c, "a", 30, 1);
            fetch(&c, "b", 30, 1);
        }
        c.insert("never-asked", b(30), 1);
        assert!(!has(&c, "never-asked"));
        assert_eq!(c.stats().rejected, 1);
    }

    #[test]
    fn oversized_entry_is_not_cached_and_shrinking_evicts() {
        let c = SegmentCache::new(10);
        c.insert("big", b(11), 1);
        assert!(c.get("big").is_none());
        let c = SegmentCache::new(100);
        for k in ["a", "b", "c"] {
            fetch(&c, k, 30, 1);
        }
        c.set_capacity(40);
        assert_eq!((c.stats().used, c.stats().entries), (30, 1));
        c.set_capacity(0);
        assert_eq!(c.stats().used, 0);
    }

    #[test]
    fn counts_age() {
        let c = SegmentCache::new(1000);
        for _ in 0..10 {
            c.get("old");
        }
        assert_eq!(c.lock().counts["old"], 10);
        for i in 0..2000 {
            c.get(&format!("k{}", i % 500));
        }
        assert!(c.lock().counts.get("old").copied().unwrap_or(0) < 10);
    }
}

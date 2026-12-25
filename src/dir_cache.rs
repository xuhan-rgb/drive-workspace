use crate::Entry;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

const MAX_DIRS: usize = 120;
const MAX_ENTRIES: usize = 50_000;

pub type Snapshot = HashMap<String, (Instant, Vec<Entry>)>;

#[derive(Default)]
pub struct DirCache {
    pub values: Snapshot,
    recent: VecDeque<String>,
    pending: HashMap<String, u64>,
    sequence: u64,
}

impl DirCache {
    pub fn new(values: Snapshot) -> Self {
        let mut cache = Self::default();
        for (key, value) in values {
            cache.insert(key, value);
        }
        cache
    }

    fn touch(&mut self, key: &str) {
        self.recent.retain(|k| k != key);
        self.recent.push_back(key.to_owned());
    }

    pub fn lookup(&mut self, key: &str) -> Option<(Duration, Vec<Entry>)> {
        let (ts, entries) = self.values.get(key)?;
        let hit = (ts.elapsed(), entries.clone());
        self.touch(key);
        Some(hit)
    }

    pub fn insert(&mut self, key: String, value: (Instant, Vec<Entry>)) {
        if value.1.len() > MAX_ENTRIES {
            self.remove(&key);
            return;
        }
        self.pending.remove(&key);
        self.touch(&key);
        self.values.insert(key, value);
        let mut entries: usize = self.values.values().map(|(_, rows)| rows.len()).sum();
        while self.recent.len() > MAX_DIRS || entries > MAX_ENTRIES {
            let oldest = self.recent.pop_front().unwrap();
            entries -= self.values.remove(&oldest).unwrap().1.len();
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.pending.remove(key);
        self.recent.retain(|k| k != key);
        self.values.remove(key);
    }

    pub fn clear(&mut self) {
        self.pending.clear();
        self.recent.clear();
        self.values.clear();
    }

    pub fn is_pending(&self, key: &str) -> bool {
        self.pending.contains_key(key)
    }

    pub fn begin(&mut self, key: &str) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.pending.insert(key.to_owned(), self.sequence);
        self.sequence
    }

    pub fn finish(&mut self, key: &str, request: u64) -> bool {
        if self.pending.get(key) != Some(&request) {
            return false;
        }
        self.pending.remove(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_directory_does_not_displace_smaller_directories() {
        let mut cache = DirCache::default();
        let entry = Entry {
            id: String::new(),
            name: String::new(),
            mime: String::new(),
            size: 0,
            modified: 0,
            checksum: None,
            is_dir: false,
        };
        let ts = Instant::now();
        cache.insert("small".into(), (ts, vec![entry.clone()]));
        cache.insert("huge".into(), (ts, vec![entry.clone(); MAX_ENTRIES + 1]));
        assert!(!cache.values.contains_key("huge"));
        assert!(cache.values.contains_key("small"));
        cache.insert("large".into(), (ts, vec![entry; MAX_ENTRIES]));
        assert!(!cache.values.contains_key("small"));
    }

    #[test]
    fn directory_limit_evicts_least_recently_used() {
        let mut cache = DirCache::default();
        let ts = Instant::now();
        for i in 0..120 {
            cache.insert(i.to_string(), (ts, vec![]));
        }
        cache.lookup("0").unwrap();
        cache.insert("120".into(), (ts, vec![]));
        assert_eq!(cache.values.len(), 120);
        assert!(cache.values.contains_key("0"));
        assert!(!cache.values.contains_key("1"));
        assert_eq!(cache.values["0"].0, ts);
    }

    #[test]
    fn cached_navigation_preserves_server_timestamp() {
        let mut cache = DirCache::default();
        let stamp = Instant::now() - Duration::from_secs(30);
        cache.insert("a".into(), (stamp, vec![]));
        cache.lookup("a").unwrap();
        assert_eq!(cache.values["a"].0, stamp);
        assert!(cache.lookup("a").unwrap().0 >= Duration::from_secs(15));
    }

    #[test]
    fn stale_refresh_cannot_overwrite_newer_results() {
        let mut cache = DirCache::default();
        let old = cache.begin("a");
        let other = cache.begin("b");
        let latest = cache.begin("a");
        assert!(!cache.finish("a", old));
        assert!(cache.finish("a", latest));
        assert!(cache.finish("b", other));
        let refresh = cache.begin("a");
        cache.insert("a".into(), (Instant::now(), vec![]));
        assert!(!cache.finish("a", refresh));
    }

    #[test]
    fn invalidation_rejects_pending_results() {
        let mut cache = DirCache::default();
        let removed = cache.begin("a");
        cache.remove("a");
        assert!(!cache.finish("a", removed));
        let cleared = cache.begin("b");
        cache.clear();
        assert!(!cache.finish("b", cleared));
    }
}

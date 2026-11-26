//! Process-local cache for freshly listed, downloadable Drive blobs.
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

const CAPACITY: usize = 64 * 1024 * 1024;
const MAX_FILE: usize = 8 * 1024 * 1024;

struct Cached {
    id: String,
    checksum: String,
    bytes: Arc<[u8]>,
}

#[derive(Default)]
struct Cache {
    items: VecDeque<Cached>,
    size: usize,
}

impl Cache {
    fn get(&mut self, id: &str, digest: &str) -> Option<Arc<[u8]>> {
        let index = self
            .items
            .iter()
            .position(|e| e.id == id && e.checksum == digest)?;
        let entry = self.items.remove(index)?;
        let data = Arc::clone(&entry.bytes);
        self.items.push_back(entry);
        Some(data)
    }
    fn insert(&mut self, entry: Cached, limit: usize) {
        if entry.bytes.len() > limit {
            return;
        }
        while self.size + entry.bytes.len() > limit || self.items.len() >= 1024 {
            if let Some(old) = self.items.pop_front() {
                self.size -= old.bytes.len();
            }
        }
        self.size += entry.bytes.len();
        self.items.push_back(entry);
    }
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn get(id: &str, digest: &str) -> Option<Arc<[u8]>> {
    cache().lock().ok()?.get(id, digest)
}

pub fn remember(id: &str, digest: &str, path: &Path) {
    if !path.metadata().is_ok_and(|m| m.len() <= MAX_FILE as u64) {
        return;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    if format!("{:x}", Sha256::digest(&bytes)) != digest {
        return;
    }
    if let Ok(mut cache) = cache().lock() {
        if cache.get(id, digest).is_none() {
            cache.insert(
                Cached {
                    id: id.into(),
                    checksum: digest.into(),
                    bytes: bytes.into(),
                },
                CAPACITY,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_verified_payloads_are_reused() {
        let t = tempfile::tempdir().unwrap();
        let p = t.path().join("body");
        std::fs::write(&p, b"old").unwrap();
        let digest = format!("{:x}", Sha256::digest(b"new"));
        remember("fixture", &digest, &p);
        assert!(get("fixture", &digest).is_none());
        std::fs::write(&p, b"new").unwrap();
        remember("fixture", &digest, &p);
        assert_eq!(&*get("fixture", &digest).unwrap(), b"new");
    }
    #[test]
    fn retains_recent_content_and_rejects_changed_digest() {
        let mut cache = Cache::default();
        for id in ["a", "b"] {
            cache.insert(
                Cached {
                    id: id.into(),
                    checksum: "1".into(),
                    bytes: vec![1; 4].into(),
                },
                8,
            );
        }
        assert!(cache.get("a", "2").is_none());
        assert!(cache.get("a", "1").is_some());
        cache.insert(
            Cached {
                id: "c".into(),
                checksum: "1".into(),
                bytes: vec![2; 4].into(),
            },
            8,
        );
        assert!(cache.get("b", "1").is_none());
        assert_eq!(cache.size, 8);
    }
}

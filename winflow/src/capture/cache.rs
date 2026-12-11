//! VRAM-bounded snapshot cache keyed by top-level window handle.
//!
//! Entries hold GPU textures (`CapturedFrame`). Minimized windows can be pinned
//! so long-running background sessions (10+ minutes while using many other apps)
//! do not evict a minimized window's Restore snapshot prematurely.

use std::collections::{HashMap, HashSet};

use crate::types::CapturedFrame;

/// Ring/LRU cache of recent window snapshots, protecting pinned (minimized) entries.
pub struct SnapshotCache {
    max_entries: usize,
    frames: HashMap<isize, CapturedFrame>,
    pinned: HashSet<isize>,
}

impl SnapshotCache {
    /// Create a cache that holds up to `max_entries` snapshots (preferring to evict
    /// unpinned entries first before ever touching pinned minimized windows).
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            frames: HashMap::new(),
            pinned: HashSet::new(),
        }
    }

    /// Pin a minimized window's snapshot so active foreground refreshes of other apps
    /// will not evict it while the window sits minimized in the background.
    pub fn pin(&mut self, hwnd: isize) {
        self.pinned.insert(hwnd);
    }

    /// Unpin a window once it is restored or closed.
    pub fn unpin(&mut self, hwnd: isize) {
        self.pinned.remove(&hwnd);
    }

    /// Insert or replace the snapshot for `frame.hwnd`, evicting oldest unpinned
    /// entries first when over capacity (and only evicting oldest pinned entries if
    /// even pinned entries exceed `max_entries`).
    pub fn insert(&mut self, frame: CapturedFrame) {
        let hwnd = frame.hwnd;
        self.frames.insert(hwnd, frame);

        while self.frames.len() > self.max_entries {
            // Prefer evicting the oldest unpinned entry (and never evict the just-inserted key).
            let oldest_unpinned = self
                .frames
                .iter()
                .filter(|(k, _)| **k != hwnd && !self.pinned.contains(*k))
                .min_by_key(|(_, cached)| cached.captured_at)
                .map(|(k, _)| *k);

            let victim = oldest_unpinned.or_else(|| {
                self.frames
                    .iter()
                    .filter(|(k, _)| **k != hwnd)
                    .min_by_key(|(_, cached)| cached.captured_at)
                    .map(|(k, _)| *k)
            });

            match victim {
                Some(key) => {
                    self.frames.remove(&key);
                    self.pinned.remove(&key);
                }
                None => break,
            }
        }
    }

    /// Look up a snapshot, cloning the handle set (COM AddRef only).
    pub fn get(&self, hwnd: isize) -> Option<CapturedFrame> {
        self.frames.get(&hwnd).cloned()
    }

    /// Remove and return the snapshot for `hwnd`.
    pub fn take(&mut self, hwnd: isize) -> Option<CapturedFrame> {
        self.pinned.remove(&hwnd);
        self.frames.remove(&hwnd)
    }

    /// Drop the snapshot for `hwnd` if present.
    pub fn remove(&mut self, hwnd: isize) {
        self.pinned.remove(&hwnd);
        self.frames.remove(&hwnd);
    }

    /// Drop every cached snapshot.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.pinned.clear();
    }

    /// Number of cached snapshots.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// Whether the cache holds no snapshots.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

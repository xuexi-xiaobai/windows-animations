//! VRAM-bounded snapshot cache keyed by top-level window handle.
//!
//! Entries hold GPU textures (`CapturedFrame`). Minimized windows can be pinned
//! so long-running background sessions (10+ minutes while using many other apps)
//! do not evict a minimized window's Restore snapshot prematurely.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use crate::types::{CapturedFrame, RectPx};

/// Ring/LRU cache of recent window snapshots, protecting pinned (minimized) entries.
pub struct SnapshotCache {
    max_entries: usize,
    frames: HashMap<isize, CapturedFrame>,
    desktop_seq: HashMap<isize, u64>,
    pinned: HashSet<isize>,
}

impl SnapshotCache {
    /// Create a cache that holds up to `max_entries` snapshots (preferring to evict
    /// unpinned entries first before ever touching pinned minimized windows).
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            frames: HashMap::new(),
            desktop_seq: HashMap::new(),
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
        self.insert_with_seq(frame, None);
    }

    /// Insert or replace the snapshot for `frame.hwnd`, optionally associating it
    /// with a DXGI desktop frame sequence number so static screens skip re-cropping.
    pub fn insert_with_seq(&mut self, frame: CapturedFrame, seq: Option<u64>) {
        let hwnd = frame.hwnd;
        self.frames.insert(hwnd, frame);
        if let Some(s) = seq {
            self.desktop_seq.insert(hwnd, s);
        } else {
            self.desktop_seq.remove(&hwnd);
        }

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
                    self.desktop_seq.remove(&key);
                    self.pinned.remove(&key);
                }
                None => break,
            }
        }
    }

    /// If `hwnd` already holds a snapshot matching `rect` captured at DXGI sequence `seq`,
    /// refresh its `captured_at` timestamp in-place without allocating a new GPU texture.
    pub fn touch_if_matching(&mut self, hwnd: isize, rect: RectPx, seq: u64) -> bool {
        if self.desktop_seq.get(&hwnd).copied() != Some(seq) {
            return false;
        }
        if let Some(frame) = self.frames.get_mut(&hwnd) {
            if frame.rect == rect {
                frame.captured_at = Instant::now();
                return true;
            }
        }
        false
    }

    /// Prune stale or excess unpinned snapshots while preserving every pinned
    /// (minimized) window snapshot. Returns `true` if any entry was removed.
    pub fn prune_unpinned_idle(
        &mut self,
        max_unpinned: usize,
        max_age: Duration,
        now: Instant,
    ) -> bool {
        let before = self.frames.len();
        let mut unpinned: Vec<(isize, Instant)> = self
            .frames
            .iter()
            .filter(|(hwnd, _)| !self.pinned.contains(*hwnd))
            .map(|(hwnd, frame)| (*hwnd, frame.captured_at))
            .collect();

        for &(hwnd, captured_at) in &unpinned {
            if now.saturating_duration_since(captured_at) >= max_age {
                self.frames.remove(&hwnd);
                self.desktop_seq.remove(&hwnd);
            }
        }

        unpinned.retain(|(hwnd, _)| self.frames.contains_key(hwnd));
        if unpinned.len() > max_unpinned {
            unpinned.sort_by_key(|&(_, ts)| ts);
            let excess = unpinned.len() - max_unpinned;
            for (hwnd, _) in unpinned.into_iter().take(excess) {
                self.frames.remove(&hwnd);
                self.desktop_seq.remove(&hwnd);
            }
        }

        self.frames.len() != before
    }

    /// Look up a snapshot, cloning the handle set (COM AddRef only).
    pub fn get(&self, hwnd: isize) -> Option<CapturedFrame> {
        self.frames.get(&hwnd).cloned()
    }

    /// Remove and return the snapshot for `hwnd`.
    pub fn take(&mut self, hwnd: isize) -> Option<CapturedFrame> {
        self.pinned.remove(&hwnd);
        self.desktop_seq.remove(&hwnd);
        self.frames.remove(&hwnd)
    }

    /// Drop the snapshot for `hwnd` if present.
    pub fn remove(&mut self, hwnd: isize) {
        self.pinned.remove(&hwnd);
        self.desktop_seq.remove(&hwnd);
        self.frames.remove(&hwnd);
    }

    /// Drop every cached snapshot.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.desktop_seq.clear();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RectPx;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11ShaderResourceView, ID3D11Texture2D,
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;

    fn warp_device() -> ID3D11Device {
        let mut device = None;
        unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
            .expect("WARP D3D11 device");
        }
        device.unwrap()
    }

    fn make_frame(device: &ID3D11Device, hwnd: isize, rect: RectPx, age: Duration) -> CapturedFrame {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 8,
            Height: 8,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        let mut srv: Option<ID3D11ShaderResourceView> = None;
        unsafe {
            device.CreateTexture2D(&desc, None, Some(&mut tex)).unwrap();
            let tex_ref = tex.as_ref().unwrap();
            device
                .CreateShaderResourceView(tex_ref, None, Some(&mut srv))
                .unwrap();
        }
        CapturedFrame {
            hwnd,
            rect,
            width: 8,
            height: 8,
            texture: tex.unwrap(),
            srv: srv.unwrap(),
            captured_at: Instant::now() - age,
        }
    }

    #[test]
    fn touch_if_matching_refreshes_timestamp_only_when_rect_and_seq_match() {
        let dev = warp_device();
        let mut cache = SnapshotCache::new(8);
        let rect = RectPx::new(0, 0, 800, 600);
        cache.insert_with_seq(
            make_frame(&dev, 0x10, rect, Duration::from_secs(5)),
            Some(42),
        );

        assert!(!cache.touch_if_matching(0x10, rect, 43));
        assert!(!cache.touch_if_matching(0x10, RectPx::new(10, 0, 810, 600), 42));
        assert!(cache.touch_if_matching(0x10, rect, 42));
        assert!(cache.get(0x10).unwrap().captured_at.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn prune_unpinned_idle_preserves_pinned_and_caps_recent_unpinned() {
        let dev = warp_device();
        let mut cache = SnapshotCache::new(16);
        let rect = RectPx::new(0, 0, 800, 600);
        let now = Instant::now();

        // Pinned minimized window older than max_age must survive.
        cache.insert(make_frame(&dev, 1, rect, Duration::from_secs(120)));
        cache.pin(1);
        // Stale unpinned window older than max_age must be evicted.
        cache.insert(make_frame(&dev, 2, rect, Duration::from_secs(60)));
        // Fresh unpinned windows exceeding max_unpinned=2 keep only the newest 2.
        cache.insert(make_frame(&dev, 3, rect, Duration::from_secs(5)));
        cache.insert(make_frame(&dev, 4, rect, Duration::from_secs(2)));
        cache.insert(make_frame(&dev, 5, rect, Duration::from_secs(1)));

        assert!(cache.prune_unpinned_idle(2, Duration::from_secs(20), now));
        assert!(cache.get(1).is_some(), "pinned snapshot must remain");
        assert!(cache.get(2).is_none(), "stale unpinned snapshot must be pruned");
        assert!(cache.get(3).is_none(), "oldest excess unpinned snapshot must be pruned");
        assert!(cache.get(4).is_some());
        assert!(cache.get(5).is_some());
    }
}

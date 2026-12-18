//! [Hydrogen-2] High-DPI (256px) application icon loader and GPU texture cache.

use crate::gpu::GpuContext;
use crate::types::{AppGroup, AppId, BgraBitmap, GpuTexture};
use crossbeam_channel::{unbounded, Receiver, Sender};
use std::collections::{HashMap, HashSet};
use std::mem::size_of;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, RECT, RPC_E_CHANGED_MODE, SIZE, WPARAM};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetObjectW, ReleaseDC, SelectObject, SetBkColor, SetBkMode, SetTextColor, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH,
    DIB_RGB_COLORS, DT_CENTER, DT_SINGLELINE, DT_VCENTER, DrawTextW, FF_SWISS, FW_SEMIBOLD,
    HBITMAP, HDC, HGDIOBJ, OUT_TT_PRECIS, CLEARTYPE_QUALITY, TRANSPARENT,
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Controls::{IImageList, ILD_TRANSPARENT};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SHGetFileInfoW, SHGetImageList,
    SHFILEINFOW, SHGFI_SYSICONINDEX, SHIL_EXTRALARGE, SHIL_JUMBO, SIIGBF_BIGGERSIZEOK,
    SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetClassLongPtrW, GetIconInfo, SendMessageTimeoutW, GCLP_HICON, GCLP_HICONSM,
    HICON, ICONINFO, ICON_BIG, ICON_SMALL, ICON_SMALL2, SMTO_ABORTIFHUNG, WM_GETICON,
};

const ICON_TARGET_SIZE: i32 = 256;
const FALLBACK_ICON_SIZE: u32 = 128;

struct GdiObjectGuard(HGDIOBJ);

impl Drop for GdiObjectGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.0);
            }
        }
    }
}

struct OwnedIconGuard(HICON);

impl Drop for OwnedIconGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

struct ScreenDcGuard(HDC);

impl Drop for ScreenDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = ReleaseDC(HWND::default(), self.0);
            }
        }
    }
}

struct MemoryDcGuard(HDC);

impl Drop for MemoryDcGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DeleteDC(self.0);
            }
        }
    }
}

#[allow(dead_code)]
pub struct IconLoader {
    bitmap_cache: HashMap<AppId, BgraBitmap>,
    gpu_cache: HashMap<AppId, GpuTexture>,
    async_in_flight: HashSet<AppId>,
    async_tx: Sender<(AppId, BgraBitmap)>,
    async_rx: Receiver<(AppId, BgraBitmap)>,
}

impl Default for IconLoader {
    fn default() -> Self {
        Self::new()
    }
}

impl IconLoader {
    #[allow(dead_code)]
    pub fn new() -> Self {
        let (async_tx, async_rx) = unbounded();
        Self {
            bitmap_cache: HashMap::new(),
            gpu_cache: HashMap::new(),
            async_in_flight: HashSet::new(),
            async_tx,
            async_rx,
        }
    }

    fn extract_icon_bitmap(group: &AppGroup) -> BgraBitmap {
        ensure_com_initialized();

        extract_tier1_aumid(group)
            .or_else(|| extract_tier2_exe_jumbo(group))
            .or_else(|| extract_tier3_window_icon(group))
            .unwrap_or_else(|| generate_fallback_monogram(&group.app_id, &group.app_name))
    }

    #[allow(dead_code)]
    pub fn get_or_load_bitmap(&mut self, group: &AppGroup) -> Option<BgraBitmap> {
        if let Some(cached) = self.bitmap_cache.get(&group.app_id) {
            return Some(cached.clone());
        }

        let bmp = Self::extract_icon_bitmap(group);
        self.bitmap_cache.insert(group.app_id.clone(), bmp.clone());
        Some(bmp)
    }

    #[allow(dead_code)]
    pub fn get_or_load_gpu(
        &mut self,
        device: &ID3D11Device,
        group: &AppGroup,
    ) -> Option<&GpuTexture> {
        if !self.gpu_cache.contains_key(&group.app_id) {
            // Avoid double-retaining 256x256 CPU bitmaps in `bitmap_cache` once uploaded to GPU.
            let bmp = self
                .bitmap_cache
                .get(&group.app_id)
                .cloned()
                .unwrap_or_else(|| Self::extract_icon_bitmap(group));
            if let Ok(tex) = GpuContext::upload_bgra_bitmap(device, &bmp) {
                self.gpu_cache.insert(group.app_id.clone(), tex);
            }
        }
        self.gpu_cache.get(&group.app_id)
    }

    #[allow(dead_code)]
    pub fn get_cached_gpu(&self, app_id: &AppId) -> Option<&GpuTexture> {
        self.gpu_cache.get(app_id)
    }

    #[allow(dead_code)]
    pub fn preload_groups(&mut self, device: &ID3D11Device, groups: &[AppGroup]) {
        let _ = self.poll_async_uploads(device);
        for group in groups {
            let _ = self.get_or_load_gpu(device, group);
        }
    }

    /// Spawn a background thread to extract missing app icons via Shell COM (`IShellItemImageFactory`
    /// / `SHGetImageList`) off the main thread so `Win+Tab` Frame 0 never stalls 100+ ms on disk/COM.
    pub fn prewarm_groups_async(&mut self, groups: &[AppGroup]) {
        let mut to_load = Vec::new();
        for group in groups {
            if self.gpu_cache.contains_key(&group.app_id)
                || self.async_in_flight.contains(&group.app_id)
            {
                continue;
            }
            self.async_in_flight.insert(group.app_id.clone());
            to_load.push(group.clone());
        }
        if to_load.is_empty() {
            return;
        }
        let tx = self.async_tx.clone();
        let _ = std::thread::Builder::new()
            .name("flowstage-icons-bg".to_string())
            .spawn(move || {
                for group in to_load {
                    let bmp = Self::extract_icon_bitmap(&group);
                    let _ = tx.send((group.app_id, bmp));
                }
            });
    }

    /// Upload any icons extracted by background prewarm threads to the GPU.
    pub fn poll_async_uploads(&mut self, device: &ID3D11Device) -> bool {
        let mut updated = false;
        while let Ok((app_id, bmp)) = self.async_rx.try_recv() {
            self.async_in_flight.remove(&app_id);
            if !self.gpu_cache.contains_key(&app_id) {
                if let Ok(tex) = GpuContext::upload_bgra_bitmap(device, &bmp) {
                    self.gpu_cache.insert(app_id, tex);
                    updated = true;
                }
            }
        }
        updated
    }

    #[allow(dead_code)]
    pub fn clear_cache(&mut self) {
        self.bitmap_cache.clear();
        self.gpu_cache.clear();
        self.async_in_flight.clear();
        while self.async_rx.try_recv().is_ok() {}
    }
}

fn ensure_com_initialized() {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = hr.is_ok() || hr == RPC_E_CHANGED_MODE;
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Tier 1: Extract high-DPI (256px) icon for UWP / packaged apps via `IShellItemImageFactory`.
fn extract_tier1_aumid(group: &AppGroup) -> Option<BgraBitmap> {
    let aumid = group.aumid.as_deref()?.trim();
    if aumid.is_empty() {
        return None;
    }

    let parsing_name = to_wide_null(&format!("shell:AppsFolder\\{aumid}"));
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(parsing_name.as_ptr()), None).ok()?;
        let hbm = factory
            .GetImage(
                SIZE {
                    cx: ICON_TARGET_SIZE,
                    cy: ICON_TARGET_SIZE,
                },
                SIIGBF_BIGGERSIZEOK | SIIGBF_ICONONLY,
            )
            .ok()?;
        let _hbm_guard = GdiObjectGuard(HGDIOBJ(hbm.0));

        let mut bmp = hbitmap_to_bgra(hbm)?;
        unpremultiply_if_pargb(&mut bmp);
        crop_top_left_jumbo_if_needed(bmp)
    }
}

/// Tier 2: Extract 256px `SHIL_JUMBO` (fallback `SHIL_EXTRALARGE`) icon for executable path,
/// cropping out legacy top-left-corner small icons when detected.
fn extract_tier2_exe_jumbo(group: &AppGroup) -> Option<BgraBitmap> {
    let exe_path = group.exe_path.as_deref()?.trim();
    if exe_path.is_empty() {
        return None;
    }

    let wide_path = to_wide_null(exe_path);
    unsafe {
        let mut sfi = SHFILEINFOW::default();
        let res = SHGetFileInfoW(
            PCWSTR(wide_path.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX,
        );
        if res == 0 {
            return None;
        }

        for list_id in [SHIL_JUMBO as i32, SHIL_EXTRALARGE as i32] {
            if let Ok(image_list) = SHGetImageList::<IImageList>(list_id) {
                if let Ok(hicon) = image_list.GetIcon(sfi.iIcon, ILD_TRANSPARENT.0) {
                    let _icon_guard = OwnedIconGuard(hicon);
                    if let Some(bmp) = hicon_to_bgra(hicon) {
                        if let Some(cropped) = crop_top_left_jumbo_if_needed(bmp) {
                            return Some(cropped);
                        }
                    }
                }
            }
        }
    }
    None
}

/// Tier 3: Query icon directly from window handle (`WM_GETICON` / `GetClassLongPtrW`).
fn extract_tier3_window_icon(group: &AppGroup) -> Option<BgraBitmap> {
    if !group.primary_hwnd.is_valid() {
        return None;
    }
    let hwnd = group.primary_hwnd.to_hwnd();

    unsafe {
        for icon_type in [ICON_BIG, ICON_SMALL2, ICON_SMALL] {
            let mut result: usize = 0;
            let ok = SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(icon_type as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                100,
                Some(&mut result),
            );
            if ok.0 != 0 && result != 0 {
                let hicon = HICON(result as *mut _);
                if let Some(bmp) = hicon_to_bgra(hicon) {
                    if let Some(cropped) = crop_top_left_jumbo_if_needed(bmp) {
                        return Some(cropped);
                    }
                }
            }
        }

        for index in [GCLP_HICON, GCLP_HICONSM] {
            let raw = GetClassLongPtrW(hwnd, index);
            if raw != 0 {
                let hicon = HICON(raw as *mut _);
                if let Some(bmp) = hicon_to_bgra(hicon) {
                    if let Some(cropped) = crop_top_left_jumbo_if_needed(bmp) {
                        return Some(cropped);
                    }
                }
            }
        }
    }
    None
}

unsafe fn hbitmap_to_bgra(hbm: HBITMAP) -> Option<BgraBitmap> {
    if hbm.is_invalid() {
        return None;
    }
    let mut bm = BITMAP::default();
    if GetObjectW(
        HGDIOBJ(hbm.0),
        size_of::<BITMAP>() as i32,
        Some(&mut bm as *mut BITMAP as *mut _),
    ) == 0
    {
        return None;
    }

    let width = bm.bmWidth;
    let height = bm.bmHeight.abs();
    if width <= 0 || height <= 0 {
        return None;
    }

    let hdc = GetDC(HWND::default());
    if hdc.is_invalid() {
        return None;
    }
    let _dc_guard = ScreenDcGuard(hdc);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut data = vec![0u8; (width as usize) * (height as usize) * 4];
    let lines = GetDIBits(
        hdc,
        hbm,
        0,
        height as u32,
        Some(data.as_mut_ptr() as *mut _),
        &mut bmi,
        DIB_RGB_COLORS,
    );
    if lines == 0 {
        return None;
    }

    Some(BgraBitmap {
        width: width as u32,
        height: height as u32,
        data,
        has_alpha_mask: true,
    })
}

unsafe fn hicon_to_bgra(hicon: HICON) -> Option<BgraBitmap> {
    if hicon.is_invalid() {
        return None;
    }

    let mut info = ICONINFO::default();
    if GetIconInfo(hicon, &mut info).is_err() {
        return None;
    }
    let _color_guard = GdiObjectGuard(HGDIOBJ(info.hbmColor.0));
    let _mask_guard = GdiObjectGuard(HGDIOBJ(info.hbmMask.0));

    if !info.hbmColor.is_invalid() {
        let mut bmp = hbitmap_to_bgra(info.hbmColor)?;
        let all_alpha_zero = bmp.data.chunks_exact(4).all(|px| px[3] == 0);
        if all_alpha_zero && !info.hbmMask.is_invalid() {
            if let Some(mask) = hbitmap_to_bgra(info.hbmMask) {
                if mask.width == bmp.width && mask.height >= bmp.height {
                    for (px, mpx) in bmp
                        .data
                        .chunks_exact_mut(4)
                        .zip(mask.data.chunks_exact(4))
                    {
                        // In a 1-bit AND mask expanded to 32bpp, 0x000000 = opaque, 0xFFFFFF = transparent.
                        let is_transparent = mpx[0] != 0 || mpx[1] != 0 || mpx[2] != 0;
                        px[3] = if is_transparent { 0 } else { 255 };
                    }
                }
            }
        }
        return Some(bmp);
    }

    // Monochrome icon (no hbmColor; hbmMask contains AND mask above XOR mask)
    if !info.hbmMask.is_invalid() {
        let full_mask = hbitmap_to_bgra(info.hbmMask)?;
        let half_h = full_mask.height / 2;
        if full_mask.width == 0 || half_h == 0 {
            return None;
        }
        let row_bytes = (full_mask.width as usize) * 4;
        let and_slice = &full_mask.data[..row_bytes * (half_h as usize)];
        let xor_slice = &full_mask.data[row_bytes * (half_h as usize)..];
        let mut data = vec![0u8; row_bytes * (half_h as usize)];
        for ((dst, and_px), xor_px) in data
            .chunks_exact_mut(4)
            .zip(and_slice.chunks_exact(4))
            .zip(xor_slice.chunks_exact(4))
        {
            let transparent = and_px[0] != 0;
            if transparent {
                dst.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                dst[0] = xor_px[0];
                dst[1] = xor_px[1];
                dst[2] = xor_px[2];
                dst[3] = 255;
            }
        }
        return Some(BgraBitmap {
            width: full_mask.width,
            height: half_h,
            data,
            has_alpha_mask: true,
        });
    }

    None
}

/// Convert premultiplied ARGB (`PARGB`) returned by `IShellItemImageFactory` to straight-alpha BGRA8.
fn unpremultiply_if_pargb(bmp: &mut BgraBitmap) {
    let mut has_partial_alpha = false;
    let mut has_channel_exceeding_alpha = false;

    for px in bmp.data.chunks_exact(4) {
        let a = px[3];
        if a > 0 && a < 255 {
            has_partial_alpha = true;
        }
        if px[0] > a || px[1] > a || px[2] > a {
            has_channel_exceeding_alpha = true;
            break;
        }
    }

    if !has_channel_exceeding_alpha && has_partial_alpha {
        for px in bmp.data.chunks_exact_mut(4) {
            let a = px[3] as u32;
            if a > 0 && a < 255 {
                px[0] = ((px[0] as u32 * 255 + a / 2) / a).min(255) as u8;
                px[1] = ((px[1] as u32 * 255 + a / 2) / a).min(255) as u8;
                px[2] = ((px[2] as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
}

/// Detect legacy small icons placed in the top-left corner of a `SHIL_JUMBO` (256×256) canvas
/// and crop tightly to a square bounding box so they fill the tile cleanly.
/// Returns `None` if no pixels have `alpha > 8` (blank/empty icon).
pub(crate) fn crop_top_left_jumbo_if_needed(bmp: BgraBitmap) -> Option<BgraBitmap> {
    let w = bmp.width;
    let h = bmp.height;
    if w == 0 || h == 0 || bmp.data.len() < (w as usize) * (h as usize) * 4 {
        return None;
    }

    let mut min_x = w;
    let mut min_y = h;
    let mut max_x = 0u32;
    let mut max_y = 0u32;
    let mut any_visible = false;

    for y in 0..h {
        let row_offset = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            let alpha = bmp.data[row_offset + (x as usize) * 4 + 3];
            if alpha > 8 {
                any_visible = true;
                if x < min_x {
                    min_x = x;
                }
                if y < min_y {
                    min_y = y;
                }
                if x > max_x {
                    max_x = x;
                }
                if y > max_y {
                    max_y = y;
                }
            }
        }
    }

    if !any_visible {
        return None;
    }

    let bbox_w = max_x - min_x + 1;
    let bbox_h = max_y - min_y + 1;

    // Legacy SHIL_JUMBO quirk: <45% of width & height and sitting in the top-left quadrant
    if bbox_w * 100 < w * 45 && bbox_h * 100 < h * 45 && max_x < w / 2 && max_y < h / 2 {
        let side = bbox_w.max(bbox_h).min(w).min(h);
        let cx = min_x + bbox_w / 2;
        let cy = min_y + bbox_h / 2;
        let crop_x = cx.saturating_sub(side / 2).min(w - side);
        let crop_y = cy.saturating_sub(side / 2).min(h - side);

        let mut cropped = vec![0u8; (side as usize) * (side as usize) * 4];
        for row in 0..side {
            let src_start = (((crop_y + row) as usize) * (w as usize) + (crop_x as usize)) * 4;
            let src_end = src_start + (side as usize) * 4;
            let dst_start = (row as usize) * (side as usize) * 4;
            let dst_end = dst_start + (side as usize) * 4;
            cropped[dst_start..dst_end].copy_from_slice(&bmp.data[src_start..src_end]);
        }

        return Some(BgraBitmap {
            width: side,
            height: side,
            data: cropped,
            has_alpha_mask: true,
        });
    }

    Some(bmp)
}

/// Tier 4: Deterministic 128×128 macOS-style rounded-square gradient monogram icon.
pub(crate) fn generate_fallback_monogram(app_id: &AppId, app_name: &str) -> BgraBitmap {
    let size = FALLBACK_ICON_SIZE;
    let (top_rgb, bottom_rgb) = pick_palette_gradient(app_id.as_str());

    let mut data = vec![0u8; (size as usize) * (size as usize) * 4];
    let fsize = size as f32;
    let pad = 4.0f32;
    let half = fsize * 0.5 - pad;
    let radius = 26.0f32;
    let center = fsize * 0.5;

    for y in 0..size {
        let py = y as f32 + 0.5 - center;
        let t_grad = ((y as f32 - pad) / (fsize - pad * 2.0)).clamp(0.0, 1.0);
        let base_r = lerp_u8(top_rgb[0], bottom_rgb[0], t_grad);
        let base_g = lerp_u8(top_rgb[1], bottom_rgb[1], t_grad);
        let base_b = lerp_u8(top_rgb[2], bottom_rgb[2], t_grad);

        // Subtle upper sheen
        let sheen = ((1.0 - t_grad) * 0.14).max(0.0);
        let r = ((base_r as f32) + (255.0 - base_r as f32) * sheen).min(255.0) as u8;
        let g = ((base_g as f32) + (255.0 - base_g as f32) * sheen).min(255.0) as u8;
        let b = ((base_b as f32) + (255.0 - base_b as f32) * sheen).min(255.0) as u8;

        for x in 0..size {
            let px = x as f32 + 0.5 - center;
            let dist = rounded_box_sdf(px, py, half - radius, radius);
            let coverage = (0.5 - dist).clamp(0.0, 1.0);
            let alpha = (coverage * 255.0).round() as u8;

            // Subtle inner 1px rim highlight near edge
            let rim = if dist > -1.8 && dist < 0.0 {
                let rim_t = (1.0 - (-dist / 1.8)) * 0.16;
                rim_t
            } else {
                0.0
            };

            let idx = ((y * size + x) * 4) as usize;
            data[idx] = ((b as f32) + (255.0 - b as f32) * rim).min(255.0) as u8;
            data[idx + 1] = ((g as f32) + (255.0 - g as f32) * rim).min(255.0) as u8;
            data[idx + 2] = ((r as f32) + (255.0 - r as f32) * rim).min(255.0) as u8;
            data[idx + 3] = alpha;
        }
    }

    let monogram = extract_monogram_char(app_name);
    if !draw_monogram_with_gdi(&mut data, size, monogram) {
        draw_monogram_ascii_fallback(&mut data, size, monogram);
    }

    BgraBitmap {
        width: size,
        height: size,
        data,
        has_alpha_mask: true,
    }
}

fn rounded_box_sdf(px: f32, py: f32, inner_half: f32, radius: f32) -> f32 {
    let qx = px.abs() - inner_half;
    let qy = py.abs() - inner_half;
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - radius
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    ((a as f32) + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8
}

fn fnv1a_hash(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in s.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn pick_palette_gradient(app_id: &str) -> ([u8; 3], [u8; 3]) {
    const PALETTE: &[([u8; 3], [u8; 3])] = &[
        ([56, 152, 255], [22, 92, 214]),   // Ocean Blue
        ([94, 92, 230], [54, 52, 163]),    // Indigo
        ([191, 90, 242], [137, 45, 198]),  // Violet
        ([255, 55, 95], [198, 28, 68]),    // Rose Crimson
        ([255, 149, 0], [218, 92, 0]),     // Warm Amber
        ([48, 209, 88], [20, 152, 62]),    // Emerald
        ([50, 173, 230], [16, 122, 178]),  // Sky Teal
        ([108, 122, 137], [62, 74, 88]),   // Graphite Slate
    ];
    let idx = (fnv1a_hash(app_id) as usize) % PALETTE.len();
    PALETTE[idx]
}

fn extract_monogram_char(app_name: &str) -> char {
    let chosen = app_name
        .chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| app_name.chars().find(|c| !c.is_whitespace()))
        .unwrap_or('A');
    chosen.to_uppercase().next().unwrap_or(chosen)
}

fn draw_monogram_with_gdi(bgra: &mut [u8], size: u32, ch: char) -> bool {
    unsafe {
        let hdc = CreateCompatibleDC(HDC::default());
        if hdc.is_invalid() {
            return false;
        }
        let _dc_guard = MemoryDcGuard(hdc);

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size as i32,
                biHeight: -(size as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut bits_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
        let hbm = match CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
            Ok(h) if !h.is_invalid() && !bits_ptr.is_null() => h,
            _ => return false,
        };
        let _hbm_guard = GdiObjectGuard(HGDIOBJ(hbm.0));

        let old_bm = SelectObject(hdc, HGDIOBJ(hbm.0));
        let face = to_wide_null("Segoe UI");
        let font = CreateFontW(
            -(size as i32 * 56 / 100),
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_TT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            CLEARTYPE_QUALITY.0 as u32,
            (DEFAULT_PITCH.0 | FF_SWISS.0) as u32,
            PCWSTR(face.as_ptr()),
        );
        if font.is_invalid() {
            SelectObject(hdc, old_bm);
            return false;
        }
        let _font_guard = GdiObjectGuard(HGDIOBJ(font.0));
        let old_font = SelectObject(hdc, HGDIOBJ(font.0));

        let byte_len = (size as usize) * (size as usize) * 4;
        std::ptr::write_bytes(bits_ptr as *mut u8, 0, byte_len);

        SetBkMode(hdc, TRANSPARENT);
        SetBkColor(hdc, windows::Win32::Foundation::COLORREF(0x0000_0000));
        SetTextColor(hdc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));

        let mut text_utf16: Vec<u16> = ch.encode_utf16(&mut [0; 2]).to_vec();
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: size as i32,
            bottom: size as i32,
        };
        let drawn = DrawTextW(
            hdc,
            &mut text_utf16,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(hdc, old_font);
        SelectObject(hdc, old_bm);

        if drawn == 0 {
            return false;
        }

        let mask = std::slice::from_raw_parts(bits_ptr as *const u8, byte_len);
        let mut any_glyph_pixel = false;
        for (dst, src) in bgra.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
            // Average RGB coverage produced by ClearType/antialiasing
            let cov = ((src[0] as u16 + src[1] as u16 + src[2] as u16) / 3) as u8;
            if cov > 0 {
                any_glyph_pixel = true;
                let a = (cov as f32 / 255.0) * 0.96;
                dst[0] = lerp_u8(dst[0], 255, a);
                dst[1] = lerp_u8(dst[1], 255, a);
                dst[2] = lerp_u8(dst[2], 255, a);
            }
        }
        any_glyph_pixel
    }
}

fn draw_monogram_ascii_fallback(bgra: &mut [u8], size: u32, ch: char) {
    let glyph = ascii_5x7_glyph(ch);
    let scale = (size / 11).max(4);
    let glyph_w = 5 * scale;
    let glyph_h = 7 * scale;
    let ox = (size - glyph_w) / 2;
    let oy = (size - glyph_h) / 2;

    for row in 0..7u32 {
        let bits = glyph[row as usize];
        for col in 0..5u32 {
            if (bits & (1 << (4 - col))) != 0 {
                for sy in 0..scale {
                    for sx in 0..scale {
                        let x = ox + col * scale + sx;
                        let y = oy + row * scale + sy;
                        let idx = ((y * size + x) * 4) as usize;
                        if idx + 3 < bgra.len() {
                            bgra[idx] = 255;
                            bgra[idx + 1] = 255;
                            bgra[idx + 2] = 255;
                        }
                    }
                }
            }
        }
    }
}

fn ascii_5x7_glyph(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0'..='9' => [0b01110, 0b10011, 0b10101, 0b10101, 0b11001, 0b10001, 0b01110],
        _ => [0b01110, 0b10001, 0b00010, 0b00100, 0b00100, 0b00000, 0b00100],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::HwndKey;

    #[test]
    fn fallback_monogram_is_128x128_deterministic_and_non_blank() {
        let id = AppId::new("exe:c:\\apps\\flowstage.exe");
        let bmp1 = generate_fallback_monogram(&id, "FlowStage");
        let bmp2 = generate_fallback_monogram(&id, "FlowStage");

        assert_eq!(bmp1.width, 128);
        assert_eq!(bmp1.height, 128);
        assert_eq!(bmp1.data.len(), 128 * 128 * 4);
        assert_eq!(bmp1.data, bmp2.data);

        // Corners should be transparent (rounded square), center should be opaque
        assert_eq!(bmp1.data[3], 0);
        let center_idx = ((64 * 128 + 64) * 4) as usize;
        assert_eq!(bmp1.data[center_idx + 3], 255);

        // Different app_ids should still produce valid non-blank icons
        let cjk_bmp = generate_fallback_monogram(&AppId::new("aumid:wechat"), "微信");
        assert_eq!(cjk_bmp.width, 128);
        assert_eq!(cjk_bmp.height, 128);
        assert!(cjk_bmp.data.chunks_exact(4).any(|px| px[3] > 200));
    }

    #[test]
    fn get_or_load_bitmap_never_returns_none() {
        let mut loader = IconLoader::new();
        let group = AppGroup {
            app_id: AppId::new("pid:99999"),
            app_name: "Custom Tool".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(0),
            windows: Vec::new(),
        };

        let bmp = loader.get_or_load_bitmap(&group).expect("fallback must succeed");
        assert_eq!(bmp.width, 128);
        assert_eq!(bmp.height, 128);
        assert!(loader.bitmap_cache.contains_key(&group.app_id));

        loader.clear_cache();
        assert!(loader.bitmap_cache.is_empty());
    }

    #[test]
    fn jumbo_top_left_crop_extracts_tight_square_from_corner() {
        let w = 256u32;
        let h = 256u32;
        let mut data = vec![0u8; (w * h * 4) as usize];

        // Paint a 32x32 legacy icon in the top-left corner (x: 0..32, y: 0..32)
        for y in 0..32u32 {
            for x in 0..32u32 {
                let idx = ((y * w + x) * 4) as usize;
                data[idx] = 200;
                data[idx + 1] = 100;
                data[idx + 2] = 50;
                data[idx + 3] = 255;
            }
        }

        let bmp = BgraBitmap {
            width: w,
            height: h,
            data,
            has_alpha_mask: true,
        };
        let cropped = crop_top_left_jumbo_if_needed(bmp).expect("should crop non-empty icon");
        assert_eq!(cropped.width, 32);
        assert_eq!(cropped.height, 32);
        assert_eq!(cropped.data.len(), 32 * 32 * 4);
        assert!(cropped.data.chunks_exact(4).all(|px| px[3] == 255));
    }

    #[test]
    fn jumbo_crop_preserves_full_size_icon_and_rejects_empty() {
        // Full 256x256 icon should not be cropped
        let mut full = vec![0u8; 256 * 256 * 4];
        for y in 16..240u32 {
            for x in 16..240u32 {
                let idx = ((y * 256 + x) * 4) as usize;
                full[idx + 3] = 255;
            }
        }
        let res = crop_top_left_jumbo_if_needed(BgraBitmap {
            width: 256,
            height: 256,
            data: full,
            has_alpha_mask: true,
        })
        .expect("full icon should stay");
        assert_eq!(res.width, 256);
        assert_eq!(res.height, 256);

        // Completely transparent canvas should return None
        let empty = vec![0u8; 256 * 256 * 4];
        assert!(crop_top_left_jumbo_if_needed(BgraBitmap {
            width: 256,
            height: 256,
            data: empty,
            has_alpha_mask: true,
        })
        .is_none());
    }
}

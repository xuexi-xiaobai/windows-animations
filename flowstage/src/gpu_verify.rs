//! Hardware D3D11 + Direct2D/DirectWrite offscreen visual & performance verification.
//! Renders real 2560x1600 scenes through the production RenderPipeline + Animator + Layout + IconLoader
//! on the physical GPU, measures per-frame GPU time, and exports BMPs for visual inspection.

use crate::animator::Animator;
use crate::config::FlowStageConfig;
use crate::gpu::GpuContext;
use crate::icon_loader::IconLoader;
use crate::render::pipeline::RenderPipeline;
use crate::types::{
    AppGroup, AppId, BgraBitmap, GpuTexture, HwndKey, InputEvent, MonitorInfo, RectPx,
    TextureProvider, WindowEntry,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

struct MockTextures {
    backdrop: GpuTexture,
    windows: HashMap<HwndKey, GpuTexture>,
    icons: HashMap<AppId, GpuTexture>,
}

impl TextureProvider for MockTextures {
    fn backdrop(&self) -> Option<&GpuTexture> {
        Some(&self.backdrop)
    }
    fn wallpaper(&self) -> Option<&GpuTexture> {
        Some(&self.backdrop)
    }
    fn window_texture(&self, hwnd: HwndKey) -> Option<&GpuTexture> {
        self.windows.get(&hwnd)
    }
    fn app_icon(&self, app_id: &AppId) -> Option<&GpuTexture> {
        self.icons.get(app_id)
    }
}

fn make_wallpaper_bmp(w: u32, h: u32) -> BgraBitmap {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        let ty = y as f32 / h as f32;
        for x in 0..w {
            let tx = x as f32 / w as f32;
            // Rich macOS Sequoia-like deep dusk gradient with luminous aurora ribbons
            let wave1 = ((tx * 4.5 + ty * 2.2).sin() * 0.5 + 0.5).powf(2.0);
            let wave2 = ((tx * 3.1 - ty * 3.8 + 1.2).cos() * 0.5 + 0.5).powf(2.5);
            let r = (24.0 + ty * 54.0 + wave1 * 92.0 + wave2 * 26.0).clamp(0.0, 255.0) as u8;
            let g = (38.0 + (1.0 - ty) * 62.0 + wave2 * 105.0 + wave1 * 28.0).clamp(0.0, 255.0) as u8;
            let b = (78.0 + (1.0 - ty) * 95.0 + wave1 * 72.0 + wave2 * 64.0).clamp(0.0, 255.0) as u8;
            let i = ((y * w + x) * 4) as usize;
            data[i] = b;
            data[i + 1] = g;
            data[i + 2] = r;
            data[i + 3] = 255;
        }
    }
    BgraBitmap {
        width: w,
        height: h,
        data,
        has_alpha_mask: false,
    }
}

fn make_mock_window_bmp(
    w: u32,
    h: u32,
    accent: [u8; 3],
    dark_mode: bool,
    custom_corner_px: Option<f32>,
) -> BgraBitmap {
    let mut data = vec![0u8; (w * h * 4) as usize];
    let bg = if dark_mode { [30u8, 32, 38] } else { [244u8, 246, 250] };
    let bar = if dark_mode { [22u8, 24, 30] } else { [226u8, 232, 240] };
    let sidebar = if dark_mode { [25u8, 27, 33] } else { [235u8, 239, 245] };
    let card = if dark_mode { [42u8, 46, 56] } else { [255u8, 255, 255] };
    let hx = w as f32 * 0.5;
    let hy = h as f32 * 0.5;

    for y in 0..h {
        for x in 0..w {
            let mut rgb = bg;
            if y < 38 {
                rgb = bar;
                // Accent tab strip
                if x > 24 && x < 180 && y > 8 && y < 34 {
                    rgb = accent;
                }
            } else if x < w / 5 {
                rgb = sidebar;
                if (y % 36) > 10 && (y % 36) < 22 && x > 16 && x < (w / 5 - 18) {
                    rgb = [
                        ((rgb[0] as u16 + accent[0] as u16) / 2) as u8,
                        ((rgb[1] as u16 + accent[1] as u16) / 2) as u8,
                        ((rgb[2] as u16 + accent[2] as u16) / 2) as u8,
                    ];
                }
            } else {
                // Content blocks
                let cx = x - w / 5;
                let cy = y - 38;
                if cx > 28 && cx + 28 < (w - w / 5) && cy > 24 && cy < 130 {
                    rgb = card;
                } else if cx > 28 && cx + 28 < (w - w / 5) && cy > 152 && cy + 28 < (h - 38) {
                    rgb = card;
                    // Colored header line inside content
                    if cy > 164 && cy < 180 && cx > 48 && cx < 260 {
                        rgb = accent;
                    }
                }
            }
            let alpha_f = if let Some(r) = custom_corner_px {
                let r = r.min(hx).min(hy);
                let px = (x as f32 + 0.5 - hx).abs() - (hx - r);
                let py = (y as f32 + 0.5 - hy).abs() - (hy - r);
                let dist = px.max(0.0).hypot(py.max(0.0)) + px.max(py).min(0.0) - r;
                (0.5 - dist).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let i = ((y * w + x) * 4) as usize;
            data[i] = (rgb[2] as f32 * alpha_f).round() as u8;
            data[i + 1] = (rgb[1] as f32 * alpha_f).round() as u8;
            data[i + 2] = (rgb[0] as f32 * alpha_f).round() as u8;
            data[i + 3] = (alpha_f * 255.0).round() as u8;
        }
    }
    BgraBitmap {
        width: w,
        height: h,
        data,
        has_alpha_mask: custom_corner_px.is_some(),
    }
}

fn readback_and_save_bmp(
    gpu: &GpuContext,
    rt_tex: &ID3D11Texture2D,
    wallpaper: Option<&BgraBitmap>,
    out_path: &Path,
) {
    unsafe {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        rt_tex.GetDesc(&mut desc);
        let w = desc.Width;
        let h = desc.Height;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        gpu.device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
            .expect("create staging");
        let staging = staging.unwrap();
        gpu.context.CopyResource(&staging, rt_tex);

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("map staging");

        let pitch = mapped.RowPitch as usize;
        let src = std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize);

        // Composite premultiplied overlay onto wallpaper (simulating DWM DirectComposition!)
        let mut rgb_out = vec![0u8; (w * h * 3) as usize];
        for y in 0..h as usize {
            let row_off = y * pitch;
            for x in 0..w as usize {
                let s = row_off + x * 4;
                let sb = src[s] as f32 / 255.0;
                let sg = src[s + 1] as f32 / 255.0;
                let sr = src[s + 2] as f32 / 255.0;
                let sa = src[s + 3] as f32 / 255.0;

                let (db, dg, dr) = if let Some(wp) = wallpaper {
                    let wx = (x * wp.width as usize / w as usize).min(wp.width as usize - 1);
                    let wy = (y * wp.height as usize / h as usize).min(wp.height as usize - 1);
                    let wi = (wy * wp.width as usize + wx) * 4;
                    (
                        wp.data[wi] as f32 / 255.0,
                        wp.data[wi + 1] as f32 / 255.0,
                        wp.data[wi + 2] as f32 / 255.0,
                    )
                } else {
                    (0.0, 0.0, 0.0)
                };

                // Premultiplied over: out = src + dst * (1 - sa)
                let ob = (sb + db * (1.0 - sa)).clamp(0.0, 1.0);
                let og = (sg + dg * (1.0 - sa)).clamp(0.0, 1.0);
                let or = (sr + dr * (1.0 - sa)).clamp(0.0, 1.0);

                // BMP stores rows bottom-up, BGR order
                let dst_y = (h as usize - 1) - y;
                let d = (dst_y * w as usize + x) * 3;
                rgb_out[d] = (ob * 255.0).round() as u8;
                rgb_out[d + 1] = (og * 255.0).round() as u8;
                rgb_out[d + 2] = (or * 255.0).round() as u8;
            }
        }
        gpu.context.Unmap(&staging, 0);

        // Write 24-bit BMP (row size is already multiple of 4 when width % 4 == 0; 2560 % 4 == 0)
        let row_bytes = (w * 3) as usize;
        let pad = (4 - (row_bytes % 4)) % 4;
        let pixel_bytes = (row_bytes + pad) * h as usize;
        let file_size = 54 + pixel_bytes;

        let mut f = File::create(out_path).expect("create bmp");
        let mut hdr = [0u8; 54];
        hdr[0..2].copy_from_slice(b"BM");
        hdr[2..6].copy_from_slice(&(file_size as u32).to_le_bytes());
        hdr[10..14].copy_from_slice(&54u32.to_le_bytes());
        hdr[14..18].copy_from_slice(&40u32.to_le_bytes());
        hdr[18..22].copy_from_slice(&(w as i32).to_le_bytes());
        hdr[22..26].copy_from_slice(&(h as i32).to_le_bytes());
        hdr[26..28].copy_from_slice(&1u16.to_le_bytes());
        hdr[28..30].copy_from_slice(&24u16.to_le_bytes());
        hdr[34..38].copy_from_slice(&(pixel_bytes as u32).to_le_bytes());
        f.write_all(&hdr).unwrap();
        if pad == 0 {
            f.write_all(&rgb_out).unwrap();
        } else {
            let zeros = [0u8; 4];
            for y in 0..h as usize {
                f.write_all(&rgb_out[y * row_bytes..(y + 1) * row_bytes])
                    .unwrap();
                f.write_all(&zeros[..pad]).unwrap();
            }
        }
    }
}

fn build_demo_groups() -> Vec<AppGroup> {
    let make_win = |hwnd: isize,
                    app_id: &str,
                    app_name: &str,
                    title: &str,
                    r: RectPx,
                    z: usize,
                    is_minimized: bool,
                    is_maximized: bool,
                    corner_radius_dp: f32,
                    has_custom_shape: bool| {
        WindowEntry {
            hwnd: HwndKey(hwnd),
            pid: 1000 + z as u32,
            app_id: AppId::new(app_id),
            app_name: app_name.to_string(),
            title: title.to_string(),
            exe_path: None,
            aumid: None,
            rect: r,
            is_minimized,
            is_maximized,
            corner_radius_dp,
            has_custom_shape,
            z_order: z,
        }
    };

    vec![
        AppGroup {
            app_id: AppId::new("exe:msedge.exe"),
            app_name: "Microsoft Edge".to_string(),
            exe_path: Some(r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe".into()),
            aumid: None,
            primary_hwnd: HwndKey(101),
            windows: vec![
                make_win(
                    101,
                    "exe:msedge.exe",
                    "Microsoft Edge",
                    "GitHub - FlowStage macOS Switcher",
                    RectPx::new(140, 90, 1580, 1030),
                    0,
                    false,
                    false,
                    8.0,
                    false,
                ),
                make_win(
                    102,
                    "exe:msedge.exe",
                    "Microsoft Edge",
                    "Rust Windows 0.58 文档与 D3D11 着色器参考",
                    RectPx::new(300, 150, 1740, 1090),
                    1,
                    false,
                    false,
                    8.0,
                    false,
                ),
                make_win(
                    103,
                    "exe:msedge.exe",
                    "Microsoft Edge",
                    "哔哩哔哩 - macOS 动效拆解",
                    RectPx::new(460, 200, 1900, 1140),
                    2,
                    false,
                    false,
                    8.0,
                    false,
                ),
            ],
        },
        AppGroup {
            app_id: AppId::new("exe:explorer.exe"),
            app_name: "文件资源管理器".to_string(),
            exe_path: Some(r"C:\Windows\explorer.exe".into()),
            aumid: None,
            primary_hwnd: HwndKey(201),
            windows: vec![
                make_win(
                    201,
                    "exe:explorer.exe",
                    "文件资源管理器",
                    "Windows _animations — flowstage",
                    RectPx::new(220, 260, 1280, 980),
                    3,
                    false,
                    false,
                    8.0,
                    false,
                ),
                make_win(
                    202,
                    "exe:explorer.exe",
                    "文件资源管理器",
                    "下载 — 论文资料",
                    RectPx::new(420, 320, 1480, 1040),
                    4,
                    false,
                    false,
                    8.0,
                    false,
                ),
            ],
        },
        AppGroup {
            app_id: AppId::new("exe:code.exe"),
            app_name: "VS Code".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(301),
            windows: vec![make_win(
                301,
                "exe:code.exe",
                "VS Code",
                "pipeline.rs — flowstage — Visual Studio Code",
                RectPx::new(0, 0, 2560, 1520),
                5,
                false,
                true,
                0.0,
                false,
            )],
        },
        AppGroup {
            app_id: AppId::new("exe:zotero.exe"),
            app_name: "Zotero".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(401),
            windows: vec![make_win(
                401,
                "exe:zotero.exe",
                "Zotero",
                "基于出行距离的城市轨道交通补贴优化模型",
                RectPx::new(0, 0, 2560, 1520),
                6,
                false,
                true,
                0.0,
                false,
            )],
        },
        AppGroup {
            app_id: AppId::new("exe:cloudmusic.exe"),
            app_name: "音乐".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(501),
            windows: vec![make_win(
                501,
                "exe:cloudmusic.exe",
                "音乐",
                "正在播放 — 网易云音乐",
                RectPx::new(560, 220, 1740, 1000),
                7,
                false,
                false,
                8.0,
                false,
            )],
        },
        AppGroup {
            app_id: AppId::new("exe:wechat.exe"),
            app_name: "微信".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(601),
            windows: vec![make_win(
                601,
                "exe:wechat.exe",
                "微信",
                "微信",
                RectPx::new(820, 310, 1580, 950),
                8,
                false,
                false,
                8.0,
                false,
            )],
        },
        AppGroup {
            app_id: AppId::new("aumid:microsoft.windowscalculator"),
            app_name: "计算器".to_string(),
            exe_path: None,
            aumid: None,
            primary_hwnd: HwndKey(701),
            windows: vec![make_win(
                701,
                "aumid:microsoft.windowscalculator",
                "计算器",
                "计算器",
                RectPx::new(1820, 360, 2220, 920),
                9,
                false,
                false,
                0.0,
                true,
            )],
        },
        AppGroup {
            app_id: AppId::new("exe:notepad.exe"),
            app_name: "记事本".to_string(),
            exe_path: Some(r"C:\Windows\System32\notepad.exe".into()),
            aumid: None,
            primary_hwnd: HwndKey(801),
            windows: vec![make_win(
                801,
                "exe:notepad.exe",
                "记事本",
                "无标题 - 记事本 (已最小化)",
                RectPx::new(320, 220, 1180, 860),
                10,
                true,
                false,
                8.0,
                false,
            )],
        },
    ]
}

fn compute_cards_screen_coverage_pct(
    cards: &[crate::types::WindowCardPose],
    screen_w: u32,
    screen_h: u32,
) -> (f64, f64) {
    let sw = screen_w as f32;
    let sh = screen_h as f32;
    let screen_area = (sw as f64 * sh as f64).max(1.0);

    let mut xs: Vec<f32> = Vec::with_capacity(cards.len() * 2);
    let mut ys: Vec<f32> = Vec::with_capacity(cards.len() * 2);
    let mut sum_area = 0.0f64;

    for c in cards {
        let x0 = c.rect.x.clamp(0.0, sw);
        let x1 = c.rect.right().clamp(0.0, sw);
        let y0 = c.rect.y.clamp(0.0, sh);
        let y1 = c.rect.bottom().clamp(0.0, sh);
        if x1 > x0 && y1 > y0 {
            xs.push(x0);
            xs.push(x1);
            ys.push(y0);
            ys.push(y1);
            sum_area += (x1 - x0) as f64 * (y1 - y0) as f64;
        }
    }

    xs.sort_by(|a, b| a.total_cmp(b));
    xs.dedup();
    ys.sort_by(|a, b| a.total_cmp(b));
    ys.dedup();

    let mut union_area = 0.0f64;
    for ix in 0..xs.len().saturating_sub(1) {
        let dx = xs[ix + 1] - xs[ix];
        if dx <= 0.0 {
            continue;
        }
        let cx = (xs[ix] + xs[ix + 1]) * 0.5;
        for iy in 0..ys.len().saturating_sub(1) {
            let dy = ys[iy + 1] - ys[iy];
            if dy <= 0.0 {
                continue;
            }
            let cy = (ys[iy] + ys[iy + 1]) * 0.5;
            if cards.iter().any(|c| c.rect.contains(cx, cy)) {
                union_area += dx as f64 * dy as f64;
            }
        }
    }

    (
        (union_area / screen_area) * 100.0,
        (sum_area / screen_area) * 100.0,
    )
}

#[test]
fn hardware_gpu_visual_and_perf_verify() {
    let gpu = GpuContext::new_for_primary_monitor().expect("GPU init on RTX 5060");
    let mut pipeline = RenderPipeline::new(&gpu).expect("RenderPipeline init");

    // Target 2560x1600 @ 150% DPI (matching user's display) with taskbar-safe work_rect (2560x1528)
    let monitor = MonitorInfo {
        rect: RectPx::new(0, 0, 2560, 1600),
        work_rect: RectPx::new(0, 0, 2560, 1600 - 72),
        width: 2560,
        height: 1600,
        dpi: 144,
        scale_factor: 1.5,
        refresh_hz: 180,
    };
    let w = monitor.work_rect.width() as u32;
    let h = monitor.work_rect.height() as u32;

    let rt_desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let rt_tex: ID3D11Texture2D = unsafe {
        let mut t = None;
        gpu.device
            .CreateTexture2D(&rt_desc, None, Some(&mut t))
            .expect("create RT");
        t.unwrap()
    };

    let wallpaper_bmp = make_wallpaper_bmp(1280, 800);
    let backdrop_tex = GpuContext::upload_bgra_bitmap(&gpu.device, &wallpaper_bmp).unwrap();

    let groups = build_demo_groups();
    let mut icons_loader = IconLoader::new();
    let mut icons_map = HashMap::new();
    for g in &groups {
        if let Some(tex) = icons_loader.get_or_load_gpu(&gpu.device, g) {
            icons_map.insert(g.app_id.clone(), tex.clone());
        }
    }

    let mut win_map = HashMap::new();
    let specs: &[(isize, u32, u32, [u8; 3], bool, Option<f32>)] = &[
        (101, 720, 470, [52, 148, 255], true, None),
        (102, 720, 470, [64, 185, 162], false, None),
        (103, 720, 470, [242, 114, 156], true, None),
        (201, 530, 360, [245, 190, 65], true, None),
        (202, 530, 360, [235, 168, 52], false, None),
        (301, 640, 380, [48, 130, 240], true, None),
        (401, 640, 380, [220, 74, 74], false, None),
        (501, 590, 390, [232, 68, 86], true, None),
        (601, 480, 400, [56, 198, 108], false, None),
        (701, 400, 560, [120, 140, 248], true, Some(48.0)),
        (801, 520, 400, [140, 148, 165], false, None),
    ];
    for &(hwnd, bw, bh, accent, dark, custom_corner) in specs {
        let bmp = make_mock_window_bmp(bw, bh, accent, dark, custom_corner);
        let tex = GpuContext::upload_bgra_bitmap(&gpu.device, &bmp).unwrap();
        win_map.insert(HwndKey(hwnd), tex);
    }

    let textures = MockTextures {
        backdrop: backdrop_tex,
        windows: win_map,
        icons: icons_map,
    };

    let out_dir = Path::new("verify_out");
    fs::create_dir_all(out_dir).unwrap();

    let cfg = FlowStageConfig::default();
    let mut anim = Animator::new(monitor, cfg);
    let mut now = Instant::now();

    // --- Scene 1: Fixed-order Alt+Tab HUD with foreground dot under VS Code (index 2),
    //              previous-foreground dashed outline around File Explorer (index 1),
    //              while hovering Microsoft Edge (index 0) to expand its 3 previews above ---
    anim.open_alt_tab_ordered(
        groups.clone(),
        Some(groups[2].app_id.clone()),
        Some(groups[1].app_id.clone()),
        false,
        false,
        now,
    );
    for _ in 0..45 {
        now += Duration::from_millis(6);
        let _ = anim.tick(1.0 / 180.0, now);
    }
    let (scene_pre, _) = anim.tick(1.0 / 180.0, now);
    let edge_center = scene_pre.hud_icons[0].icon_rect.center();
    let _ = anim.handle_input(
        InputEvent::PointerMove {
            x: (edge_center.x - 40.0).max(0.0),
            y: (edge_center.y - 40.0).max(0.0),
        },
        now,
    );
    let _ = anim.handle_input(
        InputEvent::PointerMove {
            x: edge_center.x,
            y: edge_center.y,
        },
        now,
    );
    // Dwell past 110ms hover delay + settle spring
    for _ in 0..80 {
        now += Duration::from_millis(6);
        let _ = anim.tick(1.0 / 180.0, now);
    }
    let (scene1, _) = anim.tick(1.0 / 180.0, now);
    assert!(scene1.hud_panel.is_some(), "Alt+Tab HUD panel must exist");
    assert!(
        scene1.preview_panel.is_some(),
        "Alt+Tab hover preview panel must expand above HUD"
    );
    assert_eq!(
        scene1.hud_icons.len(),
        8,
        "Alt+Tab HUD must include all 7 open apps plus the 1 minimized app"
    );
    assert!(
        scene1
            .hud_icons
            .iter()
            .any(|ic| ic.app_id == AppId::new("exe:notepad.exe")),
        "Alt+Tab HUD must still include minimized Notepad"
    );
    assert!(
        scene1.hud_icons[2].is_foreground && !scene1.hud_icons[2].is_previous_foreground,
        "VS Code (index 2) must carry the foreground indicator dot and NOT previous-foreground outline"
    );
    assert!(
        scene1.hud_icons[1].is_previous_foreground && !scene1.hud_icons[1].is_foreground,
        "File Explorer (index 1) must carry the previous-foreground dashed outline and NOT foreground dot"
    );
    assert!(
        !scene1.hud_icons[0].is_foreground && !scene1.hud_icons[0].is_previous_foreground,
        "Microsoft Edge (index 0) must NOT carry foreground or previous-foreground indicators"
    );
    assert_eq!(
        scene1.window_cards.len(),
        3,
        "Hovering Edge must show all 3 Edge preview cards"
    );
    pipeline
        .render_scene(&gpu, &rt_tex, &scene1, &textures)
        .expect("render scene1");
    readback_and_save_bmp(
        &gpu,
        &rt_tex,
        Some(&wallpaper_bmp),
        &out_dir.join("verify_01_alttab_hover.bmp"),
    );

    // --- Scene 2: Win+Tab Mission Control with 7-app organic magnetic layout over vivid wallpaper ---
    let mc_groups = crate::filter_non_minimized_groups(groups.clone());
    assert_eq!(
        mc_groups.len(),
        7,
        "Mission Control filter must drop empty minimized-only groups"
    );
    anim.open_mission_control(mc_groups.clone(), now);
    let (scene2_frame0, _) = anim.tick(0.0, now);
    assert_eq!(
        scene2_frame0.backdrop_alpha, 1.0,
        "Mission Control Frame 0 backdrop must be 100% opaque to mask real windows underneath"
    );
    assert_eq!(
        scene2_frame0.blur_strength, 0.0,
        "Mission Control Frame 0 blur must start at 0.0"
    );
    let work_w = monitor.work_rect.width() as f32;
    let work_h = monitor.work_rect.height() as f32;
    for c in &scene2_frame0.window_cards {
        let win = mc_groups
            .iter()
            .flat_map(|g| g.windows.iter())
            .find(|w| w.hwnd == c.hwnd)
            .expect("Frame 0 card must correspond to a WindowEntry in mc_groups");
        let is_full_bleed = win.is_maximized
            || (win.rect.width() as f32 >= work_w * 0.98
                && win.rect.height() as f32 >= work_h * 0.98);
        if is_full_bleed {
            assert_eq!(
                c.shadow_strength, 0.0,
                "Full-bleed/maximized card {:?} must have shadow_strength == 0.0 at Frame 0, got {}",
                c.hwnd, c.shadow_strength
            );
        } else {
            assert!(
                c.shadow_strength >= 0.40 && (c.shadow_scale - 1.0).abs() < 0.01,
                "Floating card {:?} must retain continuous DWM desktop shadow at Frame 0 (shadow_strength={}, shadow_scale={})",
                c.hwnd, c.shadow_strength, c.shadow_scale
            );
        }
    }
    for _ in 0..100 {
        now += Duration::from_millis(6);
        let _ = anim.tick(1.0 / 180.0, now);
    }
    let (scene2, _) = anim.tick(1.0 / 180.0, now);
    assert!(scene2.backdrop_alpha > 0.9, "Mission Control backdrop active");
    assert_eq!(scene2.window_cards.len(), 10);
    assert_eq!(scene2.group_badges.len(), 7);
    for c in &scene2.window_cards {
        assert!(
            c.shadow_strength >= 0.40 && c.shadow_scale > 0.0 && c.shadow_scale <= 1.0,
            "Settled Mission Control card {:?} must have shadow_strength >= 0.40 and 0 < shadow_scale <= 1.0 (got strength={}, scale={})",
            c.hwnd, c.shadow_strength, c.shadow_scale
        );
    }
    assert!(
        !scene2.window_cards.iter().any(|c| c.hwnd == HwndKey(801)),
        "Mission Control must exclude minimized windows"
    );
    let (coverage_pct, sum_area_pct) =
        compute_cards_screen_coverage_pct(&scene2.window_cards, w, h);
    println!(
        "[Mission Control Coverage] union={coverage_pct:.2}%, sum={sum_area_pct:.2}% across {} cards ({w}x{h})",
        scene2.window_cards.len()
    );
    assert!(
        coverage_pct > 25.0 && coverage_pct <= 95.0,
        "Mission Control screen coverage out of expected range: {coverage_pct:.2}%"
    );
    pipeline
        .render_scene(&gpu, &rt_tex, &scene2, &textures)
        .expect("render scene2");
    readback_and_save_bmp(
        &gpu,
        &rt_tex,
        Some(&wallpaper_bmp),
        &out_dir.join("verify_02_mission_stacked.bmp"),
    );

    // --- Scene 3: Win+Tab Mission Control with mouse hovering 音乐 (solid blue frame + centered pill) ---
    let music_card = scene2
        .window_cards
        .iter()
        .find(|c| c.hwnd == HwndKey(501))
        .expect("音乐 card must exist in Mission Control");
    let music_center = music_card.rect.center();
    let _ = anim.handle_input(
        InputEvent::PointerMove {
            x: music_center.x,
            y: music_center.y,
        },
        now,
    );
    for _ in 0..90 {
        now += Duration::from_millis(6);
        let _ = anim.tick(1.0 / 180.0, now);
    }
    let (scene3, _) = anim.tick(1.0 / 180.0, now);
    let music_hovered = scene3
        .window_cards
        .iter()
        .find(|c| c.hwnd == HwndKey(501))
        .expect("音乐 card must exist in scene3");
    assert!(
        music_hovered.highlight > 0.85,
        "Hovered 音乐 card must show crisp blue selection border"
    );
    assert!(
        music_hovered.show_title_pill && music_hovered.center_label && music_hovered.title_alpha > 0.85,
        "Hovered 音乐 card must show centered frosted app-name pill"
    );
    pipeline
        .render_scene(&gpu, &rt_tex, &scene3, &textures)
        .expect("render scene3");
    readback_and_save_bmp(
        &gpu,
        &rt_tex,
        Some(&wallpaper_bmp),
        &out_dir.join("verify_03_mission_expanded.bmp"),
    );

    // --- Performance Benchmark (P1): 60 frames at work_rect size with GPU Flush ---
    let bench_frames = 60u32;
    let t0 = Instant::now();
    for _ in 0..bench_frames {
        pipeline
            .render_scene(&gpu, &rt_tex, &scene3, &textures)
            .expect("bench render");
    }
    unsafe {
        gpu.context.Flush();
    }
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let avg_ms = elapsed_ms / bench_frames as f64;
    let est_fps = 1000.0 / avg_ms;
    println!(
        "[GPU PERF {w}x{h}] {bench_frames} frames in {elapsed_ms:.2} ms -> avg {avg_ms:.3} ms/frame (~{est_fps:.0} FPS)"
    );
    assert!(
        avg_ms < 2.5,
        "P1 failed: avg frame time {avg_ms:.3}ms >= 2.5ms"
    );
}

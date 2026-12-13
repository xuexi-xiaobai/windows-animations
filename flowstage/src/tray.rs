//! [Hydrogen-5] Native Windows system tray icon and context menu for FlowStage.
#![allow(dead_code)]

use crate::types::TrayCommand;
use crossbeam_channel::Sender;
use std::ffi::c_void;
use std::mem::size_of;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_CLASS_ALREADY_EXISTS, HMODULE, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject, HBITMAP};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, ChangeWindowMessageFilterEx, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetSystemMetrics, GetWindowLongPtrW, LoadIconW, LoadImageW, PeekMessageW, PostMessageW,
    RegisterClassExW, RegisterWindowMessageW, SetForegroundWindow, SetWindowLongPtrW,
    TrackPopupMenu, TranslateMessage, CREATESTRUCTW, GWLP_USERDATA, HICON, ICONINFO,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, MSG, MSGFLT_ALLOW, PM_REMOVE, SM_CXSMICON, SM_CYSMICON, TPM_RIGHTBUTTON, WM_APP,
    WM_COMMAND, WM_LBUTTONDBLCLK, WM_NCCREATE, WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WNDCLASSEXW,
    WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

const WM_TRAYICON: u32 = WM_APP + 1;
const TRAY_ICON_ID: u32 = 1;

const CMD_ALT_TAB: usize = 1001;
const CMD_MISSION_CONTROL: usize = 1002;
const CMD_TOGGLE_PAUSE: usize = 1003;
const CMD_TOGGLE_AUTOSTART: usize = 1004;
const CMD_RESTART_AS_ADMIN: usize = 1005;
const CMD_RELOAD_CONFIG: usize = 1006;
const CMD_EXIT: usize = 1007;

struct TrayState {
    tx: Sender<TrayCommand>,
    paused: bool,
    is_admin: bool,
    autostart_enabled: bool,
    taskbar_created_msg: u32,
    icon: HICON,
}

pub struct TrayIcon {
    hwnd: HWND,
    icon: HICON,
    owns_icon: bool,
}

impl TrayIcon {
    pub fn new(
        tx: Sender<TrayCommand>,
        is_admin: bool,
        autostart_enabled: bool,
    ) -> Result<Self, windows::core::Error> {
        unsafe {
            let hinstance = GetModuleHandleW(None)?;
            let cx = GetSystemMetrics(SM_CXSMICON).max(16);
            let cy = GetSystemMetrics(SM_CYSMICON).max(16);

            let (icon, owns_icon) = match load_embedded_tray_icon(hinstance, cx, cy) {
                Some(h) => (h, true),
                None => match create_flowstage_tray_icon() {
                    Some(h) => (h, true),
                    None => (LoadIconW(None, IDI_APPLICATION)?, false),
                },
            };

            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: Default::default(),
                lpfnWndProc: Some(tray_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance.into(),
                hIcon: icon,
                hCursor: Default::default(),
                hbrBackground: Default::default(),
                lpszMenuName: PCWSTR::null(),
                lpszClassName: w!("FlowStageTrayClass"),
                hIconSm: icon,
            };

            if RegisterClassExW(&wc) == 0 {
                let err = GetLastError();
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    if owns_icon {
                        let _ = DestroyIcon(icon);
                    }
                    return Err(windows::core::Error::from_win32());
                }
            }

            let taskbar_created_msg = RegisterWindowMessageW(w!("TaskbarCreated"));
            let state = Box::new(TrayState {
                tx,
                paused: false,
                is_admin,
                autostart_enabled,
                taskbar_created_msg,
                icon,
            });
            let state_ptr = Box::into_raw(state);

            let hwnd = match CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("FlowStageTrayClass"),
                w!("FlowStageTray"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                hinstance,
                Some(state_ptr as *const c_void),
            ) {
                Ok(h) => {
                    if taskbar_created_msg != 0 {
                        let _ = ChangeWindowMessageFilterEx(
                            h,
                            taskbar_created_msg,
                            MSGFLT_ALLOW,
                            None,
                        );
                    }
                    h
                },
                Err(e) => {
                    drop(Box::from_raw(state_ptr));
                    if owns_icon {
                        let _ = DestroyIcon(icon);
                    }
                    return Err(e);
                }
            };

            let nid = build_notify_icon_data(hwnd, icon, tray_tooltip(false, is_admin));
            if !Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                let _ = DestroyWindow(hwnd);
                if owns_icon {
                    let _ = DestroyIcon(icon);
                }
                return Err(windows::core::Error::from_win32());
            }

            Ok(Self {
                hwnd,
                icon,
                owns_icon,
            })
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut TrayState;
            let is_admin = if !ptr.is_null() {
                (*ptr).paused = paused;
                (*ptr).is_admin
            } else {
                false
            };
            let tip = tray_tooltip(paused, is_admin);
            let nid = build_notify_icon_data(self.hwnd, self.icon, tip);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    pub fn set_autostart_enabled(&mut self, enabled: bool) {
        unsafe {
            let ptr = GetWindowLongPtrW(self.hwnd, GWLP_USERDATA) as *mut TrayState;
            if !ptr.is_null() {
                (*ptr).autostart_enabled = enabled;
            }
        }
    }

    pub fn pump_messages(&self) {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, self.hwnd, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.0.is_null() {
                let mut nid = NOTIFYICONDATAW {
                    cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: TRAY_ICON_ID,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
                let _ = DestroyWindow(self.hwnd);
                self.hwnd = HWND::default();
            }
            if self.owns_icon && !self.icon.0.is_null() {
                let _ = DestroyIcon(self.icon);
                self.icon = HICON::default();
            }
        }
    }
}

fn tray_tooltip(paused: bool, is_admin: bool) -> &'static str {
    match (is_admin, paused) {
        (true, false) => "FlowStage - 运行中 (管理员)",
        (true, true) => "FlowStage - 已暂停 (管理员)",
        (false, false) => "FlowStage - 运行中",
        (false, true) => "FlowStage - 已暂停",
    }
}

fn build_notify_icon_data(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: icon,
        ..Default::default()
    };
    copy_wide_tip(&mut nid.szTip, tip);
    nid
}

fn copy_wide_tip(dst: &mut [u16; 128], text: &str) {
    let mut i = 0usize;
    for unit in text.encode_utf16() {
        if i + 1 >= dst.len() {
            break;
        }
        dst[i] = unit;
        i += 1;
    }
    dst[i] = 0;
}

unsafe fn show_context_menu(hwnd: HWND, paused: bool, is_admin: bool, autostart_enabled: bool) {
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_ALT_TAB,
        w!("打开 Alt+Tab 切换器"),
    );
    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_MISSION_CONTROL,
        w!("打开调度中心 (Win+Tab)"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

    let pause_label = if paused {
        w!("恢复拦截")
    } else {
        w!("暂停拦截")
    };
    let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_label);

    let autostart_flags = MF_STRING
        | if autostart_enabled {
            MF_CHECKED
        } else {
            MF_UNCHECKED
        };
    let _ = AppendMenuW(
        menu,
        autostart_flags,
        CMD_TOGGLE_AUTOSTART,
        w!("开机自启动 (管理员)"),
    );
    if !is_admin {
        let _ = AppendMenuW(
            menu,
            MF_STRING,
            CMD_RESTART_AS_ADMIN,
            w!("以管理员身份重启"),
        );
    }

    let _ = AppendMenuW(
        menu,
        MF_STRING,
        CMD_RELOAD_CONFIG,
        w!("重载配置 (config.toml)"),
    );
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, w!("退出 FlowStage"));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, 0, hwnd, None);
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu);
}

unsafe fn load_embedded_tray_icon(hinstance: HMODULE, cx: i32, cy: i32) -> Option<HICON> {
    let handle = LoadImageW(
        hinstance,
        PCWSTR(1 as *const u16),
        IMAGE_ICON,
        cx,
        cy,
        LR_DEFAULTCOLOR,
    )
    .ok()?;
    if handle.0.is_null() {
        None
    } else {
        Some(HICON(handle.0))
    }
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        lerp_f32(a[0], b[0], t),
        lerp_f32(a[1], b[1], t),
        lerp_f32(a[2], b[2], t),
    ]
}

#[inline]
fn rgb_u8(r: u8, g: u8, b: u8) -> [f32; 3] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0]
}

#[inline]
fn over_premul(dst: [f32; 4], src_rgb: [f32; 3], src_a: f32) -> [f32; 4] {
    let a = src_a.clamp(0.0, 1.0);
    let inv = 1.0 - a;
    [
        src_rgb[0] * a + dst[0] * inv,
        src_rgb[1] * a + dst[1] * inv,
        src_rgb[2] * a + dst[2] * inv,
        a + dst[3] * inv,
    ]
}

#[inline]
fn sd_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = 0.5 * (x0 + x1);
    let cy = 0.5 * (y0 + y1);
    let hx = 0.5 * (x1 - x0) - r;
    let hy = 0.5 * (y1 - y0) - r;
    let dx = (x - cx).abs() - hx;
    let dy = (y - cy).abs() - hy;
    dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r
}

struct CardSpec {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    r: f32,
    top_rgb: [f32; 3],
    top_a: f32,
    bot_rgb: [f32; 3],
    bot_a: f32,
    shadow_a: f32,
    focus_stroke: Option<([f32; 3], f32)>,
}

/// Render the A1 Sunset Amber (琥珀日落) 4-card floating Win+Tab icon into BGRA u32 pixels
/// (`0xAARRGGBB`, straight alpha) using 4x4 supersampling over a 128x128 virtual canvas.
pub(crate) fn render_a1_amber_icon_bgra(size: i32) -> Vec<u32> {
    if size <= 0 {
        return Vec::new();
    }

    let c_amber = rgb_u8(0xfb, 0xbf, 0x24);
    let c_orange = rgb_u8(0xf9, 0x73, 0x16);
    let c_burnt = rgb_u8(0x9a, 0x34, 0x12);
    let c_shadow = rgb_u8(0x43, 0x14, 0x07);
    let c_white = rgb_u8(0xff, 0xff, 0xff);
    let c_peach_hi = rgb_u8(0xff, 0xed, 0xd5);
    let c_peach_lo = rgb_u8(0xfe, 0xd7, 0xaa);
    let c_focus = rgb_u8(0xfd, 0xe6, 0x8a);

    let cards = [
        // Top-left primary card
        CardSpec {
            x0: 20.0,
            y0: 24.0,
            x1: 72.0,
            y1: 60.0,
            r: 9.0,
            top_rgb: c_white,
            top_a: 0.96,
            bot_rgb: c_peach_hi,
            bot_a: 0.90,
            shadow_a: 0.34,
            focus_stroke: None,
        },
        // Top-right secondary card
        CardSpec {
            x0: 78.0,
            y0: 28.0,
            x1: 108.0,
            y1: 56.0,
            r: 8.0,
            top_rgb: c_white,
            top_a: 0.62,
            bot_rgb: c_peach_lo,
            bot_a: 0.34,
            shadow_a: 0.22,
            focus_stroke: None,
        },
        // Bottom-left secondary card
        CardSpec {
            x0: 24.0,
            y0: 68.0,
            x1: 58.0,
            y1: 100.0,
            r: 8.0,
            top_rgb: c_white,
            top_a: 0.62,
            bot_rgb: c_peach_lo,
            bot_a: 0.34,
            shadow_a: 0.22,
            focus_stroke: None,
        },
        // Bottom-right focused card
        CardSpec {
            x0: 64.0,
            y0: 64.0,
            x1: 108.0,
            y1: 102.0,
            r: 9.5,
            top_rgb: c_white,
            top_a: 0.96,
            bot_rgb: c_peach_hi,
            bot_a: 0.90,
            shadow_a: 0.36,
            focus_stroke: Some((c_focus, 2.4)),
        },
    ];

    const GRAD_X0: f32 = 12.0;
    const GRAD_Y0: f32 = 8.0;
    const GRAD_DX: f32 = 116.0 - GRAD_X0;
    const GRAD_DY: f32 = 122.0 - GRAD_Y0;
    const GRAD_DENOM: f32 = GRAD_DX * GRAD_DX + GRAD_DY * GRAD_DY;

    let scale = 128.0 / size as f32;
    let mut pixels = vec![0u32; (size * size) as usize];

    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];

            for sy in 0..4 {
                let uy = (py as f32 + (sy as f32 + 0.5) * 0.25) * scale;
                for sx in 0..4 {
                    let ux = (px as f32 + (sx as f32 + 0.5) * 0.25) * scale;

                    let d_bg = sd_rounded_rect(ux, uy, 6.0, 6.0, 122.0, 122.0, 28.0);
                    let bg_cov = smoothstep(0.6, -0.6, d_bg);
                    if bg_cov <= 0.0 {
                        continue;
                    }

                    let gt = (((ux - GRAD_X0) * GRAD_DX + (uy - GRAD_Y0) * GRAD_DY) / GRAD_DENOM)
                        .clamp(0.0, 1.0);
                    let bg_rgb = if gt <= 0.5 {
                        lerp_rgb(c_amber, c_orange, gt * 2.0)
                    } else {
                        lerp_rgb(c_orange, c_burnt, (gt - 0.5) * 2.0)
                    };

                    let mut sample = [bg_rgb[0], bg_rgb[1], bg_rgb[2], 1.0];

                    // Subtle 1.5px white inner rim
                    let rim_cov = smoothstep(-2.0, -1.1, d_bg) * smoothstep(0.4, -0.2, d_bg);
                    if rim_cov > 0.0 {
                        sample = over_premul(sample, c_white, 0.28 * rim_cov);
                    }

                    for card in &cards {
                        // Soft warm drop shadow (dy = 4)
                        let d_sh =
                            sd_rounded_rect(ux, uy - 4.0, card.x0, card.y0, card.x1, card.y1, card.r);
                        if d_sh < 10.0 {
                            let sh_falloff = if d_sh <= 0.0 {
                                1.0
                            } else {
                                (-d_sh * d_sh / (2.0 * 3.2 * 3.2)).exp()
                            };
                            sample = over_premul(sample, c_shadow, card.shadow_a * sh_falloff);
                        }

                        // Card fill with vertical linear gradient
                        let d_card =
                            sd_rounded_rect(ux, uy, card.x0, card.y0, card.x1, card.y1, card.r);
                        let card_cov = smoothstep(0.6, -0.6, d_card);
                        if card_cov > 0.0 {
                            let ct = ((uy - card.y0) / (card.y1 - card.y0)).clamp(0.0, 1.0);
                            let card_rgb = lerp_rgb(card.top_rgb, card.bot_rgb, ct);
                            let card_a = lerp_f32(card.top_a, card.bot_a, ct) * card_cov;
                            sample = over_premul(sample, card_rgb, card_a);
                        }

                        // Optional focus stroke
                        if let Some((stroke_rgb, stroke_w)) = card.focus_stroke {
                            let half_w = stroke_w * 0.5;
                            let stroke_cov =
                                smoothstep(half_w + 0.5, half_w - 0.5, d_card.abs());
                            if stroke_cov > 0.0 {
                                sample = over_premul(sample, stroke_rgb, 0.98 * stroke_cov);
                            }
                        }
                    }

                    acc[0] += sample[0] * bg_cov;
                    acc[1] += sample[1] * bg_cov;
                    acc[2] += sample[2] * bg_cov;
                    acc[3] += sample[3] * bg_cov;
                }
            }

            let inv_samples = 1.0 / 16.0;
            let a = (acc[3] * inv_samples).clamp(0.0, 1.0);
            let pixel = if a <= 1e-6 {
                0u32
            } else {
                let r = ((acc[0] * inv_samples / a).clamp(0.0, 1.0) * 255.0).round() as u32;
                let g = ((acc[1] * inv_samples / a).clamp(0.0, 1.0) * 255.0).round() as u32;
                let b = ((acc[2] * inv_samples / a).clamp(0.0, 1.0) * 255.0).round() as u32;
                let a_u8 = (a * 255.0).round() as u32;
                (a_u8 << 24) | (r << 16) | (g << 8) | b
            };
            pixels[(py * size + px) as usize] = pixel;
        }
    }

    pixels
}

/// Generate a crisp DPI-aware A1 Sunset Amber FlowStage tray icon.
unsafe fn create_flowstage_tray_icon() -> Option<HICON> {
    let raw_sm = GetSystemMetrics(SM_CXSMICON);
    let size = if raw_sm <= 0 {
        32
    } else {
        raw_sm.clamp(16, 64)
    };
    let pixels = render_a1_amber_icon_bgra(size);

    let color_bmp: HBITMAP = CreateBitmap(
        size,
        size,
        1,
        32,
        Some(pixels.as_ptr() as *const c_void),
    );
    if color_bmp.is_invalid() {
        return None;
    }

    // 1bpp bitmaps passed to CreateBitmap must have 16-bit word-aligned scanlines.
    let mask_stride = ((size + 15) / 16) * 2;
    let mask_bytes = vec![0u8; (mask_stride * size) as usize];
    let mask_bmp: HBITMAP = CreateBitmap(
        size,
        size,
        1,
        1,
        Some(mask_bytes.as_ptr() as *const c_void),
    );
    if mask_bmp.is_invalid() {
        let _ = DeleteObject(color_bmp);
        return None;
    }

    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };
    let hicon = CreateIconIndirect(&ii).ok();
    let _ = DeleteObject(color_bmp);
    let _ = DeleteObject(mask_bmp);
    hicon
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_NCCREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_NCDESTROY => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut TrayState;
            if !ptr.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                drop(Box::from_raw(ptr));
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_TRAYICON => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
            if !ptr.is_null() {
                let state = &*ptr;
                match lparam.0 as u32 {
                    WM_RBUTTONUP => {
                        show_context_menu(hwnd, state.paused, state.is_admin, state.autostart_enabled)
                    }
                    WM_LBUTTONDBLCLK => {
                        let _ = state.tx.try_send(TrayCommand::TriggerMissionControl);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
            if !ptr.is_null() {
                let state = &*ptr;
                let cmd_id = wparam.0 & 0xFFFF;
                let cmd = match cmd_id {
                    CMD_ALT_TAB => Some(TrayCommand::TriggerAltTab),
                    CMD_MISSION_CONTROL => Some(TrayCommand::TriggerMissionControl),
                    CMD_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
                    CMD_TOGGLE_AUTOSTART => Some(TrayCommand::ToggleAutoStart),
                    CMD_RESTART_AS_ADMIN => Some(TrayCommand::RestartAsAdmin),
                    CMD_RELOAD_CONFIG => Some(TrayCommand::ReloadConfig),
                    CMD_EXIT => Some(TrayCommand::Exit),
                    _ => None,
                };
                if let Some(c) = cmd {
                    let _ = state.tx.try_send(c);
                }
            }
            LRESULT(0)
        }
        _ => {
            let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState;
            if !ptr.is_null() {
                let state = &*ptr;
                if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
                    let tip = tray_tooltip(state.paused, state.is_admin);
                    let nid = build_notify_icon_data(hwnd, state.icon, tip);
                    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
                    let _ = state.tx.try_send(TrayCommand::WorkAreaMaybeChanged);
                    return LRESULT(0);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::render_a1_amber_icon_bgra;

    #[test]
    fn render_a1_amber_icon_32px_matches_palette_and_geometry() {
        let size = 32usize;
        let pixels = render_a1_amber_icon_bgra(size as i32);
        assert_eq!(pixels.len(), size * size);

        let unpack = |px: usize, py: usize| -> (u32, u32, u32, u32) {
            let p = pixels[py * size + px];
            ((p >> 24) & 0xFF, (p >> 16) & 0xFF, (p >> 8) & 0xFF, p & 0xFF)
        };

        // Outer corner (0, 0) must be completely transparent
        let (ca, _, _, _) = unpack(0, 0);
        assert_eq!(ca, 0, "corner pixel (0, 0) should be fully transparent");

        // Warm amber background margin pixels: top margin (16, 4) and left margin (4, 16)
        for (px, py) in [(16, 4), (4, 16)] {
            let (a, r, g, b) = unpack(px, py);
            assert!(
                a > 200,
                "amber background at ({px}, {py}) should be opaque, got a={a}"
            );
            assert!(
                r > g && g > b,
                "amber background at ({px}, {py}) should have R > G > B, got ({r}, {g}, {b})"
            );
        }

        // Top-left card center: virtual (46, 42) -> 32px (11, 10)
        let tl_x = (46 * size) / 128;
        let tl_y = (42 * size) / 128;
        let (la, lr, lg, lb) = unpack(tl_x, tl_y);
        assert!(la > 240, "top-left card center should be opaque, got a={la}");
        assert!(
            lr > 220 && lg > 210 && lb > 195,
            "top-left card center should be bright warm white, got ({lr}, {lg}, {lb})"
        );

        // Bottom-right focused card center: virtual (86, 83) -> 32px (21, 20)
        let br_x = (86 * size) / 128;
        let br_y = (83 * size) / 128;
        let (ba, br, bg, bb) = unpack(br_x, br_y);
        assert!(
            ba > 240,
            "bottom-right focused card center should be opaque, got a={ba}"
        );
        assert!(
            br > 220 && bg > 210 && bb > 195,
            "bottom-right focused card center should be bright warm white, got ({br}, {bg}, {bb})"
        );
    }
}

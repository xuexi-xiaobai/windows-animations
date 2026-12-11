use crate::types::EffectStyle;
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos, GetSystemMetrics,
    LoadIconW, LoadImageW, PostMessageW, SetForegroundWindow, TrackPopupMenu, HICON,
    IDI_APPLICATION, IMAGE_ICON, LR_DEFAULTCOLOR, MF_CHECKED, MF_SEPARATOR, MF_STRING,
    MF_UNCHECKED, SM_CXSMICON, SM_CYSMICON, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP,
    WM_CONTEXTMENU, WM_NULL, WM_RBUTTONUP,
};

/// Callback message delivered to the app's message-only window.
pub const WM_TRAY_ICON: u32 = WM_APP + 1;

/// User intent produced by the tray context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleEnabled,
    SelectStyle(EffectStyle),
    ToggleAutostart,
    ReloadConfig,
    Exit,
}

const TRAY_ICON_ID: u32 = 1;

const ID_ENABLED: usize = 1001;
const ID_STYLE_GENIE: usize = 1002;
const ID_STYLE_SPRING: usize = 1003;
const ID_RELOAD: usize = 1004;
const ID_EXIT: usize = 1005;
const ID_AUTOSTART: usize = 1006;

/// Owns the notification-area icon for the lifetime of the app.
pub struct TrayIcon {
    nid: NOTIFYICONDATAW,
    owned_icon: Option<HICON>,
}

fn load_app_tray_icon() -> Result<(HICON, Option<HICON>)> {
    unsafe {
        if let Ok(hmod) = GetModuleHandleW(None::<&PCWSTR>) {
            let hinst = HINSTANCE(hmod.0);
            let cx = GetSystemMetrics(SM_CXSMICON).max(16);
            let cy = GetSystemMetrics(SM_CYSMICON).max(16);
            if let Ok(handle) = LoadImageW(
                hinst,
                PCWSTR(1usize as *const u16),
                IMAGE_ICON,
                cx,
                cy,
                LR_DEFAULTCOLOR,
            ) {
                let hicon = HICON(handle.0);
                if !hicon.is_invalid() {
                    return Ok((hicon, Some(hicon)));
                }
            }
        }
        let fallback = LoadIconW(None::<&HINSTANCE>, IDI_APPLICATION)?;
        Ok((fallback, None))
    }
}

impl TrayIcon {
    pub fn new(hwnd: HWND, elevated: bool) -> Result<Self> {
        let (icon, owned_icon) = load_app_tray_icon()?;

        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_ID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAY_ICON,
            hIcon: icon,
            ..Default::default()
        };
        let tip = if elevated {
            "WinFlow - GPU Window Animations (Admin)"
        } else {
            "WinFlow - GPU Window Animations"
        };
        fill_wide(&mut nid.szTip, tip);

        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if !added.as_bool() {
            if let Some(h) = owned_icon {
                unsafe {
                    let _ = DestroyIcon(h);
                }
            }
            return Err(windows::core::Error::from_win32());
        }

        Ok(Self { nid, owned_icon })
    }

    /// Handle a tray callback. Returns `None` for messages we do not consume.
    ///
    /// The right-click menu is built fresh on every open so checkmarks always
    /// reflect the current config.
    pub fn handle_tray_message(
        &self,
        hwnd: HWND,
        lparam: LPARAM,
        enabled: bool,
        current_style: EffectStyle,
        autostart_enabled: bool,
    ) -> Option<TrayAction> {
        let event = (lparam.0 & 0xFFFF) as u32;
        if event != WM_RBUTTONUP && event != WM_CONTEXTMENU {
            return None;
        }

        unsafe {
            let mut point = POINT { x: 0, y: 0 };
            if GetCursorPos(&mut point).is_err() {
                return None;
            }

            let menu = CreatePopupMenu().ok()?;

            let enabled_flags = if enabled {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            let genie_flags = if current_style == EffectStyle::Genie {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            let spring_flags = if current_style == EffectStyle::SpringScale {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };
            let autostart_flags = if autostart_enabled {
                MF_STRING | MF_CHECKED
            } else {
                MF_STRING | MF_UNCHECKED
            };

            let _ = AppendMenuW(menu, enabled_flags, ID_ENABLED, w!("Enabled"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, genie_flags, ID_STYLE_GENIE, w!("Style: Genie"));
            let _ = AppendMenuW(menu, spring_flags, ID_STYLE_SPRING, w!("Style: Spring Scale"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(
                menu,
                autostart_flags,
                ID_AUTOSTART,
                w!("Run at Startup (Admin)"),
            );
            let _ = AppendMenuW(menu, MF_STRING, ID_RELOAD, w!("Reload Config"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, ID_EXIT, w!("Exit WinFlow"));

            // Required so the popup dismisses correctly when focus moves.
            let _ = SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
                point.x,
                point.y,
                0,
                hwnd,
                None,
            );
            let _ = DestroyMenu(menu);
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));

            match selected.0 as usize {
                ID_ENABLED => Some(TrayAction::ToggleEnabled),
                ID_STYLE_GENIE => Some(TrayAction::SelectStyle(EffectStyle::Genie)),
                ID_STYLE_SPRING => Some(TrayAction::SelectStyle(EffectStyle::SpringScale)),
                ID_AUTOSTART => Some(TrayAction::ToggleAutostart),
                ID_RELOAD => Some(TrayAction::ReloadConfig),
                ID_EXIT => Some(TrayAction::Exit),
                _ => None,
            }
        }
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.nid);
            if let Some(h) = self.owned_icon.take() {
                let _ = DestroyIcon(h);
            }
        }
    }
}

/// Copy `text` into a NUL-terminated fixed-size UTF-16 buffer.
fn fill_wide(dst: &mut [u16], text: &str) {
    for slot in dst.iter_mut() {
        *slot = 0;
    }
    let limit = dst.len().saturating_sub(1);
    for (slot, unit) in dst.iter_mut().zip(text.encode_utf16().take(limit)) {
        *slot = unit;
    }
}

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod animator;
mod autostart;
mod capture;
mod config;
mod gpu;
mod icon_loader;
mod input_hook;
mod layout;
mod render;
mod taskbar;
mod tray;
mod types;
mod window_enum;
#[cfg(test)]
mod gpu_verify;

use animator::Animator;
use capture::CaptureManager;
use config::FlowStageConfig;
use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use gpu::GpuContext;
use icon_loader::IconLoader;
use render::overlay::{ActiveSurface, OverlayWindow};
use render::pipeline::{should_use_half_res_transient_ex, RenderPipeline};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use taskbar::TaskbarBridge;
use tray::TrayIcon;
use types::{
    AnimatorAction, AppId, GpuTexture, HwndKey, InputEvent, OverlayMode, RectPx, TextureProvider,
    TrayCommand,
};
use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, RPC_E_CHANGED_MODE, WAIT_FAILED,
    WAIT_OBJECT_0,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForMultipleObjects, EVENT_MODIFY_STATE,
    INFINITE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    QS_ALLINPUT,
};

struct CliArgs {
    allow_capture: bool,
    shutdown: bool,
    install_autostart: bool,
    uninstall_autostart: bool,
    no_elevate: bool,
    trace: bool,
    audit_events: bool,
    config_path: Option<PathBuf>,
}

impl CliArgs {
    fn parse() -> Self {
        let mut out = Self {
            allow_capture: false,
            shutdown: false,
            install_autostart: false,
            uninstall_autostart: false,
            no_elevate: false,
            trace: false,
            audit_events: false,
            config_path: None,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--allow-capture" => out.allow_capture = true,
                "--shutdown" => out.shutdown = true,
                "--install-autostart" => out.install_autostart = true,
                "--uninstall-autostart" => out.uninstall_autostart = true,
                "--no-elevate" => out.no_elevate = true,
                "--trace" => out.trace = true,
                "--audit-events" => out.audit_events = true,
                "--config" => {
                    if let Some(p) = args.next() {
                        out.config_path = Some(PathBuf::from(p));
                    }
                }
                _ => {}
            }
        }
        out
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Zero-allocation bridge implementing `TextureProvider` over `CaptureManager` + `IconLoader`.
struct FrameTextures<'a> {
    capture: &'a CaptureManager,
    icons: &'a IconLoader,
}

impl<'a> TextureProvider for FrameTextures<'a> {
    fn backdrop(&self) -> Option<&GpuTexture> {
        self.capture.desktop_backdrop()
    }

    fn wallpaper(&self) -> Option<&GpuTexture> {
        self.capture
            .wallpaper_texture()
            .or_else(|| self.capture.desktop_backdrop())
    }

    fn backdrop_generation(&self) -> u64 {
        self.capture.backdrop_generation()
    }

    fn window_texture(&self, hwnd: HwndKey) -> Option<&GpuTexture> {
        self.capture.window_texture(hwnd)
    }

    fn app_icon(&self, app_id: &AppId) -> Option<&GpuTexture> {
        self.icons.get_cached_gpu(app_id)
    }
}

fn signal_existing_shutdown() {
    unsafe {
        if let Ok(evt) = OpenEventW(EVENT_MODIFY_STATE, false, w!("Local\\FlowStageShutdownEvent"))
        {
            let _ = SetEvent(evt);
            let _ = CloseHandle(evt);
        }
    }
}

fn signal_event(raw: isize) {
    if raw != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut core::ffi::c_void));
        }
    }
}

fn wait_for_events_or_messages(handles: &[HANDLE], timeout_ms: u32) -> u32 {
    unsafe { MsgWaitForMultipleObjects(Some(handles), false, timeout_ms, QS_ALLINPUT).0 }
}

fn pump_all_thread_messages() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Spawns a lightweight zero-CPU-idle forwarder that relays channel messages and signals
/// the Win32 wakeup event so the main thread wakes in <0.1ms from `MsgWaitForMultipleObjects`.
fn spawn_wakeup_relay<T: Send + 'static>(
    name: &str,
    rx: Receiver<T>,
    tx: Sender<T>,
    wakeup_raw: isize,
) {
    let _ = std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            while let Ok(item) = rx.recv() {
                if tx.send(item).is_err() {
                    break;
                }
                signal_event(wakeup_raw);
            }
        });
}

fn acquire_single_instance_mutex() -> Option<OwnedHandle> {
    unsafe {
        match CreateMutexW(None, true, w!("Local\\FlowStageSingleInstanceMutex")) {
            Ok(h) => {
                if GetLastError() == ERROR_ALREADY_EXISTS {
                    let _ = CloseHandle(h);
                    None
                } else {
                    Some(OwnedHandle(h))
                }
            }
            Err(_) => None,
        }
    }
}

fn drain_external_foreground(
    fg_app_rx: &Receiver<(AppId, Instant)>,
    app_order: &mut window_enum::AppOrderTracker,
) {
    while let Ok((app_id, ts)) = fg_app_rx.try_recv() {
        app_order.record_external_foreground(app_id, ts);
    }
}

fn main() {
    let cli = CliArgs::parse();
    if cli.shutdown {
        signal_existing_shutdown();
        return;
    }
    if cli.install_autostart {
        match std::env::current_exe() {
            Ok(exe) => {
                if let Err(e) = autostart::enable_autostart_admin(&exe) {
                    eprintln!("[flowstage] Failed to enable autostart: {e}");
                }
            }
            Err(e) => eprintln!("[flowstage] Failed to resolve current_exe: {e}"),
        }
        return;
    }
    if cli.uninstall_autostart {
        if let Err(e) = autostart::disable_autostart_admin() {
            eprintln!("[flowstage] Failed to disable autostart: {e}");
        }
        return;
    }

    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = hr.is_ok() || hr == RPC_E_CHANGED_MODE;
    }

    let config_path = cli
        .config_path
        .unwrap_or_else(FlowStageConfig::default_config_path);
    let mut config = FlowStageConfig::load_or_default(&config_path);
    if cli.allow_capture {
        config.general.exclude_from_capture = false;
    }

    let is_admin = autostart::is_running_as_admin();
    if config.general.run_as_admin && !cli.no_elevate && !is_admin {
        if let Ok(exe) = std::env::current_exe() {
            let mut relaunch_args = Vec::new();
            if cli.allow_capture {
                relaunch_args.push("--allow-capture");
            }
            let args_str = relaunch_args.join(" ");
            if autostart::relaunch_as_admin(&exe, &args_str) {
                return;
            }
        }
    }

    // Single-instance guard (independent from WinFlow).
    let mut instance_mutex = match acquire_single_instance_mutex() {
        Some(m) => Some(m),
        None => return,
    };

    // Cross-desktop graceful shutdown event + private UI-thread stop event + auto-reset wakeup event.
    let shutdown_event = unsafe {
        match CreateEventW(None, true, false, w!("Local\\FlowStageShutdownEvent")) {
            Ok(h) => OwnedHandle(h),
            Err(e) => {
                eprintln!("[flowstage] Failed to create shutdown event: {e}");
                return;
            }
        }
    };
    let ui_stop_event = unsafe {
        match CreateEventW(None, true, false, None) {
            Ok(h) => OwnedHandle(h),
            Err(e) => {
                eprintln!("[flowstage] Failed to create UI stop event: {e}");
                return;
            }
        }
    };
    let wakeup_event = unsafe {
        match CreateEventW(None, false, false, None) {
            Ok(h) => OwnedHandle(h),
            Err(e) => {
                eprintln!("[flowstage] Failed to create wakeup event: {e}");
                return;
            }
        }
    };

    let autostart_enabled = autostart::is_autostart_enabled();

    let mut gpu = match GpuContext::new_for_primary_monitor() {
        Ok(g) => g,
        Err(e) => {
            eprintln!("[flowstage] Failed to initialize GPU context: {e}");
            return;
        }
    };

    let overlay_active = Arc::new(AtomicBool::new(false));
    let enabled_flag = Arc::new(AtomicBool::new(config.general.enabled));
    let overlay_hwnd_atomic = Arc::new(AtomicIsize::new(0));

    let (input_tx, input_rx) = unbounded::<InputEvent>();
    let (tray_tx, tray_rx) = unbounded::<TrayCommand>();
    let (hook_raw_tx, hook_raw_rx) = unbounded::<InputEvent>();
    let (tray_raw_tx, tray_raw_rx) = unbounded::<TrayCommand>();
    let (fg_app_tx, fg_app_rx) = unbounded::<(AppId, Instant)>();
    let (ui_cmd_tx, ui_cmd_rx) = bounded::<UiThreadCommand>(16);

    let wakeup_raw = wakeup_event.0 .0 as isize;
    let shutdown_raw = shutdown_event.0 .0 as isize;
    let ui_stop_raw = ui_stop_event.0 .0 as isize;

    spawn_wakeup_relay("flowstage-input-relay", hook_raw_rx, input_tx.clone(), wakeup_raw);
    spawn_wakeup_relay("flowstage-tray-relay", tray_raw_rx, tray_tx, wakeup_raw);

    let audit_thread = if cli.audit_events {
        let audit_tx = input_tx.clone();
        let audit_stop_raw = ui_stop_raw;
        let audit_wakeup_raw = wakeup_raw;
        std::thread::Builder::new()
            .name("flowstage-audit-events".to_string())
            .spawn(move || unsafe {
                let Ok(ev_wt) = CreateEventW(None, false, false, w!("Local\\FlowStageAuditWinTab"))
                else {
                    return;
                };
                let Ok(ev_at) = CreateEventW(None, false, false, w!("Local\\FlowStageAuditAltTab"))
                else {
                    let _ = CloseHandle(ev_wt);
                    return;
                };
                let Ok(ev_cancel) =
                    CreateEventW(None, false, false, w!("Local\\FlowStageAuditCancel"))
                else {
                    let _ = CloseHandle(ev_wt);
                    let _ = CloseHandle(ev_at);
                    return;
                };
                let handles = [
                    HANDLE(audit_stop_raw as *mut core::ffi::c_void),
                    ev_wt,
                    ev_at,
                    ev_cancel,
                ];
                loop {
                    let wait = WaitForMultipleObjects(&handles, false, INFINITE);
                    if wait == WAIT_OBJECT_0 || wait == WAIT_FAILED {
                        break;
                    }
                    let idx = wait.0.saturating_sub(WAIT_OBJECT_0.0);
                    let ev = match idx {
                        1 => Some(InputEvent::WinTabTrigger),
                        2 => Some(InputEvent::AltTabTrigger { reverse: false }),
                        3 => Some(InputEvent::Cancel),
                        _ => None,
                    };
                    if let Some(ev) = ev {
                        let _ = audit_tx.send(ev);
                        signal_event(audit_wakeup_raw);
                    }
                }
                let _ = CloseHandle(ev_wt);
                let _ = CloseHandle(ev_at);
                let _ = CloseHandle(ev_cancel);
            })
            .ok()
    } else {
        None
    };

    // Spawn dedicated high-responsiveness UI thread owning WH_KEYBOARD_LL + TrayIcon + WinEventHook.
    let taskbar = TaskbarBridge::new();
    let ui_taskbar_hit_map = taskbar.hit_map();
    let ui_overlay_active = Arc::clone(&overlay_active);
    let ui_enabled = Arc::clone(&enabled_flag);
    let ui_overlay_hwnd = Arc::clone(&overlay_hwnd_atomic);
    let mut ui_config = config.clone();
    let ui_hotkeys = config.hotkeys.clone();
    let ui_wakeup_guard = unsafe { CreateEventW(None, false, false, None).ok().map(OwnedHandle) };
    let ui_wakeup_raw = ui_wakeup_guard.as_ref().map(|h| h.0 .0 as isize).unwrap_or(0);

    let ui_thread = std::thread::Builder::new()
        .name("flowstage-ui".to_string())
        .spawn(move || {
            let hook_handle = match input_hook::install_hooks(
                hook_raw_tx,
                ui_overlay_active,
                ui_enabled,
                ui_hotkeys,
                ui_taskbar_hit_map,
            ) {
                Ok(h) => Some(h),
                Err(e) => {
                    eprintln!("[flowstage] Failed to install keyboard hook: {e}");
                    None
                }
            };

            let (fg_hwnd_tx, fg_hwnd_rx) = unbounded::<HwndKey>();
            let fg_hook = window_enum::install_foreground_hook(fg_hwnd_tx);

            let mut tray_icon = match TrayIcon::new(tray_raw_tx, is_admin, autostart_enabled) {
                Ok(t) => Some(t),
                Err(e) => {
                    eprintln!("[flowstage] Tray icon unavailable: {e}");
                    None
                }
            };

            let shutdown_h = HANDLE(shutdown_raw as *mut core::ffi::c_void);
            let ui_stop_h = HANDLE(ui_stop_raw as *mut core::ffi::c_void);
            let mut wait_handles = vec![shutdown_h, ui_stop_h];
            if ui_wakeup_raw != 0 {
                wait_handles.push(HANDLE(ui_wakeup_raw as *mut core::ffi::c_void));
            }

            loop {
                pump_all_thread_messages();
                while let Ok(cmd) = ui_cmd_rx.try_recv() {
                    match cmd {
                        UiThreadCommand::UpdateHotkeys(hk) => {
                            if let Some(h) = &hook_handle {
                                h.update_hotkeys(hk);
                            }
                        }
                        UiThreadCommand::SetPaused(paused) => {
                            if let Some(t) = &mut tray_icon {
                                t.set_paused(paused);
                            }
                        }
                        UiThreadCommand::SetAutoStart(enabled) => {
                            if let Some(t) = &mut tray_icon {
                                t.set_autostart_enabled(enabled);
                            }
                        }
                        UiThreadCommand::UpdateConfig(new_cfg) => {
                            ui_config = new_cfg;
                        }
                        UiThreadCommand::UpdateWorkRect(rect) => {
                            if let Some(h) = &hook_handle {
                                h.update_work_rect(rect);
                            }
                        }
                    }
                }

                while let Ok(hwnd_key) = fg_hwnd_rx.try_recv() {
                    let raw_ov = ui_overlay_hwnd.load(Ordering::Acquire);
                    let own_overlay = if raw_ov != 0 {
                        Some(HwndKey(raw_ov))
                    } else {
                        None
                    };
                    if let Some(app_id) = window_enum::resolve_app_id_for_hwnd(
                        hwnd_key.to_hwnd(),
                        &ui_config,
                        own_overlay,
                    ) {
                        let _ = fg_app_tx.try_send((app_id, Instant::now()));
                    }
                }

                let wait_res = wait_for_events_or_messages(&wait_handles, INFINITE);
                if wait_res == WAIT_OBJECT_0.0 || wait_res == WAIT_OBJECT_0.0 + 1 {
                    break;
                }
            }

            drop(fg_hook);
            drop(tray_icon);
            drop(hook_handle);
        })
        .ok();

    let mut overlay = match OverlayWindow::new(&gpu, config.general.exclude_from_capture, input_tx)
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("[flowstage] Failed to create DirectComposition overlay: {e}");
            signal_event(ui_stop_raw);
            if let Some(t) = ui_thread {
                let _ = t.join();
            }
            return;
        }
    };
    overlay_hwnd_atomic.store(overlay.hwnd().0, Ordering::Release);

    let mut pipeline = match RenderPipeline::new(&gpu) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("[flowstage] Failed to initialize render pipeline: {e}");
            signal_event(ui_stop_raw);
            if let Some(t) = ui_thread {
                let _ = t.join();
            }
            return;
        }
    };

    let mut capture = CaptureManager::new(&gpu);
    capture.set_overlay_hwnd(overlay.hwnd());
    capture.set_allow_dxgi_while_visible(config.general.exclude_from_capture);
    capture.set_desktop_surface_refresh_secs(config.performance.desktop_surface_refresh_secs);
    capture.prewarm_desktop_surface_async(&gpu);
    let mut icons = IconLoader::new();
    // Pre-warm currently open app icons asynchronously off the main thread so the first
    // Win+Tab / Alt+Tab never stalls 100+ ms on Shell COM / disk icon extraction.
    let initial_groups = window_enum::enumerate_app_groups(&config, Some(overlay.hwnd()));
    icons.prewarm_groups_async(&initial_groups);
    let mut app_order = window_enum::AppOrderTracker::new();
    let mut animator = Animator::new(gpu.monitor, config.clone());
    gpu.trim_memory();

    let wait_handles = [shutdown_event.0, wakeup_event.0];
    let mut frame_period = Duration::from_secs_f64(1.0 / gpu.monitor.refresh_hz.max(30) as f64);
    let mut last_tick = Instant::now();
    let mut last_live_refresh = Instant::now();
    let mut needs_redraw = false;
    let mut last_scene_animating = false;
    let mut dissolve_frame_frozen = false;
    let mut idle_since: Option<Instant> = None;
    let mut idle_trimmed = false;
    let mut startup_trim_pending = true;
    let mut anim_burst_start: Option<Instant> = None;
    let mut anim_burst_frames: u32 = 0;

    loop {
        // Pump any pending Win32 messages for our overlay window (mouse move/click/wheel).
        overlay.pump_messages();
        pump_all_thread_messages();

        // Check if shutdown was signaled externally.
        if wait_for_events_or_messages(&[shutdown_event.0], 0) == WAIT_OBJECT_0.0 {
            break;
        }

        let now = Instant::now();
        let mut skip_frame_tick = false;
        if overlay.take_bounds_dirty()
            && sync_monitor_state(
                &mut gpu,
                &mut overlay,
                &mut pipeline,
                &mut capture,
                &mut animator,
                &ui_cmd_tx,
                ui_wakeup_raw,
                &mut frame_period,
                true,
            )
            && animator.is_visible()
        {
            dissolve_frame_frozen = false;
            needs_redraw = true;
        }

        // 1. Process tray commands.
        let mut should_exit = false;
        while let Ok(cmd) = tray_rx.try_recv() {
            match cmd {
                TrayCommand::TriggerAltTab => {
                    startup_trim_pending = false;
                    open_session_alt_tab(
                        &mut gpu,
                        &config,
                        &mut overlay,
                        &mut pipeline,
                        &mut capture,
                        &mut icons,
                        &mut app_order,
                        &fg_app_rx,
                        &mut animator,
                        &overlay_active,
                        &taskbar,
                        &ui_cmd_tx,
                        ui_wakeup_raw,
                        &mut frame_period,
                        false,
                        true, // Opened from tray -> locked so user can browse freely with mouse
                        now,
                    );
                    let now_after = Instant::now();
                    last_tick = now_after.checked_sub(frame_period).unwrap_or(now_after);
                    last_live_refresh = now_after;
                    last_scene_animating = animator.is_visible();
                    capture.set_async_capture_paused(last_scene_animating);
                    dissolve_frame_frozen = false;
                    needs_redraw = false;
                    skip_frame_tick = true;
                    idle_since = None;
                    idle_trimmed = false;
                }
                TrayCommand::TriggerMissionControl => {
                    startup_trim_pending = false;
                    open_session_mission_control(
                        &mut gpu,
                        &config,
                        &mut overlay,
                        &mut pipeline,
                        &mut capture,
                        &mut icons,
                        &mut animator,
                        &overlay_active,
                        &taskbar,
                        &ui_cmd_tx,
                        ui_wakeup_raw,
                        &mut frame_period,
                        now,
                    );
                    let now_after = Instant::now();
                    last_tick = now_after.checked_sub(frame_period).unwrap_or(now_after);
                    last_live_refresh = now_after;
                    last_scene_animating = animator.is_visible();
                    let mc_needs_initial =
                        capture.has_pending_missing_textures(animator.current_groups());
                    capture.set_async_capture_paused(last_scene_animating && !mc_needs_initial);
                    dissolve_frame_frozen = false;
                    needs_redraw = false;
                    skip_frame_tick = true;
                    idle_since = None;
                    idle_trimmed = false;
                }
                TrayCommand::TogglePause => {
                    let next_enabled = !enabled_flag.load(Ordering::Relaxed);
                    enabled_flag.store(next_enabled, Ordering::Release);
                    let _ = ui_cmd_tx.try_send(UiThreadCommand::SetPaused(!next_enabled));
                    signal_event(ui_wakeup_raw);
                    if !next_enabled && animator.is_visible() {
                        let _ = animator.handle_input(InputEvent::Cancel, now);
                        needs_redraw = true;
                    }
                }
                TrayCommand::ReloadConfig => {
                    let mut reloaded = FlowStageConfig::load_or_default(&config_path);
                    if cli.allow_capture {
                        reloaded.general.exclude_from_capture = false;
                    }
                    enabled_flag.store(reloaded.general.enabled, Ordering::Release);
                    overlay.set_exclude_from_capture(reloaded.general.exclude_from_capture);
                    capture.set_allow_dxgi_while_visible(reloaded.general.exclude_from_capture);
                    capture.set_desktop_surface_refresh_secs(
                        reloaded.performance.desktop_surface_refresh_secs,
                    );
                    if reloaded.performance.idle_trim_delay_secs == 0 {
                        idle_since = None;
                        idle_trimmed = false;
                    }
                    let _ = ui_cmd_tx
                        .try_send(UiThreadCommand::UpdateHotkeys(reloaded.hotkeys.clone()));
                    let _ = ui_cmd_tx
                        .try_send(UiThreadCommand::SetPaused(!reloaded.general.enabled));
                    let _ = ui_cmd_tx
                        .try_send(UiThreadCommand::SetAutoStart(autostart::is_autostart_enabled()));
                    let _ = ui_cmd_tx
                        .try_send(UiThreadCommand::UpdateConfig(reloaded.clone()));
                    signal_event(ui_wakeup_raw);
                    animator.update_config(reloaded.clone());
                    config = reloaded;
                    needs_redraw = true;
                }
                TrayCommand::ToggleAutoStart => {
                    let currently_enabled = autostart::is_autostart_enabled();
                    if is_admin {
                        let res = if currently_enabled {
                            autostart::disable_autostart_admin()
                        } else {
                            match std::env::current_exe() {
                                Ok(exe) => autostart::enable_autostart_admin(&exe),
                                Err(e) => Err(format!("Failed to resolve current_exe: {e}")),
                            }
                        };
                        if let Err(e) = res {
                            eprintln!("[flowstage] Failed to toggle autostart: {e}");
                        }
                        let new_state = autostart::is_autostart_enabled();
                        let _ = ui_cmd_tx.try_send(UiThreadCommand::SetAutoStart(new_state));
                        signal_event(ui_wakeup_raw);
                    } else if let Ok(exe) = std::env::current_exe() {
                        let arg = if currently_enabled {
                            "--uninstall-autostart"
                        } else {
                            "--install-autostart"
                        };
                        if autostart::relaunch_as_admin(&exe, arg) {
                            let _ = ui_cmd_tx
                                .try_send(UiThreadCommand::SetAutoStart(!currently_enabled));
                            signal_event(ui_wakeup_raw);
                        }
                    }
                }
                TrayCommand::RestartAsAdmin => {
                    if !is_admin {
                        if let Ok(exe) = std::env::current_exe() {
                            drop(instance_mutex.take());
                            if autostart::relaunch_as_admin(&exe, "") {
                                should_exit = true;
                                break;
                            }
                            instance_mutex = acquire_single_instance_mutex();
                        }
                    }
                }
                TrayCommand::WorkAreaMaybeChanged => {
                    if sync_monitor_state(
                        &mut gpu,
                        &mut overlay,
                        &mut pipeline,
                        &mut capture,
                        &mut animator,
                        &ui_cmd_tx,
                        ui_wakeup_raw,
                        &mut frame_period,
                        true,
                    ) && animator.is_visible()
                    {
                        dissolve_frame_frozen = false;
                        needs_redraw = true;
                    }
                }
                TrayCommand::Exit => {
                    should_exit = true;
                    break;
                }
            }
        }
        if should_exit {
            break;
        }

        // 2. Process keyboard & pointer input events (coalescing consecutive PointerMove bursts).
        let mut pending_move: Option<(f32, f32)> = None;
        while let Ok(ev) = input_rx.try_recv() {
            if let InputEvent::PointerMove { x, y } = ev {
                pending_move = Some((x, y));
                continue;
            }
            if let Some((mx, my)) = pending_move.take() {
                if animator.is_visible() {
                    let (over_interactive, changed) =
                        animator.handle_pointer_move(mx, my, Instant::now());
                    overlay.set_pointer_cursor(over_interactive);
                    if changed {
                        needs_redraw = true;
                    }
                }
            }
            let current_mode = animator.mode();
            match ev {
                InputEvent::AltTabTrigger { reverse }
                    if matches!(current_mode, OverlayMode::Hidden | OverlayMode::MissionControl) =>
                {
                    startup_trim_pending = false;
                    open_session_alt_tab(
                        &mut gpu,
                        &config,
                        &mut overlay,
                        &mut pipeline,
                        &mut capture,
                        &mut icons,
                        &mut app_order,
                        &fg_app_rx,
                        &mut animator,
                        &overlay_active,
                        &taskbar,
                        &ui_cmd_tx,
                        ui_wakeup_raw,
                        &mut frame_period,
                        reverse,
                        false, // Option A: hold Alt, hover icon to expand above, Space to lock
                        now,
                    );
                    let now_after = Instant::now();
                    last_tick = now_after.checked_sub(frame_period).unwrap_or(now_after);
                    last_live_refresh = now_after;
                    last_scene_animating = animator.is_visible();
                    capture.set_async_capture_paused(last_scene_animating);
                    dissolve_frame_frozen = false;
                    needs_redraw = false;
                    skip_frame_tick = true;
                    idle_since = None;
                    idle_trimmed = false;
                }
                InputEvent::WinTabTrigger
                    if !matches!(current_mode, OverlayMode::MissionControl) =>
                {
                    startup_trim_pending = false;
                    open_session_mission_control(
                        &mut gpu,
                        &config,
                        &mut overlay,
                        &mut pipeline,
                        &mut capture,
                        &mut icons,
                        &mut animator,
                        &overlay_active,
                        &taskbar,
                        &ui_cmd_tx,
                        ui_wakeup_raw,
                        &mut frame_period,
                        now,
                    );
                    let now_after = Instant::now();
                    last_tick = now_after.checked_sub(frame_period).unwrap_or(now_after);
                    last_live_refresh = now_after;
                    last_scene_animating = animator.is_visible();
                    let mc_needs_initial =
                        capture.has_pending_missing_textures(animator.current_groups());
                    capture.set_async_capture_paused(last_scene_animating && !mc_needs_initial);
                    dissolve_frame_frozen = false;
                    needs_redraw = false;
                    skip_frame_tick = true;
                    idle_since = None;
                    idle_trimmed = false;
                }
                other => {
                    if animator.is_visible() {
                        let ev_now = Instant::now();
                        let action = animator.handle_input(other, ev_now);
                        handle_animator_action(
                            action,
                            animator.is_visible(),
                            animator.current_groups(),
                            &mut app_order,
                            &gpu,
                            &mut overlay,
                            &capture,
                            &taskbar,
                            &overlay_active,
                        );
                        needs_redraw = animator.is_visible();
                    }
                }
            }
        }
        if let Some((mx, my)) = pending_move.take() {
            if animator.is_visible() {
                let (over_interactive, changed) =
                    animator.handle_pointer_move(mx, my, Instant::now());
                overlay.set_pointer_cursor(over_interactive);
                if changed {
                    needs_redraw = true;
                }
            }
        }

        if skip_frame_tick {
            continue;
        }

        // 3. When hidden, trim GPU/capture/swapchain buffers after configured idle delay
        //    (unless `idle_trim_delay_secs == 0` to keep warm), then sleep with 0% CPU/GPU.
        if !animator.is_visible() {
            last_scene_animating = false;
            let wait_timeout_ms = if config.performance.idle_trim_delay_secs == 0 || idle_trimmed {
                INFINITE
            } else {
                let idle_trim_delay = if startup_trim_pending {
                    Duration::from_secs(config.performance.idle_trim_delay_secs.min(3))
                } else {
                    Duration::from_secs(config.performance.idle_trim_delay_secs)
                };
                let start = *idle_since.get_or_insert_with(Instant::now);
                let elapsed = start.elapsed();
                if elapsed >= idle_trim_delay {
                    if startup_trim_pending {
                        let _ = capture.poll_desktop_surface_only(&gpu);
                        let _ = icons.poll_async_uploads(&gpu.device);
                        startup_trim_pending = false;
                    }
                    capture.trim_idle_resources();
                    pipeline.trim_idle_resources();
                    // Keep compact GPU icon textures warm across idle trims (~1-2 MB) to avoid a
                    // 130ms Shell COM disk stall on cold Win+Tab/Alt+Tab wake.
                    overlay.shrink_for_idle(&gpu);
                    gpu.trim_memory();
                    if cli.trace {
                        eprintln!("flowstage: idle trim done");
                    }
                    idle_trimmed = true;
                    INFINITE
                } else {
                    (idle_trim_delay - elapsed)
                        .as_millis()
                        .clamp(1, (u32::MAX - 1) as u128) as u32
                }
            };
            let wait_res = wait_for_events_or_messages(&wait_handles, wait_timeout_ms);
            if wait_res == WAIT_OBJECT_0.0 {
                break;
            }
            let woke = Instant::now();
            last_tick = woke;
            last_live_refresh = woke;
            continue;
        }
        idle_since = None;
        idle_trimmed = false;

        // 4. Active session: drain external foreground updates, refresh live previews,
        //    poll async uploads, advance 180Hz spring physics, render.
        drain_external_foreground(&fg_app_rx, &mut app_order);
        let is_exiting = animator.is_exiting();
        let live_hwnds = animator.active_live_preview_hwnds();
        let alt_tab_needs_initial_preview = matches!(animator.mode(), OverlayMode::AltTab { .. })
            && !is_exiting
            && live_hwnds.iter().any(|h| !capture.has_window_texture(*h));
        if !live_hwnds.is_empty()
            && !is_exiting
            && (!last_scene_animating || alt_tab_needs_initial_preview)
        {
            let (poll_ms, async_ms, allow_pw) = match animator.mode() {
                OverlayMode::AltTab { .. } => (16u64, 50u64, true),
                OverlayMode::MissionControl => (16u64, 120u64, true),
                OverlayMode::Hidden => (33u64, 120u64, true),
            };
            if alt_tab_needs_initial_preview
                || now.duration_since(last_live_refresh) >= Duration::from_millis(poll_ms)
            {
                last_live_refresh = now;
                if capture.refresh_live_windows_ex(
                    &gpu,
                    animator.current_groups(),
                    &live_hwnds,
                    async_ms,
                    allow_pw,
                    animator.active_exit_activated_hwnd(),
                    now,
                ) {
                    needs_redraw = true;
                }
            }
        }

        if !last_scene_animating && !is_exiting {
            capture.maybe_refresh_desktop_surface_async(&gpu, now);
        }
        if icons.poll_async_uploads(&gpu.device) {
            needs_redraw = true;
        }
        let mc_needs_initial_captures = matches!(animator.mode(), OverlayMode::MissionControl)
            && !is_exiting
            && capture.has_pending_missing_textures(animator.current_groups());
        if !is_exiting {
            let uploaded = if !last_scene_animating || alt_tab_needs_initial_preview {
                capture.poll_async_uploads(&gpu)
            } else if mc_needs_initial_captures {
                capture.poll_async_uploads_budgeted(&gpu, 2)
            } else {
                false
            };
            if uploaded {
                needs_redraw = true;
            }
        }

        let dt_sec = now.duration_since(last_tick).as_secs_f32().clamp(0.0, 0.05);
        last_tick = now;

        let (scene, action) = animator.tick(dt_sec, now);
        let already_hidden_by_action =
            matches!(action, AnimatorAction::Hidden | AnimatorAction::HiddenAndRestore(_));
        handle_animator_action(
            action,
            animator.is_visible(),
            animator.current_groups(),
            &mut app_order,
            &gpu,
            &mut overlay,
            &capture,
            &taskbar,
            &overlay_active,
        );

        if !scene.should_be_visible {
            if let Some(start) = anim_burst_start.take() {
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                let fps = if ms > 0.0 {
                    anim_burst_frames as f64 / (ms / 1000.0)
                } else {
                    0.0
                };
                if cli.trace {
                    eprintln!(
                        "flowstage: animation burst done frames={anim_burst_frames} elapsed={ms:.1}ms effective_fps={fps:.1}"
                    );
                }
                anim_burst_frames = 0;
            }
            last_scene_animating = false;
            dissolve_frame_frozen = false;
            if !already_hidden_by_action {
                overlay.set_pointer_cursor(false);
                overlay.set_interactive(false);
                overlay_active.store(false, Ordering::Release);
                capture.cancel_pending_async_captures();
                taskbar.clear_targets();
                let _ = overlay.clear_and_present_transparent(&gpu);
            }
            needs_redraw = false;
            continue;
        }

        if scene.is_animating && anim_burst_start.is_none() {
            anim_burst_start = Some(Instant::now());
            anim_burst_frames = 0;
        } else if !scene.is_animating {
            if let Some(start) = anim_burst_start.take() {
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                let fps = if ms > 0.0 {
                    anim_burst_frames as f64 / (ms / 1000.0)
                } else {
                    0.0
                };
                if cli.trace {
                    eprintln!(
                        "flowstage: animation burst done frames={anim_burst_frames} elapsed={ms:.1}ms effective_fps={fps:.1}"
                    );
                }
                anim_burst_frames = 0;
            }
        }

        let was_animating = last_scene_animating;
        last_scene_animating = scene.is_animating;
        let mc_still_missing = matches!(scene.mode, OverlayMode::MissionControl)
            && !animator.is_exiting()
            && capture.has_pending_missing_textures(animator.current_groups());
        let pause_async_capture = (scene.allow_half_res_motion && !mc_still_missing)
            || (matches!(scene.mode, OverlayMode::AltTab { .. })
                && scene.is_animating
                && !alt_tab_needs_initial_preview);
        capture.set_async_capture_paused(pause_async_capture);
        let (native_w, native_h) = overlay.surface_size();
        let target_surface = if should_use_half_res_transient_ex(
            &scene,
            native_w,
            native_h,
            animator.is_exiting(),
        ) {
            ActiveSurface::Motion
        } else {
            ActiveSurface::Native
        };
        // Guarantee we always snap back to crisp native resolution as soon as full-screen flight
        // ends or springs settle.
        if (was_animating && !scene.is_animating)
            || (overlay.active_surface() == ActiveSurface::Motion
                && target_surface == ActiveSurface::Native)
        {
            needs_redraw = true;
        }
        if scene.overlay_opacity >= 0.999 {
            dissolve_frame_frozen = false;
        }
        if needs_redraw || scene.is_animating {
            let is_mc_exit_dissolve = scene.mode == OverlayMode::MissionControl
                && scene.overlay_opacity < 0.999;
            if is_mc_exit_dissolve && dissolve_frame_frozen {
                // Cards have already reached origin_rect and the static native-res handoff frame is
                // presented on native_swap_chain: drive the 110ms fade purely via DComp opacity
                // without re-rendering or calling Present(0) on a full-screen 2560x1528 surface.
                let t0 = Instant::now();
                overlay.set_opacity(scene.overlay_opacity);
                let commit_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if scene.is_animating {
                    anim_burst_frames += 1;
                    let frame_crossed_vblank = t0.elapsed() >= frame_period;
                    let t2 = Instant::now();
                    if !frame_crossed_vblank {
                        OverlayWindow::wait_for_vblank(&gpu.output);
                    }
                    let flush_ms = t2.elapsed().as_secs_f64() * 1000.0;
                    if cli.trace && (commit_ms > 3.5 || flush_ms > 7.5) {
                        eprintln!(
                            "flowstage: SlowFrame render_ms=0.00 present_ms={commit_ms:.2} flush_ms={flush_ms:.2}"
                        );
                    }
                }
            } else {
                if let Ok(back_buffer) = overlay.back_buffer_for(target_surface) {
                    let frame_tex = FrameTextures {
                        capture: &capture,
                        icons: &icons,
                    };
                    let logical_size = if target_surface == ActiveSurface::Motion {
                        Some((native_w, native_h))
                    } else {
                        None
                    };
                    let t0 = Instant::now();
                    if let Err(e) = pipeline.render_scene_with_logical_size(
                        &gpu,
                        &back_buffer,
                        logical_size,
                        &scene,
                        &frame_tex,
                    ) {
                        eprintln!("[flowstage] render_scene error: {e}");
                    } else {
                        let render_ms = t0.elapsed().as_secs_f64() * 1000.0;
                        let t1 = Instant::now();
                        let _ = overlay.present_and_commit_surface(
                            &gpu,
                            target_surface,
                            scene.overlay_opacity,
                            false,
                        );
                        let present_ms = t1.elapsed().as_secs_f64() * 1000.0;
                        if is_mc_exit_dissolve {
                            dissolve_frame_frozen = true;
                        }
                        if scene.is_animating {
                            anim_burst_frames += 1;
                            let frame_crossed_vblank = t0.elapsed() >= frame_period;
                            let t2 = Instant::now();
                            if !frame_crossed_vblank {
                                OverlayWindow::wait_for_vblank(&gpu.output);
                            }
                            let flush_ms = t2.elapsed().as_secs_f64() * 1000.0;
                    if cli.trace && (render_ms > 3.5 || present_ms > 2.5 || flush_ms > 7.5) {
                    eprintln!(
                        "flowstage: SlowFrame surf={} cards={} op={:.2} blur={:.3} render_ms={render_ms:.2} present_ms={present_ms:.2} flush_ms={flush_ms:.2}",
                        if target_surface == ActiveSurface::Motion { "M" } else { "N" },
                        scene.window_cards.len(),
                        scene.overlay_opacity,
                        scene.blur_strength
                    );
                }
                        }
                    }
                }
            }
            needs_redraw = false;
        } else {
            // Visible but all springs settled & no new textures -> low-power wait up to 16ms
            // so async captures or pointer/hotkey events wake us immediately with ~0% GPU usage.
            let wait_res = wait_for_events_or_messages(&wait_handles, 16);
            if wait_res == WAIT_OBJECT_0.0 {
                break;
            }
        }
    }

    // Graceful cleanup.
    overlay_active.store(false, Ordering::Release);
    overlay.set_pointer_cursor(false);
    overlay.set_interactive(false);
    let _ = overlay.clear_and_present_transparent(&gpu);
    signal_event(ui_stop_raw);
    if let Some(t) = audit_thread {
        let _ = t.join();
    }
    if let Some(t) = ui_thread {
        let _ = t.join();
    }
    drop(instance_mutex);
}

enum UiThreadCommand {
    UpdateHotkeys(config::HotkeysConfig),
    SetPaused(bool),
    SetAutoStart(bool),
    UpdateConfig(FlowStageConfig),
    UpdateWorkRect(RectPx),
}

#[allow(clippy::too_many_arguments)]
fn sync_monitor_state(
    gpu: &mut GpuContext,
    overlay: &mut OverlayWindow,
    pipeline: &mut RenderPipeline,
    capture: &mut CaptureManager,
    animator: &mut Animator,
    ui_cmd_tx: &Sender<UiThreadCommand>,
    ui_wakeup_raw: isize,
    frame_period: &mut Duration,
    prewarm_bg_if_hidden: bool,
) -> bool {
    let prev = gpu.monitor;
    if !gpu.refresh_monitor_info() {
        return false;
    }
    let curr = gpu.monitor;
    let rect_changed = prev.rect != curr.rect;
    let work_rect_changed = prev.work_rect != curr.work_rect;
    let overlay_rect = if curr.work_rect.is_valid() {
        curr.work_rect
    } else {
        curr.rect
    };

    if overlay.sync_rect(gpu, overlay_rect) {
        pipeline.invalidate_backbuffer_rtvs();
    }
    capture.handle_monitor_change(rect_changed, work_rect_changed);
    if prewarm_bg_if_hidden && !animator.is_visible() && (rect_changed || work_rect_changed) {
        capture.prewarm_desktop_surface_async(gpu);
    }
    animator.set_monitor(curr);
    *frame_period = Duration::from_secs_f64(1.0 / curr.refresh_hz.max(30) as f64);

    if work_rect_changed || rect_changed {
        let _ = ui_cmd_tx.try_send(UiThreadCommand::UpdateWorkRect(overlay_rect));
        signal_event(ui_wakeup_raw);
    }
    true
}

/// Render, present, and synchronize Frame 0 before revealing the overlay so a cold-resized
/// swapchain never flashes an uninitialized black buffer.
#[allow(clippy::too_many_arguments)]
fn render_and_present_frame0(
    gpu: &GpuContext,
    overlay: &mut OverlayWindow,
    pipeline: &mut RenderPipeline,
    capture: &CaptureManager,
    icons: &IconLoader,
    animator: &mut Animator,
    mode_label: &str,
    now: Instant,
) {
    let f0_t0 = Instant::now();
    if overlay.is_shrunk() {
        pipeline.invalidate_backbuffer_rtvs();
    }
    let cold_resized = overlay.ensure_full_size(gpu).unwrap_or(false);
    if cold_resized {
        let (nw, nh) = overlay.surface_size();
        pipeline.prewarm_motion_targets(gpu, nw, nh);
    }
    let (frame0, _) = animator.tick(0.0, now);
    if frame0.should_be_visible {
        if let Ok(back_buffer) = overlay.back_buffer() {
            let frame_tex = FrameTextures { capture, icons };
            if let Err(e) = pipeline.render_scene(gpu, &back_buffer, &frame0, &frame_tex) {
                eprintln!("[flowstage] render_scene {mode_label} frame0 error: {e}");
                let _ = overlay.clear_and_present_transparent(gpu);
            } else {
                let _ = overlay.present_and_commit_surface(
                    gpu,
                    ActiveSurface::Native,
                    frame0.overlay_opacity,
                    false,
                );
            }
            overlay.commit_frame0_and_sync(gpu, cold_resized);
        }
    } else if cold_resized {
        let _ = overlay.clear_and_present_transparent(gpu);
        overlay.set_active_surface(ActiveSurface::Native);
        overlay.commit_frame0_and_sync(gpu, cold_resized);
    }
    eprintln!(
        "flowstage: frame0 mode={mode_label} cold={cold_resized} elapsed={:.2}ms",
        f0_t0.elapsed().as_secs_f64() * 1000.0
    );
}

#[allow(clippy::too_many_arguments)]
fn open_session_alt_tab(
    gpu: &mut GpuContext,
    config: &FlowStageConfig,
    overlay: &mut OverlayWindow,
    pipeline: &mut RenderPipeline,
    capture: &mut CaptureManager,
    icons: &mut IconLoader,
    app_order: &mut window_enum::AppOrderTracker,
    fg_app_rx: &Receiver<(AppId, Instant)>,
    animator: &mut Animator,
    overlay_active: &Arc<AtomicBool>,
    taskbar: &TaskbarBridge,
    ui_cmd_tx: &Sender<UiThreadCommand>,
    ui_wakeup_raw: isize,
    frame_period: &mut Duration,
    reverse: bool,
    locked: bool,
    now: Instant,
) {
    sync_monitor_state(
        gpu,
        overlay,
        pipeline,
        capture,
        animator,
        ui_cmd_tx,
        ui_wakeup_raw,
        frame_period,
        false,
    );
    drain_external_foreground(fg_app_rx, app_order);

    let groups = window_enum::enumerate_app_groups(config, Some(overlay.hwnd()));
    if groups.is_empty() {
        return;
    }

    let (ordered_groups, fg_app, prev_app) = app_order.stabilize(groups);
    taskbar.request_refresh_with_groups(ordered_groups.clone());

    let valid_hwnds: Vec<HwndKey> = ordered_groups
        .iter()
        .flat_map(|g| g.windows.iter().map(|w| w.hwnd))
        .collect();
    capture.evict_closed(&valid_hwnds);
    // Alt+Tab initially renders only the frosted glass icon HUD; avoid cropping or enqueuing
    // PrintWindow for every background window unless the user expands a hover preview tray.
    capture.capture_desktop_backdrop_only(gpu);
    icons.preload_groups(&gpu.device, &ordered_groups);

    animator.open_alt_tab_ordered(ordered_groups, fg_app, prev_app, reverse, locked, now);

    render_and_present_frame0(
        gpu,
        overlay,
        pipeline,
        capture,
        icons,
        animator,
        "alt_tab",
        now,
    );

    overlay_active.store(true, Ordering::Release);
    overlay.set_interactive(true);
}

fn filter_non_minimized_groups(groups: Vec<types::AppGroup>) -> Vec<types::AppGroup> {
    groups
        .into_iter()
        .filter_map(|mut g| {
            g.windows.retain(|w| !w.is_minimized);
            if let Some(first) = g.windows.first() {
                g.primary_hwnd = first.hwnd;
                Some(g)
            } else {
                None
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn open_session_mission_control(
    gpu: &mut GpuContext,
    config: &FlowStageConfig,
    overlay: &mut OverlayWindow,
    pipeline: &mut RenderPipeline,
    capture: &mut CaptureManager,
    icons: &mut IconLoader,
    animator: &mut Animator,
    overlay_active: &Arc<AtomicBool>,
    taskbar: &TaskbarBridge,
    ui_cmd_tx: &Sender<UiThreadCommand>,
    ui_wakeup_raw: isize,
    frame_period: &mut Duration,
    now: Instant,
) {
    sync_monitor_state(
        gpu,
        overlay,
        pipeline,
        capture,
        animator,
        ui_cmd_tx,
        ui_wakeup_raw,
        frame_period,
        false,
    );
    let raw_groups = window_enum::enumerate_app_groups(config, Some(overlay.hwnd()));
    let valid_hwnds: Vec<HwndKey> = raw_groups
        .iter()
        .flat_map(|g| g.windows.iter().map(|w| w.hwnd))
        .collect();
    let taskbar_groups = raw_groups.clone();

    let groups = filter_non_minimized_groups(raw_groups);
    if groups.is_empty() {
        return;
    }
    taskbar.request_refresh_with_groups(taskbar_groups);

    let open_hwnds: Vec<HwndKey> = groups
        .iter()
        .flat_map(|g| g.windows.iter().map(|w| w.hwnd))
        .collect();
    capture.evict_closed(&valid_hwnds);
    capture.set_async_capture_paused(false);
    let desktop_visible_hwnds = capture.capture_desktop_and_visible(gpu, &groups);
    capture.wait_initial_captures(gpu, &open_hwnds, config.performance.initial_capture_wait_ms);
    let missing_visible: Vec<HwndKey> = desktop_visible_hwnds
        .into_iter()
        .filter(|&hwnd| !capture.has_window_texture(hwnd))
        .collect();
    if !missing_visible.is_empty() {
        capture.wait_initial_captures(
            gpu,
            &missing_visible,
            config.performance.visible_capture_wait_ms,
        );
    }
    // Badges have alpha == 0.0 on Mission Control Frame 0, so upload any already-warmed icons
    // immediately and extract missing ones asynchronously off the main thread.
    let _ = icons.poll_async_uploads(&gpu.device);
    icons.prewarm_groups_async(&groups);

    animator.open_mission_control(groups, now);

    // Render and present Frame 0 (100% opaque wallpaper + windows at 100% desktop rects)
    // BEFORE showing the overlay window so there is zero blank/transparent flash frame.
    render_and_present_frame0(
        gpu,
        overlay,
        pipeline,
        capture,
        icons,
        animator,
        "mission_control",
        now,
    );

    overlay_active.store(true, Ordering::Release);
    overlay.set_interactive(true);
}

#[allow(clippy::too_many_arguments)]
fn handle_animator_action(
    action: AnimatorAction,
    animator_still_visible: bool,
    groups: &[types::AppGroup],
    app_order: &mut window_enum::AppOrderTracker,
    gpu: &GpuContext,
    overlay: &mut OverlayWindow,
    capture: &CaptureManager,
    taskbar: &TaskbarBridge,
    overlay_active: &Arc<AtomicBool>,
) {
    match action {
        AnimatorAction::None => {}
        AnimatorAction::ActivateWindow(hwnd) => {
            if let Some(app_id) = groups
                .iter()
                .find(|g| g.windows.iter().any(|w| w.hwnd == hwnd))
                .map(|g| g.app_id.clone())
            {
                app_order.record_activation(app_id, Instant::now());
            }
            if !animator_still_visible {
                overlay.set_pointer_cursor(false);
                overlay.set_interactive(false);
                overlay_active.store(false, Ordering::Release);
                capture.cancel_pending_async_captures();
                taskbar.clear_targets();
                let _ = window_enum::activate_window(hwnd);
                let _ = overlay.clear_and_present_transparent(gpu);
            } else {
                let _ = window_enum::activate_window(hwnd);
            }
        }
        AnimatorAction::Hidden => {
            overlay.set_pointer_cursor(false);
            overlay.set_interactive(false);
            overlay_active.store(false, Ordering::Release);
            capture.cancel_pending_async_captures();
            taskbar.clear_targets();
            let _ = overlay.clear_and_present_transparent(gpu);
        }
        AnimatorAction::HiddenAndRestore(hwnd) => {
            if let Some(app_id) = groups
                .iter()
                .find(|g| g.windows.iter().any(|w| w.hwnd == hwnd))
                .map(|g| g.app_id.clone())
            {
                app_order.record_activation(app_id, Instant::now());
            }
            overlay.set_pointer_cursor(false);
            overlay.set_interactive(false);
            overlay_active.store(false, Ordering::Release);
            capture.cancel_pending_async_captures();
            taskbar.clear_targets();
            let _ = overlay.clear_and_present_transparent(gpu);
            let _ = window_enum::activate_window(hwnd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::filter_non_minimized_groups;
    use crate::types::{AppGroup, AppId, HwndKey, RectPx, WindowEntry};

    fn make_entry(hwnd: isize, app_id: &str, is_minimized: bool) -> WindowEntry {
        WindowEntry {
            hwnd: HwndKey(hwnd),
            pid: 1,
            app_id: AppId::new(app_id),
            app_name: app_id.to_string(),
            title: format!("win-{hwnd}"),
            exe_path: None,
            aumid: None,
            rect: RectPx::new(0, 0, 800, 600),
            is_minimized,
            is_maximized: false,
            corner_radius_dp: 8.0,
            has_custom_shape: false,
            z_order: hwnd as usize,
        }
    }

    #[test]
    fn filter_non_minimized_groups_drops_empty_and_updates_primary() {
        let groups = vec![
            AppGroup {
                app_id: AppId::new("exe:all_min.exe"),
                app_name: "AllMin".to_string(),
                exe_path: None,
                aumid: None,
                primary_hwnd: HwndKey(1),
                windows: vec![make_entry(1, "exe:all_min.exe", true)],
            },
            AppGroup {
                app_id: AppId::new("exe:mixed.exe"),
                app_name: "Mixed".to_string(),
                exe_path: None,
                aumid: None,
                primary_hwnd: HwndKey(2),
                windows: vec![
                    make_entry(2, "exe:mixed.exe", true),
                    make_entry(3, "exe:mixed.exe", false),
                    make_entry(4, "exe:mixed.exe", true),
                ],
            },
        ];

        let filtered = filter_non_minimized_groups(groups);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].app_id, AppId::new("exe:mixed.exe"));
        assert_eq!(filtered[0].primary_hwnd, HwndKey(3));
        assert_eq!(filtered[0].windows.len(), 1);
        assert_eq!(filtered[0].windows[0].hwnd, HwndKey(3));
    }
}

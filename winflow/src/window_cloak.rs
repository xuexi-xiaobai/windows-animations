//! Cross-process window concealment for seamless, zero-double-open Restore animations
//! and glitch-free mid-flight Minimize -> Restore interruptions.
//!
//! Hardened against target apps that strip `WS_EX_LAYERED` (e.g. CEF / `LeagueClientUx.exe`)
//! and against stranded invisible windows:
//! 1. Dual cloak: every concealed HWND receives `WS_EX_LAYERED` (`LWA_ALPHA = 0`) AND an
//!    empty window region (`SetWindowRgn(hwnd, CreateRectRgn(0,0,0,0), FALSE)`), tagged with
//!    `"WinFlowConcealed"` and `"WinFlowRegionCleared"`.
//! 2. `heal_all_stranded_on_startup()` scans all top-level windows at launch and restores any
//!    window left at `LWA_ALPHA == 0` or with `"WinFlowRegionCleared"` by an abnormal exit.
//! 3. `restore_hwnd_visibility()` removes all cloak props, restores `LWA_ALPHA = 255`, strips
//!    added `WS_EX_LAYERED`, restores any saved window region (or `NULL`), and forces
//!    `SWP_FRAMECHANGED` + `RedrawWindow` so Electron / Chromium / CEF / Qt / WinUI apps
//!    immediately repaint.
//! 4. `is_window_alpha_zero()` / `is_window_cloaked()` inspect real Win32 kernel state before
//!    any capture so WinFlow can NEVER capture other windows through an invisible window.
//! 5. `reveal_window_async()` hands the cross-process Win32 un-cloaking to a persistent
//!    worker thread, so a slow app repaint can never stall the GPU animation loop.

use crossbeam_channel::{bounded, unbounded, Sender};
use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, COLORREF, HANDLE, HWND, LPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateRectRgn, DeleteObject, GetWindowRgn, RedrawWindow, SetWindowRgn, COMPLEXREGION, HGDIOBJ,
    HRGN, NULLREGION, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE, RDW_UPDATENOW,
    SIMPLEREGION,
};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Threading::{
    GetPriorityClass, OpenProcess, QueryFullProcessImageNameW, SetPriorityClass,
    BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, PROCESS_CREATION_FLAGS, PROCESS_NAME_FORMAT,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetLayeredWindowAttributes, GetPropW, GetWindowLongPtrW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, RemovePropW,
    SetLayeredWindowAttributes, SetPropW, SetWindowLongPtrW, SetWindowPos, GWL_EXSTYLE, GWL_STYLE,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, WS_CAPTION, WS_CHILD, WS_EX_LAYERED,
};

const PROP_CONCEALED: windows::core::PCWSTR = w!("WinFlowConcealed");
const PROP_HAD_LAYERED: windows::core::PCWSTR = w!("WinFlowHadLayered");
const PROP_REGION_CLEARED: windows::core::PCWSTR = w!("WinFlowRegionCleared");

const ORPHAN_GRACE: Duration = Duration::from_millis(150);
const CONCEAL_GRACE: Duration = Duration::from_millis(250);
const REASSERT_COOLDOWN: Duration = Duration::from_millis(20);

/// RAII wrapper around a non-zero GDI `HRGN` handle cloned before applying an empty region.
/// Guarantees the region handle is never leaked when an entry is pruned or dropped on error.
struct SavedRgn(isize);

impl SavedRgn {
    fn from_hrgn(hrgn: HRGN) -> Option<Self> {
        if hrgn.is_invalid() {
            None
        } else {
            Some(Self(hrgn.0 as isize))
        }
    }

    /// Transfers ownership of the raw `HRGN` to the caller (e.g. `SetWindowRgn`).
    /// Per Win32 semantics, if `SetWindowRgn` fails (`0`), the caller must call `DeleteObject`.
    fn into_hrgn(self) -> HRGN {
        let me = ManuallyDrop::new(self);
        HRGN(me.0 as *mut c_void)
    }
}

impl Drop for SavedRgn {
    fn drop(&mut self) {
        if self.0 != 0 {
            unsafe {
                let _ = DeleteObject(HGDIOBJ(self.0 as *mut c_void));
            }
        }
    }
}

struct ConcealedEntry {
    had_layered: bool,
    saved_region: Option<SavedRgn>,
    region_cleared: bool,
    concealed_at: Instant,
    seen_unminimized_at: Option<Instant>,
    restore_started_at: Option<Instant>,
    last_reassert_at: Option<Instant>,
    cached_tree: Option<(String, u32, Vec<u32>)>,
}

static CONCEALED: Mutex<Option<HashMap<isize, ConcealedEntry>>> = Mutex::new(None);
/// Tracks HWNDs that recently started restoring so a racing background conceal worker
/// never conceals a window that was just interrupted back to visible.
static RESTORE_GENERATION: Mutex<Option<HashMap<isize, u64>>> = Mutex::new(None);
/// Serializes cross-process Win32 cloak/reveal style & region mutations so a rapid
/// Minimize -> Restore -> Minimize sequence can never interleave `GWL_EXSTYLE` / `SetWindowRgn`.
static CLOAK_MUTATION_LOCK: Mutex<()> = Mutex::new(());
/// Remembers the true pre-WinFlow `WS_EX_LAYERED` bit across rapid Minimize/Restore cycles
/// until `restore_hwnd_visibility` finishes stripping `WS_EX_LAYERED`.
static ORIGINAL_HAD_LAYERED: Mutex<Option<HashMap<isize, bool>>> = Mutex::new(None);
/// Tracks `(timestamp, reveal_in_flight)` per HWND so `RefreshSnapshot` / `PreHoldFrame` /
/// `MinimizeStart` never capture an unpainted black frame during or right after un-cloaking.
static RECENT_REVEAL: Mutex<Option<HashMap<isize, (Instant, bool)>>> = Mutex::new(None);

fn remember_original_had_layered(hwnd_raw: isize, had_layered: bool) {
    let mut guard = ORIGINAL_HAD_LAYERED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .entry(hwnd_raw)
        .or_insert(had_layered);
}

fn cached_original_had_layered(hwnd_raw: isize) -> Option<bool> {
    let mut guard = ORIGINAL_HAD_LAYERED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.get_or_insert_with(HashMap::new).get(&hwnd_raw).copied()
}

fn forget_original_had_layered(hwnd_raw: isize) {
    let mut guard = ORIGINAL_HAD_LAYERED
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(map) = guard.as_mut() {
        map.remove(&hwnd_raw);
    }
}

fn resolve_true_had_layered(prop_had: usize, cached_orig: Option<bool>, live_layered: bool) -> bool {
    if prop_had == 1 {
        false
    } else if prop_had == 2 {
        true
    } else {
        cached_orig.unwrap_or(live_layered)
    }
}

fn mark_reveal_in_flight(hwnd_raw: isize, in_flight: bool) {
    let mut guard = RECENT_REVEAL.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    map.insert(hwnd_raw, (Instant::now(), in_flight));
    if map.len() > 128 {
        let now = Instant::now();
        map.retain(|_, &mut (ts, active)| {
            active || now.saturating_duration_since(ts) < Duration::from_secs(2)
        });
    }
}

/// Returns `true` while an async un-cloak job is still running or within `window` after
/// un-cloaking finished (so hardware-accelerated windows have time to repaint before any
/// fresh desktop snapshot is cached).
pub fn is_recently_revealed(hwnd_raw: isize, window: Duration) -> bool {
    let mut guard = RECENT_REVEAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_mut() else {
        return false;
    };
    let Some(&(ts, in_flight)) = map.get(&hwnd_raw) else {
        return false;
    };
    in_flight || ts.elapsed() < window
}

/// Returns `true` only while an async un-cloak job for `hwnd_raw` is actively queued/running.
pub fn is_reveal_in_flight(hwnd_raw: isize) -> bool {
    let mut guard = RECENT_REVEAL.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_mut()
        .and_then(|m| m.get(&hwnd_raw).copied())
        .is_some_and(|(_, in_flight)| in_flight)
}

#[link(name = "gdi32")]
extern "system" {
    fn D3DKMTGetProcessSchedulingPriorityClass(h_process: HANDLE, priority: *mut u32) -> i32;
    fn D3DKMTSetProcessSchedulingPriorityClass(h_process: HANDLE, priority: u32) -> i32;
}

const D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE: u32 = 0;

/// Saved original CPU & WDDM GPU scheduling priority classes for one throttled PID,
/// reference-counted across concurrent restores of windows sharing the same process tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ThrottledPidState {
    ref_count: usize,
    prev_cpu_class: u32,
    prev_gpu_class: Option<u32>,
}

#[derive(Default)]
struct RestoreThrottleTable {
    by_hwnd: HashMap<isize, Vec<u32>>,
    by_pid: HashMap<u32, ThrottledPidState>,
    gen_by_hwnd: HashMap<isize, u64>,
}

impl RestoreThrottleTable {
    fn bump_gen(&mut self, hwnd_raw: isize) -> u64 {
        let entry = self.gen_by_hwnd.entry(hwnd_raw).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    fn acquire_lease(
        &mut self,
        hwnd_raw: isize,
        pids: &[u32],
        mut apply_fn: impl FnMut(u32) -> Option<(u32, Option<u32>)>,
    ) {
        if self.by_hwnd.contains_key(&hwnd_raw) || pids.is_empty() {
            return;
        }
        let mut leased = Vec::with_capacity(pids.len());
        for &pid in pids {
            if let Some(state) = self.by_pid.get_mut(&pid) {
                state.ref_count += 1;
                leased.push(pid);
            } else if let Some((prev_cpu_class, prev_gpu_class)) = apply_fn(pid) {
                self.by_pid.insert(
                    pid,
                    ThrottledPidState {
                        ref_count: 1,
                        prev_cpu_class,
                        prev_gpu_class,
                    },
                );
                leased.push(pid);
            }
        }
        if !leased.is_empty() {
            self.by_hwnd.insert(hwnd_raw, leased);
        }
    }

    fn release_lease(&mut self, hwnd_raw: isize) -> Vec<(u32, u32, Option<u32>)> {
        let Some(pids) = self.by_hwnd.remove(&hwnd_raw) else {
            return Vec::new();
        };
        let mut to_restore = Vec::new();
        for pid in pids {
            let remove = if let Some(state) = self.by_pid.get_mut(&pid) {
                state.ref_count = state.ref_count.saturating_sub(1);
                state.ref_count == 0
            } else {
                false
            };
            if remove {
                if let Some(state) = self.by_pid.remove(&pid) {
                    to_restore.push((pid, state.prev_cpu_class, state.prev_gpu_class));
                }
            }
        }
        to_restore
    }

    fn drain_all(&mut self) -> Vec<(u32, u32, Option<u32>)> {
        self.by_hwnd.clear();
        self.by_pid
            .drain()
            .map(|(pid, st)| (pid, st.prev_cpu_class, st.prev_gpu_class))
            .collect()
    }
}

static RESTORE_THROTTLE: Mutex<Option<RestoreThrottleTable>> = Mutex::new(None);

fn with_throttle_table<R>(f: impl FnOnce(&mut RestoreThrottleTable) -> R) -> R {
    let mut guard = RESTORE_THROTTLE.lock().unwrap_or_else(|e| e.into_inner());
    let table = guard.get_or_insert_with(RestoreThrottleTable::default);
    f(table)
}

fn is_protected_shell_or_self_exe(exe_path_lower: &str) -> bool {
    let base = exe_path_lower
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe_path_lower);
    matches!(
        base,
        "explorer.exe"
            | "dwm.exe"
            | "csrss.exe"
            | "winflow.exe"
            | "flowstage.exe"
            | "e2e_audit.exe"
            | "sihost.exe"
            | "shellexperiencehost.exe"
            | "startmenuexperiencehost.exe"
    )
}

fn query_process_image_path_lower(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if ok && len > 0 {
            Some(String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase())
        } else {
            None
        }
    }
}

fn snapshot_same_exe_tree(hwnd_raw: isize) -> Option<(String, u32, Vec<u32>)> {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    let mut target_pid = 0u32;
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return None;
        }
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
    }
    let own_pid = std::process::id();
    if target_pid == 0 || target_pid == own_pid {
        return None;
    }
    let target_exe = query_process_image_path_lower(target_pid)?;
    if is_protected_shell_or_self_exe(&target_exe) {
        return None;
    }

    let mut matched_pids = vec![target_pid];
    let mut all_pids = vec![0u32; 2048];
    let mut bytes_returned = 0u32;
    let enumerated = unsafe {
        EnumProcesses(
            all_pids.as_mut_ptr(),
            (all_pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut bytes_returned,
        )
        .is_ok()
    };
    if enumerated {
        let count = (bytes_returned as usize / std::mem::size_of::<u32>()).min(all_pids.len());
        for &pid in &all_pids[..count] {
            if pid == 0 || pid == target_pid || pid == own_pid {
                continue;
            }
            if query_process_image_path_lower(pid).as_deref() == Some(target_exe.as_str()) {
                matched_pids.push(pid);
            }
        }
    }
    Some((target_exe, target_pid, matched_pids))
}

/// Temporarily yield CPU & WDDM GPU scheduling priority for a restoring concealed
/// window's same-executable process tree (e.g. Chromium/Electron `--type=gpu-process`
/// and `--type=renderer`) during the 350ms Restore animation so shared hybrid Intel UHD
/// graphics stays smooth while the real window is invisible behind WinFlow's overlay.
///
/// Uses the pre-enumerated PID list captured in `conceal_for_restore` (verifying each PID's
/// executable path to guard against PID reuse) so `begin_restore_reveal` completes in <0.1ms
/// synchronously before Chromium's `SW_RESTORE` GPU burst begins.
fn throttle_restore_process_tree_sync(
    hwnd_raw: isize,
    cached_tree: Option<(String, u32, Vec<u32>)>,
) {
    let Some((target_exe, target_pid, candidate_pids)) =
        cached_tree.or_else(|| snapshot_same_exe_tree(hwnd_raw))
    else {
        return;
    };
    if is_protected_shell_or_self_exe(&target_exe) {
        return;
    }
    let own_pid = std::process::id();
    let verified_pids: Vec<u32> = candidate_pids
        .into_iter()
        .filter(|&pid| {
            pid != 0
                && pid != own_pid
                && query_process_image_path_lower(pid).as_deref() == Some(target_exe.as_str())
        })
        .collect();
    if verified_pids.is_empty() {
        return;
    }

    with_throttle_table(|table| {
        table.bump_gen(hwnd_raw);
        table.acquire_lease(hwnd_raw, &verified_pids, |pid| unsafe {
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SET_INFORMATION,
                false,
                pid,
            )
            .ok()?;
            let prev_cpu = GetPriorityClass(handle);
            let mut prev_gpu_val = 0u32;
            let prev_gpu = if D3DKMTGetProcessSchedulingPriorityClass(handle, &mut prev_gpu_val) == 0
            {
                Some(prev_gpu_val)
            } else {
                None
            };
            let desired_cpu = if pid == target_pid {
                BELOW_NORMAL_PRIORITY_CLASS
            } else {
                IDLE_PRIORITY_CLASS
            };
            if prev_cpu != 0 && prev_cpu != IDLE_PRIORITY_CLASS.0 {
                let _ = SetPriorityClass(handle, desired_cpu);
            }
            if prev_gpu.is_some() {
                let _ = D3DKMTSetProcessSchedulingPriorityClass(
                    handle,
                    D3DKMT_SCHEDULINGPRIORITYCLASS_IDLE,
                );
            }
            let _ = CloseHandle(handle);
            if prev_cpu != 0 || prev_gpu.is_some() {
                Some((prev_cpu, prev_gpu))
            } else {
                None
            }
        });
    });
}

fn apply_restored_priorities(entries: Vec<(u32, u32, Option<u32>)>) {
    for (pid, prev_cpu, prev_gpu) in entries {
        unsafe {
            if let Ok(handle) = OpenProcess(PROCESS_SET_INFORMATION, false, pid) {
                if prev_cpu != 0 {
                    let _ = SetPriorityClass(handle, PROCESS_CREATION_FLAGS(prev_cpu));
                }
                if let Some(gpu_class) = prev_gpu {
                    let _ = D3DKMTSetProcessSchedulingPriorityClass(handle, gpu_class);
                }
                let _ = CloseHandle(handle);
            }
        }
    }
}

/// Immediately restore any temporarily lowered CPU/GPU scheduling priorities held
/// for `hwnd_raw` during its concealed Restore animation. Safe and idempotent.
pub fn restore_process_tree_priority(hwnd_raw: isize) {
    let entries = with_throttle_table(|table| {
        table.bump_gen(hwnd_raw);
        table.release_lease(hwnd_raw)
    });
    apply_restored_priorities(entries);
}

fn restore_all_process_tree_priorities() {
    let entries = with_throttle_table(RestoreThrottleTable::drain_all);
    apply_restored_priorities(entries);
}

/// RAII guard that signals reveal completion when a `RevealJob` finishes or drops.
struct RevealDoneGuard {
    hwnd_raw: isize,
    done: Arc<AtomicBool>,
}

impl Drop for RevealDoneGuard {
    fn drop(&mut self) {
        mark_reveal_in_flight(self.hwnd_raw, false);
        self.done.store(true, Ordering::Release);
    }
}

/// Work item for the persistent reveal worker.
enum RevealJob {
    /// Un-cloak a window WinFlow had concealed.
    Restore {
        hwnd_raw: isize,
        expected_gen: u64,
        had_layered: bool,
        saved_region: Option<SavedRgn>,
        region_cleared: bool,
        done: Option<RevealDoneGuard>,
    },
    /// Re-apply alpha=0 / empty region if the target app stripped them mid-restore.
    ReassertCloak { hwnd_raw: isize, expected_gen: u64 },
    /// Heal a window stranded at alpha 0 / empty region that is not in our tracking map.
    HealStranded {
        hwnd_raw: isize,
        expected_gen: u64,
        done: Option<RevealDoneGuard>,
    },
    /// Drain barrier used by `reveal_all` before process shutdown.
    Flush(Sender<()>),
}

/// How aggressively a visibility restore should force an immediate repaint.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RevealMode {
    /// UI thread / shutdown / healing: wait for the repaint so the window is
    /// guaranteed visible before the caller continues (or the process exits).
    Blocking,
    /// Reveal worker: never wait on the target app's message pump.
    Async,
}

/// Lazily started, long-lived worker that performs the cross-process Win32
/// un-cloaking off the GPU thread. A per-window OS thread would cost a stack and
/// a scheduler slot for every animation; one channel-fed thread serves them all.
fn reveal_sender() -> &'static Sender<RevealJob> {
    static SENDER: OnceLock<Sender<RevealJob>> = OnceLock::new();
    SENDER.get_or_init(|| {
        let (tx, rx) = unbounded::<RevealJob>();
        // If the thread cannot be spawned, the receiver is dropped with the
        // closure, every `send` fails, and callers fall back to a synchronous
        // (but still non-blocking-mode) restore on their own thread.
        let _ = std::thread::Builder::new()
            .name("winflow-reveal".to_string())
            .spawn(move || {
                for job in rx.iter() {
                    match job {
                        RevealJob::Restore {
                            hwnd_raw,
                            expected_gen,
                            had_layered,
                            saved_region,
                            region_cleared,
                            done,
                        } => {
                            if should_run_reveal_job(hwnd_raw, expected_gen) {
                                restore_hwnd_visibility(
                                    hwnd_raw,
                                    had_layered,
                                    saved_region,
                                    region_cleared,
                                    RevealMode::Async,
                                );
                            }
                            drop(done);
                        }
                        RevealJob::ReassertCloak {
                            hwnd_raw,
                            expected_gen,
                        } => reassert_cloak_while_restoring(hwnd_raw, expected_gen),
                        RevealJob::HealStranded {
                            hwnd_raw,
                            expected_gen,
                            done,
                        } => {
                            if should_run_reveal_job(hwnd_raw, expected_gen) {
                                let _ = heal_stranded_window_with(hwnd_raw, RevealMode::Async);
                            }
                            drop(done);
                        }
                        RevealJob::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            });
        tx
    })
}

/// Block until the reveal worker has processed every job queued before this call.
/// Returns `false` if the worker is gone or did not answer within `timeout`.
fn flush_reveal_queue(timeout: Duration) -> bool {
    let (ack_tx, ack_rx) = bounded::<()>(1);
    if reveal_sender().send(RevealJob::Flush(ack_tx)).is_err() {
        return false;
    }
    ack_rx.recv_timeout(timeout).is_ok()
}

fn with_map<R>(f: impl FnOnce(&mut HashMap<isize, ConcealedEntry>) -> R) -> R {
    let mut guard = CONCEALED.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    f(map)
}

fn current_gen(hwnd_raw: isize) -> u64 {
    let mut guard = RESTORE_GENERATION.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashMap::new)
        .get(&hwnd_raw)
        .copied()
        .unwrap_or(0)
}

/// Snapshot the current minimize/restore generation for `hwnd_raw` before spawning a
/// deferred conceal worker.
pub fn snapshot_generation(hwnd_raw: isize) -> u64 {
    current_gen(hwnd_raw)
}

/// Bump the generation for `hwnd_raw` and return the new generation value.
fn bump_generation_and_get(hwnd_raw: isize) -> u64 {
    let mut guard = RESTORE_GENERATION.lock().unwrap_or_else(|e| e.into_inner());
    let map = guard.get_or_insert_with(HashMap::new);
    let entry = map.entry(hwnd_raw).or_insert(0);
    *entry = entry.wrapping_add(1);
    *entry
}

/// Bump the generation for `hwnd_raw` when a Restore/Close starts so any older deferred
/// conceal task aborts without touching the window.
pub fn bump_generation(hwnd_raw: isize) {
    let _ = bump_generation_and_get(hwnd_raw);
}

/// Return `true` only when a queued async reveal job is still current (neither superseded
/// by a newer generation nor raced by an immediate re-minimize/re-conceal).
fn should_run_reveal_job(hwnd_raw: isize, expected_gen: u64) -> bool {
    current_gen(hwnd_raw) == expected_gen && !is_concealed(hwnd_raw)
}

fn reset_entry_for_reconceal(entry: &mut ConcealedEntry, now: Instant) {
    entry.concealed_at = now;
    entry.seen_unminimized_at = None;
    entry.restore_started_at = None;
    entry.last_reassert_at = None;
}

/// Apply an empty `(0,0,0,0)` region to `hwnd` without redraw and tag `PROP_REGION_CLEARED`.
fn set_empty_window_region(hwnd: HWND) -> bool {
    unsafe {
        let empty = CreateRectRgn(0, 0, 0, 0);
        if empty.is_invalid() {
            return false;
        }
        if SetWindowRgn(hwnd, empty, BOOL(0)) == 0 {
            let _ = DeleteObject(HGDIOBJ(empty.0));
            return false;
        }
        let _ = SetPropW(hwnd, PROP_REGION_CLEARED, HANDLE(1usize as *mut c_void));
        true
    }
}

/// Save any non-empty existing window region into `existing_saved` (if `None`), then
/// apply an empty `(0,0,0,0)` region with `bRedraw = FALSE` and tag `PROP_REGION_CLEARED`.
fn apply_empty_region(hwnd: HWND, existing_saved: &mut Option<SavedRgn>) -> bool {
    if existing_saved.is_none() {
        unsafe {
            let probe = CreateRectRgn(0, 0, 0, 0);
            if !probe.is_invalid() {
                let rgn_type = GetWindowRgn(hwnd, probe);
                if rgn_type == SIMPLEREGION || rgn_type == COMPLEXREGION {
                    *existing_saved = SavedRgn::from_hrgn(probe);
                } else {
                    let _ = DeleteObject(HGDIOBJ(probe.0));
                }
            }
        }
    }
    set_empty_window_region(hwnd)
}

/// Inspect actual Win32 kernel state: returns `true` if `hwnd` currently has `NULLREGION`.
fn is_window_region_empty(hwnd: HWND) -> bool {
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        let tmp = CreateRectRgn(0, 0, 0, 0);
        if tmp.is_invalid() {
            return false;
        }
        let rgn_type = GetWindowRgn(hwnd, tmp);
        let _ = DeleteObject(HGDIOBJ(tmp.0));
        rgn_type == NULLREGION
    }
}

/// Inspect actual Win32 kernel state: returns `true` if `hwnd_raw` has `WS_EX_LAYERED`
/// with `LWA_ALPHA` and `alpha == 0` (completely invisible!).
pub fn is_window_alpha_zero(hwnd_raw: isize) -> bool {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if (ex_style & (WS_EX_LAYERED.0 as isize)) == 0 {
            return false;
        }
        let mut alpha: u8 = 255;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags)).is_ok() {
            return (flags.0 & LWA_ALPHA.0) != 0 && alpha == 0;
        }
        false
    }
}

/// Returns `true` if `hwnd_raw` is tagged with `PROP_REGION_CLEARED` and still has `NULLREGION`.
pub fn is_window_region_cloaked(hwnd_raw: isize) -> bool {
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        !GetPropW(hwnd, PROP_REGION_CLEARED).0.is_null() && is_window_region_empty(hwnd)
    }
}

/// Returns `true` if `hwnd_raw` is currently invisible due to either `LWA_ALPHA == 0`
/// or a WinFlow-applied empty window region (`PROP_REGION_CLEARED` + `NULLREGION`).
pub fn is_window_cloaked(hwnd_raw: isize) -> bool {
    is_window_alpha_zero(hwnd_raw) || is_window_region_cloaked(hwnd_raw)
}

/// Re-applies `WS_EX_LAYERED` (`LWA_ALPHA = 0`) + WinFlow tags on an already-layered-capable
/// window, returning `true` if `LWA_ALPHA = 0` succeeded.
unsafe fn apply_alpha_zero_with_props(
    hwnd: HWND,
    hwnd_raw: isize,
    expected_gen: u64,
    had_layered: bool,
    require_iconic: bool,
) -> Option<bool> {
    let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
    let has_layered_now = (ex_style & (WS_EX_LAYERED.0 as isize)) != 0;
    if !has_layered_now {
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | (WS_EX_LAYERED.0 as isize));
        let after = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if (after & (WS_EX_LAYERED.0 as isize)) == 0 {
            return Some(false);
        }
    }

    if current_gen(hwnd_raw) != expected_gen || (require_iconic && !IsIconic(hwnd).as_bool()) {
        if !has_layered_now {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style);
        }
        return None;
    }

    if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
        if !has_layered_now {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style);
        }
        return Some(false);
    }

    let _ = SetPropW(hwnd, PROP_CONCEALED, HANDLE(1usize as *mut c_void));
    let _ = SetPropW(
        hwnd,
        PROP_HAD_LAYERED,
        HANDLE((if had_layered { 2usize } else { 1usize }) as *mut c_void),
    );
    Some(true)
}

/// Pre-conceal a minimized window (`alpha = 0` + empty `HRGN`) so its subsequent restore
/// will not flash beneath our GPU animation. Aborts immediately if `expected_gen` is stale
/// or the window is no longer minimized (`!IsIconic`).
pub fn conceal_for_restore(hwnd_raw: isize, expected_gen: u64) -> bool {
    restore_process_tree_priority(hwnd_raw);
    if current_gen(hwnd_raw) != expected_gen {
        return false;
    }

    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        // Only conceal if the window is actually minimized (never conceal a live visible window!).
        if !IsIconic(hwnd).as_bool() {
            return false;
        }

        let tracked_state = with_map(|m| {
            m.get_mut(&hwnd_raw).map(|entry| {
                reset_entry_for_reconceal(entry, Instant::now());
                (
                    entry.had_layered,
                    entry.region_cleared,
                    entry.saved_region.is_some(),
                )
            })
        });

        if let Some((had_layered, prev_region_cleared, has_saved_region)) = tracked_state {
            let mut touched_alpha = false;
            let mut newly_saved: Option<SavedRgn> = None;
            let mut final_region_cleared = prev_region_cleared;
            let mut touched_region = false;
            let mut need_rollback_early = false;
            {
                let _mutation_guard = CLOAK_MUTATION_LOCK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !is_window_alpha_zero(hwnd_raw) {
                    match apply_alpha_zero_with_props(hwnd, hwnd_raw, expected_gen, had_layered, true)
                    {
                        Some(true) => touched_alpha = true,
                        Some(false) => {}
                        None => need_rollback_early = true,
                    }
                }
                if !need_rollback_early && (!prev_region_cleared || !is_window_region_empty(hwnd)) {
                    if current_gen(hwnd_raw) != expected_gen || !IsIconic(hwnd).as_bool() {
                        need_rollback_early = true;
                    } else {
                        let applied = if has_saved_region {
                            set_empty_window_region(hwnd)
                        } else {
                            apply_empty_region(hwnd, &mut newly_saved)
                        };
                        if applied {
                            final_region_cleared = true;
                            touched_region = true;
                        }
                    }
                }
            }
            if need_rollback_early {
                if !is_concealed(hwnd_raw) {
                    restore_hwnd_visibility(
                        hwnd_raw,
                        had_layered,
                        newly_saved,
                        prev_region_cleared,
                        RevealMode::Async,
                    );
                }
                return false;
            }

            let alpha_active = is_window_alpha_zero(hwnd_raw);
            let region_active = final_region_cleared && is_window_region_empty(hwnd);
            let concealment_active = alpha_active || region_active;

            let updated = with_map(|m| {
                if current_gen(hwnd_raw) == expected_gen && IsIconic(hwnd).as_bool() {
                    if !concealment_active {
                        if let Some(removed) = m.remove(&hwnd_raw) {
                            if newly_saved.is_none() {
                                newly_saved = removed.saved_region;
                            }
                        }
                        return Some(false);
                    }
                    if let Some(entry) = m.get_mut(&hwnd_raw) {
                        reset_entry_for_reconceal(entry, Instant::now());
                        entry.region_cleared = entry.region_cleared || final_region_cleared;
                        if entry.saved_region.is_none() {
                            entry.saved_region = newly_saved.take();
                        }
                        return Some(true);
                    }
                    return None;
                }
                if let Some(entry) = m.get_mut(&hwnd_raw) {
                    entry.region_cleared = entry.region_cleared || final_region_cleared;
                    if entry.saved_region.is_none() {
                        entry.saved_region = newly_saved.take();
                    }
                    return Some(false);
                }
                None
            });

            return match updated {
                Some(ok) => ok,
                None => {
                    if touched_alpha || touched_region {
                        restore_hwnd_visibility(
                            hwnd_raw,
                            had_layered,
                            newly_saved,
                            final_region_cleared,
                            RevealMode::Async,
                        );
                    }
                    false
                }
            };
        }

        let _mutation_guard = CLOAK_MUTATION_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let prop_had = GetPropW(hwnd, PROP_HAD_LAYERED).0 as usize;
        let live_layered = (ex_style & (WS_EX_LAYERED.0 as isize)) != 0;
        let had_layered =
            resolve_true_had_layered(prop_had, cached_original_had_layered(hwnd_raw), live_layered);
        remember_original_had_layered(hwnd_raw, had_layered);

        // Empty HRGN alone leaves a full-size DWM backdrop on maximized
        // DirectComposition windows. Preserve the alpha guard as well.
        match apply_alpha_zero_with_props(hwnd, hwnd_raw, expected_gen, had_layered, true) {
            Some(true) => {}
            Some(false) | None => return false,
        }

        let mut saved_region: Option<SavedRgn> = None;
        let region_cleared = apply_empty_region(hwnd, &mut saved_region);
        drop(_mutation_guard);
        let cached_tree = snapshot_same_exe_tree(hwnd_raw);

        let inserted = with_map(|m| {
            if current_gen(hwnd_raw) == expected_gen && IsIconic(hwnd).as_bool() {
                if let Some(existing) = m.get_mut(&hwnd_raw) {
                    reset_entry_for_reconceal(existing, Instant::now());
                    existing.region_cleared = existing.region_cleared || region_cleared;
                    if existing.saved_region.is_none() {
                        existing.saved_region = saved_region.take();
                    }
                    if cached_tree.is_some() {
                        existing.cached_tree = cached_tree;
                    }
                } else {
                    m.insert(
                        hwnd_raw,
                        ConcealedEntry {
                            had_layered,
                            saved_region: saved_region.take(),
                            region_cleared,
                            concealed_at: Instant::now(),
                            seen_unminimized_at: None,
                            restore_started_at: None,
                            last_reassert_at: None,
                            cached_tree,
                        },
                    );
                }
                true
            } else {
                false
            }
        });
        if !inserted {
            // A Restore bumped the generation or the window stopped being iconic before we
            // registered it in `CONCEALED`; immediately roll back visibility.
            restore_hwnd_visibility(
                hwnd_raw,
                had_layered,
                saved_region,
                region_cleared,
                RevealMode::Async,
            );
            return false;
        }
        true
    }
}

/// Returns `true` if `hwnd_raw` is currently concealed in our tracking map.
pub fn is_concealed(hwnd_raw: isize) -> bool {
    with_map(|m| m.contains_key(&hwnd_raw))
}

/// Record that `hwnd_raw` became foreground/non-iconic without immediately revealing it.
/// If a `MinimizeEnd` arrives within ~150ms (the normal case, including mid-minimize
/// interruptions), `begin_restore_reveal` claims it cleanly with ZERO flash; otherwise
/// `sweep_stale_restores` automatically reveals it so no window can ever stay invisible.
pub fn mark_seen_non_iconic(hwnd_raw: isize) {
    with_map(|m| {
        if let Some(entry) = m.get_mut(&hwnd_raw) {
            if entry.restore_started_at.is_none() && entry.seen_unminimized_at.is_none() {
                entry.seen_unminimized_at = Some(Instant::now());
            }
        }
    });
}

/// Mark that a concealed window has begun its Restore animation (called synchronously on
/// the UI thread in `handle_minimize_end`).
/// Returns `true` only if this window was actually concealed by WinFlow.
pub fn begin_restore_reveal(hwnd_raw: isize) -> bool {
    bump_generation(hwnd_raw);
    let claimed_tree = with_map(|m| {
        if let Some(entry) = m.get_mut(&hwnd_raw) {
            entry.restore_started_at = Some(Instant::now());
            entry.seen_unminimized_at = None;
            entry.last_reassert_at = None;
            Some(entry.cached_tree.clone())
        } else {
            None
        }
    });
    if let Some(cached_tree) = claimed_tree {
        throttle_restore_process_tree_sync(hwnd_raw, cached_tree);
        true
    } else {
        false
    }
}

/// Immediately restore full visibility (`alpha = 255`), original `WS_EX_LAYERED` style,
/// original window region, and force a frame/client repaint so hardware-accelerated apps
/// never stay blank.
#[allow(dead_code)]
pub fn reveal_window(hwnd_raw: isize) {
    restore_process_tree_priority(hwnd_raw);
    bump_generation(hwnd_raw);
    let entry = with_map(|m| m.remove(&hwnd_raw));
    match entry {
        Some(e) => restore_hwnd_visibility(
            hwnd_raw,
            e.had_layered,
            e.saved_region,
            e.region_cleared,
            RevealMode::Blocking,
        ),
        None => {
            // Even if not in our map, heal if it carries our prop or is stuck at alpha=0.
            let _ = heal_stranded_window(hwnd_raw);
        }
    }
}

/// Queue a non-blocking visibility restore on the persistent `winflow-reveal` worker,
/// falling back to `RevealMode::Async` on the calling thread if the channel fails.
fn dispatch_restore_async(
    hwnd_raw: isize,
    expected_gen: u64,
    had_layered: bool,
    saved_region: Option<SavedRgn>,
    region_cleared: bool,
    done: Option<RevealDoneGuard>,
) {
    let job = RevealJob::Restore {
        hwnd_raw,
        expected_gen,
        had_layered,
        saved_region,
        region_cleared,
        done,
    };
    if let Err(err) = reveal_sender().send(job) {
        if let RevealJob::Restore {
            hwnd_raw,
            expected_gen,
            had_layered,
            saved_region,
            region_cleared,
            done,
        } = err.into_inner()
        {
            // Worker unavailable (spawn failure / shutdown): the async mode
            // still avoids RDW_UPDATENOW, so this cannot stall on a repaint.
            if should_run_reveal_job(hwnd_raw, expected_gen) {
                restore_hwnd_visibility(
                    hwnd_raw,
                    had_layered,
                    saved_region,
                    region_cleared,
                    RevealMode::Async,
                );
            }
            drop(done);
        }
    }
}

/// Non-blocking variant of [`reveal_window`] for the GPU frame loop that returns
/// an `Arc<AtomicBool>` flipped to `true` once the cross-process Win32 reveal job finishes.
pub fn reveal_window_async_with_signal(hwnd_raw: isize) -> Arc<AtomicBool> {
    restore_process_tree_priority(hwnd_raw);
    mark_reveal_in_flight(hwnd_raw, true);
    let done = Arc::new(AtomicBool::new(false));
    let guard = RevealDoneGuard {
        hwnd_raw,
        done: Arc::clone(&done),
    };
    let expected_gen = bump_generation_and_get(hwnd_raw);
    let entry = with_map(|m| m.remove(&hwnd_raw));
    match entry {
        Some(e) => dispatch_restore_async(
            hwnd_raw,
            expected_gen,
            e.had_layered,
            e.saved_region,
            e.region_cleared,
            Some(guard),
        ),
        None => {
            // Not tracked: only heal if the window really carries our prop or is
            // stuck at alpha 0, and do that check on the worker as well.
            let job = RevealJob::HealStranded {
                hwnd_raw,
                expected_gen,
                done: Some(guard),
            };
            if let Err(err) = reveal_sender().send(job) {
                let _done = match err.into_inner() {
                    RevealJob::HealStranded { done, .. } => done,
                    _ => None,
                };
                if should_run_reveal_job(hwnd_raw, expected_gen) {
                    let _ = heal_stranded_window_with(hwnd_raw, RevealMode::Async);
                }
            }
        }
    }
    done
}

/// Non-blocking variant of [`reveal_window`] for the GPU frame loop.
///
/// The generation bump and the removal from `CONCEALED` happen immediately on the
/// calling thread; the cross-process Win32 calls (`RemovePropW`,
/// `SetLayeredWindowAttributes`, `SetWindowLongPtrW`, `SetWindowRgn`, `SetWindowPos`,
/// `RedrawWindow`) are handed to the persistent reveal worker. Un-cloaking while
/// the overlay still shows the last 100%-opaque animation frame keeps the window
/// behind the overlay for one more vblank, so this is flicker-free as well.
pub fn reveal_window_async(hwnd_raw: isize) {
    let _ = reveal_window_async_with_signal(hwnd_raw);
}

/// Guard predicate for `reassert_cloak_while_restoring`: only returns `(had_layered, region_cleared)`
/// when the generation still matches AND the entry is actively restoring.
fn should_reassert_with_guard(
    gen_matches: bool,
    entry: Option<&ConcealedEntry>,
) -> Option<(bool, bool)> {
    if !gen_matches {
        return None;
    }
    entry.and_then(|e| {
        if e.restore_started_at.is_some() {
            Some((e.had_layered, e.region_cleared))
        } else {
            None
        }
    })
}

pub(crate) fn is_actively_restoring(hwnd_raw: isize) -> bool {
    with_map(|m| {
        m.get(&hwnd_raw)
            .is_some_and(|e| e.restore_started_at.is_some())
    })
}

/// Defense-in-depth executed on `winflow-reveal`: if a target app (such as `LeagueClientUx.exe`)
/// stripped `WS_EX_LAYERED` or wiped the empty window region mid-restore while the Genie
/// animation is still playing, re-apply them unless generation has already bumped for reveal.
fn reassert_cloak_while_restoring(hwnd_raw: isize, expected_gen: u64) {
    let state = with_map(|m| {
        should_reassert_with_guard(current_gen(hwnd_raw) == expected_gen, m.get(&hwnd_raw))
    });
    let Some((had_layered, region_cleared)) = state else {
        return;
    };

    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return;
        }

        if !is_window_alpha_zero(hwnd_raw) {
            let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let mut layered_ok = (ex_style & (WS_EX_LAYERED.0 as isize)) != 0;
            if !layered_ok {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style | (WS_EX_LAYERED.0 as isize));
                layered_ok =
                    (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & (WS_EX_LAYERED.0 as isize)) != 0;
            }
            if layered_ok {
                if current_gen(hwnd_raw) != expected_gen || !is_actively_restoring(hwnd_raw) {
                    if !is_concealed(hwnd_raw) {
                        restore_hwnd_visibility(
                            hwnd_raw,
                            had_layered,
                            None,
                            region_cleared,
                            RevealMode::Async,
                        );
                    }
                    return;
                }
                if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_ok() {
                    let _ = SetPropW(hwnd, PROP_CONCEALED, HANDLE(1usize as *mut c_void));
                    let _ = SetPropW(
                        hwnd,
                        PROP_HAD_LAYERED,
                        HANDLE((if had_layered { 2usize } else { 1usize }) as *mut c_void),
                    );
                }
            }
            if current_gen(hwnd_raw) != expected_gen {
                if !is_concealed(hwnd_raw) {
                    restore_hwnd_visibility(
                        hwnd_raw,
                        had_layered,
                        None,
                        region_cleared,
                        RevealMode::Async,
                    );
                }
                return;
            }
        }

        if region_cleared && !is_window_region_empty(hwnd) {
            if set_empty_window_region(hwnd) && current_gen(hwnd_raw) != expected_gen {
                if !is_concealed(hwnd_raw) {
                    restore_hwnd_visibility(
                        hwnd_raw,
                        had_layered,
                        None,
                        region_cleared,
                        RevealMode::Async,
                    );
                }
            }
        }
    }
}

/// Heal a window that is stranded at `LWA_ALPHA == 0` or `WinFlowRegionCleared` (e.g. left
/// behind by an earlier crashed/killed WinFlow instance) and NOT tracked in our active map.
pub fn heal_stranded_window(hwnd_raw: isize) -> bool {
    heal_stranded_window_with(hwnd_raw, RevealMode::Blocking)
}

fn heal_stranded_window_with(hwnd_raw: isize, mode: RevealMode) -> bool {
    if is_concealed(hwnd_raw) {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            return false;
        }
        let has_prop = !GetPropW(hwnd, PROP_CONCEALED).0.is_null();
        let has_region_prop = !GetPropW(hwnd, PROP_REGION_CLEARED).0.is_null();
        let alpha_zero = is_window_alpha_zero(hwnd_raw);
        if !has_prop && !has_region_prop && !alpha_zero {
            return false;
        }

        // Only auto-heal untagged windows if they are normal visible non-iconic app windows
        // (avoid touching intentionally invisible helper/overlay windows of other apps).
        if !has_prop && !has_region_prop {
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            if (style & WS_CHILD.0) != 0
                || (style & WS_CAPTION.0) == 0
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
            {
                return false;
            }
        }

        let had_layered_prop = GetPropW(hwnd, PROP_HAD_LAYERED).0 as usize;
        let had_layered = had_layered_prop == 2;
        restore_hwnd_visibility(hwnd_raw, had_layered, None, has_region_prop, mode);
        true
    }
}

unsafe extern "system" fn heal_enum_proc(hwnd: HWND, _lparam: LPARAM) -> BOOL {
    let key = hwnd.0 as isize;
    let has_prop = !GetPropW(hwnd, PROP_CONCEALED).0.is_null();
    let has_region_prop = !GetPropW(hwnd, PROP_REGION_CLEARED).0.is_null();
    if has_prop || has_region_prop {
        let had_layered = (GetPropW(hwnd, PROP_HAD_LAYERED).0 as usize) == 2;
        restore_hwnd_visibility(key, had_layered, None, has_region_prop, RevealMode::Blocking);
    } else if is_window_alpha_zero(key) {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (style & WS_CHILD.0) == 0 && (style & WS_CAPTION.0) != 0 {
            restore_hwnd_visibility(key, false, None, false, RevealMode::Blocking);
        }
    }
    BOOL(1)
}

/// Scan all top-level windows on WinFlow startup and immediately heal any window left
/// stuck at `alpha = 0` or empty region from a previous abnormally terminated instance.
pub fn heal_all_stranded_on_startup() {
    unsafe {
        let _ = EnumWindows(Some(heal_enum_proc), LPARAM(0));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SweepAction {
    Keep,
    PruneDestroyed,
    RevealStale,
    ReassertCloak,
}

fn should_reassert_now(last_reassert_at: Option<Instant>, now: Instant) -> bool {
    last_reassert_at.map_or(true, |last| {
        now.saturating_duration_since(last) >= REASSERT_COOLDOWN
    })
}

/// Pure state-machine step for `sweep_stale_restores` (shared directly with unit tests).
fn step_concealed_entry(
    entry: &mut ConcealedEntry,
    now: Instant,
    max_restore_age: Duration,
    is_window: bool,
    is_iconic: bool,
    alpha_zero: impl FnOnce() -> bool,
    region_empty: impl FnOnce() -> bool,
) -> SweepAction {
    if !is_window {
        return SweepAction::PruneDestroyed;
    }

    if let Some(started) = entry.restore_started_at {
        if is_iconic {
            // User re-minimized during or right after restore: keep concealed and clear
            // restore timers so the next Restore animation is not prematurely un-cloaked.
            reset_entry_for_reconceal(entry, now);
            return SweepAction::Keep;
        }
        if now.saturating_duration_since(started) >= max_restore_age {
            return SweepAction::RevealStale;
        }
        let need_reassert = !alpha_zero() || (entry.region_cleared && !region_empty());
        if need_reassert && should_reassert_now(entry.last_reassert_at, now) {
            entry.last_reassert_at = Some(now);
            return SweepAction::ReassertCloak;
        }
        return SweepAction::Keep;
    }

    if let Some(seen) = entry.seen_unminimized_at {
        if now.saturating_duration_since(seen) >= ORPHAN_GRACE {
            if !is_iconic {
                return SweepAction::RevealStale;
            }
            entry.seen_unminimized_at = None;
        }
    } else if now.saturating_duration_since(entry.concealed_at) >= CONCEAL_GRACE && !is_iconic {
        entry.seen_unminimized_at = Some(now);
    }

    SweepAction::Keep
}

/// Watchdog:
/// 1. Prunes destroyed HWNDs (with RAII `SavedRgn` cleanup).
/// 2. Resets restore timers if an actively restoring entry became `IsIconic` again.
/// 3. Rate-limitedly reasserts cloak (`LWA_ALPHA = 0` / empty region) if stripped mid-restore.
/// 4. Reveals any non-iconic window whose Restore animation exceeded `max_restore_age`.
/// 5. Reveals any concealed window that became non-iconic (`!IsIconic`) without starting
///    a Restore animation within `150ms` (handles tray/IPC restores cleanly without racing
///    normal `FOREGROUND -> MINIMIZEEND` ordering!).
pub fn sweep_stale_restores(max_restore_age: Duration) {
    let now = Instant::now();

    let (to_reveal, to_reassert) = with_map(|m| {
        let mut stale: Vec<(isize, bool, Option<SavedRgn>, bool)> = Vec::new();
        let mut reassert: Vec<(isize, u64)> = Vec::new();
        m.retain(|&hwnd_raw, entry| {
            let hwnd = HWND(hwnd_raw as *mut c_void);
            let is_win = unsafe { IsWindow(hwnd).as_bool() };
            let is_iconic = if is_win {
                unsafe { IsIconic(hwnd).as_bool() }
            } else {
                false
            };
            match step_concealed_entry(
                entry,
                now,
                max_restore_age,
                is_win,
                is_iconic,
                || is_window_alpha_zero(hwnd_raw),
                || is_window_region_empty(hwnd),
            ) {
                SweepAction::Keep => true,
                SweepAction::PruneDestroyed => false,
                SweepAction::RevealStale => {
                    stale.push((
                        hwnd_raw,
                        entry.had_layered,
                        entry.saved_region.take(),
                        entry.region_cleared,
                    ));
                    false
                }
                SweepAction::ReassertCloak => {
                    reassert.push((hwnd_raw, current_gen(hwnd_raw)));
                    true
                }
            }
        });
        (stale, reassert)
    });

    for (hwnd_raw, had_layered, saved_region, region_cleared) in to_reveal {
        restore_process_tree_priority(hwnd_raw);
        let expected_gen = bump_generation_and_get(hwnd_raw);
        dispatch_restore_async(
            hwnd_raw,
            expected_gen,
            had_layered,
            saved_region,
            region_cleared,
            None,
        );
    }

    for (hwnd_raw, expected_gen) in to_reassert {
        let _ = reveal_sender().send(RevealJob::ReassertCloak {
            hwnd_raw,
            expected_gen,
        });
    }
}

/// Unconditionally reveal every concealed window (called on exit or pause).
pub fn reveal_all() {
    restore_all_process_tree_priorities();
    // Windows revealed asynchronously were already removed from `CONCEALED`, so
    // drain the worker queue first; otherwise a queued job could be abandoned at
    // process exit and leave that window stuck at alpha 0 / empty region.
    let _ = flush_reveal_queue(Duration::from_millis(500));
    let entries: Vec<(isize, bool, Option<SavedRgn>, bool)> = with_map(|m| {
        m.drain()
            .map(|(hwnd_raw, e)| (hwnd_raw, e.had_layered, e.saved_region, e.region_cleared))
            .collect()
    });
    for (hwnd_raw, had_layered, saved_region, region_cleared) in entries {
        restore_hwnd_visibility(
            hwnd_raw,
            had_layered,
            saved_region,
            region_cleared,
            RevealMode::Blocking,
        );
    }
}

fn restore_hwnd_visibility(
    hwnd_raw: isize,
    had_layered: bool,
    saved_region: Option<SavedRgn>,
    region_cleared: bool,
    mode: RevealMode,
) {
    let _mutation_guard = CLOAK_MUTATION_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let hwnd = HWND(hwnd_raw as *mut c_void);
    unsafe {
        if hwnd.is_invalid() || !IsWindow(hwnd).as_bool() {
            forget_original_had_layered(hwnd_raw);
            return;
        }
        let prop_had = GetPropW(hwnd, PROP_HAD_LAYERED).0 as usize;
        let true_had_layered =
            resolve_true_had_layered(prop_had, cached_original_had_layered(hwnd_raw), had_layered);
        let _ = RemovePropW(hwnd, PROP_CONCEALED);
        let _ = RemovePropW(hwnd, PROP_HAD_LAYERED);
        let _ = RemovePropW(hwnd, PROP_REGION_CLEARED);
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let is_layered = (ex_style & (WS_EX_LAYERED.0 as isize)) != 0;
        let style_changed = !true_had_layered && is_layered;
        if is_layered {
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            if !true_had_layered {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex_style & !(WS_EX_LAYERED.0 as isize));
            }
        }
        if region_cleared || saved_region.is_some() {
            let rgn = saved_region.map(SavedRgn::into_hrgn).unwrap_or_default();
            if SetWindowRgn(hwnd, rgn, BOOL(1)) == 0 && !rgn.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(rgn.0));
            }
        }
        if !is_concealed(hwnd_raw) {
            forget_original_had_layered(hwnd_raw);
        }
        // Force DWM/client repaint so Chromium/Electron/WinUI surfaces suspended while
        // minimized never remain black after un-layering or restoring from empty HRGN.
        if style_changed || region_cleared {
            let _ = SetWindowPos(
                hwnd,
                HWND::default(),
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_FRAMECHANGED
                    | SWP_ASYNCWINDOWPOS,
            );
        }
        // RDW_UPDATENOW is synchronous cross-process: only shutdown/healing paths may
        // wait for the repaint. The frame loop's async mode invalidates & erases without
        // blocking the GPU thread; the overlay still covers the window until next vblank.
        let redraw_flags = if mode == RevealMode::Blocking {
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN | RDW_UPDATENOW
        } else {
            RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN
        };
        let _ = RedrawWindow(hwnd, None, HRGN::default(), redraw_flags);
    }
}

/// Drop guard that ensures all concealed windows are restored on shutdown.
pub struct CloakGuard;

impl Drop for CloakGuard {
    fn drop(&mut self) {
        reveal_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::null_mut;
    use windows::core::PCWSTR;
    use windows::Win32::Graphics::Gdi::GetRegionData;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, PeekMessageW,
        RegisterClassW, ShowWindow, TranslateMessage, MSG, PM_REMOVE, SW_MINIMIZE, SW_RESTORE,
        WNDCLASSW, WS_OVERLAPPEDWINDOW,
    };

    static TEST_GDI_LOCK: Mutex<()> = Mutex::new(());

    fn make_entry(now: Instant) -> ConcealedEntry {
        ConcealedEntry {
            had_layered: false,
            saved_region: None,
            region_cleared: true,
            concealed_at: now,
            seen_unminimized_at: None,
            restore_started_at: None,
            last_reassert_at: None,
            cached_tree: None,
        }
    }

    #[test]
    fn saved_rgn_raii_drop_and_into_hrgn_transfer() {
        let _gdi_guard = TEST_GDI_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let rgn1 = CreateRectRgn(0, 0, 20, 20);
            assert!(!rgn1.is_invalid());
            let raw1 = rgn1.0 as isize;
            assert!(GetRegionData(rgn1, 0, None) > 0);
            {
                let saved = SavedRgn::from_hrgn(rgn1).expect("valid region");
                assert!(GetRegionData(HRGN(raw1 as *mut c_void), 0, None) > 0);
                drop(saved);
            }
            assert_eq!(GetRegionData(HRGN(raw1 as *mut c_void), 0, None), 0);

            let rgn2 = CreateRectRgn(1, 1, 30, 30);
            assert!(!rgn2.is_invalid());
            let saved2 = SavedRgn::from_hrgn(rgn2).expect("valid region");
            let transferred = saved2.into_hrgn();
            assert!(GetRegionData(transferred, 0, None) > 0);
            assert!(DeleteObject(HGDIOBJ(transferred.0)).as_bool());
            assert_eq!(GetRegionData(transferred, 0, None), 0);
            assert!(SavedRgn::from_hrgn(HRGN::default()).is_none());
        }
    }

    #[test]
    fn sweep_does_not_reveal_reminimized_restore_entry() {
        let t0 = Instant::now();
        let mut entry = make_entry(t0);
        entry.restore_started_at = Some(t0);
        entry.seen_unminimized_at = Some(t0);
        entry.last_reassert_at = Some(t0);

        // Even well past max_restore_age, if the window became iconic again, never reveal it!
        let later = t0 + Duration::from_millis(2500);
        let action = step_concealed_entry(
            &mut entry,
            later,
            Duration::from_millis(1800),
            true,
            true,
            || false,
            || false,
        );

        assert_eq!(action, SweepAction::Keep);
        assert!(entry.restore_started_at.is_none());
        assert!(entry.seen_unminimized_at.is_none());
        assert!(entry.last_reassert_at.is_none());
        assert_eq!(entry.concealed_at, later);
    }

    #[test]
    fn sweep_reveals_stale_non_iconic_restore_entry() {
        let t0 = Instant::now();
        let mut entry = make_entry(t0);
        entry.restore_started_at = Some(t0);

        let before_timeout = t0 + Duration::from_millis(1799);
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                before_timeout,
                Duration::from_millis(1800),
                true,
                false,
                || true,
                || true,
            ),
            SweepAction::Keep
        );

        let at_timeout = t0 + Duration::from_millis(1800);
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                at_timeout,
                Duration::from_millis(1800),
                true,
                false,
                || true,
                || true,
            ),
            SweepAction::RevealStale
        );
    }

    #[test]
    fn reassert_cloak_respects_cooldown_and_guards() {
        let t0 = Instant::now();
        let mut entry = make_entry(t0);

        // Not restoring yet -> guard blocks reassert.
        assert!(should_reassert_with_guard(true, Some(&entry)).is_none());

        // Actively restoring, both alpha & region intact -> no reassert needed.
        entry.restore_started_at = Some(t0);
        assert!(should_reassert_with_guard(true, Some(&entry)).is_some());
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                t0 + Duration::from_millis(5),
                Duration::from_millis(1800),
                true,
                false,
                || true,
                || true,
            ),
            SweepAction::Keep
        );

        // Target app wipes WS_EX_LAYERED (alpha_zero = false) -> triggers ReassertCloak.
        let t1 = t0 + Duration::from_millis(10);
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                t1,
                Duration::from_millis(1800),
                true,
                false,
                || false,
                || true,
            ),
            SweepAction::ReassertCloak
        );
        assert_eq!(entry.last_reassert_at, Some(t1));

        // Within 20ms cooldown -> rate-limited to Keep even if still wiped.
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                t1 + Duration::from_millis(19),
                Duration::from_millis(1800),
                true,
                false,
                || false,
                || false,
            ),
            SweepAction::Keep
        );

        // After 20ms cooldown -> triggers again when region is lost.
        let t2 = t1 + Duration::from_millis(20);
        assert_eq!(
            step_concealed_entry(
                &mut entry,
                t2,
                Duration::from_millis(1800),
                true,
                false,
                || true,
                || false,
            ),
            SweepAction::ReassertCloak
        );

        // Generation bump or removed entry -> never triggers ReassertCloak.
        assert!(should_reassert_with_guard(false, Some(&entry)).is_none());
        assert!(should_reassert_with_guard(true, None).is_none());
    }

    #[test]
    fn reconceal_resets_restore_timers_and_already_tracked_win32_reapplies() {
        let _gdi_guard = TEST_GDI_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        let mut entry = make_entry(t0);
        entry.restore_started_at = Some(t0);
        entry.seen_unminimized_at = Some(t0);
        entry.last_reassert_at = Some(t0);
        let t1 = t0 + Duration::from_millis(50);
        reset_entry_for_reconceal(&mut entry, t1);
        assert_eq!(entry.concealed_at, t1);
        assert!(entry.restore_started_at.is_none());
        assert!(entry.seen_unminimized_at.is_none());
        assert!(entry.last_reassert_at.is_none());

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: windows::Win32::Foundation::WPARAM,
            lparam: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        unsafe {
            let class_name = w!("WinFlowStage32TestWindow");
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                Default::default(),
                class_name,
                PCWSTR(null_mut()),
                WS_OVERLAPPEDWINDOW,
                -32000,
                -32000,
                160,
                120,
                None,
                None,
                hinstance,
                None,
            );
            if let Ok(hwnd) = hwnd {
                let key = hwnd.0 as isize;
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                assert!(IsIconic(hwnd).as_bool());

                let custom_rgn = CreateRectRgn(0, 0, 100, 80);
                assert!(!custom_rgn.is_invalid());
                assert_ne!(SetWindowRgn(hwnd, custom_rgn, BOOL(0)), 0);

                let gen0 = snapshot_generation(key);
                assert!(conceal_for_restore(key, gen0));
                assert!(is_window_alpha_zero(key));
                assert!(is_window_region_empty(hwnd));
                assert!(is_window_cloaked(key));
                with_map(|m| {
                    let e = m.get(&key).expect("tracked entry");
                    assert!(e.saved_region.is_some());
                    assert!(e.region_cleared);
                });

                // Simulate active restore + target app wiping WS_EX_LAYERED & region,
                // followed by rapid re-minimize -> conceal_for_restore(already_tracked).
                assert!(begin_restore_reveal(key));
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, 0);
                SetWindowRgn(hwnd, HRGN::default(), BOOL(0));
                assert!(!is_window_alpha_zero(key));
                assert!(!is_window_region_empty(hwnd));

                let gen1 = snapshot_generation(key);
                assert!(conceal_for_restore(key, gen1));
                assert!(is_window_alpha_zero(key));
                assert!(is_window_region_empty(hwnd));
                with_map(|m| {
                    let e = m.get(&key).expect("tracked entry");
                    assert!(e.restore_started_at.is_none());
                    assert!(e.seen_unminimized_at.is_none());
                    assert!(e.saved_region.is_some());
                });

                let _ = ShowWindow(hwnd, SW_RESTORE);
                reveal_window(key);
                assert!(!is_window_alpha_zero(key));
                assert!(!is_window_region_empty(hwnd));
                assert!(!is_window_cloaked(key));

                // Verify saved SIMPLEREGION was restored.
                let probe = CreateRectRgn(0, 0, 0, 0);
                assert_eq!(GetWindowRgn(hwnd, probe), SIMPLEREGION);
                let _ = DeleteObject(HGDIOBJ(probe.0));

                // Verify stranded region-only cloak (WS_EX_LAYERED wiped) is detected & healed.
                assert!(set_empty_window_region(hwnd));
                assert!(!is_window_alpha_zero(key));
                assert!(is_window_region_cloaked(key));
                assert!(is_window_cloaked(key));
                assert!(heal_stranded_window(key));
                assert!(!is_window_region_empty(hwnd));
                assert!(!is_window_cloaked(key));

                let _ = DestroyWindow(hwnd);
            }
        }
    }

    #[test]
    fn reveal_window_async_with_signal_flips_done_after_job_completes() {
        let _gdi_guard = TEST_GDI_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        unsafe extern "system" fn test_wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: windows::Win32::Foundation::WPARAM,
            lparam: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }

        unsafe {
            let class_name = w!("WinFlowStage34SignalTestWindow");
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(test_wnd_proc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                Default::default(),
                class_name,
                PCWSTR(null_mut()),
                WS_OVERLAPPEDWINDOW,
                -32000,
                -32000,
                160,
                120,
                None,
                None,
                hinstance,
                None,
            );
            if let Ok(hwnd) = hwnd {
                let key = hwnd.0 as isize;
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                let gen = snapshot_generation(key);
                assert!(conceal_for_restore(key, gen));
                assert!(is_window_cloaked(key));

                let wait_until_done = |done: &AtomicBool| -> bool {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let mut msg = MSG::default();
                    while !done.load(Ordering::Acquire) {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if done.load(Ordering::Acquire) {
                            return true;
                        }
                        if Instant::now() >= deadline {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    true
                };

                let _ = ShowWindow(hwnd, SW_RESTORE);
                let done = reveal_window_async_with_signal(key);
                assert!(
                    wait_until_done(&done),
                    "Restore reveal job must flip completion signal to true"
                );
                assert!(!is_window_cloaked(key));

                // Untracked path (RevealJob::HealStranded) must also flip completion signal.
                let done_untracked = reveal_window_async_with_signal(key);
                assert!(
                    wait_until_done(&done_untracked),
                    "HealStranded reveal job must flip completion signal to true"
                );

                let _ = DestroyWindow(hwnd);
            }
        }
    }

    #[test]
    fn reveal_job_guard_rejects_superseded_or_reconcealed_hwnd() {
        let key = 0x7777_0001isize;
        let expected = bump_generation_and_get(key);
        assert!(should_run_reveal_job(key, expected));

        // If the HWND was immediately re-minimized and re-inserted into CONCEALED
        // before the reveal worker ran, the stale reveal job must abort.
        with_map(|m| {
            m.insert(
                key,
                ConcealedEntry {
                    had_layered: false,
                    saved_region: None,
                    region_cleared: false,
                    concealed_at: Instant::now(),
                    seen_unminimized_at: None,
                    restore_started_at: None,
                    last_reassert_at: None,
                    cached_tree: None,
                },
            );
        });
        assert!(!should_run_reveal_job(key, expected));

        // Removing from CONCEALED restores eligibility for the matching generation,
        // while advancing generation invalidates the stale reveal job.
        with_map(|m| {
            m.remove(&key);
        });
        assert!(should_run_reveal_job(key, expected));
        let newer = bump_generation_and_get(key);
        assert_ne!(newer, expected);
        assert!(!should_run_reveal_job(key, expected));
    }

    #[test]
    fn restore_throttle_table_refcounts_shared_pids_without_overwriting_originals() {
        let mut table = RestoreThrottleTable::default();
        let mut applied = Vec::new();
        table.acquire_lease(0xA, &[101, 102], |pid| {
            applied.push(pid);
            Some((0x20, Some(2)))
        });
        assert_eq!(applied, vec![101, 102]);

        // Second window in the same process tree must NOT re-apply or overwrite saved classes.
        table.acquire_lease(0xB, &[101, 102, 103], |pid| {
            applied.push(pid);
            Some((0x20, Some(2)))
        });
        assert_eq!(applied, vec![101, 102, 103]);

        // Releasing 0xA keeps 101 & 102 throttled until 0xB releases too.
        assert!(table.release_lease(0xA).is_empty());
        let mut restored = table.release_lease(0xB);
        restored.sort_by_key(|&(pid, _, _)| pid);
        assert_eq!(
            restored,
            vec![(101, 0x20, Some(2)), (102, 0x20, Some(2)), (103, 0x20, Some(2))]
        );
        assert!(table.release_lease(0xB).is_empty());

        // Protected shell/self binaries are never throttled.
        assert!(is_protected_shell_or_self_exe(r"c:\windows\explorer.exe"));
        assert!(is_protected_shell_or_self_exe(r"d:\winflow\winflow.exe"));
        assert!(!is_protected_shell_or_self_exe(r"c:\apps\t3 code (beta).exe"));
    }

    #[test]
    fn resolve_true_had_layered_never_misreads_winflow_own_layered_bit() {
        // Explicit PROP_HAD_LAYERED tag always wins over live WS_EX_LAYERED.
        assert!(!resolve_true_had_layered(1, None, true));
        assert!(!resolve_true_had_layered(1, Some(true), true));
        assert!(resolve_true_had_layered(2, Some(false), false));

        // Rapid Minimize #2 after Minimize #1 removed PROP_HAD_LAYERED (prop == 0) while
        // WinFlow's own WS_EX_LAYERED is still briefly present on the HWND: cached original
        // `Some(false)` prevents permanently poisoning `had_layered = true`.
        assert!(!resolve_true_had_layered(0, Some(false), true));
        assert!(resolve_true_had_layered(0, Some(true), false));

        // First-ever observation of a window falls back to live WS_EX_LAYERED.
        assert!(!resolve_true_had_layered(0, None, false));
        assert!(resolve_true_had_layered(0, None, true));
    }
}

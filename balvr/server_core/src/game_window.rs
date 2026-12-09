//! Optional VR game desktop-mirror window management (`GameWindowMode`).
//!
//! When enabled, shrinks (320×180, non-activated) or minimizes the active VR game's top-level
//! desktop mirror window to reduce VRAM (desktop swapchain + companion targets) and DWM/GPU
//! composition overhead, and restores the original window placement when turned off or when the
//! session ends.

use balvr_session::GameWindowMode;

#[cfg(windows)]
mod imp {
    use balvr_common::{debug, info, parking_lot::Mutex};
    use balvr_session::GameWindowMode;
    use std::{
        sync::LazyLock,
        thread,
        time::{Duration, Instant},
    };
    use windows::{
        Win32::{
            Foundation::{HWND, LPARAM, RECT},
            UI::WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GetWindow, GetWindowLongW, GetWindowPlacement,
                GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible,
                SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SW_SHOWNORMAL,
                SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOZORDER,
                SetWindowPlacement, SetWindowPos, ShowWindowAsync, WINDOWPLACEMENT,
                WS_EX_TOOLWINDOW,
            },
        },
        core::BOOL,
    };

    const SHRINK_WIDTH_PX: i32 = 320;
    const SHRINK_HEIGHT_PX: i32 = 180;
    const WINDOW_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
    const WINDOW_DISCOVERY_POLL: Duration = Duration::from_millis(750);

    #[derive(Clone, Copy)]
    struct SavedWindow {
        pid: u32,
        hwnd: isize,
        original_placement: WINDOWPLACEMENT,
        applied_mode: GameWindowMode,
    }

    enum TrackingState {
        Idle,
        Tracking {
            pid: u32,
            managed: Option<SavedWindow>,
        },
    }

    struct ManagerState {
        mode: GameWindowMode,
        tracking: TrackingState,
        generation: u64,
        poller_active: bool,
    }

    static MANAGER: LazyLock<Mutex<ManagerState>> = LazyLock::new(|| {
        Mutex::new(ManagerState {
            mode: GameWindowMode::Off,
            tracking: TrackingState::Idle,
            generation: 0,
            poller_active: false,
        })
    });

    fn window_belongs_to(hwnd: HWND, pid: u32) -> bool {
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            return false;
        }
        let mut win_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut win_pid)) };
        win_pid == pid
    }

    fn find_main_window(pid: u32) -> Option<HWND> {
        struct Search {
            pid: u32,
            best: Option<(i64, isize)>,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let search = unsafe { &mut *(lparam.0 as *mut Search) };
            let mut win_pid = 0u32;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut win_pid)) };
            if win_pid != search.pid {
                return BOOL(1);
            }
            if !unsafe { IsWindowVisible(hwnd).as_bool() } {
                return BOOL(1);
            }
            // Skip owned dialogs / splash tooltips / tool windows.
            if unsafe { GetWindow(hwnd, GW_OWNER) }.is_ok_and(|owner| !owner.0.is_null()) {
                return BOOL(1);
            }
            let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
            if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
                return BOOL(1);
            }
            let w = (rect.right - rect.left) as i64;
            let h = (rect.bottom - rect.top) as i64;
            let iconic = unsafe { IsIconic(hwnd).as_bool() };
            if !iconic && (w < 64 || h < 64) {
                return BOOL(1);
            }
            let area = if iconic { 1 } else { w.saturating_mul(h) };
            if search.best.is_none_or(|(best_area, _)| area > best_area) {
                search.best = Some((area, hwnd.0 as isize));
            }
            BOOL(1)
        }

        let mut search = Search { pid, best: None };
        let _ =
            unsafe { EnumWindows(Some(enum_proc), LPARAM(&mut search as *mut Search as isize)) };
        search.best.map(|(_, raw)| HWND(raw as *mut _))
    }

    fn restore_window(saved: SavedWindow) {
        let hwnd = HWND(saved.hwnd as *mut _);
        if !window_belongs_to(hwnd, saved.pid) {
            return;
        }
        let mut wp = saved.original_placement;
        // Avoid stealing focus when restoring a normal window.
        if wp.showCmd == SW_SHOWNORMAL.0 as u32 {
            wp.showCmd = SW_SHOWNOACTIVATE.0 as u32;
        }
        unsafe {
            let _ = SetWindowPlacement(hwnd, &wp);
        }
        debug!(
            "Restored VR game window (pid={}, hwnd={:#x})",
            saved.pid, saved.hwnd
        );
    }

    fn apply_mode_to_window(
        hwnd: HWND,
        pid: u32,
        mode: GameWindowMode,
        existing: Option<SavedWindow>,
    ) -> Option<SavedWindow> {
        if !window_belongs_to(hwnd, pid) {
            return None;
        }
        let original_placement = match existing {
            Some(saved) if saved.hwnd == hwnd.0 as isize && saved.pid == pid => {
                if saved.applied_mode == mode {
                    return Some(saved);
                }
                saved.original_placement
            }
            _ => {
                let mut wp = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                if unsafe { GetWindowPlacement(hwnd, &mut wp) }.is_err() {
                    return None;
                }
                wp
            }
        };

        match mode {
            GameWindowMode::Off => {
                restore_window(SavedWindow {
                    pid,
                    hwnd: hwnd.0 as isize,
                    original_placement,
                    applied_mode: GameWindowMode::Off,
                });
                None
            }
            GameWindowMode::Shrink => {
                // Atomically un-minimize/un-maximize and update rcNormalPosition to 320x180
                // without stealing focus, avoiding any ShowWindowAsync race.
                let mut wp = original_placement;
                wp.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                wp.rcNormalPosition.right = wp.rcNormalPosition.left + SHRINK_WIDTH_PX;
                wp.rcNormalPosition.bottom = wp.rcNormalPosition.top + SHRINK_HEIGHT_PX;
                let placement_ok = unsafe { SetWindowPlacement(hwnd, &wp) }.is_ok();
                // Follow with SWP_NOSENDCHANGING so engines that clamp/cancel external resizes
                // in WM_WINDOWPOSCHANGING / WM_GETMINMAXINFO still shrink, while WM_SIZE is
                // still delivered so the DXGI swapchain can resize.
                let pos_ok = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        0,
                        0,
                        SHRINK_WIDTH_PX,
                        SHRINK_HEIGHT_PX,
                        SWP_NOMOVE
                            | SWP_NOZORDER
                            | SWP_NOACTIVATE
                            | SWP_NOOWNERZORDER
                            | SWP_NOSENDCHANGING,
                    )
                }
                .is_ok();
                if placement_ok || pos_ok {
                    let mut actual = RECT::default();
                    let (aw, ah) = if unsafe { GetWindowRect(hwnd, &mut actual) }.is_ok() {
                        (actual.right - actual.left, actual.bottom - actual.top)
                    } else {
                        (0, 0)
                    };
                    info!(
                        "Shrunk VR game window (pid={pid}, requested {SHRINK_WIDTH_PX}x{SHRINK_HEIGHT_PX}, actual {aw}x{ah})"
                    );
                    Some(SavedWindow {
                        pid,
                        hwnd: hwnd.0 as isize,
                        original_placement,
                        applied_mode: GameWindowMode::Shrink,
                    })
                } else {
                    debug!("Could not resize VR game window (pid={pid}; may be elevated)");
                    None
                }
            }
            GameWindowMode::Minimize => {
                let mut cur_wp = WINDOWPLACEMENT {
                    length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                    ..Default::default()
                };
                let already_min = unsafe { GetWindowPlacement(hwnd, &mut cur_wp) }.is_ok()
                    && cur_wp.showCmd == SW_SHOWMINIMIZED.0 as u32;
                if !already_min {
                    let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE) };
                }
                info!("Minimized VR game window (pid={pid})");
                Some(SavedWindow {
                    pid,
                    hwnd: hwnd.0 as isize,
                    original_placement,
                    applied_mode: GameWindowMode::Minimize,
                })
            }
        }
    }

    fn apply_locked(state: &mut ManagerState) {
        let mode = state.mode;
        match &mut state.tracking {
            TrackingState::Idle => {}
            TrackingState::Tracking { pid, managed } => {
                if mode == GameWindowMode::Off {
                    if let Some(saved) = managed.take() {
                        restore_window(saved);
                    }
                    return;
                }
                let pid = *pid;
                let existing = managed.filter(|s| window_belongs_to(HWND(s.hwnd as *mut _), pid));
                let target_hwnd = existing
                    .map(|s| HWND(s.hwnd as *mut _))
                    .or_else(|| find_main_window(pid));
                if let Some(hwnd) = target_hwnd {
                    *managed = apply_mode_to_window(hwnd, pid, mode, existing);
                } else {
                    *managed = None;
                    spawn_discovery_poller_locked(state);
                }
            }
        }
    }

    fn spawn_discovery_poller_locked(state: &mut ManagerState) {
        if state.poller_active {
            return;
        }
        state.poller_active = true;
        let start_gen = state.generation;
        thread::Builder::new()
            .name("game-window-poller".into())
            .spawn(move || {
                let deadline = Instant::now() + WINDOW_DISCOVERY_TIMEOUT;
                loop {
                    thread::sleep(WINDOW_DISCOVERY_POLL);
                    let mut guard = MANAGER.lock();
                    if guard.generation != start_gen
                        || guard.mode == GameWindowMode::Off
                        || Instant::now() >= deadline
                    {
                        guard.poller_active = false;
                        return;
                    }
                    let (pid, has_managed) = match guard.tracking {
                        TrackingState::Tracking { pid, managed } => (pid, managed.is_some()),
                        TrackingState::Idle => {
                            guard.poller_active = false;
                            return;
                        }
                    };
                    if has_managed {
                        guard.poller_active = false;
                        return;
                    }
                    let mode = guard.mode;
                    drop(guard);

                    if let Some(hwnd) = find_main_window(pid) {
                        let mut guard = MANAGER.lock();
                        if guard.generation == start_gen
                            && guard.mode == mode
                            && let TrackingState::Tracking {
                                pid: cur_pid,
                                managed,
                            } = &mut guard.tracking
                            && *cur_pid == pid
                        {
                            *managed = apply_mode_to_window(hwnd, pid, mode, *managed);
                        }
                        guard.poller_active = false;
                        return;
                    }
                }
            })
            .ok();
    }

    pub fn set_mode(mode: GameWindowMode) {
        let mut state = MANAGER.lock();
        if state.mode == mode {
            return;
        }
        state.mode = mode;
        state.generation = state.generation.wrapping_add(1);
        apply_locked(&mut state);
    }

    pub fn set_active_game_pid(pid: Option<u32>) {
        let pid = pid.filter(|&p| p != 0 && p != std::process::id());
        let mut state = MANAGER.lock();
        let same_pid = match (&state.tracking, pid) {
            (TrackingState::Idle, None) => true,
            (TrackingState::Tracking { pid: cur, .. }, Some(next)) => *cur == next,
            _ => false,
        };
        if same_pid {
            return;
        }
        if let TrackingState::Tracking {
            managed: Some(saved),
            ..
        } = &mut state.tracking
        {
            restore_window(*saved);
        }
        state.generation = state.generation.wrapping_add(1);
        state.tracking = match pid {
            Some(pid) => TrackingState::Tracking { pid, managed: None },
            None => TrackingState::Idle,
        };
        apply_locked(&mut state);
    }

    pub fn clear_active_game_pid(pid: u32) {
        if pid == 0 {
            return;
        }
        let mut state = MANAGER.lock();
        let matches =
            matches!(state.tracking, TrackingState::Tracking { pid: cur, .. } if cur == pid);
        if !matches {
            return;
        }
        if let TrackingState::Tracking {
            managed: Some(saved),
            ..
        } = &mut state.tracking
        {
            restore_window(*saved);
        }
        state.generation = state.generation.wrapping_add(1);
        state.tracking = TrackingState::Idle;
    }
}

#[cfg(not(windows))]
mod imp {
    use balvr_session::GameWindowMode;

    pub fn set_mode(_mode: GameWindowMode) {}
    pub fn set_active_game_pid(_pid: Option<u32>) {}
    pub fn clear_active_game_pid(_pid: u32) {}
}

pub fn set_mode(mode: GameWindowMode) {
    imp::set_mode(mode);
}

pub fn set_active_game_pid(pid: Option<u32>) {
    imp::set_active_game_pid(pid);
}

pub fn clear_active_game_pid(pid: u32) {
    imp::clear_active_game_pid(pid);
}

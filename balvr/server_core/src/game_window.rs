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

#[cfg(target_os = "linux")]
mod imp {
    use balvr_common::{debug, info, parking_lot::Mutex};
    use balvr_session::GameWindowMode;
    use std::{
        collections::HashSet,
        fs,
        process::Command,
        sync::{
            LazyLock,
            atomic::{AtomicU64, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    const SHRINK_WIDTH_PX: i32 = 320;
    const SHRINK_HEIGHT_PX: i32 = 180;
    const WINDOW_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(15);
    const WINDOW_DISCOVERY_POLL: Duration = Duration::from_secs(2);

    static SCRIPT_SEQ: AtomicU64 = AtomicU64::new(1);

    #[derive(Clone)]
    struct SavedX11Window {
        win_id: String,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    }

    #[derive(Clone)]
    struct SavedHyprWindow {
        address: String,
        width: i32,
        height: i32,
        floating: bool,
        workspace_id: i32,
    }

    #[derive(Clone)]
    struct ManagedLinuxWindow {
        pid: u32,
        applied_mode: GameWindowMode,
        kwin: bool,
        hypr: Option<SavedHyprWindow>,
        x11: Option<SavedX11Window>,
    }

    enum TrackingState {
        Idle,
        Tracking {
            pid: u32,
            managed: Option<ManagedLinuxWindow>,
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

    /// Collect `root_pid` and its direct/indirect child PIDs (important for Proton/Wine games
    /// whose desktop mirror window may be owned by a child process of the SteamVR-reported PID).
    fn collect_pid_tree(root_pid: u32) -> Vec<u32> {
        let mut children_map: std::collections::HashMap<u32, Vec<u32>> =
            std::collections::HashMap::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Ok(pid) = name.parse::<u32>() else {
                    continue;
                };
                if let Ok(stat) = fs::read_to_string(entry.path().join("stat"))
                    && let Some(rparen) = stat.rfind(')')
                {
                    let mut fields = stat[rparen + 1..].split_whitespace();
                    let _state = fields.next();
                    if let Some(ppid_str) = fields.next()
                        && let Ok(ppid) = ppid_str.parse::<u32>()
                    {
                        children_map.entry(ppid).or_default().push(pid);
                    }
                }
            }
        }
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        let mut stack = vec![root_pid];
        while let Some(p) = stack.pop() {
            if seen.insert(p) {
                result.push(p);
                if let Some(kids) = children_map.get(&p) {
                    stack.extend_from_slice(kids);
                }
            }
        }
        result
    }

    fn is_kde_desktop() -> bool {
        std::env::var("XDG_CURRENT_DESKTOP")
            .map(|v| v.to_ascii_uppercase().contains("KDE"))
            .unwrap_or(false)
    }

    fn is_hyprland_desktop() -> bool {
        std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some()
            || std::env::var("XDG_CURRENT_DESKTOP")
                .map(|v| v.to_ascii_uppercase().contains("HYPRLAND"))
                .unwrap_or(false)
    }

    fn find_hypr_window(pids: &[u32]) -> Option<SavedHyprWindow> {
        let out = Command::new("hyprctl")
            .args(["clients", "-j"])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let val: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
        let arr = val.as_array()?;
        let mut best: Option<(i64, SavedHyprWindow)> = None;
        for c in arr {
            let pid = c.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            if !pids.contains(&pid) {
                continue;
            }
            let Some(address) = c.get("address").and_then(|v| v.as_str()) else {
                continue;
            };
            let w = c.pointer("/size/0").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let h = c.pointer("/size/1").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            if w < 64 || h < 64 {
                continue;
            }
            let floating = c.get("floating").and_then(|v| v.as_bool()).unwrap_or(false);
            let workspace_id = c
                .pointer("/workspace/id")
                .and_then(|v| v.as_i64())
                .unwrap_or(1) as i32;
            let area = (w as i64).saturating_mul(h as i64);
            if best.as_ref().is_none_or(|(ba, _)| area > *ba) {
                best = Some((
                    area,
                    SavedHyprWindow {
                        address: address.to_owned(),
                        width: w,
                        height: h,
                        floating,
                        workspace_id,
                    },
                ));
            }
        }
        best.map(|(_, w)| w)
    }

    fn apply_hypr_mode(win: &SavedHyprWindow, mode: GameWindowMode) -> bool {
        let target = format!("address:{}", win.address);
        match mode {
            GameWindowMode::Off => {
                let ws_arg = format!("{},{}", win.workspace_id, target);
                let _ = Command::new("hyprctl")
                    .args(["dispatch", "movetoworkspacesilent", &ws_arg])
                    .status();
                if win.floating {
                    let sz = format!("exact {} {},{}", win.width, win.height, target);
                    let _ = Command::new("hyprctl")
                        .args(["dispatch", "resizewindowpixel", &sz])
                        .status();
                } else {
                    let _ = Command::new("hyprctl")
                        .args(["dispatch", "settiled", &target])
                        .status();
                }
                true
            }
            GameWindowMode::Shrink => {
                let ws_arg = format!("{},{}", win.workspace_id, target);
                let _ = Command::new("hyprctl")
                    .args(["dispatch", "movetoworkspacesilent", &ws_arg])
                    .status();
                let _ = Command::new("hyprctl")
                    .args(["dispatch", "setfloating", &target])
                    .status();
                let sz = format!("exact {SHRINK_WIDTH_PX} {SHRINK_HEIGHT_PX},{target}");
                Command::new("hyprctl")
                    .args(["dispatch", "resizewindowpixel", &sz])
                    .status()
                    .is_ok_and(|s| s.success())
            }
            GameWindowMode::Minimize => {
                let arg = format!("special:balvr_minimized,{target}");
                Command::new("hyprctl")
                    .args(["dispatch", "movetoworkspacesilent", &arg])
                    .status()
                    .is_ok_and(|s| s.success())
            }
        }
    }

    /// Runs a transient KWin script via `gdbus` on Plasma 5/6 (works for both Wayland & XWayland).
    fn run_kwin_script(pids: &[u32], mode: GameWindowMode) -> bool {
        let seq = SCRIPT_SEQ.fetch_add(1, Ordering::Relaxed);
        let plugin = format!("balvr_game_window_{}_{}", std::process::id(), seq);
        let path = std::env::temp_dir().join(format!("{plugin}.js"));
        let pid_list = pids
            .iter()
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let mode_str = match mode {
            GameWindowMode::Off => "off",
            GameWindowMode::Shrink => "shrink",
            GameWindowMode::Minimize => "minimize",
        };
        let script = format!(
            r#"(function() {{
    var pids = [{pid_list}];
    var mode = "{mode_str}";
    var list = (typeof workspace.windowList === "function")
        ? workspace.windowList()
        : (typeof workspace.clientList === "function" ? workspace.clientList() : []);
    var best = null;
    var bestArea = -1;
    for (var i = 0; i < list.length; i++) {{
        var w = list[i];
        if (!w || pids.indexOf(w.pid) === -1) continue;
        if (w.desktopWindow || w.dock || w.splash || w.utility || w.dialog || w.tooltip) continue;
        if (w.normalWindow === false) continue;
        var g = w.frameGeometry;
        var area = w.minimized ? 1 : (g.width * g.height);
        if (area > bestArea) {{
            bestArea = area;
            best = w;
        }}
    }}
    if (!best) return;
    if (best._balvrMode === mode) return;
    if (!best._balvrOrig) {{
        var og = best.frameGeometry;
        best._balvrOrig = {{
            x: og.x, y: og.y, width: og.width, height: og.height,
            minimized: !!best.minimized,
            fullScreen: !!best.fullScreen
        }};
    }}
    if (mode === "off") {{
        var o = best._balvrOrig;
        best.minimized = o.minimized;
        best.fullScreen = o.fullScreen;
        if (!o.minimized && !o.fullScreen) {{
            best.frameGeometry = {{ x: o.x, y: o.y, width: o.width, height: o.height }};
        }}
        best._balvrMode = "off";
    }} else if (mode === "shrink") {{
        best.minimized = false;
        best.fullScreen = false;
        if (typeof best.setMaximize === "function") {{
            best.setMaximize(false, false);
        }}
        var cur = best.frameGeometry;
        best.frameGeometry = {{ x: cur.x, y: cur.y, width: {SHRINK_WIDTH_PX}, height: {SHRINK_HEIGHT_PX} }};
        best._balvrMode = "shrink";
    }} else if (mode === "minimize") {{
        best.minimized = true;
        best._balvrMode = "minimize";
    }}
}})();
"#
        );

        if fs::write(&path, script).is_err() {
            return false;
        }
        let load = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.kde.KWin",
                "--object-path",
                "/Scripting",
                "--method",
                "org.kde.kwin.Scripting.loadScript",
                &path.to_string_lossy(),
                &plugin,
            ])
            .output();
        let Ok(out) = load else {
            let _ = fs::remove_file(&path);
            return false;
        };
        if !out.status.success() {
            let _ = fs::remove_file(&path);
            return false;
        }
        // Output is like "(12,)"
        let stdout = String::from_utf8_lossy(&out.stdout);
        let script_id = stdout
            .trim()
            .trim_matches(|c: char| !c.is_ascii_digit())
            .to_owned();
        if !script_id.is_empty() {
            let obj_path = format!("/Scripting/Script{script_id}");
            let _ = Command::new("gdbus")
                .args([
                    "call",
                    "--session",
                    "--dest",
                    "org.kde.KWin",
                    "--object-path",
                    &obj_path,
                    "--method",
                    "org.kde.kwin.Script.run",
                ])
                .output();
        }
        let _ = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.kde.KWin",
                "--object-path",
                "/Scripting",
                "--method",
                "org.kde.kwin.Scripting.unloadScript",
                &plugin,
            ])
            .output();
        let _ = fs::remove_file(&path);
        true
    }

    fn find_x11_window(pids: &[u32]) -> Option<SavedX11Window> {
        let mut best: Option<(i64, SavedX11Window)> = None;
        for &pid in pids {
            let Ok(out) = Command::new("xdotool")
                .args(["search", "--onlyvisible", "--pid", &pid.to_string()])
                .output()
            else {
                return None;
            };
            if !out.status.success() {
                continue;
            }
            for line in String::from_utf8_lossy(&out.stdout).lines() {
                let win_id = line.trim();
                if win_id.is_empty() {
                    continue;
                }
                let Ok(geom) = Command::new("xdotool")
                    .args(["getwindowgeometry", "--shell", win_id])
                    .output()
                else {
                    continue;
                };
                if !geom.status.success() {
                    continue;
                }
                let (mut x, mut y, mut w, mut h) = (0i32, 0i32, 0i32, 0i32);
                for kv in String::from_utf8_lossy(&geom.stdout).lines() {
                    if let Some((k, v)) = kv.split_once('=')
                        && let Ok(n) = v.trim().parse::<i32>()
                    {
                        match k.trim() {
                            "X" => x = n,
                            "Y" => y = n,
                            "WIDTH" => w = n,
                            "HEIGHT" => h = n,
                            _ => {}
                        }
                    }
                }
                if w < 64 || h < 64 {
                    continue;
                }
                let area = (w as i64).saturating_mul(h as i64);
                if best.as_ref().is_none_or(|(ba, _)| area > *ba) {
                    best = Some((
                        area,
                        SavedX11Window {
                            win_id: win_id.to_owned(),
                            x,
                            y,
                            width: w,
                            height: h,
                        },
                    ));
                }
            }
        }
        best.map(|(_, w)| w)
    }

    fn apply_x11_mode(win: &SavedX11Window, mode: GameWindowMode) -> bool {
        match mode {
            GameWindowMode::Off => {
                let _ = Command::new("xdotool")
                    .args(["windowmap", &win.win_id])
                    .status();
                let _ = Command::new("xdotool")
                    .args([
                        "windowsize",
                        &win.win_id,
                        &win.width.to_string(),
                        &win.height.to_string(),
                    ])
                    .status();
                let _ = Command::new("xdotool")
                    .args([
                        "windowmove",
                        &win.win_id,
                        &win.x.to_string(),
                        &win.y.to_string(),
                    ])
                    .status();
                true
            }
            GameWindowMode::Shrink => {
                let _ = Command::new("xdotool")
                    .args(["windowmap", &win.win_id])
                    .status();
                Command::new("xdotool")
                    .args([
                        "windowsize",
                        &win.win_id,
                        &SHRINK_WIDTH_PX.to_string(),
                        &SHRINK_HEIGHT_PX.to_string(),
                    ])
                    .status()
                    .is_ok_and(|s| s.success())
            }
            GameWindowMode::Minimize => Command::new("xdotool")
                .args(["windowminimize", &win.win_id])
                .status()
                .is_ok_and(|s| s.success()),
        }
    }

    fn restore_window(saved: ManagedLinuxWindow) {
        if saved.kwin {
            let pids = collect_pid_tree(saved.pid);
            let _ = run_kwin_script(&pids, GameWindowMode::Off);
            debug!("Restored VR game window via KWin (pid={})", saved.pid);
        } else if let Some(hypr) = saved.hypr {
            let _ = apply_hypr_mode(&hypr, GameWindowMode::Off);
            debug!("Restored VR game window via Hyprland (pid={})", saved.pid);
        } else if let Some(x11) = saved.x11 {
            let _ = apply_x11_mode(&x11, GameWindowMode::Off);
            debug!("Restored VR game window via X11 (pid={})", saved.pid);
        }
    }

    fn apply_to_pid(
        pid: u32,
        mode: GameWindowMode,
        existing: Option<ManagedLinuxWindow>,
    ) -> Option<ManagedLinuxWindow> {
        let pids = collect_pid_tree(pid);
        if is_kde_desktop() {
            if run_kwin_script(&pids, mode) {
                if mode == GameWindowMode::Off {
                    return None;
                }
                if existing.as_ref().is_none_or(|e| e.applied_mode != mode) {
                    info!("Applied VR game window mode {mode:?} via KWin (pid={pid})");
                }
                return Some(ManagedLinuxWindow {
                    pid,
                    applied_mode: mode,
                    kwin: true,
                    hypr: None,
                    x11: None,
                });
            }
        }

        if is_hyprland_desktop() {
            let hypr = existing
                .as_ref()
                .and_then(|e| e.hypr.clone())
                .or_else(|| find_hypr_window(&pids))?;
            if apply_hypr_mode(&hypr, mode) {
                if mode == GameWindowMode::Off {
                    return None;
                }
                info!("Applied VR game window mode {mode:?} via Hyprland (pid={pid})");
                return Some(ManagedLinuxWindow {
                    pid,
                    applied_mode: mode,
                    kwin: false,
                    hypr: Some(hypr),
                    x11: None,
                });
            }
            return None;
        }

        let x11 = existing
            .and_then(|e| e.x11)
            .or_else(|| find_x11_window(&pids))?;
        if apply_x11_mode(&x11, mode) {
            if mode == GameWindowMode::Off {
                return None;
            }
            info!("Applied VR game window mode {mode:?} via X11 (pid={pid})");
            Some(ManagedLinuxWindow {
                pid,
                applied_mode: mode,
                kwin: false,
                hypr: None,
                x11: Some(x11),
            })
        } else {
            None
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
                let existing = managed.clone();
                *managed = apply_to_pid(pid, mode, existing);
                // On KDE Wayland, the game window may appear seconds after launch; poll idempotently.
                if managed.is_none() || is_kde_desktop() {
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
                    let (pid, existing) = match &guard.tracking {
                        TrackingState::Tracking { pid, managed } => (*pid, managed.clone()),
                        TrackingState::Idle => {
                            guard.poller_active = false;
                            return;
                        }
                    };
                    if existing.as_ref().is_some_and(|m| !m.kwin) {
                        guard.poller_active = false;
                        return;
                    }
                    let mode = guard.mode;
                    drop(guard);

                    let next = apply_to_pid(pid, mode, existing);
                    let mut guard = MANAGER.lock();
                    if guard.generation == start_gen
                        && guard.mode == mode
                        && let TrackingState::Tracking {
                            pid: cur_pid,
                            managed,
                        } = &mut guard.tracking
                        && *cur_pid == pid
                        && next.is_some()
                    {
                        *managed = next;
                        if !is_kde_desktop() {
                            guard.poller_active = false;
                            return;
                        }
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

    pub fn active_game_pid() -> Option<u32> {
        match MANAGER.lock().tracking {
            TrackingState::Tracking { pid, .. } => Some(pid),
            TrackingState::Idle => None,
        }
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
            restore_window(saved.clone());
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
            restore_window(saved.clone());
        }
        state.generation = state.generation.wrapping_add(1);
        state.tracking = TrackingState::Idle;
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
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

#[cfg(target_os = "linux")]
pub(crate) fn active_game_pid() -> Option<u32> {
    imp::active_game_pid()
}

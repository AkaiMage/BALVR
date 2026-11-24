//! Lightweight native Windows system tray host for `balvr_dashboard --background`.
//! Runs the remote launcher with zero GPUI window overhead until the user opens the dashboard.

use balvr_filesystem as afs;

#[cfg(windows)]
pub fn run_background(layout: afs::Layout) {
    use crate::{remote_launcher, steamvr_launcher};
    use balvr_common::{error, info};
    use std::{
        ffi::OsStr,
        mem,
        os::windows::ffi::OsStrExt,
        process::Command,
        sync::atomic::{AtomicBool, Ordering},
    };
    use windows::{
        Win32::{
            Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM},
            UI::{
                Shell::{
                    ExtractIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE,
                    NOTIFYICONDATAW, Shell_NotifyIconW,
                },
                WindowsAndMessaging::{
                    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
                    DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, HICON,
                    IDI_APPLICATION, LoadIconW, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG,
                    PostQuitMessage, RegisterClassW, SetForegroundWindow, TPM_BOTTOMALIGN,
                    TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu, TranslateMessage, WM_APP,
                    WM_DEVICECHANGE, WM_LBUTTONDBLCLK, WM_RBUTTONUP, WNDCLASSW,
                },
            },
        },
        core::PCWSTR,
    };

    const WM_TRAYICON: u32 = WM_APP + 1;
    const CMD_OPEN: usize = 1001;
    const CMD_VR: usize = 1002;
    const CMD_DESKTOP: usize = 1003;
    const CMD_QUIT: usize = 1004;

    static LAYOUT_CELL: std::sync::OnceLock<afs::Layout> = std::sync::OnceLock::new();
    static QUIT_KILL_STREAM: AtomicBool = AtomicBool::new(false);
    let _ = LAYOUT_CELL.set(layout.clone());
    QUIT_KILL_STREAM.store(false, Ordering::Relaxed);

    fn wide_null(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open_dashboard_and_exit() {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe).spawn();
        }
        unsafe { PostQuitMessage(0) };
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_DEVICECHANGE {
            remote_launcher::notify_usb_change();
            return LRESULT(1);
        }
        if msg == WM_TRAYICON {
            let event = (lparam.0 & 0xffff) as u32;
            if event == WM_LBUTTONDBLCLK {
                open_dashboard_and_exit();
                return LRESULT(0);
            }
            if event == WM_RBUTTONUP {
                unsafe {
                    if let Ok(menu) = CreatePopupMenu() {
                        let vr_running = steamvr_launcher::is_steamvr_running();
                        let desktop_running = remote_launcher::is_desktop_streamer_running();

                        let vr_flags = if desktop_running {
                            MF_STRING | MF_GRAYED
                        } else {
                            MF_STRING
                        };
                        let desktop_flags = if vr_running {
                            MF_STRING | MF_GRAYED
                        } else {
                            MF_STRING
                        };

                        let open_lbl = wide_null("Open BALVR Dashboard");
                        let vr_lbl = wide_null(if vr_running { "Stop VR" } else { "Start VR" });
                        let desktop_lbl = wide_null(if desktop_running {
                            "Stop Desktop"
                        } else {
                            "Start Desktop"
                        });
                        let quit_lbl = wide_null("Quit Background Agent");
                        let _ = AppendMenuW(menu, MF_STRING, CMD_OPEN, PCWSTR(open_lbl.as_ptr()));
                        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                        let _ = AppendMenuW(menu, vr_flags, CMD_VR, PCWSTR(vr_lbl.as_ptr()));
                        let _ = AppendMenuW(
                            menu,
                            desktop_flags,
                            CMD_DESKTOP,
                            PCWSTR(desktop_lbl.as_ptr()),
                        );
                        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
                        let _ = AppendMenuW(menu, MF_STRING, CMD_QUIT, PCWSTR(quit_lbl.as_ptr()));

                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let _ = SetForegroundWindow(hwnd);
                        let cmd = TrackPopupMenu(
                            menu,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD,
                            pt.x,
                            pt.y,
                            Some(0),
                            hwnd,
                            None,
                        )
                        .0 as usize;
                        let _ = DestroyMenu(menu);

                        match cmd {
                            CMD_OPEN => open_dashboard_and_exit(),
                            CMD_VR => {
                                if vr_running {
                                    remote_launcher::stop_vr();
                                } else {
                                    remote_launcher::launch_vr();
                                }
                            }
                            CMD_DESKTOP => {
                                if desktop_running {
                                    remote_launcher::stop_desktop();
                                } else if let Some(layout) = LAYOUT_CELL.get() {
                                    remote_launcher::launch_desktop(layout.clone());
                                }
                            }
                            CMD_QUIT => {
                                QUIT_KILL_STREAM.store(true, Ordering::Relaxed);
                                PostQuitMessage(0);
                            }
                            _ => {}
                        }
                    }
                }
                return LRESULT(0);
            }
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let _launcher = remote_launcher::start(layout, false);
    info!("BALVR background agent running in system tray");

    let class_name = wide_null("BALVRBackgroundTrayClass");
    let hinstance = HINSTANCE::default();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassW(&wc);
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            PCWSTR(class_name.as_ptr()),
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinstance),
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            error!("Failed to create tray message window: {e}");
            return;
        }
    };

    let extracted_icon = std::env::current_exe().ok().and_then(|exe| {
        let wide = wide_null(&exe.to_string_lossy());
        let h = unsafe { ExtractIconW(None, PCWSTR(wide.as_ptr()), 0) };
        (!h.is_invalid() && h.0 as usize > 1).then_some(h)
    });
    let icon: HICON = extracted_icon
        .unwrap_or_else(|| unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() });
    let mut tip = [0u16; 128];
    let tip_text = wide_null("BALVR Background Agent (Ready for Headset)");
    let copy_len = tip_text.len().min(tip.len());
    tip[..copy_len].copy_from_slice(&tip_text[..copy_len]);

    let nid = NOTIFYICONDATAW {
        cbSize: mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAYICON,
        hIcon: icon,
        szTip: tip,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        if let Some(h) = extracted_icon {
            let _ = DestroyIcon(h);
        }
        let _ = DestroyWindow(hwnd);
    }

    drop(_launcher);

    if QUIT_KILL_STREAM.load(Ordering::Relaxed) {
        remote_launcher::stop_all_sync();
    }
}

#[cfg(not(windows))]
pub fn run_background(layout: afs::Layout) {
    let _launcher = crate::remote_launcher::start(layout, false);
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

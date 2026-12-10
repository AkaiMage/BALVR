//! Lightweight remote launcher agent allowing a headset in the lobby to start VR (SteamVR) or
//! Desktop mode on the PC without opening the dashboard UI.
//!
//! Runs in both `--background` (system tray) mode and normal dashboard GUI mode:
//! - TCP `0.0.0.0:9945` for `Status`, `LaunchVr`, and `LaunchDesktop` (also reachable from USB
//!   headsets via `adb reverse tcp:9945 tcp:9945` on `127.0.0.1:9945`).
//! - UDP `0.0.0.0:9945` for LAN discovery probes from trusted Wi-Fi headsets.

use crate::{data_sources, desktop, steamvr_launcher};
use balvr_adb::{ReversePortStatus, WiredConnection};
use balvr_common::{
    info,
    parking_lot::{Condvar, Mutex},
    warn,
};
use balvr_filesystem as afs;
use balvr_packets::{
    LAUNCHER_PORT, LauncherMode, LauncherRequest, LauncherResponse, LauncherStatus,
};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const LAUNCH_GRACE: Duration = Duration::from_secs(12);

static USB_CHANGE: LazyLock<(Mutex<u64>, Condvar)> =
    LazyLock::new(|| (Mutex::new(0), Condvar::new()));

/// Signals USB/ADB watchers (both `remote_launcher` and `data_sources::wired_thread`) that a
/// device or state change occurred.
pub fn notify_usb_change() {
    let mut generation = USB_CHANGE.0.lock();
    *generation = generation.wrapping_add(1);
    USB_CHANGE.1.notify_all();
}

pub fn current_usb_generation() -> u64 {
    *USB_CHANGE.0.lock()
}

/// Blocks with zero polling until `notify_usb_change()` is called, `should_stop()` becomes true,
/// or `max_wait` elapses. Returns the new generation counter.
pub fn wait_for_usb_change(
    last_gen: u64,
    should_stop: impl Fn() -> bool,
    max_wait: Option<Duration>,
) -> u64 {
    let deadline = max_wait.map(|d| Instant::now() + d);
    let mut generation = USB_CHANGE.0.lock();
    while *generation == last_gen && !should_stop() {
        if let Some(deadline) = deadline {
            if USB_CHANGE
                .1
                .wait_until(&mut generation, deadline)
                .timed_out()
            {
                break;
            }
        } else {
            USB_CHANGE.1.wait(&mut generation);
        }
    }
    *generation
}

#[derive(Clone, Copy)]
enum LaunchTarget {
    Vr,
    Desktop,
}

impl LaunchTarget {
    fn to_launcher_mode(self) -> LauncherMode {
        match self {
            Self::Vr => LauncherMode::LaunchingVr,
            Self::Desktop => LauncherMode::LaunchingDesktop,
        }
    }
}

enum LauncherCommand {
    Launch(LaunchTarget),
    StopVr,
    StopDesktop,
    StopAll,
}

#[derive(Clone, Copy)]
enum TransitionState {
    Idle,
    Switching {
        target: LaunchTarget,
        generation: u64,
        started: Instant,
    },
    Stopping {
        generation: u64,
    },
}

struct LauncherController {
    state: Mutex<TransitionState>,
    next_gen: std::sync::atomic::AtomicU64,
    tx: Mutex<Option<std::sync::mpsc::Sender<(u64, LauncherCommand)>>>,
}

impl LauncherController {
    fn new(tx: std::sync::mpsc::Sender<(u64, LauncherCommand)>) -> Self {
        Self {
            state: Mutex::new(TransitionState::Idle),
            next_gen: std::sync::atomic::AtomicU64::new(1),
            tx: Mutex::new(Some(tx)),
        }
    }

    fn enqueue(&self, cmd: LauncherCommand) {
        let generation = self.next_gen.fetch_add(1, Ordering::Relaxed);
        let next = match cmd {
            LauncherCommand::Launch(target) => TransitionState::Switching {
                target,
                generation,
                started: Instant::now(),
            },
            LauncherCommand::StopVr | LauncherCommand::StopDesktop | LauncherCommand::StopAll => {
                TransitionState::Stopping { generation }
            }
        };
        *self.state.lock() = next;
        if let Some(tx) = self.tx.lock().as_ref() {
            let _ = tx.send((generation, cmd));
        }
    }

    fn finish_generation(&self, finished_gen: u64) {
        let mut state = self.state.lock();
        let matches = match *state {
            TransitionState::Switching { generation, .. }
            | TransitionState::Stopping { generation } => generation == finished_gen,
            TransitionState::Idle => false,
        };
        if matches {
            *state = TransitionState::Idle;
        }
    }

    fn close(&self) {
        self.tx.lock().take();
    }
}

static ACTIVE_LAUNCHER: LazyLock<Mutex<Option<Arc<LauncherController>>>> =
    LazyLock::new(|| Mutex::new(None));

#[cfg(any(windows, target_os = "linux"))]
enum UsbWatcherState {
    Starting,
    Running(isize),
    Stopped,
}

pub struct RemoteLauncherHandle {
    shutdown: Arc<AtomicBool>,
    controller: Arc<LauncherController>,
    #[cfg(any(windows, target_os = "linux"))]
    usb_watcher: Arc<Mutex<UsbWatcherState>>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for RemoteLauncherHandle {
    fn drop(&mut self) {
        {
            let mut active = ACTIVE_LAUNCHER.lock();
            if active
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &self.controller))
            {
                *active = None;
            }
        }
        self.controller.close();
        self.shutdown.store(true, Ordering::Release);
        notify_usb_change();

        // Wake the blocking TCP accept and UDP recv_from threads immediately.
        let loopback = SocketAddr::from(([127, 0, 0, 1], LAUNCHER_PORT));
        let _ = TcpStream::connect_timeout(&loopback, Duration::from_millis(100));
        if let Ok(udp) = UdpSocket::bind("127.0.0.1:0") {
            let _ = udp.send_to(&[], loopback);
        }

        #[cfg(windows)]
        {
            use windows::Win32::{
                Foundation::{HWND, LPARAM, WPARAM},
                UI::WindowsAndMessaging::{PostMessageW, WM_QUIT},
            };
            let prev = std::mem::replace(&mut *self.usb_watcher.lock(), UsbWatcherState::Stopped);
            if let UsbWatcherState::Running(raw) = prev {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut std::ffi::c_void)),
                        WM_QUIT,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }

        #[cfg(target_os = "linux")]
        {
            let prev = std::mem::replace(&mut *self.usb_watcher.lock(), UsbWatcherState::Stopped);
            if let UsbWatcherState::Running(efd) = prev {
                let val: u64 = 1;
                unsafe {
                    let _ = libc::write(
                        efd as libc::c_int,
                        (&val as *const u64).cast::<libc::c_void>(),
                        std::mem::size_of::<u64>(),
                    );
                }
            }
        }

        for handle in self.threads.drain(..) {
            handle.join().ok();
        }
    }
}

fn pc_hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "PC".to_owned())
}

fn is_desktop_streamer_process(proc: &sysinfo::Process) -> bool {
    let expected = afs::exec_fname("balvr_desktop_streamer");
    let expected_os = OsStr::new(&expected);
    if proc.name() == expected_os {
        return true;
    }
    if proc.exe().and_then(|p| p.file_name()) == Some(expected_os) {
        return true;
    }
    // Linux /proc/<pid>/comm truncates process names to 15 bytes ("balvr_desktop_s").
    #[cfg(target_os = "linux")]
    if proc.name() == OsStr::new("balvr_desktop_s") {
        return true;
    }
    false
}

pub fn is_desktop_streamer_running() -> bool {
    steamvr_launcher::process_snapshot()
        .processes()
        .values()
        .any(is_desktop_streamer_process)
}

fn stop_desktop_streamer() {
    let snapshot = steamvr_launcher::process_snapshot();
    for proc in snapshot
        .processes()
        .values()
        .filter(|p| is_desktop_streamer_process(p))
    {
        info!("Remote launcher: stopping balvr_desktop_streamer");
        proc.kill();
    }
    for _ in 0..20 {
        if !is_desktop_streamer_running() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn current_mode(controller: &LauncherController) -> LauncherMode {
    let snapshot = steamvr_launcher::process_snapshot();
    let vr_running = snapshot
        .processes_by_name(OsStr::new(&afs::exec_fname("vrserver")))
        .next()
        .is_some();
    let desktop_running = snapshot
        .processes()
        .values()
        .any(is_desktop_streamer_process);

    let mut state = controller.state.lock();
    match *state {
        TransitionState::Stopping { .. } => return LauncherMode::Idle,
        TransitionState::Switching {
            target, started, ..
        } => {
            let target_running = match target {
                LaunchTarget::Vr => vr_running,
                LaunchTarget::Desktop => desktop_running,
            };
            if target_running {
                *state = TransitionState::Idle;
                return match target {
                    LaunchTarget::Vr => LauncherMode::Vr,
                    LaunchTarget::Desktop => LauncherMode::Desktop,
                };
            }
            if started.elapsed() < LAUNCH_GRACE {
                return target.to_launcher_mode();
            }
            *state = TransitionState::Idle;
        }
        TransitionState::Idle => {}
    }
    drop(state);

    if vr_running {
        LauncherMode::Vr
    } else if desktop_running {
        LauncherMode::Desktop
    } else {
        LauncherMode::Idle
    }
}

fn current_status(controller: &LauncherController) -> LauncherStatus {
    LauncherStatus {
        pc_name: pc_hostname(),
        mode: current_mode(controller),
    }
}

fn is_authorized(peer_ip: IpAddr, client_hostname: &str) -> bool {
    if peer_ip.is_loopback() {
        return true;
    }
    let session = data_sources::get_read_only_local_session();
    if session
        .client_list()
        .get(client_hostname)
        .is_some_and(|c| c.trusted)
    {
        return true;
    }
    if let balvr_common::settings_schema::Switch::Enabled(discovery) =
        &session.settings().connection.client_discovery
        && discovery.auto_trust_clients
    {
        return true;
    }
    false
}

fn run_command(layout: &afs::Layout, cmd: LauncherCommand) {
    match cmd {
        LauncherCommand::Launch(LaunchTarget::Vr) => {
            if is_desktop_streamer_running() {
                stop_desktop_streamer();
            }
            if !steamvr_launcher::is_steamvr_running() {
                info!("Remote launcher: starting SteamVR");
                steamvr_launcher::LAUNCHER.lock().launch_steamvr();
            }
        }
        LauncherCommand::Launch(LaunchTarget::Desktop) => {
            if steamvr_launcher::is_steamvr_running() {
                info!("Remote launcher: stopping SteamVR before launching Desktop mode");
                steamvr_launcher::maybe_kill_steamvr();
            }
            if !is_desktop_streamer_running() {
                info!("Remote launcher: starting Desktop streamer");
                desktop::launch(layout);
            }
        }
        LauncherCommand::StopVr => {
            if steamvr_launcher::is_steamvr_running() {
                info!("Tray: stopping SteamVR");
                steamvr_launcher::maybe_kill_steamvr();
            }
        }
        LauncherCommand::StopDesktop => {
            if is_desktop_streamer_running() {
                stop_desktop_streamer();
            }
        }
        LauncherCommand::StopAll => stop_all_sync(),
    }
}

pub fn launch_vr() {
    if let Some(controller) = ACTIVE_LAUNCHER.lock().clone() {
        controller.enqueue(LauncherCommand::Launch(LaunchTarget::Vr));
    } else {
        thread::spawn(|| {
            if is_desktop_streamer_running() {
                stop_desktop_streamer();
            }
            if !steamvr_launcher::is_steamvr_running() {
                info!("Remote launcher: starting SteamVR");
                steamvr_launcher::LAUNCHER.lock().launch_steamvr();
            }
        });
    }
}

pub fn stop_vr() {
    if let Some(controller) = ACTIVE_LAUNCHER.lock().clone() {
        controller.enqueue(LauncherCommand::StopVr);
    } else {
        thread::spawn(|| {
            if steamvr_launcher::is_steamvr_running() {
                info!("Tray: stopping SteamVR");
                steamvr_launcher::maybe_kill_steamvr();
            }
        });
    }
}

pub fn launch_desktop(layout: afs::Layout) {
    if let Some(controller) = ACTIVE_LAUNCHER.lock().clone() {
        controller.enqueue(LauncherCommand::Launch(LaunchTarget::Desktop));
    } else {
        thread::spawn(move || run_command(&layout, LauncherCommand::Launch(LaunchTarget::Desktop)));
    }
}

pub fn stop_desktop() {
    if let Some(controller) = ACTIVE_LAUNCHER.lock().clone() {
        controller.enqueue(LauncherCommand::StopDesktop);
    } else {
        thread::spawn(|| {
            if is_desktop_streamer_running() {
                stop_desktop_streamer();
            }
        });
    }
}

pub fn stop_all_sync() {
    if is_desktop_streamer_running() {
        stop_desktop_streamer();
    }
    if steamvr_launcher::is_steamvr_running() {
        info!("Background agent exiting: stopping SteamVR");
        steamvr_launcher::maybe_kill_steamvr();
    }
}

fn handle_tcp_client(mut stream: TcpStream, peer_ip: IpAddr, controller: &Arc<LauncherController>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }
    let Ok(req) = serde_json::from_str::<LauncherRequest>(line.trim()) else {
        return;
    };

    let response = match req {
        LauncherRequest::Status { client_hostname } => {
            if is_authorized(peer_ip, &client_hostname) {
                LauncherResponse::Status(current_status(controller))
            } else {
                LauncherResponse::Untrusted
            }
        }
        LauncherRequest::LaunchVr { client_hostname } => {
            if is_authorized(peer_ip, &client_hostname) {
                controller.enqueue(LauncherCommand::Launch(LaunchTarget::Vr));
                LauncherResponse::Accepted(LauncherStatus {
                    pc_name: pc_hostname(),
                    mode: LauncherMode::LaunchingVr,
                })
            } else {
                LauncherResponse::Untrusted
            }
        }
        LauncherRequest::LaunchDesktop { client_hostname } => {
            if is_authorized(peer_ip, &client_hostname) {
                controller.enqueue(LauncherCommand::Launch(LaunchTarget::Desktop));
                LauncherResponse::Accepted(LauncherStatus {
                    pc_name: pc_hostname(),
                    mode: LauncherMode::LaunchingDesktop,
                })
            } else {
                LauncherResponse::Untrusted
            }
        }
        LauncherRequest::StopAll { client_hostname } => {
            if is_authorized(peer_ip, &client_hostname) {
                controller.enqueue(LauncherCommand::StopAll);
                LauncherResponse::Accepted(LauncherStatus {
                    pc_name: pc_hostname(),
                    mode: LauncherMode::Idle,
                })
            } else {
                LauncherResponse::Untrusted
            }
        }
    };

    if let Ok(mut encoded) = serde_json::to_string(&response) {
        encoded.push('\n');
        let _ = stream.write_all(encoded.as_bytes());
    }
}

#[cfg(windows)]
fn spawn_usb_device_watcher(watcher: Arc<Mutex<UsbWatcherState>>) -> JoinHandle<()> {
    thread::spawn(move || {
        use std::os::windows::ffi::OsStrExt;
        use windows::{
            Win32::{
                Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
                UI::WindowsAndMessaging::{
                    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
                    MSG, RegisterClassW, TranslateMessage, WM_DEVICECHANGE, WNDCLASSW,
                },
            },
            core::PCWSTR,
        };

        unsafe extern "system" fn wnd_proc(
            hwnd: HWND,
            msg: u32,
            wparam: WPARAM,
            lparam: LPARAM,
        ) -> LRESULT {
            if msg == WM_DEVICECHANGE {
                notify_usb_change();
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        let class_name: Vec<u16> = OsStr::new("BALVRUsbWatcherClass")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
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

        let Ok(hwnd) = (unsafe {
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
        }) else {
            return;
        };

        {
            let mut state = watcher.lock();
            if matches!(*state, UsbWatcherState::Stopped) {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return;
            }
            *state = UsbWatcherState::Running(hwnd.0 as isize);
        }

        unsafe {
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = DestroyWindow(hwnd);
        }
    })
}

#[cfg(target_os = "linux")]
fn spawn_usb_device_watcher(watcher: Arc<Mutex<UsbWatcherState>>) -> JoinHandle<()> {
    thread::spawn(move || {
        let nl_fd = unsafe {
            libc::socket(
                libc::AF_NETLINK,
                libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
                libc::NETLINK_KOBJECT_UEVENT,
            )
        };
        if nl_fd < 0 {
            warn!(
                "Linux USB hotplug watcher: failed to open netlink socket: {}",
                std::io::Error::last_os_error()
            );
            return;
        }

        let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
        addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
        addr.nl_pid = 0;
        addr.nl_groups = 1; // Kernel uevents multicast group.
        let bind_rc = unsafe {
            libc::bind(
                nl_fd,
                (&addr as *const libc::sockaddr_nl).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
            )
        };
        if bind_rc < 0 {
            warn!(
                "Linux USB hotplug watcher: failed to bind netlink socket: {}",
                std::io::Error::last_os_error()
            );
            unsafe { libc::close(nl_fd) };
            return;
        }

        let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if efd < 0 {
            unsafe { libc::close(nl_fd) };
            return;
        }

        {
            let mut state = watcher.lock();
            if matches!(*state, UsbWatcherState::Stopped) {
                unsafe {
                    libc::close(efd);
                    libc::close(nl_fd);
                }
                return;
            }
            *state = UsbWatcherState::Running(efd as isize);
        }

        let mut buf = [0u8; 4096];
        let mut pfds = [
            libc::pollfd {
                fd: nl_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: efd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];

        loop {
            pfds[0].revents = 0;
            pfds[1].revents = 0;
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if (pfds[1].revents & libc::POLLIN) != 0 {
                break;
            }
            if (pfds[0].revents & libc::POLLIN) != 0 {
                let n = unsafe {
                    libc::recv(
                        nl_fd,
                        buf.as_mut_ptr().cast::<libc::c_void>(),
                        buf.len(),
                        libc::MSG_DONTWAIT,
                    )
                };
                if n > 0 {
                    let mut is_usb = false;
                    let mut is_hotplug_action = false;
                    for field in buf[..n as usize].split(|&b| b == 0) {
                        if field == b"SUBSYSTEM=usb" {
                            is_usb = true;
                        } else if field == b"ACTION=add"
                            || field == b"ACTION=remove"
                            || field == b"ACTION=bind"
                            || field == b"ACTION=unbind"
                        {
                            is_hotplug_action = true;
                        }
                    }
                    if is_usb && is_hotplug_action {
                        notify_usb_change();
                    }
                }
            }
        }

        {
            let mut state = watcher.lock();
            *state = UsbWatcherState::Stopped;
        }
        unsafe {
            libc::close(efd);
            libc::close(nl_fd);
        }
    })
}

pub fn start(layout: afs::Layout, watch_usb_events: bool) -> RemoteLauncherHandle {
    let shutdown = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<(u64, LauncherCommand)>();
    let controller = Arc::new(LauncherController::new(cmd_tx));
    *ACTIVE_LAUNCHER.lock() = Some(Arc::clone(&controller));
    #[cfg(any(windows, target_os = "linux"))]
    let usb_watcher = Arc::new(Mutex::new(UsbWatcherState::Starting));
    let mut threads = Vec::with_capacity(5);

    // 0. Serialized transition worker so concurrent launch/stop requests never race or clobber.
    threads.push(thread::spawn({
        let controller = Arc::clone(&controller);
        let worker_layout = layout.clone();
        move || {
            while let Ok((cmd_gen, cmd)) = cmd_rx.recv() {
                run_command(&worker_layout, cmd);
                controller.finish_generation(cmd_gen);
            }
        }
    }));

    #[cfg(any(windows, target_os = "linux"))]
    if watch_usb_events {
        threads.push(spawn_usb_device_watcher(Arc::clone(&usb_watcher)));
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    let _ = watch_usb_events;

    // 1. Blocking TCP control listener (`0.0.0.0:9945`) — zero idle wakeups.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        let controller = Arc::clone(&controller);
        move || {
            let listener = match TcpListener::bind(("0.0.0.0", LAUNCHER_PORT)) {
                Ok(l) => l,
                Err(e) => {
                    warn!("Remote launcher TCP bind failed on port {LAUNCHER_PORT}: {e}");
                    return;
                }
            };
            info!("Remote launcher listening on TCP/UDP port {LAUNCHER_PORT}");
            while !shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, addr)) => {
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        handle_tcp_client(stream, addr.ip(), &controller);
                    }
                    Err(e) => {
                        if shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        warn!("Remote launcher TCP accept error: {e}");
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }
    }));

    // 2. Blocking UDP responder (`0.0.0.0:9945`) — zero idle wakeups.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        let controller = Arc::clone(&controller);
        move || {
            let socket = match UdpSocket::bind(("0.0.0.0", LAUNCHER_PORT)) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Remote launcher UDP bind failed on port {LAUNCHER_PORT}: {e}");
                    return;
                }
            };
            let mut buf = [0u8; 1024];
            while !shutdown.load(Ordering::Acquire) {
                let Ok((len, peer)) = socket.recv_from(&mut buf) else {
                    if shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    continue;
                };
                if shutdown.load(Ordering::Acquire) || len == 0 {
                    continue;
                }
                let Ok(text) = std::str::from_utf8(&buf[..len]) else {
                    continue;
                };
                if let Ok(LauncherRequest::Status { client_hostname }) =
                    serde_json::from_str::<LauncherRequest>(text.trim())
                    && is_authorized(peer.ip(), &client_hostname)
                {
                    let resp = LauncherResponse::Status(current_status(&controller));
                    if let Ok(bytes) = serde_json::to_vec(&resp) {
                        let _ = socket.send_to(&bytes, peer);
                    }
                }
            }
        }
    }));

    // 3. Event-driven `adb reverse tcp:9945 tcp:9945` watcher so plugged-in USB headsets can
    //    reach `127.0.0.1:9945` with zero periodic `adb.exe` spawns while idle.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        move || {
            enum ReverseWatcherState {
                Idle,
                Active { serial: String },
                PostHotplugRecheck,
            }

            let mut state = ReverseWatcherState::Idle;
            let mut last_gen = current_usb_generation();

            while !shutdown.load(Ordering::Acquire) {
                let last_serial = match &state {
                    ReverseWatcherState::Active { serial } => Some(serial.as_str()),
                    ReverseWatcherState::Idle | ReverseWatcherState::PostHotplugRecheck => None,
                };
                let status =
                    WiredConnection::ensure_reverse_port(&layout, LAUNCHER_PORT, last_serial);

                let max_wait = match status {
                    Ok(ReversePortStatus::Active(serial)) => {
                        state = ReverseWatcherState::Active { serial };
                        if cfg!(windows) {
                            None
                        } else {
                            Some(Duration::from_secs(5))
                        }
                    }
                    Ok(ReversePortStatus::Pending) => {
                        state = ReverseWatcherState::Idle;
                        Some(Duration::from_secs(3))
                    }
                    Ok(ReversePortStatus::NoDevice) | Err(_) => {
                        let was_hotplug = matches!(state, ReverseWatcherState::PostHotplugRecheck);
                        state = ReverseWatcherState::Idle;
                        if was_hotplug {
                            // One delayed recheck after a USB plug-in event in case Android's
                            // `adbd` interface took ~1s to enumerate after `WM_DEVICECHANGE`.
                            Some(Duration::from_millis(1500))
                        } else if cfg!(windows) {
                            None
                        } else {
                            Some(Duration::from_secs(5))
                        }
                    }
                };

                let next_gen =
                    wait_for_usb_change(last_gen, || shutdown.load(Ordering::Acquire), max_wait);
                if next_gen != last_gen {
                    state = ReverseWatcherState::PostHotplugRecheck;
                    // Coalesce bursty `WM_DEVICECHANGE` notifications on plug/unplug.
                    thread::sleep(Duration::from_millis(400));
                    last_gen = current_usb_generation();
                }
            }
        }
    }));

    RemoteLauncherHandle {
        shutdown,
        controller,
        #[cfg(any(windows, target_os = "linux"))]
        usb_watcher,
        threads,
    }
}

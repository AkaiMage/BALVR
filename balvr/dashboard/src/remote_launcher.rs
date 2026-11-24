//! Lightweight remote launcher agent allowing a headset in the lobby to start VR (SteamVR) or
//! Desktop mode on the PC without opening the dashboard UI.
//!
//! Runs in both `--background` (system tray) mode and normal dashboard GUI mode:
//! - TCP `0.0.0.0:9945` for `Status`, `LaunchVr`, and `LaunchDesktop` (also reachable from USB
//!   headsets via `adb reverse tcp:9945 tcp:9945` on `127.0.0.1:9945`).
//! - UDP `0.0.0.0:9945` for LAN discovery probes from trusted Wi-Fi headsets.

use crate::{data_sources, desktop, steamvr_launcher};
use balvr_adb::WiredConnection;
use balvr_common::{error, info, parking_lot::Mutex, warn};
use balvr_filesystem as afs;
use balvr_packets::{
    LAUNCHER_PORT, LauncherMode, LauncherRequest, LauncherResponse, LauncherStatus,
};
use std::{
    ffi::OsStr,
    io::{BufRead, BufReader, Write},
    net::{IpAddr, TcpListener, TcpStream, UdpSocket},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const LAUNCH_GRACE: Duration = Duration::from_secs(12);

struct LaunchState {
    launching: Option<(LauncherMode, Instant)>,
}

pub struct RemoteLauncherHandle {
    shutdown: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Drop for RemoteLauncherHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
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

pub fn is_desktop_streamer_running() -> bool {
    steamvr_launcher::process_snapshot()
        .processes_by_name(OsStr::new(&afs::exec_fname("balvr_desktop_streamer")))
        .count()
        != 0
}

fn stop_desktop_streamer() {
    let snapshot = steamvr_launcher::process_snapshot();
    for proc in snapshot.processes_by_name(OsStr::new(&afs::exec_fname("balvr_desktop_streamer"))) {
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

fn current_mode(launch_state: &Mutex<LaunchState>) -> LauncherMode {
    if steamvr_launcher::is_steamvr_running() {
        return LauncherMode::Vr;
    }
    if is_desktop_streamer_running() {
        return LauncherMode::Desktop;
    }
    let mut state = launch_state.lock();
    if let Some((mode, started)) = state.launching {
        if started.elapsed() < LAUNCH_GRACE {
            return mode;
        }
        state.launching = None;
    }
    LauncherMode::Idle
}

fn current_status(launch_state: &Mutex<LaunchState>) -> LauncherStatus {
    LauncherStatus {
        pc_name: pc_hostname(),
        mode: current_mode(launch_state),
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

pub fn launch_vr() {
    trigger_launch_vr(None);
}

pub fn stop_vr() {
    thread::spawn(|| {
        if steamvr_launcher::is_steamvr_running() {
            info!("Tray: stopping SteamVR");
            steamvr_launcher::maybe_kill_steamvr();
        }
    });
}

pub fn launch_desktop(layout: afs::Layout) {
    trigger_launch_desktop(layout, None);
}

pub fn stop_desktop() {
    thread::spawn(|| {
        if is_desktop_streamer_running() {
            stop_desktop_streamer();
        }
    });
}

fn trigger_launch_vr(launch_state: Option<&Arc<Mutex<LaunchState>>>) {
    if let Some(state) = launch_state {
        state.lock().launching = Some((LauncherMode::LaunchingVr, Instant::now()));
    }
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

fn trigger_launch_desktop(layout: afs::Layout, launch_state: Option<&Arc<Mutex<LaunchState>>>) {
    if let Some(state) = launch_state {
        state.lock().launching = Some((LauncherMode::LaunchingDesktop, Instant::now()));
    }
    thread::spawn(move || {
        if steamvr_launcher::is_steamvr_running() {
            info!("Remote launcher: stopping SteamVR before launching Desktop mode");
            steamvr_launcher::maybe_kill_steamvr();
        }
        if !is_desktop_streamer_running() {
            info!("Remote launcher: starting Desktop streamer");
            desktop::launch(&layout);
        }
    });
}

fn handle_tcp_client(
    mut stream: TcpStream,
    peer_ip: IpAddr,
    layout: &afs::Layout,
    launch_state: &Arc<Mutex<LaunchState>>,
) {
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
                LauncherResponse::Status(current_status(launch_state))
            } else {
                LauncherResponse::Untrusted
            }
        }
        LauncherRequest::LaunchVr { client_hostname } => {
            if is_authorized(peer_ip, &client_hostname) {
                trigger_launch_vr(Some(launch_state));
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
                trigger_launch_desktop(layout.clone(), Some(launch_state));
                LauncherResponse::Accepted(LauncherStatus {
                    pc_name: pc_hostname(),
                    mode: LauncherMode::LaunchingDesktop,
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

pub fn start(layout: afs::Layout) -> RemoteLauncherHandle {
    let shutdown = Arc::new(AtomicBool::new(false));
    let launch_state = Arc::new(Mutex::new(LaunchState { launching: None }));
    let mut threads = Vec::with_capacity(3);

    // 1. TCP control listener (`0.0.0.0:9945`) for USB (`adb reverse`) and Wi-Fi launch commands.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        let launch_state = Arc::clone(&launch_state);
        let layout = layout.clone();
        move || {
            let listener = match TcpListener::bind(("0.0.0.0", LAUNCHER_PORT)) {
                Ok(l) => l,
                Err(e) => {
                    warn!("Remote launcher TCP bind failed on port {LAUNCHER_PORT}: {e}");
                    return;
                }
            };
            if let Err(e) = listener.set_nonblocking(true) {
                error!("Remote launcher TCP set_nonblocking failed: {e}");
                return;
            }
            info!("Remote launcher listening on TCP/UDP port {LAUNCHER_PORT}");
            while !shutdown.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, addr)) => {
                        handle_tcp_client(stream, addr.ip(), &layout, &launch_state);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        warn!("Remote launcher TCP accept error: {e}");
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        }
    }));

    // 2. UDP responder (`0.0.0.0:9945`) for LAN discovery probes from trusted Wi-Fi headsets.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        let launch_state = Arc::clone(&launch_state);
        move || {
            let socket = match UdpSocket::bind(("0.0.0.0", LAUNCHER_PORT)) {
                Ok(s) => s,
                Err(e) => {
                    warn!("Remote launcher UDP bind failed on port {LAUNCHER_PORT}: {e}");
                    return;
                }
            };
            let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
            let mut buf = [0u8; 1024];
            while !shutdown.load(Ordering::Acquire) {
                let Ok((len, peer)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let Ok(text) = std::str::from_utf8(&buf[..len]) else {
                    continue;
                };
                if let Ok(LauncherRequest::Status { client_hostname }) =
                    serde_json::from_str::<LauncherRequest>(text.trim())
                    && is_authorized(peer.ip(), &client_hostname)
                {
                    let resp = LauncherResponse::Status(current_status(&launch_state));
                    if let Ok(bytes) = serde_json::to_vec(&resp) {
                        let _ = socket.send_to(&bytes, peer);
                    }
                }
            }
        }
    }));

    // 3. Periodic `adb reverse tcp:9945 tcp:9945` watcher so plugged-in USB headsets can reach
    //    `127.0.0.1:9945` even when neither SteamVR nor the Desktop streamer is running.
    threads.push(thread::spawn({
        let shutdown = Arc::clone(&shutdown);
        move || {
            let mut next_poll = Instant::now();
            while !shutdown.load(Ordering::Acquire) {
                if Instant::now() >= next_poll {
                    let _ = WiredConnection::ensure_reverse_port(&layout, LAUNCHER_PORT);
                    next_poll = Instant::now() + Duration::from_millis(2500);
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    }));

    RemoteLauncherHandle { shutdown, threads }
}

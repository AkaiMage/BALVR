use balvr_common::{
    BALVR_VERSION, LogEntry, debug, error, info,
    parking_lot::{Condvar, Mutex},
    semver::{Version, VersionReq},
    warn,
};
use balvr_events::{Event, EventType};
use balvr_packets::{ClientConnectionsAction, FirewallRulesAction, PathValuePair};
use balvr_server_io::ServerSessionManager;
use balvr_session::SessionConfig;
use serde::{Deserialize, Serialize};
use std::{
    io::ErrorKind,
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{
    client::IntoClientRequest,
    http::{HeaderValue, Uri},
};

#[derive(Serialize, Deserialize, Debug)]
pub enum ServerRequest {
    Log(LogEntry),
    GetSession,
    UpdateSession(Box<SessionConfig>),
    SetSessionValues(Vec<PathValuePair>),
    UpdateClientList {
        hostname: String,
        action: ClientConnectionsAction,
    },
    InsertIdr,
    StartRecording,
    StopRecording,
    AddFirewallRules,
    RemoveFirewallRules,
    GetDriverList,
    RegisterBalvrDriver,
    UnregisterDriver(PathBuf),
    RestartSteamvr,
    ShutdownSteamvr,
    /// Plays a video file as a new desktop source; only the desktop streamer accepts it.
    OpenVideo(PathBuf),
}

/// Called from the data source threads whenever a new event is queued, so the UI can drain them.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

const LOCAL_REQUEST_TIMEOUT: Duration = Duration::from_millis(200);
const REMOTE_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
/// Local USB preparation, deliberately separate from the streamer's connection/stream state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WiredPreparationStatus {
    Checking,
    Disabled,
    StreamerOwned,
    Unplugged,
    AuthorizationNeeded,
    Preparing(String),
    Ready,
    Failed(String),
}

fn set_wired_preparation(
    status: &Mutex<WiredPreparationStatus>,
    next: WiredPreparationStatus,
    waker: &Waker,
) {
    let mut current = status.lock();
    if *current != next {
        *current = next;
        drop(current);
        waker();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamerKind {
    SteamVr,
    Desktop,
}

/// Explicit connection and session-ownership state shared across dashboard threads.
enum StreamerState {
    /// Haven't checked for an already-running streamer yet; do not touch USB yet.
    Probing { local: Box<ServerSessionManager> },
    /// No streamer responded; dashboard owns `session.json` and USB preparation.
    Disconnected { local: Box<ServerSessionManager> },
    /// A version-incompatible streamer responded; it still owns USB transport.
    VersionMismatch { local: Box<ServerSessionManager> },
    /// A version-matched streamer is connected; requests go over HTTP.
    Connected { kind: StreamerKind },
}

impl StreamerState {
    fn local_mut(&mut self) -> Option<&mut ServerSessionManager> {
        match self {
            Self::Probing { local }
            | Self::Disconnected { local }
            | Self::VersionMismatch { local } => Some(local),
            Self::Connected { .. } => None,
        }
    }

    fn connected_kind(&self) -> Option<StreamerKind> {
        match self {
            Self::Connected { kind } => Some(*kind),
            Self::Probing { .. } | Self::Disconnected { .. } | Self::VersionMismatch { .. } => None,
        }
    }

    fn is_connected(&self) -> bool {
        self.connected_kind().is_some()
    }

    fn take_local_or_reload(&mut self) -> Box<ServerSessionManager> {
        let placeholder = Self::Connected {
            kind: StreamerKind::SteamVr,
        };
        match std::mem::replace(self, placeholder) {
            Self::Probing { local }
            | Self::Disconnected { local }
            | Self::VersionMismatch { local } => local,
            Self::Connected { .. } => Box::new(get_local_session_source()),
        }
    }
}

fn get_local_session_source() -> ServerSessionManager {
    let session_file_path = crate::get_filesystem_layout().session();
    ServerSessionManager::new(Some(session_file_path))
}

pub fn clean_session() {
    let mut session_manager = get_local_session_source();

    session_manager.clean_client_list();

    if session_manager.session().server_version != *BALVR_VERSION {
        let mut session_ref = session_manager.session_mut();
        session_ref.server_version = BALVR_VERSION.clone();
        session_ref.client_connections = balvr_session::default_client_connections();
        session_ref.session_settings.extra.open_setup_wizard = true;
        session_ref
            .session_settings
            .extra
            .new_version_popup
            .content
            .hide_while_version = BALVR_VERSION.to_string();
    }
}

// Disallows all methods for mutating (and overwriting to disk) the session
pub fn get_read_only_local_session() -> Arc<ServerSessionManager> {
    Arc::new(ServerSessionManager::read_only(
        &crate::get_filesystem_layout().session(),
    ))
}

fn report_event_local(waker: &Waker, sender: &mpsc::Sender<PolledEvent>, event_type: EventType) {
    sender
        .send(PolledEvent {
            inner: Event {
                timestamp: "".into(),
                event_type,
            },
            from_dashboard: false,
        })
        .ok();
    waker();
}

fn report_session_local(
    waker: &Waker,
    sender: &mpsc::Sender<PolledEvent>,
    session_manager: &ServerSessionManager,
) {
    report_event_local(
        waker,
        sender,
        EventType::Session(Box::new(session_manager.session().clone())),
    )
}

fn file_label(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Asks the running streamer to play `path` and reports the outcome as a notification.
fn post_open_video(rq: &ureq::Agent, base_uri: &str, path: &Path) {
    let name = file_label(path);
    // Opening a video may take the streamer longer than the local timeout used for the other
    // requests, and a timeout here would be misreported as the streamer being down.
    let result = rq
        .post(format!("{base_uri}/api/desktop/open-video"))
        .header("X-BALVR", "true")
        .config()
        .timeout_global(Some(REMOTE_REQUEST_TIMEOUT))
        .build()
        .send_json(path);
    match result {
        Ok(_) => info!("Playing {name} on the desktop streamer"),
        Err(ureq::Error::StatusCode(400)) => warn!("Can't open {name}: not a file"),
        Err(ureq::Error::StatusCode(409)) => {
            warn!(
                "Can't open {name}: the running streamer is not the desktop streamer. Start the \
                 desktop streamer first."
            )
        }
        Err(ureq::Error::StatusCode(code)) => {
            error!("Can't open {name}: the streamer answered HTTP {code}")
        }
        Err(err) => error!("Can't open {name}: the streamer is not reachable ({err})"),
    }
}

pub struct PolledEvent {
    pub inner: Event,
    pub from_dashboard: bool,
}

enum CoordinatorState {
    Running(StreamerState),
    Stopping,
}

struct StreamerCoordinator {
    state: Mutex<CoordinatorState>,
    cv: Condvar,
    stopped: std::sync::atomic::AtomicBool,
}

impl StreamerCoordinator {
    fn new(initial: StreamerState) -> Self {
        Self {
            state: Mutex::new(CoordinatorState::Running(initial)),
            cv: Condvar::new(),
            stopped: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(std::sync::atomic::Ordering::Acquire)
    }

    fn signal_stop(&self) {
        self.stopped
            .store(true, std::sync::atomic::Ordering::Release);
        *self.state.lock() = CoordinatorState::Stopping;
        self.cv.notify_all();
    }

    fn with_running<R>(&self, f: impl FnOnce(&StreamerState) -> R) -> Option<R> {
        let guard = self.state.lock();
        match &*guard {
            CoordinatorState::Running(s) => Some(f(s)),
            CoordinatorState::Stopping => None,
        }
    }

    fn with_running_mut<R>(&self, f: impl FnOnce(&mut StreamerState) -> R) -> Option<R> {
        let mut guard = self.state.lock();
        match &mut *guard {
            CoordinatorState::Running(s) => Some(f(s)),
            CoordinatorState::Stopping => None,
        }
    }

    fn is_connected(&self) -> bool {
        self.with_running(StreamerState::is_connected)
            .unwrap_or(false)
    }

    fn connected_kind(&self) -> Option<StreamerKind> {
        self.with_running(StreamerState::connected_kind).flatten()
    }

    fn notify_state_change(&self) {
        self.cv.notify_all();
    }

    /// Waits until `deadline` or until shutdown is signaled. Returns `true` if shutting down.
    fn wait_until(&self, deadline: Instant) -> bool {
        let mut guard = self.state.lock();
        while !matches!(*guard, CoordinatorState::Stopping) {
            if self.cv.wait_until(&mut guard, deadline).timed_out() {
                return matches!(*guard, CoordinatorState::Stopping);
            }
        }
        true
    }

    /// Atomically waits until the streamer is connected or shutdown is signaled.
    /// Returns `true` if shutting down, `false` once connected.
    fn wait_until_connected_or_stop(&self) -> bool {
        let mut guard = self.state.lock();
        loop {
            match &*guard {
                CoordinatorState::Stopping => return true,
                CoordinatorState::Running(s) if s.is_connected() => return false,
                CoordinatorState::Running(_) => self.cv.wait(&mut guard),
            }
        }
    }
}

struct ActiveWorkers {
    requests_sender: mpsc::Sender<ServerRequest>,
    version_check_thread: JoinHandle<Option<()>>,
    requests_thread: JoinHandle<()>,
    events_thread: JoinHandle<()>,
    ping_thread: JoinHandle<()>,
    wired_thread: JoinHandle<()>,
}

pub struct DataSources {
    coordinator: Arc<StreamerCoordinator>,
    events_receiver: mpsc::Receiver<PolledEvent>,
    wired_preparation: Arc<Mutex<WiredPreparationStatus>>,
    workers: Option<ActiveWorkers>,
}

impl DataSources {
    pub fn new(
        waker: Waker,
        events_sender: mpsc::Sender<PolledEvent>,
        events_receiver: mpsc::Receiver<PolledEvent>,
    ) -> Self {
        let filesystem_layout = crate::get_filesystem_layout();

        let (requests_sender, requests_receiver) = mpsc::channel();

        let session_manager = get_local_session_source();
        let port = session_manager.settings().connection.web_server_port;
        // Start in `Probing` so `wired_thread` does not touch adb before checking for an
        // already-running streamer (version-incompatible streamers also own their USB transport).
        let coordinator = Arc::new(StreamerCoordinator::new(StreamerState::Probing {
            local: Box::new(session_manager),
        }));
        let wired_preparation = Arc::new(Mutex::new(WiredPreparationStatus::Checking));
        let wired_thread = thread::spawn({
            let coordinator = Arc::clone(&coordinator);
            let status = Arc::clone(&wired_preparation);
            let waker = Arc::clone(&waker);
            let layout = filesystem_layout.clone();
            move || {
                use balvr_adb::{WiredConnection, WiredConnectionStatus, WiredOwnership};
                enum WiredWaitPhase {
                    Ready,
                    PostHotplug,
                    BackoffUntil(Instant),
                }
                struct WiredPrepState {
                    connection: Option<WiredConnection>,
                    phase: WiredWaitPhase,
                }
                impl WiredPrepState {
                    fn reset(&mut self) {
                        self.connection = None;
                        self.phase = WiredWaitPhase::Ready;
                    }
                    fn on_usb_change(&mut self) {
                        // A USB hotplug cancels any active error backoff so replugging recovers immediately.
                        self.phase = WiredWaitPhase::PostHotplug;
                    }
                }
                let mut prep = WiredPrepState {
                    connection: None,
                    phase: WiredWaitPhase::Ready,
                };
                let mut last_gen = crate::remote_launcher::current_usb_generation();
                while !coordinator.is_stopped() {
                    let publish = |next| set_wired_preparation(&status, next, &waker);
                    enum WiredAction {
                        Checking,
                        StreamerOwned,
                        Disabled,
                        Prepare(balvr_session::ConnectionConfig),
                    }
                    let Some(action) = coordinator.with_running(|state| match state {
                        StreamerState::Probing { .. } => WiredAction::Checking,
                        StreamerState::VersionMismatch { .. } | StreamerState::Connected { .. } => {
                            WiredAction::StreamerOwned
                        }
                        StreamerState::Disconnected { local } => {
                            if local
                                .session()
                                .client_connections
                                .contains_key(balvr_sockets::WIRED_CLIENT_HOSTNAME)
                            {
                                WiredAction::Prepare(local.settings().connection.clone())
                            } else {
                                WiredAction::Disabled
                            }
                        }
                    }) else {
                        return;
                    };
                    // The HTTP state is only a courtesy for older streamers. The OS lock is the
                    // authority: a new streamer acquires it before creating any runtime/thread.
                    let max_wait = match action {
                        WiredAction::Checking => {
                            publish(WiredPreparationStatus::Checking);
                            None
                        }
                        WiredAction::StreamerOwned => {
                            prep.reset();
                            publish(WiredPreparationStatus::StreamerOwned);
                            None
                        }
                        WiredAction::Disabled => {
                            prep.reset();
                            publish(WiredPreparationStatus::Disabled);
                            None
                        }
                        WiredAction::Prepare(settings) => {
                            match WiredOwnership::try_dashboard() {
                                Ok(None) => {
                                    prep.reset();
                                    publish(WiredPreparationStatus::StreamerOwned);
                                    Some(Duration::from_secs(2))
                                }
                                Err(error) => {
                                    prep.reset();
                                    publish(WiredPreparationStatus::Failed(format!("{error:#}")));
                                    Some(Duration::from_secs(5))
                                }
                                Ok(Some(_ownership)) => match prep.phase {
                                    WiredWaitPhase::BackoffUntil(deadline)
                                        if Instant::now() < deadline =>
                                    {
                                        Some(deadline.saturating_duration_since(Instant::now()))
                                    }
                                    WiredWaitPhase::Ready
                                    | WiredWaitPhase::PostHotplug
                                    | WiredWaitPhase::BackoffUntil(_) => {
                                        let post_hotplug =
                                            matches!(prep.phase, WiredWaitPhase::PostHotplug);
                                        let result = (|| {
                                            if prep.connection.is_none() {
                                                publish(WiredPreparationStatus::Checking);
                                                prep.connection = Some(WiredConnection::new(
                                                    &layout,
                                                    |done, total| {
                                                        let phase = total.map_or_else(
                                                            || "Downloading USB tools".to_owned(),
                                                            |total| {
                                                                format!(
                                                                    "Downloading USB tools: {}%",
                                                                    done * 100 / total.max(1)
                                                                )
                                                            },
                                                        );
                                                        publish(WiredPreparationStatus::Preparing(
                                                            phase,
                                                        ));
                                                    },
                                                )?);
                                            }
                                            prep.connection.as_ref().unwrap().prepare(
                                                &settings.wired_client_type,
                                                settings
                                                    .wired_client_autolaunch
                                                    .as_option()
                                                    .cloned(),
                                                |phase| {
                                                    publish(WiredPreparationStatus::Preparing(
                                                        phase.to_owned(),
                                                    ))
                                                },
                                            )
                                        })();
                                        let (next, wait) = match result {
                                            Ok(WiredConnectionStatus::Ready) => {
                                                prep.phase = WiredWaitPhase::Ready;
                                                (
                                                    WiredPreparationStatus::Ready,
                                                    if cfg!(windows) {
                                                        None
                                                    } else {
                                                        Some(Duration::from_secs(3))
                                                    },
                                                )
                                            }
                                            Ok(WiredConnectionStatus::NoDevice) => {
                                                prep.phase = WiredWaitPhase::Ready;
                                                let wait = if post_hotplug {
                                                    Some(Duration::from_millis(1500))
                                                } else if cfg!(windows) {
                                                    None
                                                } else {
                                                    Some(Duration::from_secs(3))
                                                };
                                                (WiredPreparationStatus::Unplugged, wait)
                                            }
                                            Ok(WiredConnectionStatus::AuthorizationNeeded) => {
                                                prep.phase = WiredWaitPhase::Ready;
                                                (
                                                    WiredPreparationStatus::AuthorizationNeeded,
                                                    Some(Duration::from_secs(2)),
                                                )
                                            }
                                            Ok(WiredConnectionStatus::NotReady(reason)) => {
                                                prep.phase = WiredWaitPhase::Ready;
                                                (
                                                    WiredPreparationStatus::Preparing(reason),
                                                    Some(Duration::from_secs(2)),
                                                )
                                            }
                                            Err(error) => {
                                                // Slow failures (install, permissions) must not spin or
                                                // flicker every frame. Reconnect remains safe on retry.
                                                prep.phase = WiredWaitPhase::BackoffUntil(
                                                    Instant::now() + Duration::from_secs(10),
                                                );
                                                (
                                                    WiredPreparationStatus::Failed(format!(
                                                        "{error:#}"
                                                    )),
                                                    Some(Duration::from_secs(10)),
                                                )
                                            }
                                        };
                                        publish(next);
                                        wait
                                    }
                                },
                            }
                        }
                    };
                    // Sleep until USB change, state change, shutdown, or retry deadline.
                    let next_gen = crate::remote_launcher::wait_for_usb_change(
                        last_gen,
                        || coordinator.is_stopped(),
                        max_wait,
                    );
                    if coordinator.is_stopped() {
                        return;
                    }
                    if next_gen != last_gen {
                        prep.on_usb_change();
                        // Coalesce bursty `WM_DEVICECHANGE` notifications on plug/unplug.
                        thread::sleep(Duration::from_millis(400));
                        last_gen = crate::remote_launcher::current_usb_generation();
                    }
                }
            }
        });

        let version_check_thread = thread::spawn({
            let waker = Arc::clone(&waker);
            let coordinator = Arc::clone(&coordinator);
            let events_sender = events_sender.clone();
            move || {
                let version_requirement = coordinator
                    .with_running_mut(|state_lock| {
                        // Best-effort: the check will succeed only when the server is not already running,
                        // no retries
                        let session_manager_lock = state_lock.local_mut()?;

                        let version = &session_manager_lock
                            .settings()
                            .extra
                            .new_version_popup
                            .as_option()?
                            .hide_while_version;

                        // The text is user-editable; an invalid requirement just skips the check.
                        VersionReq::parse(&format!(">{version}")).ok()
                    })
                    .flatten()?;

                let request_agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(REMOTE_REQUEST_TIMEOUT))
                    .build()
                    .into();
                if let Ok(response) = request_agent
                    .get("https://api.github.com/repos/AkaiMage/BALVR/releases/latest")
                    .call()
                {
                    let version_data =
                        response.into_body().read_json::<serde_json::Value>().ok()?;

                    let version_str = version_data
                        .get("tag_name")
                        .and_then(|v| Some(v.as_str()?.trim_start_matches("v")))?;

                    let version = version_str.parse::<Version>().ok();

                    if version
                        .map(|v| version_requirement.matches(&v))
                        .unwrap_or(false)
                    {
                        let message = version_data
                            .get("body")
                            .and_then(|v| v.as_str())
                            .unwrap_or("Error parsing release body");

                        report_event_local(
                            &waker,
                            &events_sender,
                            EventType::NewVersionFound {
                                version: version_str.to_string(),
                                message: message.to_string(),
                            },
                        );
                    }
                }

                None
            }
        });

        let requests_thread = thread::spawn({
            let coordinator = Arc::clone(&coordinator);
            let waker = Arc::clone(&waker);
            let events_sender = events_sender.clone();
            move || {
                let base_uri = format!("http://127.0.0.1:{port}");
                let rq: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(LOCAL_REQUEST_TIMEOUT))
                    .build()
                    .into();

                while !coordinator.is_stopped() {
                    let Ok(request) = requests_receiver.recv() else {
                        break;
                    };
                    {
                        debug!(
                            "Dashboard request: {}",
                            serde_json::to_string(&request).unwrap()
                        );

                        // Firewall changes wait on an elevation prompt; run them without holding
                        // the session lock so the ping, wired and version threads keep going.
                        if matches!(
                            request,
                            ServerRequest::AddFirewallRules | ServerRequest::RemoveFirewallRules
                        ) && !coordinator.is_connected()
                        {
                            let action = if matches!(request, ServerRequest::AddFirewallRules) {
                                FirewallRulesAction::Add
                            } else {
                                FirewallRulesAction::Remove
                            };
                            match balvr_server_io::firewall_rules(action, &filesystem_layout) {
                                Ok(()) => info!("Successfully updated firewall rules!"),
                                Err(e) => error!("Failed to update firewall rules! code: {e}"),
                            }
                            waker();
                            continue;
                        }

                        enum LocalHandled {
                            Handled { notify_usb: bool },
                            ForwardToServer(ServerRequest),
                            Stopping,
                        }
                        let handled = coordinator
                            .with_running_mut(|state| {
                                let Some(session_manager) = state.local_mut() else {
                                    return LocalHandled::ForwardToServer(request);
                                };
                                let mut notify_usb = false;
                                match request {
                                    ServerRequest::Log(_) => (),
                                    ServerRequest::GetSession => {
                                        report_session_local(
                                            &waker,
                                            &events_sender,
                                            session_manager,
                                        );
                                    }
                                    ServerRequest::UpdateSession(session) => {
                                        *session_manager.session_mut() = *session;

                                        report_session_local(
                                            &waker,
                                            &events_sender,
                                            session_manager,
                                        );
                                        notify_usb = true;
                                    }
                                    ServerRequest::SetSessionValues(values) => {
                                        if let Err(e) = session_manager.set_session_values(values) {
                                            error!("Failed to set session value: {e}")
                                        }

                                        report_session_local(
                                            &waker,
                                            &events_sender,
                                            session_manager,
                                        );
                                        notify_usb = true;
                                    }
                                    ServerRequest::UpdateClientList { hostname, action } => {
                                        session_manager
                                            .update_client_connections(hostname, action);

                                        report_session_local(
                                            &waker,
                                            &events_sender,
                                            session_manager,
                                        );
                                        notify_usb = true;
                                    }
                                    ServerRequest::AddFirewallRules
                                    | ServerRequest::RemoveFirewallRules => {
                                        // Handled above, outside the session lock
                                    }
                                    ServerRequest::RegisterBalvrDriver => {
                                        let balvr_driver_dir =
                                            filesystem_layout.openvr_driver_root_dir.clone();

                                        balvr_server_io::driver_registration(
                                            &[balvr_driver_dir],
                                            true,
                                        )
                                        .ok();

                                        if let Ok(list) = balvr_server_io::get_registered_drivers()
                                        {
                                            report_event_local(
                                                &waker,
                                                &events_sender,
                                                EventType::DriversList(list),
                                            )
                                        }
                                    }
                                    ServerRequest::UnregisterDriver(path) => {
                                        balvr_server_io::driver_registration(&[path], false).ok();

                                        if let Ok(list) = balvr_server_io::get_registered_drivers()
                                        {
                                            report_event_local(
                                                &waker,
                                                &events_sender,
                                                EventType::DriversList(list),
                                            )
                                        }
                                    }
                                    ServerRequest::GetDriverList => {
                                        if let Ok(list) = balvr_server_io::get_registered_drivers()
                                        {
                                            report_event_local(
                                                &waker,
                                                &events_sender,
                                                EventType::DriversList(list),
                                            )
                                        }
                                    }
                                    ServerRequest::InsertIdr
                                    | ServerRequest::StartRecording
                                    | ServerRequest::StopRecording => {
                                        warn!(
                                            "Cannot perform action, streamer (SteamVR) is not connected."
                                        )
                                    }
                                    ServerRequest::RestartSteamvr
                                    | ServerRequest::ShutdownSteamvr => {
                                        warn!("Streamer not launched, can't signal SteamVR shutdown")
                                    }
                                    ServerRequest::OpenVideo(path) => {
                                        warn!(
                                            "Can't open {}: the streamer is not running. Start the \
                                             desktop streamer first.",
                                            file_label(&path)
                                        );
                                        // Dashboard logs reach the notification bar only when the
                                        // UI drains events, and nothing else may wake it now
                                        waker();
                                    }
                                }
                                LocalHandled::Handled { notify_usb }
                            })
                            .unwrap_or(LocalHandled::Stopping);

                        let request = match handled {
                            LocalHandled::Handled { notify_usb } => {
                                if notify_usb {
                                    crate::remote_launcher::notify_usb_change();
                                }
                                continue;
                            }
                            LocalHandled::Stopping => break,
                            LocalHandled::ForwardToServer(req) => req,
                        };
                        {
                            let get = |path: &str| {
                                rq.get(format!("{base_uri}/api/{path}"))
                                    .header("X-BALVR", "true")
                                    .call()
                                    .ok();
                            };

                            fn post_body(
                                rq: &ureq::Agent,
                                base_uri: &str,
                                path: &str,
                                body: Option<impl Serialize>,
                            ) {
                                let builder = rq
                                    .post(format!("{base_uri}/api/{path}"))
                                    .header("X-BALVR", "true");
                                if let Some(body) = body {
                                    builder.send_json(body).ok();
                                } else {
                                    builder.send_empty().ok();
                                }
                            }
                            let post = |path: &str| post_body(&rq, &base_uri, path, None::<()>);

                            match request {
                                ServerRequest::Log(entry) => {
                                    post_body(&rq, &base_uri, "log", Some(entry))
                                }
                                ServerRequest::GetSession => get("session"),
                                ServerRequest::UpdateSession(session) => {
                                    post_body(&rq, &base_uri, "session", Some(&*session))
                                }
                                ServerRequest::SetSessionValues(values) => {
                                    post_body(&rq, &base_uri, "session/values", Some(values))
                                }
                                ServerRequest::UpdateClientList { hostname, action } => post_body(
                                    &rq,
                                    &base_uri,
                                    "session/client-connections",
                                    Some((hostname, action)),
                                ),
                                ServerRequest::AddFirewallRules => post("firewall-rules/add"),
                                ServerRequest::RemoveFirewallRules => post("firewall-rules/remove"),
                                ServerRequest::GetDriverList => get("drivers"),
                                ServerRequest::RegisterBalvrDriver => {
                                    post("drivers/register-balvr")
                                }
                                ServerRequest::UnregisterDriver(path) => {
                                    post_body(&rq, &base_uri, "drivers/unregister", Some(path))
                                }
                                ServerRequest::InsertIdr => post("insert-idr"),
                                ServerRequest::StartRecording => post("recording/start"),
                                ServerRequest::StopRecording => post("recording/stop"),
                                ServerRequest::RestartSteamvr => post("steamvr/restart"),
                                ServerRequest::ShutdownSteamvr => post("steamvr/shutdown"),
                                ServerRequest::OpenVideo(path) => {
                                    post_open_video(&rq, &base_uri, &path);
                                    waker();
                                }
                            }
                        }
                    }
                }
            }
        });

        let events_thread = thread::spawn({
            let coordinator = Arc::clone(&coordinator);
            let waker = Arc::clone(&waker);
            move || {
                while !coordinator.is_stopped() {
                    // Atomically wait until `ping_thread` connects or shutdown is signaled.
                    if coordinator.wait_until_connected_or_stop() {
                        return;
                    }

                    let uri = Uri::from_str(&format!("ws://127.0.0.1:{port}/api/events")).unwrap();

                    let maybe_socket = TcpStream::connect_timeout(
                        &SocketAddr::from_str(&format!("127.0.0.1:{port}")).unwrap(),
                        Duration::from_millis(500),
                    );
                    let Ok(socket) = maybe_socket else {
                        if coordinator.wait_until(Instant::now() + Duration::from_millis(500)) {
                            return;
                        }

                        continue;
                    };

                    let mut req = uri.into_client_request().unwrap();
                    req.headers_mut()
                        .insert("X-BALVR", HeaderValue::from_str("true").unwrap());
                    // Bound the handshake so a half-open peer can't hang this thread (and Drop).
                    socket.set_read_timeout(Some(Duration::from_secs(2))).ok();

                    let Ok((mut ws, _)) = tungstenite::client(req, socket) else {
                        if coordinator.wait_until(Instant::now() + Duration::from_millis(500)) {
                            return;
                        }

                        continue;
                    };

                    // Blocking read with a short timeout wakes immediately on incoming events
                    // instead of polling with 50 ms sleeps, while still checking shutdown cleanly.
                    ws.get_mut()
                        .set_read_timeout(Some(Duration::from_millis(250)))
                        .ok();

                    while !coordinator.is_stopped() {
                        match ws.read() {
                            Ok(tungstenite::Message::Text(json_string)) => {
                                if let Ok(event) = serde_json::from_str::<Event>(&json_string) {
                                    events_sender
                                        .send(PolledEvent {
                                            inner: event,
                                            from_dashboard: false,
                                        })
                                        .ok();
                                    waker();
                                }
                            }
                            Ok(tungstenite::Message::Close(_)) => break,
                            Err(e) => {
                                if let tungstenite::Error::Io(e) = e
                                    && matches!(
                                        e.kind(),
                                        ErrorKind::WouldBlock | ErrorKind::TimedOut
                                    )
                                {
                                    continue;
                                }

                                break;
                            }
                            _ => (),
                        }
                    }

                    // The streamer closed the event WebSocket (or crashed). Transition immediately
                    // to `Disconnected` instead of waiting for `ping_thread`'s next poll + HTTP
                    // timeout so the UI reflects VR/Desktop shutdown right away.
                    if !coordinator.is_stopped() {
                        let disconnected = coordinator
                            .with_running_mut(|state| {
                                if state.is_connected() {
                                    info!("Server disconnected");
                                    let local = state.take_local_or_reload();
                                    *state = StreamerState::Disconnected { local };
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false);
                        if disconnected {
                            coordinator.notify_state_change();
                            waker();
                            crate::remote_launcher::notify_usb_change();
                        }
                    }
                }
            }
        });

        let ping_thread = thread::spawn({
            let coordinator = Arc::clone(&coordinator);
            let waker = Arc::clone(&waker);
            move || {
                const PING_INTERVAL_CONNECTED: Duration = Duration::from_millis(500);
                const PING_INTERVAL_DISCONNECTED: Duration = Duration::from_secs(1);
                let mut deadline = Instant::now();
                let uri = format!("http://127.0.0.1:{port}/api/version");

                let request_agent: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(LOCAL_REQUEST_TIMEOUT))
                    .build()
                    .into();

                #[derive(Clone, Copy, PartialEq, Eq)]
                enum VersionProbe {
                    Unreachable,
                    Mismatch,
                    Matched,
                }
                struct PingTransition {
                    connected_changed: bool,
                    variant_changed: bool,
                    newly_connected: bool,
                    now_connected: bool,
                    retry_immediately: bool,
                }
                let probe_streamer_kind = || {
                    let is_desktop = request_agent
                        .get(format!("http://127.0.0.1:{port}/api/streamer"))
                        .header("X-BALVR", "true")
                        .call()
                        .ok()
                        .and_then(|response| response.into_body().read_to_string().ok())
                        .is_some_and(|body| body.trim() == "desktop");
                    if is_desktop {
                        StreamerKind::Desktop
                    } else {
                        StreamerKind::SteamVr
                    }
                };

                loop {
                    let maybe_server_version = request_agent
                        .get(&uri)
                        .header("X-BALVR", "true")
                        .call()
                        .ok()
                        .and_then(|r| {
                            Version::from_str(&r.into_body().read_to_string().ok()?).ok()
                        });

                    let probe = match maybe_server_version {
                        Some(version) if version == *balvr_common::BALVR_VERSION => {
                            VersionProbe::Matched
                        }
                        Some(version) => {
                            error!(
                                "Server version mismatch: found {version}. Please remove all previous BALVR installations"
                            );
                            VersionProbe::Mismatch
                        }
                        None => VersionProbe::Unreachable,
                    };

                    // Query `/api/streamer` outside the lock only on the disconnected -> connected transition.
                    let was_connected = coordinator.is_connected();
                    let probed_kind = (probe == VersionProbe::Matched && !was_connected)
                        .then(&probe_streamer_kind);

                    let Some(transition) = coordinator.with_running_mut(|state| {
                        let prev = state.connected_kind();
                        let prev_discriminant = std::mem::discriminant(&*state);
                        let mut newly_connected = false;
                        let mut retry_immediately = false;
                        match probe {
                            VersionProbe::Matched => {
                                if let Some(kind) = probed_kind {
                                    info!("Server connected");
                                    *state = StreamerState::Connected { kind };
                                    newly_connected = true;
                                } else if !state.is_connected() {
                                    // `events_thread` disconnected between `was_connected` and
                                    // re-locking; immediately re-probe `/api/streamer` on next iter.
                                    retry_immediately = true;
                                }
                            }
                            VersionProbe::Mismatch => {
                                if state.is_connected() {
                                    info!("Server disconnected");
                                }
                                if !matches!(*state, StreamerState::VersionMismatch { .. }) {
                                    let local = state.take_local_or_reload();
                                    *state = StreamerState::VersionMismatch { local };
                                }
                            }
                            VersionProbe::Unreachable => {
                                if state.is_connected() {
                                    info!("Server disconnected");
                                }
                                if !matches!(*state, StreamerState::Disconnected { .. }) {
                                    let local = state.take_local_or_reload();
                                    *state = StreamerState::Disconnected { local };
                                }
                            }
                        }
                        let next = state.connected_kind();
                        let next_discriminant = std::mem::discriminant(&*state);
                        PingTransition {
                            connected_changed: prev != next,
                            variant_changed: prev_discriminant != next_discriminant,
                            newly_connected,
                            now_connected: next.is_some(),
                            retry_immediately,
                        }
                    }) else {
                        return;
                    };

                    if transition.newly_connected {
                        coordinator.notify_state_change();
                    }
                    if transition.variant_changed {
                        crate::remote_launcher::notify_usb_change();
                    }
                    if transition.connected_changed {
                        waker();
                    }
                    if transition.retry_immediately {
                        continue;
                    }

                    // Don't catch up with a burst of pings after a suspend or a stall.
                    let interval = if transition.now_connected {
                        PING_INTERVAL_CONNECTED
                    } else {
                        PING_INTERVAL_DISCONNECTED
                    };
                    deadline = (deadline + interval).max(Instant::now());

                    if coordinator.wait_until(deadline) {
                        return;
                    }
                }
            }
        });

        Self {
            coordinator,
            events_receiver,
            wired_preparation,
            workers: Some(ActiveWorkers {
                requests_sender,
                version_check_thread,
                requests_thread,
                events_thread,
                ping_thread,
                wired_thread,
            }),
        }
    }

    pub fn request(&self, request: ServerRequest) {
        if let Some(workers) = &self.workers {
            workers.requests_sender.send(request).ok();
        }
    }

    pub fn poll_event(&self) -> Option<PolledEvent> {
        self.events_receiver.try_recv().ok()
    }

    pub fn connected_streamer(&self) -> Option<StreamerKind> {
        self.coordinator.connected_kind()
    }

    pub fn wired_preparation(&self) -> WiredPreparationStatus {
        self.wired_preparation.lock().clone()
    }
}

impl Drop for DataSources {
    fn drop(&mut self) {
        let workers = self.workers.take();
        self.coordinator.signal_stop();
        crate::remote_launcher::notify_usb_change();

        if let Some(workers) = workers {
            drop(workers.requests_sender);
            workers.version_check_thread.join().ok();
            workers.requests_thread.join().ok();
            workers.events_thread.join().ok();
            workers.ping_thread.join().ok();
            workers.wired_thread.join().ok();
        }
    }
}

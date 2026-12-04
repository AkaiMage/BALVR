//! State shared by the dashboard pages. Server events are split by update rate so a page only
//! re-renders for the data it shows: the session changes rarely, live statistics arrive every
//! frame while streaming.

use crate::data_sources::{DataSources, PolledEvent, ServerRequest, WiredPreparationStatus};
use balvr_common::{ConnectionState, LogEntry};
use balvr_events::{
    DeviceStatus, Event, EventType, GraphStatistics, StatisticsSummary, StreamInfo,
};
use balvr_packets::PathValuePair;
use balvr_session::{RawEventsConfig, SessionConfig, Settings, StreamLink};
use gpui_kit::{App, AppContext, Context, Entity, EventEmitter, Global};
use serde_json as json;
use settings_schema::Switch;
use std::{collections::VecDeque, path::PathBuf, rc::Rc};

/// Samples kept for the performance graphs
pub const GRAPH_HISTORY_LEN: usize = 1000;
/// Events kept for the logs page
pub const LOG_HISTORY_LEN: usize = 1000;

/// Owns the connection to the server. Pages send requests through it.
pub struct Backend(pub DataSources);

impl Global for Backend {}

pub fn request(cx: &App, request: ServerRequest) {
    cx.global::<Backend>().0.request(request);
}

pub fn set_session_values(cx: &App, values: Vec<PathValuePair>) {
    if !values.is_empty() {
        request(cx, ServerRequest::SetSessionValues(values));
    }
}

#[derive(Clone)]
pub struct Models {
    pub session: Entity<SessionModel>,
    pub live: Entity<LiveModel>,
    pub logs: Entity<LogModel>,
    pub link: Entity<LinkModel>,
}

#[derive(Clone, Copy, PartialEq)]
pub enum StreamerConnection {
    /// No streamer answers; the dashboard edits `session.json` directly.
    Disconnected,
    /// A version-matched streamer (SteamVR or Desktop) owns the session.
    Connected {
        kind: crate::data_sources::StreamerKind,
        adb_download_progress: Option<f32>,
    },
}

impl StreamerConnection {
    pub fn is_connected(self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    pub fn kind(self) -> Option<crate::data_sources::StreamerKind> {
        match self {
            Self::Disconnected => None,
            Self::Connected { kind, .. } => Some(kind),
        }
    }

    pub fn is_desktop(self) -> bool {
        self.kind() == Some(crate::data_sources::StreamerKind::Desktop)
    }

    pub fn is_steamvr(self) -> bool {
        self.kind() == Some(crate::data_sources::StreamerKind::SteamVr)
    }

    pub fn adb_download_progress(self) -> Option<f32> {
        match self {
            Self::Disconnected => None,
            Self::Connected {
                adb_download_progress,
                ..
            } => adb_download_progress,
        }
    }
}

pub struct SessionSnapshot {
    pub session: SessionConfig,
    /// `session.to_settings()`, the resolved settings
    pub settings: Settings,
    /// `session.session_settings` as JSON, the form the settings pages read and write
    pub session_settings_json: Rc<json::Value>,
    /// `session.desktop_settings` as JSON
    pub desktop_settings_json: Rc<json::Value>,
}

pub enum LoadedSession {
    Loading,
    Ready(Box<SessionSnapshot>),
}

pub struct SessionModel {
    pub connection: StreamerConnection,
    pub loaded: LoadedSession,
    pub drivers: Vec<PathBuf>,
    pub steamvr_restarting: bool,
    pub wired_preparation: WiredPreparationStatus,
    pub new_version: Option<NewVersion>,
    pub audio_driver: AudioDriverStatus,
}

#[derive(Clone, PartialEq, Eq)]
pub enum AudioDriverStatus {
    Installed,
    RestartRequired,
    NotInstalled,
    Installing,
    Failed(String),
}

impl AudioDriverStatus {
    fn from_probe(probe: crate::audio_driver::DriverProbe) -> Self {
        match probe {
            crate::audio_driver::DriverProbe::Installed => Self::Installed,
            crate::audio_driver::DriverProbe::RestartRequired => Self::RestartRequired,
            crate::audio_driver::DriverProbe::NotInstalled => Self::NotInstalled,
        }
    }
}

#[derive(Clone)]
pub struct NewVersion {
    pub version: String,
    pub message: String,
}

impl SessionModel {
    pub fn loaded(&self) -> Option<&SessionSnapshot> {
        match &self.loaded {
            LoadedSession::Loading => None,
            LoadedSession::Ready(snapshot) => Some(snapshot),
        }
    }

    pub fn session(&self) -> Option<&SessionConfig> {
        self.loaded().map(|s| &s.session)
    }

    pub fn settings(&self) -> Option<&Settings> {
        self.loaded().map(|s| &s.settings)
    }

    pub fn is_connected(&self) -> bool {
        self.connection.is_connected()
    }

    pub fn streamer_kind(&self) -> Option<crate::data_sources::StreamerKind> {
        self.connection.kind()
    }

    pub fn is_desktop_streamer(&self) -> bool {
        self.connection.is_desktop()
    }

    pub fn is_steamvr_streamer(&self) -> bool {
        self.connection.is_steamvr()
    }

    pub fn adb_download_progress(&self) -> Option<f32> {
        self.connection.adb_download_progress()
    }

    /// The streaming or connecting client, if any
    pub fn active_client(&self) -> Option<(&String, &balvr_session::ClientConnectionConfig)> {
        self.session()?.client_connections.iter().find(|(_, c)| {
            matches!(
                c.connection_state,
                ConnectionState::Streaming | ConnectionState::Connecting
            )
        })
    }

    pub fn restart_steamvr(&mut self, cx: &mut Context<Self>) {
        if self.steamvr_restarting {
            return;
        }
        request(cx, ServerRequest::RestartSteamvr);
        self.steamvr_restarting = true;
        cx.notify();

        let restart = cx
            .background_executor()
            .spawn(async { crate::steamvr_launcher::LAUNCHER.lock().restart_steamvr() });
        cx.spawn(async move |this, cx| {
            restart.await;
            this.update(cx, |this, cx| {
                this.steamvr_restarting = false;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub fn recheck_audio_driver(&mut self, cx: &mut Context<Self>) {
        if matches!(self.audio_driver, AudioDriverStatus::Installing) {
            return;
        }
        let probe = cx
            .background_executor()
            .spawn(async { crate::audio_driver::probe_driver() });
        cx.spawn(async move |this, cx| {
            let next = AudioDriverStatus::from_probe(probe.await);
            this.update(cx, |this, cx| {
                if !matches!(this.audio_driver, AudioDriverStatus::Installing)
                    && this.audio_driver != next
                {
                    this.audio_driver = next;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub fn install_audio_driver(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.audio_driver,
            AudioDriverStatus::Installed
                | AudioDriverStatus::RestartRequired
                | AudioDriverStatus::Installing
        ) {
            return;
        }
        self.audio_driver = AudioDriverStatus::Installing;
        cx.notify();

        let install = cx
            .background_executor()
            .spawn(async { crate::audio_driver::install_driver() });
        cx.spawn(async move |this, cx| {
            let result = install.await;
            this.update(cx, |this, cx| {
                this.audio_driver = match result {
                    Ok(probe) => AudioDriverStatus::from_probe(probe),
                    Err(err) => AudioDriverStatus::Failed(err),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }
}

#[derive(Default)]
pub enum StreamActivity {
    #[default]
    Idle,
    Streaming {
        info: Option<StreamInfo>,
        summary: Option<StatisticsSummary>,
    },
}

pub struct LiveModel {
    pub stream: StreamActivity,
    /// Oldest first, at most `GRAPH_HISTORY_LEN`
    pub history: VecDeque<GraphStatistics>,
    pub device_status: DeviceStatus,
}

impl LiveModel {
    pub fn summary(&self) -> Option<&StatisticsSummary> {
        match &self.stream {
            StreamActivity::Streaming { summary, .. } => summary.as_ref(),
            StreamActivity::Idle => None,
        }
    }

    pub fn stream_info(&self) -> Option<&StreamInfo> {
        match &self.stream {
            StreamActivity::Streaming { info, .. } => info.as_ref(),
            StreamActivity::Idle => None,
        }
    }

    /// Link of the running stream; USB while not streaming.
    pub fn stream_link(&self) -> StreamLink {
        self.stream_info()
            .map_or(StreamLink::Usb, |info| StreamLink::from_wired(info.wired))
    }

    pub fn set_streaming(&mut self, streaming: bool) -> bool {
        match (&self.stream, streaming) {
            (StreamActivity::Idle, true) => {
                self.stream = StreamActivity::Streaming {
                    info: None,
                    summary: None,
                };
                true
            }
            (StreamActivity::Streaming { .. }, false) => {
                self.stream = StreamActivity::Idle;
                true
            }
            _ => false,
        }
    }

    fn set_stream_info(&mut self, new_info: StreamInfo) {
        match &mut self.stream {
            StreamActivity::Streaming { info, .. } => *info = Some(new_info),
            StreamActivity::Idle => {
                self.stream = StreamActivity::Streaming {
                    info: Some(new_info),
                    summary: None,
                };
            }
        }
    }

    fn set_summary(&mut self, new_summary: StatisticsSummary) {
        match &mut self.stream {
            StreamActivity::Streaming { summary, .. } => *summary = Some(new_summary),
            StreamActivity::Idle => {
                self.stream = StreamActivity::Streaming {
                    info: None,
                    summary: Some(new_summary),
                };
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LinkSelection {
    /// Follows whichever link the running stream uses.
    FollowStream(StreamLink),
    /// The user explicitly picked USB or Wi-Fi.
    Pinned(StreamLink),
}

impl LinkSelection {
    pub fn link(self) -> StreamLink {
        match self {
            Self::FollowStream(link) | Self::Pinned(link) => link,
        }
    }
}

/// The stream link whose bandwidth settings the Settings and Advanced pages edit.
pub struct LinkModel {
    pub selection: LinkSelection,
}

impl LinkModel {
    pub fn link(&self) -> StreamLink {
        self.selection.link()
    }

    /// The user's pick, kept from then on.
    pub fn select(&mut self, link: StreamLink, cx: &mut Context<Self>) {
        let prev = self.link();
        self.selection = LinkSelection::Pinned(link);
        if prev != link {
            cx.notify();
        }
    }
}

pub struct LogRecord {
    pub event: Event,
    /// Logged by the dashboard itself rather than received from the server
    pub from_dashboard: bool,
}

pub struct LogModel {
    /// Oldest first, at most `LOG_HISTORY_LEN`
    pub records: VecDeque<LogRecord>,
    /// Records ever pushed, including the ones dropped from the front. Views use it to tell which
    /// records are new since they last looked.
    pub total_pushed: u64,
}

/// Emitted by `LogModel` for every log line, for the notification bar.
pub struct LogNotification {
    pub entry: LogEntry,
    pub from_dashboard: bool,
}

impl EventEmitter<LogNotification> for LogModel {}

/// Emitted by `SessionModel` when the first session after startup asks for the setup wizard.
pub struct OpenSetupWizardRequested;

impl EventEmitter<OpenSetupWizardRequested> for SessionModel {}

impl Models {
    pub fn new(cx: &mut App) -> Self {
        let live = cx.new(|_| LiveModel {
            stream: StreamActivity::Idle,
            history: VecDeque::with_capacity(GRAPH_HISTORY_LEN),
            device_status: DeviceStatus::default(),
        });
        let link = cx.new(|cx| {
            // Live data arrives every frame; only the stream link matters here
            cx.observe(&live, |this: &mut LinkModel, live, cx| {
                let link = live.read(cx).stream_link();
                if let LinkSelection::FollowStream(current) = &mut this.selection
                    && *current != link
                {
                    *current = link;
                    cx.notify();
                }
            })
            .detach();

            LinkModel {
                selection: LinkSelection::FollowStream(StreamLink::Usb),
            }
        });

        Self {
            session: cx.new(|cx| {
                // Fast non-blocking check for the executable; full `usbip.exe port` driver probe
                // runs asynchronously so startup never stalls the GPUI main thread.
                let initial_driver = if crate::audio_driver::is_installed() {
                    AudioDriverStatus::Installed
                } else {
                    AudioDriverStatus::NotInstalled
                };
                let mut model = SessionModel {
                    connection: StreamerConnection::Disconnected,
                    loaded: LoadedSession::Loading,
                    drivers: vec![],
                    steamvr_restarting: false,
                    wired_preparation: WiredPreparationStatus::Checking,
                    new_version: None,
                    audio_driver: initial_driver,
                };
                model.recheck_audio_driver(cx);
                model
            }),
            live,
            logs: cx.new(|_| LogModel {
                records: VecDeque::with_capacity(LOG_HISTORY_LEN),
                total_pushed: 0,
            }),
            link,
        }
    }

    /// Drains the queued server events into the models, notifying each model at most once.
    pub fn pump(&self, cx: &mut App) {
        let mut events = vec![];
        while let Some(event) = cx.global::<Backend>().0.poll_event() {
            events.push(event);
        }
        let connected_streamer = cx.global::<Backend>().0.connected_streamer();
        let wired_preparation = cx.global::<Backend>().0.wired_preparation();

        let mut session_changed = false;
        let mut live_changed = false;
        let mut logs_changed = false;
        let mut first_session = false;

        self.session.update(cx, |model, cx| {
            if model.wired_preparation != wired_preparation {
                model.wired_preparation = wired_preparation;
                session_changed = true;
            }
            if model.connection.kind() != connected_streamer {
                model.connection = match connected_streamer {
                    Some(kind) => StreamerConnection::Connected {
                        kind,
                        adb_download_progress: None,
                    },
                    None => StreamerConnection::Disconnected,
                };
                session_changed = true;
            }

            for PolledEvent { inner, .. } in &events {
                match &inner.event_type {
                    EventType::Session(session) => {
                        let settings = session.to_settings();
                        let next_vr = json::to_value(&session.session_settings).unwrap();
                        let next_desktop = json::to_value(&session.desktop_settings).unwrap();
                        match &mut model.loaded {
                            LoadedSession::Loading => {
                                first_session = true;
                                model.loaded = LoadedSession::Ready(Box::new(SessionSnapshot {
                                    session: (**session).clone(),
                                    settings,
                                    session_settings_json: Rc::new(next_vr),
                                    desktop_settings_json: Rc::new(next_desktop),
                                }));
                            }
                            LoadedSession::Ready(snapshot) => {
                                snapshot.settings = settings;
                                if *snapshot.session_settings_json != next_vr {
                                    snapshot.session_settings_json = Rc::new(next_vr);
                                }
                                if *snapshot.desktop_settings_json != next_desktop {
                                    snapshot.desktop_settings_json = Rc::new(next_desktop);
                                }
                                snapshot.session = (**session).clone();
                            }
                        }
                        session_changed = true;
                    }
                    EventType::DriversList(list) => {
                        if model.drivers != *list {
                            model.drivers.clone_from(list);
                            session_changed = true;
                        }
                    }
                    EventType::Adb(adb) => {
                        let next = (adb.download_progress < 1.0).then_some(adb.download_progress);
                        if let StreamerConnection::Connected {
                            adb_download_progress,
                            ..
                        } = &mut model.connection
                            && *adb_download_progress != next
                        {
                            *adb_download_progress = next;
                            session_changed = true;
                        }
                    }
                    EventType::NewVersionFound { version, message } => {
                        model.new_version = Some(NewVersion {
                            version: version.clone(),
                            message: message.clone(),
                        });
                        session_changed = true;
                    }
                    EventType::ServerRequestsSelfRestart => model.restart_steamvr(cx),
                    _ => (),
                }
            }

            if session_changed {
                cx.notify();
            }
            if first_session && model.settings().is_some_and(|s| s.extra.open_setup_wizard) {
                cx.emit(OpenSetupWizardRequested);
            }
        });

        let streaming = connected_streamer.is_some()
            && self
                .session
                .read(cx)
                .active_client()
                .is_some_and(|(_, c)| c.connection_state == ConnectionState::Streaming);

        self.live.update(cx, |model, cx| {
            for PolledEvent { inner, .. } in &events {
                match &inner.event_type {
                    EventType::StatisticsSummary(summary) => {
                        model.set_summary(summary.clone());
                        live_changed = true;
                    }
                    EventType::GraphStatistics(graph) => {
                        if model.history.len() == GRAPH_HISTORY_LEN {
                            model.history.pop_front();
                        }
                        model.history.push_back(graph.clone());
                        live_changed = true;
                    }
                    EventType::DeviceStatus(status) => {
                        model.device_status = status.clone();
                        live_changed = true;
                    }
                    EventType::StreamInfo(info) => {
                        model.set_stream_info(info.clone());
                        live_changed = true;
                    }
                    _ => (),
                }
            }

            // Stale stream parameters and summary would read as live ones once streaming stops
            // or the streamer disconnects.
            if model.set_streaming(streaming) {
                live_changed = true;
            }
            if connected_streamer.is_none() && model.device_status != DeviceStatus::default() {
                model.device_status = DeviceStatus::default();
                live_changed = true;
            }

            if live_changed {
                cx.notify();
            }
        });

        // Same filter as the session's raw event logging settings
        let show_raw_events = self.session.read(cx).settings().map_or(
            Switch::Enabled(RawEventsConfig {
                hide_spammy_events: false,
            }),
            |settings| settings.extra.logging.show_raw_events.clone(),
        );

        self.logs.update(cx, |model, cx| {
            for PolledEvent {
                inner,
                from_dashboard,
            } in events
            {
                let keep = if let EventType::Log(entry) = &inner.event_type {
                    cx.emit(LogNotification {
                        entry: entry.clone(),
                        from_dashboard,
                    });

                    true
                } else if let Switch::Enabled(config) = &show_raw_events {
                    !config.hide_spammy_events
                        || !matches!(
                            inner.event_type,
                            EventType::StatisticsSummary(_)
                                | EventType::GraphStatistics(_)
                                | EventType::Tracking(_)
                        )
                } else {
                    false
                };
                if !keep {
                    continue;
                }

                if model.records.len() == LOG_HISTORY_LEN {
                    model.records.pop_front();
                }
                model.total_pushed += 1;
                model.records.push_back(LogRecord {
                    event: inner,
                    from_dashboard,
                });
                logs_changed = true;
            }

            if logs_changed {
                cx.notify();
            }
        });
    }
}

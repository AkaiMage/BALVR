mod firewall;
mod openvr_drivers;
mod openvrpaths;

pub use firewall::*;
pub use openvr_drivers::*;
pub use openvrpaths::*;

use balvr_common::{
    ConnectionState,
    anyhow::{Result, bail},
    error,
};
use balvr_events::EventType;
use balvr_packets::{ClientConnectionsAction, PathSegment, PathValuePair};
use balvr_session::{ClientConnectionConfig, DesktopSettings, SessionConfig, Settings, StreamLink};
use serde_json as json;
use std::{
    collections::{HashMap, hash_map::Entry},
    fmt::{self, Debug},
    fs,
    io::Write,
    ops::{Deref, DerefMut},
    path::{Path, PathBuf},
    sync::{OnceLock, mpsc},
};

// Writes to a temporary file in the same directory and renames it over `path`, so a concurrent
// reader (dashboard or streamer) never sees a truncated session.json.
pub fn save_session_to_disk(session: &SessionConfig, path: &Path) -> Result<()> {
    static DISK_SAVE_LOCK: balvr_common::parking_lot::Mutex<()> =
        balvr_common::parking_lot::Mutex::new(());
    let _guard = DISK_SAVE_LOCK.lock();

    let dir = path.parent().filter(|path| !path.as_os_str().is_empty());
    let mut file = tempfile::NamedTempFile::new_in(dir.unwrap_or_else(|| Path::new(".")))?;
    file.write_all(&json::to_vec_pretty(session)?)?;
    for attempt in 0..4 {
        match file.persist(path) {
            Ok(_) => return Ok(()),
            Err(err) if attempt < 3 => {
                file = err.file;
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(err) => return Err(err.error.into()),
        }
    }

    Ok(())
}

enum SaveRequest {
    Save(PathBuf, SessionConfig),
    Flush(mpsc::SyncSender<()>),
}

static SAVER_TX: OnceLock<mpsc::Sender<SaveRequest>> = OnceLock::new();

fn saver_tx() -> &'static mpsc::Sender<SaveRequest> {
    SAVER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<SaveRequest>();
        let _ = std::thread::Builder::new()
            .name("session-saver".into())
            .spawn(move || {
                while let Ok(req) = rx.recv() {
                    match req {
                        SaveRequest::Flush(done) => {
                            let _ = done.send(());
                        }
                        SaveRequest::Save(mut path, mut session) => {
                            let mut pending_flushes = Vec::new();
                            // Coalesce burst updates to the same path while the previous write ran.
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    SaveRequest::Save(next_path, next_session) => {
                                        if next_path != path
                                            && let Err(e) = save_session_to_disk(&session, &path)
                                        {
                                            error!("Failed to save session.json: {e}");
                                        }
                                        path = next_path;
                                        session = next_session;
                                    }
                                    SaveRequest::Flush(done) => pending_flushes.push(done),
                                }
                            }
                            if let Err(e) = save_session_to_disk(&session, &path) {
                                error!("Failed to save session.json: {e}");
                            }
                            for done in pending_flushes {
                                let _ = done.send(());
                            }
                        }
                    }
                }
            });
        tx
    })
}

/// Coalescing background saver so `SessionLock::drop` and `update_client_connections` never block
/// `SESSION_MANAGER.write()` on synchronous disk I/O or Windows file-rename retry sleeps.
fn save_session_async(session: SessionConfig, path: PathBuf) {
    let _ = saver_tx().send(SaveRequest::Save(path, session));
}

/// Blocks until all previously queued `save_session_async` writes have been flushed to disk.
pub fn flush_pending_session_saves() {
    let Some(tx) = SAVER_TX.get() else {
        return;
    };
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    if tx.send(SaveRequest::Flush(done_tx)).is_ok() {
        let _ = done_rx.recv();
    }
}

/// The VR and desktop settings a stream over `link` uses.
fn link_settings(session: &SessionConfig, link: StreamLink) -> (Settings, DesktopSettings) {
    (
        session.to_settings().for_link(link),
        session.to_desktop_settings().for_link(link),
    )
}

// SessionConfig wrapper that saves session.json on destruction.
pub struct SessionLock<'a> {
    session_desc: &'a mut SessionConfig,
    session_path: Option<&'a Path>,
    settings: &'a mut Settings,
    desktop_settings: &'a mut DesktopSettings,
    link: StreamLink,
}

impl Deref for SessionLock<'_> {
    type Target = SessionConfig;
    fn deref(&self) -> &SessionConfig {
        self.session_desc
    }
}

impl DerefMut for SessionLock<'_> {
    fn deref_mut(&mut self) -> &mut SessionConfig {
        self.session_desc
    }
}

impl Drop for SessionLock<'_> {
    fn drop(&mut self) {
        let snapshot = self.session_desc.clone();
        (*self.settings, *self.desktop_settings) = link_settings(self.session_desc, self.link);
        if let Some(session_path) = self.session_path {
            save_session_async(snapshot.clone(), session_path.to_path_buf());
        }
        balvr_events::send_event(EventType::Session(Box::new(snapshot)));
    }
}

// Correct usage:
// SessionManager should be used behind a Mutex. Each write of the session should be preceded by a
// read, within the same lock.
// fixme: the dashboard is doing this wrong because it is holding its own session state. If read and
// write need to happen on separate threads, a critical region should be implemented.
pub struct ServerSessionManager {
    session_config: SessionConfig,
    /// Link of the stream the settings below are for. USB until a connection says otherwise.
    link: StreamLink,
    settings: Settings,
    desktop_settings: DesktopSettings,
    session_path: Option<PathBuf>,
}

enum LoadedSessionFile {
    /// File was missing, empty, invalid JSON, or failed migration; contains defaults.
    MissingOrInvalid(SessionConfig),
    /// Loaded cleanly with no schema changes.
    Loaded(SessionConfig),
    /// Loaded via migration from an older schema and should be persisted back to disk.
    Migrated(SessionConfig),
}

impl ServerSessionManager {
    pub fn new(session_path: Option<PathBuf>) -> Self {
        let session_config = if let Some(session_path) = &session_path {
            let config_dir = session_path.parent().unwrap();
            fs::create_dir_all(config_dir).ok();
            // Never persist a default session that came from a missing or invalid file.
            match Self::load_session(session_path, true) {
                LoadedSessionFile::MissingOrInvalid(session_config) => session_config,
                LoadedSessionFile::Loaded(mut session_config) => {
                    if session_config.turn_on_body_tracking_once()
                        && let Err(error) = save_session_to_disk(&session_config, session_path)
                    {
                        error!("Failed to save migrated session.json: {error}");
                    }
                    session_config
                }
                LoadedSessionFile::Migrated(mut session_config) => {
                    session_config.turn_on_body_tracking_once();
                    if let Err(error) = save_session_to_disk(&session_config, session_path) {
                        error!("Failed to save migrated session.json: {error}");
                    }
                    session_config
                }
            }
        } else {
            SessionConfig::default()
        };

        Self::from_config(session_config, session_path)
    }

    /// Loads settings without writing migrations, backups or defaults to disk.
    pub fn read_only(path: &Path) -> Self {
        let session_config = match Self::load_session(path, false) {
            LoadedSessionFile::MissingOrInvalid(session_config) => session_config,
            LoadedSessionFile::Loaded(mut session_config)
            | LoadedSessionFile::Migrated(mut session_config) => {
                session_config.turn_on_body_tracking_once();
                session_config
            }
        };
        Self::from_config(session_config, None)
    }

    fn from_config(session_config: SessionConfig, session_path: Option<PathBuf>) -> Self {
        let link = StreamLink::Usb;
        let (settings, desktop_settings) = link_settings(&session_config, link);
        Self {
            session_config,
            link,
            settings,
            desktop_settings,
            session_path,
        }
    }

    fn load_session(session_path: &Path, backup: bool) -> LoadedSessionFile {
        let config_dir = session_path.parent().unwrap_or_else(|| Path::new("."));
        let session_string = match fs::read_to_string(session_path) {
            Ok(string) => string,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    error!("Failed to read session.json: {e}");
                }
                return LoadedSessionFile::MissingOrInvalid(SessionConfig::default());
            }
        };

        if session_string.trim().is_empty() {
            return LoadedSessionFile::MissingOrInvalid(SessionConfig::default());
        }

        let session_json = match json::from_str::<json::Value>(&session_string) {
            Ok(value) if value.is_object() => value,
            result => {
                let reason = result.err().map_or_else(
                    || "expected a JSON object".to_owned(),
                    |error| error.to_string(),
                );
                error!("Failed to load session.json: {reason}");
                if backup {
                    fs::write(config_dir.join("session_invalid.json"), &session_string).ok();
                }
                return LoadedSessionFile::MissingOrInvalid(SessionConfig::default());
            }
        };

        if let Ok(session) = json::from_value::<SessionConfig>(session_json.clone()) {
            return LoadedSessionFile::Loaded(session);
        }

        if backup {
            fs::write(config_dir.join("session_old.json"), &session_string).ok();
        }
        let mut session_desc = SessionConfig::default();
        match session_desc.merge_from_json(&session_json) {
            Ok(()) => LoadedSessionFile::Migrated(session_desc),
            Err(error) => {
                error!("Failed to migrate session.json: {error}");
                LoadedSessionFile::MissingOrInvalid(session_desc)
            }
        }
    }

    // prefer settings()
    pub fn session(&self) -> &SessionConfig {
        &self.session_config
    }

    pub fn session_mut(&mut self) -> SessionLock<'_> {
        SessionLock {
            session_desc: &mut self.session_config,
            session_path: self.session_path.as_deref(),
            settings: &mut self.settings,
            desktop_settings: &mut self.desktop_settings,
            link: self.link,
        }
    }

    /// The link the settings are resolved for.
    pub fn link(&self) -> StreamLink {
        self.link
    }

    /// Resolves `settings()` and `desktop_settings()` for `link`. A connection calls this before
    /// it negotiates, so the stream uses that link's bandwidth settings.
    pub fn set_link(&mut self, link: StreamLink) {
        if self.link != link {
            self.link = link;
            (self.settings, self.desktop_settings) = link_settings(&self.session_config, link);
        }
    }

    /// VR settings for the current link.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Desktop settings for the current link.
    pub fn desktop_settings(&self) -> &DesktopSettings {
        &self.desktop_settings
    }

    /// Validates and builds an updated `SessionConfig` without mutating self or doing disk I/O,
    /// allowing callers to persist to disk outside any `SESSION_MANAGER.write()` lock.
    pub fn prepare_session_values(
        &self,
        descs: Vec<PathValuePair>,
    ) -> Result<(SessionConfig, Option<PathBuf>)> {
        let mut session_json = serde_json::to_value(&self.session_config).unwrap();

        for desc in descs {
            let mut session_ref = &mut session_json;
            for segment in &desc.path {
                let next = match segment {
                    PathSegment::Name(name) => session_ref.get_mut(name),
                    PathSegment::Index(index) => session_ref.get_mut(index),
                };
                session_ref = match next {
                    Some(value) => value,
                    None => bail!(
                        "path \"{}\": segment {segment} not found",
                        balvr_packets::path_to_string(&desc.path)
                    ),
                };
            }
            *session_ref = desc.value.clone();
        }

        let updated_config: SessionConfig = serde_json::from_value(session_json)?;
        Ok((updated_config, self.session_path.clone()))
    }

    /// Commits a previously prepared and persisted `SessionConfig` in memory.
    pub fn apply_prepared_session(&mut self, updated_config: SessionConfig) {
        self.session_config = updated_config;
        (self.settings, self.desktop_settings) = link_settings(&self.session_config, self.link);
        balvr_events::send_event(EventType::Session(Box::new(self.session_config.clone())));
    }

    // Note: "value" can be any session subtree, in json format.
    pub fn set_session_values(&mut self, descs: Vec<PathValuePair>) -> Result<()> {
        let (updated_config, session_path) = self.prepare_session_values(descs)?;
        if let Some(session_path) = session_path {
            save_session_to_disk(&updated_config, &session_path)?;
        }
        self.apply_prepared_session(updated_config);
        Ok(())
    }

    /// Applies `descs` atomically under `&mut self` and queues persistence on the coalescing
    /// background saver thread (avoiding both lost-update races and disk I/O under the lock).
    pub fn set_session_values_async(&mut self, descs: Vec<PathValuePair>) -> Result<()> {
        let (updated_config, session_path) = self.prepare_session_values(descs)?;
        if let Some(session_path) = session_path {
            save_session_async(updated_config.clone(), session_path);
        }
        self.apply_prepared_session(updated_config);
        Ok(())
    }

    pub fn client_list(&self) -> &HashMap<String, ClientConnectionConfig> {
        &self.session_config.client_connections
    }

    pub fn update_client_connections(&mut self, hostname: String, action: ClientConnectionsAction) {
        let mut client_connections = self.session_config.client_connections.clone();

        let maybe_client_entry = client_connections.entry(hostname);

        let mut updated = false;
        match action {
            ClientConnectionsAction::AddIfMissing {
                trusted,
                manual_ips,
            } => {
                if let Entry::Vacant(new_entry) = maybe_client_entry {
                    let client_connection_desc = ClientConnectionConfig {
                        display_name: "Unknown".into(),
                        current_ip: None,
                        manual_ips: manual_ips.into_iter().collect(),
                        trusted,
                        connection_state: ConnectionState::Disconnected,
                    };
                    new_entry.insert(client_connection_desc);

                    updated = true;
                }
            }
            ClientConnectionsAction::SetDisplayName(name) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().display_name = name;

                    updated = true;
                }
            }
            ClientConnectionsAction::Trust => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().trusted = true;

                    updated = true;
                }
            }
            ClientConnectionsAction::SetManualIps(ips) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry {
                    entry.get_mut().manual_ips = ips.into_iter().collect();

                    updated = true;
                }
            }
            ClientConnectionsAction::RemoveEntry => {
                if let Entry::Occupied(entry) = maybe_client_entry {
                    let (hostname, _) = entry.remove_entry();
                    if self.session_config.wired_fallback_hostname.as_deref()
                        == Some(hostname.as_str())
                    {
                        self.session_config.wired_fallback_hostname = None;
                    }

                    updated = true;
                }
            }
            ClientConnectionsAction::UpdateCurrentIp(current_ip) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry
                    && entry.get().current_ip != current_ip
                {
                    entry.get_mut().current_ip = current_ip;

                    updated = true;
                }
            }
            ClientConnectionsAction::SetConnectionState(state) => {
                if let Entry::Occupied(mut entry) = maybe_client_entry
                    && entry.get().connection_state != state
                {
                    entry.get_mut().connection_state = state;

                    updated = true;
                }
            }
        }

        if updated {
            self.session_config.client_connections = client_connections;
            let snapshot = self.session_config.clone();
            if let Some(session_path) = &self.session_path {
                save_session_async(snapshot.clone(), session_path.clone());
            }
            balvr_events::send_event(EventType::Session(Box::new(snapshot)));
        }
    }

    pub fn client_hostnames(&self) -> Vec<String> {
        self.session_config
            .client_connections
            .keys()
            .cloned()
            .collect()
    }

    // Run at the start of dashboard or server
    pub fn clean_client_list(&mut self) {
        let connections = self.client_list().clone();
        for (hostname, connection) in connections {
            if connection.trusted {
                self.update_client_connections(
                    hostname,
                    ClientConnectionsAction::SetConnectionState(ConnectionState::Disconnected),
                )
            } else {
                self.update_client_connections(hostname, ClientConnectionsAction::RemoveEntry);
            }
        }

        for hostname in self.client_hostnames() {
            self.update_client_connections(
                hostname.clone(),
                ClientConnectionsAction::UpdateCurrentIp(None),
            );
        }
    }
}

impl Debug for ServerSessionManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.session_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_session_is_not_overwritten_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        for contents in ["", "{\"session_settings\":", "{}"] {
            fs::write(&path, contents).unwrap();
            ServerSessionManager::new(Some(path.clone()));
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn only_writable_loader_persists_body_tracking_migration() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.json");
        save_session_to_disk(&SessionConfig::default(), &path).unwrap();
        let original = fs::read(&path).unwrap();

        assert!(
            ServerSessionManager::read_only(&path)
                .session()
                .body_tracking_turned_on
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        ServerSessionManager::new(Some(path.clone()));
        let saved: SessionConfig = json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(saved.body_tracking_turned_on);
    }

    #[test]
    fn failed_save_does_not_mutate_in_memory_session_values() {
        let dir = tempfile::tempdir().unwrap();
        // Point session_path inside a non-existent subdirectory so save_session fails.
        let unwritable = dir.path().join("missing_dir").join("session.json");
        let mut manager =
            ServerSessionManager::from_config(SessionConfig::default(), Some(unwritable));
        let original_fps = manager.settings().video.preferred_fps;

        let err = manager.set_session_values(vec![PathValuePair {
            path: balvr_packets::parse_path("session_settings.video.preferred_fps").unwrap(),
            value: json::json!(original_fps + 18.0),
        }]);
        assert!(err.is_err());
        assert_eq!(manager.settings().video.preferred_fps, original_fps);
    }
}

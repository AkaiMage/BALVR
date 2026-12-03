//! On-the-fly Pico 4 / 4 Pro / 4 Enterprise compositor color saturation boost via root (`su`).
//!
//! Pico's VR compositor (`libpxrcompositor.so`) multiplies every frame by
//! `FinalCCM = OpticalCalibrationMatrix * color_mode_matrix` in linear RGB before hardware
//! framebuffer write. Stock Mode `2` ("Colorful") is an identity matrix and is unused by Pico's UI,
//! while Mode `0` is Eye Protection and Mode `1024` is Standard.
//!
//! When enabled and BALVR is resumed on a rooted Pico 4 / 4 Pro / 4E, this module:
//! 1. Saves the current `sdk_display_ColorMode` (e.g. `1024` Standard or `0` Eye Protection).
//! 2. Ensures Mode `2`'s `color_mode_matrix` in `ConfigurationService`'s `config.db` contains the
//!    configured linear-RGB Rec.709 saturation boost matrix (patching `config.db` via Android's
//!    `SQLiteDatabase` only when the matrix differs, leaving Eye Protection Mode `0` untouched).
//! 3. Switches `sdk_display_ColorMode` to `2` and spawns a lightweight PID watchdog so even a
//!    `SIGKILL` / crash restores the previous color mode.
//! 4. On pause / stop / destroy or when disabled in settings, kills the watchdog and restores the
//!    previous color mode.

use balvr_session::PicoColorBoostConfig;

#[cfg(target_os = "android")]
use balvr_common::{info, warn};
#[cfg(target_os = "android")]
use balvr_system_info::Platform;
#[cfg(target_os = "android")]
use std::{
    process::Command,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Default Rec.709 linear-RGB saturation boost factor (matches `colorful.txt` 1.35x preset).
#[cfg(any(target_os = "android", test))]
const DEFAULT_SATURATION_BOOST: f32 = 1.35;

/// Valid saturation boost range (clamped defensively).
#[cfg(any(target_os = "android", test))]
const MIN_SATURATION_BOOST: f32 = 1.0;
#[cfg(any(target_os = "android", test))]
const MAX_SATURATION_BOOST: f32 = 1.6;

/// Debounce delay for live slider drags before restarting `com.pvr.configuration`.
#[cfg(target_os = "android")]
const SLIDER_DEBOUNCE: Duration = Duration::from_millis(450);

/// Clamps and rounds the saturation boost to 2 decimal places so slider jitter doesn't trigger
/// redundant `config.db` patches.
#[cfg(any(target_os = "android", test))]
fn normalize_boost(boost: f32) -> f32 {
    let clamped = if boost.is_finite() {
        boost.clamp(MIN_SATURATION_BOOST, MAX_SATURATION_BOOST)
    } else {
        DEFAULT_SATURATION_BOOST
    };
    (clamped * 100.0).round() / 100.0
}

/// Computes the column-major 3x3 linear-RGB Rec.709 saturation boost matrix (`glUniformMatrix3fv`
/// order) as a 9-float CSV string for Pico's `color_mode_matrix`.
#[cfg(any(target_os = "android", test))]
fn saturation_matrix_csv(boost: f32) -> String {
    const LR: f32 = 0.2126;
    const LG: f32 = 0.7152;
    const LB: f32 = 0.0722;
    let k = 1.0 - boost;
    format!(
        "{:.5},{:.5},{:.5},{:.5},{:.5},{:.5},{:.5},{:.5},{:.5}",
        k * LR + boost,
        k * LR,
        k * LR,
        k * LG,
        k * LG + boost,
        k * LG,
        k * LB,
        k * LB,
        k * LB + boost,
    )
}

#[cfg(any(target_os = "android", test))]
fn serialize_persisted_config(boost: Option<f32>) -> String {
    match boost {
        Some(s) => format!("on:{:.2}\n", normalize_boost(s)),
        None => "off\n".to_owned(),
    }
}

#[cfg(any(target_os = "android", test))]
fn parse_persisted_config(text: &str) -> Option<Option<f32>> {
    let trimmed = text.trim();
    if trimmed == "off" {
        return Some(None);
    }
    if let Some(val) = trimmed.strip_prefix("on:")
        && let Ok(parsed) = val.parse::<f32>()
    {
        return Some(Some(normalize_boost(parsed)));
    }
    None
}

/// Parses a `Result: Parcel(...)` UTF-16LE string returned by `service call ConfigurationService 1`.
/// Handles both single-line (`Result: Parcel(00000000 00000001 00000032 '...')`) and multi-line
/// (`0x00000000: ...`) formats.
#[cfg(any(target_os = "android", test))]
fn parse_binder_string16(output: &str) -> Option<String> {
    let mut words = Vec::new();
    for line in output.lines() {
        let hex_part = line.split('\'').next().unwrap_or(line);
        let body = if let Some((_, after_paren)) = hex_part.split_once('(') {
            after_paren
        } else if let Some((_, after_colon)) = hex_part.split_once(':') {
            after_colon
        } else {
            continue;
        };
        for token in body.split_whitespace() {
            let clean = token.trim_end_matches(')');
            if clean.len() == 8
                && let Ok(word) = u32::from_str_radix(clean, 16)
            {
                words.push(word);
            }
        }
    }

    // Word 0 is the Binder exception code (0 = no exception); word 1 is UTF-16 code unit length.
    if words.len() < 2 || words[0] != 0 {
        return None;
    }
    let char_len = words[1] as usize;
    if char_len == 0 || char_len > 1024 {
        return None;
    }

    let mut units = Vec::with_capacity(char_len);
    for &word in &words[2..] {
        if units.len() < char_len {
            units.push((word & 0xffff) as u16);
        }
        if units.len() < char_len {
            units.push(((word >> 16) & 0xffff) as u16);
        }
    }
    if units.len() < char_len {
        return None;
    }
    String::from_utf16(&units).ok()
}

/// Notifies the Pico color profile controller that the Android activity resumed or paused.
#[cfg(target_os = "android")]
pub fn set_activity_resumed(resumed: bool) {
    controller().set_resumed(resumed);
}

/// Updates the configured Pico color boost (e.g. from server `StreamingStarted` / `RealTimeConfig`).
/// Persisted locally on the headset so the next app launch uses the same setting in the lobby.
pub fn set_config(config: Option<PicoColorBoostConfig>) {
    #[cfg(target_os = "android")]
    {
        let boost = config.map(|c| normalize_boost(c.saturation_boost));
        controller().set_config(boost);
    }
    #[cfg(not(target_os = "android"))]
    let _ = config;
}

/// Restores the previous color mode and stops the background worker cleanly.
#[cfg(target_os = "android")]
pub fn shutdown() {
    if let Some(ctrl) = CONTROLLER.get() {
        ctrl.shutdown();
    }
}

#[cfg(target_os = "android")]
const CONFIG_DB_PATH: &str = "/data/user_de/0/com.pvr.configuration/databases/config.db";

#[cfg(target_os = "android")]
enum WorkerCmd {
    SetResumed(bool),
    SetConfig(Option<f32>),
    Shutdown,
}

#[cfg(target_os = "android")]
static CONTROLLER: OnceLock<Controller> = OnceLock::new();

#[cfg(target_os = "android")]
fn controller() -> &'static Controller {
    CONTROLLER.get_or_init(Controller::new)
}

#[cfg(target_os = "android")]
struct Controller {
    eligible: bool,
    want_resumed: Arc<AtomicBool>,
    inner: Mutex<Option<WorkerHandle>>,
}

#[cfg(target_os = "android")]
struct WorkerHandle {
    tx: Sender<WorkerCmd>,
    worker: JoinHandle<()>,
}

#[cfg(target_os = "android")]
impl Controller {
    fn new() -> Self {
        let platform = balvr_system_info::platform(None, None);
        let eligible = matches!(
            platform,
            Platform::Pico4 | Platform::Pico4Pro | Platform::Pico4Enterprise
        );
        Self {
            eligible,
            want_resumed: Arc::new(AtomicBool::new(false)),
            inner: Mutex::new(None),
        }
    }

    fn ensure_started<'a>(
        &self,
        guard: &'a mut Option<WorkerHandle>,
    ) -> Option<&'a Sender<WorkerCmd>> {
        if !self.eligible {
            return None;
        }
        if guard.is_none() {
            let (tx, rx) = mpsc::channel();
            let want_resumed = Arc::clone(&self.want_resumed);
            if let Ok(worker) = thread::Builder::new()
                .name("pico-color-profile".into())
                .spawn(move || worker_loop(rx, want_resumed))
            {
                *guard = Some(WorkerHandle { tx, worker });
            }
        }
        guard.as_ref().map(|h| &h.tx)
    }

    fn set_resumed(&self, resumed: bool) {
        if !self.eligible {
            return;
        }
        self.want_resumed.store(resumed, Ordering::Release);
        let mut guard = self.inner.lock().unwrap();
        if let Some(tx) = self.ensure_started(&mut guard) {
            let _ = tx.send(WorkerCmd::SetResumed(resumed));
        }
    }

    fn set_config(&self, boost: Option<f32>) {
        if !self.eligible {
            return;
        }
        let mut guard = self.inner.lock().unwrap();
        if let Some(tx) = self.ensure_started(&mut guard) {
            let _ = tx.send(WorkerCmd::SetConfig(boost));
        }
    }

    fn shutdown(&self) {
        self.want_resumed.store(false, Ordering::Release);
        let handle = self.inner.lock().unwrap().take();
        if let Some(handle) = handle {
            let _ = handle.tx.send(WorkerCmd::Shutdown);
            let _ = handle.worker.join();
        }
    }
}

#[cfg(target_os = "android")]
fn worker_loop(rx: mpsc::Receiver<WorkerCmd>, want_resumed: Arc<AtomicBool>) {
    let mut state = WorkerState::new(want_resumed);
    let mut pending_config_at: Option<Instant> = None;

    loop {
        let cmd = if let Some(deadline) = pending_config_at {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(cmd) => Some(cmd),
                Err(RecvTimeoutError::Timeout) => {
                    pending_config_at = None;
                    state.reconcile();
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(cmd) => Some(cmd),
                Err(_) => break,
            }
        };

        let Some(cmd) = cmd else {
            continue;
        };

        match cmd {
            WorkerCmd::SetResumed(resumed) => {
                state.resumed = resumed;
                pending_config_at = None;
                state.reconcile();
            }
            WorkerCmd::SetConfig(boost) => {
                let changed = state.configured_boost != boost;
                state.configured_boost = boost;
                if changed {
                    state.persist_config();
                }
                if boost.is_none() || !matches!(state.state, ColorBoostState::Active { .. }) {
                    // Turning OFF or enabling from OFF: apply immediately.
                    pending_config_at = None;
                    state.reconcile();
                } else if changed {
                    // Live slider drag while already active: debounce so we only patch config.db once.
                    pending_config_at = Some(Instant::now() + SLIDER_DEBOUNCE);
                }
            }
            WorkerCmd::Shutdown => {
                state.resumed = false;
                state.restore();
                break;
            }
        }
    }
}

#[cfg(target_os = "android")]
enum ColorBoostState {
    Inactive { saved_prev_mode: Option<String> },
    Active { boost: f32, prev_mode: String },
    Disabled,
}

#[cfg(target_os = "android")]
struct WorkerState {
    want_resumed: Arc<AtomicBool>,
    resumed: bool,
    configured_boost: Option<f32>,
    state: ColorBoostState,
    cache_dir: Option<String>,
    files_dir: Option<String>,
}

#[cfg(target_os = "android")]
impl WorkerState {
    fn new(want_resumed: Arc<AtomicBool>) -> Self {
        let cache_dir = get_app_dir("getCacheDir").ok();
        let files_dir = get_app_dir("getFilesDir").ok();
        let configured_boost = files_dir
            .as_deref()
            .and_then(|dir| std::fs::read_to_string(format!("{dir}/pico_color_boost.txt")).ok())
            .and_then(|text| parse_persisted_config(&text))
            .unwrap_or(Some(DEFAULT_SATURATION_BOOST));

        Self {
            want_resumed,
            resumed: false,
            configured_boost,
            state: ColorBoostState::Inactive {
                saved_prev_mode: None,
            },
            cache_dir,
            files_dir,
        }
    }

    fn persist_config(&self) {
        let Some(files_dir) = &self.files_dir else {
            return;
        };
        let path = format!("{files_dir}/pico_color_boost.txt");
        if let Err(error) = std::fs::write(&path, serialize_persisted_config(self.configured_boost))
        {
            warn!("Pico color profile: failed to persist config ({error})");
        }
    }

    fn watchdog_pidfile(&self) -> Option<String> {
        self.cache_dir
            .as_ref()
            .map(|dir| format!("{dir}/pxr_color_watchdog.pid"))
    }

    fn reconcile(&mut self) {
        let desired = if self.resumed {
            self.configured_boost
        } else {
            None
        };

        let applied = match &self.state {
            ColorBoostState::Active { boost, .. } => Some(*boost),
            ColorBoostState::Inactive { .. } | ColorBoostState::Disabled => None,
        };
        if desired == applied {
            return;
        }

        match desired {
            None => self.restore(),
            Some(boost) => self.apply(boost),
        }
    }

    /// Leaves `Active` (killing any running watchdog), restores `prev_mode` on the display,
    /// and transitions to either `Inactive` or `Disabled`.
    fn deactivate(&mut self, prev_mode: String, disable: bool) {
        if matches!(self.state, ColorBoostState::Active { .. }) {
            self.kill_watchdog();
        }
        if let Err(error) = set_color_mode(&prev_mode) {
            warn!("Pico color profile: failed to restore mode {prev_mode} ({error})");
        } else {
            info!("Pico color profile restored to mode {prev_mode}");
        }
        self.state = if disable {
            ColorBoostState::Disabled
        } else {
            ColorBoostState::Inactive {
                saved_prev_mode: Some(prev_mode),
            }
        };
    }

    fn apply(&mut self, boost: f32) {
        if matches!(self.state, ColorBoostState::Disabled)
            || !self.want_resumed.load(Ordering::Acquire)
        {
            return;
        }

        let target_matrix = saturation_matrix_csv(boost);

        let (was_inactive, prev_mode) = match &self.state {
            ColorBoostState::Active { prev_mode, .. } => (false, prev_mode.clone()),
            ColorBoostState::Inactive { saved_prev_mode } => {
                let current_mode = match query_config_key("sdk_display_ColorMode") {
                    Ok(Some(mode)) => mode,
                    Ok(None) => {
                        warn!(
                            "Pico color profile: could not parse sdk_display_ColorMode; disabling"
                        );
                        self.state = ColorBoostState::Disabled;
                        return;
                    }
                    Err(error) => {
                        warn!(
                            "Pico color profile: root/ConfigurationService unavailable ({error}); disabling"
                        );
                        self.state = ColorBoostState::Disabled;
                        return;
                    }
                };

                let prev = if current_mode != "2" {
                    current_mode
                } else {
                    saved_prev_mode.clone().unwrap_or_else(|| "1024".to_owned())
                };

                if let Err(error) = set_color_mode("2") {
                    warn!("Pico color profile: failed to switch to Mode 2 ({error})");
                    self.state = ColorBoostState::Inactive {
                        saved_prev_mode: Some(prev),
                    };
                    return;
                }
                (true, prev)
            }
            ColorBoostState::Disabled => return,
        };

        let active_matrix = query_config_key("color_mode_matrix").ok().flatten();
        if active_matrix.as_deref() != Some(target_matrix.as_str()) {
            info!(
                "Pico color profile: updating Mode 2 matrix to {:.2}x in config.db",
                boost
            );
            match self.patch_mode2_matrix_and_reload(&target_matrix) {
                Ok(()) => {
                    // Re-check whether the user paused while ConfigurationService was restarting.
                    if !self.want_resumed.load(Ordering::Acquire) {
                        self.deactivate(prev_mode, false);
                        return;
                    }
                    // Bounce 1024 -> 2 so libpxrcompositor reloads the patched Mode 2 matrix.
                    let _ = set_color_mode("1024");
                    thread::sleep(Duration::from_millis(150));
                    if let Err(error) = set_color_mode("2") {
                        warn!(
                            "Pico color profile: failed to re-apply Mode 2 after reload ({error})"
                        );
                        self.deactivate(prev_mode, false);
                        return;
                    }
                }
                Err(error) => {
                    warn!("Pico color profile: failed to patch Mode 2 matrix ({error}); restoring");
                    self.deactivate(prev_mode, true);
                    return;
                }
            }
        }

        if was_inactive {
            self.spawn_watchdog(&prev_mode);
        }
        info!(
            "Pico color profile applied (Mode 2, {:.2}x saturation; saved previous mode={})",
            boost, prev_mode
        );
        self.state = ColorBoostState::Active { boost, prev_mode };
    }

    fn restore(&mut self) {
        if let ColorBoostState::Active { prev_mode, .. } = &self.state {
            let prev = prev_mode.clone();
            self.deactivate(prev, false);
        }
    }

    fn patch_mode2_matrix_and_reload(&self, target_matrix: &str) -> Result<(), String> {
        let cache_dir = self
            .cache_dir
            .as_deref()
            .ok_or_else(|| "could not resolve app cache dir".to_owned())?;
        let tmp_db = format!("{cache_dir}/pxr_config.db");

        // 1. Pre-create the temp file as BALVR so it has BALVR's exact UID/GID/SELinux label,
        //    then stream config.db into it via root so Android's SQLiteDatabase can open it.
        std::fs::File::create(&tmp_db)
            .map_err(|e| format!("failed to create staging db {tmp_db}: {e}"))?;
        let stage_script = format!("set -e; cat '{CONFIG_DB_PATH}' > '{tmp_db}'");
        run_su(&stage_script)?;

        // 2. Patch ONLY Mode 2's color_mode_matrix rows via Android's built-in SQLiteDatabase.
        let sql = format!(
            "UPDATE MultipleRuleBean \
             SET RESULT_VALUE = '{target_matrix}' \
             WHERE SUB_KEY = 'display_pattern' \
               AND SUB_KEY1 = 'sdk_display_ColorMode' \
               AND SUB_VALUE1 = '2' \
               AND RESULT_KEY = 'color_mode_matrix'"
        );
        let patch_result = exec_sqlite_update(&tmp_db, &sql);
        if let Err(error) = patch_result {
            let _ = std::fs::remove_file(&tmp_db);
            return Err(error);
        }

        // 3. Stop com.pvr.configuration, atomically replace config.db with preserved perms/SELinux,
        //    and let Android respawn ConfigurationService so it reloads the updated DB.
        let install_script = format!(
            "set -e; \
             PID=$(pidof com.pvr.configuration 2>/dev/null || true); \
             if [ -n \"$PID\" ]; then kill \"$PID\" 2>/dev/null || true; sleep 0.2; fi; \
             cp '{tmp_db}' '{CONFIG_DB_PATH}.balvr.tmp'; \
             chown system:system '{CONFIG_DB_PATH}.balvr.tmp'; \
             chmod 660 '{CONFIG_DB_PATH}.balvr.tmp'; \
             chcon u:object_r:system_app_data_file:s0 '{CONFIG_DB_PATH}.balvr.tmp' 2>/dev/null || true; \
             mv -f '{CONFIG_DB_PATH}.balvr.tmp' '{CONFIG_DB_PATH}'; \
             rm -f '{CONFIG_DB_PATH}-journal' '{CONFIG_DB_PATH}-wal' '{CONFIG_DB_PATH}-shm' \
                   '{tmp_db}' '{tmp_db}-journal' '{tmp_db}-wal' '{tmp_db}-shm'"
        );
        run_su(&install_script)?;

        // 4. Wait for Android to respawn ConfigurationService (usually ~1-3s).
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            thread::sleep(Duration::from_millis(250));
            if let Ok(out) = run_su("service check ConfigurationService")
                && out.contains("found")
            {
                // Give ConfigurationService a brief moment to finish loading MultipleRuleBean.
                thread::sleep(Duration::from_millis(400));
                return Ok(());
            }
        }
        Err("timed out waiting for ConfigurationService to respawn".to_owned())
    }

    fn spawn_watchdog(&self, prev: &str) {
        let Some(pidfile) = self.watchdog_pidfile() else {
            return;
        };
        self.kill_watchdog();
        let balvr_pid = std::process::id();
        // Detached root watchdog: if BALVR dies unexpectedly (SIGKILL/crash), restore previous mode
        // only if Mode 2 is still active.
        let script = format!(
            "nohup sh -c '\
             echo $$ > \"{pidfile}\"; \
             while [ -d \"/proc/{balvr_pid}\" ]; do sleep 2; done; \
             cur=$(service call ConfigurationService 1 i32 0 s16 sdk_display_ColorMode s16 \"\" 2>/dev/null); \
             case \"$cur\" in \
               *00000032*) service call ConfigurationService 2 s16 com.picovr.settings i32 0 s16 \"sdk_display_ColorMode,{prev}\" s16 \"\" s16 \"\" i32 1 >/dev/null 2>&1 ;; \
             esac; \
             rm -f \"{pidfile}\"' </dev/null >/dev/null 2>&1 &"
        );
        if let Err(error) = run_su(&script) {
            warn!("Pico color profile: failed to spawn crash watchdog ({error})");
        }
    }

    fn kill_watchdog(&self) {
        let Some(pidfile) = self.watchdog_pidfile() else {
            return;
        };
        let script = format!(
            "if [ -f '{pidfile}' ]; then \
               WPID=$(cat '{pidfile}' 2>/dev/null || true); \
               [ -n \"$WPID\" ] && kill \"$WPID\" 2>/dev/null || true; \
               rm -f '{pidfile}'; \
             fi"
        );
        let _ = run_su(&script);
    }
}

#[cfg(target_os = "android")]
fn run_su(script: &str) -> Result<String, String> {
    let output = Command::new("su")
        .args(["-c", script])
        .output()
        .map_err(|e| format!("failed to run su: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "su exited with {} ({})",
            output.status,
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(target_os = "android")]
fn query_config_key(key: &str) -> Result<Option<String>, String> {
    let script = format!("service call ConfigurationService 1 i32 0 s16 {key} s16 \"\"");
    let stdout = run_su(&script)?;
    Ok(parse_binder_string16(&stdout))
}

#[cfg(target_os = "android")]
fn set_color_mode(mode: &str) -> Result<(), String> {
    // Only allow numeric mode strings (e.g. "0", "1", "2", "3", "1024").
    if !mode.bytes().all(|b| b.is_ascii_digit()) || mode.is_empty() {
        return Err(format!("invalid color mode '{mode}'"));
    }
    let script = format!(
        "service call ConfigurationService 2 s16 com.picovr.settings i32 0 s16 sdk_display_ColorMode,{mode} s16 \"\" s16 \"\" i32 1"
    );
    run_su(&script)?;
    Ok(())
}

#[cfg(target_os = "android")]
pub(crate) fn app_files_dir() -> Option<String> {
    get_app_dir("getFilesDir").ok()
}

#[cfg(not(target_os = "android"))]
pub(crate) fn app_files_dir() -> Option<String> {
    None
}

#[cfg(target_os = "android")]
fn get_app_dir(method: &str) -> Result<String, String> {
    use balvr_system_info::{context, vm};
    use jni::objects::{JObject, JString};
    use jni::refs::Reference;
    use jni::strings::JNIString;
    use jni::{errors::Result as JniResult, jni_sig, jni_str};

    let method_name = JNIString::from(method);
    vm().attach_current_thread(|env| {
        let dir = env
            .call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                &method_name,
                jni_sig!("()Ljava/io/File;"),
                &[],
            )?
            .l()?;
        let path = env
            .call_method(
                &dir,
                jni_str!("getAbsolutePath"),
                jni_sig!("()Ljava/lang/String;"),
                &[],
            )?
            .l()?;
        JniResult::Ok(env.cast_local::<JString>(path)?.to_string())
    })
    .map_err(|e| e.to_string())
}

#[cfg(target_os = "android")]
fn exec_sqlite_update(db_path: &str, sql: &str) -> Result<(), String> {
    use balvr_system_info::vm;
    use jni::objects::JObject;
    use jni::{errors::Result as JniResult, jni_sig, jni_str};

    vm().attach_current_thread(|env| {
        let path_jstr = env.new_string(db_path)?;
        let sql_jstr = env.new_string(sql)?;
        let sqlite_cls = env.find_class(jni_str!("android/database/sqlite/SQLiteDatabase"))?;
        let null_factory = JObject::null();
        let db = env
            .call_static_method(
                sqlite_cls,
                jni_str!("openDatabase"),
                jni_sig!(
                    "(Ljava/lang/String;Landroid/database/sqlite/SQLiteDatabase$CursorFactory;I)Landroid/database/sqlite/SQLiteDatabase;"
                ),
                &[(&path_jstr).into(), (&null_factory).into(), 0i32.into()],
            )?
            .l()?;

        let _ = env.call_method(
            &db,
            jni_str!("disableWriteAheadLogging"),
            jni_sig!("()V"),
            &[],
        );

        let exec_res = env.call_method(
            &db,
            jni_str!("execSQL"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[(&sql_jstr).into()],
        );

        let _ = env.call_method(&db, jni_str!("close"), jni_sig!("()V"), &[]);
        exec_res?;
        JniResult::Ok(())
    })
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturation_matrix_matches_colorful_preset() {
        assert_eq!(
            saturation_matrix_csv(1.35),
            "1.27559,-0.07441,-0.07441,-0.25032,1.09968,-0.25032,-0.02527,-0.02527,1.32473"
        );
        assert_eq!(
            saturation_matrix_csv(1.20),
            "1.15748,-0.04252,-0.04252,-0.14304,1.05696,-0.14304,-0.01444,-0.01444,1.18556"
        );
        assert_eq!(
            saturation_matrix_csv(1.30),
            "1.23622,-0.06378,-0.06378,-0.21456,1.08544,-0.21456,-0.02166,-0.02166,1.27834"
        );
        assert_eq!(
            saturation_matrix_csv(1.40),
            "1.31496,-0.08504,-0.08504,-0.28608,1.11392,-0.28608,-0.02888,-0.02888,1.37112"
        );
    }

    #[test]
    fn parses_binder_string16_mode_and_matrix() {
        let single_line_mode2 = "Result: Parcel(00000000 00000001 00000032  '........2...')";
        assert_eq!(
            parse_binder_string16(single_line_mode2).as_deref(),
            Some("2")
        );

        let single_line_mode0 = "Result: Parcel(00000000 00000001 00000030  '........0...')";
        assert_eq!(
            parse_binder_string16(single_line_mode0).as_deref(),
            Some("0")
        );

        let mode_parcel = "\
Result: Parcel(
  0x00000000: 00000000 00000004 00300031 00340032 '........1.0.2.4.'
  0x00000010: 00000000                            '....            ')";
        assert_eq!(parse_binder_string16(mode_parcel).as_deref(), Some("1024"));

        let matrix_parcel = "\
Result: Parcel(
  0x00000000: 00000000 00000023 002e0031 002c0030 '....#...1...0.,.'
  0x00000010: 002e0030 002c0030 002e0030 002c0030 '0...0.,.0...0.,.'
  0x00000020: 002e0030 002c0030 002e0031 002c0030 '0...0.,.1...0.,.'
  0x00000030: 002e0030 002c0030 002e0030 002c0030 '0...0.,.0...0.,.'
  0x00000040: 002e0030 002c0030 002e0031 00000030 '0...0.,.1...0...')";
        assert_eq!(
            parse_binder_string16(matrix_parcel).as_deref(),
            Some("1.0,0.0,0.0,0.0,1.0,0.0,0.0,0.0,1.0")
        );
    }

    #[test]
    fn persisted_config_roundtrip() {
        assert_eq!(
            parse_persisted_config(&serialize_persisted_config(None)),
            Some(None)
        );
        assert_eq!(
            parse_persisted_config(&serialize_persisted_config(Some(1.354))),
            Some(Some(1.35))
        );
        assert_eq!(
            parse_persisted_config(&serialize_persisted_config(Some(2.5))),
            Some(Some(1.6))
        );
        assert_eq!(
            parse_persisted_config(&serialize_persisted_config(Some(0.5))),
            Some(Some(1.0))
        );
    }
}

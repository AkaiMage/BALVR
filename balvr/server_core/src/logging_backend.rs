use crate::SESSION_MANAGER;
use balvr_common::{LogEntry, LogSeverity, log::LevelFilter};
use balvr_events::{Event, EventType};
use chrono::Local;
use fern::Dispatch;
use std::{fs, path::PathBuf, sync::LazyLock};
use tokio::sync::broadcast;

static CHANNEL_CAPACITY: usize = 256;
pub static EVENTS_SENDER: LazyLock<broadcast::Sender<Event>> =
    LazyLock::new(|| broadcast::channel(CHANNEL_CAPACITY).0);

/// Wraps an event with the current local time, as the log stream does.
pub fn timestamped_event(event_type: EventType) -> Event {
    Event {
        timestamp: Local::now().format("%H:%M:%S.%3f").to_string(),
        event_type,
    }
}

/// Fast path for structured `balvr_events::send_event` calls: bypasses the text logger's JSON
/// serialize -> fern format -> JSON deserialize round-trip and avoids writing empty 90 Hz
/// `[GRAPH]` / `[STATS]` lines to `session_log.txt`.
fn send_direct_event(event_type: EventType) {
    if matches!(event_type, EventType::GraphStatistics(_)) && EVENTS_SENDER.receiver_count() == 0 {
        return;
    }
    EVENTS_SENDER.send(timestamped_event(event_type)).ok();
}

pub fn init_logging(session_log_path: Option<PathBuf>, crash_log_path: Option<PathBuf>) {
    balvr_events::set_event_sink(send_direct_event);
    let debug_groups_config = SESSION_MANAGER
        .read()
        .settings()
        .extra
        .logging
        .debug_groups
        .clone();

    let mut log_dispatch = Dispatch::new()
        // Note: meta::target() is in the format <crate>::<module>
        .filter({
            let debug_groups_config = debug_groups_config.clone();
            move |meta| {
                !meta.target().starts_with("mdns_sd")
                    && (meta.level() <= LevelFilter::Info
                        || balvr_common::filter_debug_groups(meta.target(), &debug_groups_config))
            }
        })
        .format(move |out, message, record| {
            let maybe_event = format!("{message}");
            // Text that only looks like a serialized event is logged as plain text.
            let parsed_event = (maybe_event.starts_with('{') && maybe_event.ends_with('}'))
                .then(|| serde_json::from_str::<EventType>(&maybe_event).ok())
                .flatten();
            let event_type = if let Some(event_type) = parsed_event {
                event_type
            } else if record.level() == LevelFilter::Debug
                && balvr_common::is_enabled_debug_group(record.target(), &debug_groups_config)
            {
                EventType::DebugGroup {
                    group: record.target().to_string(),
                    message: message.to_string(),
                }
            } else {
                EventType::Log(LogEntry {
                    severity: LogSeverity::from_log_level(record.level()),
                    content: message.to_string(),
                })
            };
            let event = timestamped_event(event_type);
            out.finish(format_args!(
                "{} [{}] {}",
                event.timestamp,
                event.event_type_string(),
                event.message(),
            ));

            EVENTS_SENDER.send(event).ok();
        });

    if cfg!(debug_assertions) {
        log_dispatch = log_dispatch.level(LevelFilter::Debug)
    } else {
        log_dispatch = log_dispatch.level(LevelFilter::Info);
    }

    log_dispatch = if let Some(path) = session_log_path {
        log_dispatch.chain(
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(path)
                .unwrap(),
        )
    } else if cfg!(target_os = "linux") {
        // this sink is required to make sure all log gets processed and forwarded to the websocket
        log_dispatch.chain(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap(),
        )
    } else {
        log_dispatch.chain(std::io::stdout())
    };

    log_dispatch = if let Some(path) = crash_log_path {
        log_dispatch.chain(
            Dispatch::new()
                .level(LevelFilter::Error)
                .chain(fern::log_file(path).unwrap()),
        )
    } else if cfg!(target_os = "linux") {
        log_dispatch.chain(
            fs::OpenOptions::new()
                .write(true)
                .open("/dev/null")
                .unwrap(),
        )
    } else {
        log_dispatch.chain(std::io::stderr())
    };

    log_dispatch.apply().unwrap();

    fn popup_callback(title: &str, message: &str, severity: LogSeverity) {
        let level = match severity {
            LogSeverity::Error => rfd::MessageLevel::Error,
            LogSeverity::Warning => rfd::MessageLevel::Warning,
            LogSeverity::Info | LogSeverity::Debug => rfd::MessageLevel::Info,
        };

        rfd::MessageDialog::new()
            .set_title(title)
            .set_description(message)
            .set_level(level)
            .show();
    }
    balvr_common::set_popup_callback(popup_callback);

    balvr_common::set_panic_hook();
}

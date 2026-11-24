use crate::data_sources::PolledEvent;
use balvr_common::{LogEntry, LogSeverity, log::LevelFilter, parking_lot::Mutex};
use balvr_events::{Event, EventType};
use std::{
    io::Write,
    sync::{Arc, mpsc},
};

pub fn init_logging(event_sender: Option<mpsc::Sender<PolledEvent>>) {
    let event_sender = event_sender.map(|s| Arc::new(Mutex::new(s)));

    env_logger::Builder::new()
        .filter(Some("balvr_events"), LevelFilter::Off)
        .filter(Some("naga"), LevelFilter::Off)
        .filter(Some("ureq"), LevelFilter::Off)
        .filter(Some("wgpu_core"), LevelFilter::Off)
        .filter(Some("wgpu_hal"), LevelFilter::Off)
        .filter_level(if cfg!(debug_assertions) {
            LevelFilter::Debug
        } else {
            LevelFilter::Info
        })
        .format(move |f, record| {
            let timestamp = chrono::Local::now().format("%H:%M:%S.%3f").to_string();
            if let Some(event_sender) = &event_sender {
                let content = format!("{}", record.args());
                // GPUI probes the DXGI debug layer on startup. Without the SDK that
                // probe logs an empty-target error and a directx_devices warning.
                // Neither is a BALVR failure, and the error otherwise pops a toast.
                let dxgi_debug_probe = content.contains("0x887A002D")
                    || record
                        .module_path()
                        .is_some_and(|module| module.starts_with("gpui_windows::directx_devices"));
                if !dxgi_debug_probe {
                    event_sender
                        .lock()
                        .send(PolledEvent {
                            inner: Event {
                                timestamp: timestamp.clone(),
                                event_type: EventType::Log(LogEntry {
                                    severity: LogSeverity::from_log_level(record.level()),
                                    content,
                                }),
                            },
                            from_dashboard: true,
                        })
                        .ok();
                }
            }

            writeln!(
                f,
                "[{} {} {}] {}",
                timestamp,
                record.level(),
                record.module_path().unwrap_or_default(),
                record.args()
            )
        })
        .init();
}

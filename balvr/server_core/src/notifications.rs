//! Windows Toast Notification bridge for in-VR notification banners.
//!
//! Uses WinRT `UserNotificationListener` to watch for new Windows toast notifications (Discord,
//! Steam, system alerts, etc.) while a VR/Desktop session is streaming. Pre-existing notifications
//! present at stream start are marked seen so they never spam the user on connect.

use balvr_packets::VrNotification;

#[cfg(windows)]
enum WatcherState {
    Disabled,
    Seeding {
        listener: windows::UI::Notifications::Management::UserNotificationListener,
    },
    Watching {
        listener: windows::UI::Notifications::Management::UserNotificationListener,
        seen_ids: std::collections::HashSet<u32>,
    },
}

#[cfg(windows)]
pub struct NotificationWatcher {
    state: WatcherState,
    com_initialized: bool,
}

#[cfg(target_os = "linux")]
pub struct NotificationWatcher {
    rx: flume::Receiver<VrNotification>,
}

#[cfg(not(any(windows, target_os = "linux")))]
pub struct NotificationWatcher;

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(windows)]
impl NotificationWatcher {
    pub fn new() -> Self {
        use windows::UI::Notifications::Management::{
            UserNotificationListener, UserNotificationListenerAccessStatus,
        };
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

        let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let listener = UserNotificationListener::Current().ok().and_then(|l| {
            let status = l.RequestAccessAsync().ok()?.join().ok()?;
            if status == UserNotificationListenerAccessStatus::Allowed {
                balvr_common::info!("Windows toast notification listener active for VR banner");
                Some(l)
            } else {
                balvr_common::info!(
                    "Windows toast notification access not granted ({status:?}); VR toasts disabled"
                );
                None
            }
        });

        Self {
            state: match listener {
                Some(listener) => WatcherState::Seeding { listener },
                None => WatcherState::Disabled,
            },
            com_initialized,
        }
    }

    pub fn poll_new(&mut self) -> Vec<VrNotification> {
        use windows::UI::Notifications::{KnownNotificationBindings, NotificationKinds};

        let listener = match &self.state {
            WatcherState::Disabled => return Vec::new(),
            WatcherState::Seeding { listener } | WatcherState::Watching { listener, .. } => {
                listener
            }
        };
        let Ok(op) = listener.GetNotificationsAsync(NotificationKinds::Toast) else {
            return Vec::new();
        };
        let Ok(list) = op.join() else {
            return Vec::new();
        };
        let count = list.Size().unwrap_or(0);
        let mut out = Vec::new();
        let mut current_ids = std::collections::HashSet::with_capacity(count as usize);

        if matches!(self.state, WatcherState::Seeding { .. }) {
            for i in 0..count {
                if let Ok(notif) = list.GetAt(i)
                    && let Ok(id) = notif.Id()
                {
                    current_ids.insert(id);
                }
            }
            if let WatcherState::Seeding { listener } =
                std::mem::replace(&mut self.state, WatcherState::Disabled)
            {
                self.state = WatcherState::Watching {
                    listener,
                    seen_ids: current_ids,
                };
            }
            return out;
        }

        let WatcherState::Watching { seen_ids, .. } = &mut self.state else {
            return out;
        };

        for i in 0..count {
            let Ok(notif) = list.GetAt(i) else {
                continue;
            };
            let Ok(id) = notif.Id() else {
                continue;
            };
            current_ids.insert(id);
            if !seen_ids.insert(id) {
                continue;
            }

            let app = notif
                .AppInfo()
                .ok()
                .and_then(|info| info.DisplayInfo().ok())
                .and_then(|di| di.DisplayName().ok())
                .map(|s| truncate_chars(&s.to_string(), 28))
                .unwrap_or_else(|| "Notification".to_string());

            let mut texts = Vec::new();
            if let Ok(inner) = notif.Notification()
                && let Ok(visual) = inner.Visual()
                && let Ok(binding_name) = KnownNotificationBindings::ToastGeneric()
                && let Ok(binding) = visual.GetBinding(&binding_name)
                && let Ok(elements) = binding.GetTextElements()
            {
                let elem_count = elements.Size().unwrap_or(0);
                for j in 0..elem_count {
                    if let Ok(el) = elements.GetAt(j)
                        && let Ok(t) = el.Text()
                    {
                        let text = t.to_string();
                        if !text.trim().is_empty() {
                            texts.push(text);
                        }
                    }
                }
            }

            let title = texts
                .first()
                .map(|s| truncate_chars(s, 42))
                .unwrap_or_default();
            let body = texts
                .get(1..)
                .map(|rest| truncate_chars(&rest.join(" "), 56))
                .unwrap_or_default();

            if !title.is_empty() || !body.is_empty() {
                out.push(VrNotification { app, title, body });
            }
        }

        // Prune dismissed IDs so seen_ids stays bounded.
        seen_ids.retain(|id| current_ids.contains(id));
        out
    }
}

#[cfg(windows)]
impl Drop for NotificationWatcher {
    fn drop(&mut self) {
        if self.com_initialized {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

#[cfg(target_os = "linux")]
fn strip_simple_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
}

#[cfg(target_os = "linux")]
impl NotificationWatcher {
    pub fn new() -> Self {
        let (tx, rx) = flume::bounded(32);

        let _ = std::thread::Builder::new()
            .name("balvr-dbus-notif".to_string())
            .spawn(move || {
                use std::collections::HashMap;
                use zbus::{
                    blocking::{Connection, MessageIterator},
                    message::Type as MessageType,
                    zvariant::OwnedValue,
                };

                let conn = match Connection::session() {
                    Ok(c) => c,
                    Err(e) => {
                        balvr_common::info!(
                            "Linux D-Bus session bus unavailable ({e}); VR notifications disabled"
                        );
                        return;
                    }
                };

                let rules =
                    ["type='method_call',interface='org.freedesktop.Notifications',member='Notify'"];
                if let Err(e) = conn.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus.Monitoring"),
                    "BecomeMonitor",
                    &(&rules[..], 0u32),
                ) {
                    balvr_common::info!(
                        "Linux D-Bus notification monitor unavailable ({e}); VR notifications disabled"
                    );
                    return;
                }

                balvr_common::info!(
                    "Linux D-Bus org.freedesktop.Notifications monitor active for VR banner"
                );

                for msg_res in MessageIterator::from(&conn) {
                    let Ok(msg) = msg_res else {
                        break;
                    };
                    if msg.message_type() != MessageType::MethodCall {
                        continue;
                    }
                    let header = msg.header();
                    if header.interface().map(|i| i.as_str())
                        != Some("org.freedesktop.Notifications")
                        || header.member().map(|m| m.as_str()) != Some("Notify")
                    {
                        continue;
                    }
                    let Ok((app_name, _replaces_id, _app_icon, summary, body, _actions, _hints, _timeout)) =
                        msg.body().deserialize::<(
                            String,
                            u32,
                            String,
                            String,
                            String,
                            Vec<String>,
                            HashMap<String, OwnedValue>,
                            i32,
                        )>()
                    else {
                        continue;
                    };

                    let app = {
                        let clean = truncate_chars(&app_name, 28);
                        if clean.is_empty() {
                            "Notification".to_string()
                        } else {
                            clean
                        }
                    };
                    let title = truncate_chars(&strip_simple_markup(&summary), 42);
                    let body = truncate_chars(&strip_simple_markup(&body), 56);
                    if title.is_empty() && body.is_empty() {
                        continue;
                    }

                    match tx.try_send(VrNotification { app, title, body }) {
                        Ok(()) | Err(flume::TrySendError::Full(_)) => {}
                        Err(flume::TrySendError::Disconnected(_)) => break,
                    }
                }
            });

        Self { rx }
    }

    pub fn poll_new(&mut self) -> Vec<VrNotification> {
        self.rx.try_iter().collect()
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
impl NotificationWatcher {
    pub fn new() -> Self {
        Self
    }

    pub fn poll_new(&mut self) -> Vec<VrNotification> {
        Vec::new()
    }
}

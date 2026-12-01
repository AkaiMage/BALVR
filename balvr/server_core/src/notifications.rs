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

#[cfg(not(windows))]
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

#[cfg(not(windows))]
impl NotificationWatcher {
    pub fn new() -> Self {
        Self
    }

    pub fn poll_new(&mut self) -> Vec<VrNotification> {
        Vec::new()
    }
}

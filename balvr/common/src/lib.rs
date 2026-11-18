mod average;
mod c_api;
mod connection_result;
pub mod gaze;
pub mod inputs;
mod logging;
pub mod openxr_session;
mod primitives;
mod version;

use parking_lot::{Condvar, Mutex, RwLockWriteGuard};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

pub use anyhow;
pub use glam;
pub use log;
pub use parking_lot;
pub use semver;
pub use settings_schema;

pub use average::*;
pub use c_api::*;
pub use connection_result::*;
pub use inputs::*;
pub use log::{debug, error, info, warn};
pub use logging::*;
pub use primitives::*;
pub use version::*;

pub const BALVR_NAME: &str = "BALVR";

// Simple wrapper for AtomicBool when using Ordering::Relaxed. Deref cannot be implemented (cannot
// return local reference)
#[derive(Default)]
pub struct RelaxedAtomic(AtomicBool);

impl RelaxedAtomic {
    pub const fn new(initial_value: bool) -> Self {
        Self(AtomicBool::new(initial_value))
    }

    pub fn value(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    pub fn set(&self, value: bool) {
        self.0.store(value, Ordering::Relaxed);
    }
}

#[derive(PartialEq, Eq, Debug)]
pub enum LifecycleState {
    StartingUp,
    Idle,
    Resumed,
    ShuttingDown,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnectionState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Streaming,
    Disconnecting,
}

/// A one-shot signal. Once `notify` is called, every current and later `wait` returns, so a
/// notification sent before the waiter blocks is never lost and spurious wakeups are ignored.
#[derive(Default)]
pub struct OneShotNotifier {
    fired: Mutex<bool>,
    condvar: Condvar,
}

impl OneShotNotifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn notify(&self) {
        *self.fired.lock() = true;
        self.condvar.notify_all();
    }

    pub fn wait(&self) {
        let mut fired = self.fired.lock();
        while !*fired {
            self.condvar.wait(&mut fired);
        }
    }
}

/// Releases `guard` until `notifier` fires, then takes the write lock again.
pub fn wait_rwlock<T>(notifier: &OneShotNotifier, guard: &mut RwLockWriteGuard<'_, T>) {
    RwLockWriteGuard::unlocked(guard, || notifier.wait());
}

/// Join `handle` until `timeout`. A thread that is still running keeps the
/// process alive but no longer blocks the caller. Decode and input threads can
/// wait forever on a stuck GPU queue or an OpenXR call; the render thread has
/// to keep submitting frames instead of joining them.
pub fn join_or_detach(
    handle: std::thread::JoinHandle<()>,
    timeout: std::time::Duration,
    label: &str,
) {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = handle.join();
        let _ = sender.send(());
    });
    if receiver.recv_timeout(timeout).is_err() {
        error!("{label} did not stop within {timeout:?}; detaching it so rendering can continue");
    }
}

#[cfg(test)]
mod notifier_tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn notification_before_wait_is_not_lost() {
        let notifier = OneShotNotifier::new();
        notifier.notify();
        let (done, received) = mpsc::channel();
        let waiter = thread::spawn(move || {
            notifier.wait();
            done.send(()).unwrap();
        });

        received.recv_timeout(Duration::from_secs(2)).unwrap();
        waiter.join().unwrap();
    }
}

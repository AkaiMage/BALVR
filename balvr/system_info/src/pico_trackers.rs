//! PICO Motion Trackers connected to the headset, with where each is worn and its charge.
//!
//! Pico OS only serves the OpenXR motion tracker functions to apps it enables them for, and body
//! tracking does not say which trackers it uses. Pico's tracking service client is on the public
//! library list, so apps may load it and ask the service directly.

use balvr_common::{MotionTracker, MotionTrackerPosition, info};
use std::{
    ffi::{CStr, c_int, c_void},
    sync::LazyLock,
};

const LIBRARY: &CStr = c"libtrackingclient.pxr.so";

/// Tracker slots the service reports. Pico pairs at most three trackers.
const SLOTS: usize = 3;

/// One slot of `pvr::TrackingClient::getSwiftTrackerInfo` on Pico OS 5. Only the fields read
/// here are named; the layout was read off the library and checked against the service's logs.
#[repr(C)]
#[derive(Clone, Copy)]
struct TrackerInfo {
    connected: c_int,
    /// 1 to 3, the same in every call.
    id: c_int,
    /// Model, hardware version, serial and firmware, as C strings.
    _names: [u8; 0x23],
    /// 0 to `getSwiftTrackerMaxBattery`.
    battery: u8,
    _flags: [u8; 0x14],
    /// 0 until body tracking assigns it, then 1 for the left leg, 2 for the right and 3 for the
    /// waist.
    wear_position: c_int,
    _reserved: c_int,
}

const _: () = assert!(size_of::<TrackerInfo>() == 0x48);

type CreateClient = unsafe extern "C" fn() -> *mut c_void;
type GetSwiftTrackerInfo = unsafe extern "C" fn(*mut c_void, *mut [TrackerInfo; SLOTS]) -> c_int;
type GetSwiftTrackerMaxBattery = unsafe extern "C" fn(*mut c_void, *mut c_int) -> c_int;

struct TrackingClient {
    client: *mut c_void,
    get_swift_tracker_info: GetSwiftTrackerInfo,
    get_swift_tracker_max_battery: GetSwiftTrackerMaxBattery,
}

// The client is the library's process-wide singleton, and each call is a binder transaction
// guarded by the library's own lock.
unsafe impl Send for TrackingClient {}
unsafe impl Sync for TrackingClient {}

impl TrackingClient {
    fn load() -> Option<Self> {
        unsafe {
            // Never closed: the client lives as long as the process.
            let library = libc::dlopen(LIBRARY.as_ptr(), libc::RTLD_NOW);
            if library.is_null() {
                return None;
            }

            let symbol = |name: &CStr| {
                let symbol = libc::dlsym(library, name.as_ptr());
                (!symbol.is_null()).then_some(symbol)
            };
            let create_client = symbol(c"CreateClient")?;
            let get_swift_tracker_info = symbol(c"getSwiftTrackerInfo")?;
            let get_swift_tracker_max_battery = symbol(c"getSwiftTrackerMaxBattery")?;

            let client = std::mem::transmute::<*mut c_void, CreateClient>(create_client)();
            if client.is_null() {
                return None;
            }

            Some(Self {
                client,
                get_swift_tracker_info: std::mem::transmute::<*mut c_void, GetSwiftTrackerInfo>(
                    get_swift_tracker_info,
                ),
                get_swift_tracker_max_battery: std::mem::transmute::<
                    *mut c_void,
                    GetSwiftTrackerMaxBattery,
                >(get_swift_tracker_max_battery),
            })
        }
    }
}

static TRACKING_CLIENT: LazyLock<Option<TrackingClient>> = LazyLock::new(|| {
    let client = TrackingClient::load();
    if client.is_some() {
        info!("Pico tracking service client loaded, motion trackers are reported");
    }

    client
});

/// Connected PICO Motion Trackers, waist first, then left and right ankle, or `None` off Pico or
/// when the tracking service does not answer. Empty for the first moments after the first call,
/// while the client connects.
pub fn pico_motion_trackers() -> Option<Vec<MotionTracker>> {
    let client = TRACKING_CLIENT.as_ref()?;

    let mut slots = [TrackerInfo {
        connected: 0,
        id: 0,
        _names: [0; 0x23],
        battery: 0,
        _flags: [0; 0x14],
        wear_position: 0,
        _reserved: 0,
    }; SLOTS];
    if unsafe { (client.get_swift_tracker_info)(client.client, &mut slots) } != 0 {
        return None;
    }

    let mut max_battery = 0;
    let result = unsafe { (client.get_swift_tracker_max_battery)(client.client, &mut max_battery) };
    let max_battery = (result == 0 && max_battery > 0).then_some(max_battery as f32);

    let mut trackers = slots
        .iter()
        .filter(|slot| slot.connected == 1)
        .map(|slot| MotionTracker {
            position: match slot.wear_position {
                1 => MotionTrackerPosition::LeftAnkle,
                2 => MotionTrackerPosition::RightAnkle,
                3 => MotionTrackerPosition::Waist,
                _ => MotionTrackerPosition::Unknown,
            },
            battery: max_battery.map(|max| (slot.battery as f32 / max).clamp(0.0, 1.0)),
        })
        .collect::<Vec<_>>();
    trackers.sort_by_key(|tracker| tracker.position);

    Some(trackers)
}

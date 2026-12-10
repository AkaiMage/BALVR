//! The vsync grid the compositor is paced against.
//!
//! A free-running grid of ticks at the refresh interval, declared to SteamVR a fixed lead ahead of
//! each tick, with Present held until the tick after the one just declared. The grid does not
//! follow the frames: a frame that overran costs one frame rather than moving the schedule the
//! compositor hands the application.
//!
//! It lives here rather than in the driver because three separate places in the driver read or
//! write it, and a second copy of the rules on another platform would drift from this one.

use balvr_common::{error, parking_lot::Mutex};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// How far ahead of a tick the vsync is declared. A fixed time rather than a fraction of the
/// frame: declaring no headroom advertises none, and heavy applications fall to half the refresh
/// rate, while a lead inside the running start band Valve documents for direct mode drivers holds
/// at any refresh rate.
const RUNNING_START: Duration = Duration::from_micros(2000);

/// The refresh interval, in nanoseconds, kept where the announcer can read it without crossing
/// back into the driver on every tick. Written wherever the driver's settings are built, so it
/// tracks a refresh rate change the same way reading the setting each tick did.
static FRAME_INTERVAL_NS: AtomicU64 = AtomicU64::new(0);

struct AnnouncerHandle {
    exit: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

enum GridState {
    Idle,
    Primed {
        next_vsync: Instant,
    },
    Running {
        next_vsync: Instant,
        last_tick: Instant,
        skipped_vsyncs: u64,
    },
}

static ANNOUNCER: Mutex<Option<AnnouncerHandle>> = Mutex::new(None);
static GRID: Mutex<GridState> = Mutex::new(GridState::Idle);
static LAST_PACED_TICK: Mutex<Option<Instant>> = Mutex::new(None);

fn frame_interval() -> Duration {
    Duration::from_nanos(FRAME_INTERVAL_NS.load(Ordering::Relaxed))
}

#[cfg(windows)]
struct HighResTimer(Option<windows::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl HighResTimer {
    fn new() -> Self {
        use windows::{
            Win32::System::Threading::{
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, TIMER_ALL_ACCESS,
            },
            core::PCWSTR,
        };
        let handle = unsafe {
            CreateWaitableTimerExW(
                None,
                PCWSTR::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
        }
        .ok();
        Self(handle)
    }

    fn sleep(&self, dur: Duration) {
        use windows::Win32::System::Threading::{
            INFINITE, SetWaitableTimerEx, WaitForSingleObject,
        };
        if dur.is_zero() {
            return;
        }
        if let Some(handle) = self.0 {
            // Negative due time is relative, in 100-nanosecond intervals.
            let ticks_100ns = (dur.as_nanos() / 100).max(1).min(i64::MAX as u128) as i64;
            let due_time = -ticks_100ns;
            let ok =
                unsafe { SetWaitableTimerEx(handle, &due_time, 0, None, None, None, 0) }.is_ok();
            if ok {
                unsafe {
                    WaitForSingleObject(handle, INFINITE);
                }
                return;
            }
        }
        thread::sleep(dur);
    }
}

#[cfg(windows)]
impl Drop for HighResTimer {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
thread_local! {
    static VSYNC_TIMER: HighResTimer = HighResTimer::new();
}

fn sleep_precise(dur: Duration) {
    if dur.is_zero() {
        return;
    }
    #[cfg(windows)]
    {
        VSYNC_TIMER.with(|timer| timer.sleep(dur));
    }
    #[cfg(target_os = "linux")]
    {
        // Linux's default timer slack (50-200us) plus C-state wake latency causes nanosleep to
        // overshoot by 0.3-1.5ms. Request 1ns timer slack once per thread, sleep until 200us
        // before the deadline, and spin the final 200us for sub-10us vsync pacing.
        thread_local! {
            static SLACK_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        SLACK_SET.with(|set| {
            if !set.get() {
                unsafe {
                    libc::prctl(libc::PR_SET_TIMERSLACK, 1 as libc::c_ulong, 0, 0, 0);
                }
                set.set(true);
            }
        });
        let target = Instant::now() + dur;
        const SPIN_GUARD: Duration = Duration::from_micros(200);
        if dur > SPIN_GUARD {
            thread::sleep(dur - SPIN_GUARD);
        }
        while Instant::now() < target {
            std::hint::spin_loop();
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        thread::sleep(dur);
    }
}

/// Called wherever the driver's settings are built, so the grid runs at the rate the driver was
/// told about.
pub fn set_refresh_rate(refresh_rate: f32) {
    if refresh_rate <= 0. {
        return;
    }

    FRAME_INTERVAL_NS.store((1e9 / refresh_rate as f64) as u64, Ordering::Relaxed);
}

fn announcer_loop(exit: Arc<AtomicBool>) {
    *GRID.lock() = GridState::Primed {
        next_vsync: Instant::now() + frame_interval(),
    };

    while !exit.load(Ordering::Relaxed) {
        let interval = frame_interval();

        let next = match *GRID.lock() {
            GridState::Primed { next_vsync } | GridState::Running { next_vsync, .. } => next_vsync,
            GridState::Idle => break,
        };

        // Wake a lead before the tick and declare the vsync at that announce point, so releasing
        // WaitGetPoses and predicting poses both start ahead of the real deadline.
        let announce = next - RUNNING_START;
        let before = Instant::now();
        if announce > before {
            sleep_precise(announce - before);
        }

        if exit.load(Ordering::Relaxed) {
            break;
        }

        // Signed, and negative once the sleep overshoots, which reads as the vsync having just
        // passed. That is what absorbs wake jitter instead of letting it accumulate.
        let now = Instant::now();
        let offset = if announce >= now {
            (announce - now).as_secs_f64()
        } else {
            -((now - announce).as_secs_f64())
        };

        unsafe { crate::SendVSync(offset) };

        // Advance along the grid, losing whole ticks that were missed rather than accumulating
        // debt and snapping.
        let mut grid = GRID.lock();
        let prev_skipped = match *grid {
            GridState::Running { skipped_vsyncs, .. } => skipped_vsyncs,
            GridState::Primed { .. } | GridState::Idle => 0,
        };
        let mut next_vsync = next + interval;
        let mut skipped_vsyncs = prev_skipped;
        let now = Instant::now();
        while next_vsync <= now {
            next_vsync += interval;
            skipped_vsyncs += 1;
        }

        // Phase-lock the Linux vsync grid to StatisticsManager's client-steered VSync phase
        // (matching Windows WaitForVSync), clamped to +/-250us per tick so SteamVR's running-start
        // predictor never sees a step discontinuity while smoothly eliminating scanout-edge stutter.
        let steered_dur = crate::SERVER_CORE_CONTEXT
            .read()
            .as_ref()
            .and_then(|ctx| ctx.duration_until_next_vsync());
        if let Some(dur) = steered_dur {
            let steered_next = Instant::now() + dur;
            let interval_ns = interval.as_nanos() as i128;
            let raw_err_ns = if steered_next >= next_vsync {
                (steered_next - next_vsync).as_nanos() as i128
            } else {
                -((next_vsync - steered_next).as_nanos() as i128)
            };
            // Wrap phase error into (-interval/2, +interval/2].
            let half = interval_ns / 2;
            let mut err_ns = raw_err_ns % interval_ns;
            if err_ns > half {
                err_ns -= interval_ns;
            } else if err_ns <= -half {
                err_ns += interval_ns;
            }
            const MAX_SLEW_NS: i128 = 250_000; // 0.25 ms/frame
            let slew_ns = err_ns.clamp(-MAX_SLEW_NS, MAX_SLEW_NS);
            if slew_ns > 0 {
                next_vsync += Duration::from_nanos(slew_ns as u64);
            } else if slew_ns < 0 {
                let sub = Duration::from_nanos((-slew_ns) as u64);
                if let Some(earlier) = next_vsync.checked_sub(sub)
                    && earlier > now
                {
                    next_vsync = earlier;
                }
            }
        }

        *grid = GridState::Running {
            next_vsync,
            last_tick: next,
            skipped_vsyncs,
        };
    }

    *GRID.lock() = GridState::Idle;
}

#[unsafe(export_name = "StartVsyncAnnouncer")]
extern "C" fn start_vsync_announcer() {
    let mut announcer = ANNOUNCER.lock();
    if announcer.is_some() {
        return;
    }

    if FRAME_INTERVAL_NS.load(Ordering::Relaxed) == 0 {
        error!("Vsync announcer started before a refresh rate was set; not pacing.");
        return;
    }

    let exit = Arc::new(AtomicBool::new(false));
    let thread_exit = Arc::clone(&exit);
    *announcer = Some(AnnouncerHandle {
        exit,
        thread: thread::spawn(move || announcer_loop(thread_exit)),
    });
}

#[unsafe(export_name = "StopVsyncAnnouncer")]
extern "C" fn stop_vsync_announcer() {
    let handle = ANNOUNCER.lock().take();
    if let Some(handle) = handle {
        handle.exit.store(true, Ordering::Relaxed);
        handle.thread.join().ok();
    }
}

/// Holds the presenting thread until the tick after the one just declared, plus whatever extra
/// frames SteamVR asked to be throttled by.
///
/// Pacing here rather than owning the vsync declaration is what keeps a slow frame costing one
/// frame: the announcer fires on the grid whatever happens on this thread. Without the hold the
/// compositor free-runs at encode speed and floods the client's decoder.
#[unsafe(export_name = "PaceAfterPresent")]
extern "C" fn pace_after_present(throttle_frames: u32) {
    if !balvr_server_core::cached_enforce_server_frame_pacing() && throttle_frames == 0 {
        thread::yield_now();
        return;
    }

    let interval = frame_interval();

    let GridState::Running { last_tick, .. } = *GRID.lock() else {
        // No tick has been declared yet, so there is no grid position to measure from.
        sleep_precise(interval);
        return;
    };

    // If a frame ran slightly past the next announce tick, last_tick has already advanced by >1
    // interval since our previous PaceAfterPresent: release immediately rather than sleeping an
    // entire extra frame and causing a stutter.
    {
        let mut prev = LAST_PACED_TICK.lock();
        if let Some(prev_tick) = *prev
            && throttle_frames == 0
            && last_tick > prev_tick + interval + interval / 2
        {
            *prev = Some(last_tick);
            return;
        }
        *prev = Some(last_tick);
    }

    let until = (last_tick + interval * (1 + throttle_frames))
        .checked_sub(RUNNING_START)
        .unwrap_or(last_tick + interval * (1 + throttle_frames));
    let now = Instant::now();
    if until > now {
        sleep_precise(until - now);
    }
}

/// Reads and clears the skipped tick count.
#[unsafe(export_name = "TakeSkippedVsyncs")]
extern "C" fn take_skipped_vsyncs() -> u32 {
    let mut grid = GRID.lock();
    if let GridState::Running {
        ref mut skipped_vsyncs,
        ..
    } = *grid
    {
        let skipped = *skipped_vsyncs;
        *skipped_vsyncs = 0;
        skipped.min(u32::MAX as u64) as u32
    } else {
        0
    }
}

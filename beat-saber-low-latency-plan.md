# Beat Saber Expert+ / Low-Latency Optimization Plan (BALVR + Pico 4 Enterprise)

Goal: bring Beat Saber tracking accuracy, swing-reversal stability, visual latency, and audio sync on BALVR + Pico 4 Enterprise as close as possible to wired PCVR (Vive Pro) and standalone (Quest 3) so Expert+ and Faster Song maps play cleanly without swing overshoot or rhythm drift.

## 1. Fix Pico controller velocity probe & lever-arm kinematics

- [x] **Fix Pico / Vive finite-difference velocity probe and missing `pose_offset` lever-arm velocity**
  - **Where:** `balvr/client_openxr/src/interaction.rs` (`get_head_data`, `get_hand_data`), `balvr/client_openxr/src/stream.rs`, `balvr/server_openvr/src/tracking.rs`
  - **Problems:**
    - On Pico / Vive, `get_hand_data` and `get_head_data` discard OpenXR's `XrSpaceVelocity` and finite-difference `locate(now)` against `locate(now + total_prediction_offset)` (~40–60+ ms ahead). Pico's OpenXR runtime clamps/damps controller prediction well before 50 ms (and on frame 0 `total_prediction_offset == 0`, falling back to the broken `XrSpaceVelocity`), producing distorted/attenuated/phase-lagged velocities before the PC server predicts again.
    - `get_hand_data` applies Pico's ~3.6 cm `hand_source.pose_offset` (`(-0.01, -0.035, 0.0)`) to `pose`, but leaves `linear_velocity` at the un-offset grip origin — missing the rigid-body lever-arm term $\omega \times (R \cdot p_{\text{offset}})$ (~0.72 m/s error at 20 rad/s wrist flicks → ~3 cm positional error over 45 ms).
    - `get_hand_data` reads `velocity.linear_velocity` / `angular_velocity` without checking `XrSpaceVelocityFlags::{LINEAR_VALID, ANGULAR_VALID}`.
    - `offset_controller_motion` in `server_openvr/src/tracking.rs` transforms `angular_velocity` into device-local space using `motion.pose.orientation` before `pose_offset.orientation` is applied.
  - **Fix:**
    - Replace the 40–60 ms `future_time` velocity probe with a fixed short `VELOCITY_PROBE_DT = 5 ms` probe (`now + 5 ms`) and shortest-arc normalized quaternion differentiation (`finite_difference_velocity`), working from frame 0 without hitting Pico's long-horizon prediction clamp.
    - Apply full rigid-body lever-arm velocity transformation (`apply_pose_offset`) to `hand_source.pose_offset` for all headsets.
    - Guard OpenXR `XrSpaceVelocity` reads with `LINEAR_VALID` / `ANGULAR_VALID`.
    - Use `(motion.pose * pose_offset).orientation.conjugate()` for device-local angular velocity in `server_openvr/src/tracking.rs`.

## 2. Damped / Beat-Saber-friendly controller prediction

- [x] **Add separate controller prediction scaling and acceleration/jerk-damped angular extrapolation**
  - **Where:** `balvr/common/src/primitives.rs`, `balvr/session/src/settings.rs`, `balvr/server_core/src/tracking/mod.rs`, `balvr/server_core/src/lib.rs`, `balvr/server_openvr/src/tracking.rs`, `balvr/server_openvr/src/lib.rs`, `balvr/server_openvr/src/openxr_session.rs`
  - **Problem:** Controllers are currently extrapolated linearly (`q * exp(ω * dt)`) over the full head motion-to-photon latency (~35–55 ms). Because acceleration error grows as $\frac{1}{2}\alpha t^2$, fast Expert+ wrist reversals (150–400 rad/s²) overshoot wildly ("swing bug").
  - **Fix:**
    - Added 3 real-time controller settings in `ControllersConfig`: `prediction_scale` (default `1.0`, `0.0–1.2`), `max_prediction_ms` (tuned default `65 ms`, `0–100 ms`), and `swing_reversal_damping` (tuned default `0.9`, `0.0–1.0`).
    - Added `TrackingManager::get_device_acceleration` to estimate short-window (6–30 ms lookback, clamped) STAGE-space linear & angular acceleration from the 270 Hz tracking history.
    - Added `DeviceMotion::predict_damped` (`damped_horizon`): keeps zero added lag on steady/accelerating swings (`a · v >= 0`), integrates constant deceleration clamped at zero velocity on braking/wrist reversals (`a · v < 0`) so predicted poses stop at the physical reversal apex instead of overshooting, and gently shortens tangent extrapolation on high transverse curvature (`a_perp`).
    - Wired damped controller prediction consistently into both Native OpenXR (`predict_controller_for_horizon`) and SteamVR (`predict_controller_for_steamvr`, matching SteamVR's linear extrapolation over `steamvr_pipeline_latency` to the same damped target pose) while leaving head prediction untouched.
  - **Tuning complete:** Validated via 270 Hz offline saber-tip simulation on multi-song Expert+ / Faster Song traces (see Section 6); updated defaults to `max_prediction_ms = 65 ms` and `swing_reversal_damping = 0.90` (`1.05 / 70 ms / 1.00` optimal on Pico 4 @ ~53 ms MTP).

## 2b. Hardware-accurate Native OpenXR controller `grip/pose` and `aim/pose`

- [x] **Stream un-offset OpenXR `grip/pose` and real `aim/pose` for Native OpenXR and strip SteamVR's `-11 cm` offset leak**
  - **Where:** `balvr/common/src/inputs.rs`, `balvr/common/src/openxr_session.rs`, `balvr/graphics/src/lib.rs`, `balvr/client_openxr/src/{interaction.rs, stream.rs}`, `balvr/server_core/src/tracking/mod.rs`, `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openxr/src/{protocol.rs, compositor.rs, runtime.rs}`
  - **Problems:**
    - `openxr_session.rs` applied SteamVR's default `left_controller_position_offset = [0, 0, -0.11]` (`-11 cm`) directly onto OpenXR `grip/pose`, pushing Beat Saber sabers and wrist pivot points 11 cm forward.
    - `client_openxr` only streamed `grip` after applying SteamVR's `get_controller_offset` (`RotY(+6°)*RotX(-6°)` + `(-1, -3.5, 0) cm` on Pico 4; `RotX(-15°)` on Quest), never streaming raw OpenXR `grip/pose` or `aim/pose`.
    - `server_openxr/src/runtime.rs` synthesized `aim/pose` with a hardcoded `-40°` X-rotation and zero position offset, pitching Beat Saber's `aim/pose` ~27° too low.
  - **Fix:**
    - Emit raw OpenXR `/input/grip/pose` (`HAND_*_OPENXR_GRIP_ID`) and real hardware `/input/aim/pose` (`HAND_*_OPENXR_AIM_ID`, with rigid-body lever-arm velocity from `raw_grip`) alongside `HAND_*_ID` (leaving SteamVR untouched).
    - Recenter and apply velocity cutoffs to all 4 new IDs in `TrackingManager`.
    - Strip SteamVR's `[0, 0, -0.11]` baseline in `openxr_session.rs` so Native OpenXR has zero default offset while still honoring explicit user offset deltas.
    - Forward hardware `aim` poses/velocities over `SessionSnapshot` + `ControllersMsg` (protocol v7) into `runtime.rs`, with a cleaner `-15°` / `-5.5 cm` fallback for older headset APKs.

## 3. Cut client video queue, wakeup & decode latency

- [x] **Add strict zero-buffer "drain-to-latest" decoder mode and event-driven per-eye wakeup**
  - **Where:** `balvr/client_core/src/video_decoder/{android.rs, image_queue.rs, mod.rs}`, `balvr/client_openxr/src/stream.rs`, `balvr/system_info/src/android.rs`, `balvr/session/src/settings.rs`
  - **Problems:**
    - VR `max_buffering_frames` slider was clamped to `min = 1.0`, and even at `0.0` `android.rs` ran the slow `0.90`-weight EMA and `ImageQueue::dequeue` popped at most 1 stale frame.
    - `VideoDecoderSource::wait_frame` (MediaCodec) and `StreamContext::render` (per-eye mode) both polled in `500 µs` sleep loops instead of waking via condvar when MediaCodec delivered an image.
    - MediaCodec's dequeue thread did not raise thread priority, and Android 11+ (API 30+) standard `low-latency = 1` was commented out even though XR2 / Pico 4 Enterprise supports it.
  - **Fix:**
    - Lowered VR `max_buffering_frames` slider `min` to `0.0` in `settings.rs`.
    - Added `ImageQueue::dequeue_latest` and wired `max_buffering_frames <= 0.0` in `android.rs` to drain directly to the single newest decoded frame immediately without EMA lag.
    - Added condvar wakeup (`frame_notify`) to MediaCodec `VideoDecoderSource::wait_frame` (replacing `500 µs` sleep polling) and pushed `QueuedImage` before notifying + invoking the frame callback outside the lock.
    - Added a shared generation-counted `FrameWakeup` condvar in `StreamContext::render` notified by both eye decoders so per-eye mode wakes with ~0 µs delay instead of polling every 500 µs.
    - Raised MediaCodec dequeue thread priority (`raise_thread_priority()`) and auto-enabled Android API 30+ `low-latency = 1` (alongside existing `vendor.qti-ext-dec-low-latency.enable = 1`, `priority = 0`, `operating-rate = i32::MAX`) with automatic retry without `low-latency` if a device rejects it.

## 4. OpenXR latest-sample controller freshness & exact `time` prediction

- [x] **Use newest 270 Hz controller sample and predict to exact requested `xrLocateSpace` time**
  - **Where:** `balvr/server_core/src/{tracking/mod.rs, lib.rs}`, `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openxr/src/{protocol.rs, compositor.rs, runtime.rs}`
  - **Problem:** `openxr_session::snapshot()` looked up controller motion at `HEAD_POSE_QUEUE`'s `stamp` instead of the latest 270 Hz controller sample, and `runtime.rs` ignored the `time` parameter in `xrLocateSpace` for action spaces.
  - **Fix:**
    - Added `get_latest_device_motion` in `TrackingManager` / `ServerCoreContext` so `openxr_session::snapshot()` always pulls the newest 270 Hz controller sample (`ctrl_stamp`), looks up acceleration at `ctrl_stamp`, and shortens the needed prediction horizon (`effective_controller_horizon`) whenever `ctrl_stamp` is fresher than `HEAD_POSE_QUEUE`'s `stamp`.
    - Added `snapshot_age_ns` and `latency_ns` to `ControllersMsg` (protocol v8) so `runtime.rs` tracks the exact OpenXR `controllers_target_time` each controller pose was predicted to.
    - Added `extrapolate_action_pose` in `SpaceKind::Action` (non-gaze) so `xrLocateSpace` shifts controller poses along their damped velocities to the exact `time` requested by the game (clamped to `±50 ms`, with safe pass-through on out-of-window timestamps).

## 5. Audio latency & Beat Saber settings tuning

- [x] **Lower USB audio latency defaults / add low-latency audio profile & document optimal Beat Saber settings**
  - **Where:** `balvr/session/src/{settings.rs, lib.rs}`, `balvr/audio/src/lib.rs`, `balvr/client_core/src/audio.rs`
  - **Problem:** Default `average_buffering_ms: 50` + `batch_ms: 10` (shared across USB and Wi-Fi), default multi-burst AAudio internal buffering, and per-callback `Vec<f32>` heap allocations yielded ~70–95 ms total audio latency (often 35–50 ms behind video).
  - **Fix:**
    - Split `GameAudioConfig::buffering` into per-link USB vs Wi-Fi (`wireless`) settings: USB defaults to `average_buffering_ms: 20 ms` and `batch_ms: 5 ms` (~35 ms less lag), while Wi-Fi keeps `50 ms / 10 ms` for wireless jitter absorption (wired into `Settings::for_link`, `DesktopSettings::for_link`, and the dashboard's USB/Wi-Fi toggle automatically).
    - Added zero-allocation `balvr_audio::fill_next_frame_batch` and used it directly inside Android AAudio's real-time `data_callback`.
    - Tuned Android AAudio's internal ring buffer (`set_buffer_size_in_frames`) down to `2 * frames_per_burst` (at least one callback batch), cutting hidden AudioFlinger buffering overhead while logging negotiated burst/buffer sizes.
  - **Recommended competitive Beat Saber settings on Pico 4 Enterprise (USB):**
    - Run Beat Saber via **native OpenXR** (`-vrmode openxr` with BALVR OpenXR runtime) to bypass SteamVR's compositor (`steamvr_pipeline_frames`).
    - Set **Video → Maximum buffering** (`max_buffering_frames`) to `0.0 frames` (enables strict zero-buffer drain-to-latest + client late-latching).
    - Disable **Video → Foveal chroma inset** during Beat Saber (the single largest latency toggle: `+15–20 ms`, mostly from PyroWave GPU decode pushing Pico client `render` from `1.4 ms` to `8–9.8 ms`).
    - Keep **USB + H.264 (CAVLC)** with **AMF Slices per frame `-1` (Default)** (`4` triggers AMF Error 4 and costs `+2.5–3 ms` encode). **VBAQ (`~0 ms`)**, **AMF Center bitrate priority (`~0–0.3 ms`)**, **AMF `Balanced` (`~0.5–1.5 ms`)**, and **`300–440 Mbps` (`+1.5–3 ms` vs 200 Mbps)** can stay ON permanently for VRChat quality without hurting Beat Saber.
    - Set **Headset → Performance level** CPU & GPU to **`Sustained High`** to lock 90 Hz without throttling.
    - Set **Headset → Controllers** prediction controls to `prediction_scale = 1.0–1.05`, `max_prediction_ms = 65–70 ms`, `swing_reversal_damping = 0.90–1.00` (live-tunable mid-song).
    - Keep USB audio at `15–20 ms` average buffering and `4–5 ms` batch size (or use wired PC headphones + Beat Saber's in-game Audio Latency slider matched to dashboard Total Latency).

## 6. Closed-loop VSync phase-lock, client late-latching & offline prediction tuning

- [x] **Add 270 Hz tracking trace recorder, offline saber-tip prediction tuner, per-stage latency logging, server VSync phase-lock, and zero-buffer client late-latching**
  - **Where:** `balvr/common/src/bin/tune_controller_prediction.rs`, `balvr/server_core/src/{tracking/mod.rs, statistics.rs}`, `balvr/client_core/src/video_decoder/{image_queue.rs, android.rs, pyrowave.rs, mod.rs}`, `balvr/client_openxr/src/stream.rs`, `balvr/session/src/settings.rs`, `balvr/server_openvr/src/tracking.rs`
  - **What was built & measured:**
    - Added real-time opt-in 270 Hz `tracking_trace.csv` recorder (`Extra -> Logging -> Record controller tracking trace`), offline 1.0 m saber-tip prediction grid-search CLI (`tune_controller_prediction`), and 5-second per-stage VR latency breakdown logging (`game / comp / enc / net / dec / dec_q / render / vsync`).
    - Added closed-loop server VSync phase steering (`StatisticsManager::steer_vsync_phase`, targeting `dec_q ≈ 2.5 ms` to absorb per-eye skew and jitter without idle queue dwell) paired with strict zero-buffer client late-latching (`StreamContext::render`, reserving `7.0 ms` render/compositor headroom while upgrading to newer matched pairs via `peek_latest_timestamp`).
    - Validated on Pico 4 Enterprise (USB, 90 Hz) clearing *Kasai Hardcores – Cycle Hit (Expert + Faster Song)*: total MTP dropped from **`83.8 ms` → `53.5 ms` in-song (`45.3 ms` menu)**, active saber-tip RMS error dropped **-39%** (`68.9 cm` → `42.2 cm`), and swing-reversal overshoot dropped **-78%** vs linear prediction (`+52.9 cm` → `+11.4 cm`).

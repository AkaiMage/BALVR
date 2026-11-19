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

- [ ] **Add separate controller prediction scaling and acceleration/jerk-damped angular extrapolation**
  - **Where:** `balvr/common/src/primitives.rs`, `balvr/session/src/settings.rs`, `balvr/server_core/src/tracking/mod.rs`, `balvr/server_openvr/src/lib.rs`, `balvr/server_openvr/src/openxr_session.rs`
  - **Problem:** Controllers are currently extrapolated linearly (`q * exp(ω * dt)`) over the full head motion-to-photon latency (~35–55 ms). Because acceleration error grows as $\frac{1}{2}\alpha t^2$, fast Expert+ wrist reversals (150–400 rad/s²) overshoot wildly ("swing bug").
  - **Plan:**
    - Expose real-time tunable controller prediction settings (e.g. controller prediction scale / max horizon in ms, plus optional swing-reversal / angular-acceleration damping).
    - Estimate short-window angular acceleration from the 270 Hz controller history in `TrackingManager` and damp excessive angular extrapolation when angular velocity is rapidly decelerating or reversing, while keeping steady-swing prediction responsive.
    - Keep head prediction unchanged so camera tracking stays rock-solid.

## 3. Cut client video queue, wakeup & decode latency

- [ ] **Add strict zero-buffer "drain-to-latest" decoder mode and event-driven per-eye wakeup**
  - **Where:** `balvr/client_core/src/video_decoder/android.rs`, `balvr/client_core/src/video_decoder/image_queue.rs`, `balvr/client_openxr/src/stream.rs`, `balvr/session/src/settings.rs`
  - **Problems:**
    - Default `max_buffering_frames: 2.0` with `buffering_history_weight: 0.90` lets 1–2 decoded frames (11–22 ms at 90 Hz) sit in `ImageQueue` before draining.
    - In per-eye mode, `stream.rs` polls decoders in a `500 µs` sleep loop instead of waking immediately on a condvar when MediaCodec delivers an image.
    - Verify Qualcomm XR2 (Pico 4 Enterprise) MediaCodec low-latency flags (`low-latency`, `vendor.qti-ext-dec-low-latency.enable`, `priority`, `operating-rate`).
  - **Plan:**
    - When `max_buffering_frames == 0.0`, immediately drain `ImageQueue` to the newest decoded image instead of waiting for the slow EMA (`0.90` weight).
    - Add a condvar/notify wakeup when either eye decoder pushes a new frame so `stream.rs` wakes with ~0 µs delay instead of polling every 500 µs.
    - Ensure Qualcomm XR2 low-latency MediaCodec defaults are applied on Pico 4 Enterprise.

## 4. OpenXR latest-sample controller freshness & exact `time` prediction

- [ ] **Use newest 270 Hz controller sample and predict to exact requested `xrLocateSpace` time**
  - **Where:** `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openxr/src/compositor.rs`, `balvr/server_openxr/src/runtime.rs`
  - **Problem:** `openxr_session::snapshot()` looks up controller motion at `HEAD_POSE_QUEUE`'s `stamp` instead of the latest 270 Hz controller sample, and `runtime.rs` ignores the `time` parameter in `xrLocateSpace` for action spaces.
  - **Plan:**
    - Read the newest available controller motion sample (with its exact timestamp) in `openxr_session::snapshot()`.
    - Pass controller timestamp alongside pose/velocity so `runtime.rs` predicts to the exact `time` requested by Beat Saber in `xrLocateSpace`.

## 5. Audio latency & Beat Saber settings tuning

- [ ] **Lower USB audio latency defaults / add low-latency audio profile & document optimal Beat Saber settings**
  - **Where:** `balvr/session/src/settings.rs`, `balvr/client_core/src/audio.rs`
  - **Problem:** Default `average_buffering_ms: 50` + `batch_ms: 10` yields ~70–95 ms total audio latency (often 35–50 ms behind video).
  - **Recommended competitive Beat Saber settings on Pico 4 Enterprise (USB):**
    - Run Beat Saber via **native OpenXR** (`-vrmode openxr` with BALVR OpenXR runtime) to bypass SteamVR's compositor (`steamvr_pipeline_frames`).
    - Set `max_buffering_frames = 0.0`.
    - Disable **Foveal Chroma Inset** during Beat Saber (prevents +11.1 ms frame holds on late insets).
    - Use **USB + H.264** at moderate bitrate (e.g. 80–150 Mbps, no B-frames, ultra-low-latency encoder preset) for minimum encode + decode time (~3–5 ms each).
    - Drop audio `average_buffering_ms` to `15–20 ms` and `batch_ms` to `4–5 ms` (or use wired PC headphones + Beat Saber's in-game Audio Latency slider matched to dashboard Total Latency).

# OpenXR path audit & improvement tracker

Audit of BALVR's native OpenXR path: game runtime DLL (`balvr_xr_runtime`), compositor (`balvr_xr_compositor` + `encode_host.cpp`), driver session bridge (`balvr/server_openvr/src/openxr_session.rs` + `balvr/common/src/openxr_session.rs`), and dashboard registration (`balvr/dashboard/src/openxr_runtime.rs`).

## 1. Critical bugs (correctness, bitrate, concurrency & memory)

- [x] **Fix `report_present` / `report_composed` timing order for stats & Adaptive Bitrate**
  - **Where:** `balvr/server_openvr/src/openxr_session.rs:217-241`, `balvr/server_core/src/lib.rs:1035-1044`, `balvr/server_core/src/statistics.rs:141-167`
  - **Problem:** `deliver_video` calls `report_present`, then `send_video_nal`, and only *after* `send_video_nal` calls `report_composed`. Inside `send_video_nal`, `stats.report_frame_encoded()` computes `encoder_latency = frame_encoded - frame_composed`, where `frame_composed` is still `tracking_received`. That feeds full game-render + composite + encode + pipe time into `bitrate_manager.report_frame_encoded`, tripping Adaptive Bitrate's encoder-latency limiter, while dashboard graphs later show `0 ms` encoder latency (`frame_composed > frame_encoded`) and inflated game latency.
  - **Fix:** Capture `present` (on `SUBMIT` arrival) and `composed` (after `CopyToStaging`) in the compositor, send elapsed offsets to encode completion inside `VideoFrame`, and call `report_present` and `report_composed` *before* `send_video_nal`.

- [x] **Guard `g_encoder` in `balvr_openxr_encoder_insert_idr` (C++ data race / UB)**
  - **Where:** `balvr/server_openxr/cpp/encode_host.cpp:221-236`, `balvr/server_openxr/src/compositor.rs:358-360`
  - **Problem:** `balvr_openxr_encoder_insert_idr()` accesses `static std::shared_ptr<CEncoder> g_encoder` without synchronization while concurrent pipe clients can reset `g_encoder` in `balvr_openxr_encoder_shutdown` / `balvr_openxr_encoder_init`.
  - **Fix:** Protect `g_encoder` reads/writes with a mutex in C++ (copying the `shared_ptr` before calling `InsertIDR()`), or acquire `ENCODER` before calling `request_idr()`.

- [x] **Evict `FrameRender::m_inputViews` when releasing swapchain images (VRAM leak)**
  - **Where:** `balvr/server_openxr/cpp/encode_host.cpp:25-34`, `balvr/server_openvr/cpp/platform/win32/FrameRender.cpp:935-961`
  - **Problem:** `balvr_openxr_release_image` drops the texture from `g_opened`/`g_flat`/`g_private`, but `FrameRender::m_inputViews` keeps a `ComPtr<ID3D11ShaderResourceView>` referencing the shared `ID3D11Texture2D`, pinning destroyed swapchains in VRAM until 32+ new textures cycle through.
  - **Fix:** Add `FrameRender::EvictInputView(ID3D11Texture2D*)` (or invalidate cached views on release) and call it in `balvr_openxr_release_image`.

- [x] **Complete `EncoderKey`, add failure backoff, and avoid destroying `g_d3d` on restart**
  - **Where:** `balvr/server_openxr/src/compositor.rs:200-308`, `balvr/server_openxr/cpp/encode_host.cpp:221-230`
  - **Problem:**
    1. `EncoderKey` omits `h264_profile`, `use_10bit`, `enable_hdr`, `encoding_gamma`, and live settings generation (live dashboard settings propagation tracked in Section 4).
    2. If `start_encoder` fails, `*started` stays `None` and `ensure_encoder` retries on every `WAIT_FRAME` and `CONTROLLERS` call (~180×/s) with no backoff.
    3. Restarting tears down `g_d3d` completely instead of keeping `g_d3d` alive across encoder rebuilds.
  - **Fix:** Include all picture keys in `EncoderKey`, add 2 s backoff on init failure, and keep `g_d3d` and open shared swapchain textures alive across `balvr_openxr_encoder_init` restarts unless the adapter index changes.

- [x] **Fix compositor single-instance and idle-exit races**
  - **Where:** `balvr/server_openxr/src/compositor.rs:84-132`, `balvr/server_openxr/src/ipc.rs:136-201`
  - **Problem:**
    1. `compositor.rs` creates `Local\BALVROpenXRCompositorAlive` without checking `ERROR_ALREADY_EXISTS`, allowing two compositors to race over the single-instance driver pipe (`nMaxInstances = 1`).
    2. `hand_headset_to_steamvr()` calls `std::process::exit(0)` without re-checking `CLIENTS` under `SESSION_INIT` and without calling `stop_encoder()`.
    3. A game launching right before the 3 s idle exit sees the mutex alive, skips spawning, and times out after 10 s when the old compositor exits.
  - **Fix:** Exit immediately if `BALVROpenXRCompositorAlive` already exists; coordinate idle shutdown under `SESSION_INIT` with clean `stop_encoder()`; in `ipc.rs`, re-run `ensure_compositor()` inside the connect retry loop if `CreateFileW` or handshake fails.

- [x] **Fix `ENCODERS_PER_FRAME = 2` duplicate reconfigures on non-AMF encoders**
  - **Where:** `balvr/server_openxr/src/encoder_ffi.rs:434`, `balvr/server_openxr/src/encoder_ffi.rs:513-526`
  - **Problem:** Only per-eye AMF runs 2 encoders (`CEncoder.cpp:106`). NVENC, Intel VPL, PyroWave, and SW run 1 encoder, so every bitrate update returns `updated = 1` on two consecutive frames and reconfigures rate control twice.
  - **Fix:** Query actual active encoder count (1 vs 2) via `balvr_openxr_encoder_count()` after encoder init.

- [x] **Raise the `button_count > 64` cap in `decode_snapshot`**
  - **Where:** `balvr/common/src/openxr_session.rs:232-235`, `balvr/common/src/inputs.rs:120-153`
  - **Problem:** `inputs.rs` already defines 32 × 2 = 64 button inputs; adding even one more input will cause `decode_snapshot` to fail on every frame and freeze all tracking.
  - **Fix:** Raised the limit to 512 with a remaining-payload length check before `Vec::with_capacity`.

## 2. Performance, latency & frame pacing

- [x] **Phase-lock `xrWaitFrame` to headset VSync with a high-resolution waitable timer**
  - **Where:** `balvr/server_openxr/src/runtime.rs:1728-1755`, `balvr/server_core/src/statistics.rs:332-341`
  - **Problem:** `std::thread::sleep` has 15.6 ms default granularity on Windows (overshooting 90/120 Hz periods), and `frame_deadline` is free-running with arbitrary phase relative to `context.duration_until_next_vsync()`.
  - **Fix:** Carried `next_vsync_ns` through `SessionSnapshot` and `WaitFrameResult` (protocol v4), phase-locked `next_frame_deadline` to the headset VSync grid, and replaced `std::thread::sleep` with a reusable `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` timer per session.

- [x] **Eliminate redundant GPU copy & 3× VRAM overhead for `Texture2DArray` swapchains**
  - **Where:** `balvr/server_openxr/cpp/encode_host.cpp:36-97`, `balvr/server_openxr/cpp/encode_host.cpp:354-370`, `balvr/server_openvr/cpp/platform/win32/FrameRender.cpp:935-961`
  - **Problem:** Every Single-Pass Instanced frame copied the full 2-slice array into `g_private[handle]`, then copied each slice into `g_flat[{handle, slice}]`, triplicating scratch VRAM across a 3-image swapchain even though `ENCODER` serializes submissions.
  - **Fix:** Replaced per-handle `g_private` and `g_flat` maps with single reusable per-eye scratch textures (cutting scratch VRAM 3× and keeping `FrameRender::m_inputViews` hot on the same 2 SRVs), gated the AMD shared-array `CopyResource` workaround to AMD adapters (`VendorId == 0x1002`) so non-AMD GPUs copy slices directly from the shared texture, and handled 2D MSAA (`ArraySize <= 1 && SampleDesc.Count > 1`) through the same resolve path. (Note: `FrameRender.fx` declares `Texture2D`, so the flat 2D target remains needed unless a `Texture2DArray` shader variant is added.)

- [x] **Use round-robin across all 3 swapchain images**
  - **Where:** `balvr/server_openxr/src/runtime.rs:1590-1598`, `balvr/server_openxr/cpp/encode_host.cpp:164`
  - **Problem:** `xr_acquire_swapchain_image` always searched from index `0`, so single-acquire loops ping-ponged between `0` and `1` and never used image `2`, increasing keyed-mutex contention against `acquire_keyed`'s 0 ms timeout.
  - **Fix:** Added a `next_index` round-robin cursor across all swapchain images and increased `acquire_keyed`'s timeout to 10 ms (matching `OvrDirectModeComponent::Present`).

- [x] **Decouple tracking/control IPC from bulk video NAL writes**
  - **Where:** `balvr/server_openxr/src/session_link.rs:22-27`, `balvr/server_openxr/src/encoder_ffi.rs:495-508`, `balvr/server_openvr/src/openxr_session.rs:77-114`
  - **Problem:** One synchronous pipe & mutex serialized multi-megabyte `VIDEO`/`INSET` writes against `SNAPSHOT`/`CONTROLLERS`/`HAPTICS`/`ENCODER_PARAMS` on a normal-priority thread in `vrserver`. `SessionSnapshot` already carried `bitrate_bps`/`framerate`/`params_updated`, yet the compositor ignored them and did a separate `ENCODER_PARAMS` RPC every 100 ms while holding `DYNAMIC_PARAMS.lock()`. `xrWaitFrame` and `xrSyncActions` also triggered two separate `SNAPSHOT` round trips per frame.
  - **Fix:** Split `session_link` into dedicated `CONTROL` and `VIDEO` pipe connections served concurrently by `THREAD_PRIORITY_ABOVE_NORMAL` worker threads in `server_openvr` (with swapped 4 MiB inbound / 64 KiB outbound pipe buffers), fed `DYNAMIC_PARAMS` directly from `SessionSnapshot` (dropping `DYNAMIC_PARAMS` lock before any fallback poll), and reused sub-millisecond snapshots from `WAIT_FRAME` in `CONTROLLERS`.

## 3. OpenXR spec compliance & game compatibility

- [x] **Respect `pose_in_reference_space` / `pose_in_action_space` and fix `xrLocateSpace` / `xrLocateViews`**
  - **Where:** `balvr/server_openxr/src/runtime.rs`, `balvr/common/src/openxr_session.rs`, `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openxr/src/protocol.rs`, `balvr/server_openxr/src/compositor.rs`
  - **Fix:** Stored `pose_in_reference_space` and `pose_in_action_space` offsets on `SpaceRec`; unified `xrLocateSpace` and `xrLocateViews` through `space_in_stage` + `relative_pose_and_velocity` (fixing `(STAGE/LOCAL, VIEW)`, `(Action, Action)`, `(VIEW, Action)`, and returning `XR_ERROR_HANDLE_INVALID` on unknown handles); piped head & controller linear/angular velocities from `server_core` into `XrSpaceVelocity`; captured a yaw-only eye-level `LOCAL` origin on the first valid head pose; added `"XR_EXT_local_floor"` to `EXTENSIONS`; expanded tracking history to 32 entries.

- [x] **Fix `xrSyncActions`, `changed_since_last_sync`, multi-binding, and controller profiles**
  - **Where:** `balvr/server_openxr/src/runtime.rs`, `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openxr/src/compositor.rs`
  - **Fix:** Tracked action sets, actions, attached sets, and `info.activeActionSets` in `xrSyncActions`; evaluated all action states once during `xrSyncActions` (with boolean quantization) so `changed_since_last_sync` is idempotent across repeated `xrGetActionState*` reads; supported multi-bound actions across active bindings and dynamic profile priority selection (`active_hand_profile`) in `xrGetCurrentInteractionProfile`; mapped `/click` ↔ `/value` and `select/click` → `trigger/value` aliases; propagated `Option<DeviceMotion>` validity flags and applied user `controller_offsets`; implemented `xrStopHapticFeedback`.

- [x] **Fix D3D11 swapchain creation, MSAA 2D, and validation edge cases**
  - **Where:** `balvr/server_openxr/src/d3d11.rs`, `balvr/server_openxr/src/runtime.rs`, `balvr/server_openxr/src/protocol.rs`, `balvr/server_openxr/cpp/encode_host.cpp`, `balvr/server_openvr/cpp/platform/win32/FrameRender.cpp`
  - **Fix:** Honored full `SwapchainUsageFlags` (`COLOR_ATTACHMENT`, `DEPTH_STENCIL_ATTACHMENT`, `SAMPLED`, `UNORDERED_ACCESS`, `MUTABLE_FORMAT`), `_TYPELESS` underlying formats (with SRV mapping in `FrameRender::GetInputView`), and `XR_SWAPCHAIN_CREATE_STATIC_IMAGE_BIT` (1-image swapchains + single-acquire enforcement); supported 2D MSAA color swapchains via local MSAA render texture + `ResolveSubresource` into a 1x shared texture in `SharedImage::release` (plus concrete-format MSAA resolve in `encode_host.cpp`); verified `ID3D11Device` adapter LUID in `xrCreateSession`; guarded null extension/name pointers in `xrCreateInstance` and `ERROR_SIZE_INSUFFICIENT` in `xrGetInputSourceLocalizedName`; removed the `slice_l == slice_r` override heuristic and tightened the double-wide check in `encode_host.cpp`.

- [x] **Support quad & multi-layer composition in `xrEndFrame`**
  - **Where:** `balvr/server_openxr/src/runtime.rs`, `balvr/server_openxr/src/protocol.rs`, `balvr/server_openxr/src/compositor.rs`, `balvr/server_openxr/src/compositor_encoder.rs`, `balvr/server_openxr/cpp/encode_host.cpp`, `balvr/server_openvr/cpp/platform/win32/FrameRender.h`, `balvr/server_openvr/cpp/platform/win32/FrameRender.cpp`, `balvr/server_openvr/cpp/platform/win32/CEncoder.h`, `balvr/server_openvr/cpp/platform/win32/CEncoder.cpp`
  - **Fix:** Collected up to 16 `COMPOSITION_LAYER_PROJECTION` layers and 16 `COMPOSITION_LAYER_QUAD` layers (transformed into head space) in `xrEndFrame`, sent them over protocol v5 to `balvr_openxr_encoder_submit_layers` with deduplicated keyed-mutex locking and per-layer scratch textures, and rendered stereo perspective-projected quad overlays with premultiplied/unpremultiplied alpha blending in `FrameRender::RenderFrame`.

- [x] **Add high-value missing OpenXR extensions**
  - **Where:** `balvr/server_openxr/src/runtime.rs`, `balvr/server_openxr/src/xr_api.rs`, `balvr/server_openxr/src/d3d12.rs`, `balvr/server_openxr/cpp/encode_host.cpp`
  - **Fix:** Implemented `XR_EXT_local_floor`, `XR_BD_controller_interaction` (Pico 4 profile), `XR_KHR_visibility_mask`, `XR_FB_display_refresh_rate` (wired to `balvr_server_core::set_preferred_fps`), `XR_EXT_hand_tracking` (26-joint OpenXR skeleton piped from `server_core`), and `XR_KHR_D3D12_enable` (full D3D12 session/swapchain/MSAA/depth support with cross-process `ID3D12Fence` ↔ `ID3D11Device5::OpenSharedFence` GPU synchronization and `RENDER_TARGET` ↔ `COMMON` resource barriers).

## 4. Live settings, security & operational polish

- [x] **Propagate live dashboard settings to `balvr_xr_compositor`**
  - **Where:** `balvr/common/src/openxr_session.rs`, `balvr/server_core/src/lib.rs`, `balvr/server_openvr/src/openxr_session.rs`, `balvr/server_openvr/src/lib.rs`, `balvr/server_openxr/src/encoder_ffi.rs`, `balvr/server_openxr/src/compositor_encoder.rs`, `balvr/server_openxr/src/compositor.rs`
  - **Fix:** Added live `color_correction`, `game_eye_gaze`, and `settings_hash` (stream settings + grain filter threshold) to `SessionSnapshot`; fed live color-correction sliders directly into `GetColorCorrection` without disk I/O; added `balvr_server_core::reload_session_from_disk()` and included `settings_hash` in `EncoderKey` so AMF/NVENC preset, grain filter, and color-correction toggle changes reload `session.json` and rebuild the encoder live; cleared `LAST_BITRATE` on `ServerCoreEvent::ClientDisconnected`.

- [x] **Route C++ encoder logs to `balvr_common` and fix log levels / connect log location**
  - **Where:** `balvr/server_openxr/src/encoder_ffi.rs`, `balvr/server_openxr/src/compositor_encoder.rs`, `balvr/server_openxr/src/compositor.rs`, `balvr/server_openxr/src/ipc.rs`
  - **Fix:** Routed C++ `LogError`/`LogWarn`/`LogInfo`/`LogDebug`/`LogEncoder`/`LogPeriodically` callbacks to `balvr_common::{error, warn, info, debug}`; changed normal compositor connect/start/restart/EOF lifecycle messages from `error!` to `info!` (and unexpected client errors to `warn!`); moved `openxr_connect.log` to `%LOCALAPPDATA%\BALVR\logs\openxr_connect.log` (with temp fallback) and capped it at 256 KiB.

- [x] **Harden compositor pipe ACL and registry installer**
  - **Where:** `balvr/server_openxr/src/compositor.rs`, `balvr/dashboard/src/openxr_runtime.rs`, `balvr/dashboard/Cargo.toml`
  - **Fix:** Applied a current-user-only SDDL DACL (`D:P(A;;GA;;;<user_sid>)`) to `\\.\pipe\balvr-openxr`; replaced `reg query`/`reg add`/`reg delete` subprocesses in `openxr_runtime.rs` with Win32 Registry APIs (`RegGetValueW`, `RegCreateKeyExW`/`RegSetValueExW`, `RegDeleteValueW`) preserving consecutive spaces; replaced `cmd /c` elevated shell string with direct `ShellExecuteExW("runas", "reg.exe", ...)` using proper Win32 argument quoting (`quote_win32_arg`); stopped writing the 64-bit manifest to `WOW6432Node`; fixed `try_restore_system_runtime` to use `paths_equal`.

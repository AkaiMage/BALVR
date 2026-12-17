# BALVR

BALVR streams VR and spatial desktop workspaces from a **Windows** or **Linux** PC to a **Pico 4 Enterprise**. It is a fork of [ALVR](https://github.com/alvr-org/ALVR) v21.0.0-dev14, diverging from upstream at `22f991bac` (`feat: add the PyroWave codec`). Everything after that retunes the pipeline end-to-end for this headset: its 2560×2560 per-eye display, Adreno 650 decoder/GPU, eye tracking, Enterprise face tracking, and Pico Motion Trackers.

Keep the dashboard (or background tray agent) open and plug in the Pico 4 Enterprise over USB. BALVR checks the bundled APK, installs or updates it, grants permissions, and enables eye/face tracking automatically. The stream protocol has diverged from upstream ALVR, so store builds or upstream APKs will not connect.

### Tested hardware & platforms

- **Headset:** Pico 4 Enterprise (Android 10, Adreno 650, USB and 5 GHz Wi-Fi, Pico Motion Trackers; root with root permissions granted to the headset app is required for Pico Mode 2 improved color).
- **Windows:** Windows 10/11 with AMD GPUs via Vulkan + AMF (including Navi 1 and newer RDNA cards). NVIDIA (NVENC) and Intel encoders remain in the tree from upstream.
- **Linux:** Arch/Wayland (Hyprland and KDE Plasma) with AMD GPUs via Vulkan + VA-API + PipeWire, including SteamVR/Proton games with bundled gaze-driven DXVK DFR.

## Picture, encoding & latency

The Pico 4's maximum view is 2560×2560 per eye. Transcoding resolution and the emulated headset view default to that size (5120×2560 side by side) so games render at the streamed resolution and the compositor copies pixels 1:1. Before SteamVR launches, an **Auto** render resolution in `steamvr.vrsettings` is switched to Custom 100% (existing Custom percentages are preserved).

- **Native Vulkan pipeline (client & Windows server):** Replaced OpenGL ES and `wgpu` on Android with native Vulkan (shared `VkDevice` with PyroWave on a dedicated queue, persistent pipeline cache, direct `AHardwareBuffer` sampling, specialized shaders, Fragment Density Map / FDM foveation, vertex-mesh FFE unsqueezing, and async SyncFD semaphore handoff from PyroWave GPU decode). On Windows, a **Vulkan REALTIME Async Compute** renderer (`VkFrameRenderer`) fuses grain, sharpening, color correction, and FFR with zero-copy handoff to AMF and PyroWave.
- **Dual per-eye streams (Windows & Linux):** Each eye is encoded as its own **10-bit HEVC** (default) or H.264 stream. The client presents a pair only when both eyes share a timestamp, holding the last complete pair until the next arrives.
- **Zero-buffer late-latching & VSync phase-lock:** Zero-buffer drain-to-latest MediaCodec decoder (`max_buffering_frames: 0`), headset-synced VSync phase-lock, pre-`xrBeginFrame` pacing, and `recvmmsg` / TCP read-ahead with a zero-copy `SliceAssembler` on the client.
- **Eye-tracked foveated encoding (FFE) & bitrate priority:** Enabled by default with a 0.25×0.25 sharp center per eye, tracking gaze for both SteamVR and BALVR OpenXR games, with box-filtered peripheral downsampling. AMF (Windows) and VA-API (Linux) allocate higher bitrate to the gaze region via ROI maps, hollow out the ROI inside the PyroWave foveal inset so HEVC/H.264 doesn't waste bits on covered pixels, and mask out VR pixels occluded behind opaque headset panels before encoding. On AMD GPUs that advertise slice output, each slice is sent as its own packet; Navi 1 GPUs that stall on HEVC slices send complete frames and are probed for High Tier.
- **Pre-encode foveal grain filter:** Fused into the Vulkan FFR pass to preserve smooth gradients under compression.
- **Separate USB & Wi-Fi profiles:** Independent bitrate, codec, foveation, and audio buffering settings for USB vs. Wi-Fi (and separate Desktop vs. VR settings trees). Adaptive Bitrate budgets the foveal inset and holds steady when the PC GPU is saturated.

The headset's hardware decoder sets the per-stream bitrate ceiling. With level on auto, the encoder selects the highest level both the GPU and Pico decoder allow:

| Codec | Level | Cap per stream |
| --- | --- | --- |
| H.264 | up to 6.1 | 220 Mbps |
| HEVC | high tier, up to 6.1 | 160 Mbps |

### Color, shadow precision & tone shaping

- **Full-range BT.709 & luminance-preserving YUV:** The Adreno 650 misinterprets full-range YCbCr as limited range, crushing blacks, whites, and saturated colors. The client decodes full-range BT.709 directly, and on Windows a single-pass LDS Vulkan compute shader (`rgb_to_yuv.comp`) converts sRGB to rounded 10-bit P010 / 8-bit NV12 with a luminance-preserving Newton-Raphson luma solver (avoiding AMF's truncating conversion).
- **Dark-shadow transport toe (on by default):** Applies a bright-preserving sRGB toe-lift curve (`s + k·s·(1-s)²`, default strength `0.75`) before 10-bit encoding—automatically adapting per frame to scene brightness via a zero-atomic 16×16 luma grid—and inverts it frame-accurately on the headset folded directly into the zero-SFU EOTF polynomial (0 extra GPU ops on Adreno).
- **Client-side tone shaping & dithering:** Zero-SFU interleaved gradient noise sRGB dithering is on by default, with live sliders for near-black toe crush, highlight shoulder roll-off, and an opt-in **Eigengrau** (retinal dark noise) shader prototype.
- **Pico Mode 2 improved color (requires root):** For improved color, the headset must be **rooted with root permissions granted to the BALVR app**. When enabled (default `1.35`), BALVR applies a linear-RGB saturation boost via Pico's compositor Mode 2 while active and restores your previous color mode on pause or exit.
- **Live color correction:** Brightness (`0.026`), contrast (`0.06`), saturation (`1.0`), gamma (`1.2`), sharpening (`0.8`), and per-channel RGB gains apply live on the next frame with headroom-preserving saturation roll-off.

## PyroWave & foveal 4:4:4 inset

PyroWave (added in `22f991bac`) encodes 4:4:4 chroma on the PC and decodes on Vulkan 1.1 on the Pico 4 (Android 10, no `vkWaitSemaphores` or `VK_KHR_synchronization2`). While full-frame 4:4:4 does not hold 90 fps on Adreno 650, **Foveal 4:4:4 inset** (on by default on both Windows and Linux) does:

- Copies a gaze-following **512×512** square from the sharp center of each eye, encodes it as PyroWave 4:4:4 (**400 Mbps** default, following adaptive bitrate), and renders it as a **native per-eye OpenXR Quad layer** (`standalone_quad_layer: true`) with an independent Vulkan queue submit and a watertight 16-gon cutout in the main eye pass.
- Pairs each main frame with its matching inset timestamp (retrying a late inset rather than flickering), with a configurable edge fade (default `0.3`).

## Spatial desktop & in-VR overlays

- **Standalone Desktop mode:** Stream PC monitors and individual windows without SteamVR (Windows WGC/DXGI; Linux PipeWire, KDE per-window capture, and Hyprland `ext-image-copy-capture` with zero-copy DMA-BUF). Panels render on an **OpenXR Quad & CylinderKHR fast-path** with BSP depth partitioning, gaze prioritization, **Auto curvature** (plus per-panel curve sliders), CAS sharpening, close-up Catmull-Rom filtering, Lanczos-2 mipmaps, and OS cursor rendering.
- **Smart desktop encoding & eye-tracked foveation:** Foveates desktop streams around your gaze, shifts bitrate toward the looked-at panel, pauses encoding for panels out of view, encodes only on frame changes, dynamically sizes each stream to what its panels actually need, and blends frames of unfocused panels.
- **Desktop UX & media features:**
  - **Bare-hand control:** Automatically drives desktop panels with hand tracking when no controller is held on that side.
  - **Built-in virtual keyboard** for desktop sessions.
  - **Drag-and-drop video playback:** Drop a local video file onto the dashboard to play it directly on a desktop panel.
  - **Stereoscopic 3D panels** (foveated per eye) and a **per-panel CRT shader** (baked once per incoming frame).
  - **XSOverlay-style ergonomics:** Smooth eased grabbing that keeps panels facing you with a level top edge (with an optional "Allow rotation" toggle), thumbstick resize while grabbing, panel duplication (spawns at 85% in front), per-panel color/sharpening and FPS caps, click-vs-drag stabilization, and dual-controller additive thumbstick scrolling.
- **In-VR floating desktop panels:** Bring PC monitors and windows into any VR game via PC-side Vulkan compositing with eye-tracked foveated 4× RGSS + edge MSAA, curved cylinders, per-pixel Z-buffer, a 270 Hz drag pose stream, and independent display-rate recompositing.
- **Quick Menu, Edit Mode & Wrist Watch HUD:** Use the Pico Capture button as a universal session control—open the panel menu on the looked-at panel without clicking through to the desktop, toggle Edit Mode (`Capture + Grip`), check live PC game FPS, PC CPU/RAM telemetry, and PICO tracker batteries on the **Glanceable Wrist Watch HUD**, and view **Windows Toast Notifications** in VR.
- **Passthrough & Dark Room:** Desktop Dark Room environment, room-anchored passthrough rectangles (rendered inline in GMEM), an independent **left-hand passthrough flashlight** (`Capture + Left Trigger`), and short passthrough pause/resume that keeps the stream alive with instant IDR recovery and preserved bitrate.

## Linux performance & gaze-driven DFR

On Linux, BALVR provides full streaming parity plus AMD/Wayland-specific optimizations:

- **Bundled Gaze-Driven Dynamic Foveated Rendering (DFR):** Ships a custom DXVK VRS mod driven by headset eye tracking, featuring Dynamic Auto-DFR, a synchronized VRS+FFR curve, saccade suppression, gaze-only edge-directed AA (8-step chroma + CAS), zero-VRAM gaze-foveated VRS for VRChat mirror passes, and optional panel-occlusion VRS behind opaque VR overlays.
- **Low-latency pacing & system tuning:** Sub-10 µs phase-locked vsync pacing, `TCP_QUICKACK` receive tuning, automatic AMDGPU high-performance DPM mode while SteamVR is running, `RLIMIT_NICE` VR priority boosting, and persistent `RT_PROCESS` PipeWire audio (`BALVR Headset`, 48 kHz native, 256-frame quantum).

## Live session changes

- **Refresh rate:** Preferred FPS (including SteamVR's list) switches the running stream to the closest client-supported rate (up to 240 Hz where supported) without restarting SteamVR.
- **Encoder, picture, and wired settings:** The encoder rebuilds in place; the headset reconnects automatically when the bitstream contract changes.
- **Seamless USB ↔ Wi-Fi handoff:** Plugging or unplugging USB moves the stream between USB and Wi-Fi on the same SteamVR session while preserving the headset's Wi-Fi address.
- **Adapter selection & performance hints:** Graphics adapters are listed in DXGI/Vulkan order by name; CPU/GPU performance hints apply live.

## OpenXR runtime

`balvr_xr_runtime.dll` and `balvr_xr_compositor.exe` implement **OpenXR 1.1 with 55 extensions** (with a Win32 registry installer), letting OpenXR games talk to the headset directly without SteamVR or hand frames into an active SteamVR session. Includes `XR_KHR_D3D12_enable` with direct Vulkan fence import (bypassing the D3D11 sync bridge), `XR_EXT_eye_gaze_interaction` (`/user/eyes_ext/input/gaze_ext/pose`), per-eye streams, eye-tracked foveation, and motion-to-photon pose prediction. `balvr_openxr_smoke.exe --live-gaze` verifies live gaze against a running stream.

## Audio

- **Prioritized low-latency delivery:** Audio packets are scheduled ahead of video, using a low-latency 2-burst AAudio ring on the headset.
- **Windows:** Built-in virtual USB audio headset (`BALVR Headset`, UAC 1.0 over [`usbip-win2`](https://github.com/vadimgrn/usbip-win2)). Automatically attaches on stream start (48 kHz stereo speakers + 48 kHz wideband mic), switches Windows/SteamVR default devices, follows Windows volume/mute, and restores previous devices on stop. One-click driver install is built into the dashboard Setup guide and **Advanced > Settings & tools > Installation**. Falls back to WASAPI loopback + Steam Streaming Microphone / VB-CABLE if `usbip-win2` is absent.
- **Linux:** Persistent PipeWire virtual headset devices (`BALVR Headset`) at native 48 kHz with `RT_PROCESS` scheduling that survive reconnects.

## Tracking, face & body

- **270 Hz tracking & damped controller prediction:** Uses the latest 270 Hz controller samples with lever-arm kinematics (`pose_offset`), real grip/aim poses (stripping SteamVR's `-11cm` offset), and live-tunable damped prediction. Includes a built-in **270 Hz trace recorder, offline tuner, and latency breakdown log**.
- **Face & eye tracking:** Reads the Pico 4 Enterprise legacy face API and sends VRChat's `/tracking/face/v1` OSC blob (102 Unified Expressions) by default. **Social presence** can send eye gaze and eyelid/blink tracking independently even when full face tracking is off.
- **Pico Motion Trackers:** Paired trackers in Pico OS need no extra setup; hip, chest, elbow, knee, and foot trackers appear in SteamVR on first tracking (including mid-stream power-on) without restarting SteamVR. Uncalibrated trackers open Pico's calibration app once per connection.

## Using the dashboard & lobby

- **Native GPUI dashboard & tray agent:** Replaces upstream's `egui` dashboard with a zero-idle GPUI app, optional headless background tray agent, Windows auto-start, automatic cleanup of leftover upstream ALVR driver manifests, and embedded Git commit versioning.
- **Remote launch from VR:** Put on the headset and start **VR** or **Desktop** mode directly from the frosted-glass OpenXR lobby (with animated Pico 4 controllers) without taking the headset off.
- **USB auto-preparation:** Plug in over USB with debugging enabled; the dashboard installs/updates the matching APK, grants permissions, enables eye/face tracking, and launches the client once per attachment.
- **Optional VR game window management:** Automatically shrink or minimize the mirrored PC game window while in VR.

## Requirements

- A **Pico 4 Enterprise** (matching headset APK is bundled with the streamer). For **improved color** (Pico Mode 2 color boost), the headset must be **rooted with root permissions granted** to the BALVR app.
- **Windows 10/11** or **Linux** (Wayland/PipeWire), SteamVR (or OpenXR apps), and a GPU with a hardware encoder.
- A USB-C data cable with developer mode and USB debugging enabled (bundled `adb` handles setup). For the best quality and lowest latency, use a **USB-C data cable with a splitter for charging input**. For optional Wi-Fi, use 5 GHz on the headset and Ethernet on the PC.

## Build

Clone with submodules:

```bash
git clone --recurse-submodules https://github.com/AkaiMage/BALVR.git
```

On Windows, `rebuild.ps1` stops the dashboard and SteamVR, builds the release streamer and Android client, preserves `session.json` and `platform-tools`, and installs the APK on the connected headset:

```powershell
powershell -ExecutionPolicy Bypass -File .\rebuild.ps1
powershell -ExecutionPolicy Bypass -File .\rebuild.ps1 -Serial <adb-serial>
```

Prerequisites on Windows: Rust (`rustup`), Visual Studio C++ build tools, LLVM/Clang, CMake, and the Android SDK + NDK. `cargo xtask prepare-deps` fetches and builds PyroWave.

## Credits

- **[Anon27x9](https://github.com/Anon27x9):** Image quality R&D (64-pixel resolution preset alignment, H.264+/HEVC foveated center bitrate ROI maps, Pico Mode 2 saturation tuning, and dark-shadow toe-crush / tone-shaping research).

## License

BALVR is a fork of ALVR and is licensed under the [MIT License](LICENSE).

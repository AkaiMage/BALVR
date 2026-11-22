<p align="center"> <img width="500" src="resources/BALVR-Grey.svg"/> </p>

# BALVR

BALVR streams VR from a Windows PC to a Pico 4 Enterprise. It is a fork of [ALVR](https://github.com/alvr-org/ALVR) v21.0.0-dev14. History diverges from upstream at `22f991bac` (`feat: add the PyroWave codec`). The commits after that retune the stream for this headset: its 2560 view, Adreno 650 decoder, eye tracking, and Enterprise face tracking.

Keep the dashboard open and plug in the Pico 4 Enterprise over USB. BALVR installs the matching bundled client and prepares its permissions automatically. The stream protocol has changed since upstream ALVR, so a store build or an upstream APK will not connect.

The work was developed on Windows with an AMD GPU (AMF, including Navi 1). NVIDIA and Intel encoders are still in the tree from upstream.

## Picture

The Pico 4's largest view is 2560×2560 per eye. Transcoding resolution and the emulated headset view default to that size (encoded side by side as 5120×2560). Games render the streamed size and the compositor copies those pixels 1:1. Before SteamVR launches, an **Auto** render resolution in `steamvr.vrsettings` is switched to Custom 100%. A Custom percentage that is already set is left as it is. SteamVR refuses driver writes to that setting, so the dashboard edits the file while SteamVR is closed.

Each eye is its own H.264 or HEVC stream. The client presents a pair only when both eyes share a timestamp, and repeats the last complete pair until the next one arrives. Foveated encoding is on, with a sharp center of 0.25×0.25 of each eye. Eye tracking moves that center for SteamVR games and for games on BALVR's OpenXR runtime. Peripheral pixels are box-filtered across the source texels they cover.

The headset's hardware decoder sets the bitrate ceiling, per stream. With the level on auto, the encoder uses the highest level the GPU and the Pico decoder both allow.

| Codec | Level | Cap per stream |
| --- | --- | --- |
| H.264 | up to 6.1 | 220 Mbps |
| HEVC | high tier, up to 6.1 | 160 Mbps |

With "Center bitrate priority" (on by default), AMF gives the full-resolution center of each eye more of the frame's bitrate and the edges less, following the gaze; Adaptive or Constant bitrate still sets the total. On AMD, the AMF options are in the dashboard, and each slice goes out as its own packet when the GPU can emit slices. Navi 1 does not advertise HEVC slice output and stalls if it is asked for slices, so those GPUs send the finished frame as one picture. A Navi 1 that omits its HEVC tier cap is tried as high tier, which is what this decoder accepts.

### Color

The Adreno 650 reports a full-range picture and converts it as limited range, which crushes black, white, and saturated colors. The client samples raw YCbCr (`GL_EXT_YUV_target`) and converts full-range BT.709 in the staging shader. On the PC, SDR H.264 and HEVC frames are converted to NV12 with rounding before they reach AMF, because AMF's own conversion truncates and leaves the picture about a level dark. The staging texture stays non-sRGB, so a frame that is already gamma-encoded is sampled as stored. The saturation boost eases off as a channel runs out of headroom, so bright saturated colors keep their hue.

Color-correction sliders apply on the next frame. Turning the pass on or off rebuilds the composition pass, and SteamVR stays open. The stored grade starts on: brightness 0.026, contrast 0.06, saturation 1.0, gamma 1.2, and sharpening 0.8, with separate red, green, and blue gains.

## PyroWave and the foveal inset

PyroWave is the experimental wavelet codec added in `22f991bac`. The Windows encoder can send 4:4:4, and the Pico client decodes it on Vulkan 1.1. PyroWave chroma defaults to 4:4:4. This headset is Android 10: the loader has no `vkWaitSemaphores`, and the driver has no `VK_KHR_synchronization2`. Full-frame 4:4:4 does not hold 90 fps here.

The use that does hold frame rate is **Foveal 4:4:4 inset** under Video, on by default. A gaze-following square (400 px, 600 Mbps) is copied from the sharp center of each eye, sent as one PyroWave 4:4:4 picture, and drawn over the H.264 center. A pair is shown together with its inset. A late inset keeps the previous frame up and is retried, so the square does not flicker. The edge fades into the H.264 picture (default fade 0.5). Constant bitrate defaults to 1000 Mbps; the encoder still clamps to the codec cap above. The emulated headset and controllers default to Pico 4.

`wiki/Foveal-image-quality-plan.md` is the measurement log for this path: QP, chroma, render density, and the color probes.

## Changes that apply on a live session

- **Refresh rate.** Preferred FPS, including a pick in SteamVR's list, moves the running stream to the closest rate the client supports. Offered rates include 100, 144, 180, 200, and 240 Hz, narrowed to what the connected client reports. SteamVR stays open.
- **Encoder, picture, and wired settings.** The encoder is rebuilt in place. The headset reconnects when the bitstream contract changes.
- **USB and Wi-Fi.** Plugging or unplugging the cable moves the stream between USB and Wi-Fi on the same SteamVR session. The stream stays on Wi-Fi until a USB client can carry it, and the headset's Wi-Fi address is kept while the cable is attached.

The dashboard lists graphics adapters in DXGI order, the same order the encoder uses, so a machine with both AMD and NVIDIA can pick the card by name. CPU and GPU performance hints reach the client without restarting it.

## OpenXR runtime

`balvr_xr_runtime.dll` and `balvr_xr_compositor.exe` let an OpenXR game talk to the headset without SteamVR. The same compositor can hand frames into a SteamVR headset session that stays up for the life of SteamVR. Those games get the same per-eye streams and the same eye-tracked foveation centers. Controller poses are predicted out to the head's motion-to-photon time, and `xrSyncActions` reads a fresh tracking sample. With "Eye gaze for games" on, the runtime offers `XR_EXT_eye_gaze_interaction`: `/user/eyes_ext/input/gaze_ext/pose` is the headset's combined gaze from the point between the eyes, refreshed by `xrSyncActions`, and not valid while the eyes are closed. `balvr_openxr_smoke.exe` checks it against a stand-in for the driver session. With SteamVR up and the headset streaming, `balvr_openxr_smoke.exe --live-gaze` shows a magenta view for 20 s and prints where the eyes look, in degrees right and up of straight ahead.

## Audio

On Windows, BALVR includes a built-in virtual USB audio headset (`BALVR Headset`, UAC 1.0 over [`usbip-win2`](https://github.com/vadimgrn/usbip-win2)). When `usbip-win2` is installed, streaming automatically attaches `BALVR Headset` (48 kHz stereo speakers + 48 kHz wideband microphone), switches Windows default playback and recording devices (and SteamVR audio in VR mode), follows Windows volume/mute controls, and restores your previous audio devices when the stream stops. The dashboard setup wizard and **Advanced > Settings & tools > Installation** can install `usbip-win2` in one click. If `usbip-win2` is not installed, BALVR falls back to WASAPI loopback for speakers and Steam Streaming Microphone / VB-CABLE / Virtual Audio Cable for the microphone.

## Face tracking

The Pico 4 Enterprise exposes the legacy Pico face API. Those weights are sent as VRChat's `/tracking/face/v1` OSC blob (102 Unified Expressions). The default configuration enables VRChat OSC with full eye and face tracking. Blink reads the blink weights. The VRChat output is its own "Social presence" setting: with face tracking off it still sends eye gaze and eyelids, without the face blob.

## Resolution

Individual resolution controls are under **Advanced > Settings & tools > Settings > VR > Video**. Resolution is shared between USB and Wi-Fi. The Pico 4 clamps the per-eye view to 2560; increasing it beyond that does not increase this headset's view size.

## Using the dashboard

**Overview** shows headset preparation, trackers and hands, desktop streamer, and VR streamer. **Ready** means the headset app has been prepared, not that a stream is running. Live tracking is checked only while streaming.

1. Turn on the headset and plug it into this PC with a USB data cable. Allow USB debugging in the headset if asked. On your own PC, select **Always allow**.
2. Leave the dashboard open. With USB enabled, it checks the Pico 4 Enterprise's app against the bundled APK, installs it if needed, grants microphone/eye/face/capture permissions, and enables Pico eye and face tracking. Automatic client launch opens the app once per attachment; closing it while idle does not repeatedly reopen it. USB and automatic-launch settings remain configurable.
3. Choose **Start desktop** for PC windows and videos, or **Start VR** for SteamVR games. Desktop and VR run one at a time; stop the active streamer before switching. The streamer takes exclusive ownership of USB while running, so dashboard preparation cannot interrupt video.
4. Use **View tracking details** to check individual trackers, eye, face and body tracking. Motion trackers are optional. Eye calibration, when needed, still takes place in the headset.

Pico Motion Trackers paired in Pico OS need no setup. During a VR stream the headset's body tracking uses them, and SteamVR gets hip, chest, elbow, knee and foot trackers the first time each is tracked. That includes trackers turned on mid-stream, and SteamVR does not restart. Trackers that have not been calibrated open Pico's calibration app once per connection. Without trackers nothing is added. Body tracking can be turned off under **Advanced > Settings & tools > Settings > VR > Headset > Body tracking**.

**Headset setup** shows USB preparation status and connection guidance. Optional Wi-Fi approval, fallback, and manual addresses are under **Advanced connection options**. The three-step **Setup guide** checks and installs the Windows headset audio driver (`usbip-win2`) and keeps firewall and reset controls under **Advanced setup options**.

The expandable **Advanced** menu contains **Settings & tools**, **Performance**, and **About**. Settings & tools is the single full settings menu: VR/Desktop trees, USB/Wi-Fi values, logs, installation, debug, and launch/recovery tools. The duplicate preset settings page has been removed; saved streaming settings are unchanged.

## Requirements

- A Pico 4 Enterprise; the matching headset app is included with the streamer.
- Windows 10 or 11, SteamVR, and a GPU with a hardware encoder.
- A USB data cable, developer mode, and USB debugging. The dashboard uses the bundled `adb` for automatic preparation. For optional Wi-Fi, use 5 GHz on the headset and Ethernet on the PC.

Firewall rules, driver registration, and the rest of the SteamVR setup are unchanged from upstream: [Installation guide](wiki/Installation-guide.md), [Troubleshooting](wiki/Troubleshooting.md).

## Build

On Windows, `rebuild.ps1` stops the dashboard and SteamVR, builds the release streamer and the client, keeps `session.json` and `platform-tools`, and installs the APK on the connected headset. It does not relaunch the dashboard, SteamVR, or the headset app.

```powershell
powershell -ExecutionPolicy Bypass -File .\rebuild.ps1
powershell -ExecutionPolicy Bypass -File .\rebuild.ps1 -Serial <adb-serial>
```

Toolchain prerequisites (Rust, the Android SDK and NDK, and the rest) are in the [build guide](wiki/Building-From-Source.md). `cargo xtask prepare-deps` also fetches and builds PyroWave. Clone with submodules:

```bash
git clone --recurse-submodules https://github.com/AkaiMage/BALVR.git
```

## License

BALVR is a fork of ALVR and is licensed under the [MIT License](LICENSE).

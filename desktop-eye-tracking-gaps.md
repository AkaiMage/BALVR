# Desktop streamer: unused eye tracking

Eye tracking already does five things on the desktop path: it moves each stream's foveation center, splits bitrate by look order and gaze angle, holds background streams to a lower frame rate, turns sharpening off outside an 8–12° cone, and disables frame blending on the stream being looked at. Capture resolution, encoded picture size, encoder QP, and headset shading outside that sharpen cone do not follow the eyes.

The headset already computes the number the streamer would need. It does not use it.

## What is sent

`desktop_input_loop` samples one combined-gaze pose (`eye_gaze_pose`) at the current runtime time, not at predicted photon time. Per-eye social gaze, confidence, pupil, and velocity are not read. `get_face_data` has the per-eye pair; the desktop loop never calls it.

Three packets go to the PC. None carries a timestamp.

| Packet | Fields | When |
|---|---|---|
| `DesktopLook` | source under the ray, or the head ray if no gaze sample has ever arrived | on change, and every 1 s |
| `DesktopGaze` | `source`, `x`, `y` on that source, `radius` | after a 50 ms rest, or while sweeping |
| `DesktopSourceDetail` | `long_side`, `max_fps`, `gaze_deg` in 5° steps, `in_view`, `views` | when the long side or the sight tuple changes, and every 1 s |

`radius` is a fixed 8° (`FOVEA_DEG`) divided by the panel's long-edge visual angle. It does not depend on tracking quality. `gaze_deg` is the angle from the gaze ray to the nearest panel of that source, quantized to 5°.

`GazeFollow` drops the saccade itself. A point is sent once it has stayed within a quarter of the sharp radius for 50 ms, and only if it is more than half a radius from the last point sent. A point still moving after 80 ms is treated as a head turn or a pursuit and sent every 50 ms. The comment in `desktop_stream.rs` says the rest: until the foveated region follows, the eyes see the squeezed periphery.

`set_gaze` keeps the previous sample when a new one is missing, so a dropped tracker does not fall back to the head ray.

## What the streamer does with it

Look order promotes a source only after `look_time_ms` (default 300). A click or scroll promotes immediately. Bitrate weight is

```text
pixel_rate * falloff^rank * 1 / (1 + gaze_deg / halving_deg)
```

Defaults: falloff 0.4, halving 20°, floor 10 Mbps. A nearer angle counts at once. A farther one is held for 1 s (`SIGHT_HOLD`). The source looked at most recently is encoded on time. The others are capped at `background_fps` (default 30) and encode only in the gap before the looked-at stream's next frame. A stream whose panels stay outside the FOV plus 20° for 1 s pauses, if that setting is on. That test is head/FOV, not gaze.

Foveation is a geometric squeeze, the same axis-aligned warp as the VR stream. Default center is 0.4 by 0.5 of each picture, edges kept at 1/3 the pixels per axis. A 2560×1440 picture encodes at 1536×960, 40% of the pixels. The center shift follows the gaze point, but only once half the reported radius leaves the current full-resolution block (`region_move`). Each move sets `SETTLE_FRAMES` (4), so the still picture is encoded again at the new warp. A 3D picture that fills its frame is squeezed per view, every view around the same center, taken from the combined ray.

Sharpening on the headset is the only gaze-limited fragment cost: four extra taps inside 8°, fading out by 12°.

## Gaps

### 1. Center size is a fraction of the picture, not of the fovea

`stream_foveation` takes `center_size` from settings. `gaze.radius` is used only as the hysteresis margin in `region_move`. It never changes how many pixels stay 1:1.

`FOVEA_DEG` (8°) is a radius, so the circle is 16° across. On the stock panel (51° wide, about 29° tall, the size that requests 2560 on the long side) the default block is about 20° by 14°. That is close to the circle, not several times it. The mismatch is at the extremes, and it goes both ways:

- A panel 90° wide keeps 0.4 of its width at 1:1, about 36°, more than twice the circle's 16°.
- A 15° panel keeps 6° at 1:1, inside the circle, so the user reads squeezed pixels.

Sizing the block to the eyes belongs at plan time, not per frame. Changing it changes the encoded resolution, and `apply_plan` rebuilds the encoder when foveation params change. A per-frame size change would not be possible.

Sizing the block to cover the circle plus the region-move margin is 3 radii, 24°. That is larger than the stock default vertically (0.84 of the height against 0.5), so sizing to the fovea alone would make the stock panel cost more to encode and decode. Status: done as a ceiling. The setting is the largest the block gets, and it shrinks below that on large panels. Small panels are unchanged.

A smaller center is only safe together with the tracking lag in gap 5. The block is what hides the dwell and a region that moves only when the circle reaches its edge.

### 2. An unwatched stream keeps a full-resolution center

`stream_focus` returns `None` unless the stream shows the gazed source. The center then freezes where it last was, or stays in the middle, and the encoded size does not change. `gaze_deg` scales bitrate only.

A panel 30° off still captures, composes, and encodes a 40%×50% 1:1 block. At the default halving angle its bitrate weight is 0.4, so the encoder is asked to spend fewer bits on the same high-frequency pixels. That is blocky text nobody is reading, at the full encode cost.

Detail steps do not follow eccentricity either. `long_side` is `span_from_head * 50 px/degree`, then held for 2 s before a drop. A 51° panel at the edge of view still requests 2560. Acuity at that eccentricity does not. Seven sources was already enough to push every stream to about 30 fps before change-detection; a background video still encodes the full foveated size at `background_fps`.

Dropping a detail step, or collapsing the center, when `gaze_deg` stays large fits the existing hold. `SIGHT_HOLD` is 1 s. Detail drops already wait 2 s. Neither should happen on a glance.

Status: the detail step is done, with eye tracking only, because without it the head direction stands in for the gaze and a panel read from the side would drop. The density floor is 0.6 (at most one detail step down) and drops caused only by gaze wait 5 s (`GAZE_DETAIL_DROP_DELAY`), so looking between panels does not churn encoder rebuilds. Collapsing the unwatched stream's `center_size` is intentionally skipped: changing `center_size` changes encoded resolution and forces an encoder and `MediaCodec` rebuild on glance-back, reintroducing the rebuild churn and decoder saturation the calmer detail floor eliminated.

### 3. The newly fixated source stays in background mode for 300 ms

The foveation center can move once the 20 ms dwell expires. Frame rate and look-rank could not: `focused` required `look_rank == 0`, and `Attention::settle` waits `look_time_ms`. Until then the source just landed on was capped at 30 fps and weighted by `falloff^rank` (0.4 at rank 1).

Status: done for frame rate and scheduling (`Attention::watched`). The stream holding the source under the gaze runs at its full frame rate and is encoded first at once. The look-rank bitrate split still waits `look_time_ms` so glances do not reconfigure encoders.

A follow-up log check caught a pacing bug on the watched window (`desktop.rs`): `frame_ready` allowed encoding every `0.8 * period` (112.5 fps into a 90 Hz headset) whenever a watched window drew faster than 90 Hz, evicting ~22.5 decoded frames/s on the headset (`Video frame queue overflow!`) while `next_due = (next_due + period).max(now)` drifted unboundedly into the future and froze the stream for seconds after looking away. Status: done. `next_frame_pace` banks at most `0.2 * period` of idle jitter slack while keeping the sustained rate at `frame_cap`, and `advance_due` clamps `next_due` to `now + period`.

### 4. No encoder ROI on the post-warp center

Desktop sessions are `EncodedPicture::Flat`. `VideoEncoderAMF::PrepareCenterRoi` returned immediately in that case, so H.264+ / H.265+ center bitrate priority never attached. NVENC's QP delta map (`NV_ENC_PIC_PARAMS::qpDeltaMap`) is not wired for desktop either.

Status: done for AMF (`VideoEncoderAMF::UpdateCenterRoi`), active when `center_bitrate_priority` is enabled under Video -> Encoder config -> AMF. Foveated desktop streams build the center ROI map over each view tile's `viewRatio` and rewrite it around the post-warp 1:1 block whenever `centerShift` moves. NVENC ROI remains open.
### 5. Gaze lag, and why it has no timestamp

The VR path keeps a center history and looks up the center for the frame's timestamp (`foveated_encoding.rs`), because its encoder squeezes each frame with a center chosen from a pose. Desktop does not need that. Every encoded frame carries the center it was squeezed with (`header.foveation_center`, recorded per timestamp in `FrameCenters`), and the headset un-squeezes with that. A timestamp on the gaze packet would have no consumer.

What costs time is the dwell. A saccade's landing was withheld 50 ms before it was sent, with nothing predicted. Status: the dwell is now 20 ms. A point that keeps moving is still sent every 50 ms. Pursuit slower than about 100°/s now counts as resting and is sent in half-radius steps, where it was sent only above about 40°/s. Each send is gated again on the PC by `region_move`.

`SETTLE_FRAMES` still taxes every region move with four extra encodes, and a smaller block moves more often. Velocity-gated saccade landing (firing as soon as angular velocity drops below pursuit speed, saving ~10 ms / one 90 Hz tracker sample over the 20 ms positional dwell) is the next step if catch-up still shows, traded against noisy gaze samples triggering extra `SETTLE_FRAMES`. It is not done.

### 6. Capture and compose ignore gaze

Windows Graphics Capture grabs the whole window. The diff pass compares that frame. Compose writes the full picture size. The warp is a second pass that reads the full picture and writes the squeezed one. Gaze never changes a capture size, a compose size, or which region is compared.

The encoder is the usual bottleneck, so gap 1 and gap 2 matter more. Compose cost still tracks the picture size on every changed frame, including a background video.

### 7. Stereo views share one center from one ray

`view_focus` copies the combined-ray hit into every view tile. For a flat panel that is the right UV: both eyes fixating the panel hit the same point. For SBS/TAB 3D stereo content with depth disparity off the panel plane, per-eye social gaze (`fb_eye_tracking_social` / `get_face_data`) would warp each eye's tile around its own vergence point. No benefit on 2D windows; not done.

## Headset side

Not the streamer binary, but it spends the pixels the streamer just paid for (about 1.1 ms/frame in `panel eyes` after eye-tracked swapchain foveation, 1.25–1.69 ms/frame in `picture copy + mipmaps`, and 5.66–8.25 ms/frame in stereo `crt bake` on Pico 4).

- Panel swapchains were created with foveation profile `None` (`AppSwapchain::create`), shading full resolution in the periphery even where foveated encoding only carries 1/9th the texels. Status: done via `XR_META_foveation_eye_tracked` (`graphics::create_eye_tracked_foveation_profile` at `HIGH` with `SCALED_BIN` on `panel_swapchains`), cutting `panel eyes` from ~1.8–2.6 ms/frame down to ~1.1 ms/frame on Pico 4. If eye-tracked swapchain foveation is unsupported, `panel_swapchains` stay unfoveated so wide desktop panels never get head-locked peripheral blur.
- `panel_layer_frame` computes a tight FOV around the visible panels and is only called from tests. Intentional: submitting a tighter projection frustum rendered as an opaque card over passthrough on Pico.
- With antialiasing on, every decoded frame rebuilt a full mip chain (`size.max_element().ilog2() + 1`, ~12 levels down to 1×1), even on out-of-view streams, and neither the copy/CRT FBOs nor the transient eye depth buffer invalidated attachments for tile GPUs. Status: mip chains are now capped (`MAX_PICTURE_MIP_LEVELS = 6` down to `1/32×`, preserving CRT glow `lod + 4.0`, and `MAX_CRT_MIP_LEVELS = 5` down to `1/16×`), stream mipmaps build lazily only when an `in_view` panel reads the stream, and copy/CRT color writes plus panel eye depth end with `glInvalidateFramebuffer`. Peripheral anisotropic / tone-map gating in `panel_geometry` remains open.
- Stereo CRT panels baked up to `2560×1440` × 2 eyes with 12-level mipmaps on every new frame regardless of panel span, gaze distance, or visibility (`5.66–8.25 ms/frame`). Status: done. Out-of-view CRT panels skip baking while keeping their target allocated; with eye tracking, CRT target density halves at 15° from gaze down to 35% after the 5 s hold (`GAZE_DETAIL_DROP_DELAY`, rising at once on glance-back), stepping straight past the `1.5..2.5 px/line` beat band to `<= 1.5 px/line` where scanlines fade out cleanly and the CRT shader uses a single-tap path.
## What not to change per frame

Encoded resolution, `center_size`, and `edge_ratio` rebuild the encoder. Bitrate is already hysteretic: a new rate is sent only when the share moves by 25% or more. Region moves already force four extra encodes. A gaze-sized center and a gaze-dropped detail step should update when a look settles or a held angle crosses a step, the same way detail steps already drop.

## Summary

Done:

1. `DesktopSourceDetail.fovea`, the radius the eyes see sharply per source in 1.25× steps, sizes the foveated block at plan time. The setting is its ceiling.
2. With eye tracking, a panel's detail step follows its distance from the gaze: down to 60% density (at most one step), waiting 5 s when the drop comes only from gaze and 2 s when it comes from the panel's span. Rises are immediate.
3. The gaze dwell is 20 ms.
4. The stream holding the source under the gaze gets its full frame rate and front-of-line scheduling at once, before `look_time_ms` settles the bitrate rank.
5. AMF center bitrate priority attaches to foveated desktop streams and follows `centerShift` across view tiles.
6. Watched-window frame pacing banks up to `0.2 * period` of jitter slack without exceeding `frame_cap` or drifting `next_due` into the future.
7. Headset `panel_swapchains` attach an `XR_META_foveation_eye_tracked` (`HIGH`, `SCALED_BIN`) profile when supported by the runtime and eye tracker.
8. Stream and CRT mip chains are capped (6 and 5 levels), stream mips build lazily only for `in_view` panels, and copy/CRT/depth passes invalidate transient tile attachments.
9. CRT baking skips out-of-view panels, thins target size away from the gaze after a 5 s hold (rising at once on return), and uses a single-tap shader path once scanlines fade out.

Remaining options:

1. Per-eye social gaze per view tile for 3D stereo panels.
2. Velocity-gated saccade landing (~10 ms faster catch-up vs noise-triggered `SETTLE_FRAMES`).
3. Gate peripheral anisotropic / tone-map shading in `panel_geometry`.
4. NVENC gaze-following QP delta map on desktop streams.

Skipped: gaze packet timestamp (no consumer, see gap 5), collapsing an unwatched stream's `center_size` (forces encoder + decoder rebuilds on glance-back), and tight projection frustums via `panel_layer_frame` (opaque over Pico passthrough).

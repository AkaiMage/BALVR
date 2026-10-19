## Goal

Make the foveal region of a foveated-encoding stream look as close as possible to a direct DisplayPort link, even if only over a small region. Current test setup: Pico 4 (eye tracked), AMD RX 5700 XT (AMF), H.264+ over a wired connection.

## Where the fovea loses quality

ALVR's own passes are lossless in the center:

- The server pack (`CompressAxisAlignedPixelShader.hlsl`, `ffr.comp`) takes one tap per output pixel at the source texel centers, so it copies the center exactly. Offline the center matched the unfiltered reference exactly, apart from the single pixel row at each vertical boundary of the center region.
- The client unpack (`alvr/graphics/resources/stream.wgsl`) is 1:1 in the center when the swapchain size equals the transcoding size and the reprojection is a pure translation.

What remains:

| Loss | Where |
|---|---|
| Codec bits per pixel | No longer a limit at .25/.25. Each H.264 stream is held to 220 Mbps, the lowest of the H.264 level (5.2 on this GPU, 300 Mbps), the GPU's cap and the Pico 4 Enterprise decoder's declared 220 Mbps (`VideoEncoderAMF.cpp`, `DecoderLimits` in `server_core`), but the encoder sits at QP 4 on nearly every block (see step 4). |
| Render density | The transcoding view is 2560x2560 per eye (the client's maximum), about 1.19x the Pico 4 panel (2160). A DisplayPort headset renders around 1.3-1.4x per axis so the lens center is 1:1 with the panel. Until 2026-10-18 SteamVR's Auto render resolution had games render only 1992x1992 ("Raw ideal render target scale = 0.45" in `vrcompositor.txt`), which the server compositor upscaled 1.29x with one bilinear tap before encoding. The transcoding and emulated view resolutions now default to 2560 (preset "High"). When SteamVR is on Auto, the dashboard switches it to Custom 100% in `steamvr.vrsettings` before launching SteamVR, leaving any Custom percentage alone (`replace_auto_render_resolution` in `steamvr_launcher/mod.rs`). The driver cannot do this itself: SteamVR rejects driver writes to these settings with `VRSettingsError_AccessDenied`. Games then render 2560x2560 and the main layer is copied 1:1, at 1.65x the game pixel count Auto picked. |
| Chroma | H.264/HEVC through AMF and the Pico hardware decoder are 4:2:0 only. PyroWave can send 4:4:4 (setting "PyroWave chroma"), but the Pico cannot decode it at 90 fps (step 6). |
| Center bitrate map | Built once at the eye midpoint, ignores the foveation center shift, and its falloff reaches twice its radius. Average importance is 9.6 inside the sharp center and 6.3 outside. Only 69-80% of the sharp center gets full priority, depending on gaze. |

## Bit budget

300 Mbps per encoder at 90 Hz with per-eye streams, 2560x2560 views, edge ratio 4/5, assuming bits spread evenly over the encoded frame. Sizes use the server's own alignment (`connection.rs`). The sharp-center angle is an estimate for gaze straight ahead, assuming about ±50° per eye; the client FOV is not logged.

| Center size | Encoded per eye | Sharp center (MP, both eyes) | Frame (MP, both eyes) | bpp, one stream | bpp, per-eye streams | Sharp center (est.) |
|---|---|---|---|---|---|---|
| .45/.40 (until 2026-10-17) | 1504x1344 | 2.35 | 4.04 | 0.82 | 1.65 | ~56°x51° |
| .35/.35 | 1312x1248 | 1.59 | 3.27 | 1.02 | 2.04 | ~45°x45° |
| .30/.30 | 1216x1120 | 1.17 | 2.72 | 1.22 | 2.45 | ~39°x39° |
| .25/.25 (default since 2026-10-17) | 1120x1024 | 0.82 | 2.29 | 1.45 | 2.91 | ~33°x33° |
| .20/.20 | 1024x928 | 0.52 | 1.90 | 1.75 | 3.51 | ~27°x27° |

At .45/.40 the sharp center is 58% of the encoded frame, so there is little to take bits from.

Games on the ALVR OpenXR runtime (for example Beat Saber) used a static center until 2026-10-18: the compositor's `GetEyeTrackedFoveationCenters` always returned no centers, so the .25/.25 sharp region stayed at the configured `center_shift` while gaze moved. The driver now sends the eye-tracked centers for each tracking stamp in the session snapshot, and the compositor's FFR pass uses them for the frame rendered at that stamp, as SteamVR games do. The compositor also restarts its encoder when the negotiated foveation parameters change.

## Plan

1. **Per-eye streams with foveated encoding.** Each eye gets its own AMF H.264 encoder and decoder at 300 Mbps, which doubles the bits per pixel. Implemented and tested on the headset; atomic stereo presentation now withholds unmatched frames rather than displaying right-eye skew.
2. **Smaller center with eye tracking.** Done 2026-10-17: .25/.25, 1.76x the bits per center pixel and 43% fewer encoded pixels. Frames stayed at about 250-380 KB per eye at 90 fps, so the extra bits went into the smaller frame. Across many headset tests the edge of the sharp region was never visible, but neither was any quality gain. Codec bits per pixel are no longer the visible limit at this bitrate, which lowers the expected value of steps 4 and 5; render density (step 3) and chroma (step 6) remain.
3. **Supersampled fovea.** Raise the transcoding width and `emulated_headset_view_resolution` together with a smaller center. The encoded frame stays about the same size while center density rises. Costs GPU render time. Capped by the Pico runtime: the client reports the OpenXR `max_image_rect_width/height` (2560x2560) as its maximum, and the server clamps the 3008 request to it. Views are already 2560, 1.19x the panel, so going further needs the client to unpack into a swapchain smaller than the transcoded view.
4. **Center bitrate map that follows the packed center.** Skipped 2026-10-17. A temporary build read AMF's per-frame QP statistics (`AMF_VIDEO_ENCODER_STATISTICS_FEEDBACK`, requested on each input surface). At .25/.25 and 300 Mbps per eye, a quick headset test averaged QP 4.0-5.3 per 5 s window; most windows had every block at QP 4, and the worst frame averaged 10 with blocks up to 24 (QP 38 only during loading). The encoder reports min QP 0 but never went below 4, so 4 is its effective floor on this GPU, and frames used about 330-350 KB of the 416 KB budget. The center is already quantized at the floor, so moving bits toward it cannot raise its quality. Statistics feedback did not measurably change encode time. Requesting PSNR feedback as well (`AMF_VIDEO_ENCODER_PSNR_FEEDBACK`) stalled this driver after 16 frames per eye, its input queue size, and never returned a PSNR value.
5. **Encoder settings A/B.** AMF quality preset, and rate control: CBR with a one-frame VBV cannot move bits between easy and hard frames. Rate control has little to act on while QP sits at its floor; only the quality preset (motion search, mode decisions) can still matter.
6. **4:4:4 foveal inset.** Tested 2026-10-17 with PyroWave at 1000 Mbps, .25/.25, 2240x1024 for both eyes:
   - **Fix found along the way:** the PyroWave 4:2:0 client expanded chroma by repeating each sample over its 2x2 block, which shifted color by half a texel and stepped colored edges. It now upsamples bilinearly from center-sited samples (`alvr/client_core/build.rs`). With that fix and the bitrate at 1000 Mbps (the dashboard maximum) instead of the session's 400, both 4:2:0 and 4:4:4 looked great on the Pico.
   - **Pico decode cost** (client `PyroWave decode split`, 120-frame averages): 4:2:0 took 9.1-10.0 ms of GPU per frame (wavelet 7.0-8.3 ms, chroma expand 1.1 ms) and held 90 fps. 4:4:4 took 13.5-14.4 ms (fused wavelet 12.7-13.4 ms) and decoded only about 67 fps. The statistics showed about 20 ms decoder latency for both.
   - **Visible difference:** with the "4:2:0 chroma preview" setting the client shows the 4:4:4 stream on the left half of each eye and the same frame reduced to 4:2:0 on the right half. 4:4:4 looked "a little more vibrant". The gain is real but small.
   - **Foveal 4:4:4 inset (experimental, off by default):** setting "Foveal 4:4:4 inset" under Video. Next to the two per-eye H.264 streams, the server copies an S x S square (default 512) from the 1:1 center of each eye's packed frame, following the per-frame gaze shift, and sends both squares side by side as one PyroWave 4:4:4 picture (packet `eye_index` 2, with the per-eye origins in the header). The client decodes it with a third decoder and draws each half over the same pixels of that eye's staging texture after the H.264 copy. The H.264 center is left intact, so a frame whose inset is late is shown without it in both eyes and stereo stays matched.
     - Tested 2026-10-17 at 512 px and 250 Mbps: 90 fps held, every inset received. Server copy+encode took 5.2-6.5 ms per frame, overlapping the AMF encodes; frames hit the 347 KB budget. Client receive-to-decoded was 5.5-6.0 ms (3-5 ms GPU).
     - **Flicker:** only 55-75% of pairs carried their inset; the rest were presented before it finished decoding, and each miss shows the square switching off. Waiting up to 4 ms for a late inset ("max wait ms") rarely engaged: 0-43 pairs per 5 s waited, 0.2-3.4 ms on average, while 90-200 still missed. [INFERENCE] The wait is cut short by the render loop's frame poll deadline, because the H.264 pair itself completes late in that window. Next: measure how much time is left when the pair completes, or start the inset decode earlier.
     - **Visible square:** the inset's colors differ from the H.264 pixels it covers. Every 5 s the client compares the left-eye square before and after drawing it. The mean difference (H.264 minus inset) is small (R -0.5 to -4, G -1 to +0.5, B -0.3 to -2.7 levels), but the per-pixel fit H.264 = M * inset + offset shows R and B gains of 0.8-0.95 with cross terms from G of 0.03-0.2: H.264 colors are less saturated. 4:2:0 alone also pulls the fitted gains below 1 on detailed content, so the next measurement should fit block averages (for example 8x8) to separate a matrix or range mismatch in the AMF RGB-to-YUV / Adreno YUV-to-RGB path from chroma detail. AMF's converter color profile is left on auto (`VideoEncoderAMF.cpp` `MakeConverter`), and the client applies `FIX_LIMITED_RANGE` on top of the driver conversion.
     - **Gray flashing square (fixed 2026-10-18):** on detailed content such as a blossoming tree, the inset sometimes decoded with little or no color. The PyroWave encoder writes every block's unquantized payload to a scratch buffer before rate control, without a bound check, and sized that buffer at 2 bytes per pixel, enough for 4:2:0 but not for 4:4:4's twice as many samples. Blocks past the end, chroma first, were lost. On the PC, a 1024x512 4:4:4 noise frame at 833 KB decoded with luma RMS error 37 before and 5.8 after; a 2240x1024 4:4:4 frame decoded with all of Cb gray before. The buffer is now 2 bytes per sample (`deps/pyrowave/pyrowave_encoder.cpp`, local commit in that repo). This also affected the full-frame PyroWave 4:4:4 mode.
   - **H.264 extra band (not built):** the missing chroma could instead travel as gray (R=G=B) pixels in an extra band of each eye's H.264 frame and be recombined in the client staging pass. The client only ever sees driver-converted RGB, so raw U/V cannot be carried. A 320x320 inset adds 19% encoded pixels per eye, the whole sharp center 72%; both share the 220 Mbps per-stream cap.

## Per-eye timing investigation

The 2026-10-17 headset run showed roughly one server-frame interval of right-eye skew, even though the CPU `Finish()` calls were only about 0.5 ms apart. `Finish()` duration is not a timestamp-matched output or network-send measurement.

The server now reports five-second aggregates without per-frame log messages:

- `AMF output eye`: submitted/completed counts, older/newer/missing output timestamps, calls finishing without the current picture, and input-to-output latency. Latency uses the start-time property on the returned buffer, not the newest submitted picture.
- `Per-eye socket completion`: matches final packets by frame timestamp. Reports signed right-minus-left enqueue and socket-completion skew, per-eye write and enqueue-to-completion times, and errors/unmatched pairs. Socket completion means OS handoff, **not headset delivery**. Storage is a fixed 64-entry history, owned by the existing writer thread.
- `Per-eye Finish calls`: CPU call durations only, explicitly not a send-gap measurement.

Interpretation: older AMF timestamps identify encoder backlog; large enqueue skew puts the delay before the writer; small enqueue skew with large socket-completion skew puts it in the writer/transport handoff. Small socket skew but large headset arrival skew puts it farther downstream, including adb and client receive queuing. A small arrival-to-decode skew difference does not establish low absolute decoder latency.

The RX 5700 XT probe confirmed that `QueryOutput` can return `AMF_REPEAT` immediately despite a configured 1000 ms query timeout. The pipeline now retries empty/repeat responses within that existing one-second wall-clock budget, regardless of advertised timeout support. Ready output still takes one query and no sleep; terminal errors do not retry. It does not force output timestamps to equal the newest input, which would break intentionally buffered encoder modes.

The probe reproduced permanent right-eye backlog only by deliberately leaving one output pending, not spontaneously during normal paced encoding. Retrying an empty query recovered pending output in the probe; this is a verified failure-mode correction, **not yet proof that it resolves the headset symptom**. No unconditional GPU flush, extra encoder thread, bitrate reduction, or extra frame-pairing wait was added.

Three spin tests on 2026-10-17 (same world, 90 Hz) looked correct on the headset. Client new matched pairs tracked server frames one-to-one, so the gate drops no frames. Two problems remain, both on the PC side:

- **Frame rate under load.** Server frames fell to about 25 fps in heavy stretches. The present path waits for the previous encode, and the submit-plus-left-`Finish()` time grew to 35–37 ms while frame sizes stayed flat, so frame time tracked encode time. With .25/.25 (43% fewer encoded pixels) the slow stretches were unchanged: 134 frames per 5 s at 35.5 ms. The stall is therefore not encode work; GPU contention with the game is the likely cause. The D3DKMT GPU priority fix failed in every run (normal launch, elevated dashboard, direct launch), so encoder GPU priority remains untested.
- **Withheld pairs.** The right eye arrives after the left because the two AMF encodes finish sequentially: about 2.7 ms at .45/.40, 1.9-2.1 ms at .25/.25. At a steady 90 fps this withheld well under 1% of pairs, but when frames stop aligning with vsync about 20-30% of new pairs show one refresh late, close to the skew/11.1 ms ratio. Overlapping the two encodes would recover most of that.

### Atomic stereo presentation

The client must not display different video timestamps in the two eyes. Encoder/network timing improvements reduce skew but cannot enforce that display invariant.

- `StereoFrameGate` admits only equal-timestamp eye buffers newer than the last presented pair. It retains the leading candidate across refresh deadlines and advances only the lagging eye. A successful dequeue invalidates the previous candidate even if the replacement is stale or invalid.
- No complete pair by the existing deadline: reproject the last complete pair at the current vsync, without uploading either candidate. Before the first pair or after decoder reset, both views are black. Side-by-side video remains one atomic image.
- Pose and foveation metadata belong to the committed pair, including repeats. A pair with expired metadata is discarded rather than unpacked with another frame's gaze center. Swapchain acquisition failures do not commit candidates.
- The bounded Android image queue protects the currently borrowed image from overflow and acquisition-error cleanup. Queue capacity is preallocated; a stopped decoder retains its image reader until the source releases the held image.
- The renderer rejects partial uploads independently of the pairing loop. Its staging textures are initialized through wgpu once at construction so lazy initialization cannot erase the first raw GLES upload.

The polling deadline remains 80% of a refresh interval. There is no extra pairing wait, image copy, encoder thread, or per-frame initialization clear. Repeats skip staging uploads. Missing matches deliberately reduce the rate of new video frames instead of sacrificing stereo consistency; this does not claim higher encoder throughput.

`Stereo presentation` reports new matched pairs, repeated pairs, refreshes waiting for the first pair, and refreshes with mismatched candidates withheld. A withheld candidate is **not** a displayed stereo mismatch. Arrival/decode skew is sampled from committed timestamps.

Verification on Pico 4 Enterprise: real AHardwareBuffer/GLES/wgpu readback confirmed black startup with null/partial inputs, immediate first complete pair, unchanged stereo images after null/either partial input, black after reset, complete-pair recovery, and side-by-side handling. Five pairing regressions and five decoder queue regressions passed, covering delayed/dropped/reordered frames, invalidated pointers, reset, expired metadata, overflow, and teardown. Headset spin tests are summarized above.

## Done

- Peripheral pixels are box-filtered over their source footprint when packing, instead of one bilinear tap. This removes the shimmer of sub-pixel detail such as foliage in the periphery, and stops edge pixels from sampling the other eye.
- The client copied each decoded H.264 frame into its staging texture with a `mediump` fragment shader. That can be fp16 (Adreno), which rounds the sampling position by up to about a quarter texel across a 1120 texel wide frame, so the linear sampler blended neighbors and softened the image, most toward the right and bottom. `staging_fragment.glsl` now uses `highp`. Found while comparing the H.264 picture against the 4:4:4 inset; not yet compared on the headset by itself.
- The client staging texture used the swapchain's sRGB format. The decoded picture is already gamma-encoded, so writing it encoded it a second time in 8 bits: only 183 of 256 levels survived, 31 of 64 in the brightest quarter, which bands bright gradients. The colors were right because the stream pass decodes on sampling. The staging texture is now the non-sRGB variant (`alvr/graphics/src/stream.rs`). This also affects the PyroWave inset, and the inset color check now reads true 8-bit values instead of double-encoded ones.
- Color correction's lighten-only saturation boost hard-clipped bright saturated colors. At the session's 1.85x (saturation 0.85), pure red flattened from sRGB code 205, green from 222, and blue from 196. The boost is now scaled per pixel: up to half of the tightest channel's headroom it is kept, and past that it rolls off toward the ceiling with matching slope. All channels are scaled alike so the hue holds (`ColorCorrectionPixelShader.hlsl`, `color.comp`). On a pure red ramp the flat top shrinks from 51 to 30 input codes, and neutral colors are untouched. Brightness and contrast act in linear light. Contrast c with brightness below `0.5 c / (1 + c)` crushes shadows: the session's 0.018 with contrast 0.05 turned sRGB codes 0-17 black. It is now 0.0238, which keeps black at 0 and crushes nothing.

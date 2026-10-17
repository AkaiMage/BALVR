## Goal

Make the foveal region of a foveated-encoding stream look as close as possible to a direct DisplayPort link, even if only over a small region. Current test setup: Pico 4 (eye tracked), AMD RX 5700 XT (AMF), H.264+ over a wired connection.

## Where the fovea loses quality

ALVR's own passes are lossless in the center:

- The server pack (`CompressAxisAlignedPixelShader.hlsl`, `ffr.comp`) takes one tap per output pixel at the source texel centers, so it copies the center exactly. Offline the center matched the unfiltered reference exactly, apart from the single pixel row at each vertical boundary of the center region.
- The client unpack (`alvr/graphics/resources/stream.wgsl`) is 1:1 in the center when the swapchain size equals the transcoding size and the reprojection is a pure translation.

What remains:

| Loss | Where |
|---|---|
| Codec bits per pixel | H.264+ is capped at 300 Mbps per encoder (`VideoEncoderAMF.cpp`). Per-eye mode can request 600 Mbps total; wired transport capacity and queuing must be measured rather than assumed sufficient. |
| Render density | The default transcoding width (2112) is about the Pico 4 panel width (2160). A DisplayPort headset renders around 1.3-1.4x per axis so the lens center is 1:1 with the panel. |
| Chroma | Every encoder path is 4:2:0. Neither AMF H.264/HEVC nor the Pico hardware decoder does 4:4:4. |
| Center bitrate map | Built once at the eye midpoint, ignores the foveation center shift, and its falloff reaches twice its radius. Average importance is 9.6 inside the sharp center and 6.3 outside. Only 69-80% of the sharp center gets full priority, depending on gaze. |

## Bit budget

300 Mbps at 90 Hz, assuming bits spread evenly over the encoded frame (edge ratio 4/5):

| Config (transcoding width, center size) | Encoded per eye | Sharp center (MP, both eyes) | Frame (MP) | bpp, one stream | bpp, per-eye streams |
|---|---|---|---|---|---|
| Now: 2112, .45/.40 | 1248x1120 | 1.59 | 2.80 | 1.19 | 2.38 |
| 2112, .25/.25 | 928x864 | 0.55 | 1.60 | 2.08 | 4.16 |
| 2752 (1.3x), .25/.25 | 1216x1120 | 0.94 | 2.72 | 1.22 | 2.45 |
| 2752 (1.3x), .20/.20 | 1120x992 | 0.59 | 2.22 | 1.50 | 3.00 |

At the current settings the sharp center is 57% of the encoded frame, so there is little to take bits from.

## Plan

1. **Per-eye streams with foveated encoding.** Each eye gets its own AMF H.264 encoder and decoder at 300 Mbps, which doubles the bits per pixel. Implemented and tested on the headset; atomic stereo presentation now withholds unmatched frames rather than displaying right-eye skew.
2. **Smaller center with eye tracking.** Settings only. A .25/.25 center gives about 1.75x the bits per center pixel. The center must stay larger than gaze error plus tracking latency.
3. **Supersampled fovea.** Raise the transcoding width and `emulated_headset_view_resolution` together with a smaller center. The encoded frame stays about the same size while center density rises 1.3x. Costs GPU render time.
4. **Center bitrate map that follows the packed center.** Use the packed center rectangle, update it per frame from the foveation center shift, and steepen the falloff. Only pays off once the center is small (step 2).
5. **Encoder settings A/B.** AMF quality preset, and rate control: CBR with a one-frame VBV cannot move bits between easy and hard frames.
6. **4:4:4 foveal inset.** Either a second stream carrying the missing chroma, or a PyroWave inset for the gaze region. The PyroWave client already decodes 4:4:4; the server hard-codes 4:2:0 (`VideoEncoderPyrowave.cpp`). A 512x512 4:4:4 inset is about 570 Mbps uncompressed at 90 Hz. Large project.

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

- **Frame rate under load.** Server frames fell to about 25 fps in heavy stretches. The present path waits for the previous encode, and the submit-plus-left-`Finish()` time grew to 35–37 ms while frame sizes stayed flat, so frame time tracked encode time. The D3DKMT GPU priority fix failed in all three runs (normal launch, elevated dashboard, direct launch), so encoder GPU priority remains untested.
- **Withheld pairs.** The right eye arrives about 2.7 ms after the left because the two AMF encodes finish sequentially. At a steady 90 fps this withheld well under 1% of pairs, but when frames stop aligning with vsync about 20–30% of new pairs show one refresh late, close to the 2.7/11.1 ms ratio. Overlapping the two encodes would recover most of that.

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

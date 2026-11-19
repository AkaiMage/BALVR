# Changelog

## Unreleased

* New "Grain filter" under Video, on by default, removes a game's dither and film grain before encoding. Beat Saber adds noise of about one 8-bit level of linear light, which sRGB stretches to 7-12 levels in its dark scenes; it changed on every frame, so the encoder spent its bitrate on it and the picture came out soft. Each pixel is averaged with its neighbors that differ from it by at most 1.5 levels of linear light, and only where its 2x2 block looks like grain: grain's brightness steps are independent from pixel to pixel, while real texture is smooth over a pixel or more. On a Beat Saber frame the grain fell from a median of 6 levels to 1, edges and stars included; faint texture smooth over 1 or 2 pixels came through unchanged, and texture as fine as single pixels kept 83%. It runs before color correction, whose sharpening amplified the grain, and took 0.95 ms of GPU time per 5120x2560 frame on an RX 5700 XT, 0.65 ms where nothing looks like grain. AMF's "Use preproc" removed the grain too, but cut the frame rate from about 80 to 60 fps.
* Adaptive bitrate gives each eye's H.264 stream up to the headset decoder's 220 Mbps again. The decoder limit was applied to both eyes together, so the picture stayed at 220 Mbps in total and each eye got 110 Mbps however fast the link was. Content with fine full-screen noise, such as Beat Saber's grain, used the whole 110 Mbps on every frame and came out soft, as if rendered at a lower resolution.
* Games on BALVR's OpenXR runtime reach the headset at the full refresh rate. When the game's GPU work and the encode together took longer than one refresh, the compositor dropped the next frame instead of waiting for the encoder, so Beat Saber at 90 Hz showed 45 new frames a second. `xrEndFrame` now waits for the previous encode, as SteamVR's driver does, for at most 200 ms.
* Games on BALVR's OpenXR runtime get the foveal 4:4:4 inset, as SteamVR games do. The runtime's compositor encoded no inset, so the headset showed only the 4:2:0 H.264 picture where the eyes look. Its size and Adaptive bitrate share come from the SteamVR driver's stream.
* Games get the headset's eye gaze. The headset declares eye gaze support and feeds SteamVR's `/eyetracking` input, so SteamVR offers `XR_EXT_eye_gaze_interaction` (SteamVR 2.12 or newer) for eye-tracked foveated rendering, such as Quad-Views-Foveated or OpenXR Toolkit, and for gaze input. BALVR's own OpenXR runtime offers the extension too: the eye gaze interaction profile reports `/user/eyes_ext/input/gaze_ext/pose` from the point between the eyes, with `XrEyeGazeSampleTimeEXT`, refreshed by `xrSyncActions`. Games get the raw gaze, invalid while the eyes are closed. The runtime now also tells the game when its interaction profiles become current. "Eye gaze for games" under Eye tracking, formerly "SteamVR eye gaze", turns both off; changing it restarts SteamVR, and saved sessions keep their choice.
* Leaving a game on BALVR's OpenXR runtime no longer leaves SteamVR's view in blocks over the game's last frame. SteamVR's encoder went on from reference frames the headset never decoded; it now starts with a key frame when the runtime's session ends, including when its compositor is killed. `balvr_openxr_smoke.exe --live-gaze` prints the headset's gaze through the runtime for 20 s.
* The session log reports eye tracking every 5 s: samples without a gaze, samples below the blink openness and where those looked, and the openness range. On Pico 4 Enterprise a closed or unseen eye still comes with a gaze, pointing straight ahead, so the openness is what marks it not valid; looking down far enough that the lid covers the pupil reads as closed too.
* The VR stream's sharp region follows the eyes more closely. A saccade's landing is no longer eased in over the 30 ms gaze filter: a sample more than 3° from the filtered gaze is taken as is, so the filter smooths only tracker noise and slow movement. While the head turns, the gaze is counter-rotated by the head motion predicted for the frame, as the eyes do when they hold on something, instead of trailing by the prediction time. A blink holds the last gaze instead of following the eyelid.
* On Pico 4 Pro and Enterprise the headset reads each eye's gaze and openness from Pico's eye tracker. Where the two gazes cross gives a fixation distance: each eye's sharp region is centered on that point from its own position, instead of both following one ray from between the eyes, which is off by about 3.6° at 0.5 m. VRChat OSC and VRCFaceTracking get left and right eye gazes that converge on it instead of one combined gaze, and SteamVR games get it as the gaze target.
* VRChat OSC face tracking carries pupil size from Pico 4 Pro and Enterprise eye tracking in the `EyeDilation` and `EyeConstrict` keys of `/tracking/face/v1`, which were always 0. Pico reports pupil size in an undocumented unit (about 26 to 33 in a bright scene), so each eye's size is placed between the smallest and largest it has shown while open, as VRCFaceTracking does: the middle is neutral and the keys stay neutral until the light has changed the pupil by 15%.
* Eye tracking has its own settings section, separate from face tracking: "Eye-tracked foveated encoding", "Eye gaze for games" and the OSC override moved there from Face tracking, so turning face tracking off no longer turns them off, and on Pico the headset starts its eye tracker for them without face tracking. Saved sessions keep their choices.
* "Social presence" (VRChat OSC or VRCFaceTracking) moved out of Face tracking to its own setting under Headset, so it works with face tracking off: VRChat and VRCFaceTracking still get eye gaze and eyelids, and the headset starts its eye trackers for them. Face expressions, and with them the `/tracking/face/v1` blob, still need face tracking. A saved session sends exactly when it did before: off if face tracking was off.
* AMF "Center bitrate priority" follows the eyes in VR and is on by default. Its map was built once around the lens center and boosted the wrong blocks whenever the gaze moved the sharp region; it now covers the region each frame was packed around, the right eye mirrored as packed, and is rewritten only when that region moves. It no longer replaces the bitrate with a fixed 220 Mbps (H.264) or 160 Mbps (HEVC) per eye, which ignored Adaptive Bitrate and the link: Adaptive or Constant bitrate sets the total and the map only shifts it toward the center. The "H.264+ bitrate" and "H.265+ bitrate" settings are gone, and the codecs are listed as H.264 and HEVC.
* Client-side foveation is on by default, and the headset's VR stream swapchain uses eye-tracked foveation where the runtime supports it (`XR_META_foveation_eye_tracked`, as on Pico 4 Enterprise), so the full-resolution shading follows the eyes like the stream's sharp region instead of staying at the lens center. Runtimes without it keep fixed foveation. Saved sessions keep their setting.
* When eye tracking stops for longer than the 1 s hold, the VR stream's sharp region eases back to its configured position over half a second instead of jumping there, and a frame rendered for a tracking sample the filter skipped keeps the latest gaze. The headset log warns at stream start when the eye tracking permission is missing.
* Update the streamer and headset app together. Input and protocol IDs now use a fixed hash so toolchain updates cannot change them.
* Fix headset crashes on oversized decoder input, audio buffer overflows, and headset startup hangs when the decoder fails to initialize. Microphone capture now stops on disconnect, and the headset throttles key-frame requests while waiting for a new picture.
* Fix dropped disconnect notifications and lock-order hangs in the streamer. Control and stream packets are size-checked, and the local dashboard API rejects nonlocal Host headers.
* SteamVR's driver no longer overwrites global IPD at startup. Fix swap-set destruction and partial creation, keep encoder errors from terminating SteamVR, and honor the configured minimum key-frame interval.
* The PC OpenXR runtime paces from frame deadlines instead of adding a full refresh period to each game frame. Depth and skipped swapchains no longer stall on the compositor, and destroyed swapchains release their shared textures and handles.
* Save dashboard settings atomically and keep the existing session file if it cannot be loaded. SteamVR shutdown no longer blocks the dashboard UI, and launcher download failures are shown instead of silently disabling installs.
* Use measured time for desktop panel controls, release the headset's Wi-Fi locks when the client closes, and disable the periodic foveal color readback in release builds.
* Android CI prepares the client dependencies, and Meta/Pico store packages use `balvr.client` rather than the development package ID.
* Small saturated details keep their color with AMF H.264 and HEVC. A red petal next to a darker color no longer goes dull and dark outside the foveal 4:4:4 inset, so the inset stops showing up as an eye-following spot of brighter color. The streamer now picks the 4:2:0 chroma that best survives the headset's reconstruction instead of a plain 2x2 average, and sets each luma sample so its pixel keeps its brightness. Flat areas and gradients are unchanged. This costs about 0.35 ms more GPU time per eye on an RX 5700 XT.
* VBAQ/CAQ is on by default for AMD encoders, matching the spatial adaptive quantization NVENC already had on. A smooth gradient such as snow no longer breaks into bands and blocks when detailed content like foliage fills the rest of the frame. Saved sessions keep their setting.
* The dashboard lists the PICO Motion Trackers connected to the headset while streaming, each with where it is worn and its charge, such as "Left ankle: Tracking · 100%". Positions are Waist, Left ankle and Right ankle, as Pico's body tracking assigns them; a tracker shows as "Motion tracker" until it has. Pico reports the charge in steps of 10%. "Not tracking" means the trackers still need calibrating or body tracking is off. The headset reads them from Pico's tracking service once a second, so a tracker turned on or off shows within about a second. This replaces the Hips, Left foot, Right foot and Body rows, which showed body parts estimated by body tracking, such as the hips with only ankle trackers, as tracked.
* Pico Motion Trackers work without setup. Body tracking is on by default, and existing sessions turn it on once; turning it off afterwards sticks. SteamVR gets each body tracker the first time it is tracked instead of at SteamVR start, so trackers connected mid-stream appear and body tracking settings no longer restart SteamVR. Pico's calibration app opens only when connected trackers report they are not calibrated, including trackers connected during a stream, and no longer for headsets without trackers.
* Redesign the dashboard around Overview: headset pairing and connection, optional trackers and hands, and separate desktop/VR on/off cards with start/stop controls. Add a blue-toned theme and a guided Headset setup page. Settings, performance, the full settings tree, logs, installation, debug and alternative runtime controls are under an expandable Advanced menu. Technical connection controls and setup resets are opt-in; everyday tips no longer recommend codec tuning. Saved streaming settings are unchanged.
* Make dashboard setup wired-first: prepare the connected Pico 4 Enterprise while both streamers are stopped, show actual USB preparation/authorization/error states, and open the client once per attachment when automatic launch is enabled. Dashboard preparation and streamer startup share exclusive USB ownership; closing the dashboard no longer kills shared ADB. Reduce the setup guide to three steps and keep Wi-Fi/firewall/PC microphone tools optional. Remove the duplicate preset Settings page; Advanced > Settings & tools retains the complete settings tree.
* Keep Overview on one screen without a page scrollbar, including at the minimum window size. Use a compact header and a two-by-two status layout, keep streamer actions visible, and open tracking details in a separate dialog.
* Adaptive bitrate is the default for VR and desktop, over USB and over Wi-Fi. Picking Constant starts at 1000 Mbps for VR and 300 Mbps for desktop over USB, and 200 and 100 Mbps over Wi-Fi. Sessions that already chose a mode keep it.
* Streams over USB and over Wi-Fi have separate bandwidth settings: frame rate, bitrate, codec, encoder, foveated encoding, and the foveal inset for VR, and codec, frame rate, bitrate, focus bitrate, foveation, and encoder for desktop. The Wi-Fi values are used over Wi-Fi, including the Wi-Fi fallback after unplugging, so USB keeps the foveal inset while Wi-Fi defaults to it off. Resolution and desktop layout are shared. Advanced > Settings & tools has a USB / Wi-Fi switch that picks which link's values the full tree shows and edits; settings that differ per link carry a USB or Wi-Fi badge and the rest are shared. Existing sessions keep their values for USB and start Wi-Fi from the new defaults.
* The streamer ships the headset app: `balvr_client_android.apk` sits next to the streamer executables. With the USB connection enabled, plugging in a Pico 4 Enterprise without the client, or with a different build of it, installs that APK over adb. Each plug-in checks once, grants the client the microphone, eye tracking, face tracking, and capture-button permissions, and turns on eye and face tracking in the Pico settings, so the headset does not ask for any of them. The session log warns when Pico eye tracking has not been calibrated. A client signed with another key is uninstalled first, which clears its saved data.
* Hands drive a desktop session when that side has no controller. The ray comes off the index knuckle along the bone in the hand, and holds that direction once a pinch starts, so the click does not sway it. A thumb-index pinch clicks and drags, a fist grabs, and two fists scale. A thumb-middle pinch taps a right click or drags to scroll, and a thumb-ring pinch opens the menu on the panel the eyes are on. The index tip pokes the keyboard. Hand tracking has to be on in the headset settings.
* Each desktop panel has a Curve row on its menu. 0° is flat, and up to 90° wraps the edges toward the viewer while the width stays the length of the arc. Clicks land on that curve.
* The virtual keyboard is drawn with the panels, so a panel in front of it covers it and one behind it does not. It no longer sits on its own layer, which both covered every panel and cut through the ones in front.
* Virtual keyboard for desktop sessions: a full-size US layout (function row, navigation block and number pad) that types into the PC's focused window. Hold the capture button and pull the right trigger, or check Keyboard on a panel's menu, to show it; it pops up below the eyes, leaned back toward them, and stays at that lean while it is grabbed, moved and sized like a panel. Press keys with a ray and its trigger, or poke them with the controller tips. Each press ticks in the controller, held keys repeat, and Shift, Ctrl, Alt and Win hold for the next key when tapped, lock when tapped twice, and stay down while held. Keys still down are released if the headset disconnects.
* Audio goes ahead of video. The stream socket locks per shard instead of per packet, and audio and haptics packets jump ahead of video shards waiting for it. Wired (TCP) streams now travel in 16 KB shards so audio interleaves with video there too, the TCP send buffer is capped at 512 KB so video does not queue in the OS ahead of audio, and the headset drops a packet that has no free buffer instead of stalling every stream behind it. Game audio capture hands each batch to a "Pro Audio" scheduled send thread instead of writing to the socket from the capture callback, and the headset's stream receive and game audio threads run at urgent-audio priority. This changes the wired stream framing, so the streamer and headset app must be updated together.
* Fix Adaptive Bitrate draining to 5 Mbps in heavy VR games. The encoder latency limiter weighed encode time against 90 Hz frames even when the game presents 30, and cut its own last target again every update while a GPU busy with the game kept encoding slowly, though fewer bits would not encode any sooner. It now weighs encode time against the frames the game presents and caps from what the link carries. The streamer logs every 5 s what held the Adaptive picture down.
* Fix Adaptive Bitrate dropping a VR stream to 5 Mbps on Wi-Fi. Congestion is now queueing above the link's measured latency floor, not latency above 12 ms, so a slower route or other traffic on the link is absorbed instead of cutting the bitrate every update; a backoff drops to 85% of what was sent, waits while the queue drains, and the climb slows near where the link last congested.
* The foveal inset counts toward the stream's bitrate: Adaptive Bitrate budgets the H.264 picture against what the inset sends, the statistics' bitrate and throughput include it, and the Performance bitrate graph shows it as its own line.
* New "Follow Adaptive bitrate" option for the foveal inset (on by default): with Adaptive Bitrate, the inset takes what is left of the measured link once the picture reaches its maximum, at least a quarter of the link and at most its set bitrate, so on USB it keeps its full bitrate and on Wi-Fi it shrinks instead of starving the picture.
* Desktop packet loss and decoder saturation request an IDR only for the affected stream, gated to at most once every 250 ms until a key frame is accepted, instead of blasting global IDR requests across all streams on every dropped frame.
* Fix Adaptive Bitrate on desktop and VR streaming: desktop sessions now report decode and network round-trip statistics, the decoder latency limiter operates in bits/s instead of bytes/frame (fixing a ~720× bitrate collapse to <0.5 Mbps) and recovers when decode latency clears, static/low-motion desktop scenes hold their bitrate reserve instead of collapsing before a scroll, and adaptive throughput defaults its ceiling to the headset's hardware decoder rating when no manual maximum is set.
* Fix a desktop streamer crash (`0xc0000005`) when capturing a window after the headset disconnected and reconnected, caused by the exiting capture thread tearing down the COM apartment and unloading `GraphicsCapture.dll` under C++/WinRT's cached activation factories.
* Desktop stream and CRT mip chains on the headset stop at 6 and 5 levels instead of running down to 1×1, stream mipmaps build only when a panel of that stream is in view, and copy, CRT, and panel depth framebuffers invalidate transient tile attachments.
* With eye tracking, a CRT panel the eyes stay away from for 5 s bakes at fewer pixels (half density at 15°, down to 35%), stepping past partial scanline pitch to a single-tap pass and returning to full scanline pitch at once when looked at again. Out-of-view CRT panels skip baking until they near the field of view.
* On headsets supporting `XR_META_foveation_eye_tracked`, the desktop panel eye buffers use eye-tracked swapchain foveation, shading fewer peripheral pixels outside the gaze while leaving headsets without eye-tracked foveation unfoveated so wide panels stay sharp off-axis.
* Fix a watched desktop window drawing faster than the headset's refresh rate encoding up to 25% past its frame cap, overflowing the headset's decode queue, and drifting its next due time seconds into the future so it froze briefly after looking away.
* A desktop source the eyes land on runs at the headset's frame rate and is encoded first right away, instead of staying held to the background frame rate until "Look time" (300 ms by default) passes. The look order for bitrate still waits out the look time so a glance does not move the bitrate split.
* AMF "Center bitrate priority" applies to foveated desktop streams too, and its map follows the full-resolution region in each view as the gaze moves it.
* With eye tracking, a desktop panel the eyes are away from is streamed at fewer pixels. Its pixel density falls toward 60% as the gaze moves away, at most one detail step below a panel under the eyes, and a drop caused only by looking away waits 5 s (2 s when the panel itself looks smaller). It rises at once when the eyes come back, which rebuilds that stream's encoder. Without eye tracking the head direction stands in for the gaze, so nothing drops.
* With eye tracking, a foveated desktop stream's full-resolution region is no larger than about 24° of its panel, three times the 8° radius the eyes see sharply. It shrinks on a panel wider than about 60° and encodes fewer pixels. "Center region size" is now the largest it gets, so a smaller panel costs no more than before. The headset reports the radius per source in steps of 1.25×, so the encoder is rebuilt only when a step changes.
* The desktop gaze point is sent once the eyes have rested 20 ms instead of 50, so the full-resolution region follows a saccade's landing sooner. A point that keeps moving is still sent every 50 ms.
* An unfocused desktop video keeps its background frame rate. Its encode does not fit in the gap before the looked-at stream's next frame, and it had been held to a 250 ms freeze floor, about 4 fps while that rate was 30.
* Replace the egui dashboard with a GPUI one. Home, Devices, Settings and Performance cover everyday use. The full settings tree, logs, installation tools and debug actions are under Advanced.
* Drop egui. The launcher and mock client use GPUI, and `alvr_gui_common` is removed.
* About links to this fork on GitHub. Discord, upstream releases, and Open Collective are removed.
* The product name is BALVR. Window titles, the headset app label, and the Windows dashboard executable use that name.
* Show the build's short Git commit hash in the dashboard title, sidebar, About page, and headset lobby instead of the development version. Protocol compatibility and saved-session versioning are unchanged.
* Fresh installs use the BALVR package id, SteamVR driver name, and discovery service. An existing ALVR install will not update in place.
* The source tree, crate names, C++ symbols, and install paths are `balvr`.
* Fix `rebuild.ps1` startup after the BALVR rename: use the existing external LLVM installation under `%LOCALAPPDATA%\alvr-build` when `LIBCLANG_PATH` is unset.
* The settings schema crate is in-tree. The build no longer fetches it from alvr-org.
* Drop unused dependencies: ash, the Tracy profiling feature, and crates no source file imported.
* Drop `statrs` and `open`. Graph scaling and opening an install folder no longer need them.
* Fix SteamVR startup after the BALVR rename: unregister other ALVR/BALVR installs by driver manifest, not folder name, so they cannot claim the HMD or dashboard port. Unrelated drivers remain registered.
* Use the current Pico 4 session as the settings default: color correction on, PyroWave chroma 4:4:4, the foveal inset on at 400 px and 600 Mbps, and Pico 4 headset and controller emulation.
* Default preferred FPS to 90, encoder quality to Balanced, microphone on, hand prediction on, controller velocity cutoffs off, and SteamVR launch to direct.
* Fix overlapping Advanced settings labels and dropdowns. Keep editors and reset buttons together, wrap crowded controls and toolbars, and move settings navigation above the form in narrow windows.
* The Pico capture button is a session control while BALVR is open. A tap recenters. Hold it and pull the right trigger to toggle a user-facing passthrough circle on that hand. Buttons pressed during that hold, including the trigger, are not forwarded to SteamVR. The press is not forwarded as a game button. While the activity is resumed it sets `pvr.app.data.disable_camera_key`, which is what makes Pico skip the screenshot; that write needs `WRITE_SECURE_SETTINGS`, granted over adb at install.
* Widen the dashboard sidebar so the full "Launch BALVR OpenXR" button label fits.
* Restyle the desktop-streamer panel menu with a rounded dark surface, left-aligned text, clear hover and selected-source states, and a scroll indicator. Remove unused placeholder controls, fit the source picker within resized panels, and ellipsize long window titles by rendered width.
* Fix desktop source switching freezing on the previous picture: release the encoder frame slot while a window capture is warming up or capture preparation fails. Reset capture GPU resources and initialize WinRT on each capture thread when restarting the encoder.
* Held desktop-streamer panels move like XSOverlay's: the picture eases after the hand and turns to face you with its top edge level, so a wrist twist no longer tilts or skews it. Check "Allow rotation" on a panel's menu to make it copy the controller's angle instead; unchecking it levels the panel again. Duplicates keep the setting.
* Duplicate panel places the copy at 85% size just in front of the original instead of beside it, so it stays in the same spot with the original's edge showing around it. The copy keeps the original's source, aspect ratio, angle, and rotation setting.
* The desktop streamer no longer pretends the desktop is a VR eye view. It has its own settings (picture, codec, layout, decoder, audio) and sends numbered desktop video streams. Layout is either one shared picture (1080p, 1440p, or 4K) or one picture per shown source, with the long side from settings. The headset draws each panel as geometry in an eye buffer, so a diagonal cross shows the nearer surface, and draws the controller rays over the panels. Changing the picture format reconnects the headset; encoder knobs rebuild in place.
* A second desktop source, and each one after it, gets its own picture at the layout's long side. Packing them into one 1440p frame was leaving a third 16:9 window at about 850x480.
* A window capture copies only the window's content size. The capture surface is larger, and the extra texels were black padding on the bottom and right of the panel.
* The desktop ray and its hit ring are shaded from distance, so the edges stay smooth in the full-view layer. The ring has a soft dark halo so it reads on a bright window.
* With more than one desktop picture, the source you look at gets the most bitrate. Each source looked at less recently gets half as much per pixel by default. The headset reports the source under the eye gaze, or the head direction without eye tracking. A look counts after 300 ms. A click or scroll counts right away. A background picture that is barely changing keeps twice what it uses and lends the rest. No picture gets more than the headset's decoder takes (220 Mbps H.264, 160 Mbps HEVC on the Pico 4 Enterprise); what is left over goes to the next source in look order. "Focus bitrate" under the desktop picture settings sets the falloff, look time, per-picture minimum, and lending, and changes apply without a reconnect.
* A desktop stream's encoder gets a new bitrate only when its share moves by a quarter or more, so lending small amounts back and forth no longer reconfigures it several times a second.
* When the headset replaces a desktop stream's decoder, it asks for a key frame of that stream. The stream's new key frame could arrive before the new decoder config and go to the old decoder, and the new one then built every picture on a frame it never had. Part of a panel stayed wrong until the next key frame, often seconds later.
* A desktop stream is encoded only when one of its sources changed, plus a few frames after it stops so the still picture sharpens, or when a key frame is owed. Windows hands out a new window frame on every desktop refresh while anything on screen moves, so each new frame is compared with the last one on the GPU. A still window no longer costs as much encoder time as a video; with seven sources every stream had dropped to about 30 fps. With focus bitrate on, the source looked at most recently is encoded first and on time, as soon as its window draws a frame rather than on the next tick, and the others share the encoder's time around it, held to "Background frame rate" (30 fps by default). Each encoder spreads its bitrate over the frames it really encodes, so a stream showing a 30 fps video gets its whole share instead of a third.
* The headset draws each desktop panel as geometry in the eye view, so a diagonal cross shows the nearer surface. Empty pixels stay transparent so passthrough shows around the panels. A tighter frustum was an opaque card on Pico.
* A desktop window list refresh no longer focuses every streamed window in turn. Choosing a window, or clicking it, still raises it.
* A minimized window stays in the desktop source list at its restored size, and its panel keeps the last picture. A fullscreen game minimizes on alt-tab and was dropping out of the list, taking its panel's stream with it.
* Choosing or clicking a window that is not responding no longer stalls the desktop streamer. Raising a window no longer waits for it to answer, and a hung window is not raised. Until the hung app was closed, other panels went blank when their source was changed.
* A window capture restarts when its picture size changes, when a video stops delivering frames, or when that window just regained focus with none. Focusing another panel was leaving a fullscreen video frozen.
* The panel menu is its own quad layer, drawn at about 128 pixels per button row, instead of a few dozen pixels inside the full-view ray layer. Text stays sharp when the menu is open.
* The headset draws the desktop controller rays into the panel layer instead of a full-view layer of their own, except while the panel menu is open, since the menu's layer sits above the panels. With panels and rays in view, the Pico 4 went from 74-78 to 90 fps, and its GPU time per frame from about 13-14.5 ms to about 7-7.5 ms. This also fixes a transparency fault the separate ray layer had.
* The headset logs the GPU time of its desktop passes (picture copies, panel eyes, ray overlay, menu) every five seconds, when the client log report level lets Info through.
* A window a desktop panel shows stays in the source list until it is closed. A window that failed the list's checks for a moment, hidden, cloaked, or untitled, dropped out, and its panel switched to the desktop for good. The streamer logs when it keeps such a window, and the headset logs when a panel's source is gone.
* The desktop panel menu has a red Delete panel button under Duplicate panel. Deleting the first panel moves the first copy into its place. Deleting the last one leaves no panel and stops the streamer encoding; the capture button then places a new panel in front of you.
* While a panel's menu is open, a click on that panel reaches the menu even where a copy sits in front of it. The menu is drawn over every panel, but the copy was taking the click and closing the menu.
* Each desktop panel has its own color settings under Color on its menu: brightness, contrast, saturation, gamma, and sharpening. − and + step a value, the thumbstick sweeps the row under the ray, and Reset color restores the picture. The correction runs in the shader that already draws the panel, so it adds no rendering pass. Sharpening applies only within about 12° of where the eyes look (the head direction without eye tracking), fading out from 8°, so it reads four more texels per pixel only there; at Sharpening 2 on a few of 8 panels, sharpening everywhere had cost about 3.5 ms of GPU time per frame. A duplicate starts with the panel's settings.
* Passthrough no longer goes black for the rest of a desktop session. When the headset sends no frame for about a second, as when a stream starts, Pico tears its passthrough down without telling the app, which kept submitting the dead layer. A gap of more than half a second between frames now recreates the passthrough layer a few frames later, and the gap is logged. A passthrough reinit event from the runtime also recreates it, frames that render nothing carry the passthrough layer too, a stream that wants passthrough asks for it again each second if creating it failed, and creation errors are logged instead of dropped.
* The headset no longer runs out of memory after the panel menu has been opened at many sizes. The menu gets a new swapchain whenever its size changes, and each replaced one stayed allocated: destroying a swapchain deletes its GL textures in the current context, and the runtime's context was current. After about two dozen menu sizes that was 1.5 GB, and Android killed the app along with Pico's passthrough and shell services. Each desktop stream's picture is also one GL texture now instead of an OpenXR swapchain of several images, since only the headset's panel pass reads it.
* Desktop panels are drawn nearest first, so the parts of a panel hidden behind another are skipped before they are shaded. Copies stack in front of their original, and drawn in creation order every layer of the stack was shaded and sharpened where it overlapped. Looking into a stack of 10 copies at Sharpening 2, the panel pass took 1.7 ms instead of 5 ms per frame, and the headset held 90 fps instead of about 66.
* The headset no longer freezes when a desktop stream changes size or a stream is added or removed. Each stream's decoder was built and the replaced one dropped on the render thread, about 60 ms each, so resizing a shown window held the picture for 100 to 230 ms every time the PC picked up the new size. A thread of its own now builds and drops desktop decoders, and the render thread only swaps a finished decoder in.
* A desktop panel whose stream changes size keeps its picture until a frame of the new size arrives. The old picture was dropped at once, so the panel vanished until the next frame, and that frame could still be one of the old size, stretched to the new shape. A frame now goes to the picture its decoded buffer fits.
* Each desktop stream is encoded no larger than its panels need. The headset measures the angle each source's widest panel spans from where you stand and asks for 50 stream pixels per degree, in steps of 960, 1280, 1920, 2560 or 3840 pixels along the long side, so the starting panel keeps its 2560 and a panel twice as far away drops to about half. A step goes up as soon as a panel needs it, and down only after the panel has needed clearly less for two seconds. A far or small panel's stream then costs less to encode, less bandwidth, and less headset memory, and its bitrate goes to the panels that need it. A desktop key frame now carries its parameter sets (SPS and PPS), which the PC used to send only beside the stream, so the headset's decoder follows a size change in place, as it follows a stream's first frame, and the new size shows 50 to 70 ms after the PC announces it. The new size had arrived without them and showed as rows of broken blocks, and building a decoder for each size held the panel for about 170 ms. A newly built decoder starts on its first key frame, and the PC forgets a stream's old decoder parameters when it changes size, so an IDR request no longer sends them again.
* A desktop session's eye buffers are freed when it ends. Each new session in the same app process, as when BALVR is left and reopened or the streamer restarts, left one set of six behind, about 150 MB each time. Destroying a swapchain deletes its GL textures in whatever context is current, and destroying one can leave the runtime's own context current for the next. Every desktop swapchain, the menu's included, now makes the app's context current right before it is destroyed. The PC also forgets the panels' resolution steps when the headset disconnects, so the next connection does not start with them.
* Each desktop panel can limit its frame rate. The panel menu's Color section is now Picture, and its Frame rate row steps through 5, 10, 15, 20, 30, 45 and 60 fps, or Full for every frame the PC encodes. Reset picture lifts the limit along with the color. The PC encodes each source no faster than the fastest panel showing it asks for, so a source with any unlimited panel keeps the full rate. A slower stream costs less encoder time and leaves bitrate to the other streams.
* Each desktop panel can draw an effect over its picture, starting with a CRT. The panel menu's new Effect section picks the effect, then shows its settings: Lines (120 to 1080 scanlines, 240 to start), Scanlines, Mask, Curvature, Glow and Vignette. The picture is resampled to the chosen number of lines, each drawn as a beam that widens as it brightens, through an aperture grille mask, on a curved tube with rounded corners, so a lower line count looks like an older set. Outside the curved tube the panel is transparent. The CRT is drawn into a picture of its own, three pixels a line, only when the desktop sends a new picture or a setting changes, and the panel shows that picture with mipmaps: lines and the mask finer than the panel's pixels are filtered out rather than shimmering as the head moves, so the starting panel shows its lines up to about 240, and more need a bigger or closer panel. On a Pico 4 a CRT costs about 0.1 ms of GPU per frame while the desktop is still and 0.75 ms while every frame changes; panels without an effect draw as before. Color correction applies to the picture under the effect. Sharpening does not, since its one-pixel kernel would fight the scanlines. A panel's effect settings stay while the effect is off, so turning it back on restores them, and Reset effect turns it off and restores the defaults. A duplicated panel takes the original's effect.
* The desktop panel menu is drawn only when it changes, at half the texture density. It was drawn again every frame into a texture the size of its panel, up to 4096×2304 pixels, which took up to 4.5 ms of the headset's GPU each frame, and the compositor read all of it each frame: the headset fell to 30 fps while the menu was open. A still menu now costs no drawing, a change costs about 1.3 ms, and the headset holds 55 to 85 fps with the menu open, depending on the panels behind it. A button row is 64 texture pixels tall, still more than the 25 to 45 display pixels it covers.
* Desktop streams follow where the eyes look and what is in view. A source with no panel in the headset's view stops being encoded and takes no bitrate, and starts again as one of its panels comes within 20° of the view's edge, so it is up to date when it comes into sight. It pauses only after a second out of view, so the edge of a head turn does not stop and start it. Among the sources in view, each gets less bitrate per pixel the farther its nearest panel is from the gaze, half at 20°, on top of the look order; a panel the gaze moves toward gets its share at once, and one it moves away from keeps it for a second, so glances do not move bitrates back and forth. The head direction stands in without eye tracking. Pause out of view and Gaze falloff are new settings under the desktop's focus bitrate. Resolution still follows only each panel's size and distance.
* Desktop streams can be foveated around where the eyes rest. With Foveated encoding on, under the desktop picture settings, each stream's picture keeps full resolution in a center region, 40% across and 50% down by default, and a third of the pixels per axis outside it, squeezed with VR's axis-aligned warp before encoding and restored to full size by the headset's copy pass, so panels, mipmaps, sharpening and the CRT effect see the whole picture as before. A 2560×1440 picture is encoded at 1536×960, 40% of its pixels: with the picture changing every frame the AMD encoder's load fell from 46% to 18%. The region follows eye tracking: the headset sends where the eyes rest once they have stayed 50 ms, past a saccade's path, and while a head turn or the eyes following something carries the point along for longer than a saccade lasts, it sends the point every 50 ms as it goes. The region moves only when half the 8° circle the eyes see sharply would leave it, then centers on them, 0 to 4 times in 5 seconds of reading; each move encodes the whole picture again, and every frame carries the center it was squeezed around. Without eye tracking the region stays in the middle. It is on by default.
* New desktop defaults: a constant 300 Mbps instead of the VR stream's 1000, focus bitrate falloff 0.4 instead of 0.5, no decoder buffering, so the newest picture is always shown, and foveated encoding on. The Maximum buffering slider now goes down to 0. VR defaults are unchanged.
* Desktop panels can show 3D pictures. The panel menu's Picture section has a 3D row: Flat, Half side by side, Side by side, Half top and bottom, or Top and bottom. In 3D the left eye sees the left or top view of the picture and the right eye the other, each clamped to its own view so the two never bleed into each other, and the panel takes one view's shape: a half layout keeps the picture's aspect, a full one halves it across or doubles it down. The controller points, scrolls and clicks in the left or top view, and the panel asks the PC for enough pixels that one view is as sharp as a flat panel of its size. A 3D panel with the CRT effect bakes it once per eye. With foveated encoding, a 3D source that fills its picture is squeezed per view, each around the same point where the eyes rest, so both eyes see full resolution there.
* Desktop panels not looked at blend their frames. A panel whose stream arrives much slower than the headset's rate, such as one held to the background frame rate, fades from its previous picture to each new one over the time between them, every display frame, so its motion reads smoother in the corner of the eye; it shows each picture about one of its frames late, and keeps a second copy of the picture once it starts blending. The panel being looked at never blends, so a slow video being watched shows each frame as it arrives. A stream starts blending when its pictures come more than 2 display frames apart on average, below 45 fps at 90 Hz, and stops below 1.5, within about a tenth of a second of returning to the headset's rate; 60 fps content and two pictures arriving a display frame apart do not start and stop it. Frame blending is a new desktop picture setting, on by default.
* Drop a 2D or 3D video onto the dashboard, or pick one from its new Open video button, to play it on a panel in the headset. The desktop streamer decodes the file on its D3D11 device with Media Foundation into a new source, encoded and foveated like a window, while its audio goes to the default output device and reaches the headset with desktop audio. The headset opens a new panel for it in the 3D mode its name or size suggests, such as `HSBS`, `Full-OU` or an untagged 3840×1080 or 1920×2160 picture. Pointing at a video panel, or pausing it, shows a control bar along its bottom edge with play, pause and replay, a scrub bar with times, volume keys and close; clicking the picture plays or pauses, and the thumbstick left and right seeks by 10 seconds.

## v20.11.0

* Add flatpak launcher (by @failboat78 #2207)
* Fix Linux/Nvenc error popups (by @failboat78 #2338)
* Add debug groups (by @zarik5 #2332)
* Fix black screen on Focus 3 (by @zarik5 #2346)
* Fix launcher installation popup (by @zarik5 #2356)
* Fix crash on invalid haptics (by @zarik5 #2355)
* Rework logging (by @zarik5 #2351)
* Disable "Adapt to framerate" by default (by @zarik5)
* Show body skeleton in lobby (by @zarik5 #2366)
* Add multimodal input (by @zarik5 #2367)
* Fix high CPU usage on Linux (by @The-personified-devil #2372 #2375)
* Fix stream being half width resolution (by @zarik5 #2378)

## v20.10.0

* Internal refactors of the client graphics (wgpu) and server code architecture (by @zarik5)
* Fix Quest 3 not supporting 120Hz (by @The-personified-devil)
* Tracking timing jitter (by @zarik5 #2285)
* Support VRChat hand tracking (by @ReinaS-64892 @AdalynBlack @zarik5 #2295, @zarik5 #2313 #2323)
* Fix crash with some games (by @szneqz #2309)
* Fix crash when shutting down launcher (by @zarik5 #2320)
* Fix crash with vibration on Focus 3 (by @zarik5 #2324)

### v20.9.1 (2024-07-06)

* Fix performance issues on lobby room.

## v20.9.0 (2024-07-06)

* Display license inside the dashboard (by @zarik5 #2117)
* Add GPU checks for Linux (by @Meister1593 #2110)
* Reorder settings (by @zarik5 #2119)
* Shallow rename "client" -> "device" (by @zarik5 #2120)
* Update manifest for AppLab (by @zarik5 #2146)
* Allow recentering in the lobby (by @zarik5 #2155)
* Tweak graph labels and colors (by @zarik5 #2176)
* Fix controller detection on Pico Neo 3 Link (by @HoLo85 #2192)
* Loosen restrictions on device selection with VoiceMeeter (by @xuan25 #2209)
* Fix HEVC black screen on Linux/VAAPI (by @Nibor62 #2203)
* Show hands and controllers in the lobby (by @zarik5 #2218)
* Add PipeWire support on Linux (by @Meister1593 #1973)

### v20.8.1 (2024-05-08)

* Fix crash on Linux (by @SniperJoe #2108)

## v20.8.0 (2024-05-04)

* Bring back settings tabs (by @Meister1593 #2076)
* Make FFE shader much lighter (by @yoyobuae #2083)
* Improve firewall rules on Linux (by @Meister1593 #2078)
* Fix error message not displaying correctly on Linux sometimes (by @SniperJoe #2088)
* Fix Nvidia encoder on some Linux systems (by @Xaphiosis @nowrep #2074)
* Fix client warmstart crash (by @ShootingKing-AM #2084)
* Fix segfault on Linux (by @SniperJoe #2090)
* Fix protocol break in v20.7.0 (by @zarik5 2098)

### v20.7.1 (2024-04-11)

* Fix colors on Pico (by @shinyquagsire23 and @zarik5)
* Fix joystick gesture offset on right hand (by @jarettmillard #2065)

## v20.7.0 (2024-04-06)

* Add AV1 support on Windows/AMD (by @barnabwhy #1967)
* Add AV1 support on Linux/Nvidia (by @wsippel #1975, @Vixea #1994)
* Add HDR support on Windows (by @shinyquagsire23 #2030)
* Add full range encoding support (by @shinyquagsire23 #2011, @Vixea #1971)
* Fix VAAPI encoder on Intel GPUs (by @nowrep #1981)
* Add Pre-Analysis support on Windows/AMD (by @barnabwhy #1985)
* Add linux hardware encoding checks (by @Meister1593 #2042 #2055)
* Add full body tracking support on Quest (by @barnabwhy #1979, @galister #1984)
* Fix aux-bones in SteamVR (by @shinyquagsire23 #2009)
* Make USB connection work when WiFi is disabled (by @Meister1593 #1962)
* Add mDNS discovery on the server (by @zarik5 #1978)
* Fix audio when disconnecting headphones in headset (by @Okabintaro #2025 #2040)
* Add compatibility layer for surround audio devices (by @barnabwhy #2026)
* Fix black screen on Vive Focus 3, XR Elite (by @zarik5)
* Fix stuttering on Linux after recentering (by @galister #2017)
* Fixes for Flatpak (by @jkcdarunday #1980, @Meister1593 #2039 #2044)
* Change colors of lobby room (by @barnabwhy #1968)
* Remove WIX installer (by @zarik5)
* Remove AppImage (by @Meister1593 #2056)

### v20.6.1 (2024-01-26)

* Add AV1 support, only for Linux/VAAPI, with 10bits support (by @wsippel #1955 #1964)
* Fix image corruption on h264/VAAPI (by @galister / @nowrep #1956)

## v20.6.0 (2024-01-10)

* Add tongue tracking for Quest Pro (by @zarik5)
  * This is a breaking change in the protocol, but only affects Quest Pro users.
  * Only VRCFT BALVR module v1.2.0 and up is supported
* Add Quest 3 emulation mode + icons for SteamVR HUD (by @Goodguy140 #1926)
* Add Type of Service (ToS) socket settings, tested only on Linux (by @Vixea #1946)
* Add software decoding option and fallback (by @20kdc #1933)
* Add Baseline encoding option for h264 (by @20kdc #1932)
* Fix ADB connection (by @The-personified-devil #1942)
* Fix rare bug preventing reconnections on wifi (by @zarik5)

## v20.5.0 (2023-12-05)

* Fix Vulkan layer GPU loading (by @nairaner #1847)
* Fix dynamic bitrate for VAAPI (by @nowrep #1863)
* Add notification tips (by @zarik5 #1865)
* Fix hand tracking for Lynx R1 (by @technobaboo #1874)
* Various wiki updates
* Fix battery update during streming (by @zarik5)
* Fix playspace recentering delay (by @zarik5)
* Support eye tracking for Pico 4 Pro (by @zarik5 @Meister1593 #1897)
* Add desktop file for Flatpak (by @Vixea #1906)
* Install audio dependencies from the setup wizard (by @Meister1593 #1893, @zarik5)
* Significantly reduce latency with NVENC on Linux (by @nowrep @Xaphiosis #1911)
* Fix SteamVR hanging when restarting on Linux (by @Vixea @zarik5)
* Other dashboard updates

### v20.4.3 (2023-10-06)

* Fix dashboard crash on Windows
* Fix settings reset bug when upgrading (session extrapolation failed)

### v20.4.2 (2023-09-22)

* Fix YVR crash because of invalid controller bindings

### v20.4.1 (2023-09-19)

* Fix inverted `Enable skeleton` switch
* Add `Only touch` gestures option

## v20.4.0 (2023-09-15)

* Full hand tracking gestures support, with joystick (by @barnabwhy #1794)
* Fully remappable controller buttons (by @zarik5 #1817)
* Custom controller profile (by @zarik5)
* Fix Nvidia support on Linux (by @Killrmemz #1830)

### v20.3.1 (2023-09-11)

* Fix some controller buttons not working
* Fix changing controller emulation profile not triggering a SteamVR restart
* Add back Rift S controller emulation profile

## v20.3.0 (2023-09-08)

* Add Lynx R1 headset support (by @zarik5 #1823)
  * Currently there is an issue with hand tracking which is being investigated
* Make settings sections collapsible (by @zarik5)
* Other UI tweaks (by @zarik5)
* *Actually* fix controller freeze (by @zarik5)
* Fix Pico controller buttons (by @zarik5 @galister @Meister1593 #1820)
* Fix bitrate hikes when "Adapt to framerate" is enabled (by @zarik5)
* Fix Nvenc encoder on Linux (by @Killrmemz #1824)
* Timeout connection if lingering (by @zarik5)
* Fix warmstart crash on client (by @ShootingKing-AM #1813)

### v20.2.1 (2023-08-27)

* Fix VRCFaceTracking mode panicing.
* (Potential) Fix for dashboard crash on Wayland.

## v20.2.0 (2023-08-26)

* Add Flatpak build (by @CharlieQLe #1683 #1724 #1735 #1742, @Meister1593 #1769)
* Finish VRCFaceTracking support (by @zarik5)
  * You can download the BALVR Module from the VRCFaceTracking app itself.
  * Only supports the Quest Pro at the moment.
* New more performant sockets implementation (by @zarik5)
  * Zero copy + zero allocations, and provides better packet prioritization.
* Avoid controller freezing during high latency (by @zarik5)
* Add message popups on Linux (disabled on the appimage build) (by @zarik5 #1711)
* Show backtrace on unhandled exceptions (Windows only) (by @zarik5)
  * Previously these would make SteamVR hard crash without any useful log
* Optionally show full backtraces for logs (by @zarik5)
* Add option to select client log level (by zarik5)
* Make Log tab stick to bottom (by @zarik5)
* Encoder fixes on Linux (by @nowrep #1751 #1753 #1767 #1768 #1796, @Vixea #1805)
* Use Constant bitrate mode by default
* Support rolling video recording (by @zarik5)
* Fix OpenGL crash on the client (by @ShootingKing-AM #1801)
* Fix white dashboard bug on Linux (by @zarik5)

## v20.1.0 (2023-06-20)

* Fix firewall rules on Windows (by @zarik5)
* Fix firewall rules on linux for the tar.gz (by @Vixea #1675)
* Add bitrate graph (by @zarik5 #1689)
* Add encoder latency limiter (by @zarik5 #1678)
* Fix network latency limiter (by @zarik5)
* Fix image corruption on AMD (by @zarik5 #1681)
* Fix dashboard audio dropdowns on Linux (by @zarik5)
* Add connection status for clients (by @zarik5 #1688)
* Fix HMD plugged status (by @zarik5)
* Fix crash on some Unreal Engine 5 games (by @deiteris #1685)
* Add option to disable game render optimization (by @zarik5)
* Add separate history size for bitrate (by @zarik5)

# v20.0.0 (2023-06-02)

* New OpenXR-based client, add support for Vive Focus 3/XR Elite, Pico 4/Neo 3 and YVR 1/2. Worked on by:
  * @zarik5 #1321
  * @galister #1321, #1442
  * @deiteris #1434, #1439, #1445
* New egui (OpenGL) dashboard
  * The launcher is replaced by the new dashboard executable.
  * by @Kirottu #1247 #1274, @zarik5, @m00nwtchr #1292, @TheComputerNerd88 #1574 #1575 #1576 1582
* Add position and rotation recentering modes (by @zarik5 #1321)
  * Defaults to local floor and local yaw.
* Add support for eye and face tracking (by @zarik5 #1577)
  * Currently supporting VRChat Eye OSC, VRCFaceTracking support coming soon
* Reduce game rendering latency (by @zarik5)
* Apply some settings in real-time (by @zarik5 #1635)
* New more consistent controller prediction algorithm (by @zarik5 #1561)
* Controller input fixes (by @zarik5 #1560)
* Soft-toggle controllers at runtime (by @galister #1600)
* New wiki hosted in the main git tree (by @m00nwtchr #1309)
* Send client log to streamer (by @zarik5)
* Encoder improvements (by @nowrep #1562 #1565 #1568, @deiteris #1403 #1422 #1400 #1402, @zarik5 #1564)
* Remove Forward Error Correction (by @zarik5: #1384, #1389; @deiteris: #1386, #1387, #1390)
* Unified code for NAL parsing (by @deiteris #1403, #1422, #1400, #1402)
* Some tweaks for alvr_client_core compatibility (by @ShootingKing-AM #1580 #1578 #1586 #1624 #1621)
* Fix server build with clang (by @nowrep)

### v19.1.1 (2023-03-03)

* Relax discovery protocol for future BALVR versions

## v19.1.0 (2023-02-14)

* Encoder improvements and new Linux server compositor:
  * @deiteris #1227, #1252, #1281, #1287, #1302, #1304, #1318, #1331, #1336, #1368, #1393, #1367, #1397
  * @Vixea #1227, #1254, #1412
  * @nowrep #1251, #1261, #1253, #1267, #1264, #1266, #1273, #1272, #1277, #1280, #1279, #1278, #1282, #1265, #1294, #1295, #1312, #1314, #1316, #1325, #1328, #1326, #1330, #1334, #1338, #1329, #1346, #1350, #1357, #1352, #1348, #1365, #1349, #1361, #1370, #1372, #1393
  * @m00nwtchr #1347
  * @galister #1428, #1429
* Controller fixes (by @Timocop #1236 #1241)
* Vulkan layer fixes (by @nowrep #1291, #1293, #1324, #1339, #1376)
* Show client IP in the headset and dashboard (by @zarik5)
* Disable Wi-Fi scans (by @zarik5)
* Reduce lag after loading screens (by @zarik5)
* Fix server debug builds (by @nowrep #1288)
* Add trigger/grip threshold (by @sctanf)
* Don't spam stdout on Linux (by @nowrep #1317)
* Fix recentering on Linux (by @nowrep #1353)

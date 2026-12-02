use balvr_graphics::DecodedFrame;
use std::time::Duration;

#[derive(Clone, Debug)]
pub(super) enum StereoFrames {
    SideBySide(DecodedFrame),
    PerEye([DecodedFrame; 2]),
}

impl StereoFrames {
    pub fn into_array_and_per_eye(self) -> ([Option<DecodedFrame>; 2], bool) {
        match self {
            Self::SideBySide(frame) => ([Some(frame), None], false),
            Self::PerEye([left, right]) => ([Some(left), Some(right)], true),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct FrameUpdate {
    pub timestamp: Duration,
    pub frames: StereoFrames,
}

#[derive(Clone, Debug)]
struct PendingFrame {
    timestamp: Duration,
    frame: DecodedFrame,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StereoGateMode {
    SideBySide,
    PerEyeUnchecked,
    PerEyeConfirmed,
}

/// Pending decoder images are not presentation state. Only an equal-timestamp pair (or one
/// side-by-side image) may replace the renderer's retained stereo image. Each `PendingFrame` holds
/// an RAII `DecodedFrame` lease so `AImage` / PyroWave pool buffers stay pinned until released.
pub(super) struct StereoFrameGate {
    pending: [Option<PendingFrame>; 2],
    presented: Option<Duration>,
    mode: StereoGateMode,
}

impl StereoFrameGate {
    pub fn new(per_eye: bool) -> Self {
        Self {
            pending: [None, None],
            presented: None,
            mode: if per_eye {
                StereoGateMode::PerEyeUnchecked
            } else {
                StereoGateMode::SideBySide
            },
        }
    }

    pub fn per_eye(&self) -> bool {
        !matches!(self.mode, StereoGateMode::SideBySide)
    }

    pub fn needs_side_by_side_check(&self) -> bool {
        matches!(self.mode, StereoGateMode::PerEyeUnchecked)
    }

    pub fn confirm_per_eye(&mut self) {
        if matches!(self.mode, StereoGateMode::PerEyeUnchecked) {
            self.mode = StereoGateMode::PerEyeConfirmed;
        }
    }

    pub fn presented(&self) -> Option<Duration> {
        self.presented
    }

    /// Hold the leading eye; advance only an empty or older candidate. This preserves a
    /// potential match across render deadlines instead of letting the faster eye run ahead.
    pub fn needs_frame(&self, eye: usize) -> bool {
        let per_eye = self.per_eye();
        if eye == 1 && !per_eye {
            return false;
        }
        match (&self.pending[eye], &self.pending[1 - eye]) {
            (None, _) => true,
            (Some(frame), Some(other)) if per_eye => frame.timestamp < other.timestamp,
            _ => false,
        }
    }

    /// Call for every successful dequeue, even invalid/stale output: that dequeue invalidates
    /// the previously queued candidate. A failed dequeue must not call this method.
    pub fn push(&mut self, eye: usize, timestamp: Duration, frame: DecodedFrame) {
        let previous = self.pending[eye].take();
        if !frame.is_null()
            && self.presented.is_none_or(|presented| timestamp > presented)
            && previous.is_none_or(|previous| timestamp >= previous.timestamp)
        {
            self.pending[eye] = Some(PendingFrame { timestamp, frame });
        }
    }

    /// Server-side AMF initialization can fall back to one side-by-side picture on eye 0.
    pub fn use_side_by_side(&mut self) {
        self.mode = StereoGateMode::SideBySide;
        self.pending[1] = None;
    }

    /// Zero-clone timestamp check for whether a complete frame pair is ready.
    pub fn ready_timestamp(&self) -> Option<Duration> {
        let left = self.pending[0].as_ref()?;
        if self.per_eye() {
            let right = self.pending[1].as_ref()?;
            if left.timestamp != right.timestamp {
                return None;
            }
        }
        Some(left.timestamp)
    }

    pub fn ready(&self) -> Option<FrameUpdate> {
        let left = self.pending[0].as_ref()?;
        let frames = if self.per_eye() {
            let right = self.pending[1].as_ref()?;
            if left.timestamp != right.timestamp {
                return None;
            }
            StereoFrames::PerEye([left.frame.clone(), right.frame.clone()])
        } else {
            StereoFrames::SideBySide(left.frame.clone())
        };
        Some(FrameUpdate {
            timestamp: left.timestamp,
            frames,
        })
    }

    /// Commit only after the stereo frame was submitted. Acquire/locate failures leave
    /// candidates intact so the same complete pair can be retried cleanly.
    pub fn commit(&mut self) {
        let timestamp = self
            .ready_timestamp()
            .expect("only complete stereo images can be committed");
        self.presented = Some(timestamp);
        self.discard_pending();
    }

    /// A complete image whose frame metadata has expired cannot be correctly unpacked/reprojected.
    pub fn discard_pending(&mut self) {
        self.pending = [None, None];
    }

    pub fn has_unpaired_candidate(&self) -> bool {
        self.per_eye()
            && self.pending.iter().any(Option::is_some)
            && self.ready_timestamp().is_none()
    }
}

/// Holds the decoded foveal inset taken for a pair until that pair is presented, so a retried
/// presentation draws the same leased buffer instead of taking it again. An inset is never drawn
/// over a pair with another timestamp.
pub(super) struct FovealInsetSlot {
    pending: Option<PendingFrame>,
}

impl FovealInsetSlot {
    pub fn new() -> Self {
        Self { pending: None }
    }

    pub fn push(&mut self, timestamp: Duration, frame: DecodedFrame) {
        self.pending = (!frame.is_null()).then_some(PendingFrame { timestamp, frame });
    }

    pub fn matching(&self, pair_timestamp: Duration) -> Option<DecodedFrame> {
        self.pending
            .as_ref()
            .filter(|inset| inset.timestamp == pair_timestamp)
            .map(|inset| inset.frame.clone())
    }

    /// After a pair is committed, insets for it or older pairs can never be shown.
    pub fn discard_through(&mut self, presented: Duration) {
        if self
            .pending
            .as_ref()
            .is_some_and(|inset| inset.timestamp <= presented)
        {
            self.pending = None;
        }
    }
}

/// What happens to a complete pair while foveal insets are on. Every presented pair carries its
/// inset: a pair shown without it differs visibly in color, so skipped insets flicker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FovealInsetVerdict {
    /// The pair's inset is decoded: present both.
    Draw,
    /// No inset has decoded for a long time (the server sends none, or the decoder is stuck):
    /// present the pair without one rather than freezing the stream.
    Stalled,
    /// The pair's inset will never be decoded: drop the pair.
    Lost,
    /// Keep the pair for the next refresh; the last presented image is reprojected meanwhile.
    Wait,
}

impl FovealInsetVerdict {
    /// `superseded`: a later inset was decoded or received while this pair's was not.
    pub fn new(decoded: bool, stalled: bool, superseded: bool) -> Self {
        if decoded {
            Self::Draw
        } else if stalled {
            Self::Stalled
        } else if superseded {
            Self::Lost
        } else {
            Self::Wait
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(frame: u64) -> Duration {
        Duration::from_millis(frame)
    }

    // Opaque non-null tokens, never dereferenced by the gate.
    fn buffer(id: usize) -> DecodedFrame {
        DecodedFrame::from_raw(std::ptr::without_provenance_mut(id))
    }

    fn ptrs(update: &FrameUpdate) -> [*mut std::ffi::c_void; 2] {
        match &update.frames {
            StereoFrames::SideBySide(frame) => [frame.as_ptr(), std::ptr::null_mut()],
            StereoFrames::PerEye([left, right]) => [left.as_ptr(), right.as_ptr()],
        }
    }

    #[test]
    fn delayed_eye_holds_last_pair_and_keeps_candidate_across_deadlines() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(0, ts(1), buffer(10));
        assert!(gate.ready().is_none());
        assert_eq!(gate.presented(), None);
        assert!(!gate.needs_frame(0));
        assert!(gate.needs_frame(1));
        gate.push(1, ts(1), buffer(11));
        assert_eq!(
            ptrs(&gate.ready().unwrap()),
            [buffer(10).as_ptr(), buffer(11).as_ptr()]
        );
        gate.commit();
        gate.push(0, ts(2), buffer(20));
        for _ in 0..100 {
            assert!(gate.ready().is_none());
            assert_eq!(gate.presented(), Some(ts(1)));
            assert!(!gate.needs_frame(0));
        }
        gate.push(1, ts(2), buffer(21));
        assert_eq!(gate.ready().unwrap().timestamp, ts(2));
        gate.commit();
        assert_eq!(gate.presented(), Some(ts(2)));
    }

    #[test]
    fn dropped_frames_advance_only_the_older_eye_until_a_match() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(1, ts(5), buffer(51));
        gate.push(0, ts(3), buffer(30));
        assert!(gate.ready().is_none());
        assert!(gate.needs_frame(0));
        assert!(!gate.needs_frame(1));
        gate.push(0, ts(6), buffer(60));
        assert!(!gate.needs_frame(0));
        assert!(gate.needs_frame(1));
        gate.push(1, ts(6), buffer(61));
        assert_eq!(
            ptrs(&gate.ready().unwrap()),
            [buffer(60).as_ptr(), buffer(61).as_ptr()]
        );
        gate.commit();
        assert_eq!(gate.presented(), Some(ts(6)));
    }

    #[test]
    fn stale_or_invalid_dequeue_never_reuses_an_invalidated_pointer() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(0, ts(5), buffer(50));
        gate.push(1, ts(5), buffer(51));
        gate.commit();
        gate.push(0, ts(5), buffer(52));
        assert!(gate.needs_frame(0));
        gate.push(0, ts(7), buffer(70));
        gate.push(0, ts(6), buffer(60));
        gate.push(1, ts(7), buffer(71));
        assert!(gate.ready().is_none());
        assert!(gate.needs_frame(0));
        gate.push(0, ts(7), DecodedFrame::from_raw(std::ptr::null_mut()));
        assert!(gate.ready().is_none());
        gate.push(0, ts(7), buffer(72));
        assert_eq!(
            ptrs(&gate.ready().unwrap()),
            [buffer(72).as_ptr(), buffer(71).as_ptr()]
        );
    }

    #[test]
    fn fallback_and_reset_never_present_a_lone_per_eye_image() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(0, ts(1), buffer(10));
        assert!(gate.ready().is_none());
        gate.use_side_by_side();
        let frame = gate.ready().unwrap();
        assert!(matches!(frame.frames, StereoFrames::SideBySide(_)));
        assert_eq!(ptrs(&frame), [buffer(10).as_ptr(), std::ptr::null_mut()]);
        assert!(!gate.needs_frame(1));
        gate.commit();
        gate = StereoFrameGate::new(true);
        gate.push(1, ts(2), buffer(21));
        assert_eq!(gate.presented(), None);
        assert!(gate.ready().is_none());
    }

    #[test]
    fn failed_presentation_or_expired_metadata_does_not_advance_presented_frame() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(0, ts(1), buffer(10));
        gate.push(1, ts(1), buffer(11));
        // A render acquisition failure does not commit or release either candidate.
        assert_eq!(gate.ready().unwrap().timestamp, ts(1));
        assert_eq!(gate.presented(), None);
        assert!(!gate.needs_frame(0));
        assert!(!gate.needs_frame(1));
        gate.commit();
        gate.push(0, ts(2), buffer(20));
        gate.push(1, ts(2), buffer(21));
        gate.discard_pending();
        assert_eq!(gate.presented(), Some(ts(1)));
        assert!(gate.ready().is_none());
        assert!(gate.needs_frame(0) && gate.needs_frame(1));
    }

    #[test]
    fn inset_is_shown_only_with_its_own_pair() {
        let mut slot = FovealInsetSlot::new();
        slot.push(ts(3), buffer(3));
        assert!(slot.matching(ts(2)).is_none());
        // Presenting an older pair keeps the inset of a later one.
        slot.discard_through(ts(2));
        assert_eq!(
            slot.matching(ts(3)).map(|f| f.as_ptr()),
            Some(buffer(3).as_ptr())
        );
        slot.discard_through(ts(3));
        assert!(slot.matching(ts(3)).is_none());
    }

    #[test]
    fn inset_verdict_never_presents_a_pair_without_its_inset_unless_stalled() {
        use FovealInsetVerdict::*;
        // A decoded inset is drawn even if the stream was about to count as stalled.
        assert_eq!(FovealInsetVerdict::new(true, true, true), Draw);
        // A stuck decoder keeps receiving newer insets; dropping every pair would freeze the
        // stream, so a stall wins over a superseded inset.
        assert_eq!(FovealInsetVerdict::new(false, true, true), Stalled);
        assert_eq!(FovealInsetVerdict::new(false, false, true), Lost);
        assert_eq!(FovealInsetVerdict::new(false, false, false), Wait);
    }
}

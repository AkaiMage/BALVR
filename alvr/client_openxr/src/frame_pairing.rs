use std::{ffi::c_void, time::Duration};

#[derive(Clone, Copy, Debug)]
pub(super) struct FrameUpdate {
    pub timestamp: Duration,
    pub buffers: [*mut c_void; 2],
    pub per_eye: bool,
}

#[derive(Clone, Copy, Debug)]
struct PendingFrame {
    timestamp: Duration,
    buffer: *mut c_void,
}

/// Pending decoder images are not presentation state. Only an equal-timestamp pair (or one
/// side-by-side image) may replace the renderer's retained stereo image. Decoder pointers are
/// borrowed until the next successful dequeue from that eye, never used to redraw old frames.
pub(super) struct StereoFrameGate {
    pending: [Option<PendingFrame>; 2],
    presented: Option<Duration>,
    per_eye: bool,
}

impl StereoFrameGate {
    pub fn new(per_eye: bool) -> Self {
        Self {
            pending: [None; 2],
            presented: None,
            per_eye,
        }
    }

    pub fn per_eye(&self) -> bool {
        self.per_eye
    }

    pub fn presented(&self) -> Option<Duration> {
        self.presented
    }

    /// Hold the leading eye; advance only an empty or older candidate. This preserves a
    /// potential match across render deadlines instead of letting the faster eye run ahead.
    pub fn needs_frame(&self, eye: usize) -> bool {
        if eye == 1 && !self.per_eye {
            return false;
        }
        match (self.pending[eye], self.pending[1 - eye]) {
            (None, _) => true,
            (Some(frame), Some(other)) if self.per_eye => frame.timestamp < other.timestamp,
            _ => false,
        }
    }

    /// Call for every successful dequeue, even invalid/stale output: that dequeue invalidates
    /// the previously borrowed pointer. A failed dequeue must not call this method.
    pub fn push(&mut self, eye: usize, timestamp: Duration, buffer: *mut c_void) {
        let previous = self.pending[eye].take();
        if !buffer.is_null()
            && self.presented.is_none_or(|presented| timestamp > presented)
            && previous.is_none_or(|previous| timestamp >= previous.timestamp)
        {
            self.pending[eye] = Some(PendingFrame { timestamp, buffer });
        }
    }

    /// Server-side AMF initialization can fall back to one side-by-side picture on eye 0.
    pub fn use_side_by_side(&mut self) {
        self.per_eye = false;
        self.pending[1] = None;
    }

    pub fn ready(&self) -> Option<FrameUpdate> {
        let left = self.pending[0]?;
        let right = if self.per_eye {
            let right = self.pending[1]?;
            if left.timestamp != right.timestamp {
                return None;
            }
            right.buffer
        } else {
            std::ptr::null_mut()
        };
        Some(FrameUpdate {
            timestamp: left.timestamp,
            buffers: [left.buffer, right],
            per_eye: self.per_eye,
        })
    }

    /// Commit only after both staging textures were updated. Acquire/locate failures leave
    /// candidates intact so the same complete pair can be retried without dangling pointers.
    pub fn commit(&mut self) {
        let frame = self
            .ready()
            .expect("only complete stereo images can be committed");
        self.presented = Some(frame.timestamp);
        self.discard_pending();
    }

    /// A complete image whose frame metadata has expired cannot be correctly unpacked/reprojected.
    pub fn discard_pending(&mut self) {
        self.pending = [None; 2];
    }

    pub fn has_unpaired_candidate(&self) -> bool {
        self.per_eye && self.pending.iter().any(Option::is_some) && self.ready().is_none()
    }
}

/// Holds at most one decoded foveal inset for the pair it belongs to. The PyroWave inset
/// decoder keeps only its newest output, and a dequeued buffer stays reserved only for the next
/// `SAMPLED_HOLD` (2) dequeues, i.e. until the GPU is done sampling it. So dequeue at most once
/// per new pair, and only when the held inset is older than that pair. An inset is never drawn
/// over a pair with another timestamp.
pub(super) struct FovealInsetSlot {
    pending: Option<PendingFrame>,
}

impl FovealInsetSlot {
    pub fn new() -> Self {
        Self { pending: None }
    }

    /// An inset newer than the pair is kept for a later pair instead of dequeuing past it.
    pub fn needs_frame(&self, pair_timestamp: Duration) -> bool {
        self.pending
            .is_none_or(|inset| inset.timestamp < pair_timestamp)
    }

    /// Call for every successful dequeue: the previously held buffer is no longer reserved.
    pub fn push(&mut self, timestamp: Duration, buffer: *mut c_void) {
        self.pending = (!buffer.is_null()).then_some(PendingFrame { timestamp, buffer });
    }

    /// The held inset belongs to a later pair: this pair's inset can no longer be dequeued.
    pub fn holds_newer(&self, pair_timestamp: Duration) -> bool {
        self.pending
            .is_some_and(|inset| inset.timestamp > pair_timestamp)
    }

    pub fn matching(&self, pair_timestamp: Duration) -> Option<*mut c_void> {
        self.pending
            .filter(|inset| inset.timestamp == pair_timestamp)
            .map(|inset| inset.buffer)
    }

    /// After a pair is committed, insets for it or older pairs can never be shown.
    pub fn discard_through(&mut self, presented: Duration) {
        if self
            .pending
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
    fn buffer(id: usize) -> *mut c_void {
        std::ptr::without_provenance_mut(id)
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
        assert_eq!(gate.ready().unwrap().buffers, [buffer(10), buffer(11)]);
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
        assert_eq!(gate.ready().unwrap().buffers, [buffer(60), buffer(61)]);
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
        gate.push(0, ts(7), std::ptr::null_mut());
        assert!(gate.ready().is_none());
        gate.push(0, ts(7), buffer(72));
        assert_eq!(gate.ready().unwrap().buffers, [buffer(72), buffer(71)]);
    }

    #[test]
    fn fallback_and_reset_never_present_a_lone_per_eye_image() {
        let mut gate = StereoFrameGate::new(true);
        gate.push(0, ts(1), buffer(10));
        assert!(gate.ready().is_none());
        gate.use_side_by_side();
        let frame = gate.ready().unwrap();
        assert!(!frame.per_eye);
        assert_eq!(frame.buffers, [buffer(10), std::ptr::null_mut()]);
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
        assert!(slot.needs_frame(ts(1)));
        // Older than the pair: never shown, dequeue again for the next pair.
        slot.push(ts(0), buffer(1));
        assert_eq!(slot.matching(ts(1)), None);
        assert!(slot.needs_frame(ts(1)));
        // Newer than the pair: kept, and the decoder is not drained past it.
        slot.push(ts(3), buffer(3));
        assert_eq!(slot.matching(ts(2)), None);
        assert!(!slot.needs_frame(ts(2)));
        assert!(slot.holds_newer(ts(2)));
        slot.discard_through(ts(2));
        assert_eq!(slot.matching(ts(3)), Some(buffer(3)));
        // A failed presentation keeps the inset for the retried pair.
        assert!(!slot.needs_frame(ts(3)));
        slot.discard_through(ts(3));
        assert!(slot.needs_frame(ts(4)));
        assert_eq!(slot.matching(ts(3)), None);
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

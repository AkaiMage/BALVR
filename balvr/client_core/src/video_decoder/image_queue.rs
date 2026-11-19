use std::collections::VecDeque;

// The front may be borrowed by the consumer across calls. Producer-side eviction must never
// release it; only a successful dequeue of its replacement or source teardown may do that.
pub(super) struct ImageQueue<T> {
    images: VecDeque<T>,
    front_in_use: bool,
    capacity: usize,
}

impl<T> ImageQueue<T> {
    pub(super) fn new(capacity: usize) -> Self {
        assert!(capacity >= 2);
        Self {
            images: VecDeque::with_capacity(capacity),
            front_in_use: false,
            capacity,
        }
    }

    pub(super) fn has_held_image(&self) -> bool {
        self.front_in_use
    }

    pub(super) fn pending_len(&self) -> usize {
        self.images.len() - usize::from(self.front_in_use)
    }

    pub(super) fn latest_pending(&self) -> Option<&T> {
        if self.pending_len() == 0 {
            None
        } else {
            self.images.back()
        }
    }

    // Make room before acquiring another ImageReader buffer, including at its acquisition limit.
    pub(super) fn prepare_for_acquire(&mut self) -> bool {
        if self.images.len() == self.capacity {
            self.discard_oldest_unconsumed()
        } else {
            false
        }
    }

    pub(super) fn push(&mut self, image: T) {
        debug_assert!(self.images.len() < self.capacity);
        self.images.push_back(image);
    }

    pub(super) fn discard_oldest_unconsumed(&mut self) -> bool {
        self.images.remove(usize::from(self.front_in_use)).is_some()
    }

    pub(super) fn discard_unconsumed(&mut self) {
        self.images.truncate(usize::from(self.front_in_use));
    }

    pub(super) fn dequeue(&mut self, discard_oldest: bool) -> Option<&T> {
        if self.pending_len() == 0 {
            return None;
        }

        if self.front_in_use {
            self.images.pop_front();
        }
        if discard_oldest && self.images.len() > 1 {
            self.images.pop_front();
        }
        self.front_in_use = true;
        self.images.front()
    }

    /// Strict zero-buffer dequeue: drops the previously held image (if any) and every older
    /// unconsumed image so the consumer always receives the single newest decoded frame.
    pub(super) fn dequeue_latest(&mut self) -> Option<&T> {
        if self.pending_len() == 0 {
            return None;
        }

        if self.front_in_use {
            self.images.pop_front();
        }
        while self.images.len() > 1 {
            self.images.pop_front();
        }
        self.front_in_use = true;
        self.images.front()
    }

    pub(super) fn release_all(&mut self) {
        self.images.clear();
        self.front_in_use = false;
    }
}

#[cfg(test)]
mod tests {
    use super::ImageQueue;
    use std::{cell::Cell, rc::Rc};

    struct Image {
        value: Box<u32>,
        alive: Rc<Cell<bool>>,
    }

    impl Image {
        fn new(value: u32) -> (Self, Rc<Cell<bool>>) {
            let alive = Rc::new(Cell::new(true));
            (
                Self {
                    value: Box::new(value),
                    alive: Rc::clone(&alive),
                },
                alive,
            )
        }
    }

    impl Drop for Image {
        fn drop(&mut self) {
            self.alive.set(false);
        }
    }

    fn returned_pointer(queue: &mut ImageQueue<Image>, discard_oldest: bool) -> *const u32 {
        queue.dequeue(discard_oldest).unwrap().value.as_ref()
    }

    #[test]
    fn overflow_keeps_returned_image_and_discards_oldest_unconsumed() {
        let mut queue = ImageQueue::new(3);
        let allocated_capacity = queue.images.capacity();
        assert!(allocated_capacity >= 3);
        let (held, held_alive) = Image::new(1);
        queue.push(held);
        let pointer = returned_pointer(&mut queue, false);
        let (oldest, oldest_alive) = Image::new(2);
        queue.push(oldest);
        queue.push(Image::new(3).0);

        for value in 4..100 {
            assert!(queue.prepare_for_acquire());
            queue.push(Image::new(value).0);
            assert_eq!(queue.pending_len(), 2);
            assert_eq!(queue.images.capacity(), allocated_capacity);
            assert!(held_alive.get());
            // The consumer may still read its returned buffer after any number of callbacks.
            assert_eq!(unsafe { *pointer }, 1);
        }
        assert!(!oldest_alive.get());
        assert_eq!(unsafe { *returned_pointer(&mut queue, false) }, 98);
        assert!(!held_alive.get());
    }

    #[test]
    fn acquisition_failures_preserve_returned_image_until_successful_dequeue() {
        let mut queue = ImageQueue::new(3);
        let (held, held_alive) = Image::new(1);
        queue.push(held);
        let pointer = returned_pointer(&mut queue, false);
        let (pending, pending_alive) = Image::new(2);
        queue.push(pending);

        // Non-image acquisition results discard at most one unconsumed image.
        assert!(queue.discard_oldest_unconsumed());
        assert!(!pending_alive.get());
        assert!(!queue.discard_oldest_unconsumed());
        // Acquisition errors and decoder shutdown discard all unconsumed images.
        let (pending, pending_alive) = Image::new(3);
        queue.push(pending);
        queue.discard_unconsumed();
        assert!(!pending_alive.get());
        queue.discard_unconsumed();
        for _ in 0..100 {
            assert!(queue.dequeue(false).is_none());
            assert!(held_alive.get());
            assert_eq!(unsafe { *pointer }, 1);
        }

        queue.push(Image::new(4).0);
        assert_eq!(unsafe { *returned_pointer(&mut queue, false) }, 4);
        assert!(!held_alive.get());
    }

    #[test]
    fn minimum_capacity_allows_replacement_without_releasing_held_image() {
        let mut queue = ImageQueue::new(2);
        let (held, held_alive) = Image::new(1);
        queue.push(held);
        let pointer = returned_pointer(&mut queue, false);
        assert!(!queue.prepare_for_acquire());
        queue.push(Image::new(2).0);
        assert!(queue.prepare_for_acquire());
        queue.push(Image::new(3).0);
        assert_eq!(queue.pending_len(), 1);
        assert!(held_alive.get());
        assert_eq!(unsafe { *pointer }, 1);
        assert_eq!(unsafe { *returned_pointer(&mut queue, true) }, 3);
        assert!(!held_alive.get());
    }

    #[test]
    fn unheld_overflow_and_consumer_buffering_skip_oldest_images() {
        let mut queue = ImageQueue::new(2);
        let (oldest, oldest_alive) = Image::new(1);
        queue.push(oldest);
        let (next, next_alive) = Image::new(2);
        queue.push(next);
        assert!(queue.prepare_for_acquire());
        assert!(!oldest_alive.get());
        queue.push(Image::new(3).0);
        assert_eq!(unsafe { *returned_pointer(&mut queue, true) }, 3);
        assert!(!next_alive.get());
        assert_eq!(queue.pending_len(), 0);
    }

    #[test]
    fn source_teardown_releases_held_and_pending_images() {
        let mut queue = ImageQueue::new(2);
        let (held, held_alive) = Image::new(1);
        queue.push(held);
        returned_pointer(&mut queue, false);
        let (pending, pending_alive) = Image::new(2);
        queue.push(pending);
        queue.release_all();
        assert!(!held_alive.get());
        assert!(!pending_alive.get());
        assert!(!queue.has_held_image());
        assert_eq!(queue.pending_len(), 0);
        assert!(queue.dequeue(false).is_none());
    }

    #[test]
    fn dequeue_latest_drains_all_stale_frames_and_keeps_held_until_replacement() {
        let mut queue = ImageQueue::new(5);
        let (held, held_alive) = Image::new(1);
        queue.push(held);
        let ptr1 = queue.dequeue_latest().unwrap().value.as_ref() as *const u32;
        assert_eq!(unsafe { *ptr1 }, 1);
        assert!(held_alive.get());
        // No pending replacement: held image stays alive and untouched.
        assert!(queue.dequeue_latest().is_none());
        assert!(held_alive.get());
        assert_eq!(unsafe { *ptr1 }, 1);

        let (stale_a, stale_a_alive) = Image::new(2);
        let (stale_b, stale_b_alive) = Image::new(3);
        let (stale_c, stale_c_alive) = Image::new(4);
        let (newest, newest_alive) = Image::new(5);
        queue.push(stale_a);
        queue.push(stale_b);
        queue.push(stale_c);
        queue.push(newest);

        let latest_val = *queue.dequeue_latest().unwrap().value;
        assert_eq!(latest_val, 5);
        assert!(!held_alive.get());
        assert!(!stale_a_alive.get());
        assert!(!stale_b_alive.get());
        assert!(!stale_c_alive.get());
        assert!(newest_alive.get());
        assert_eq!(queue.pending_len(), 0);
        assert!(queue.latest_pending().is_none());

        let (next, _) = Image::new(6);
        queue.push(next);
        assert_eq!(*queue.latest_pending().unwrap().value, 6);
        assert!(newest_alive.get());
    }
}

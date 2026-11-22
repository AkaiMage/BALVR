use glam::Vec2;
use std::{collections::VecDeque, num::NonZeroUsize, time::Duration};

pub trait SlidingWindowElement: Copy {
    type Acc: Copy;
    fn acc_from(sample: Self) -> Self::Acc;
    fn acc_add(acc: &mut Self::Acc, sample: Self);
    fn acc_sub(acc: &mut Self::Acc, sample: Self);
    fn recompute_acc(buf: &VecDeque<Self>) -> Self::Acc;
}

impl SlidingWindowElement for Duration {
    type Acc = u128;
    #[inline]
    fn acc_from(sample: Self) -> Self::Acc {
        sample.as_nanos()
    }
    #[inline]
    fn acc_add(acc: &mut Self::Acc, sample: Self) {
        *acc = acc.saturating_add(sample.as_nanos());
    }
    #[inline]
    fn acc_sub(acc: &mut Self::Acc, sample: Self) {
        *acc = acc.saturating_sub(sample.as_nanos());
    }
    fn recompute_acc(buf: &VecDeque<Self>) -> Self::Acc {
        buf.iter().map(|d| d.as_nanos()).sum()
    }
}

impl SlidingWindowElement for f32 {
    type Acc = ();
    #[inline]
    fn acc_from(_: Self) -> Self::Acc {}
    #[inline]
    fn acc_add(_: &mut Self::Acc, _: Self) {}
    #[inline]
    fn acc_sub(_: &mut Self::Acc, _: Self) {}
    #[inline]
    fn recompute_acc(_: &VecDeque<Self>) -> Self::Acc {}
}

impl SlidingWindowElement for Vec2 {
    type Acc = ();
    #[inline]
    fn acc_from(_: Self) -> Self::Acc {}
    #[inline]
    fn acc_add(_: &mut Self::Acc, _: Self) {}
    #[inline]
    fn acc_sub(_: &mut Self::Acc, _: Self) {}
    #[inline]
    fn recompute_acc(_: &VecDeque<Self>) -> Self::Acc {}
}

pub struct SlidingWindowAverage<T: SlidingWindowElement> {
    history_buffer: VecDeque<T>,
    max_history_size: usize,
    acc: T::Acc,
}

impl<T: SlidingWindowElement> SlidingWindowAverage<T> {
    pub fn new(initial_value: T, max_history_size: usize) -> Self {
        let mut history_buffer = VecDeque::with_capacity(max_history_size);
        history_buffer.push_back(initial_value);

        Self {
            history_buffer,
            max_history_size,
            acc: T::acc_from(initial_value),
        }
    }

    pub fn submit_sample(&mut self, sample: T) {
        if self.history_buffer.len() >= self.max_history_size
            && let Some(evicted) = self.history_buffer.pop_front()
        {
            T::acc_sub(&mut self.acc, evicted);
        }

        self.history_buffer.push_back(sample);
        T::acc_add(&mut self.acc, sample);
    }

    pub fn retain(&mut self, count: NonZeroUsize) {
        let drop_count = self.history_buffer.len().saturating_sub(count.get());
        if drop_count > 0 {
            self.history_buffer.drain(0..drop_count);
            self.acc = T::recompute_acc(&self.history_buffer);
        }
    }
}

impl SlidingWindowAverage<f32> {
    pub fn get_average(&self) -> f32 {
        self.history_buffer.iter().sum::<f32>() / self.history_buffer.len() as f32
    }
}

impl SlidingWindowAverage<Duration> {
    #[inline]
    pub fn get_average(&self) -> Duration {
        let avg_ns = self.acc / self.history_buffer.len() as u128;
        Duration::from_nanos(u64::try_from(avg_ns).unwrap_or(u64::MAX))
    }
}

impl SlidingWindowAverage<Vec2> {
    pub fn get_average(&self) -> Vec2 {
        self.history_buffer.iter().sum::<Vec2>() / self.history_buffer.len() as f32
    }
}

pub struct AngleSlidingWindowAverage {
    inner: SlidingWindowAverage<Vec2>,
}

impl AngleSlidingWindowAverage {
    pub fn new(initial_value: f32, max_history_size: usize) -> Self {
        Self {
            inner: SlidingWindowAverage::new(Vec2::from_angle(initial_value), max_history_size),
        }
    }

    pub fn submit_sample(&mut self, sample: f32) {
        self.inner.submit_sample(Vec2::from_angle(sample));
    }

    pub fn get_average(&self) -> f32 {
        self.inner.get_average().to_angle()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_sliding_window_running_sum_matches_evictions_and_retain() {
        let mut avg = SlidingWindowAverage::new(Duration::from_millis(10), 4);
        assert_eq!(avg.get_average(), Duration::from_millis(10));

        avg.submit_sample(Duration::from_millis(20));
        avg.submit_sample(Duration::from_millis(30));
        avg.submit_sample(Duration::from_millis(40));
        assert_eq!(avg.get_average(), Duration::from_millis(25));

        // Evicts 10 ms -> [20, 30, 40, 50] => avg 35 ms
        avg.submit_sample(Duration::from_millis(50));
        assert_eq!(avg.get_average(), Duration::from_millis(35));

        // Retain last 2 -> [40, 50] => avg 45 ms
        avg.retain(NonZeroUsize::new(2).unwrap());
        assert_eq!(avg.get_average(), Duration::from_millis(45));
    }
}

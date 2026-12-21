//! At most ~30 messages per second while a slider is dragged (the last value wins), and always the
//! final value on release (research 03, section 3.A).

use std::time::{Duration, Instant};

/// Shortest time between two sends while dragging.
pub const INTERVAL: Duration = Duration::from_millis(33);

/// Send throttle for one slider.
#[derive(Clone, Copy, Debug, Default)]
pub struct Throttle {
    last: Option<Instant>,
    pending: Option<f32>,
}

impl Throttle {
    /// The value changed during a drag. Returns the value to send now, if any.
    pub fn change(&mut self, now: Instant, v: f32) -> Option<f32> {
        if self.last.is_none_or(|t| now.duration_since(t) >= INTERVAL) {
            self.last = Some(now);
            self.pending = None;
            Some(v)
        } else {
            self.pending = Some(v);
            None
        }
    }

    /// A held-back value whose time has come.
    pub fn due(&mut self, now: Instant) -> Option<f32> {
        let last = self.last?;
        if self.pending.is_some() && now.duration_since(last) >= INTERVAL {
            self.last = Some(now);
            self.pending.take()
        } else {
            None
        }
    }

    /// How long until a held-back value is due (for one `request_repaint_after`, only while a value
    /// is held back).
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let last = self.last?;
        self.pending?;
        Some(INTERVAL.saturating_sub(now.duration_since(last)))
    }

    /// The drag ended: the final value is always sent, and the throttle starts over.
    pub fn release(&mut self, v: f32) -> f32 {
        *self = Throttle::default();
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_most_one_send_per_interval_and_the_last_value_wins() {
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut t = Throttle::default();
        assert_eq!(t.change(ms(0), 1.0), Some(1.0));
        assert_eq!(t.change(ms(10), 2.0), None);
        assert_eq!(t.change(ms(20), 3.0), None);
        assert_eq!(t.wait(ms(20)), Some(Duration::from_millis(13)));
        assert_eq!(t.due(ms(25)), None);
        assert_eq!(t.due(ms(33)), Some(3.0));
        assert_eq!(t.due(ms(80)), None, "nothing held back");
        assert_eq!(t.wait(ms(80)), None);
        assert_eq!(t.change(ms(80), 4.0), Some(4.0));
    }

    #[test]
    fn one_second_of_dragging_sends_about_thirty() {
        let t0 = Instant::now();
        let mut t = Throttle::default();
        let mut sent = 0;
        for i in 0..=1000u64 {
            let now = t0 + Duration::from_millis(i);
            if t.change(now, i as f32).is_some() {
                sent += 1;
            }
        }
        assert!((28..=32).contains(&sent), "{sent}");
    }

    #[test]
    fn release_always_sends_the_final_value() {
        let t0 = Instant::now();
        let mut t = Throttle::default();
        t.change(t0, 1.0);
        t.change(t0, 2.0);
        assert_eq!(t.release(2.0), 2.0);
        assert_eq!(t.wait(t0), None);
        assert_eq!(t.change(t0, 5.0), Some(5.0), "a new drag starts fresh");
    }
}

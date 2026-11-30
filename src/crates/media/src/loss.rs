//! Delivery feedback tolerates packet reordering before declaring loss. This is
//! a metric window, not an authentication/replay decision.
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
const WINDOW: usize = 1024;
pub struct LossTracker {
    highest: u64,
    seen: [u64; WINDOW],
    missing: BTreeMap<u64, Instant>,
    unreported: u64,
    grace: Duration,
}
impl LossTracker {
    pub fn new(reorder_grace: Duration) -> Self {
        Self::after(0, reorder_grace)
    }
    pub fn after(sequence: u64, reorder_grace: Duration) -> Self {
        Self {
            highest: sequence,
            seen: [0; WINDOW],
            missing: BTreeMap::new(),
            unreported: 0,
            grace: reorder_grace,
        }
    }
    /// Only authenticated packet sequence numbers may enter this window.
    /// Returns false for duplicates/obsolete packets; work and memory are bounded
    /// even for a large sequence jump.
    pub fn observe(&mut self, sequence: u64, now: Instant) -> bool {
        if sequence == 0
            || self.highest.saturating_sub(sequence) >= WINDOW as u64
            || self.seen[sequence as usize % WINDOW] == sequence
        {
            return false;
        }
        if sequence > self.highest {
            let floor = sequence.saturating_sub(WINDOW as u64);
            while self
                .missing
                .first_key_value()
                .is_some_and(|(&n, _)| n <= floor)
            {
                self.missing.pop_first();
                self.unreported = self.unreported.saturating_add(1);
            }
            let gap = sequence - self.highest - 1;
            let retained = gap.min(WINDOW as u64 - 1);
            self.unreported = self.unreported.saturating_add(gap - retained);
            for n in sequence - retained..sequence {
                self.missing.insert(n, now);
            }
            self.highest = sequence;
        } else {
            self.missing.remove(&sequence);
        }
        self.seen[sequence as usize % WINDOW] = sequence;
        true
    }
    pub fn take_lost(&mut self, now: Instant) -> u32 {
        self.missing.retain(|_, at| {
            if now.saturating_duration_since(*at) >= self.grace {
                self.unreported = self.unreported.saturating_add(1);
                false
            } else {
                true
            }
        });
        let report = self.unreported.min(u32::MAX as u64) as u32;
        self.unreported -= report as u64;
        report
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reordered_packets_do_not_become_false_congestion() {
        let now = Instant::now();
        let mut tracker = LossTracker::new(Duration::from_millis(50));
        assert!(tracker.observe(1, now));
        assert!(tracker.observe(4, now));
        assert_eq!(tracker.take_lost(now + Duration::from_millis(5)), 0);
        assert!(tracker.observe(2, now + Duration::from_millis(10)));
        assert!(tracker.observe(3, now + Duration::from_millis(20)));
        assert!(!tracker.observe(3, now + Duration::from_millis(30)));
        assert_eq!(tracker.take_lost(now + Duration::from_secs(1)), 0);
        assert!(tracker.observe(6, now + Duration::from_secs(1)));
        assert_eq!(tracker.take_lost(now + Duration::from_millis(1049)), 0);
        assert_eq!(tracker.take_lost(now + Duration::from_millis(1050)), 1);
        assert_eq!(tracker.take_lost(now + Duration::from_secs(2)), 0);
    }
    #[test]
    fn huge_authenticated_jump_has_bounded_cost_and_counts_once() {
        let now = Instant::now();
        let mut tracker = LossTracker::new(Duration::from_millis(50));
        tracker.observe(1, now);
        tracker.observe(1026, now);
        assert!(tracker.missing.len() < WINDOW);
        assert!(!tracker.observe(1, now));
        assert_eq!(tracker.take_lost(now + Duration::from_secs(1)), 1024);
        assert_eq!(tracker.take_lost(now + Duration::from_secs(1)), 0);
        tracker.observe(u64::MAX, now);
        assert!(tracker.missing.len() < WINDOW);
        assert_eq!(tracker.take_lost(now), u32::MAX);
    }
}

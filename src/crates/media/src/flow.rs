//! One native-UDP controller and pacer per session. It also caps reliable bulk work.
use std::time::{Duration, Instant};
const PACING_BURST: Duration = Duration::from_millis(2);
const MIN_FEEDBACK_INTERVAL: Duration = Duration::from_millis(50);
/// Delay is measured against a windowed minimum, not an all-time minimum: when
/// the path itself changes RTT (Wi-Fi to cellular, rerouted carrier) an
/// all-time floor would read every report as queue growth and ratchet the rate
/// down to the floor for the rest of the session.
const RTT_WINDOW: Duration = Duration::from_secs(10);
/// Sustained, loss-free delay step that is accepted as the new path baseline.
const RTT_REBASE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug)]
pub struct Feedback {
    pub sequence: u64,
    pub received_bytes: u64,
    pub reliable_received_bytes: u64,
    pub interval: Duration,
    pub lost_packets: u32,
    pub received_packets: u32,
    pub rtt: Duration,
}
impl Feedback {
    /// RTT uses the sender's clock and subtracts the receiver's ACK hold time.
    /// No synchronized clocks or peer-supplied RTT estimates are required.
    pub fn acknowledged(
        f: foldvia_protocol::RateFeedback,
        now_since_session: Duration,
    ) -> Option<Self> {
        let elapsed = now_since_session.checked_sub(Duration::from_micros(f.echo_sent_us))?;
        let rtt = elapsed.checked_sub(Duration::from_micros(f.ack_delay_us as u64))?;
        if rtt.is_zero() {
            return None;
        }
        Some(Self {
            sequence: f.sequence,
            received_bytes: f.received_bytes,
            reliable_received_bytes: f.reliable_received_bytes,
            interval: Duration::from_micros(f.interval_us as u64),
            lost_packets: f.lost_packets,
            received_packets: f.received_packets,
            rtt,
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BandwidthBudget {
    pub media_bytes_per_second: u64,
    pub bulk_bytes_per_second: u64,
    pub repair_bytes_per_second: u64,
}
/// Conservative delivery-rate AIMD. All values are bytes or monotonic durations.
/// No throughput claim is made until the real-socket impairment benchmark runs.
pub struct CongestionController {
    started: Instant,
    rate: u64,
    min_rate: u64,
    max_rate: u64,
    min_rtt: Option<Duration>,
    min_rtt_at: Option<Instant>,
    above_base_since: Option<Instant>,
    smoothed_rtt: Option<Duration>,
    last_report: Option<Instant>,
    last_sequence: u64,
    last_decrease: Option<Instant>,
}
impl CongestionController {
    pub(crate) fn path_changed(&mut self, now: Instant) {
        let sequence = self.last_sequence;
        *self = Self::new(
            self.min_rate,
            1_000_000u64.clamp(self.min_rate, self.max_rate),
            self.max_rate,
            now,
        )
        .unwrap();
        self.last_sequence = sequence;
    }
    pub(crate) fn begin_media(&mut self, now: Instant) {
        if self.last_report.is_none() {
            self.started = now;
        }
    }
    pub fn new(min_rate: u64, initial_rate: u64, max_rate: u64, now: Instant) -> Option<Self> {
        if min_rate == 0
            || initial_rate < min_rate
            || max_rate < initial_rate
            || max_rate > 125_000_000
        {
            return None;
        }
        Some(Self {
            started: now,
            rate: initial_rate,
            min_rate,
            max_rate,
            min_rtt: None,
            min_rtt_at: None,
            above_base_since: None,
            smoothed_rtt: None,
            last_report: None,
            last_sequence: 0,
            last_decrease: None,
        })
    }
    /// The caller authenticates the feedback AEAD and validates its reporting window.
    pub fn report(&mut self, f: Feedback, now: Instant) -> bool {
        if f.sequence <= self.last_sequence
            || f.interval < MIN_FEEDBACK_INTERVAL
            || f.interval > Duration::from_secs(2)
            || f.rtt.is_zero()
            || f.rtt > Duration::from_secs(10)
            || f.received_packets == 0
            || f.received_bytes
                .checked_add(f.reliable_received_bytes)
                .is_none_or(|bytes| bytes > self.max_rate.saturating_mul(4))
        {
            return false;
        }
        self.last_sequence = f.sequence;
        let observed = self
            .last_report
            .map_or_else(
                || now.saturating_duration_since(self.started),
                |last| now.saturating_duration_since(last),
            )
            .min(f.interval);
        self.last_report = Some(now);
        let smoothed = self
            .smoothed_rtt
            .map_or(f.rtt, |r| r.mul_f64(0.875) + f.rtt.mul_f64(0.125));
        self.smoothed_rtt = Some(smoothed);
        let delivered = ((f.received_bytes + f.reliable_received_bytes) as f64
            / f.interval.as_secs_f64()) as u64;
        let loss =
            f.lost_packets as f64 / (f.lost_packets as u64 + f.received_packets as u64) as f64;
        let mut base = match self.min_rtt {
            Some(min)
                if self
                    .min_rtt_at
                    .is_some_and(|at| now.saturating_duration_since(at) < RTT_WINDOW) =>
            {
                if smoothed < min {
                    self.min_rtt_at = Some(now);
                    smoothed
                } else {
                    min
                }
            }
            _ => {
                self.min_rtt_at = Some(now);
                smoothed
            }
        };
        // A delay step without loss is a slower path, not a longer queue: a
        // sustained rise rebases the reference instead of ratcheting the rate
        // down for the rest of the session.
        if smoothed > base + Duration::from_millis(20) && loss < 0.01 {
            let since = *self.above_base_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= RTT_REBASE {
                base = smoothed;
                self.min_rtt_at = Some(now);
                self.above_base_since = None;
            }
        } else {
            self.above_base_since = None;
        }
        self.min_rtt = Some(base);
        // Corroborate loss using a propagation-relative queue budget. Its floor
        // covers a pacing burst in each direction. The smoothed delay signal
        // retains its separate jitter allowance.
        let queue_budget = (base / 4).clamp(PACING_BURST * 2, Duration::from_millis(20));
        let delayed = smoothed > base + Duration::from_millis(20);
        // Moderate loss alone cannot distinguish a random-loss path from a
        // full queue. Hold probing; reduce on queue evidence or severe loss.
        let congested_loss = loss > 0.02 && (f.rtt > base + queue_budget || loss > 0.10);
        let recovery = smoothed.mul_f64(2.0).max(Duration::from_millis(500));
        let recovering = self
            .last_decrease
            .is_some_and(|last| now.saturating_duration_since(last) < recovery);
        self.rate = if congested_loss || delayed {
            if !recovering {
                self.last_decrease = Some(now);
                (self.rate * 85 / 100).min(delivered.saturating_mul(95) / 100)
            } else {
                self.rate
            }
        } else if !recovering && loss < 0.02 && delivered >= self.rate * 8 / 10 {
            // Fast discovery before congestion, then conservative avoidance.
            // Normalize by observed time, never by the number of reports, and
            // do not accumulate probe credit across a feedback gap.
            let response = if self.last_decrease.is_none() {
                smoothed.mul_f64(2.0).max(MIN_FEEDBACK_INTERVAL * 2)
            } else {
                recovery
            };
            let progress = observed.min(response).as_secs_f64() / response.as_secs_f64();
            let increase =
                (self.rate as f64 * (1.05f64.powf(progress) - 1.0)).max(1500.0 * progress);
            self.rate.saturating_add(increase.round() as u64)
        } else {
            self.rate
        };
        self.rate = self.rate.clamp(self.min_rate, self.max_rate);
        true
    }
    pub fn budget(&self, now: Instant, video_demand: u64) -> BandwidthBudget {
        // A bounded media-only startup window admits the first keyframe, which
        // is needed to obtain feedback. Missing/stale feedback then returns to
        // the conservative floor. Bulk always requires actual fresh feedback.
        let fresh = self
            .last_report
            .is_some_and(|at| now.saturating_duration_since(at) <= Duration::from_secs(2));
        let starting = self.last_report.is_none()
            && now.saturating_duration_since(self.started) < Duration::from_secs(2);
        let total = if fresh || starting {
            self.rate
        } else {
            self.min_rate
        };
        let available = total * 9 / 10; // protocol overhead and control reserve
        let media = video_demand.min(available);
        BandwidthBudget {
            media_bytes_per_second: media,
            bulk_bytes_per_second: if fresh { available - media } else { 0 },
            repair_bytes_per_second: media / 5,
        }
    }
}

/// Virtual-time pacer with bounded burst; callers await `ready` outside any lock.
#[derive(Clone)]
pub struct Pacer {
    next: Instant,
    rate: u64,
    burst: Duration,
}
impl Pacer {
    pub fn new(rate: u64, now: Instant) -> Option<Self> {
        if rate == 0 {
            None
        } else {
            Some(Self {
                next: now,
                rate,
                burst: PACING_BURST,
            })
        }
    }
    pub fn set_rate(&mut self, rate: u64) -> bool {
        if rate == 0 {
            false
        } else {
            self.rate = rate;
            true
        }
    }
    pub fn reserve(&mut self, bytes: usize, now: Instant, deadline: Instant) -> Option<Instant> {
        let ready = self.next.max(now.checked_sub(self.burst).unwrap_or(now));
        let finish = ready.checked_add(Duration::from_secs_f64(bytes as f64 / self.rate as f64))?;
        if finish > deadline {
            return None;
        }
        self.next = finish;
        Some(ready.max(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report_rtt(controller: &mut CongestionController, sequence: u64, rtt_ms: u64, at: Instant) {
        assert!(controller.report(
            Feedback {
                sequence,
                received_bytes: 90_000,
                reliable_received_bytes: 0,
                interval: Duration::from_millis(100),
                lost_packets: 0,
                received_packets: 100,
                rtt: Duration::from_millis(rtt_ms),
            },
            at
        ));
    }
    /// A Wi-Fi to cellular switch raises RTT by tens of milliseconds. The path
    /// itself got slower; the queue did not. The controller must stop reading
    /// that step as congestion and settle above the floor instead of ratcheting
    /// down for the rest of the session.
    #[test]
    fn persistent_rtt_step_does_not_pin_the_controller_to_the_floor() {
        let start = Instant::now();
        let mut controller =
            CongestionController::new(125_000, 1_000_000, 10_000_000, start).unwrap();
        let mut sequence = 0;
        let mut now = start;
        for _ in 0..30 {
            sequence += 1;
            now += Duration::from_millis(100);
            report_rtt(&mut controller, sequence, 8, now);
        }
        let before = controller.budget(now, 10_000_000).media_bytes_per_second;
        assert!(before > 125_000, "controller must be above the floor");
        for _ in 0..150 {
            sequence += 1;
            now += Duration::from_millis(100);
            report_rtt(&mut controller, sequence, 45, now);
        }
        let after = controller.budget(now, 10_000_000).media_bytes_per_second;
        assert!(
            after >= before / 2,
            "RTT step must not collapse the rate: before {before}, after {after}"
        );
    }
    #[test]
    fn feedback_silence_does_not_accumulate_bandwidth_probe_credit() {
        let start = Instant::now();
        let mut controller =
            CongestionController::new(125_000, 1_000_000, 10_000_000, start).unwrap();
        let now = start + Duration::from_secs(60);
        assert!(controller.report(
            Feedback {
                sequence: 1,
                received_bytes: 100_000,
                reliable_received_bytes: 0,
                interval: Duration::from_millis(100),
                lost_packets: 0,
                received_packets: 100,
                rtt: Duration::from_millis(10),
            },
            now
        ));
        assert_eq!(
            controller.budget(now, 10_000_000).media_bytes_per_second,
            945_000
        );
    }
    #[test]
    fn feedback_frequency_does_not_accelerate_bandwidth_probing() {
        let start = Instant::now();
        let run = |interval_ms: u64| {
            let mut controller =
                CongestionController::new(125_000, 1_000_000, 10_000_000, start).unwrap();
            for sequence in 1..=1000 / interval_ms {
                let now = start + Duration::from_millis(sequence * interval_ms);
                let offered = controller.budget(now, 10_000_000).media_bytes_per_second;
                assert!(controller.report(
                    Feedback {
                        sequence,
                        received_bytes: offered * interval_ms / 1000,
                        reliable_received_bytes: 0,
                        interval: Duration::from_millis(interval_ms),
                        lost_packets: 0,
                        received_packets: 100,
                        rtt: Duration::from_millis(125),
                    },
                    now
                ));
            }
            controller.budget(start + Duration::from_secs(1), 10_000_000)
        };
        // At most one byte of rounding per update, with compounded slack.
        assert!(
            run(50)
                .media_bytes_per_second
                .abs_diff(run(250).media_bytes_per_second)
                <= 32
        );
        assert!(run(50).media_bytes_per_second > 900_000);
    }
    #[test]
    fn random_loss_without_queueing_does_not_collapse_the_path_budget() {
        let start = Instant::now();
        let mut controller =
            CongestionController::new(125_000, 1_000_000, 10_000_000, start).unwrap();
        let initial = controller.budget(start, 1_000_000);
        for sequence in 1..=30 {
            let at = start + Duration::from_millis(sequence * 100);
            assert!(controller.report(
                Feedback {
                    sequence,
                    received_bytes: 85_500,
                    reliable_received_bytes: 0,
                    interval: Duration::from_millis(100),
                    lost_packets: 5,
                    received_packets: 95,
                    rtt: Duration::from_millis(40),
                },
                at
            ));
            assert_eq!(controller.budget(at, 1_000_000), initial);
        }
    }
    #[test]
    fn congestion_recovery_cannot_be_undone_by_early_clean_reports() {
        let now = Instant::now();
        let mut controller =
            CongestionController::new(125_000, 1_000_000, 10_000_000, now).unwrap();
        let report = Feedback {
            sequence: 1,
            received_bytes: 100_000,
            reliable_received_bytes: 0,
            interval: Duration::from_millis(100),
            lost_packets: 20,
            received_packets: 100,
            rtt: Duration::from_millis(10),
        };
        assert!(controller.report(report, now));
        let reduced = controller.budget(now, 10_000_000);
        assert!(reduced.media_bytes_per_second < 900_000);
        for sequence in 2..=5 {
            let at = now + Duration::from_millis((sequence - 1) * 100);
            assert!(controller.report(
                Feedback {
                    sequence,
                    lost_packets: 0,
                    ..report
                },
                at
            ));
            assert_eq!(controller.budget(at, 10_000_000), reduced);
        }
        let at = now + Duration::from_millis(500);
        assert!(controller.report(
            Feedback {
                sequence: 6,
                lost_packets: 0,
                ..report
            },
            at
        ));
        assert!(
            controller.budget(at, 10_000_000).media_bytes_per_second
                > reduced.media_bytes_per_second
        );
    }
    #[test]
    fn low_demand_video_uses_both_planes_to_estimate_the_shared_path() {
        let now = Instant::now();
        let mut controller = CongestionController::new(125000, 1000000, 10000000, now).unwrap();
        let feedback = Feedback {
            sequence: 1,
            received_bytes: 10000,
            reliable_received_bytes: 90000,
            interval: Duration::from_millis(100),
            lost_packets: 0,
            received_packets: 100,
            rtt: Duration::from_millis(10),
        };
        assert!(controller.report(feedback, now));
        assert!(controller.report(
            Feedback {
                sequence: 2,
                lost_packets: 5,
                ..feedback
            },
            now + Duration::from_millis(100)
        ));
        assert!(
            controller
                .budget(now + Duration::from_millis(100), 100000)
                .bulk_bytes_per_second
                > 500000
        );
        assert!(!controller.report(
            Feedback {
                sequence: 3,
                reliable_received_bytes: u64::MAX,
                ..feedback
            },
            now + Duration::from_millis(200)
        ));
    }
    #[test]
    fn startup_admits_media_but_never_bulk_and_has_a_fixed_expiry() {
        let now = Instant::now();
        let controller = CongestionController::new(125000, 1000000, 10000000, now).unwrap();
        let startup = controller.budget(now, 1000000);
        assert_eq!(startup.media_bytes_per_second, 900000);
        assert_eq!(startup.bulk_bytes_per_second, 0);
        let expired = controller.budget(now + Duration::from_secs(2), 1000000);
        assert_eq!(expired.media_bytes_per_second, 112500);
        assert_eq!(expired.bulk_bytes_per_second, 0);
    }
    #[test]
    fn timestamp_echo_subtracts_receiver_hold_and_rejects_invalid_clocks() {
        let report = foldvia_protocol::RateFeedback {
            sequence: 1,
            received_bytes: 1000,
            reliable_received_bytes: 0,
            interval_us: 100000,
            lost_packets: 0,
            received_packets: 1,
            echo_sent_us: 10000,
            ack_delay_us: 70000,
        };
        assert_eq!(
            Feedback::acknowledged(report, Duration::from_micros(120000))
                .unwrap()
                .rtt,
            Duration::from_millis(40)
        );
        assert!(Feedback::acknowledged(report, Duration::from_micros(9000)).is_none());
        assert!(Feedback::acknowledged(report, Duration::from_micros(40000)).is_none());
    }
    #[test]
    fn jitter_does_not_look_like_persistent_queue_growth() {
        let now = Instant::now();
        let mut c = CongestionController::new(125000, 1000000, 1000000, now).unwrap();
        for sequence in 1..=20 {
            assert!(c.report(
                Feedback {
                    sequence,
                    received_bytes: 100000,
                    reliable_received_bytes: 0,
                    interval: Duration::from_millis(100),
                    lost_packets: 0,
                    received_packets: 100,
                    rtt: Duration::from_millis(if sequence % 2 == 0 { 55 } else { 30 })
                },
                now + Duration::from_millis(sequence * 100)
            ));
        }
        assert_eq!(
            c.budget(now + Duration::from_secs(2), 2_000_000)
                .media_bytes_per_second,
            900000
        );
        for sequence in 21..=25 {
            c.report(
                Feedback {
                    sequence,
                    received_bytes: 50000,
                    reliable_received_bytes: 0,
                    interval: Duration::from_millis(100),
                    lost_packets: 0,
                    received_packets: 100,
                    rtt: Duration::from_millis(150),
                },
                now + Duration::from_millis(sequence * 100),
            );
        }
        assert!(
            c.budget(now + Duration::from_millis(2500), 2_000_000)
                .media_bytes_per_second
                < 900000
        );
    }
    #[test]
    fn congestion_bulk_reserve_and_expired_feedback() {
        let now = Instant::now();
        let mut c = CongestionController::new(125000, 1000000, 10000000, now).unwrap();
        assert_eq!(c.budget(now, 500000).bulk_bytes_per_second, 0);
        let good = Feedback {
            sequence: 1,
            received_bytes: 100000,
            reliable_received_bytes: 0,
            interval: Duration::from_millis(100),
            lost_packets: 0,
            received_packets: 100,
            rtt: Duration::from_millis(10),
        };
        assert!(c.report(good, now));
        let initial = c.budget(now, 500000);
        assert!(initial.bulk_bytes_per_second > 0);
        assert!(!c.report(good, now));
        assert!(c.report(
            Feedback {
                sequence: 2,
                lost_packets: 10,
                rtt: Duration::from_millis(80),
                ..good
            },
            now
        ));
        assert!(c.budget(now, 500000).bulk_bytes_per_second < initial.bulk_bytes_per_second);
        assert_eq!(
            c.budget(now + Duration::from_secs(3), 500000)
                .bulk_bytes_per_second,
            0
        );
    }
    #[test]
    fn pacing_drops_expired_work_without_reserving_capacity() {
        let now = Instant::now();
        let mut p = Pacer::new(1000, now).unwrap();
        assert!(
            p.reserve(100, now, now + Duration::from_millis(50))
                .is_none()
        );
        assert_eq!(p.reserve(100, now, now + Duration::from_secs(1)), Some(now));
        assert!(
            p.reserve(100, now, now + Duration::from_millis(150))
                .is_none()
        );
    }
}

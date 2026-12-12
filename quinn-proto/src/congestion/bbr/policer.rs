use crate::Instant;

/// Token-bucket policer detection, after Linux BBR's long-term bandwidth sampling.
///
/// A policer passes a burst at line rate until its bucket empties, then drops everything
/// above its token rate. BBR's max filter keeps the burst's rate, so it paces far above
/// the token rate and loses most of what it sends (one measured uplink: a 231 Mbit/s
/// estimate on a ~55 Mbit/s policer, 66% loss). Two consecutive sampling intervals that
/// both lose heavily yet deliver at nearly the same rate mark a policer; the controller
/// then uses their average rate at gain 1.0 for [`USE_ROUNDS`] rounds before probing
/// again.
#[derive(Debug, Clone, Default)]
pub(super) struct Policer {
    sampling: bool,
    rounds: u32,
    stamp: Option<Instant>,
    stamp_delivered: u64,
    stamp_lost: u64,
    /// Rate of the previous qualifying interval, or the policed rate while `in_use`.
    bw: u64,
    in_use: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PolicerEvent {
    None,
    /// A policer was detected; its rate is [`Policer::bw`].
    Detected,
    /// The policed rate has been used for [`USE_ROUNDS`] rounds; probe again.
    Expired,
}

/// Shortest and longest sampling interval, in rounds.
const MIN_INTERVAL_ROUNDS: u32 = 4;
const MAX_INTERVAL_ROUNDS: u32 = 16;
/// Lost/delivered ratio, beyond the persistent baseline, that ends an interval: 50/256.
const LOSS_THRESHOLD_NUM: u128 = 50;
const LOSS_THRESHOLD_DEN: u128 = 256;
/// Two intervals within 1/8 of each other's rate mark a policer.
const RATE_TOLERANCE_DIV: u64 = 8;
/// Rounds the policed rate is used before the controller probes again.
pub(super) const USE_ROUNDS: u32 = 48;

/// One acknowledgement batch, as the policer needs it.
pub(super) struct AckSummary {
    pub(super) now: Instant,
    pub(super) round_start: bool,
    pub(super) losses: bool,
    pub(super) app_limited: bool,
    pub(super) probe_bw: bool,
    /// Cumulative bytes delivered and lost on the connection.
    pub(super) delivered: u64,
    pub(super) lost: u64,
    /// Persistent random loss in parts per million of bytes sent.
    pub(super) baseline_ppm: u32,
}

impl Policer {
    pub(super) fn in_use(&self) -> bool {
        self.in_use
    }

    pub(super) fn bw(&self) -> u64 {
        self.bw
    }

    #[cfg(test)]
    pub(super) fn detected(bw: u64) -> Self {
        Self {
            bw,
            in_use: true,
            ..Self::default()
        }
    }

    pub(super) fn on_acks(&mut self, ack: &AckSummary) -> PolicerEvent {
        if self.in_use {
            if ack.probe_bw && ack.round_start {
                self.rounds += 1;
                if self.rounds >= USE_ROUNDS {
                    *self = Self::default();
                    return PolicerEvent::Expired;
                }
            }
            return PolicerEvent::None;
        }
        // Sampling starts at the first loss, once the bucket's burst is spent.
        if !self.sampling {
            if !ack.losses {
                return PolicerEvent::None;
            }
            self.start_interval(ack);
            self.sampling = true;
        }
        if ack.app_limited {
            // An app-limited interval underestimates the policed rate.
            *self = Self::default();
            return PolicerEvent::None;
        }
        if ack.round_start {
            self.rounds += 1;
        }
        if self.rounds < MIN_INTERVAL_ROUNDS {
            return PolicerEvent::None;
        }
        if self.rounds > MAX_INTERVAL_ROUNDS {
            *self = Self::default();
            return PolicerEvent::None;
        }
        // An interval ends on a loss, when the bucket is presumed empty.
        if !ack.losses {
            return PolicerEvent::None;
        }
        let delivered = ack.delivered - self.stamp_delivered;
        let lost = ack.lost - self.stamp_lost;
        if delivered == 0 || !exceeds_threshold(lost, delivered, ack.baseline_ppm) {
            return PolicerEvent::None;
        }
        let Some(stamp) = self.stamp else {
            return PolicerEvent::None;
        };
        let elapsed = ack.now.saturating_duration_since(stamp).as_nanos();
        if elapsed == 0 {
            return PolicerEvent::None;
        }
        let bw = (u128::from(delivered) * 1_000_000_000 / elapsed) as u64;
        if self.bw > 0 && bw.abs_diff(self.bw) <= self.bw / RATE_TOLERANCE_DIV {
            self.bw = (bw + self.bw) / 2;
            self.in_use = true;
            self.rounds = 0;
            return PolicerEvent::Detected;
        }
        self.bw = bw;
        self.start_interval(ack);
        PolicerEvent::None
    }

    fn start_interval(&mut self, ack: &AckSummary) {
        self.stamp = Some(ack.now);
        self.stamp_delivered = ack.delivered;
        self.stamp_lost = ack.lost;
        self.rounds = 0;
    }
}

/// Whether `lost / delivered` reaches the threshold on top of what the persistent
/// baseline alone loses, `p / (1 - p)` of delivered bytes.
fn exceeds_threshold(lost: u64, delivered: u64, baseline_ppm: u32) -> bool {
    let p = u128::from(baseline_ppm);
    let lost = u128::from(lost);
    let delivered = u128::from(delivered);
    // lost / delivered >= 50/256 + p / (1e6 - p), cross-multiplied.
    lost * LOSS_THRESHOLD_DEN * (1_000_000 - p)
        >= delivered * (LOSS_THRESHOLD_NUM * (1_000_000 - p) + LOSS_THRESHOLD_DEN * p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Duration;

    const RTT: Duration = Duration::from_millis(170);

    /// Feeds `rounds` rounds delivering `rate` bytes/s with `loss_permille` of sent bytes
    /// lost, one ack batch per round; returns the first event other than `None`.
    fn run(
        policer: &mut Policer,
        start: &mut Instant,
        totals: &mut (u64, u64),
        rounds: u32,
        rate: u64,
        loss_permille: u64,
        baseline_ppm: u32,
    ) -> PolicerEvent {
        for _ in 0..rounds {
            *start += RTT;
            let delivered = rate * RTT.as_millis() as u64 / 1000;
            let lost = delivered * loss_permille / (1000 - loss_permille);
            totals.0 += delivered;
            totals.1 += lost;
            let event = policer.on_acks(&AckSummary {
                now: *start,
                round_start: true,
                losses: lost > 0,
                app_limited: false,
                probe_bw: true,
                delivered: totals.0,
                lost: totals.1,
                baseline_ppm,
            });
            if event != PolicerEvent::None {
                return event;
            }
        }
        PolicerEvent::None
    }

    #[test]
    fn steady_heavy_loss_at_a_steady_rate_is_a_policer() {
        let mut policer = Policer::default();
        let (mut now, mut totals) = (Instant::now(), (0, 0));
        let rate = 6_900_000; // ~55 Mbit/s
        let event = run(&mut policer, &mut now, &mut totals, 20, rate, 400, 0);
        assert_eq!(event, PolicerEvent::Detected);
        assert!(policer.in_use());
        assert!(
            policer.bw().abs_diff(rate) <= rate / 10,
            "bw {}",
            policer.bw()
        );

        let event = run(&mut policer, &mut now, &mut totals, USE_ROUNDS, rate, 0, 0);
        assert_eq!(event, PolicerEvent::Expired);
        assert!(!policer.in_use());
    }

    #[test]
    fn random_loss_within_the_baseline_is_not_a_policer() {
        let mut policer = Policer::default();
        let (mut now, mut totals) = (Instant::now(), (0, 0));
        // 18% loss at a steady rate, on a path whose baseline random loss is 11%.
        let event = run(
            &mut policer,
            &mut now,
            &mut totals,
            64,
            25_000_000,
            180,
            110_000,
        );
        assert_eq!(event, PolicerEvent::None);
        assert!(!policer.in_use());
    }

    #[test]
    fn light_loss_is_not_a_policer() {
        let mut policer = Policer::default();
        let (mut now, mut totals) = (Instant::now(), (0, 0));
        let event = run(&mut policer, &mut now, &mut totals, 64, 25_000_000, 50, 0);
        assert_eq!(event, PolicerEvent::None);
    }

    #[test]
    fn heavy_loss_at_a_changing_rate_is_not_a_policer() {
        let mut policer = Policer::default();
        let (mut now, mut totals) = (Instant::now(), (0, 0));
        let mut rate = 2_000_000;
        for _ in 0..8 {
            let event = run(&mut policer, &mut now, &mut totals, 5, rate, 400, 0);
            assert_eq!(event, PolicerEvent::None);
            rate *= 2;
        }
    }

    #[test]
    fn threshold_adds_the_baseline() {
        assert!(exceeds_threshold(50, 256, 0));
        assert!(!exceeds_threshold(49, 256, 0));
        // 11% baseline: 0.1953 + 0.1236 = 0.3189 of delivered.
        assert!(!exceeds_threshold(31, 100, 110_000));
        assert!(exceeds_threshold(32, 100, 110_000));
    }
}

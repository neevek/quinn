/// Loss that persists regardless of sending rate, as a low order statistic of the
/// per-round loss ratio over recent rounds.
///
/// BBR models a path by its delivery rate, so under random loss `p` a probe at 1.25 × the
/// estimate delivers 1.25 × (1 − p) of it. When that falls below the estimate's own
/// refresh, every gain cycle shrinks it, and BBR collapses on paths with persistent random
/// loss (one measured long-haul downlink lost 11–14% at every rate from 100 to 230
/// Mbit/s). Congestion and policers drop only above the path's rate, so at least one
/// round in the window (the 0.75 drain round of each gain cycle) sees almost no loss and
/// the baseline stays near zero; random loss shows in every round.
#[derive(Debug, Clone)]
pub(super) struct BaselineLoss {
    round_acked: u64,
    round_lost: u64,
    /// Per-round loss ratios in parts per million, newest at `next - 1`.
    ratios: [u32; WINDOW_ROUNDS],
    next: usize,
    filled: usize,
}

/// Rounds in the minimum filter: four 8-round gain cycles, about 6 s at 180 ms RTT.
const WINDOW_ROUNDS: usize = 32;

/// The baseline is the ratio at this rank from the lowest (0 = minimum). The minimum of
/// noisy rounds runs well under the true random loss; one rank above it still reads zero
/// for a policer, whose window holds a clean drain round per 8-round cycle.
const LOW_RANK: usize = 2;

/// Rounds needed before the baseline is trusted.
const MIN_ROUNDS: usize = 8;

/// Packets a round must carry for its loss ratio to count; smaller rounds are too noisy.
const MIN_ROUND_PACKETS: u64 = 64;

/// Highest baseline compensated for: a path losing more than half of everything at every
/// rate is not worth sending twice as much into.
const MAX_BASELINE_PPM: u32 = 500_000;

impl BaselineLoss {
    pub(super) fn new() -> Self {
        Self {
            round_acked: 0,
            round_lost: 0,
            ratios: [0; WINDOW_ROUNDS],
            next: 0,
            filled: 0,
        }
    }

    pub(super) fn on_acks(&mut self, acked: u64, lost: u64) {
        self.round_acked += acked;
        self.round_lost += lost;
    }

    /// Closes the current round, recording its ratio when it carried enough packets.
    pub(super) fn on_round_start(&mut self, mtu: u64) {
        let total = self.round_acked + self.round_lost;
        if total >= MIN_ROUND_PACKETS * mtu.max(1) {
            self.ratios[self.next] =
                (u128::from(self.round_lost) * 1_000_000 / u128::from(total)) as u32;
            self.next = (self.next + 1) % WINDOW_ROUNDS;
            self.filled = (self.filled + 1).min(WINDOW_ROUNDS);
        }
        self.round_acked = 0;
        self.round_lost = 0;
    }

    /// The baseline loss ratio in parts per million, `0` until enough rounds are seen.
    pub(super) fn ppm(&self) -> u32 {
        if self.filled < MIN_ROUNDS {
            return 0;
        }
        let mut ratios = self.ratios;
        let ratios = &mut ratios[..self.filled];
        ratios.sort_unstable();
        ratios[LOW_RANK.min(self.filled - 1)].min(MAX_BASELINE_PPM)
    }

    /// Factor to scale rates and windows by so that delivered bytes, not sent bytes,
    /// match the model: `1 / (1 - baseline)`.
    pub(super) fn compensation(&self) -> f64 {
        1_000_000.0 / (1_000_000 - self.ppm()) as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MTU: u64 = 1200;

    fn round(loss: &mut BaselineLoss, packets: u64, lost_permille: u64) {
        let lost = packets * lost_permille / 1000;
        loss.on_acks((packets - lost) * MTU, lost * MTU);
        loss.on_round_start(MTU);
    }

    #[test]
    fn random_loss_in_every_round_sets_the_baseline() {
        let mut loss = BaselineLoss::new();
        // One outlier round under the rest must not drag the baseline down.
        round(&mut loss, 1000, 40);
        for i in 0..WINDOW_ROUNDS - 1 {
            round(&mut loss, 1000, 110 + (i as u64 % 4) * 10);
        }
        assert_eq!(loss.ppm(), 110_000);
        let comp = loss.compensation();
        assert!((comp - 1.0 / 0.89).abs() < 1e-9, "compensation {comp}");
    }

    #[test]
    fn one_clean_round_per_cycle_means_no_baseline() {
        let mut loss = BaselineLoss::new();
        for i in 0..WINDOW_ROUNDS {
            // Policer: heavy loss while probing, none in the drain round.
            let permille = if i % 8 == 1 { 0 } else { 300 };
            round(&mut loss, 1000, permille);
        }
        assert_eq!(loss.ppm(), 0);
        assert_eq!(loss.compensation(), 1.0);
    }

    #[test]
    fn small_rounds_and_too_few_rounds_do_not_count() {
        let mut loss = BaselineLoss::new();
        for _ in 0..MIN_ROUNDS - 1 {
            round(&mut loss, 1000, 200);
        }
        assert_eq!(loss.ppm(), 0, "not enough rounds yet");
        for _ in 0..WINDOW_ROUNDS {
            round(&mut loss, MIN_ROUND_PACKETS - 1, 0);
        }
        assert_eq!(loss.ppm(), 0, "still not enough rounds");
        round(&mut loss, 1000, 200);
        assert_eq!(loss.ppm(), 200_000);
    }

    #[test]
    fn one_clean_round_per_cycle_holds_with_a_partly_filled_window() {
        let mut loss = BaselineLoss::new();
        for i in 0..16 {
            let permille = if i % 8 == 1 { 0 } else { 300 };
            round(&mut loss, 1000, permille);
        }
        // Two clean rounds in 16: the rank-2 ratio is a lossy one.
        assert_eq!(loss.ppm(), 300_000);
        for i in 16..WINDOW_ROUNDS {
            let permille = if i % 8 == 1 { 0 } else { 300 };
            round(&mut loss, 1000, permille);
        }
        assert_eq!(loss.ppm(), 0);
    }

    #[test]
    fn the_baseline_is_capped() {
        let mut loss = BaselineLoss::new();
        for _ in 0..WINDOW_ROUNDS {
            round(&mut loss, 1000, 900);
        }
        assert_eq!(loss.ppm(), MAX_BASELINE_PPM);
        assert_eq!(loss.compensation(), 2.0);
    }
}

//! Pacing of packet transmissions.

use crate::{Duration, Instant};

use tracing::warn;

/// A simple token-bucket pacer
///
/// The pacer's capacity is derived on a fraction of the congestion window
/// which can be sent in regular intervals
/// Once the bucket is empty, further transmission is blocked.
/// The bucket refills at a rate slightly faster
/// than one congestion window per RTT, as recommended in
/// <https://tools.ietf.org/html/draft-ietf-quic-recovery-34#section-7.7>
pub(super) struct Pacer {
    capacity: u64,
    last_window: u64,
    last_mtu: u16,
    tokens: u64,
    prev: Instant,
    /// When rate pacing last told the connection to come back. Its timer can fire late
    /// (macOS coalesces timers; p99 6 ms measured), and the tokens of the overdue time
    /// would otherwise overflow `capacity` and be lost.
    wake_at: Option<Instant>,
}

impl Pacer {
    /// Obtains a new [`Pacer`].
    pub(super) fn new(smoothed_rtt: Duration, window: u64, mtu: u16, now: Instant) -> Self {
        let capacity = optimal_capacity(smoothed_rtt, window, mtu);
        Self {
            capacity,
            last_window: window,
            last_mtu: mtu,
            tokens: capacity,
            prev: now,
            wake_at: None,
        }
    }

    /// Record that a packet has been transmitted.
    pub(super) fn on_transmit(&mut self, packet_length: u16) {
        self.tokens = self.tokens.saturating_sub(packet_length.into())
    }

    /// Return how long we need to wait before sending `bytes_to_send`
    ///
    /// If we can send a packet right away, this returns `None`. Otherwise, returns `Some(d)`,
    /// where `d` is the time before this function should be called again.
    ///
    /// The 5/4 ratio used here comes from the suggestion that N = 1.25 in the draft IETF RFC for
    /// QUIC.
    ///
    /// A `rate` (bytes per second) from the congestion controller replaces the window-based
    /// refill, so a rate-modelling controller is not paced at its window's 2 × BDP.
    pub(super) fn delay(
        &mut self,
        smoothed_rtt: Duration,
        bytes_to_send: u64,
        mtu: u16,
        window: u64,
        rate: Option<u64>,
        now: Instant,
    ) -> Option<Instant> {
        if let Some(rate) = rate.filter(|&rate| rate > 0) {
            return self.delay_at_rate(rate, bytes_to_send, mtu, now);
        }
        self.wake_at = None;

        debug_assert_ne!(
            window, 0,
            "zero-sized congestion control window is nonsense"
        );

        if window != self.last_window || mtu != self.last_mtu {
            self.capacity = optimal_capacity(smoothed_rtt, window, mtu);

            // Clamp the tokens
            self.tokens = self.capacity.min(self.tokens);
            self.last_window = window;
            self.last_mtu = mtu;
        }

        // if we can already send a packet, there is no need for delay
        if self.tokens >= bytes_to_send {
            return None;
        }

        // we disable pacing for extremely large windows
        if window > u64::from(u32::MAX) {
            return None;
        }

        let window = window as u32;

        let time_elapsed = now.checked_duration_since(self.prev).unwrap_or_else(|| {
            warn!("received a timestamp early than a previous recorded time, ignoring");
            Default::default()
        });

        if smoothed_rtt.as_nanos() == 0 {
            return None;
        }

        let elapsed_rtts = time_elapsed.as_secs_f64() / smoothed_rtt.as_secs_f64();
        let new_tokens = window as f64 * 1.25 * elapsed_rtts;
        self.tokens = self
            .tokens
            .saturating_add(new_tokens as _)
            .min(self.capacity);

        self.prev = now;

        // if we can already send a packet, there is no need for delay
        if self.tokens >= bytes_to_send {
            return None;
        }

        let unscaled_delay = smoothed_rtt
            .checked_mul((bytes_to_send.max(self.capacity) - self.tokens) as _)
            .unwrap_or(Duration::MAX)
            / window;

        // divisions come before multiplications to prevent overflow
        // this is the time at which the pacing window becomes empty
        Some(self.prev + (unscaled_delay / 5) * 4)
    }
}

impl Pacer {
    fn delay_at_rate(
        &mut self,
        rate: u64,
        bytes_to_send: u64,
        mtu: u16,
        now: Instant,
    ) -> Option<Instant> {
        let capacity = rate_capacity(rate, mtu);
        if capacity != self.capacity {
            self.capacity = capacity;
            self.tokens = self.tokens.min(capacity);
        }
        // Makes the window-based path recompute its capacity if the controller stops
        // supplying a rate.
        self.last_window = 0;
        let wake_at = self.wake_at.take();

        if self.tokens >= bytes_to_send {
            return None;
        }

        let elapsed = now.checked_duration_since(self.prev).unwrap_or_else(|| {
            warn!("received a timestamp early than a previous recorded time, ignoring");
            Default::default()
        });
        let new_tokens = (u128::from(rate) * elapsed.as_nanos() / NANOS_PER_SEC) as u64;
        // A late wake-up keeps the tokens its overdue time earned. Capped at `capacity`,
        // every late timer cost a slice of the rate; BBR then measured that shortfall as
        // the path's bandwidth and paced lower, which shrank the burst and lost more: a
        // Wi-Fi download fell from 13 to 3-4 MB/s and stayed there.
        let overdue = wake_at.map_or(Duration::ZERO, |at| now.saturating_duration_since(at));
        let overdue = overdue.min(MAX_CREDITED_LATENESS);
        let owed = (u128::from(rate) * overdue.as_nanos() / NANOS_PER_SEC) as u64;
        let cap = (self.capacity + owed)
            .min(MAX_BURST_SIZE * mtu as u64)
            .max(self.capacity);
        if new_tokens > 0 {
            self.tokens = self.tokens.saturating_add(new_tokens).min(cap);
            self.prev = now;
        }

        if self.tokens >= bytes_to_send {
            return None;
        }

        let missing = bytes_to_send.max(self.capacity).saturating_sub(self.tokens);
        let wait_nanos = u128::from(missing) * NANOS_PER_SEC / u128::from(rate);
        let at = self.prev + Duration::from_nanos(wait_nanos.min(u128::from(u64::MAX)) as u64);
        self.wake_at = Some(at);
        Some(at)
    }
}

/// Pacer capacity for a rate in bytes per second: one burst interval's worth, clamped
/// like [`optimal_capacity`].
fn rate_capacity(rate: u64, mtu: u16) -> u64 {
    let capacity = (u128::from(rate) * BURST_INTERVAL_NANOS / NANOS_PER_SEC) as u64;
    capacity.clamp(MIN_BURST_SIZE * mtu as u64, MAX_BURST_SIZE * mtu as u64)
}

const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Calculates a pacer capacity for a certain window and RTT
///
/// The goal is to emit a burst (of size `capacity`) in timer intervals
/// which compromise between
/// - ideally distributing datagrams over time
/// - constantly waking up the connection to produce additional datagrams
///
/// Too short burst intervals means we will never meet them since the timer
/// accuracy in user-space is not high enough. If we miss the interval by more
/// than 25%, we will lose that part of the congestion window since no additional
/// tokens for the extra-elapsed time can be stored.
///
/// Too long burst intervals make pacing less effective.
fn optimal_capacity(smoothed_rtt: Duration, window: u64, mtu: u16) -> u64 {
    let rtt = smoothed_rtt.as_nanos().max(1);

    let capacity = ((window as u128 * BURST_INTERVAL_NANOS) / rtt) as u64;

    // Small bursts are less efficient (no GSO), could increase latency and don't effectively
    // use the channel's buffer capacity. Large bursts might block the connection on sending.
    capacity.clamp(MIN_BURST_SIZE * mtu as u64, MAX_BURST_SIZE * mtu as u64)
}

/// The burst interval
///
/// The capacity will we refilled in 4/5 of that time.
/// 2ms is chosen here since framework timers might have 1ms precision.
/// If kernel-level pacing is supported later a higher time here might be
/// more applicable.
const BURST_INTERVAL_NANOS: u128 = 2_000_000; // 2ms

/// Lateness a rate-paced wake-up is credited for. A deadline can go stale when congestion
/// control blocks the sender before the pacer is asked again, and crediting all of that
/// time would release a burst after the stall.
const MAX_CREDITED_LATENESS: Duration = Duration::from_millis(10);

/// Allows some usage of GSO, and doesn't slow down the handshake.
const MIN_BURST_SIZE: u64 = 10;

/// Creating 256 packets took 1ms in a benchmark, so larger bursts don't make sense.
const MAX_BURST_SIZE: u64 = 256;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn does_not_panic_on_bad_instant() {
        let old_instant = Instant::now();
        let new_instant = old_instant + Duration::from_micros(15);
        let rtt = Duration::from_micros(400);

        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(Duration::from_micros(0), 0, 1500, 1, None, old_instant)
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(Duration::from_micros(0), 1600, 1500, 1, None, old_instant)
                .is_none()
        );
        assert!(
            Pacer::new(rtt, 30000, 1500, new_instant)
                .delay(
                    Duration::from_micros(0),
                    1500,
                    1500,
                    3000,
                    None,
                    old_instant
                )
                .is_none()
        );
    }

    #[test]
    fn derives_initial_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let pacer = Pacer::new(rtt, window, mtu, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * BURST_INTERVAL_NANOS / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(Duration::from_millis(0), window, mtu, now);
        assert_eq!(pacer.capacity, MAX_BURST_SIZE * mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);

        let pacer = Pacer::new(rtt, 1, mtu, now);
        assert_eq!(pacer.capacity, MIN_BURST_SIZE * mtu as u64);
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn adjusts_capacity() {
        let window = 2_000_000;
        let mtu = 1500;
        let rtt = Duration::from_millis(50);
        let now = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * BURST_INTERVAL_NANOS / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, pacer.capacity);
        let initial_tokens = pacer.tokens;

        pacer.delay(rtt, mtu as u64, mtu, window * 2, None, now);
        assert_eq!(
            pacer.capacity,
            (2 * window as u128 * BURST_INTERVAL_NANOS / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens);

        pacer.delay(rtt, mtu as u64, mtu, window / 2, None, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 / 2 * BURST_INTERVAL_NANOS / rtt.as_nanos()) as u64
        );
        assert_eq!(pacer.tokens, initial_tokens / 2);

        pacer.delay(rtt, mtu as u64, mtu * 2, window, None, now);
        assert_eq!(
            pacer.capacity,
            (window as u128 * BURST_INTERVAL_NANOS / rtt.as_nanos()) as u64
        );

        pacer.delay(rtt, mtu as u64, 20_000, window, None, now);
        assert_eq!(pacer.capacity, 20_000_u64 * MIN_BURST_SIZE);
    }

    #[test]
    fn computes_pause_correctly() {
        let window = 2_000_000u64;
        let mtu = 1000;
        let rtt = Duration::from_millis(50);
        let old_instant = Instant::now();

        let mut pacer = Pacer::new(rtt, window, mtu, old_instant);
        let packet_capacity = pacer.capacity / mtu as u64;

        for _ in 0..packet_capacity {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, window, None, old_instant),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        let pace_duration = Duration::from_nanos((BURST_INTERVAL_NANOS * 4 / 5) as u64);

        assert_eq!(
            pacer
                .delay(rtt, mtu as u64, mtu, window, None, old_instant)
                .expect("Send must be delayed")
                .duration_since(old_instant),
            pace_duration
        );

        // Refill half of the tokens
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                window,
                None,
                old_instant + pace_duration / 2
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity / 2);

        for _ in 0..packet_capacity / 2 {
            assert_eq!(
                pacer.delay(rtt, mtu as u64, mtu, window, None, old_instant),
                None,
                "When capacity is available packets should be sent immediately"
            );

            pacer.on_transmit(mtu);
        }

        // Refill all capacity by waiting more than the expected duration
        assert_eq!(
            pacer.delay(
                rtt,
                mtu as u64,
                mtu,
                window,
                None,
                old_instant + pace_duration * 3 / 2
            ),
            None
        );
        assert_eq!(pacer.tokens, pacer.capacity);
    }

    #[test]
    fn paces_at_the_supplied_rate_regardless_of_window() {
        let mtu = 1200;
        let rate = 6_250_000; // 50 Mbit/s
        let rtt = Duration::from_millis(180);
        // A window of 2 × BDP at a far higher rate must not raise the pace.
        let window = 50_000_000;
        let start = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, start);

        let mut now = start;
        let mut sent = 0u64;
        let end = start + Duration::from_secs(1);
        while now < end {
            match pacer.delay(rtt, mtu as u64, mtu, window, Some(rate), now) {
                None => {
                    pacer.on_transmit(mtu);
                    sent += mtu as u64;
                }
                Some(at) => now = at.max(now + Duration::from_micros(1)),
            }
        }
        // One second at the rate, plus at most the initial burst.
        let burst = MAX_BURST_SIZE * mtu as u64;
        assert!(sent <= rate + burst, "sent {sent} at rate {rate}");
        assert!(sent >= rate * 95 / 100, "sent {sent} at rate {rate}");
    }

    #[test]
    fn late_wakeups_keep_the_rate() {
        let mtu = 1200;
        let rate = 5_000_000;
        let rtt = Duration::from_millis(12);
        let window = 50_000_000;
        let start = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, start);

        let mut now = start;
        let mut sent = 0u64;
        let mut wakes = 0u32;
        let end = start + Duration::from_secs(1);
        while now < end {
            match pacer.delay(rtt, mtu as u64, mtu, window, Some(rate), now) {
                None => {
                    pacer.on_transmit(mtu);
                    sent += mtu as u64;
                }
                Some(at) => {
                    wakes += 1;
                    let late = Duration::from_millis(u64::from(wakes % 4));
                    now = at.max(now + Duration::from_micros(1)) + late;
                }
            }
        }
        let burst = MAX_BURST_SIZE * mtu as u64;
        assert!(sent <= rate + burst, "sent {sent} at rate {rate}");
        assert!(sent >= rate * 95 / 100, "sent {sent} at rate {rate}");
    }

    #[test]
    fn a_stale_deadline_credits_bounded_lateness() {
        let mtu = 1200;
        let rate = 5_000_000;
        let rtt = Duration::from_millis(12);
        let window = 50_000_000;
        let start = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, start);
        while pacer
            .delay(rtt, mtu as u64, mtu, window, Some(rate), start)
            .is_none()
        {
            pacer.on_transmit(mtu);
        }
        let at = pacer
            .delay(rtt, mtu as u64, mtu, window, Some(rate), start)
            .unwrap();
        pacer.delay(
            rtt,
            u64::MAX,
            mtu,
            window,
            Some(rate),
            at + Duration::from_secs(1),
        );
        let owed = rate * MAX_CREDITED_LATENESS.as_millis() as u64 / 1000;
        assert_eq!(pacer.tokens, pacer.capacity + owed);
    }

    #[test]
    fn rate_capacity_is_one_burst_interval() {
        let mtu = 1200;
        assert_eq!(
            rate_capacity(100_000_000, mtu),
            (100_000_000u128 * BURST_INTERVAL_NANOS / NANOS_PER_SEC) as u64
        );
        assert_eq!(rate_capacity(1, mtu), MIN_BURST_SIZE * mtu as u64);
        assert_eq!(rate_capacity(u64::MAX, mtu), MAX_BURST_SIZE * mtu as u64);
    }

    #[test]
    fn falls_back_to_window_pacing_when_the_rate_goes_away() {
        let mtu = 1200;
        let rtt = Duration::from_millis(50);
        let window = 2_000_000;
        let now = Instant::now();
        let mut pacer = Pacer::new(rtt, window, mtu, now);
        pacer.delay(rtt, mtu as u64, mtu, window, Some(1), now);
        assert_eq!(pacer.capacity, MIN_BURST_SIZE * mtu as u64);
        pacer.delay(rtt, mtu as u64, mtu, window, None, now);
        assert_eq!(pacer.capacity, optimal_capacity(rtt, window, mtu));
    }
}

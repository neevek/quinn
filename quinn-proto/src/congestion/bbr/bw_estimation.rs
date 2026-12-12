use std::collections::VecDeque;
use std::fmt::{Debug, Display, Formatter};

use super::min_max::MinMax;
use crate::{Duration, Instant};

/// Delivery-rate sampling as in draft-cheng-iccrg-delivery-rate-estimation: a sample is
/// the bytes delivered while a packet was in flight, divided by the longer of its send
/// and ack intervals. The rate between two consecutive sends or two consecutive acks is
/// not a usable sample: GSO batches and ACK compression make it many times the path's
/// rate, and the max filter keeps that overestimate for ten rounds.
#[derive(Clone, Debug, Default)]
pub(crate) struct BandwidthEstimation {
    delivered: u64,
    delivered_time: Option<Instant>,
    first_sent_time: Option<Instant>,
    /// One record per distinct send time, oldest first. Packets of one GSO batch share a
    /// send time and the delivery state it had.
    sends: VecDeque<SendRecord>,
    /// The latest-sent packet acknowledged since the last `end_acks`.
    newest_acked: Option<SendRecord>,
    max_filter: MinMax,
    acked_at_last_window: u64,
    /// While nonzero, the sender went idle with nothing to send (no data, or blocked by
    /// flow control) and this is `delivered` plus the bytes then in flight. Packets sent
    /// before delivery passes it give app-limited samples.
    app_limited_until: u64,
    /// Whether the latest sample was app-limited, or no sample has been taken.
    last_sample_app_limited: bool,
}

#[derive(Clone, Copy, Debug)]
struct SendRecord {
    sent: Instant,
    delivered: u64,
    delivered_time: Instant,
    first_sent_time: Instant,
    app_limited: bool,
}

/// Bound on outstanding send records, about 256 KiB. Records are one per distinct send
/// time, and the pacer releases packets on every driver wake-up, so a fast connection
/// on a long path can hold more than this in flight (one packet per 25 us over 200 ms
/// is 8000). Every other record is then dropped, so each packet in flight still maps
/// to a nearby older record, at a coarser resolution; evicting the oldest instead left
/// their acknowledgements with no record, and sampling stopped.
const MAX_SEND_RECORDS: usize = 4096;

impl BandwidthEstimation {
    pub(crate) fn on_sent(&mut self, now: Instant, _bytes: u64) {
        if self.sends.is_empty() {
            // Nothing tracked in flight: the next sample's interval starts now.
            self.first_sent_time = Some(now);
            self.delivered_time = Some(now);
        }
        if self.sends.back().is_some_and(|last| last.sent >= now) {
            return;
        }
        if self.sends.len() == MAX_SEND_RECORDS {
            let mut keep = false;
            self.sends.retain(|_| {
                keep = !keep;
                keep
            });
        }
        self.sends.push_back(SendRecord {
            sent: now,
            delivered: self.delivered,
            delivered_time: self.delivered_time.unwrap_or(now),
            first_sent_time: self.first_sent_time.unwrap_or(now),
            app_limited: self.app_limited_until != 0,
        });
    }

    pub(crate) fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        _round: u64,
        _app_limited: bool,
    ) {
        self.delivered += bytes;
        self.delivered_time = Some(now);
        if self.app_limited_until != 0 && self.delivered > self.app_limited_until {
            self.app_limited_until = 0;
        }
        // The record for `sent` is the newest one sent at or before it.
        let idx = self.sends.partition_point(|record| record.sent <= sent);
        let Some(record) = idx.checked_sub(1).map(|i| self.sends[i]) else {
            return;
        };
        if self
            .newest_acked
            .map_or(true, |newest| record.sent > newest.sent)
        {
            self.newest_acked = Some(record);
        }
    }

    pub(crate) fn retire_sends(&mut self, oldest: Option<Instant>) {
        if let Some(oldest) = oldest {
            // Downsampling can leave a packet mapped to the preceding record.
            let keep = self
                .sends
                .partition_point(|record| record.sent <= oldest)
                .saturating_sub(1);
            self.sends.drain(..keep);
        } else {
            self.sends.clear();
        }
        if self.sends.capacity() > 64 && self.sends.len() < self.sends.capacity() / 4 {
            self.sends.shrink_to((self.sends.len() * 2).max(64));
        }
    }

    /// Replaces the estimate with `rate`, forgetting every earlier sample.
    pub(crate) fn reset_estimate(&mut self, current_round: u64, rate: u64) {
        self.max_filter.reset();
        self.max_filter.update_max(current_round, rate);
    }

    pub(crate) fn delivered(&self) -> u64 {
        self.delivered
    }

    pub(crate) fn bytes_acked_this_window(&self) -> u64 {
        self.delivered - self.acked_at_last_window
    }

    /// Takes one rate sample for the acknowledgements since the last call. Samples with
    /// an interval under `min_rtt` are discarded, as their ack interval was compressed.
    ///
    /// `app_limited` is whether the sender is idle now with nothing it may send. The
    /// samples it affects are those of packets sent from now on; judging a sample by the
    /// sender's state when it is acknowledged let flow-control-limited rounds lower the
    /// estimate, and pacing at that estimate lengthened every window round trip further.
    pub(crate) fn end_acks(
        &mut self,
        current_round: u64,
        app_limited: bool,
        in_flight: u64,
        min_rtt: Duration,
    ) {
        self.acked_at_last_window = self.delivered;
        self.take_sample(current_round, min_rtt);
        // Partial or reordered ACKs can still refer to the remaining flight.
        if in_flight == 0 {
            self.sends.clear();
        }
        if app_limited {
            self.app_limited_until = (self.delivered + in_flight).max(1);
        }
    }

    fn take_sample(&mut self, current_round: u64, min_rtt: Duration) {
        let Some(record) = self.newest_acked.take() else {
            return;
        };
        self.first_sent_time = self.first_sent_time.max(Some(record.sent));

        let Some(delivered_time) = self.delivered_time else {
            return;
        };
        let send_elapsed = record
            .sent
            .saturating_duration_since(record.first_sent_time);
        let ack_elapsed = delivered_time.saturating_duration_since(record.delivered_time);
        let interval = send_elapsed.max(ack_elapsed);
        if interval.is_zero() || interval < min_rtt {
            return;
        }
        let Some(rate) = Self::bw_from_delta(self.delivered - record.delivered, interval) else {
            return;
        };
        self.last_sample_app_limited = record.app_limited;
        // An app-limited sample only shows a lower bound on the path's rate.
        if !record.app_limited || rate > self.max_filter.get() {
            self.max_filter.update_max(current_round, rate);
        }
    }

    /// Whether the latest rate sample was app-limited, so cannot show that the path's
    /// rate has stopped growing. True before the first sample.
    pub(crate) fn last_sample_app_limited(&self) -> bool {
        self.last_sample_app_limited || self.max_filter.get() == 0
    }

    pub(crate) fn get_estimate(&self) -> u64 {
        self.max_filter.get()
    }

    pub(crate) const fn bw_from_delta(bytes: u64, delta: Duration) -> Option<u64> {
        let window_duration_ns = delta.as_nanos();
        if window_duration_ns == 0 {
            return None;
        }
        let b_ns = bytes as u128 * 1_000_000_000;
        let bytes_per_second = b_ns / window_duration_ns;
        Some(bytes_per_second as u64)
    }
}

impl Display for BandwidthEstimation {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:.3} MB/s",
            self.get_estimate() as f32 / (1024 * 1024) as f32
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_small_flight_retires_completed_sends() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        for i in 0..5000 {
            let now = start + Duration::from_millis(i);
            est.on_sent(now, 1200);
            if i >= 2 {
                est.on_ack(now, now - Duration::from_millis(2), 1200, i, false);
                est.end_acks(i, false, 2400, Duration::ZERO);
                est.retire_sends(Some(now - Duration::from_millis(1)));
            }
            assert!(est.sends.len() <= 2);
        }
        assert!(est.get_estimate() > 0);
        assert!(est.sends.capacity() <= 64);
    }

    /// Sends `rate` bytes/s in GSO bursts of `burst` packets every `interval`; each ACK
    /// arrives `rtt` later, several packets at once, as compressed ACKs do.
    fn estimate_after(rate: u64, burst: u64, interval: Duration, rtt: Duration) -> u64 {
        let mtu = 1200u64;
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        let bursts = (Duration::from_secs(3).as_nanos() / interval.as_nanos()) as u64;
        let bytes_per_burst = rate * interval.as_nanos() as u64 / 1_000_000_000;
        let packets = (bytes_per_burst / mtu).max(1).min(burst.max(1));
        let mut pending = VecDeque::new();
        let mut round = 0;
        for i in 0..bursts {
            let now = start + interval * i as u32;
            while pending.front().is_some_and(|&(at, _)| at <= now) {
                let (at, sent): (Instant, Instant) = pending.pop_front().unwrap();
                for _ in 0..packets {
                    est.on_ack(at, sent, mtu, round, false);
                }
                round += 1;
                est.end_acks(round, false, pending.len() as u64 * packets * mtu, rtt);
            }
            est.on_sent(now, packets * mtu);
            pending.push_back((now + rtt, now));
        }
        est.get_estimate()
    }

    #[test]
    fn reordered_ack_still_has_its_send_record() {
        let t = Instant::now();
        let step = Duration::from_millis(10);
        let mut est = BandwidthEstimation::default();
        est.on_sent(t, 1200);
        est.on_sent(t + step, 1200);
        est.on_ack(t + step * 10, t + step, 1200, 1, false);
        est.end_acks(1, false, 1200, step);
        est.on_ack(t + step * 11, t, 1200, 1, false);
        est.end_acks(1, false, 0, step);
        assert_eq!(
            est.get_estimate(),
            BandwidthEstimation::bw_from_delta(2400, step * 11).unwrap()
        );
    }

    #[test]
    fn split_acks_for_one_send_batch_contribute_to_its_rate() {
        let t = Instant::now();
        let rtt = Duration::from_millis(100);
        let mut est = BandwidthEstimation::default();
        est.on_sent(t, 12000);
        est.on_ack(t + rtt, t, 2400, 1, false);
        est.end_acks(1, false, 9600, rtt);
        let later = t + rtt + Duration::from_millis(2);
        est.on_ack(later, t, 9600, 1, false);
        est.end_acks(1, false, 0, rtt);
        assert_eq!(
            est.get_estimate(),
            BandwidthEstimation::bw_from_delta(12000, later - t).unwrap()
        );
    }

    #[test]
    fn more_sends_in_flight_than_records_still_sample() {
        // One packet every 25 us over a 200 ms RTT keeps 8000 send instants in flight,
        // twice MAX_SEND_RECORDS.
        let rate = 48_000_000;
        let est = estimate_after(
            rate,
            1,
            Duration::from_micros(25),
            Duration::from_millis(200),
        );
        assert!(
            est >= rate * 9 / 10 && est <= rate * 11 / 10,
            "estimate {est} for a {rate} B/s path"
        );
    }

    #[test]
    fn bursty_sends_and_compressed_acks_estimate_the_paced_rate() {
        let rate = 6_250_000; // 50 Mbit/s
        let est = estimate_after(
            rate,
            10,
            Duration::from_millis(2),
            Duration::from_millis(180),
        );
        assert!(
            est >= rate * 9 / 10 && est <= rate * 11 / 10,
            "estimate {est} for rate {rate}"
        );
    }

    #[test]
    fn samples_shorter_than_min_rtt_are_discarded() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        est.on_sent(start, 1200);
        // Acked 1 ms later with a 100 ms min RTT: compressed, not a path rate.
        est.on_ack(start + Duration::from_millis(1), start, 1200, 0, false);
        est.end_acks(0, false, 0, Duration::from_millis(100));
        assert_eq!(est.get_estimate(), 0);
    }

    #[test]
    fn app_limited_samples_only_raise_the_estimate() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        let rtt = Duration::from_millis(100);
        est.on_sent(start, 120_000);
        est.on_ack(start + rtt, start, 120_000, 0, false);
        // The sender then runs out of data: what it sends next is app-limited.
        est.end_acks(1, true, 0, rtt);
        let full = est.get_estimate();
        assert!(full > 0);

        let later = start + rtt * 2;
        est.on_sent(later, 1200);
        est.on_ack(later + rtt, later, 1200, 1, false);
        est.end_acks(2, false, 0, rtt);
        assert_eq!(est.get_estimate(), full);
    }

    #[test]
    fn app_limitation_ends_once_its_bytes_in_flight_are_delivered() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        let rtt = Duration::from_millis(100);
        est.on_sent(start, 12_000);
        est.on_ack(start + rtt, start, 12_000, 0, false);
        est.end_acks(1, true, 12_000, rtt);
        assert_ne!(est.app_limited_until, 0);
        // Delivering the 12 000 bytes that were in flight is not enough; the next byte is.
        est.on_ack(start + rtt * 2, start, 12_000, 1, false);
        assert_ne!(est.app_limited_until, 0);
        est.on_ack(start + rtt * 2, start, 1, 1, false);
        assert_eq!(est.app_limited_until, 0);
    }

    #[test]
    fn flow_control_limited_rounds_do_not_lower_the_estimate() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        let rtt = Duration::from_millis(100);
        // A full-rate round: 1 MB in one RTT.
        est.on_sent(start, 1_000_000);
        est.on_ack(start + rtt, start, 1_000_000, 0, false);
        est.end_acks(1, false, 0, rtt);
        let full = est.get_estimate();
        // Then each round the window allows only 100 kB before the sender blocks.
        let mut t = start + rtt;
        for round in 2..30 {
            est.on_sent(t, 100_000);
            est.end_acks(round, true, 100_000, rtt);
            t += rtt;
            est.on_ack(t, t - rtt, 100_000, round, false);
        }
        est.end_acks(30, false, 0, rtt);
        assert_eq!(est.get_estimate(), full);
    }

    #[test]
    fn send_records_stay_bounded_without_acks() {
        let mut est = BandwidthEstimation::default();
        let start = Instant::now();
        for i in 0..(MAX_SEND_RECORDS as u32 * 2) {
            est.on_sent(start + Duration::from_micros(i as u64), 1200);
        }
        assert_eq!(est.sends.len(), MAX_SEND_RECORDS);
    }
}

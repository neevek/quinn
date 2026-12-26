use std::any::Any;
use std::fmt::Debug;
use std::sync::Arc;

use rand::{Rng, SeedableRng};

use crate::congestion::ControllerMetrics;
use crate::congestion::bbr::baseline_loss::BaselineLoss;
use crate::congestion::bbr::bw_estimation::BandwidthEstimation;
use crate::congestion::bbr::min_max::MinMax;
use crate::congestion::bbr::policer::{AckSummary, Policer, PolicerEvent};
use crate::connection::RttEstimator;
use crate::{Duration, Instant};

use super::{BASE_DATAGRAM_SIZE, Controller, ControllerFactory};

mod baseline_loss;
mod bw_estimation;
mod min_max;
mod policer;

/// Experimental! Use at your own risk.
///
/// Aims for reduced buffer bloat and improved performance over high bandwidth-delay product networks.
/// Based on google's quiche implementation <https://source.chromium.org/chromium/chromium/src/+/master:net/third_party/quiche/src/quic/core/congestion_control/bbr_sender.cc>
/// of BBR <https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control>.
/// More discussion and links at <https://groups.google.com/g/bbr-dev>.
#[derive(Debug, Clone)]
pub struct Bbr {
    config: Arc<BbrConfig>,
    current_mtu: u64,
    max_bandwidth: BandwidthEstimation,
    acked_bytes: u64,
    mode: Mode,
    loss_state: LossState,
    recovery_state: RecoveryState,
    recovery_window: u64,
    is_at_full_bandwidth: bool,
    pacing_gain: f32,
    high_gain: f32,
    drain_gain: f32,
    cwnd_gain: f32,
    high_cwnd_gain: f32,
    last_cycle_start: Option<Instant>,
    current_cycle_offset: u8,
    init_cwnd: u64,
    min_cwnd: u64,
    prev_in_flight_count: u64,
    exit_probe_rtt_at: Option<Instant>,
    probe_rtt_last_started_at: Option<Instant>,
    min_rtt: Duration,
    exiting_quiescence: bool,
    pacing_rate: u64,
    max_acked_packet_number: u64,
    max_sent_packet_number: u64,
    end_recovery_at_packet_number: u64,
    cwnd: u64,
    current_round_trip_end_packet_number: u64,
    round_count: u64,
    bw_at_last_round: u64,
    round_wo_bw_gain: u64,
    ack_aggregation: AckAggregationState,
    random_number_generator: rand::rngs::StdRng,
    baseline_loss: BaselineLoss,
    policer: Policer,
    total_lost: u64,
    round_started_at: Option<Instant>,
    round_acked: u64,
    round_lost: u64,
}

impl Bbr {
    #[cfg(all(test, feature = "interactive-streams"))]
    pub(crate) fn last_sent_for_test(&self) -> u64 {
        self.max_sent_packet_number
    }

    /// Construct a state using the given `config` and current time `now`
    pub fn new(config: Arc<BbrConfig>, current_mtu: u16) -> Self {
        let initial_window = config.initial_window;
        Self {
            config,
            current_mtu: current_mtu as u64,
            max_bandwidth: BandwidthEstimation::default(),
            acked_bytes: 0,
            mode: Mode::Startup,
            loss_state: Default::default(),
            recovery_state: RecoveryState::NotInRecovery,
            recovery_window: 0,
            is_at_full_bandwidth: false,
            pacing_gain: K_DEFAULT_HIGH_GAIN,
            high_gain: K_DEFAULT_HIGH_GAIN,
            drain_gain: 1.0 / K_DEFAULT_HIGH_GAIN,
            cwnd_gain: K_DEFAULT_HIGH_GAIN,
            high_cwnd_gain: K_DEFAULT_HIGH_GAIN,
            last_cycle_start: None,
            current_cycle_offset: 0,
            init_cwnd: initial_window,
            min_cwnd: calculate_min_window(current_mtu as u64),
            prev_in_flight_count: 0,
            exit_probe_rtt_at: None,
            probe_rtt_last_started_at: None,
            min_rtt: Default::default(),
            exiting_quiescence: false,
            pacing_rate: 0,
            max_acked_packet_number: 0,
            max_sent_packet_number: 0,
            end_recovery_at_packet_number: 0,
            cwnd: initial_window,
            current_round_trip_end_packet_number: 0,
            round_count: 0,
            bw_at_last_round: 0,
            round_wo_bw_gain: 0,
            ack_aggregation: AckAggregationState::default(),
            random_number_generator: rand::rngs::StdRng::from_os_rng(),
            baseline_loss: BaselineLoss::new(),
            policer: Policer::default(),
            total_lost: 0,
            round_started_at: None,
            round_acked: 0,
            round_lost: 0,
        }
    }

    fn enter_startup_mode(&mut self) {
        self.mode = Mode::Startup;
        self.pacing_gain = self.high_gain;
        self.cwnd_gain = self.high_cwnd_gain;
    }

    fn enter_probe_bandwidth_mode(&mut self, now: Instant) {
        self.mode = Mode::ProbeBw;
        self.cwnd_gain = K_DERIVED_HIGH_CWNDGAIN;
        self.last_cycle_start = Some(now);
        // Pick a random offset for the gain cycle out of {0, 2..7} range. 1 is
        // excluded because in that case increased gain and decreased gain would not
        // follow each other.
        let mut rand_index = self
            .random_number_generator
            .random_range(0..K_PACING_GAIN.len() as u8 - 1);
        if rand_index >= 1 {
            rand_index += 1;
        }
        self.current_cycle_offset = rand_index;
        self.pacing_gain = K_PACING_GAIN[rand_index as usize];
    }

    fn update_recovery_state(&mut self, is_round_start: bool) {
        // Exit recovery when there are no losses for a round.
        if self.loss_state.has_losses() {
            self.end_recovery_at_packet_number = self.max_sent_packet_number;
        }
        match self.recovery_state {
            // Enter conservation on the first loss.
            RecoveryState::NotInRecovery if self.loss_state.has_losses() => {
                self.recovery_state = RecoveryState::Conservation;
                // This will cause the |recovery_window| to be set to the
                // correct value in CalculateRecoveryWindow().
                self.recovery_window = 0;
                // Since the conservation phase is meant to be lasting for a whole
                // round, extend the current round as if it were started right now.
                self.current_round_trip_end_packet_number = self.max_sent_packet_number;
            }
            RecoveryState::Growth | RecoveryState::Conservation => {
                if self.recovery_state == RecoveryState::Conservation && is_round_start {
                    self.recovery_state = RecoveryState::Growth;
                }
                // Exit recovery if appropriate.
                if !self.loss_state.has_losses()
                    && self.max_acked_packet_number > self.end_recovery_at_packet_number
                {
                    self.recovery_state = RecoveryState::NotInRecovery;
                }
            }
            _ => {}
        }
    }

    fn update_gain_cycle_phase(&mut self, now: Instant, in_flight: u64) {
        // In most cases, the cycle is advanced after an RTT passes.
        let mut should_advance_gain_cycling = self
            .last_cycle_start
            .map(|last_cycle_start| now.duration_since(last_cycle_start) > self.min_rtt)
            .unwrap_or(false);
        // If the pacing gain is above 1.0, the connection is trying to probe the
        // bandwidth by increasing the number of bytes in flight to at least
        // pacing_gain * BDP.  Make sure that it actually reaches the target, as
        // long as there are no losses suggesting that the buffers are not able to
        // hold that much.
        if self.pacing_gain > 1.0
            && !self.loss_state.has_losses()
            && self.prev_in_flight_count < self.get_target_cwnd(self.pacing_gain)
        {
            should_advance_gain_cycling = false;
        }

        // If pacing gain is below 1.0, the connection is trying to drain the extra
        // queue which could have been incurred by probing prior to it.  If the
        // number of bytes in flight falls down to the estimated BDP value earlier,
        // conclude that the queue has been successfully drained and exit this cycle
        // early.
        if self.pacing_gain < 1.0 && in_flight <= self.get_target_cwnd(1.0) {
            should_advance_gain_cycling = true;
        }

        if should_advance_gain_cycling {
            self.current_cycle_offset = (self.current_cycle_offset + 1) % K_PACING_GAIN.len() as u8;
            self.last_cycle_start = Some(now);
            // The drain phase lasts one min RTT, as in Linux BBR, even while in flight stays
            // above the BDP. Holding it until in flight reached bw × min_rtt never ended on a
            // path whose RTT under load sits well above its minimum (Wi-Fi aggregation, ack
            // delay: 13 ms against 5 ms measured); with the pacer at the pacing rate, 65-81%
            // of ProbeBW ran at 0.75 and the estimate decayed. Stock pacing ignored the gain.
            self.pacing_gain = K_PACING_GAIN[self.current_cycle_offset as usize];
        }
    }

    fn maybe_exit_startup_or_drain(&mut self, now: Instant, in_flight: u64) {
        if self.mode == Mode::Startup && self.is_at_full_bandwidth {
            self.mode = Mode::Drain;
            self.pacing_gain = self.drain_gain;
            self.cwnd_gain = self.high_cwnd_gain;
        }
        if self.mode == Mode::Drain && in_flight <= self.get_target_cwnd(1.0) {
            self.enter_probe_bandwidth_mode(now);
        }
    }

    fn is_min_rtt_expired(&self, now: Instant, app_limited: bool) -> bool {
        !app_limited
            && self
                .probe_rtt_last_started_at
                .map(|last| now.saturating_duration_since(last) > Duration::from_secs(10))
                .unwrap_or(true)
    }

    fn maybe_enter_or_exit_probe_rtt(
        &mut self,
        now: Instant,
        is_round_start: bool,
        bytes_in_flight: u64,
        app_limited: bool,
    ) {
        let min_rtt_expired = self.is_min_rtt_expired(now, app_limited);
        if min_rtt_expired && !self.exiting_quiescence && self.mode != Mode::ProbeRtt {
            self.mode = Mode::ProbeRtt;
            self.pacing_gain = 1.0;
            // Do not decide on the time to exit ProbeRtt until the
            // |bytes_in_flight| is at the target small value.
            self.exit_probe_rtt_at = None;
            self.probe_rtt_last_started_at = Some(now);
        }

        if self.mode == Mode::ProbeRtt {
            if self.exit_probe_rtt_at.is_none() {
                // If the window has reached the appropriate size, schedule exiting
                // ProbeRtt.  The CWND during ProbeRtt is
                // kMinimumCongestionWindow, but we allow an extra packet since QUIC
                // checks CWND before sending a packet.
                if bytes_in_flight < self.get_probe_rtt_cwnd() + self.current_mtu {
                    const K_PROBE_RTT_TIME: Duration = Duration::from_millis(200);
                    self.exit_probe_rtt_at = Some(now + K_PROBE_RTT_TIME);
                }
            } else if is_round_start && now >= self.exit_probe_rtt_at.unwrap() {
                if !self.is_at_full_bandwidth {
                    self.enter_startup_mode();
                } else {
                    self.enter_probe_bandwidth_mode(now);
                }
            }
        }

        self.exiting_quiescence = false;
    }

    /// The bandwidth model: a detected policer's rate, else the max-filtered estimate.
    fn bw(&self) -> u64 {
        if self.policer.in_use() {
            self.policer.bw()
        } else {
            self.max_bandwidth.get_estimate()
        }
    }

    fn get_target_cwnd(&self, gain: f32) -> u64 {
        let bw = self.bw();
        let bdp = self.min_rtt.as_micros() as u64 * bw;
        let bdpf = bdp as f64;
        // Bytes in flight include those that persistent loss will drop.
        let cwnd = ((gain as f64 * bdpf * self.baseline_loss.compensation()) / 1_000_000f64) as u64;
        // BDP estimate will be zero if no bandwidth samples are available yet.
        if cwnd == 0 {
            return self.init_cwnd;
        }
        cwnd.max(self.min_cwnd)
    }

    fn get_probe_rtt_cwnd(&self) -> u64 {
        const K_MODERATE_PROBE_RTT_MULTIPLIER: f32 = 0.75;
        if PROBE_RTT_BASED_ON_BDP {
            return self.get_target_cwnd(K_MODERATE_PROBE_RTT_MULTIPLIER);
        }
        self.min_cwnd
    }

    fn calculate_pacing_rate(&mut self) {
        let bw = self.bw();
        // The first ACK is processed before recovery publishes its RTT. Keep
        // window-based pacing until the initial-window / RTT rate can be seeded.
        if bw == 0 || self.min_rtt.is_zero() {
            return;
        }
        // Probing above a policer's rate only feeds its drops.
        let pacing_gain = if self.policer.in_use() && self.mode == Mode::ProbeBw {
            1.0
        } else {
            self.pacing_gain
        };
        // Send enough that, after persistent loss, delivery matches the model.
        let target_rate =
            (bw as f64 * pacing_gain as f64 * self.baseline_loss.compensation()) as u64;
        if self.is_at_full_bandwidth {
            self.pacing_rate = target_rate;
            return;
        }

        // Pace at the rate of initial_window / RTT as soon as RTT measurements are
        // available.
        if self.pacing_rate == 0 && self.min_rtt.as_nanos() != 0 {
            self.pacing_rate =
                BandwidthEstimation::bw_from_delta(self.init_cwnd, self.min_rtt).unwrap();
            return;
        }

        // Do not decrease the pacing rate during startup.
        if self.pacing_rate < target_rate {
            self.pacing_rate = target_rate;
        }
    }

    fn calculate_cwnd(&mut self, bytes_acked: u64, excess_acked: u64) {
        if self.mode == Mode::ProbeRtt {
            return;
        }
        let mut target_window = self.get_target_cwnd(self.cwnd_gain);
        if self.is_at_full_bandwidth {
            // Add the max recently measured ack aggregation to CWND.
            target_window += self.ack_aggregation.max_ack_height.get();
        } else {
            // Add the most recent excess acked.  Because CWND never decreases in
            // STARTUP, this will automatically create a very localized max filter.
            target_window += excess_acked;
        }
        // Instead of immediately setting the target CWND as the new one, BBR grows
        // the CWND towards |target_window| by only increasing it |bytes_acked| at a
        // time.
        if self.is_at_full_bandwidth {
            self.cwnd = target_window.min(self.cwnd + bytes_acked);
        } else if (self.cwnd_gain < target_window as f32) || (self.acked_bytes < self.init_cwnd) {
            // If the connection is not yet out of startup phase, do not decrease
            // the window.
            self.cwnd += bytes_acked;
        }

        // Enforce the limits on the congestion window.
        if self.cwnd < self.min_cwnd {
            self.cwnd = self.min_cwnd;
        }
    }

    fn calculate_recovery_window(&mut self, bytes_acked: u64, bytes_lost: u64, in_flight: u64) {
        if !self.recovery_state.in_recovery() {
            return;
        }
        // Set up the initial recovery window.
        if self.recovery_window == 0 {
            self.recovery_window = self.min_cwnd.max(in_flight + bytes_acked);
            return;
        }

        // Remove losses from the recovery window, while accounting for a potential
        // integer underflow.
        if self.recovery_window >= bytes_lost {
            self.recovery_window -= bytes_lost;
        } else {
            // k_max_segment_size = current_mtu
            self.recovery_window = self.current_mtu;
        }
        // In CONSERVATION mode, just subtracting losses is sufficient.  In GROWTH,
        // release additional |bytes_acked| to achieve a slow-start-like behavior.
        if self.recovery_state == RecoveryState::Growth {
            self.recovery_window += bytes_acked;
        }

        // Sanity checks.  Ensure that we always allow to send at least an MSS or
        // |bytes_acked| in response, whichever is larger.
        self.recovery_window = self
            .recovery_window
            .max(in_flight + bytes_acked)
            .max(self.min_cwnd);
    }

    /// Ends STARTUP when the round just finished lost [`STARTUP_EXCESS_LOSS_PPM`] or more
    /// beyond the persistent baseline, and resets the estimate to what that round
    /// delivered. A token-bucket policer passes a line-rate burst that STARTUP takes for
    /// the path's rate; one measured uplink then lost 59-79% of a 2.9x pace for two
    /// seconds, and the long drain that followed aged the real rate out of the max filter.
    fn maybe_exit_startup_on_loss(&mut self, now: Instant) {
        if self.is_at_full_bandwidth || self.mode != Mode::Startup {
            return;
        }
        let total = self.round_acked + self.round_lost;
        if total < STARTUP_LOSS_MIN_PACKETS * self.current_mtu {
            return;
        }
        let loss_ppm = (u128::from(self.round_lost) * 1_000_000 / u128::from(total)) as u32;
        if loss_ppm < self.baseline_loss.ppm() + STARTUP_EXCESS_LOSS_PPM {
            return;
        }
        let Some(started) = self.round_started_at else {
            return;
        };
        let Some(delivered_rate) = BandwidthEstimation::bw_from_delta(
            self.round_acked,
            now.saturating_duration_since(started),
        ) else {
            return;
        };
        self.is_at_full_bandwidth = true;
        self.max_bandwidth
            .reset_estimate(self.round_count, delivered_rate);
    }

    /// <https://datatracker.ietf.org/doc/html/draft-cardwell-iccrg-bbr-congestion-control#section-4.3.2.2>
    fn check_if_full_bw_reached(&mut self, app_limited: bool) {
        if app_limited {
            return;
        }
        let target = (self.bw_at_last_round as f64 * K_STARTUP_GROWTH_TARGET as f64) as u64;
        let bw = self.max_bandwidth.get_estimate();
        if bw >= target {
            self.bw_at_last_round = bw;
            self.round_wo_bw_gain = 0;
            self.ack_aggregation.max_ack_height.reset();
            return;
        }

        self.round_wo_bw_gain += 1;
        // Only a bandwidth plateau ends STARTUP, as in Linux BBR. Leaving on the first
        // loss recovery ended it within a round or two on a path with persistent random
        // loss, at a small fraction of the path's rate.
        if self.round_wo_bw_gain >= K_ROUND_TRIPS_WITHOUT_GROWTH_BEFORE_EXITING_STARTUP as u64 {
            self.is_at_full_bandwidth = true;
        }
    }
}

impl Controller for Bbr {
    fn on_sent(&mut self, now: Instant, bytes: u64, last_packet_number: u64) {
        self.max_sent_packet_number = last_packet_number;
        self.max_bandwidth.on_sent(now, bytes);
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        app_limited: bool,
        rtt: &RttEstimator,
    ) {
        self.max_bandwidth
            .on_ack(now, sent, bytes, self.round_count, app_limited);
        self.acked_bytes += bytes;
        if self.min_rtt.is_zero() {
            // The first sample starts the ProbeRTT clock: with no sample yet the filter
            // counts as expired, and ProbeRTT would otherwise fire on the first
            // non-app-limited ack and hold min_rtt at zero for a full interval.
            self.probe_rtt_last_started_at.get_or_insert(now);
            if rtt.has_sample() {
                self.min_rtt = rtt.min();
            }
        } else if self.is_min_rtt_expired(now, app_limited) || self.min_rtt > rtt.min() {
            self.min_rtt = rtt.min();
        }
    }

    fn on_oldest_outstanding(&mut self, sent: Option<Instant>) {
        self.max_bandwidth.retire_sends(sent);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        let bytes_acked = self.max_bandwidth.bytes_acked_this_window();
        let excess_acked = self.ack_aggregation.update_ack_aggregation_bytes(
            bytes_acked,
            now,
            self.round_count,
            self.max_bandwidth.get_estimate(),
        );
        self.max_bandwidth
            .end_acks(self.round_count, app_limited, in_flight, self.min_rtt);
        if let Some(largest_acked_packet) = largest_packet_num_acked {
            self.max_acked_packet_number = largest_acked_packet;
        }

        let mut is_round_start = false;
        if bytes_acked > 0 {
            is_round_start =
                self.max_acked_packet_number > self.current_round_trip_end_packet_number;
            if is_round_start {
                self.current_round_trip_end_packet_number = self.max_sent_packet_number;
                self.round_count += 1;
                self.maybe_exit_startup_on_loss(now);
                self.baseline_loss.on_round_start(self.current_mtu);
                self.round_started_at = Some(now);
                self.round_acked = 0;
                self.round_lost = 0;
            }
        }

        self.update_recovery_state(is_round_start);

        self.total_lost += self.loss_state.lost_bytes;
        self.round_acked += bytes_acked;
        self.round_lost += self.loss_state.lost_bytes;
        let policer_event = self.policer.on_acks(&AckSummary {
            now,
            round_start: is_round_start,
            losses: self.loss_state.has_losses(),
            app_limited: app_limited || self.max_bandwidth.last_sample_app_limited(),
            probe_bw: self.mode == Mode::ProbeBw,
            delivered: self.max_bandwidth.delivered(),
            lost: self.total_lost,
            baseline_ppm: self.baseline_loss.ppm(),
        });
        match policer_event {
            PolicerEvent::Detected => self.is_at_full_bandwidth = true,
            PolicerEvent::Expired if self.mode == Mode::ProbeBw => {
                self.enter_probe_bandwidth_mode(now)
            }
            PolicerEvent::Expired | PolicerEvent::None => {}
        }

        if self.mode == Mode::ProbeBw {
            self.update_gain_cycle_phase(now, in_flight);
        }

        if is_round_start && !self.is_at_full_bandwidth {
            // As in Linux BBR, an app-limited sample cannot show a plateau: STARTUP could
            // otherwise end in the first rounds after the handshake, whose samples are
            // app-limited and cannot raise the estimate.
            self.check_if_full_bw_reached(
                app_limited || self.max_bandwidth.last_sample_app_limited(),
            );
        }

        self.maybe_exit_startup_or_drain(now, in_flight);

        self.maybe_enter_or_exit_probe_rtt(now, is_round_start, in_flight, app_limited);

        // After the model is updated, recalculate the pacing rate and congestion window.
        self.calculate_pacing_rate();
        self.calculate_cwnd(bytes_acked, excess_acked);
        self.calculate_recovery_window(bytes_acked, self.loss_state.lost_bytes, in_flight);

        self.prev_in_flight_count = in_flight;
        self.baseline_loss
            .on_acks(bytes_acked, self.loss_state.lost_bytes);
        self.loss_state.reset();
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        self.loss_state.lost_bytes += lost_bytes;
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.current_mtu = new_mtu as u64;
        self.min_cwnd = calculate_min_window(self.current_mtu);
        self.init_cwnd = self.config.initial_window.max(self.min_cwnd);
        self.cwnd = self.cwnd.max(self.min_cwnd);
    }

    fn window(&self) -> u64 {
        if self.mode == Mode::ProbeRtt {
            return self.get_probe_rtt_cwnd();
        } else if self.recovery_state.in_recovery() && self.mode != Mode::Startup {
            return self.cwnd.min(self.recovery_window);
        }
        self.cwnd
    }

    fn pacing_rate(&self) -> Option<u64> {
        (self.pacing_rate > 0).then_some(self.pacing_rate)
    }

    fn metrics(&self) -> ControllerMetrics {
        ControllerMetrics {
            congestion_window: self.window(),
            ssthresh: None,
            pacing_rate: Some(self.pacing_rate * 8),
        }
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.config.initial_window
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// Configuration for the [`Bbr`] congestion controller
#[derive(Debug, Clone)]
pub struct BbrConfig {
    initial_window: u64,
}

impl BbrConfig {
    /// Default limit on the amount of outstanding data in bytes.
    ///
    /// Recommended value: `min(10 * max_datagram_size, max(2 * max_datagram_size, 14720))`
    pub fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for BbrConfig {
    fn default() -> Self {
        Self {
            initial_window: K_MAX_INITIAL_CONGESTION_WINDOW * BASE_DATAGRAM_SIZE,
        }
    }
}

impl ControllerFactory for BbrConfig {
    fn build(self: Arc<Self>, _now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Bbr::new(self, current_mtu))
    }
}

#[derive(Debug, Default, Copy, Clone)]
struct AckAggregationState {
    max_ack_height: MinMax,
    aggregation_epoch_start_time: Option<Instant>,
    aggregation_epoch_bytes: u64,
}

impl AckAggregationState {
    fn update_ack_aggregation_bytes(
        &mut self,
        newly_acked_bytes: u64,
        now: Instant,
        round: u64,
        max_bandwidth: u64,
    ) -> u64 {
        // Compute how many bytes are expected to be delivered, assuming max
        // bandwidth is correct.
        let expected_bytes_acked = max_bandwidth
            * now
                .saturating_duration_since(self.aggregation_epoch_start_time.unwrap_or(now))
                .as_micros() as u64
            / 1_000_000;

        // Reset the current aggregation epoch as soon as the ack arrival rate is
        // less than or equal to the max bandwidth.
        if self.aggregation_epoch_bytes <= expected_bytes_acked {
            // Reset to start measuring a new aggregation epoch.
            self.aggregation_epoch_bytes = newly_acked_bytes;
            self.aggregation_epoch_start_time = Some(now);
            return 0;
        }

        // Compute how many extra bytes were delivered vs max bandwidth.
        // Include the bytes most recently acknowledged to account for stretch acks.
        self.aggregation_epoch_bytes += newly_acked_bytes;
        let diff = self.aggregation_epoch_bytes - expected_bytes_acked;
        self.max_ack_height.update_max(round, diff);
        diff
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum Mode {
    // Startup phase of the connection.
    Startup,
    // After achieving the highest possible bandwidth during the startup, lower
    // the pacing rate in order to drain the queue.
    Drain,
    // Cruising mode.
    ProbeBw,
    // Temporarily slow down sending in order to empty the buffer and measure
    // the real minimum RTT.
    ProbeRtt,
}

// Indicates how the congestion control limits the amount of bytes in flight.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum RecoveryState {
    // Do not limit.
    NotInRecovery,
    // Allow an extra outstanding byte for each byte acknowledged.
    Conservation,
    // Allow two extra outstanding bytes for each byte acknowledged (slow
    // start).
    Growth,
}

impl RecoveryState {
    pub(super) fn in_recovery(&self) -> bool {
        !matches!(self, Self::NotInRecovery)
    }
}

#[derive(Debug, Clone, Default)]
struct LossState {
    lost_bytes: u64,
}

impl LossState {
    pub(super) fn reset(&mut self) {
        self.lost_bytes = 0;
    }

    pub(super) fn has_losses(&self) -> bool {
        self.lost_bytes != 0
    }
}

fn calculate_min_window(current_mtu: u64) -> u64 {
    4 * current_mtu
}

// The gain used for the STARTUP, equal to 2/ln(2).
const K_DEFAULT_HIGH_GAIN: f32 = 2.885;
// The newly derived CWND gain for STARTUP, 2.
const K_DERIVED_HIGH_CWNDGAIN: f32 = 2.0;
// The cycle of gains used during the ProbeBw stage.
const K_PACING_GAIN: [f32; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

const K_STARTUP_GROWTH_TARGET: f32 = 1.25;
const K_ROUND_TRIPS_WITHOUT_GROWTH_BEFORE_EXITING_STARTUP: u8 = 3;

// Do not allow initial congestion window to be greater than 200 packets.
const K_MAX_INITIAL_CONGESTION_WINDOW: u64 = 200;

const PROBE_RTT_BASED_ON_BDP: bool = true;

/// Loss in one STARTUP round, beyond the persistent baseline, that ends STARTUP. Far above
/// random loss (a measured lossy downlink stayed under 20% even at 2.9x its rate) and far
/// below a policer's drops once its bucket is spent (59-79%).
const STARTUP_EXCESS_LOSS_PPM: u32 = 300_000;
/// Packets a round must carry for its loss to end STARTUP.
const STARTUP_LOSS_MIN_PACKETS: u64 = 64;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_rtt_above_initial_guess_sets_bdp_without_waiting_for_probe_rtt() {
        let start = Instant::now();
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        let mut rtt = RttEstimator::new(Duration::from_millis(250));
        let sample = Duration::from_millis(450);
        for i in 0..2 {
            let sent = start + sample * i;
            bbr.on_sent(sent, 1200, i.into());
            bbr.on_ack(sent + sample, sent, 1200, true, &rtt);
            bbr.on_end_acks(sent + sample, 0, true, Some(i.into()));
            rtt.update(Duration::ZERO, sample);
        }
        assert_eq!(bbr.min_rtt, sample);
        assert_ne!(bbr.mode, Mode::ProbeRtt);
    }

    #[test]
    fn first_rtt_sample_sets_min_rtt_even_when_app_limited() {
        // The connection calls on_ack and on_end_acks before it updates the RTT
        // estimator, so the first batch sees only the initial RTT.
        let start = Instant::now();
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        let mut rtt = RttEstimator::new(Duration::from_millis(250));
        bbr.on_sent(start, 1200, 0);
        let acked_at = start + Duration::from_millis(160);
        bbr.on_ack(acked_at, start, 1200, true, &rtt);
        bbr.on_end_acks(acked_at, 0, true, Some(0));
        rtt.update(Duration::ZERO, Duration::from_millis(160));
        assert_eq!(bbr.min_rtt, Duration::ZERO);
        assert_eq!(
            bbr.pacing_rate(),
            None,
            "wait for a measured RTT before pacing"
        );

        bbr.on_sent(acked_at, 1200, 1);
        let next = acked_at + Duration::from_millis(160);
        bbr.on_ack(next, acked_at, 1200, false, &rtt);
        bbr.on_end_acks(next, 0, false, Some(1));
        assert_ne!(
            bbr.mode,
            Mode::ProbeRtt,
            "ProbeRTT must wait a full interval"
        );
        assert_eq!(bbr.min_rtt, Duration::from_millis(160));
        assert_eq!(
            bbr.pacing_rate(),
            BandwidthEstimation::bw_from_delta(bbr.init_cwnd, bbr.min_rtt),
            "the first measured pacing rate uses the initial congestion window"
        );
    }

    const MBIT: u64 = 125_000;

    fn in_startup(estimate: u64) -> Bbr {
        let mut bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        bbr.min_rtt = Duration::from_millis(160);
        bbr.max_bandwidth.reset_estimate(0, estimate);
        bbr
    }

    /// Closes a 160 ms STARTUP round of `packets` 1200-byte packets, `lost` of them lost.
    fn startup_round(bbr: &mut Bbr, packets: u64, lost: u64) {
        let start = Instant::now();
        bbr.round_started_at = Some(start);
        bbr.round_acked = (packets - lost) * 1200;
        bbr.round_lost = lost * 1200;
        bbr.maybe_exit_startup_on_loss(start + Duration::from_millis(160));
    }

    #[test]
    fn startup_ends_on_heavy_loss_at_the_rate_the_round_delivered() {
        let mut bbr = in_startup(230 * MBIT);
        // 1000 packets, 70% lost: 300 delivered in 160 ms is 18 Mbit/s.
        startup_round(&mut bbr, 1000, 700);
        assert!(bbr.is_at_full_bandwidth);
        assert_eq!(bbr.max_bandwidth.get_estimate(), 300 * 1200 * 1000 / 160);
    }

    #[test]
    fn startup_continues_through_moderate_or_sparse_loss() {
        let mut bbr = in_startup(100 * MBIT);
        // 25% loss is under the 30-point excess.
        startup_round(&mut bbr, 1000, 250);
        assert!(!bbr.is_at_full_bandwidth);
        // A round under 64 packets does not count, however lossy.
        startup_round(&mut bbr, 40, 35);
        assert!(!bbr.is_at_full_bandwidth);
        assert_eq!(bbr.max_bandwidth.get_estimate(), 100 * MBIT);
    }

    #[test]
    fn a_detected_policer_sets_the_model_and_cruises_at_gain_one() {
        let mut bbr = in_startup(230 * MBIT);
        bbr.is_at_full_bandwidth = true;
        bbr.mode = Mode::ProbeBw;
        bbr.pacing_gain = 1.25;
        bbr.policer = Policer::detected(55 * MBIT);
        bbr.calculate_pacing_rate();
        assert_eq!(bbr.pacing_rate, 55 * MBIT);
        let bdp = 55 * MBIT * 160 / 1000;
        assert_eq!(bbr.get_target_cwnd(2.0), 2 * bdp);
    }

    #[test]
    fn the_drain_phase_ends_after_one_min_rtt_with_in_flight_above_the_bdp() {
        let start = Instant::now();
        let mut bbr = in_startup(5_000_000);
        bbr.min_rtt = Duration::from_millis(5);
        bbr.is_at_full_bandwidth = true;
        bbr.enter_probe_bandwidth_mode(start);
        bbr.current_cycle_offset = 1;
        bbr.pacing_gain = K_PACING_GAIN[1];
        let in_flight = 2 * bbr.get_target_cwnd(1.0);
        bbr.update_gain_cycle_phase(start + Duration::from_millis(6), in_flight);
        assert_eq!(bbr.pacing_gain, 1.0);
    }

    #[test]
    fn no_pacing_rate_before_the_first_sample() {
        let bbr = Bbr::new(Arc::new(BbrConfig::default()), 1200);
        assert_eq!(bbr.pacing_rate(), None);
    }
}

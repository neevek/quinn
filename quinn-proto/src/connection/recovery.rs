//! Optional 1-RTT stream recovery for delayed paths. All extra frames go through
//! normal packet construction, pacing, loss accounting and congestion control.
use std::collections::VecDeque;

use rustc_hash::FxHashMap;

use super::{Connection, PacketSpace, SentPacket, Timer};
use crate::{AckFrequencyConfig, Dir, Duration, Instant, StreamId, frame::StreamMeta};

const LONG_RTT: Duration = Duration::from_millis(60);
const PROBE_DELAY: Duration = Duration::from_millis(8);
const SPACING: u64 = 16;
const HISTORY: usize = 4096;
const MAX_PAIRS: usize = 256;

#[derive(Default)]
pub(super) struct Recovery {
    // Hints only. Losses at a merged or split offset may miss an opportunity.
    losses: FxHashMap<(StreamId, u64), bool>,
    waiting: VecDeque<(u64, usize)>,
    pairs: Pairs,
    lossy_until: Option<Instant>,
    quiet: Option<(u64, bool)>,
    probe: Option<u64>,
    sample: Option<Sample>,
    pub(super) ack_config: Option<AckFrequencyConfig>,
    batched: bool,
}

struct Sample {
    start: Instant,
    first: u64,
    largest: u64,
    received: u64,
    acks: u64,
}

// Both packets remain in flight. The first ACK releases stream credit and
// cancels its partner's STREAM metadata. On loss the surviving packet owns
// reliability. Other frames, including FINs on other streams, are unaffected.
#[derive(Default)]
struct Pairs(FxHashMap<u64, (u64, usize)>);

impl Pairs {
    fn link(&mut self, original: u64, index: usize, spare: u64) {
        self.0.insert(original, (spare, index));
        self.0.insert(spare, (original, 0));
    }

    fn resolve(&mut self, pn: u64, packet: &mut SentPacket, space: &mut PacketSpace, ack: bool) {
        let Some((other, index)) = self.0.remove(&pn) else {
            return;
        };
        let (_, other_index) = self.0.remove(&other).expect("paired STREAM");
        let partner = space
            .sent_packets
            .get_mut(&other)
            .expect("paired packet in flight");
        if ack {
            partner.stream_frames.remove(other_index);
        } else {
            packet.stream_frames.remove(index);
        }
    }
}

impl Recovery {
    pub(super) fn acknowledged(
        &mut self,
        pn: u64,
        packet: &mut SentPacket,
        space: &mut PacketSpace,
    ) {
        self.pairs.resolve(pn, packet, space, true);
        if !self.losses.is_empty() {
            for meta in &packet.stream_frames {
                self.losses.remove(&(meta.id, meta.offsets.start));
            }
        }
    }

    pub(super) fn lost(&mut self, pn: u64, packet: &mut SentPacket, space: &mut PacketSpace) {
        self.pairs.resolve(pn, packet, space, false);
    }

    // Return a new sample only when a full interval has elapsed. Count
    // reordering within the interval as delivery, not as missing ACKs.
    fn observe(&mut self, now: Instant, pn: u64, ack_only: bool) -> Option<Sample> {
        let sample = self.sample.get_or_insert(Sample {
            start: now,
            first: pn,
            largest: pn,
            received: 0,
            acks: 0,
        });
        if pn >= sample.first {
            sample.largest = sample.largest.max(pn);
            sample.received += 1;
            sample.acks += u64::from(ack_only);
        }
        if now.saturating_duration_since(sample.start) < Duration::from_millis(250) {
            return None;
        }
        self.sample.take()
    }

    fn set_batching(&mut self, enabled: bool, default_delay: Duration) -> bool {
        if self.batched == enabled {
            return false;
        }
        self.batched = enabled;
        self.ack_config = Some(AckFrequencyConfig {
            ack_eliciting_threshold: if enabled { 7u32 } else { 1 }.into(),
            reordering_threshold: if enabled { 2u32 } else { 1 }.into(),
            max_ack_delay: Some(if enabled {
                default_delay.min(Duration::from_millis(10))
            } else {
                default_delay
            }),
        });
        true
    }
}

impl Connection {
    // Paired packets can still be ACKed on the new path.
    pub(super) fn reset_feedback(&mut self) {
        self.timers.stop(Timer::QuietProbe);
        self.streams.early_credit = false;
        let pairs = std::mem::take(&mut self.recovery.pairs);
        let ack_config = self.recovery.ack_config.take();
        let batched = self.recovery.batched;
        self.recovery = Recovery {
            pairs,
            ack_config,
            batched,
            ..Recovery::default()
        };
        if self
            .recovery
            .set_batching(false, super::get_max_ack_delay(&self.peer_params))
        {
            self.spaces[super::SpaceId::Data].pending.ack_frequency = true;
        }
    }

    fn delayed(&self) -> bool {
        cfg!(feature = "interactive-streams")
            && self.state.is_established()
            && self.path.rtt.has_sample()
            && self.path.rtt.get() >= LONG_RTT
    }

    pub(super) fn feedback(&mut self, now: Instant, pn: u64, ack_only: bool) {
        if !cfg!(feature = "interactive-streams") {
            return;
        }
        let Some(window) = self.recovery.observe(now, pn, ack_only) else {
            return;
        };
        let span = window.largest - window.first + 1;
        let gaps = span.saturating_sub(window.received);
        let busy = self.delayed()
            && window.received >= 128
            && now.saturating_duration_since(window.start) <= Duration::from_secs(1);
        self.streams.early_credit =
            busy && gaps >= span.div_ceil(32) && window.acks * 2 < window.received;
        if self.config.ack_frequency_config.is_some()
            || !self.peer_supports_ack_frequency()
            || self
                .peer_params
                .min_ack_delay
                .is_some_and(|min| min.into_inner() > 25_000)
        {
            return;
        }
        // A large deficit in an ACK-dominated packet number space suggests
        // reverse-path saturation. Hold until the bulk flight subsides so a
        // successful change doesn't immediately undo itself.
        let pressure = busy && window.acks * 2 > window.received && gaps * 3 >= span;
        let hold =
            self.recovery.batched && self.delayed() && self.path.in_flight.bytes > 256 * 1024;
        if self.recovery.set_batching(
            pressure || hold,
            super::get_max_ack_delay(&self.peer_params),
        ) {
            self.spaces[super::SpaceId::Data].pending.ack_frequency = true;
        }
    }

    pub(super) fn note_losses(&mut self, now: Instant, packet: &SentPacket) {
        if !self.delayed() || packet.stream_frames.is_empty() {
            return;
        }
        self.recovery.lossy_until = Some(now + Duration::from_secs(5));
        // Restrict bulk redundancy to the receive-window range that showed
        // sustained head-of-line stalls in the mobile tunnel.
        for frame in &packet.stream_frames {
            if frame.id.dir() != Dir::Bi || frame.offsets.is_empty() {
                continue;
            }
            let limit = if frame.id.initiator() == self.side.side() {
                self.peer_params.initial_max_stream_data_bidi_remote
            } else {
                self.peer_params.initial_max_stream_data_bidi_local
            };
            if !(8 << 20..=16 << 20).contains(&limit.into_inner()) {
                continue;
            }
            let history = &mut self.recovery.losses;
            if history.len() >= HISTORY {
                history.clear();
            }
            history
                .entry((frame.id, frame.offsets.start))
                .and_modify(|again| *again = true)
                .or_insert(false);
        }
    }

    pub(super) fn quiet_probe(&mut self) {
        let Some((pn, copy)) = self.recovery.quiet.take() else {
            return;
        };
        if !self.delayed()
            || self.streams.can_send_stream_data()
            || !self.spaces[super::SpaceId::Data]
                .sent_packets
                .contains_key(&pn)
        {
            return;
        }
        self.ping();
        self.recovery.probe = copy.then_some(pn);
    }

    pub(super) fn watch_streams(&mut self, now: Instant, pn: u64, frames: &[StreamMeta]) {
        if !cfg!(feature = "interactive-streams") || frames.is_empty() {
            return;
        }
        self.timers.stop(Timer::QuietProbe);
        self.recovery.quiet = None;
        if !self.recovery.lossy_until.is_some_and(|end| now < end) || !self.delayed() {
            return;
        }
        let hints = &mut self.recovery;
        if hints.waiting.len() < SPACING as usize && !hints.losses.is_empty() {
            if let Some(i) = frames
                .iter()
                .position(|m| hints.losses.get(&(m.id, m.offsets.start)) == Some(&true))
            {
                hints.waiting.push_back((pn, i));
            }
        }
        if self.path.in_flight.bytes > 32 * 1024 || self.streams.can_send_stream_data() {
            return;
        }
        let last = frames.last().unwrap();
        if last.id.dir() != Dir::Bi || last.offsets.is_empty() || last.offsets.end > 8192 {
            return;
        }
        let copy = frames.len() == 1
            && last.id.initiator() == self.side.side()
            && last.offsets.start == 0
            && last.offsets.end <= 256;
        hints.quiet = Some((pn, copy));
        self.timers.set(Timer::QuietProbe, now + PROBE_DELAY);
    }
}

impl Recovery {
    pub(super) fn spare(
        &mut self,
        now: Instant,
        pn: u64,
        space: &PacketSpace,
        streams: &super::StreamsState,
        buf: &mut Vec<u8>,
        max: usize,
    ) -> Option<StreamMeta> {
        let job = if let Some(original) = self.probe.take() {
            (original, 0)
        } else {
            let &(original, _) = self.waiting.front()?;
            if pn < original + SPACING || !streams.can_send_stream_data() {
                return None;
            }
            self.waiting.pop_front().unwrap()
        };
        let (original, index) = job;
        if self.pairs.0.len() >= MAX_PAIRS * 2 || self.pairs.0.contains_key(&original) {
            return None;
        }
        let sent = space.sent_packets.get(&original)?;
        if now.saturating_duration_since(sent.time_sent) > Duration::from_secs(1) {
            return None;
        }
        let meta = sent.stream_frames.get(index)?;
        if !streams.write_copy(meta, buf, max) {
            return None;
        }
        self.pairs.link(original, index, pn);
        Some(meta.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Side, frame::StreamMeta};
    fn frame(i: u64) -> StreamMeta {
        StreamMeta {
            id: StreamId::new(Side::Client, Dir::Bi, i),
            offsets: 0..256,
            fin: true,
        }
    }
    fn packet(original: bool) -> SentPacket {
        let mut frames = crate::frame::StreamMetaVec::new();
        if original {
            frames.push(frame(0));
        }
        frames.push(frame(1));
        SentPacket {
            path_generation: 0,
            time_sent: Instant::now(),
            size: 1200,
            ack_eliciting: true,
            largest_acked: None,
            retransmits: Default::default(),
            stream_frames: frames,
        }
    }

    #[test]
    fn either_ack_retires_one_copy_and_both_losses_requeue_once() {
        for first in [1, 2] {
            for a in [true, false] {
                for b in [true, false] {
                    let mut pairs = Pairs::default();
                    let mut space = PacketSpace::new(Instant::now());
                    space.sent_packets.insert(1, packet(true));
                    space.sent_packets.insert(2, packet(false));
                    pairs.link(1, 1, 2);
                    let mut outcomes = vec![];
                    let mut unrelated = 0;
                    for (pn, ack) in [(first, a), (3 - first, b)] {
                        let mut pkt = space.sent_packets.remove(&pn).unwrap();
                        pairs.resolve(pn, &mut pkt, &mut space, ack);
                        assert_eq!(pkt.size, 1200);
                        for f in pkt.stream_frames {
                            if f.id == frame(1).id {
                                outcomes.push(ack);
                            } else {
                                unrelated += 1;
                            }
                        }
                    }
                    assert_eq!(outcomes, [a || b]);
                    assert_eq!(unrelated, 1);
                    assert!(pairs.0.is_empty());
                }
            }
        }
    }

    #[test]
    fn sample_counts_reordering_as_delivery_and_expires() {
        let mut r = Recovery::default();
        let now = Instant::now();
        for pn in [10, 12, 11] {
            assert!(r.observe(now, pn, true).is_none());
        }
        let s = r
            .observe(now + Duration::from_millis(251), 13, false)
            .unwrap();
        assert_eq!((s.largest - s.first + 1, s.received, s.acks), (4, 4, 3));
        assert!(r.sample.is_none());
    }
    #[test]
    fn batching_preserves_short_deadlines_and_restores_peer_parameters() {
        let mut r = Recovery::default();
        let d = Duration::from_millis(4);
        assert!(!r.set_batching(false, d));
        assert!(r.ack_config.is_none());
        assert!(r.set_batching(true, d));
        let cfg = r.ack_config.as_ref().unwrap();
        assert_eq!(cfg.max_ack_delay, Some(d));
        assert_eq!(cfg.ack_eliciting_threshold.into_inner(), 7);
        assert!(!r.set_batching(true, d));
        assert!(r.set_batching(false, d));
        let cfg = r.ack_config.unwrap();
        assert_eq!(cfg.ack_eliciting_threshold.into_inner(), 1);
        assert_eq!(cfg.reordering_threshold.into_inner(), 1);
    }
}

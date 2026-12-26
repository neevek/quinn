use std::{
    collections::{BTreeMap, VecDeque, hash_map},
    convert::TryFrom,
    mem,
};

use bytes::BufMut;
use rustc_hash::FxHashMap;
use tracing::{debug, trace};

use super::{
    PendingStreamsQueue, Recv, Retransmits, Send, SendState, ShouldTransmit, StreamEvent,
    StreamHalf, ThinRetransmits,
};
use crate::{
    Dir, MAX_STREAM_COUNT, Side, StreamId, TransportError, VarInt,
    coding::BufMutExt,
    connection::stats::FrameStats,
    frame::{self, FrameStruct, StreamMetaVec},
    transport_parameters::TransportParameters,
};

pub(super) fn credit_threshold(window: u64, early: bool) -> u64 {
    if early && (8 << 20..=16 << 20).contains(&window) {
        window / 64
    } else {
        window / 8
    }
}

/// Wrapper around `Recv` that facilitates reusing `Recv` instances
#[derive(Debug)]
pub(super) enum StreamRecv {
    /// A `Recv` that is ready to be opened
    Free(Box<Recv>),
    /// A `Recv` that has been opened
    Open(Box<Recv>),
}

impl StreamRecv {
    /// Returns a reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv(&self) -> Option<&Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns a mutable reference to the inner `Recv` if the stream is open
    pub(super) fn as_open_recv_mut(&mut self) -> Option<&mut Recv> {
        match self {
            Self::Open(r) => Some(r),
            _ => None,
        }
    }

    // Returns the inner `Recv`
    pub(super) fn into_inner(self) -> Box<Recv> {
        match self {
            Self::Free(r) | Self::Open(r) => r,
        }
    }

    // Reinitialize the stream so the inner `Recv` can be reused
    pub(super) fn free(self, initial_max_data: u64) -> Self {
        match self {
            Self::Free(_) => unreachable!("Self::Free on reinit()"),
            Self::Open(mut recv) => {
                recv.reinit(initial_max_data);
                Self::Free(recv)
            }
        }
    }
}

#[allow(unreachable_pub)] // fuzzing only
pub struct StreamsState {
    pub(crate) early_credit: bool,
    pub(super) side: Side,
    // Set of streams that are currently open, or could be immediately opened by the peer
    pub(super) send: FxHashMap<StreamId, Option<Box<Send>>>,
    pub(super) recv: FxHashMap<StreamId, Option<StreamRecv>>,
    pub(super) free_recv: Vec<StreamRecv>,
    pub(super) next: [u64; 2],
    /// Maximum number of locally-initiated streams that may be opened over the lifetime of the
    /// connection so far, per direction
    pub(super) max: [u64; 2],
    /// Maximum number of remotely-initiated streams that may be opened over the lifetime of the
    /// connection so far, per direction
    pub(super) max_remote: [u64; 2],
    /// Value of `max_remote` most recently transmitted to the peer in a `MAX_STREAMS` frame
    sent_max_remote: [u64; 2],
    /// Number of streams that we've given the peer permission to open and which aren't fully closed
    pub(super) allocated_remote_count: [u64; 2],
    /// Size of the desired stream flow control window. May be smaller than `allocated_remote_count`
    /// due to `set_max_concurrent` calls.
    max_concurrent_remote_count: [u64; 2],
    /// Whether `max_concurrent_remote_count` has ever changed
    flow_control_adjusted: bool,
    /// Lowest remotely-initiated stream index that haven't actually been opened by the peer
    pub(super) next_remote: [u64; 2],
    /// Whether the remote endpoint has opened any streams the application doesn't know about yet,
    /// per directionality
    opened: [bool; 2],
    // Next to report to the application, once opened
    pub(super) next_reported_remote: [u64; 2],
    /// Number of outbound streams
    ///
    /// This differs from `self.send.len()` in that it does not include streams that the peer is
    /// permitted to open but which have not yet been opened.
    pub(super) send_streams: usize,
    /// Streams with outgoing data queued, sorted by priority
    pub(super) pending: PendingStreamsQueue,

    events: VecDeque<StreamEvent>,
    /// Streams blocked on connection-level flow control or send window space, keyed by
    /// when each began waiting
    ///
    /// Streams are only added when a write fails, and are woken longest-waiting first.
    /// Every waiter is woken when credit frees and the first to run takes it, so a stream
    /// keeps its position until it writes: requeued in order of failure (or kept as a
    /// stack), a bulk writer that re-blocks on every write stayed ahead and took all
    /// freed credit, and streams behind it could wait indefinitely.
    pub(super) connection_blocked: BlockedStreams,
    pub(super) next_blocked_seq: u64,
    write_grant: Option<WriteGrant>,
    wake_without_grant: bool,
    /// Connection-level flow control budget dictated by the peer
    pub(super) max_data: u64,
    /// The initial receive window
    receive_window: u64,
    /// Limit on incoming data, which is transmitted through `MAX_DATA` frames
    local_max_data: u64,
    /// The last value of `MAX_DATA` which had been queued for transmission in
    /// an outgoing `MAX_DATA` frame
    sent_max_data: VarInt,
    /// Sum of current offsets of all send streams.
    pub(super) data_sent: u64,
    /// Sum of end offsets of all receive streams. Includes gaps, so it's an upper bound.
    data_recvd: u64,
    /// Total quantity of unacknowledged outgoing data
    pub(super) unacked_data: u64,
    /// Portion of unacked_data from the first STARTUP_BYTES of each stream.
    pub(super) startup_unacked: u64,
    /// Configured upper bound for `unacked_data`.
    ///
    /// Note this may be less than `unacked_data` if the user has set a new value.
    pub(super) send_window: u64,
    /// Configured upper bound for how much unacked data the peer can send us per stream
    pub(super) stream_receive_window: u64,

    // Pertinent state from the TransportParameters supplied by the peer
    initial_max_stream_data_uni: VarInt,
    initial_max_stream_data_bidi_local: VarInt,
    initial_max_stream_data_bidi_remote: VarInt,

    /// The shrink to be applied to local_max_data when receive_window is shrunk
    receive_window_shrink_debt: u64,
}

impl StreamsState {
    #[allow(unreachable_pub)] // fuzzing only
    pub fn new(
        side: Side,
        max_remote_uni: VarInt,
        max_remote_bi: VarInt,
        send_window: u64,
        receive_window: VarInt,
        stream_receive_window: VarInt,
    ) -> Self {
        let mut this = Self {
            early_credit: false,
            side,
            send: FxHashMap::default(),
            recv: FxHashMap::default(),
            free_recv: Vec::new(),
            next: [0, 0],
            max: [0, 0],
            max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            sent_max_remote: [max_remote_bi.into(), max_remote_uni.into()],
            allocated_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            max_concurrent_remote_count: [max_remote_bi.into(), max_remote_uni.into()],
            flow_control_adjusted: false,
            next_remote: [0, 0],
            opened: [false, false],
            next_reported_remote: [0, 0],
            send_streams: 0,
            pending: PendingStreamsQueue::new(),
            events: VecDeque::new(),
            connection_blocked: BlockedStreams::default(),
            next_blocked_seq: 0,
            write_grant: None,
            wake_without_grant: false,
            max_data: 0,
            receive_window: receive_window.into(),
            local_max_data: receive_window.into(),
            sent_max_data: receive_window,
            data_sent: 0,
            data_recvd: 0,
            unacked_data: 0,
            startup_unacked: 0,
            send_window,
            stream_receive_window: stream_receive_window.into(),
            initial_max_stream_data_uni: 0u32.into(),
            initial_max_stream_data_bidi_local: 0u32.into(),
            initial_max_stream_data_bidi_remote: 0u32.into(),
            receive_window_shrink_debt: 0,
        };

        for dir in Dir::iter() {
            for i in 0..this.max_remote[dir as usize] {
                this.insert(true, StreamId::new(!side, dir, i));
            }
        }

        this
    }

    pub(crate) fn set_params(&mut self, params: &TransportParameters) {
        self.initial_max_stream_data_uni = params.initial_max_stream_data_uni;
        self.initial_max_stream_data_bidi_local = params.initial_max_stream_data_bidi_local;
        self.initial_max_stream_data_bidi_remote = params.initial_max_stream_data_bidi_remote;
        self.max[Dir::Bi as usize] = params.initial_max_streams_bidi.into();
        self.max[Dir::Uni as usize] = params.initial_max_streams_uni.into();
        self.received_max_data(params.initial_max_data);
        for i in 0..self.max_remote[Dir::Bi as usize] {
            let id = StreamId::new(!self.side, Dir::Bi, i);
            if let Some(s) = self.send.get_mut(&id).and_then(|s| s.as_mut()) {
                s.max_data = params.initial_max_stream_data_bidi_local.into();
            }
        }
    }

    /// Ensure we have space for at least a full flow control window of remotely-initiated streams
    /// to be open, and notify the peer if the window has moved
    fn ensure_remote_streams(&mut self, dir: Dir) {
        let new_count = self.max_concurrent_remote_count[dir as usize]
            .saturating_sub(self.allocated_remote_count[dir as usize]);
        for i in 0..new_count {
            let id = StreamId::new(!self.side, dir, self.max_remote[dir as usize] + i);
            self.insert(true, id);
        }
        self.allocated_remote_count[dir as usize] += new_count;
        self.max_remote[dir as usize] += new_count;
    }

    pub(crate) fn zero_rtt_rejected(&mut self) {
        // Revert to initial state for outgoing streams
        for dir in Dir::iter() {
            for i in 0..self.next[dir as usize] {
                // We don't bother calling `stream_freed` here because we explicitly reset affected
                // counters below.
                let id = StreamId::new(self.side, dir, i);
                self.send.remove(&id).unwrap();
                if let Dir::Bi = dir {
                    self.recv.remove(&id).unwrap();
                }
            }
            self.next[dir as usize] = 0;

            // If 0-RTT was rejected, any flow control frames we sent were lost.
            if self.flow_control_adjusted {
                // Conservative approximation of whatever we sent in transport parameters
                self.sent_max_remote[dir as usize] = 0;
            }
        }

        self.pending.clear();
        self.send_streams = 0;
        self.data_sent = 0;
        self.max_data = 0;
        self.unacked_data = 0;
        self.startup_unacked = 0;
        self.next_blocked_seq = 0;
        self.write_grant = None;
        self.wake_without_grant = false;
        self.connection_blocked = BlockedStreams::default();
    }

    /// Process incoming stream frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    pub(crate) fn received(
        &mut self,
        frame: frame::Stream,
        payload_len: usize,
    ) -> Result<ShouldTransmit, TransportError> {
        let id = frame.id;
        self.validate_receive_id(id).map_err(|e| {
            debug!("received illegal STREAM frame");
            e
        })?;

        let rs = match self
            .recv
            .get_mut(&id)
            .map(get_or_insert_recv(self.stream_receive_window))
        {
            Some(rs) => rs,
            None => {
                trace!("dropping frame for closed stream");
                return Ok(ShouldTransmit(false));
            }
        };

        if !rs.is_receiving() {
            trace!("dropping frame for finished stream");
            return Ok(ShouldTransmit(false));
        }

        let (new_bytes, closed) =
            rs.ingest(frame, payload_len, self.data_recvd, self.local_max_data)?;
        self.data_recvd = self.data_recvd.saturating_add(new_bytes);

        if !rs.stopped {
            self.on_stream_frame(true, id);
            return Ok(ShouldTransmit(false));
        }

        // Stopped streams become closed instantly on FIN, so check whether we need to clean up
        if closed {
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        }

        // We don't buffer data on stopped streams, so issue flow control credit immediately
        Ok(self.add_read_credits(new_bytes))
    }

    /// Process incoming RESET_STREAM frame
    ///
    /// If successful, returns whether a `MAX_DATA` frame needs to be transmitted
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_reset(
        &mut self,
        frame: frame::ResetStream,
    ) -> Result<ShouldTransmit, TransportError> {
        let frame::ResetStream {
            id,
            error_code,
            final_offset,
        } = frame;
        self.validate_receive_id(id).map_err(|e| {
            debug!("received illegal RESET_STREAM frame");
            e
        })?;

        let rs = match self
            .recv
            .get_mut(&id)
            .map(get_or_insert_recv(self.stream_receive_window))
        {
            Some(stream) => stream,
            None => {
                trace!("received RESET_STREAM on closed stream");
                return Ok(ShouldTransmit(false));
            }
        };

        // State transition
        if !rs.reset(
            error_code,
            final_offset,
            self.data_recvd,
            self.local_max_data,
        )? {
            // Redundant reset
            return Ok(ShouldTransmit(false));
        }
        let bytes_read = rs.assembler.bytes_read();
        let stopped = rs.stopped;
        let end = rs.end;
        if stopped {
            // Stopped streams should be disposed immediately on reset
            let rs = self.recv.remove(&id).flatten().unwrap();
            self.stream_recv_freed(id, rs);
        }
        self.on_stream_frame(!stopped, id);

        // Update connection-level flow control
        Ok(if bytes_read != final_offset.into_inner() {
            // bytes_read is always <= end, so this won't underflow.
            self.data_recvd = self
                .data_recvd
                .saturating_add(u64::from(final_offset) - end);
            self.add_read_credits(u64::from(final_offset) - bytes_read)
        } else {
            ShouldTransmit(false)
        })
    }

    /// Process incoming `STOP_SENDING` frame
    #[allow(unreachable_pub)] // fuzzing only
    pub fn received_stop_sending(&mut self, id: StreamId, error_code: VarInt) {
        let max_send_data = self.max_send_data(id);
        let stream = match self
            .send
            .get_mut(&id)
            .map(get_or_insert_send(max_send_data))
        {
            Some(ss) => ss,
            None => return,
        };

        if stream.try_stop(error_code) {
            self.connection_blocked.remove(stream);
            self.clear_write_grant(id);
            self.events
                .push_back(StreamEvent::Stopped { id, error_code });
            self.on_stream_frame(false, id);
        }
    }

    pub(crate) fn reset_acked(&mut self, id: StreamId) {
        match self.send.entry(id) {
            hash_map::Entry::Vacant(_) => {}
            hash_map::Entry::Occupied(e) => {
                if let Some(SendState::ResetSent) = e.get().as_ref().map(|s| s.state) {
                    e.remove_entry();
                    self.stream_freed(id, StreamHalf::Send);
                }
            }
        }
    }

    /// Whether any stream data is queued, regardless of control frames
    pub(crate) fn can_send_stream_data(&self) -> bool {
        // Reset streams may linger in the pending stream list, but will never produce stream frames
        self.pending.iter().any(|stream| {
            self.send
                .get(&stream.id)
                .and_then(|s| s.as_ref())
                .is_some_and(|s| !s.is_reset())
        })
    }

    /// Whether MAX_STREAM_DATA frames could be sent for stream `id`
    pub(crate) fn can_send_flow_control(&self, id: StreamId) -> bool {
        self.recv
            .get(&id)
            .and_then(|s| s.as_ref())
            .and_then(|s| s.as_open_recv())
            .is_some_and(|s| s.can_send_flow_control())
    }

    pub(in crate::connection) fn write_control_frames(
        &mut self,
        buf: &mut Vec<u8>,
        pending: &mut Retransmits,
        retransmits: &mut ThinRetransmits,
        stats: &mut FrameStats,
        max_size: usize,
    ) {
        // RESET_STREAM
        while buf.len() + frame::ResetStream::SIZE_BOUND < max_size {
            let (id, error_code) = match pending.reset_stream.pop() {
                Some(x) => x,
                None => break,
            };
            let stream = match self.send.get_mut(&id).and_then(|s| s.as_mut()) {
                Some(x) => x,
                None => continue,
            };
            trace!(stream = %id, "RESET_STREAM");
            retransmits
                .get_or_create()
                .reset_stream
                .push((id, error_code));
            frame::ResetStream {
                id,
                error_code,
                final_offset: VarInt::try_from(stream.offset()).expect("impossibly large offset"),
            }
            .encode(buf);
            stats.reset_stream += 1;
        }

        // STOP_SENDING
        while buf.len() + frame::StopSending::SIZE_BOUND < max_size {
            let frame = match pending.stop_sending.pop() {
                Some(x) => x,
                None => break,
            };
            // We may need to transmit STOP_SENDING even for streams whose state we have discarded,
            // because we are able to discard local state for stopped streams immediately upon
            // receiving FIN, even if the peer still has arbitrarily large amounts of data to
            // (re)transmit due to loss or unconventional sending strategy. We could fine-tune this
            // a little by dropping the frame if we specifically know the stream's been reset by the
            // peer, but we discard that information as soon as the application consumes it, so it
            // can't be relied upon regardless.
            trace!(stream = %frame.id, "STOP_SENDING");
            frame.encode(buf);
            retransmits.get_or_create().stop_sending.push(frame);
            stats.stop_sending += 1;
        }

        // MAX_DATA
        if pending.max_data && buf.len() + 9 < max_size {
            pending.max_data = false;

            // `local_max_data` can grow bigger than `VarInt`.
            // For transmission inside QUIC frames we need to clamp it to the
            // maximum allowed `VarInt` size.
            let max = VarInt::try_from(self.local_max_data).unwrap_or(VarInt::MAX);

            trace!(value = max.into_inner(), "MAX_DATA");
            if max > self.sent_max_data {
                // Record that a `MAX_DATA` announcing a certain window was sent. This will
                // suppress enqueuing further `MAX_DATA` frames unless either the previous
                // transmission was not acknowledged or the window further increased.
                self.sent_max_data = max;
            }

            retransmits.get_or_create().max_data = true;
            buf.write(frame::FrameType::MAX_DATA);
            buf.write(max);
            stats.max_data += 1;
        }

        // MAX_STREAM_DATA
        while buf.len() + 17 < max_size {
            let id = match pending.max_stream_data.iter().next() {
                Some(x) => *x,
                None => break,
            };
            pending.max_stream_data.remove(&id);
            let rs = match self
                .recv
                .get_mut(&id)
                .and_then(|s| s.as_mut())
                .and_then(|s| s.as_open_recv_mut())
            {
                Some(x) => x,
                None => continue,
            };
            if !rs.can_send_flow_control() {
                continue;
            }
            retransmits.get_or_create().max_stream_data.insert(id);

            let (max, _) = rs.max_stream_data(self.stream_receive_window);
            rs.record_sent_max_stream_data(max);

            trace!(stream = %id, max = max, "MAX_STREAM_DATA");
            buf.write(frame::FrameType::MAX_STREAM_DATA);
            buf.write(id);
            buf.write_var(max);
            stats.max_stream_data += 1;
        }

        // MAX_STREAMS
        for dir in Dir::iter() {
            if !pending.max_stream_id[dir as usize] || buf.len() + 9 >= max_size {
                continue;
            }

            pending.max_stream_id[dir as usize] = false;
            retransmits.get_or_create().max_stream_id[dir as usize] = true;
            self.sent_max_remote[dir as usize] = self.max_remote[dir as usize];
            trace!(
                value = self.max_remote[dir as usize],
                "MAX_STREAMS ({:?})", dir
            );
            buf.write(match dir {
                Dir::Uni => frame::FrameType::MAX_STREAMS_UNI,
                Dir::Bi => frame::FrameType::MAX_STREAMS_BIDI,
            });
            buf.write_var(self.max_remote[dir as usize]);
            match dir {
                Dir::Uni => stats.max_streams_uni += 1,
                Dir::Bi => stats.max_streams_bidi += 1,
            }
        }
    }

    /// Send only an exact, still-outstanding frame. The normal loss path
    /// remains responsible for resegmentation after an MTU reduction.
    pub(crate) fn write_copy(
        &self,
        meta: &frame::StreamMeta,
        buf: &mut Vec<u8>,
        max: usize,
    ) -> bool {
        let Some(s) = self.send.get(&meta.id).and_then(|s| s.as_ref()) else {
            return false;
        };
        if s.is_reset() {
            return false;
        }
        let start = buf.len();
        let mut remaining = meta.offsets.clone();
        let len = (remaining.end - remaining.start) as usize;
        meta.encode(false, buf);
        if buf.len() + len != max {
            buf.truncate(start);
            meta.encode(true, buf);
            if buf.len() + len > max {
                buf.truncate(start);
                return false;
            }
        }
        while remaining.start < remaining.end {
            let data = s.pending.get(remaining.clone());
            if data.is_empty() {
                buf.truncate(start);
                return false;
            }
            remaining.start += data.len() as u64;
            buf.put_slice(data);
        }
        true
    }

    pub(crate) fn write_stream_frames(
        &mut self,
        buf: &mut Vec<u8>,
        max_buf_size: usize,
        fair: bool,
    ) -> StreamMetaVec {
        let mut stream_frames = StreamMetaVec::new();
        while buf.len() + frame::Stream::SIZE_BOUND < max_buf_size {
            if max_buf_size
                .checked_sub(buf.len() + frame::Stream::SIZE_BOUND)
                .is_none()
            {
                break;
            }

            // Pop the stream of the highest priority that currently has pending data
            // If the stream still has some pending data left after writing, it will be reinserted, otherwise not
            let Some((entry, prefix)) = self.pending.pop(fair) else {
                break;
            };

            let id = entry.id;

            let stream = match self.send.get_mut(&id).and_then(|s| s.as_mut()) {
                Some(s) => s,
                // Stream was reset with pending data and the reset was acknowledged
                None => continue,
            };

            // Reset streams aren't removed from the pending list and still exist while the peer
            // hasn't acknowledged the reset, but should not generate STREAM frames, so we need to
            // check for them explicitly.
            if stream.is_reset() {
                continue;
            }
            if prefix && !stream.pending.next_is_prefix() {
                self.pending.streams.push(entry);
                continue;
            }
            if fair {
                self.pending.prefix_frames = if prefix {
                    self.pending.prefix_frames.saturating_add(1)
                } else {
                    0
                };
            }

            // Now that we know the `StreamId`, we can better account for how many bytes
            // are required to encode it.
            let max_buf_size = max_buf_size - buf.len() - 1 - VarInt::size(id.into());
            let (offsets, encode_length) = stream.pending.poll_transmit(max_buf_size);
            let fin = offsets.end == stream.pending.offset()
                && matches!(stream.state, SendState::DataSent { .. });
            if fin {
                stream.fin_pending = false;
            }

            if stream.is_pending() {
                // If the stream still has pending data, reinsert it, possibly with an updated priority value
                // Fairness with other streams is achieved by implementing round-robin scheduling,
                // so that the other streams will have a chance to write data
                // before we touch this stream again.
                if fair {
                    self.pending.push_pending(id, stream);
                } else {
                    self.pending.reinsert_pending(id, stream.priority);
                }
            }

            let meta = frame::StreamMeta { id, offsets, fin };
            trace!(id = %meta.id, off = meta.offsets.start, len = meta.offsets.end - meta.offsets.start, fin = meta.fin, "STREAM");
            meta.encode(encode_length, buf);

            // The range might not be retrievable in a single `get` if it is
            // stored in noncontiguous fashion. Therefore this loop iterates
            // until the range is fully copied into the frame.
            let mut offsets = meta.offsets.clone();
            while offsets.start != offsets.end {
                let data = stream.pending.get(offsets.clone());
                offsets.start += data.len() as u64;
                buf.put_slice(data);
            }
            stream_frames.push(meta);
        }

        stream_frames
    }

    /// Notify the application that new streams were opened or a stream became readable.
    fn on_stream_frame(&mut self, notify_readable: bool, stream: StreamId) {
        if stream.initiator() == self.side {
            // Notifying about the opening of locally-initiated streams would be redundant.
            if notify_readable {
                self.events.push_back(StreamEvent::Readable { id: stream });
            }
            return;
        }
        let next = &mut self.next_remote[stream.dir() as usize];
        if stream.index() >= *next {
            *next = stream.index() + 1;
            self.opened[stream.dir() as usize] = true;
        } else if notify_readable {
            self.events.push_back(StreamEvent::Readable { id: stream });
        }
    }

    pub(crate) fn received_ack_of(&mut self, frame: frame::StreamMeta) {
        let mut entry = match self.send.entry(frame.id) {
            hash_map::Entry::Vacant(_) => return,
            hash_map::Entry::Occupied(e) => e,
        };

        let stream = match entry.get_mut().as_mut() {
            Some(s) => s,
            None => {
                // Because we only call this after sending data on this stream,
                // this closure should be unreachable. If we did somehow screw that up,
                // then we might hit an underflow below with unpredictable effects down
                // the line. Best to short-circuit.
                return;
            }
        };

        if stream.is_reset() {
            // We account for outstanding data on reset streams at time of reset
            return;
        }
        let id = frame.id;
        let acked = frame.offsets.end - frame.offsets.start;
        let requeue = stream.connection_blocked && (!stream.bulk_flight || stream.unacked == acked);
        if requeue {
            self.connection_blocked.unqueue(stream);
        }
        self.unacked_data -= acked;
        stream.unacked -= acked;
        if !stream.bulk_flight {
            self.startup_unacked -= acked;
        }
        if stream.unacked == 0 {
            stream.bulk_flight = false;
        }
        if requeue {
            queue_connection_blocked(
                &mut self.connection_blocked,
                &mut self.next_blocked_seq,
                stream,
                id,
            );
        }
        if !stream.ack(frame) {
            // The stream is unfinished or may still need retransmits
            return;
        }

        entry.remove_entry();
        self.stream_freed(id, StreamHalf::Send);
        self.events.push_back(StreamEvent::Finished { id });
    }

    pub(crate) fn retransmit(&mut self, frame: frame::StreamMeta) {
        let stream = match self.send.get_mut(&frame.id).and_then(|s| s.as_mut()) {
            // Loss of data on a closed stream is a noop
            None => return,
            Some(x) => x,
        };
        let was_pending = stream.is_pending();
        let was_prefix = cfg!(feature = "interactive-streams") && stream.pending.next_is_prefix();
        stream.fin_pending |= frame.fin;
        stream.pending.retransmit(frame.offsets);
        if !was_pending {
            self.pending.push_pending(frame.id, stream);
        } else if cfg!(feature = "interactive-streams")
            && !was_prefix
            && stream.pending.next_is_prefix()
        {
            self.pending.promote_prefix(frame.id);
        }
    }

    pub(crate) fn retransmit_all_for_0rtt(&mut self) {
        for dir in Dir::iter() {
            for index in 0..self.next[dir as usize] {
                let id = StreamId::new(Side::Client, dir, index);
                let stream = match self.send.get_mut(&id).and_then(|s| s.as_mut()) {
                    Some(stream) => stream,
                    None => continue,
                };
                if stream.pending.is_fully_acked() && !stream.fin_pending {
                    // Stream data can't be acked in 0-RTT, so we must not have sent anything on
                    // this stream
                    continue;
                }
                let was_pending = stream.is_pending();
                stream.pending.retransmit_all_for_0rtt();
                if !was_pending {
                    self.pending.push_pending(id, stream);
                } else if cfg!(feature = "interactive-streams") {
                    self.pending.promote_prefix(id);
                }
            }
        }
    }

    pub(crate) fn received_max_streams(
        &mut self,
        dir: Dir,
        count: u64,
    ) -> Result<(), TransportError> {
        if count > MAX_STREAM_COUNT {
            return Err(TransportError::FRAME_ENCODING_ERROR(
                "unrepresentable stream limit",
            ));
        }

        let current = &mut self.max[dir as usize];
        if count > *current {
            *current = count;
            self.events.push_back(StreamEvent::Available { dir });
        }

        Ok(())
    }

    /// Handle increase to connection-level flow control limit
    pub(crate) fn received_max_data(&mut self, n: VarInt) {
        self.max_data = self.max_data.max(n.into());
    }

    pub(crate) fn received_max_stream_data(
        &mut self,
        id: StreamId,
        offset: u64,
    ) -> Result<(), TransportError> {
        if id.initiator() != self.side && id.dir() == Dir::Uni {
            debug!("got MAX_STREAM_DATA on recv-only {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on recv-only stream",
            ));
        }

        let limits = self.writer_limits(id);
        let max_send_data = self.max_send_data(id);
        if let Some(ss) = self
            .send
            .get_mut(&id)
            .map(get_or_insert_send(max_send_data))
        {
            if ss.increase_max_data(offset) {
                if limits.for_stream(ss) > 0 {
                    self.events.push_back(StreamEvent::Writable { id });
                } else {
                    // The stream is still blocked on the connection flow control
                    // window. In order to get unblocked when the window relaxes
                    // it needs to be in the connection blocked list.
                    queue_connection_blocked(
                        &mut self.connection_blocked,
                        &mut self.next_blocked_seq,
                        ss,
                        id,
                    );
                }
            }
        } else if id.initiator() == self.side && self.is_local_unopened(id) {
            debug!("got MAX_STREAM_DATA on unopened {}", id);
            return Err(TransportError::STREAM_STATE_ERROR(
                "MAX_STREAM_DATA on unopened stream",
            ));
        }

        self.on_stream_frame(false, id);
        Ok(())
    }

    /// Returns the maximum amount of data this is allowed to be written on the connection
    pub(crate) fn write_limit(&self) -> u64 {
        (self.max_data - self.data_sent)
            // `send_window` can be set after construction to something *less* than `unacked_data`
            .min(self.send_window.saturating_sub(self.unacked_data))
    }

    pub(super) fn write_limits(&self) -> WriteLimits {
        // A hot writer can reclaim every ACK before a newly woken writer runs.
        // Keep room for short requests inside the configured memory ceiling.
        let reserve = (self.send_window / 32).min(256 * 1024);
        let class_cap = self.send_window - reserve;
        WriteLimits {
            shared: self.write_limit(),
            startup: class_cap.saturating_sub(self.startup_unacked),
            bulk: class_cap.saturating_sub(self.unacked_data - self.startup_unacked),
        }
    }

    pub(super) fn writer_limits(&self, id: StreamId) -> WriteLimits {
        let mut limits = self.write_limits();
        if let Some(grant) = self.write_grant {
            if grant.owner == id {
                limits.shared = limits.shared.min(grant.bytes);
            } else {
                limits.reserve(grant);
            }
        }
        limits
    }

    pub(super) fn clear_write_grant(&mut self, id: StreamId) {
        if self.write_grant.is_some_and(|grant| grant.owner == id) {
            self.write_grant = None;
        }
    }

    pub(crate) fn has_write_grant(&self) -> bool {
        self.write_grant.is_some()
    }

    pub(crate) fn expire_write_grant(&mut self) {
        let Some(grant) = self.write_grant.take() else {
            return;
        };
        // Canceled write futures may leave any number of waiters behind.
        // Give live tasks one open wakeup before reserving more credit.
        self.wake_without_grant = true;
        if !grant.notified {
            if let Some(stream) = self.send.get_mut(&grant.owner).and_then(Option::as_mut) {
                queue_connection_blocked(
                    &mut self.connection_blocked,
                    &mut self.next_blocked_seq,
                    stream,
                    grant.owner,
                );
            }
        }
    }

    // Reserve shared credit before waking tasks. If both classes are waiting,
    // a heartbeat must be able to win even when MAX_DATA grows one byte at a time.
    pub(crate) fn grant_waiting_writer(&mut self) -> bool {
        if std::mem::take(&mut self.wake_without_grant) {
            return false;
        }
        if self.write_grant.is_some()
            || (self.connection_blocked.bulk.is_empty()
                && self.connection_blocked.promotions.is_empty())
        {
            return false;
        }
        let limits = self.write_limits();
        if limits.shared == 0 || limits.bulk == 0 {
            return false;
        }
        const QUANTUM: u64 = 16 * 1024;
        self.connection_blocked.promote_ready(limits.bulk);
        let candidate = |id: StreamId, bulk: bool| {
            let stream = self.send.get(&id)?.as_ref()?;
            if !stream.is_writable()
                || stream.stop_reason.is_some()
                || (bulk && stream.pending.queued_unsent() >= QUANTUM)
            {
                return None;
            }
            let bytes = limits
                .for_stream(stream)
                .min(stream.max_data.saturating_sub(stream.offset()))
                .min(stream.requested)
                .min(QUANTUM);
            if bytes == 0 {
                return None;
            }
            let cost = if bulk && !stream.bulk_flight {
                stream.unacked
            } else {
                0
            };
            Some(WriteGrant {
                owner: id,
                bytes,
                bulk,
                class_credit: cost + bytes,
                notified: false,
            })
        };
        let bulk = self
            .connection_blocked
            .bulk
            .iter()
            .find_map(|(&seq, &id)| Some((seq, candidate(id, true)?)));
        let Some((seq, bulk)) = bulk else {
            return false;
        };
        let startup = if limits.startup > 0 {
            self.connection_blocked
                .startup
                .iter()
                .find_map(|(&seq, &id)| Some((seq, candidate(id, false)?)))
        } else {
            None
        };
        // A lone active bulk writer has no competition for its own ACKs.
        if startup.is_none()
            && self.connection_blocked.bulk.len() == 1
            && self.connection_blocked.promotions.is_empty()
            && self.send[&bulk.owner].as_ref().is_some_and(|s| {
                s.bulk_flight && s.unacked == self.unacked_data - self.startup_unacked
            })
        {
            return false;
        }
        let grant = match startup {
            Some((older, short)) if older < seq => short,
            _ => bulk,
        };
        let owner = self
            .send
            .get_mut(&grant.owner)
            .and_then(Option::as_mut)
            .expect("selected live writer");
        self.connection_blocked.unqueue(owner);
        self.write_grant = Some(grant);
        true
    }

    #[cfg(test)]
    fn bulk_write_limit(&self) -> u64 {
        self.write_limits().bulk.min(self.write_limit())
    }

    /// Yield stream events
    pub(crate) fn poll(&mut self) -> Option<StreamEvent> {
        if let Some(dir) = Dir::iter().find(|&i| mem::replace(&mut self.opened[i as usize], false))
        {
            return Some(StreamEvent::Opened { dir });
        }

        let mut limits = self.write_limits();
        if let Some(grant) = self.write_grant.as_mut().filter(|grant| !grant.notified) {
            grant.notified = true;
            return Some(StreamEvent::Writable { id: grant.owner });
        }
        if let Some(grant) = self.write_grant {
            limits.reserve(grant);
        }
        if limits.shared > 0 {
            while let Some(id) = self.connection_blocked.pop(limits.startup > 0, limits.bulk) {
                let stream = match self.send.get_mut(&id).and_then(|s| s.as_mut()) {
                    None => continue,
                    Some(s) => s,
                };

                debug_assert!(stream.connection_blocked);
                stream.connection_blocked = false;

                // A promotion which fit before the grant may no longer fit
                // in the surplus. Put it back at its original sequence number.
                if limits.for_stream(stream) == 0 {
                    queue_connection_blocked(
                        &mut self.connection_blocked,
                        &mut self.next_blocked_seq,
                        stream,
                        id,
                    );
                    continue;
                }

                // If it's no longer sensible to write to a stream (even to detect an error) then don't
                // report it.
                if stream.is_writable() && stream.max_data > stream.offset() {
                    return Some(StreamEvent::Writable { id });
                }
            }
        }

        self.events.pop_front()
    }

    /// Queues MAX_STREAM_ID frames in `pending` if needed
    ///
    /// Returns whether any frames were queued.
    pub(crate) fn queue_max_stream_id(&mut self, pending: &mut Retransmits) -> bool {
        let mut queued = false;
        for dir in Dir::iter() {
            let diff = self.max_remote[dir as usize] - self.sent_max_remote[dir as usize];
            // To reduce traffic, only announce updates if at least 1/8 of the flow control window
            // has been consumed.
            if diff > self.max_concurrent_remote_count[dir as usize] / 8 {
                pending.max_stream_id[dir as usize] = true;
                queued = true;
            }
        }
        queued
    }

    /// Check for errors entailed by the peer's use of `id` as a send stream
    fn validate_receive_id(&mut self, id: StreamId) -> Result<(), TransportError> {
        if self.side == id.initiator() {
            match id.dir() {
                Dir::Uni => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "illegal operation on send-only stream",
                    ));
                }
                Dir::Bi if id.index() >= self.next[Dir::Bi as usize] => {
                    return Err(TransportError::STREAM_STATE_ERROR(
                        "operation on unopened stream",
                    ));
                }
                Dir::Bi => {}
            };
        } else {
            let limit = self.max_remote[id.dir() as usize];
            if id.index() >= limit {
                return Err(TransportError::STREAM_LIMIT_ERROR(""));
            }
        }
        Ok(())
    }

    /// Whether a locally initiated stream has never been open
    pub(crate) fn is_local_unopened(&self, id: StreamId) -> bool {
        id.index() >= self.next[id.dir() as usize]
    }

    pub(crate) fn set_max_concurrent(&mut self, dir: Dir, count: VarInt) {
        self.flow_control_adjusted = true;
        self.max_concurrent_remote_count[dir as usize] = count.into();
        self.ensure_remote_streams(dir);
    }

    pub(crate) fn max_concurrent(&self, dir: Dir) -> u64 {
        self.allocated_remote_count[dir as usize]
    }

    pub(crate) fn set_send_window(&mut self, send_window: u64) {
        self.send_window = send_window;
    }

    /// Set the receive_window and returns whether the receive_window has been
    /// expanded or shrunk: true if expanded, false if shrunk.
    pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) -> bool {
        let receive_window = receive_window.into();
        let mut expanded = false;
        if receive_window > self.receive_window {
            self.local_max_data = self
                .local_max_data
                .saturating_add(receive_window - self.receive_window);
            expanded = true;
        } else {
            let diff = self.receive_window - receive_window;
            self.receive_window_shrink_debt = self.receive_window_shrink_debt.saturating_add(diff);
        }
        self.receive_window = receive_window;
        expanded
    }

    pub(super) fn insert(&mut self, remote: bool, id: StreamId) {
        let bi = id.dir() == Dir::Bi;
        // bidirectional OR (unidirectional AND NOT remote)
        if bi || !remote {
            assert!(self.send.insert(id, None).is_none());
        }
        // bidirectional OR (unidirectional AND remote)
        if bi || remote {
            let recv = self.free_recv.pop();
            assert!(self.recv.insert(id, recv).is_none());
        }
    }

    /// Adds credits to the connection flow control window
    ///
    /// Returns whether a `MAX_DATA` frame should be enqueued as soon as possible.
    /// This will only be the case if the window update would is significant
    /// enough. As soon as a window update with a `MAX_DATA` frame has been
    /// queued, the [`Recv::record_sent_max_stream_data`] function should be called to
    /// suppress sending further updates until the window increases significantly
    /// again.
    pub(super) fn add_read_credits(&mut self, credits: u64) -> ShouldTransmit {
        if credits > self.receive_window_shrink_debt {
            let net_credits = credits - self.receive_window_shrink_debt;
            self.local_max_data = self.local_max_data.saturating_add(net_credits);
            self.receive_window_shrink_debt = 0;
        } else {
            self.receive_window_shrink_debt -= credits;
        }

        if self.local_max_data > VarInt::MAX.into_inner() {
            return ShouldTransmit(false);
        }

        // Only announce a window update if it's significant enough
        // to make it worthwhile sending a MAX_DATA frame.
        // We use a fraction of the configured connection receive window to make
        // the decision, to accommodate for connection using bigger windows requiring
        // less updates.
        let diff = self.local_max_data - self.sent_max_data.into_inner();
        ShouldTransmit(diff >= credit_threshold(self.receive_window, self.early_credit))
    }

    /// Update counters for removal of a stream
    pub(super) fn stream_freed(&mut self, id: StreamId, half: StreamHalf) {
        if id.initiator() != self.side {
            let fully_free = id.dir() == Dir::Uni
                || match half {
                    StreamHalf::Send => !self.recv.contains_key(&id),
                    StreamHalf::Recv => !self.send.contains_key(&id),
                };
            if fully_free {
                self.allocated_remote_count[id.dir() as usize] -= 1;
                self.ensure_remote_streams(id.dir());
            }
        }
        if half == StreamHalf::Send {
            self.send_streams -= 1;
        }
    }

    pub(super) fn stream_recv_freed(&mut self, id: StreamId, recv: StreamRecv) {
        self.free_recv.push(recv.free(self.stream_receive_window));
        self.stream_freed(id, StreamHalf::Recv);
    }

    pub(super) fn max_send_data(&self, id: StreamId) -> VarInt {
        let remote = self.side != id.initiator();
        match id.dir() {
            Dir::Uni => self.initial_max_stream_data_uni,
            // Remote/local appear reversed here because the transport parameters are named from
            // the perspective of the peer.
            Dir::Bi if remote => self.initial_max_stream_data_bidi_local,
            Dir::Bi => self.initial_max_stream_data_bidi_remote,
        }
    }
}

#[inline]
pub(super) fn get_or_insert_send(
    max_data: VarInt,
) -> impl Fn(&mut Option<Box<Send>>) -> &mut Box<Send> {
    move |opt| opt.get_or_insert_with(|| Send::new(max_data))
}

#[inline]
pub(super) fn get_or_insert_recv(
    initial_max_data: u64,
) -> impl FnMut(&mut Option<StreamRecv>) -> &mut Recv {
    move |opt| {
        *opt = opt.take().map(|s| match s {
            StreamRecv::Free(recv) => StreamRecv::Open(recv),
            s => s,
        });
        opt.get_or_insert_with(|| StreamRecv::Open(Recv::new(initial_max_data)))
            .as_open_recv_mut()
            .unwrap()
    }
}

// An idle stream may begin another short flight, regardless of lifetime offset.
pub(super) const STARTUP_BYTES: u64 = 32 * 1024;

#[derive(Clone, Copy)]
struct WriteGrant {
    owner: StreamId,
    bytes: u64,
    bulk: bool,
    class_credit: u64,
    notified: bool,
}

pub(super) struct WriteLimits {
    shared: u64,
    startup: u64,
    bulk: u64,
}

impl WriteLimits {
    fn reserve(&mut self, grant: WriteGrant) {
        // MAX_DATA and the local window are shared by both classes.
        self.shared = self.shared.saturating_sub(grant.bytes);
        let class = if grant.bulk {
            &mut self.bulk
        } else {
            &mut self.startup
        };
        *class = class.saturating_sub(grant.class_credit);
    }

    pub(super) fn for_stream(&self, stream: &Send) -> u64 {
        let credit = if !stream.wants_bulk() {
            self.startup
        } else if stream.bulk_flight {
            self.bulk
        } else {
            self.bulk.saturating_sub(stream.unacked)
        };
        self.shared.min(credit)
    }
}

#[derive(Default)]
pub(super) struct BlockedStreams {
    startup: BTreeMap<u64, StreamId>,
    bulk: BTreeMap<u64, StreamId>,
    // A promotion must move the outstanding short flight before admitting another byte.
    promotions: BTreeMap<(u64, u64), StreamId>,
}

impl BlockedStreams {
    pub(super) fn unqueue(&mut self, stream: &mut Send) {
        if !mem::take(&mut stream.connection_blocked) {
            return;
        }
        let seq = stream.blocked_since.unwrap();
        if stream.wants_bulk() {
            self.bulk.remove(&seq);
            if !stream.bulk_flight {
                self.promotions.remove(&(stream.unacked, seq));
            }
        } else {
            self.startup.remove(&seq);
        }
    }

    pub(super) fn remove(&mut self, stream: &mut Send) {
        self.unqueue(stream);
        stream.blocked_since = None;
    }

    fn promote_ready(&mut self, bulk_credit: u64) {
        while let Some((&(cost, seq), &id)) = self.promotions.first_key_value() {
            if cost >= bulk_credit {
                break;
            }
            self.promotions.pop_first();
            self.bulk.insert(seq, id);
        }
    }

    fn pop(&mut self, allow_startup: bool, bulk_credit: u64) -> Option<StreamId> {
        self.promote_ready(bulk_credit);
        let allow_bulk = bulk_credit > 0;
        // Preserve the oldest-waiter order across both queues whenever both
        // classes can write. With only reserved credit, leave bulk writers asleep.
        let bulk_first = allow_bulk
            && self.bulk.first_key_value().is_some_and(|(bulk, _)| {
                !allow_startup
                    || self
                        .startup
                        .first_key_value()
                        .map_or(true, |(start, _)| bulk < start)
            });
        let queue = if bulk_first {
            &mut self.bulk
        } else if allow_startup {
            &mut self.startup
        } else {
            return None;
        };
        queue.pop_first().map(|(_, id)| id)
    }
}

/// Adds a stream whose write failed for lack of connection-level credit to the queue,
/// at its original position if it was already waiting.
pub(super) fn queue_connection_blocked(
    queue: &mut BlockedStreams,
    next_seq: &mut u64,
    stream: &mut Send,
    id: StreamId,
) {
    if stream.connection_blocked {
        return;
    }
    let seq = *stream.blocked_since.get_or_insert_with(|| {
        let seq = *next_seq;
        *next_seq += 1;
        seq
    });
    stream.connection_blocked = true;
    if !stream.wants_bulk() {
        queue.startup.insert(seq, id);
    } else if stream.bulk_flight || stream.unacked == 0 {
        queue.bulk.insert(seq, id);
    } else {
        queue.promotions.insert((stream.unacked, seq), id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ReadableError, RecvStream, SendStream, TransportErrorCode, WriteError,
        connection::State as ConnState, connection::Streams,
    };
    use bytes::Bytes;

    fn make(side: Side) -> StreamsState {
        StreamsState::new(
            side,
            128u32.into(),
            128u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
        )
    }

    #[test]
    fn trivial_flow_control() {
        let mut client = StreamsState::new(
            Side::Client,
            1u32.into(),
            1u32.into(),
            1024 * 1024,
            (1024 * 1024u32).into(),
            (1024 * 1024u32).into(),
        );
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        const MESSAGE_SIZE: usize = 2048;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[0; MESSAGE_SIZE]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(MESSAGE_SIZE).unwrap().unwrap().bytes.len(),
            MESSAGE_SIZE
        );
        assert!(chunks.next(0).unwrap().is_none());
        let should_transmit = chunks.finalize();
        assert!(should_transmit.0);
        assert!(pending.max_stream_id[Dir::Uni as usize]);
        assert_eq!(client.local_max_data - initial_max, MESSAGE_SIZE as u64);
    }

    #[test]
    fn reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 2048]),
                    },
                    2048
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 2048);
        assert_eq!(client.local_max_data - initial_max, 0);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        let mut chunks = recv.read(true).unwrap();
        chunks.next(1024).unwrap();
        let _ = chunks.finalize();
        assert_eq!(client.local_max_data - initial_max, 1024);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );

        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);

        // Ensure reading after a reset doesn't issue redundant credit
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        let mut chunks = recv.read(true).unwrap();
        assert_eq!(
            chunks.next(1024).unwrap_err(),
            crate::ReadError::Reset(0u32.into())
        );
        let _ = chunks.finalize();
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn reset_after_empty_frame_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 4096,
                        fin: false,
                        data: Bytes::from_static(&[0; 0]),
                    },
                    0
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(client.local_max_data - initial_max, 4096);
    }

    #[test]
    fn duplicate_reset_flow_control() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 4096u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.data_recvd, 4096);
    }

    #[test]
    fn recv_stopped() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        let initial_max = client.local_max_data;
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 32]),
                    },
                    32
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data, initial_max);

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        recv.stop(0u32.into()).unwrap();
        assert_eq!(recv.pending.stop_sending.len(), 1);
        assert!(!recv.pending.max_data);

        assert!(recv.stop(0u32.into()).is_err());
        assert_eq!(recv.read(true).err(), Some(ReadableError::ClosedStream));
        assert_eq!(recv.read(false).err(), Some(ReadableError::ClosedStream));

        assert_eq!(client.local_max_data - initial_max, 32);
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 32,
                        fin: true,
                        data: Bytes::from_static(&[0; 16]),
                    },
                    16
                )
                .unwrap(),
            ShouldTransmit(false)
        );
        assert_eq!(client.local_max_data - initial_max, 48);
        assert!(!client.recv.contains_key(&id));
    }

    #[test]
    fn early_credit_only_changes_large_mobile_windows() {
        for w in [0, 1 << 20, 3 << 20, 32 << 20, 64 << 20] {
            assert_eq!(credit_threshold(w, true), w / 8);
        }
        for w in [8 << 20, 15 << 20, 16 << 20] {
            assert_eq!(credit_threshold(w, true), w / 64);
            assert_eq!(credit_threshold(w, false), w / 8);
        }
    }

    #[test]
    fn stopped_reset() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        // Server opens stream
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id,
                        offset: 0,
                        fin: false,
                        data: Bytes::from_static(&[0; 32])
                    },
                    32
                )
                .unwrap(),
            ShouldTransmit(false)
        );

        let mut pending = Retransmits::default();
        let mut recv = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };

        recv.stop(0u32.into()).unwrap();
        assert_eq!(pending.stop_sending.len(), 1);
        assert!(!pending.max_data);

        // Server complies
        let prev_max = client.max_remote[Dir::Uni as usize];
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id,
                    error_code: 0u32.into(),
                    final_offset: 32u32.into(),
                })
                .unwrap(),
            ShouldTransmit(false)
        );
        assert!(!client.recv.contains_key(&id), "stream state is freed");
        assert_eq!(client.max_remote[Dir::Uni as usize], prev_max + 1);
    }

    #[test]
    fn send_stopped() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();

        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };

        let error_code = 0u32.into();
        stream.state.received_stop_sending(id, error_code);
        assert!(
            stream
                .state
                .events
                .contains(&StreamEvent::Stopped { id, error_code })
        );
        stream.state.events.clear();

        assert_eq!(stream.write(&[]), Err(WriteError::Stopped(error_code)));

        stream.reset(0u32.into()).unwrap();
        assert_eq!(stream.write(&[]), Err(WriteError::ClosedStream));

        // A duplicate frame is a no-op
        stream.state.received_stop_sending(id, error_code);
        assert!(stream.state.events.is_empty());
    }

    #[test]
    fn final_offset_flow_control() {
        let mut client = make(Side::Client);
        assert_eq!(
            client
                .received_reset(frame::ResetStream {
                    id: StreamId::new(Side::Server, Dir::Uni, 0),
                    error_code: 0u32.into(),
                    final_offset: VarInt::MAX,
                })
                .unwrap_err()
                .code,
            TransportErrorCode::FLOW_CONTROL_ERROR
        );
    }

    #[test]
    fn stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 10u32.into(),
            initial_max_stream_data_bidi_remote: 10u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();
        let id_low = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        mid.write(b"mid").unwrap();

        let mut low = SendStream {
            id: id_low,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        low.set_priority(-1).unwrap();
        low.write(b"low").unwrap();

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        high.write(b"high").unwrap();

        let mut buf = Vec::with_capacity(40);
        let meta = server.write_stream_frames(&mut buf, 40, true);
        assert_eq!(meta[0].id, id_high);
        assert_eq!(meta[1].id, id_mid);
        assert_eq!(meta[2].id, id_low);

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn requeue_stream_priority() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 1000u32.into(),
            initial_max_stream_data_bidi_remote: 1000u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id_high = streams.open(Dir::Bi).unwrap();
        let id_mid = streams.open(Dir::Bi).unwrap();

        let mut mid = SendStream {
            id: id_mid,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        assert_eq!(mid.write(b"mid").unwrap(), 3);
        assert_eq!(server.pending.len(), 1);

        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(1).unwrap();
        assert_eq!(high.write(&[0; 200]).unwrap(), 200);
        assert_eq!(server.pending.len(), 2);

        // Requeue the high priority stream to lowest priority. The initial send
        // still uses high priority since it's queued that way. After that it will
        // switch to low priority
        let mut high = SendStream {
            id: id_high,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        high.set_priority(-1).unwrap();

        let mut buf = Vec::with_capacity(1000);
        let meta = server.write_stream_frames(&mut buf, 40, true);
        assert_eq!(meta.len(), 1);
        assert_eq!(meta[0].id, id_high);

        // After requeuing we should end up with 2 priorities - not 3
        assert_eq!(server.pending.len(), 2);

        // Send the remaining data. The initial mid priority one should go first now
        let meta = server.write_stream_frames(&mut buf, 1000, true);
        assert_eq!(meta.len(), 2);
        assert_eq!(meta[0].id, id_mid);
        assert_eq!(meta[1].id, id_high);

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);
    }

    #[test]
    fn same_stream_priority() {
        for fair in [true, false] {
            let mut server = make(Side::Server);
            server.set_params(&TransportParameters {
                initial_max_streams_bidi: 3u32.into(),
                initial_max_data: 300u32.into(),
                initial_max_stream_data_bidi_remote: 300u32.into(),
                ..TransportParameters::default()
            });

            let (mut pending, state) = (Retransmits::default(), ConnState::Established);
            let mut streams = Streams {
                state: &mut server,
                conn_state: &state,
            };

            // a, b and c all have the same priority
            let id_a = streams.open(Dir::Bi).unwrap();
            let id_b = streams.open(Dir::Bi).unwrap();
            let id_c = streams.open(Dir::Bi).unwrap();

            let mut stream_a = SendStream {
                id: id_a,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_a.write(&[b'a'; 100]).unwrap();

            let mut stream_b = SendStream {
                id: id_b,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_b.write(&[b'b'; 100]).unwrap();

            let mut stream_c = SendStream {
                id: id_c,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            stream_c.write(&[b'c'; 100]).unwrap();

            let mut metas = vec![];
            let mut buf = Vec::with_capacity(1024);

            // loop until all the streams are written
            loop {
                let buf_len = buf.len();
                let meta = server.write_stream_frames(&mut buf, buf_len + 40, fair);
                if meta.is_empty() {
                    break;
                }
                metas.extend(meta);
            }

            assert!(!server.can_send_stream_data());
            assert_eq!(server.pending.len(), 0);

            let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
            if fair {
                // When fairness is enabled, if we run out of buffer space to write out a stream,
                // the stream is re-queued after all the streams with the same priority.
                assert_eq!(
                    stream_ids,
                    vec![id_a, id_b, id_c, id_a, id_b, id_c, id_a, id_b, id_c]
                );
            } else {
                // When fairness is disabled the stream is re-queued before all the other streams
                // with the same priority.
                assert_eq!(
                    stream_ids,
                    vec![id_a, id_a, id_a, id_b, id_b, id_b, id_c, id_c, id_c]
                );
            }
        }
    }

    #[test]
    fn unfair_priority_bump() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_bidi: 3u32.into(),
            initial_max_data: 300u32.into(),
            initial_max_stream_data_bidi_remote: 300u32.into(),
            ..TransportParameters::default()
        });

        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        // a, and b have the same priority, c has higher priority
        let id_a = streams.open(Dir::Bi).unwrap();
        let id_b = streams.open(Dir::Bi).unwrap();
        let id_c = streams.open(Dir::Bi).unwrap();

        let mut stream_a = SendStream {
            id: id_a,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_a.write(&[b'a'; 100]).unwrap();

        let mut stream_b = SendStream {
            id: id_b,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_b.write(&[b'b'; 100]).unwrap();

        let mut metas = vec![];
        let mut buf = Vec::with_capacity(1024);

        // Write the first chunk of stream_a
        let buf_len = buf.len();
        let meta = server.write_stream_frames(&mut buf, buf_len + 40, false);
        assert!(!meta.is_empty());
        metas.extend(meta);

        // Queue stream_c which has higher priority
        let mut stream_c = SendStream {
            id: id_c,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream_c.set_priority(1).unwrap();
        stream_c.write(&[b'b'; 100]).unwrap();

        // loop until all the streams are written
        loop {
            let buf_len = buf.len();
            let meta = server.write_stream_frames(&mut buf, buf_len + 40, false);
            if meta.is_empty() {
                break;
            }
            metas.extend(meta);
        }

        assert!(!server.can_send_stream_data());
        assert_eq!(server.pending.len(), 0);

        let stream_ids = metas.iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(
            stream_ids,
            // stream_c bumps stream_b but doesn't bump stream_a which had already been partly
            // written out
            vec![id_a, id_a, id_a, id_c, id_c, id_c, id_b, id_b, id_b]
        );
    }

    #[test]
    fn stop_finished() {
        let mut client = make(Side::Client);
        let id = StreamId::new(Side::Server, Dir::Uni, 0);
        // Server finishes stream
        let _ = client
            .received(
                frame::Stream {
                    id,
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[0; 32]),
                },
                32,
            )
            .unwrap();
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id,
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();
        assert!(client.recv.get_mut(&id).is_none(), "stream is freed");
    }

    // Verify that a stream that's been reset doesn't cause the appearance of pending data
    #[test]
    fn reset_stream_cannot_send() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_streams_uni: 1u32.into(),
            initial_max_data: 42u32.into(),
            initial_max_stream_data_uni: 42u32.into(),
            ..TransportParameters::default()
        });
        let (mut pending, state) = (Retransmits::default(), ConnState::Established);
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };

        let id = streams.open(Dir::Uni).unwrap();
        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        stream.write(b"hello").unwrap();
        stream.reset(0u32.into()).unwrap();

        assert_eq!(pending.reset_stream, &[(id, 0u32.into())]);
        assert!(!server.can_send_stream_data());
    }

    #[test]
    fn stream_limit_fixed() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_grows() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
        // Try to open stream 128, exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Relax limit by one
        client.set_max_concurrent(Dir::Uni, 129u32.into());

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn stream_limit_shrinks() {
        let mut client = make(Side::Client);
        // Open streams 0-127
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 127),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );

        // Tighten limit by one
        client.set_max_concurrent(Dir::Uni, 127u32.into());

        // Free stream 127
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 127),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Try to open stream 128, still exceeding limit
        assert_eq!(
            client
                .received(
                    frame::Stream {
                        id: StreamId::new(Side::Server, Dir::Uni, 128),
                        offset: 0,
                        fin: true,
                        data: Bytes::from_static(&[]),
                    },
                    0
                )
                .unwrap_err()
                .code,
            TransportErrorCode::STREAM_LIMIT_ERROR
        );

        // Free stream 126
        assert_eq!(
            client.received_reset(frame::ResetStream {
                id: StreamId::new(Side::Server, Dir::Uni, 126),
                error_code: 0u32.into(),
                final_offset: 0u32.into(),
            }),
            Ok(ShouldTransmit(false))
        );
        let mut pending = Retransmits::default();
        let mut stream = RecvStream {
            id: StreamId::new(Side::Server, Dir::Uni, 126),
            state: &mut client,
            pending: &mut pending,
        };
        stream.stop(0u32.into()).unwrap();

        // Open stream 128
        assert_eq!(
            client.received(
                frame::Stream {
                    id: StreamId::new(Side::Server, Dir::Uni, 128),
                    offset: 0,
                    fin: true,
                    data: Bytes::from_static(&[]),
                },
                0
            ),
            Ok(ShouldTransmit(false))
        );
    }

    #[test]
    fn remote_stream_capacity() {
        let mut client = make(Side::Client);
        for _ in 0..2 {
            client.set_max_concurrent(Dir::Uni, 200u32.into());
            client.set_max_concurrent(Dir::Bi, 201u32.into());
            assert_eq!(client.recv.len(), 200 + 201);
            assert_eq!(client.max_remote[Dir::Uni as usize], 200);
            assert_eq!(client.max_remote[Dir::Bi as usize], 201);
        }
    }

    #[test]
    fn expand_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = 2 * server.receive_window as u32;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, new_receive_window as u64);
        assert_eq!(server.receive_window_shrink_debt, 0);
        let prev_local_max_data = server.local_max_data;

        // credit, expecting all of them added to local_max_data
        let credits = 1024u64;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, prev_local_max_data + credits);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn shrink_receive_window() {
        let mut server = make(Side::Server);
        let new_receive_window = server.receive_window as u32 / 2;
        let prev_local_max_data = server.local_max_data;

        // shrink the receive_winbow, local_max_data is not expected to be changed
        let shrink_diff = server.receive_window - new_receive_window as u64;
        let expanded = server.set_receive_window(new_receive_window.into());
        assert!(!expanded);
        assert_eq!(server.receive_window, new_receive_window as u64);
        assert_eq!(server.local_max_data, prev_local_max_data);
        assert_eq!(server.receive_window_shrink_debt, shrink_diff);
        let prev_local_max_data = server.local_max_data;

        // credit twice, local_max_data does not change as it is absorbed by receive_window_shrink_debt
        let credits = 1024u64;
        for _ in 0..2 {
            let expected_receive_window_shrink_debt = server.receive_window_shrink_debt - credits;
            let should_transmit = server.add_read_credits(credits);
            assert_eq!(
                server.receive_window_shrink_debt,
                expected_receive_window_shrink_debt
            );
            assert_eq!(server.local_max_data, prev_local_max_data);
            assert!(!should_transmit.should_transmit());
        }

        // credit again which exceeds all remaining expected_receive_window_shrink_debt
        let credits = 1024 * 512;
        let prev_local_max_data = server.local_max_data;
        let expected_local_max_data =
            server.local_max_data + (credits - server.receive_window_shrink_debt);
        let _should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(server.local_max_data > prev_local_max_data);

        // credit again, all should be added to local_max_data
        let credits = 1024 * 512;
        let expected_local_max_data = server.local_max_data + credits;
        let should_transmit = server.add_read_credits(credits);
        assert_eq!(server.receive_window_shrink_debt, 0);
        assert_eq!(server.local_max_data, expected_local_max_data);
        assert!(should_transmit.should_transmit());
    }

    #[test]
    fn expand_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let larger_send_window = initial_send_window * 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        // A bulk stream fills its portion of the initial window.
        let initial_send_len = stream.state.bulk_write_limit() as usize;
        let data = vec![0xFFu8; initial_send_len];

        assert_eq!(stream.write(&data), Ok(initial_send_len));

        // Try to write the same data again, observe that it's blocked
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Check that we get a `Writable` event after increasing the send window
        stream.state.set_send_window(larger_send_window);
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        let additional = (larger_send_window - initial_send_window) * 31 / 32;
        assert_eq!(stream.write(&data), Ok(additional as usize));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.poll(), None);

        // Ack the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..initial_send_len as u64 + additional,
            fin: false,
        });

        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );

        // The full bulk allowance is available again.
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(
            stream.write(&data),
            Ok((larger_send_window * 31 / 32) as usize - initial_send_len)
        );
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }

    #[test]
    fn freed_credit_wakes_the_longest_blocked_stream_first() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });
        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;
        let open = |state: &mut StreamsState| {
            Streams {
                state,
                conn_state: &conn_state,
            }
            .open(Dir::Uni)
            .unwrap()
        };
        let control = open(&mut server);
        let bulk = open(&mut server);
        let window = server.send_window / 2;
        server.max_data = window;

        let mut write = |state: &mut StreamsState, id, len: u64| {
            SendStream {
                id,
                state,
                pending: &mut retransmits,
                conn_state: &conn_state,
            }
            .write(&vec![0; len as usize])
        };
        assert_eq!(write(&mut server, bulk, window), Ok(window as usize));
        assert_eq!(write(&mut server, control, 8), Err(WriteError::Blocked));
        assert_eq!(write(&mut server, bulk, window), Err(WriteError::Blocked));

        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..window,
            fin: false,
        });
        server.received_max_data((2 * window).try_into().unwrap());
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: control }));
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: bulk }));

        // Both were woken; the bulk writer runs first, takes all the credit and blocks
        // again, then the control write fails. The control stream must still come first
        // the next time credit frees.
        assert_eq!(write(&mut server, bulk, window), Ok(window as usize));
        assert_eq!(write(&mut server, bulk, window), Err(WriteError::Blocked));
        assert_eq!(write(&mut server, control, 8), Err(WriteError::Blocked));
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: window..2 * window,
            fin: false,
        });
        server.received_max_data((3 * window).try_into().unwrap());
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: control }));
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: bulk }));
        assert_eq!(write(&mut server, control, 8), Ok(8));
    }

    #[test]
    fn a_stream_reset_while_queued_does_not_take_its_turn() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });
        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;
        let open = |state: &mut StreamsState| {
            Streams {
                state,
                conn_state: &conn_state,
            }
            .open(Dir::Uni)
            .unwrap()
        };
        let bulk = open(&mut server);
        let reset = open(&mut server);
        let waiting = open(&mut server);
        let window = server.bulk_write_limit();
        let reserved = server.send_window - window;
        let other = open(&mut server);
        let mut write = |state: &mut StreamsState, id, len: u64| {
            SendStream {
                id,
                state,
                pending: &mut retransmits,
                conn_state: &conn_state,
            }
            .write(&vec![0; len as usize])
        };
        assert_eq!(write(&mut server, bulk, window), Ok(window as usize));
        assert_eq!(write(&mut server, other, reserved), Ok(reserved as usize));
        assert_eq!(write(&mut server, reset, 8), Err(WriteError::Blocked));
        assert_eq!(write(&mut server, waiting, 8), Err(WriteError::Blocked));
        SendStream {
            id: reset,
            state: &mut server,
            pending: &mut Retransmits::default(),
            conn_state: &conn_state,
        }
        .reset(VarInt::from_u32(0))
        .unwrap();

        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..window,
            fin: false,
        });
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: waiting }));
        assert_eq!(server.poll(), None);
        assert_eq!(write(&mut server, waiting, 8), Ok(8));
    }

    #[test]
    fn new_streams_share_reserved_credit_while_a_bulk_writer_is_blocked() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 3u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };
        let bulk = streams.open(Dir::Uni).unwrap();
        let short = streams.open(Dir::Uni).unwrap();
        let next = streams.open(Dir::Uni).unwrap();
        let mut retransmits = Retransmits::default();
        let mut write = |server: &mut StreamsState, id, size| {
            SendStream {
                id,
                state: server,
                conn_state: &state,
                pending: &mut retransmits,
            }
            .write(&vec![0; size])
        };
        let total = server.send_window as usize;
        let limit = server.bulk_write_limit() as usize;
        assert_eq!(
            write(&mut server, bulk, STARTUP_BYTES as usize),
            Ok(STARTUP_BYTES as usize)
        );
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..STARTUP_BYTES,
            fin: false,
        });
        assert_eq!(write(&mut server, bulk, total), Ok(limit));
        assert_eq!(write(&mut server, bulk, 1), Err(WriteError::Blocked));
        assert_eq!(server.poll(), None);
        assert_eq!(write(&mut server, short, total - limit), Ok(total - limit));
        assert_eq!(write(&mut server, next, 1), Err(WriteError::Blocked));
        assert_eq!(server.unacked_data as usize, total);

        server.received_ack_of(frame::StreamMeta {
            id: short,
            offsets: 0..8,
            fin: false,
        });
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: next }));
        assert_eq!(server.poll(), None);
        assert_eq!(write(&mut server, next, 16), Ok(8));
        assert_eq!(server.unacked_data as usize, total);
        // A bulk ACK wakes a bulk writer even while all startup credit is occupied.
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: STARTUP_BYTES..STARTUP_BYTES + 1,
            fin: false,
        });
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: bulk }));
        assert_eq!(write(&mut server, bulk, 1), Ok(1));
    }

    #[test]
    fn rejected_early_data_releases_its_unacknowledged_send_credit() {
        let mut server = make(Side::Client);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let mut pending = Retransmits::default();
        let limit = server.bulk_write_limit() as usize;
        for _ in 0..2 {
            server.received_max_data(VarInt::MAX);
            let id = Streams {
                state: &mut server,
                conn_state: &state,
            }
            .open(Dir::Uni)
            .unwrap();
            let mut stream = SendStream {
                id,
                state: &mut server,
                pending: &mut pending,
                conn_state: &state,
            };
            assert_eq!(stream.write(&vec![0; limit]), Ok(limit));
            server.zero_rtt_rejected();
            assert_eq!(server.max_data, 0);
        }
    }

    #[test]
    fn a_stopped_bulk_writer_observes_the_error_without_more_credit() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 1u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let id = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        let mut pending = Retransmits::default();
        let limit = server.bulk_write_limit() as usize;
        let mut stream = SendStream {
            id,
            state: &mut server,
            pending: &mut pending,
            conn_state: &state,
        };
        assert_eq!(stream.write(&vec![0; limit]), Ok(limit));
        stream.state.received_stop_sending(id, 42u32.into());
        assert_eq!(stream.write(&[0]), Err(WriteError::Stopped(42u32.into())));
    }

    #[test]
    fn startup_credit_respects_peer_limit_and_ends_at_prefix_boundary() {
        let mut server = make(Side::Server);
        server.set_send_window(8 * 1024 * 1024);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };
        let bulk = streams.open(Dir::Uni).unwrap();
        let short = streams.open(Dir::Uni).unwrap();
        let mut pending = Retransmits::default();
        let mut write = |state: &mut StreamsState, id, len| {
            SendStream {
                id,
                state,
                conn_state: &ConnState::Established,
                pending: &mut pending,
            }
            .write(&vec![0; len])
        };
        let bulk_limit = server.bulk_write_limit() as usize;
        assert_eq!(
            write(&mut server, bulk, STARTUP_BYTES as usize),
            Ok(STARTUP_BYTES as usize)
        );
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..STARTUP_BYTES,
            fin: false,
        });
        server.max_data = STARTUP_BYTES + bulk_limit as u64 + 7;
        assert_eq!(write(&mut server, bulk, bulk_limit), Ok(bulk_limit));
        assert_eq!(write(&mut server, short, 100), Ok(7));
        assert_eq!(write(&mut server, short, 1), Err(WriteError::Blocked));
        server.received_max_data(VarInt::MAX);
        // Retry before consuming the Writable event. The stream changes queues
        // at the prefix boundary and must not receive a stale startup wake.
        assert_eq!(
            write(&mut server, short, STARTUP_BYTES as usize - 7),
            Ok(STARTUP_BYTES as usize - 7)
        );
        assert_eq!(write(&mut server, short, 1), Err(WriteError::Blocked));
        assert_eq!(server.poll(), None);
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: STARTUP_BYTES..2 * STARTUP_BYTES + 1,
            fin: false,
        });
        assert_eq!(server.poll(), Some(StreamEvent::Writable { id: short }));
        assert_eq!(write(&mut server, short, 2), Ok(1));
    }

    #[cfg(feature = "interactive-streams")]
    #[test]
    fn prefix_rotation_keeps_explicit_priority_and_services_bulk() {
        let mut s = make(Side::Server);
        s.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 4u32.into(),
            ..TransportParameters::default()
        });
        let bulk = credit_test_stream(&mut s);
        credit_test_write(&mut s, bulk, 256 * 1024).unwrap();
        // Establish this stream, including its early contiguous ACKs.
        let frame = |s: &mut StreamsState, fair| {
            s.write_stream_frames(&mut Vec::new(), 1000, fair).remove(0)
        };
        while s.send[&bulk].as_ref().unwrap().pending.next_is_prefix() {
            let m = frame(&mut s, true);
            s.received_ack_of(m);
        }
        assert_eq!(frame(&mut s, true).id, bulk);
        let first = credit_test_stream(&mut s);
        credit_test_write(&mut s, first, 32768).unwrap();
        // Disabling fairness uses the original queue order, even across classes.
        assert_eq!(s.pending.pop(false).unwrap().0.id, bulk);
        s.pending
            .push_pending(bulk, s.send[&bulk].as_ref().unwrap());
        let mut selected = Vec::new();
        for _ in 0..8 {
            selected.push(frame(&mut s, true).id);
        }
        assert_eq!(
            selected,
            [first, first, first, bulk, first, first, first, bulk]
        );
        let urgent = credit_test_stream(&mut s);
        SendStream {
            id: urgent,
            state: &mut s,
            pending: &mut Retransmits::default(),
            conn_state: &ConnState::Established,
        }
        .set_priority(10)
        .unwrap();
        credit_test_write(&mut s, urgent, 8192).unwrap();
        assert_eq!(frame(&mut s, true).id, urgent);
    }

    #[cfg(feature = "interactive-streams")]
    #[test]
    fn lost_prefix_is_promoted_without_boosting_the_stream_tail() {
        let mut s = make(Side::Server);
        s.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let id = credit_test_stream(&mut s);
        credit_test_write(&mut s, id, 128 * 1024).unwrap();
        let frame =
            |s: &mut StreamsState| s.write_stream_frames(&mut Vec::new(), 1000, true).remove(0);
        let first = frame(&mut s);
        while s.send[&id].as_ref().unwrap().pending.next_is_prefix() {
            let later = frame(&mut s);
            s.received_ack_of(later);
        }
        assert!(s.pending.streams.iter().any(|x| x.id == id));
        s.retransmit(first.clone());
        assert!(s.pending.prefixes.iter().any(|x| x.id == id));
        assert_eq!(frame(&mut s).offsets, first.offsets);
        assert!(!s.send[&id].as_ref().unwrap().pending.next_is_prefix());
    }

    #[test]
    fn heartbeat_progresses_with_two_bulk_waiters() {
        let mut s = credit_test_state();
        let short = credit_test_stream(&mut s);
        let a = credit_test_stream(&mut s);
        let b = credit_test_stream(&mut s);
        s.max_data = 0;
        for id in [a, b] {
            assert_eq!(
                credit_test_write(&mut s, id, 65536),
                Err(WriteError::Blocked)
            );
        }
        assert_eq!(
            credit_test_write(&mut s, short, 32),
            Err(WriteError::Blocked)
        );
        for _ in 0..128 {
            s.received_max_data((s.data_sent + 1024).try_into().unwrap());
            s.grant_waiting_writer();
            let mut writers = Vec::new();
            while let Some(StreamEvent::Writable { id }) = s.poll() {
                if id == short {
                    if credit_test_write(&mut s, short, 32).is_ok() {
                        return;
                    }
                } else {
                    writers.push(id);
                }
            }
            for id in writers {
                if credit_test_write(&mut s, id, 65536).is_ok() {
                    let frames = s.write_stream_frames(&mut Vec::new(), 1200, true);
                    for f in frames {
                        s.received_ack_of(f);
                    }
                    assert_eq!(
                        credit_test_write(&mut s, id, 65536),
                        Err(WriteError::Blocked)
                    );
                }
            }
        }
        panic!("32-byte heartbeat still blocked after 128 grants");
    }

    #[test]
    fn single_byte_grants_alternate_despite_opposite_poll_order() {
        for short_first in [true, false] {
            let mut s = credit_test_state();
            let short = credit_test_stream(&mut s);
            let bulk = credit_test_stream(&mut s);
            s.max_data = 0;
            let mut order = if short_first {
                [short, bulk]
            } else {
                [bulk, short]
            };
            let size = |id| if id == short { 32 } else { 65536 };
            for id in order {
                assert_eq!(
                    credit_test_write(&mut s, id, size(id)),
                    Err(WriteError::Blocked)
                );
            }
            for n in 1..=32u32 {
                s.received_max_data(n.into());
                assert!(s.grant_waiting_writer());
                let [owner, other] = order;
                assert_eq!(s.poll(), Some(StreamEvent::Writable { id: owner }));
                assert_eq!(s.poll(), None);
                assert_eq!(
                    credit_test_write(&mut s, other, size(other)),
                    Err(WriteError::Blocked)
                );
                assert_eq!(credit_test_write(&mut s, owner, size(owner)), Ok(1));
                assert_eq!(
                    credit_test_write(&mut s, owner, size(owner)),
                    Err(WriteError::Blocked)
                );
                order.swap(0, 1);
            }
        }
    }

    #[test]
    fn abandoned_short_grant_releases_peer_credit() {
        for reset in [false, true] {
            let mut s = credit_test_state();
            let short = credit_test_stream(&mut s);
            let bulk = credit_test_stream(&mut s);
            s.max_data = 0;
            assert_eq!(
                credit_test_write(&mut s, short, 32),
                Err(WriteError::Blocked)
            );
            assert_eq!(
                credit_test_write(&mut s, bulk, 65536),
                Err(WriteError::Blocked)
            );
            s.received_max_data(32u32.into());
            assert!(s.grant_waiting_writer());
            assert_eq!(s.poll(), Some(StreamEvent::Writable { id: short }));
            assert_eq!(s.poll(), None);
            if reset {
                SendStream {
                    id: short,
                    state: &mut s,
                    conn_state: &ConnState::Established,
                    pending: &mut Retransmits::default(),
                }
                .reset(0u32.into())
                .unwrap();
            } else {
                s.expire_write_grant();
            }
            assert_eq!(s.poll(), Some(StreamEvent::Writable { id: bulk }));
            assert_eq!(credit_test_write(&mut s, bulk, 65536), Ok(32));
        }
    }

    fn credit_test_state() -> StreamsState {
        let mut s = make(Side::Server);
        s.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 64u32.into(),
            ..TransportParameters::default()
        });
        s
    }

    #[test]
    fn short_writer_cannot_take_granted_peer_credit() {
        let mut s = credit_test_state();
        let bulk = credit_test_stream(&mut s);
        let short = credit_test_stream(&mut s);
        s.max_data = 0;
        assert_eq!(
            credit_test_write(&mut s, bulk, 65536),
            Err(WriteError::Blocked)
        );
        for _ in 0..128 {
            assert_eq!(
                credit_test_write(&mut s, short, 1024),
                Err(WriteError::Blocked)
            );
            s.received_max_data((s.data_sent + 1024).try_into().unwrap());
            assert!(s.grant_waiting_writer());
            assert_eq!(s.poll(), Some(StreamEvent::Writable { id: bulk }));
            let wake = s.poll();
            if wake == Some(StreamEvent::Writable { id: short }) {
                let offset = s.data_sent;
                if credit_test_write(&mut s, short, 1024) == Ok(1024) {
                    let frames = s.write_stream_frames(&mut Vec::new(), 1200, true);
                    assert_eq!(frames[0].offsets, offset..offset + 1024);
                    s.received_ack_of(frames[0].clone());
                }
            }
            if credit_test_write(&mut s, bulk, 65536).is_ok() {
                return;
            }
        }
        panic!(
            "bulk writer got 0 bytes after 128 grants; short got {}",
            s.data_sent
        );
    }

    #[test]
    fn promotion_waits_until_its_flight_fits_after_grant() {
        let mut s = credit_test_state();
        let active = credit_test_stream(&mut s);
        let owner = credit_test_stream(&mut s);
        let promoted = credit_test_stream(&mut s);
        let cap = s.bulk_write_limit() as usize;
        assert_eq!(credit_test_write(&mut s, active, cap), Ok(cap));
        assert_eq!(credit_test_write(&mut s, promoted, 8192), Ok(8192));
        for id in [owner, promoted] {
            assert_eq!(
                credit_test_write(&mut s, id, 65536),
                Err(WriteError::Blocked)
            );
        }
        let mut freed = 0;
        while freed < 17000 {
            for frame in s.write_stream_frames(&mut Vec::new(), 1200, true) {
                if frame.id == active {
                    freed += frame.offsets.end - frame.offsets.start;
                    s.received_ack_of(frame);
                }
            }
        }
        assert!(s.grant_waiting_writer());
        assert_eq!(s.poll(), Some(StreamEvent::Writable { id: owner }));
        assert_eq!(
            s.writer_limits(promoted)
                .for_stream(s.send[&promoted].as_ref().unwrap()),
            0
        );
        assert_eq!(
            s.poll(),
            None,
            "a promotion cannot afford its existing flight"
        );
        s.expire_write_grant();
        assert_eq!(s.poll(), Some(StreamEvent::Writable { id: promoted }));
        assert!(credit_test_write(&mut s, promoted, 65536).unwrap() > 0);
    }

    #[test]
    fn mixed_writes_and_retransmissions_conserve_credit() {
        for mut seed in 1..=10u64 {
            let mut rand = || {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                (seed >> 32) as usize
            };
            let mut s = credit_test_state();
            let ids: Vec<_> = (0..12).map(|_| credit_test_stream(&mut s)).collect();
            let mut inflight = Vec::new();
            s.set_send_window(128 * 1024);
            s.max_data = 128 * 1024;
            for _ in 0..10000 {
                let id = ids[rand() % ids.len()];
                match rand() % 12 {
                    0..=3 => {
                        let size = [1, 512, 16384, 32768, 32769, 65536][rand() % 6];
                        let old = s.unacked_data;
                        if let Ok(w) = credit_test_write(&mut s, id, size) {
                            assert!(w > 0 && w <= size && s.data_sent <= s.max_data);
                            assert_eq!(s.unacked_data, old + w as u64);
                            assert!(s.unacked_data <= s.send_window);
                        }
                    }
                    4..=5 => inflight.extend(s.write_stream_frames(&mut Vec::new(), 4096, true)),
                    6..=7 if !inflight.is_empty() => {
                        let f = inflight.swap_remove(rand() % inflight.len());
                        if rand() % 6 == 0 {
                            s.retransmit(f)
                        } else {
                            s.received_ack_of(f)
                        }
                    }
                    8 => {
                        s.grant_waiting_writer();
                        while s.poll().is_some() {}
                    }
                    9 => s.expire_write_grant(),
                    10 => s.set_send_window((rand() % 300000) as u64),
                    _ => s.received_max_data((s.max_data + 4096).try_into().unwrap()),
                }
                let (mut all, mut startup) = (0, 0);
                for st in s.send.values().flatten() {
                    assert_eq!(st.unacked, st.pending.unacked());
                    all += st.unacked;
                    if !st.bulk_flight {
                        startup += st.unacked;
                        assert!(st.unacked <= STARTUP_BYTES);
                    }
                }
                assert_eq!((s.unacked_data, s.startup_unacked), (all, startup));
            }
        }
    }

    fn credit_test_stream(state: &mut StreamsState) -> StreamId {
        Streams {
            state,
            conn_state: &ConnState::Established,
        }
        .open(Dir::Uni)
        .unwrap()
    }

    fn credit_test_write(
        state: &mut StreamsState,
        id: StreamId,
        bytes: usize,
    ) -> Result<usize, WriteError> {
        SendStream {
            state,
            id,
            conn_state: &ConnState::Established,
            pending: &mut Retransmits::default(),
        }
        .write(&vec![0; bytes])
    }

    #[test]
    fn active_bulk_flights_leave_credit_before_the_first_ack() {
        for (window, writers) in [(1024 * 1024, 1), (2 * 1024 * 1024, 2)] {
            let mut state = make(Side::Server);
            state.set_send_window(window);
            state.set_params(&TransportParameters {
                initial_max_data: window.try_into().unwrap(),
                initial_max_stream_data_uni: VarInt::MAX,
                initial_max_streams_uni: 3u32.into(),
                ..TransportParameters::default()
            });
            let cap = state.bulk_write_limit() as usize;
            for _ in 0..writers {
                let id = credit_test_stream(&mut state);
                // A short header followed by a body must charge the whole flight as bulk.
                assert_eq!(credit_test_write(&mut state, id, 512), Ok(512));
                assert_eq!(
                    credit_test_write(&mut state, id, cap / writers - 512),
                    Ok(cap / writers - 512)
                );
            }
            let short = credit_test_stream(&mut state);
            assert_eq!(
                credit_test_write(&mut state, short, 16 * 1024),
                Ok(16 * 1024)
            );
            assert_eq!(state.startup_unacked, 16 * 1024);
        }
    }

    #[test]
    fn oldest_bulk_writer_can_claim_credit_or_abandon_the_write() {
        for canceled in [false, true] {
            for peer_limited in [false, true] {
                let mut s = make(Side::Server);
                s.set_send_window(1024 * 1024);
                s.set_params(&TransportParameters {
                    initial_max_data: VarInt::MAX,
                    initial_max_stream_data_uni: VarInt::MAX,
                    initial_max_streams_uni: 3u32.into(),
                    ..TransportParameters::default()
                });
                let incumbent = credit_test_stream(&mut s);
                let waiting = credit_test_stream(&mut s);
                let also_waiting = credit_test_stream(&mut s);
                let cap = if peer_limited {
                    s.max_data = 128 * 1024;
                    s.max_data
                } else {
                    s.bulk_write_limit()
                };
                assert_eq!(
                    credit_test_write(&mut s, incumbent, cap as usize),
                    Ok(cap as usize)
                );
                assert_eq!(
                    credit_test_write(&mut s, waiting, 65536),
                    Err(WriteError::Blocked)
                );
                if canceled {
                    assert_eq!(
                        credit_test_write(&mut s, also_waiting, 65536),
                        Err(WriteError::Blocked)
                    );
                }
                assert_eq!(
                    credit_test_write(&mut s, incumbent, 65536),
                    Err(WriteError::Blocked)
                );
                if peer_limited {
                    s.received_max_data((cap + 1024).try_into().unwrap());
                } else {
                    s.received_ack_of(frame::StreamMeta {
                        id: incumbent,
                        offsets: 0..1024,
                        fin: false,
                    });
                }
                assert!(s.grant_waiting_writer());
                assert_eq!(s.poll(), Some(StreamEvent::Writable { id: waiting }));
                assert_eq!(s.poll(), None);
                assert_eq!(
                    credit_test_write(&mut s, incumbent, 65536),
                    Err(WriteError::Blocked)
                );
                if canceled {
                    s.expire_write_grant();
                    assert!(!s.grant_waiting_writer());
                    assert_eq!(s.poll(), Some(StreamEvent::Writable { id: also_waiting }));
                    assert_eq!(s.poll(), Some(StreamEvent::Writable { id: incumbent }));
                    assert_eq!(credit_test_write(&mut s, incumbent, 65536), Ok(1024));
                } else {
                    assert_eq!(credit_test_write(&mut s, waiting, 65536), Ok(1024));
                }
            }
        }
    }

    #[test]
    fn buffered_writer_leaves_the_next_grant_for_a_stream_with_no_data_to_send() {
        let mut s = make(Side::Server);
        s.set_send_window(256 * 1024);
        s.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 3u32.into(),
            ..TransportParameters::default()
        });
        let buffered = credit_test_stream(&mut s);
        let incumbent = credit_test_stream(&mut s);
        let empty = credit_test_stream(&mut s);
        let cap = s.bulk_write_limit() as usize;
        assert_eq!(credit_test_write(&mut s, buffered, 65536), Ok(65536));
        assert_eq!(credit_test_write(&mut s, incumbent, cap), Ok(cap - 65536));
        assert_eq!(
            credit_test_write(&mut s, buffered, 65536),
            Err(WriteError::Blocked)
        );
        assert_eq!(
            credit_test_write(&mut s, empty, 65536),
            Err(WriteError::Blocked)
        );
        s.set_send_window(257 * 1024);
        assert!(s.grant_waiting_writer());
        assert_eq!(s.poll(), Some(StreamEvent::Writable { id: empty }));
        assert!(credit_test_write(&mut s, empty, 65536).unwrap() > 0);
        s.set_send_window(258 * 1024);
        assert!(!s.grant_waiting_writer());
        assert_eq!(s.poll(), Some(StreamEvent::Writable { id: buffered }));
        assert!(credit_test_write(&mut s, buffered, 65536).unwrap() > 0);
        assert_eq!(
            credit_test_write(&mut s, buffered, 65536),
            Err(WriteError::Blocked)
        );
        while s.send[&buffered].as_ref().unwrap().pending.queued_unsent() >= 16 * 1024 {
            assert!(
                !s.write_stream_frames(&mut Vec::new(), 1200, true)
                    .is_empty()
            );
        }
        s.set_send_window(259 * 1024);
        assert!(s.grant_waiting_writer());
        assert_eq!(s.poll(), Some(StreamEvent::Writable { id: buffered }));
    }

    #[test]
    fn ack_reclassifies_a_waiter_and_reordered_acks_release_promoted_credit() {
        let mut state = make(Side::Server);
        state.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let bulk = credit_test_stream(&mut state);
        let short = credit_test_stream(&mut state);
        let cap = state.bulk_write_limit() as usize;
        assert_eq!(credit_test_write(&mut state, bulk, cap * 2), Ok(cap));
        assert_eq!(credit_test_write(&mut state, short, 16384), Ok(16384));
        assert_eq!(
            credit_test_write(&mut state, short, 24576),
            Err(WriteError::Blocked)
        );
        assert_eq!(state.poll(), None);
        state.received_ack_of(frame::StreamMeta {
            id: short,
            offsets: 0..16384,
            fin: false,
        });
        assert_eq!(state.poll(), Some(StreamEvent::Writable { id: short }));
        assert_eq!(credit_test_write(&mut state, short, 24576), Ok(24576));

        state.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..32768,
            fin: false,
        });
        let mut pending = Retransmits::default();
        let mut stream = SendStream {
            state: &mut state,
            id: short,
            conn_state: &ConnState::Established,
            pending: &mut pending,
        };
        let mut chunks = [
            bytes::Bytes::new(),
            bytes::Bytes::from(vec![1; 4000]),
            bytes::Bytes::from(vec![2; 12000]),
        ];
        assert_eq!(stream.write_chunks(&mut chunks).unwrap().bytes, 8192);
        assert_eq!(stream.state.startup_unacked, 0);
        stream.state.received_ack_of(frame::StreamMeta {
            id: short,
            offsets: 40960..49152,
            fin: false,
        });
        stream.reset(0u32.into()).unwrap();
        assert_eq!(state.unacked_data, cap as u64 - 32768);
        assert_eq!(state.startup_unacked, 0);
    }

    #[test]
    fn established_heartbeat_progresses_even_when_bulk_reclaims_every_ack() {
        let mut server = make(Side::Server);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 2u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };
        let heartbeat = streams.open(Dir::Uni).unwrap();
        let bulk = streams.open(Dir::Uni).unwrap();
        let mut pending = Retransmits::default();
        let mut write = |server: &mut StreamsState, id, size| {
            SendStream {
                id,
                state: server,
                conn_state: &state,
                pending: &mut pending,
            }
            .write(&vec![0; size])
        };
        for id in [heartbeat, bulk] {
            assert_eq!(
                write(&mut server, id, STARTUP_BYTES as usize),
                Ok(STARTUP_BYTES as usize)
            );
            server.received_ack_of(frame::StreamMeta {
                id,
                offsets: 0..STARTUP_BYTES,
                fin: false,
            });
        }
        let limit = server.bulk_write_limit() as usize;
        assert_eq!(write(&mut server, bulk, limit), Ok(limit));
        // Limit peer credit to exactly one more byte per ACK.
        server.max_data = server.data_sent;
        assert_eq!(write(&mut server, heartbeat, 1), Err(WriteError::Blocked));
        assert_eq!(write(&mut server, bulk, 1), Err(WriteError::Blocked));
        for n in 0..2 {
            server.received_ack_of(frame::StreamMeta {
                id: bulk,
                offsets: STARTUP_BYTES + n..STARTUP_BYTES + n + 1,
                fin: false,
            });
            server.received_max_data((server.data_sent + 2).try_into().unwrap());
            assert_eq!(server.poll(), Some(StreamEvent::Writable { id: heartbeat }));
            assert_eq!(server.poll(), Some(StreamEvent::Writable { id: bulk }));
            assert_eq!(write(&mut server, bulk, 2), Ok(1));
            assert_eq!(write(&mut server, heartbeat, 1), Ok(1));
            assert_eq!(write(&mut server, heartbeat, 1), Err(WriteError::Blocked));
            assert_eq!(write(&mut server, bulk, 1), Err(WriteError::Blocked));
        }
    }

    #[test]
    fn new_requests_leave_space_for_an_established_bulk_stream_and_reset_removes_waiter() {
        let mut server = make(Side::Server);
        server.set_send_window(64 * 1024);
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: 4u32.into(),
            ..TransportParameters::default()
        });
        let state = ConnState::Established;
        let mut pending = Retransmits::default();
        let mut streams = Streams {
            state: &mut server,
            conn_state: &state,
        };
        let bulk = streams.open(Dir::Uni).unwrap();
        let mut write = |server: &mut StreamsState, id, len| {
            SendStream {
                id,
                state: server,
                conn_state: &state,
                pending: &mut pending,
            }
            .write(&vec![0; len])
        };
        assert_eq!(write(&mut server, bulk, 32768), Ok(32768));
        server.received_ack_of(frame::StreamMeta {
            id: bulk,
            offsets: 0..32768,
            fin: false,
        });
        for bytes in [32768, 30720] {
            let id = Streams {
                state: &mut server,
                conn_state: &state,
            }
            .open(Dir::Uni)
            .unwrap();
            assert_eq!(write(&mut server, id, 32768), Ok(bytes));
        }
        let next = Streams {
            state: &mut server,
            conn_state: &state,
        }
        .open(Dir::Uni)
        .unwrap();
        assert_eq!(write(&mut server, next, 1), Err(WriteError::Blocked));
        assert_eq!(write(&mut server, bulk, 65536), Ok(2048));
        let mut stream = SendStream {
            id: next,
            state: &mut server,
            conn_state: &state,
            pending: &mut pending,
        };
        stream.reset(0u32.into()).unwrap();
        server.reset_acked(next);
        assert!(server.connection_blocked.startup.is_empty());
    }

    #[test]
    fn oldest_eligible_writer_wins_across_classes() {
        let mut queues = BlockedStreams::default();
        let a = StreamId::new(Side::Client, Dir::Uni, 0);
        let b = StreamId::new(Side::Client, Dir::Uni, 1);
        queues.bulk.insert(1, a);
        queues.startup.insert(2, b);
        assert_eq!(queues.pop(true, 1), Some(a));
        assert_eq!(queues.pop(true, 1), Some(b));
    }

    #[test]
    fn shrink_send_window() {
        let mut server = make(Side::Server);

        let initial_send_window = server.send_window;
        let smaller_send_window = server.send_window / 2;

        // Set `initial_max_data` larger than `send_window` so we're limited by local flow control
        server.set_params(&TransportParameters {
            initial_max_data: VarInt::MAX,
            initial_max_stream_data_uni: VarInt::MAX,
            initial_max_streams_uni: VarInt::from_u32(100),
            ..TransportParameters::default()
        });

        assert_eq!(server.write_limit(), initial_send_window);
        assert_eq!(server.poll(), None);

        let mut retransmits = Retransmits::default();
        let conn_state = ConnState::Established;

        let stream_id = Streams {
            state: &mut server,
            conn_state: &conn_state,
        }
        .open(Dir::Uni)
        .expect("should be able to open a stream");

        let mut stream = SendStream {
            id: stream_id,
            state: &mut server,
            pending: &mut retransmits,
            conn_state: &conn_state,
        };

        let initial_send_len = stream.state.bulk_write_limit() as usize;

        let data = vec![0xFFu8; initial_send_len];

        // Fill the original bulk allowance.
        assert_eq!(stream.write(&data), Ok(initial_send_len));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        assert_eq!(stream.state.bulk_write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Shrink our send window, assert that it's still not writable
        stream.state.set_send_window(smaller_send_window);
        assert_eq!(stream.state.write_limit(), 0);
        assert_eq!(stream.state.poll(), None);

        // Assert that data is still not accepted
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack some data, assert that writes are still not accepted due to outstanding sends
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: 0..(initial_send_len / 2) as u64,
            fin: false,
        });

        assert_eq!(stream.write(&data), Err(WriteError::Blocked));

        // Ack the rest of the data
        stream.state.received_ack_of(frame::StreamMeta {
            id: stream_id,
            offsets: (initial_send_len / 2) as u64..initial_send_len as u64,
            fin: false,
        });

        // This should generate a `Writable` event
        assert_eq!(
            stream.state.poll(),
            Some(StreamEvent::Writable { id: stream_id })
        );
        assert_eq!(stream.state.write_limit(), smaller_send_window);

        // The bulk writer can fill its portion of the smaller window.
        let available = stream.state.bulk_write_limit() as usize;
        assert_eq!(stream.write(&data), Ok(available));
        assert_eq!(stream.write(&data), Err(WriteError::Blocked));
    }
}

# quinn-proto 0.11.13, patched

This is `quinn-proto` 0.11.13 (tag `quinn-proto-0.11.13`) with the changes below, on
branch `omnip/quinn-proto-0.11.13` of this fork. omnip's root `Cargo.toml` substitutes it
through `[patch.crates-io]` by commit, so it serves quinn and rstun in every omnip and
meshieve build (desktop, Linux, iOS, Android). Show the changes with
`git diff quinn-proto-0.11.13 -- quinn-proto`.

## Delayed stream paths

With `interactive-streams`, measured RTTs of at least 60 ms enable three
bounded responses to loss in the application packet space.

* An ACK-dominated interval missing at least a third of its packet numbers
  can request ACKs every eight packets, with the reordering trigger retained.
  This requires negotiated ACK_FREQUENCY support and no explicit application
  policy. Restore the usual thresholds when the flight subsides.
* On lossy bulk receives, advertise returned credit sooner for 8–16 MiB
  windows. The limits themselves do not change. For a bidirectional stream
  in this range, a repeatedly lost offset can get one spaced copy. An ACK of
  either packet frees the stream bytes once, while loss of both requeues
  them once. The copies use ordinary packet pacing and congestion accounting.
* After a recent stream loss, a short quiet bidirectional flight can elicit
  one delayed PING. A small opening request can ride that probe again.

See `src/connection/recovery.rs`. No new stream encoding or negotiation is
required. MTU probes and the black hole detector are unchanged.

## MTU discovery under loss

In `src/connection/mtud.rs`, a later successful delivery at the same size rules
out earlier losses of that size as evidence of an MTU decrease. Track the
newest such packet in send order. Loss at the configured minimum no longer
restarts the discovery cooldown. Larger losses after the last successful
delivery still trigger the usual fallback after four suspicious bursts.

## Rate-based BBR

Measured on jmstudio ↔ la/sj (~180 ms RTT; uplink policed at ~50 Mbit/s, downlink losing
11–14% at every rate): stock BBR sent about twice the uplink's rate and lost ~50% of its
packets, which also pushed quinn's black-hole detection down to a 1200-byte MTU. Its
downlink throughput came only from the same overestimate. Seven changes:

1. **Bandwidth samples** (`src/congestion/bbr/bw_estimation.rs`). Each ACK sampled
   `min(rate between the last two sends, rate between the last two ACKs)`. Inside a GSO batch
   two sends are microseconds apart, and compressed ACKs arrive together, so samples ran many
   times the path rate and the 10-round max filter kept them. Replaced with delivery-rate
   sampling (draft-cheng-iccrg-delivery-rate-estimation): per send time, record the delivered
   count and times; on ACK, rate = bytes delivered since that send / max(send interval, ack
   interval), discarding intervals shorter than min RTT. `on_ack` supplies each packet's
   send time. After ACK and loss processing, recovery supplies the oldest outstanding send
   time so split and reordered ACKs retain their delivery snapshots. As in the
   draft, a send made while the sender was app- or flow-control-limited marks every sample
   until the bytes then in flight are delivered, and a marked sample can only raise the
   estimate: otherwise a receive window smaller than the BDP lowered it round after round.
   Send records are bounded at 4096 (one per distinct send time); when full, every other
   record is dropped, so a fast connection on a long path keeps sampling at a coarser
   resolution instead of losing the records its acknowledgements need. `bw_from_delta`
   computes in u128, as bytes × 10⁹ overflows u64 above ~18 GB.

2. **Pacing** (`src/congestion.rs`, `src/connection/pacing.rs`, `src/connection/mod.rs`).
   The pacer refilled at 1.25 × cwnd / RTT for every controller, so BBR's computed
   `pacing_rate` reached only qlog metrics and BBR was paced at its cwnd of 2 × BDP. New
   `Controller::pacing_rate() -> Option<u64>` (default `None`, so Cubic and NewReno are
   unchanged); BBR returns its pacing rate and the pacer refills at that rate, with a burst
   capacity of one 2 ms interval clamped as before. A wake-up that comes after the time the
   pacer asked for keeps the tokens of its overdue time, up to 10 ms of them and at most
   `MAX_BURST_SIZE` packets. Capped at the 2 ms capacity, every late timer cost part of the
   rate (macOS timers ran up to 6 ms late, p99; 12-14% of tokens were lost), BBR read the
   shortfall as the path's bandwidth and paced lower, which shrank the bucket further.

3. **Persistent-loss compensation** (`src/congestion/bbr/baseline_loss.rs`). With correct
   samples, BBR decays on a path with persistent random loss: a 1.25 probe delivers
   1.25 × (1 − p) of the estimate and never refreshes the max filter (the downlink above fell
   from 228 to 104 Mbit/s in 20 s). The baseline is the third-lowest per-round loss ratio over
   32 rounds; pacing rate and target cwnd are scaled by 1 / (1 − baseline), capped at 2×.
   Congestion and policers drop only above the path's rate, so the clean drain round of each
   gain cycle keeps their baseline at zero and BBR behaves as before.

4. **STARTUP exit** (`src/congestion/bbr/mod.rs`). STARTUP also ended on the first loss
   recovery, which under persistent loss is within a round or two, at a fraction of the
   path's rate. It now ends on a bandwidth plateau (three rounds under 25% growth), skipped
   while the latest sample is app-limited, as in Linux BBR; or when one round of at least
   64 packets loses 30 points more than the baseline, with the estimate reset to what that
   round delivered. The second exit is for a policer with a deep token bucket: the burst
   makes STARTUP believe ~230 Mbit/s on the ~50 Mbit/s uplink, and without it STARTUP and
   DRAIN lost 66–79% of their packets.

5. **Policer detection** (`src/congestion/bbr/policer.rs`), after Linux BBR's long-term
   bandwidth sampling. Over intervals of 4–16 rounds, two consecutive intervals with loss
   above 50/256 on top of the baseline's share, and delivery rates within 1/8 of each other,
   mean a token-bucket policer: BBR then models bandwidth as their average and cruises at a
   pacing gain of 1 for 48 rounds instead of probing into the policer's drops.

6. **min RTT before the first ProbeRTT** (`src/congestion/bbr/mod.rs`). `min_rtt` starts at
   zero and was set only when the filter had expired, which never held for the first,
   app-limited ACKs; the first non-app-limited ACK then entered ProbeRTT, restarting the
   10 s expiry, so min RTT stayed zero and the target cwnd fell back to the initial window
   for the first 10 s. Measured uploads ran at ~13 Mbit/s for that time instead of ~50. The
   first ACK starts the ProbeRTT clock. Recovery publishes its measured RTT after the
   controller's ACK callbacks. BBR keeps window-based pacing until it sees that measurement,
   then seeds its pacing rate from the initial congestion window and measured RTT. Seeding
   earlier let a small handshake ACK set a rate that delayed the first burst of responses.

7. **ProbeBW drain phase** (`src/congestion/bbr/mod.rs`). quinn's BBR (after Chromium's
   `DRAIN_TO_TARGET`) held the 0.75 phase until bytes in flight fell to bw × min_rtt. On a
   path whose RTT under load sits well above its minimum (Wi-Fi aggregation and ack delay:
   13 ms against 5 ms), in flight never fell that far, and 65-81% of ProbeBW ran at 0.75.
   Stock pacing ignored the pacing gain, so this only bit once change 2 paced at the rate.
   The phase now ends after one min RTT, or earlier once in flight reaches the BDP, as in
   Linux BBR.

   Changes 2 and 7 together, measured on jmstudio <- Mac Studio, both on Wi-Fi (raw TCP
   16.5 MB/s): the patched sender ran at 13 MB/s until the first ProbeRTT at 10 s, then
   fell to 3-4 MB/s and stayed there (3 of 3 runs). With both fixes it held 13-14 MB/s for
   the whole 30 s (3 of 3 runs), against stock 0.11.13 at 14-16 MB/s in alternated runs.

Tests: `baseline_loss::tests` (random loss sets the baseline despite an outlier round; a
clean round per cycle reads zero; small or too few rounds do not count; the cap),
`bw_estimation::tests` (GSO bursts with compressed ACKs estimate the paced rate;
short intervals discarded; app-limited samples only raise the estimate; app limitation ends
once its bytes are delivered; flow-control-limited rounds do not lower the estimate; send
records stay bounded; more sends in flight than records still sample), `policer::tests`,
`bbr::tests` (the first RTT sample sets min RTT without entering ProbeRTT, in the
connection's call order; STARTUP ends on heavy loss at the delivered rate and not on
moderate or sparse loss; a detected policer sets the model at gain 1; no pacing rate before
the first sample; the drain phase ends after one min RTT with in flight above the BDP) and
five pacer tests for rate pacing (late wake-ups keep the rate; a stale deadline credits
bounded lateness). Run them with
`cargo test -p quinn-proto --lib`.

### What the BBR changes are worth on their own (A/B, 2026-12-10)

The figures above were measured before omnip enlarged its flow-control windows and before
the fair queue below. Once both were in, stock 0.11.13 BBR and pacing came much closer.
Two builds of omnip b3ea158 were compared on jmstudio ↔ sj (~165 ms RTT, uplink policed at
~55 Mbit/s; raw TCP managed 0.1–11 Mbit/s down that night): A with this whole patch set,
B with stock BBR, `congestion.rs`, `pacing.rs` and `connection/{mod,paths}.rs` restored
from the tag, keeping only the fair queue. Average
Mbit/s over 20 s after a 5 s warm-up, two rounds each, A and B alternated:

| | 1 flow | 8 flows | 64 flows |
|---|---|---|---|
| download (sj's BBR), A | 198, 168 | 215, 221 | 216, 214 |
| download (sj's BBR), B | 182, 146 | 205, 183 | 211, 187 |
| upload (Mac's BBR), A | 54, 54 | 50, 57 | 54, 56 |
| upload (Mac's BBR), B | 52, 52 | 53, 52 | 62, 60 |

Downloads were 3–21% faster with the patches, in every cell; uploads sat at the policer
either way, with B slightly ahead at 64 flows. RTT under load was the same, except one
stock run at 183 ms against 170. The bench counts delivered bytes only, so it does not show
whether stock BBR still overshoots the policer and wastes uplink. Two rounds leave about 15%
noise. So the BBR changes are worth keeping but not essential: if an upgrade makes porting
them costly, dropping them costs about a tenth of download throughput here, not a collapse.
The fair queue and omnip's windows are what must survive. Untested: which of the
BBR changes carry the gain; A/B them one at a time before porting them all.

Rerun after change 2's late-wake credit and change 7, same bench and path, omnip b348016
built three ways: A-new with this patch set, A-old with it before those two fixes, B as
above. Steady Mbit/s over 20 s after a 5 s warm-up, two rounds, the order reversed in
the second (raw TCP managed 0.5 / 4 / 98 Mbit/s down and 35-55 up that evening):

| | 1 flow | 8 flows | 64 flows |
|---|---|---|---|
| download, A-new | 192, 238 | 220, 217 | 212, 238 |
| download, A-old | 243, 249 | 215, 214 | 199, 212 |
| download, B | 194, 214 | 205, 217 | 191, 233 |
| upload, A-new | 54, 54 | 57, 54 | 58, 54 |
| upload, A-old | 55, 53 | 54, 56 | 50, 54 |
| upload, B | 55, 54 | 55, 52 | 55, 54 |

The 1-flow download gap looked like a cost of the fixes, so it got seven more
alternated rounds: over nine pairs A-old won six and A-new three, means 245 against 231
with each spanning about 60 (A-old 200-263, A-new 181-262). Builds with only one of the
two fixes ran level with or above A-old in two of three rounds. The fixes cost nothing
measurable here; uploads stay at the policer.

## Blocked writers keep their place

`src/connection/streams/{state,mod,send}.rs`. Streams whose write failed on
connection-level flow control or the send window waited in a stack, and the driver wakes
every waiter when credit frees, so whichever task runs first takes it. A bulk writer that
re-blocks on every write stayed on top, and a stream blocked beneath it could wait
indefinitely: on jmstudio ↔ sj a single download starved rstun's heartbeat reply past its
20 s timeout, closing the connection mid-transfer, and with many flows some stalled for
over 5 s. A plain FIFO is not enough: the winner re-blocks before the losers fail and is
requeued ahead of them. The queue is now keyed by when each stream began waiting, and a
stream keeps that position until it writes. Still a stack in 0.11.19. Tests:
`freed_credit_wakes_the_longest_blocked_stream_first`,
`a_stream_reset_while_queued_does_not_take_its_turn`.

### Send credit for short writes

Waking writers in order still lets a busy task take freshly acknowledged credit
before a new task runs. On a simulated 25 Mbps path with 160 ms RTT and 3% loss,
the first 16 KiB response write waited up to 1.02 s during four bulk downloads.
The local send window now keeps 1/32 of its bytes, capped at 256 KiB per
connection, available to writes whose requested length plus the stream's
outstanding data fits within 32 KiB. A larger write moves the entire flight
to the bulk class. A fully acknowledged heartbeat can use short credit again.
Each class leaves the same minimum share for the other. The driver wakes the
oldest eligible writer. ACK, reset and rejected 0-RTT release local credit.
The peer's connection and stream flow-control limits apply to every write.

The regression test
`new_streams_share_reserved_credit_while_a_bulk_writer_is_blocked` fills the
bulk and reserved portions of the window, then acknowledges eight bytes and
checks which stream can use them.

### Concurrent bulk writers and short responses

The optional `interactive-streams` feature on `quinn` enables two changes.
The async driver reserves up to 16 KiB before waking competing writers.
When a bulk writer qualifies, an older eligible short writer gets the first
turn. Both classes can use only the surplus while another stream holds the
grant. This preserves progress even when the peer adds one byte at a time.
The reservation charges shared credit for new bytes and bulk credit for
any short flight being promoted. Promotions that no longer fit keep their
place until enough credit returns. An unused grant expires after 2 ms
and all eligible waiters can run, even if the UDP socket remains unwritable.

Writers with at least 16 KiB already queued for transmission keep their
ordinary wake order for bulk writes. The oldest eligible writer below that level can claim
the grant, which keeps a writer with an empty buffer from missing repeated
opportunities to put data on the wire.

With fair queuing enabled, streams of the same application priority share
transmission opportunities in two groups. When both have data pending, up
to three STREAM frames from the first 32 KiB of a stream may precede one
frame from established data. A lost range below that offset can rejoin the
prefix group. Explicit priority and the write ordering configured by
`send_fairness(false)` take precedence.

## Upgrading: what 0.11.19 taught us (tried and rejected, 2026-12-10)

These patches were ported to quinn 0.11.12 / quinn-proto 0.11.19 / quinn-udp 0.5.16 on
branch `omnip/quinn-0.11.19` of the quinn fork (`~/dev/github/quinn-0.11.19`): d74850ad is
this patch set, cherry-picked from a commit on tag `quinn-proto-0.11.13`; aa2d6ea9,
f02456dd and 3b58bddb add the assembler fix below. The upgrade alone broke no test in
quinn, rstun or omnip, but it lost throughput on jmstudio ↔ sj, so omnip stays on 0.11.13.

Porting: crates.io sources match the fork's `quinn-proto-<version>` tags, so cherry-pick
this branch's commits onto the new tag for a real 3-way merge.
0.11.19 conflicted only in `bbr/mod.rs` (upstream switched the RNG to `Pcg32`) and
`streams/{mod,send}.rs` (upstream's `data_blocked_limit` sits beside our fair queue; keep
both). Upstream's `paths::tests::reset_refreshes_pacer_budget` needs `None` for our `rate`
argument to `Pacer::delay`.

Two upstream changes hurt a lossy, long-RTT path, and any later upgrade must handle both:

1. **Send window counts retained bytes** (abca0089, "budget send windows against retained
   storage"). Acknowledged data still held behind a loss hole now counts against
   `send_window`. At ~10% loss our 8M window let sj keep far less in flight: downloads fell
   from ~200 to 53–113 Mbit/s. Not a leak but honest accounting: 0.11.13 at "8M" really
   held 53–70 MB on sj, the same as 0.11.19 at 32M (50–58 MB). Raise the desktop/server
   send window by about 4× to compare at equal memory; mobile can stay at 8M, since phone
   uploads are policed at ~55 Mbit/s.
2. **"Too many gaps in assembler"** (7c1970f1, 499dba84, b8261699). A stream holding more
   than 1024 disjoint spans after compaction closes the whole connection. Loss holes from
   honest traffic exceed that: with a 32M send window every download died within 2 s.
   Past 2048 spans it also compacted on every frame, though holes cannot be compacted away.
   Upstream main still has the cap. The fork's fix (aa2d6ea9 and 3b58bddb, independently
   reviewed) rejects past 1024 spans only when they average under 512 bytes, and scales
   the compaction trigger with the buffered data; upstream's gap-flood tests still reject.
   Worth proposing upstream.

Even with both handled, 0.11.19 trailed at 8 and 64 flows (Mbit/s, sj downloads, two
rounds each, A/B alternated on the same path):

| | 1 flow | 8 flows | 64 flows |
|---|---|---|---|
| desktop, 0.11.13 at 8M | 180–192 | 202–208 | 198–214 |
| desktop, 0.11.19 at 32M | 196–197 | 125–173 | 174–195 |
| desktop, 0.11.19 at 48M | 173–174 | 151–166 | 164 |
| iOS simulator, 0.11.13 at 8M | 117–125 | 206–212 | 191–211 |
| iOS simulator, 0.11.19 at 32M | 101–126 | 168–171 | 144–156 |

The remaining loss is undiagnosed. Suspects, untested: abca0089 counting a whole retained
write (rstun writes 32–64K chunks) until every byte of it is acknowledged; 3c0adcc0 and
948cb98f (send-buffer release on reset/stop); the DATA_BLOCKED and STREAM_DATA_BLOCKED
frames now sent while blocked (a5015e25, ad448342); 73e168d9 (pacer reset with the path).
Bisecting those commits with the bench below is the next step.

Checks for an upgrade attempt, all of which ran clean on 0.11.19:
- quinn: upstream's macOS CI steps (build, tests, `--ignored stress`, quinn-udp with
  `fast-apple-datapath`, benches, clippy, fmt; `--all-features` needs cmake for
  `aws-lc-fips-sys`, so check every feature but fips). quinn-udp 0.5.16's
  `recv_single_skips_truncated_datagrams` fails on this macOS on the pristine tag too.
- omnip with only the lockfile bumped, then with the patches: everything in
  `.github/workflows/ci.yml` that runs on macOS, plus `cargo check --target
  aarch64-apple-ios --lib` with and without `--features ios-tun`; rstun's tests.
- The proxy-bench A/B on sj, desktop and iOS simulator, 1/8/64 flows, both directions,
  alternating old and new builds, with sj's send window swept through `s:` config flags.
  Keep bench binaries outside cargo target dirs, which the build cache's cleanup deletes.

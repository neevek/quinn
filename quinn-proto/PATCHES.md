# quinn-proto 0.11.13, patched

This is `quinn-proto` 0.11.13 (tag `quinn-proto-0.11.13`) with the changes below, on
branch `omnip/quinn-proto-0.11.13` of this fork. omnip's root `Cargo.toml` substitutes it
through `[patch.crates-io]` by commit, so it serves quinn and rstun in every omnip and
meshieve build (desktop, Linux, iOS, Android). Show the changes with
`git diff quinn-proto-0.11.13 -- quinn-proto`.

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

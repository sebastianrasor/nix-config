//! `BBRv1` congestion controller for QUIC tunnels operating under random WAN packet loss.
//!
//! Tracks windowed delivery-rate maxima and minimum RTT without slashing cwnd on
//! isolated random loss, and preserves bandwidth estimates across app-limited idle periods.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use noq_proto::RttEstimator;
use noq_proto::congestion::{Controller, ControllerFactory, ControllerMetrics};

/// RFC 9000 minimum datagram size guaranteed on all paths.
const MIN_DATAGRAM_SIZE: u64 = 1200;

/// RFC 9000 maximum UDP payload size for QUIC datagrams.
const MAX_DATAGRAM_SIZE: u64 = 65_527;

/// RFC 9002 recommended initial congestion window (10 packets capped near 14.7 KB).
const DEFAULT_INITIAL_WINDOW: u64 = 14_720;

/// Minimum pipelining cwnd in packets to tolerate delayed ACKs.
const MIN_PIPE_CWND_PACKETS: u64 = 4;

/// `BBRv1` startup gain (`2 / ln(2)`) allowing the window to double every round trip.
const HIGH_GAIN: f64 = 2.885;

/// `BBRv1` drain pacing gain (`1 / HIGH_GAIN`) to empty the startup queue within one RTT.
const DRAIN_PACING_GAIN: f64 = 1.0 / HIGH_GAIN;

/// Steady-state cwnd multiplier in `ProbeBw` to absorb delayed ACKs and aggregation.
const STEADY_CWND_GAIN: f64 = 2.0;

/// Eight-phase `ProbeBw` pacing gain cycle (probe up, drain, then six cruise phases).
const PACING_GAIN_CYCLE: [f64; 8] = [1.25, 0.75, 1.0, 1.0, 1.0, 1.0, 1.0, 1.0];

/// Static 1% discount on target pacing rate to avoid standing queues at the bottleneck.
const PACING_MARGIN: f64 = 0.99;

/// Minimum round-over-round delivery-rate growth ratio required to remain in `Startup`.
const FULL_BW_GROWTH: f64 = 1.25;

/// Consecutive non-app-limited rounds without [`FULL_BW_GROWTH`] before exiting `Startup`.
const FULL_BW_ROUNDS: u64 = 3;

/// Active packet-timed rounds retained by the bandwidth max filter.
const BW_FILTER_WINDOW: u64 = 10;

/// Packet-timed rounds retained by the ACK-aggregation estimator.
const EXTRA_ACKED_FILTER_WINDOW: u64 = 10;

/// Minimum RTT expiration window before refreshing baseline propagation delay.
const MIN_RTT_WINDOW: Duration = Duration::from_secs(10);

/// Duration spent at `min_pipe_cwnd` during active `ProbeRtt` measurements.
const PROBE_RTT_DURATION: Duration = Duration::from_millis(200);

/// Maximum `Drain` duration in rounds if in-flight bytes remain above BDP.
const MAX_DRAIN_ROUNDS: u64 = 3;

/// Upper bound on BBR send quantum (64 KiB) to amortize GSO batches without burstiness.
const HIGH_PACE_MAX_QUANTUM: u64 = 64 * 1024;

/// Hard cap on tracked unacknowledged packets to bound memory during extreme reordering.
const MAX_TRACKED_PACKETS: usize = 4096;

/// Rounds after which an unacknowledged tracked packet is evicted as stale.
const STALE_PACKET_ROUNDS: u64 = 10;

/// Initial nominal RTT assumption (1 ms) used only until the first delivery-rate sample.
const INITIAL_NOMINAL_RTT_SECS: f64 = 0.001;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Startup,
    Drain,
    ProbeBw {
        cycle_idx: usize,
    },
    ProbeRtt {
        done_stamp: Option<Instant>,
        round_done: bool,
    },
}

#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    value: u64,
    time: u64,
}

/// Kathleen Nichols 3-sample sliding windowed maximum filter.
#[derive(Debug, Clone)]
struct WindowedMax {
    window: u64,
    samples: [Sample; 3],
}

impl WindowedMax {
    const fn new(window: u64) -> Self {
        Self {
            window,
            samples: [Sample { value: 0, time: 0 }; 3],
        }
    }

    const fn get(&self) -> u64 {
        self.samples[0].value
    }

    const fn reset(&mut self, value: u64, time: u64) {
        self.samples = [Sample { value, time }; 3];
    }

    const fn update(&mut self, value: u64, time: u64) {
        let sample = Sample { value, time };
        if self.samples[0].value == 0 || time.saturating_sub(self.samples[2].time) > self.window {
            self.reset(value, time);
            return;
        }
        if value >= self.samples[0].value {
            self.reset(value, time);
            return;
        }
        if value >= self.samples[1].value {
            self.samples[1] = sample;
            self.samples[2] = sample;
        } else if value >= self.samples[2].value {
            self.samples[2] = sample;
        }

        if time.saturating_sub(self.samples[0].time) > self.window {
            self.samples[0] = self.samples[1];
            self.samples[1] = self.samples[2];
            self.samples[2] = sample;
            if time.saturating_sub(self.samples[0].time) > self.window {
                self.samples[0] = self.samples[1];
                self.samples[1] = self.samples[2];
                self.samples[2] = sample;
            }
        } else if self.samples[1].time == self.samples[0].time
            && time.saturating_sub(self.samples[1].time) > self.window / 4
        {
            self.samples[1] = sample;
            self.samples[2] = sample;
        } else if self.samples[2].time == self.samples[1].time
            && time.saturating_sub(self.samples[2].time) > self.window / 2
        {
            self.samples[2] = sample;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct SentPacket {
    pn: u64,
    send_time: Instant,
    delivered: u64,
    delivered_time: Instant,
    first_send_time: Instant,
    is_app_limited: bool,
    round: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct AckBatch {
    newly_acked: u64,
    newest: Option<SentPacket>,
    min_rtt_sample: Option<Duration>,
}

/// Configuration for [`Bbr`].
#[derive(Debug, Clone)]
pub struct BbrConfig {
    initial_window: u64,
}

impl BbrConfig {
    /// Override the initial congestion window in bytes.
    pub const fn initial_window(&mut self, value: u64) -> &mut Self {
        self.initial_window = value;
        self
    }
}

impl Default for BbrConfig {
    fn default() -> Self {
        Self {
            initial_window: DEFAULT_INITIAL_WINDOW
                .clamp(2 * MIN_DATAGRAM_SIZE, 10 * MIN_DATAGRAM_SIZE),
        }
    }
}

impl ControllerFactory for BbrConfig {
    fn build(self: Arc<Self>, _now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Bbr::new(self.initial_window, current_mtu))
    }
}

/// `BBRv1` congestion controller implementing `noq_proto::congestion::Controller`.
#[derive(Debug, Clone)]
pub struct Bbr {
    smss: u64,
    initial_cwnd: u64,
    cwnd: u64,
    prior_cwnd: u64,
    mode: Mode,
    pacing_gain: f64,
    cwnd_gain: f64,
    pacing_rate: f64,
    send_quantum: u64,

    delivered: u64,
    delivered_time: Option<Instant>,
    first_send_time: Option<Instant>,
    in_flight: u64,
    app_limited_end: u64,
    idle_restart: bool,

    round_count: u64,
    bw_round: u64,
    next_round_delivered: u64,
    drain_start_round: u64,

    max_bw_filter: WindowedMax,
    full_bw: u64,
    full_bw_count: u64,
    full_bw_reached: bool,

    extra_acked_filter: WindowedMax,
    extra_acked_interval_start: Option<Instant>,
    extra_acked_delivered: u64,
    extra_acked: u64,

    min_rtt: Duration,
    min_rtt_stamp: Option<Instant>,
    cycle_stamp: Option<Instant>,
    had_loss_this_cycle: bool,

    sent_packets: VecDeque<SentPacket>,
    ack_batch: AckBatch,
}

impl Bbr {
    fn new(initial_window: u64, current_mtu: u16) -> Self {
        let smss = clamp_smss(current_mtu);
        let initial_cwnd = initial_window.max(MIN_PIPE_CWND_PACKETS * smss);
        let nominal_bw = u64_to_f64(initial_cwnd) / INITIAL_NOMINAL_RTT_SECS;
        Self {
            smss,
            initial_cwnd,
            cwnd: initial_cwnd,
            prior_cwnd: initial_cwnd,
            mode: Mode::Startup,
            pacing_gain: HIGH_GAIN,
            cwnd_gain: HIGH_GAIN,
            pacing_rate: HIGH_GAIN * nominal_bw,
            send_quantum: 2 * smss,

            delivered: 0,
            delivered_time: None,
            first_send_time: None,
            in_flight: 0,
            app_limited_end: 0,
            idle_restart: false,

            round_count: 0,
            bw_round: 0,
            next_round_delivered: 0,
            drain_start_round: 0,

            max_bw_filter: WindowedMax::new(BW_FILTER_WINDOW),
            full_bw: 0,
            full_bw_count: 0,
            full_bw_reached: false,

            extra_acked_filter: WindowedMax::new(EXTRA_ACKED_FILTER_WINDOW),
            extra_acked_interval_start: None,
            extra_acked_delivered: 0,
            extra_acked: 0,

            min_rtt: Duration::MAX,
            min_rtt_stamp: None,
            cycle_stamp: None,
            had_loss_this_cycle: false,

            sent_packets: VecDeque::new(),
            ack_batch: AckBatch::default(),
        }
    }

    const fn min_pipe_cwnd(&self) -> u64 {
        MIN_PIPE_CWND_PACKETS * self.smss
    }

    const fn max_bw(&self) -> u64 {
        self.max_bw_filter.get()
    }

    fn inflight(&self, gain: f64) -> u64 {
        let bdp = self.bdp();
        let scaled = f64_to_u64(u64_to_f64(bdp) * gain);
        let with_quantum = scaled.saturating_add(3 * self.smss);
        let with_probe = if matches!(self.mode, Mode::ProbeBw { cycle_idx: 0 }) {
            with_quantum.saturating_add(2 * self.smss)
        } else {
            with_quantum
        };
        with_probe.max(self.min_pipe_cwnd())
    }

    fn bdp(&self) -> u64 {
        if self.min_rtt == Duration::MAX {
            return self.initial_cwnd;
        }
        bytes_for_duration(self.max_bw(), self.min_rtt)
    }

    fn handle_restart_from_idle(&mut self, now: Instant) {
        if self.in_flight == 0 && self.app_limited_end != 0 {
            self.idle_restart = true;
            self.extra_acked_interval_start = Some(now);
            if matches!(self.mode, Mode::ProbeBw { .. }) {
                self.set_pacing_rate_with_gain(1.0);
            }
        }
    }

    fn update_bw(&mut self, packet: SentPacket, rs_delivered: u64, interval: Duration) -> bool {
        let round_start = packet.delivered >= self.next_round_delivered;
        if round_start {
            self.next_round_delivered = self.delivered;
            self.round_count = self.round_count.saturating_add(1);
            if !packet.is_app_limited {
                self.bw_round = self.bw_round.saturating_add(1);
            }
        }

        let min_rtt_valid = self.min_rtt == Duration::MAX || interval >= self.min_rtt;
        if !interval.is_zero() && min_rtt_valid {
            let bw_bps = f64_to_u64(u64_to_f64(rs_delivered) / interval.as_secs_f64());
            if !packet.is_app_limited || bw_bps >= self.max_bw() {
                self.max_bw_filter.update(bw_bps, self.bw_round);
            }
        }
        round_start
    }

    fn update_ack_aggregation(&mut self, now: Instant, newly_acked: u64) {
        let interval = self
            .extra_acked_interval_start
            .map_or(Duration::ZERO, |start| now.saturating_duration_since(start));
        let mut expected = bytes_for_duration(self.max_bw(), interval);
        if self.extra_acked_delivered <= expected {
            self.extra_acked_delivered = 0;
            self.extra_acked_interval_start = Some(now);
            expected = 0;
        }
        self.extra_acked_delivered = self.extra_acked_delivered.saturating_add(newly_acked);
        let extra = self
            .extra_acked_delivered
            .saturating_sub(expected)
            .min(self.cwnd);
        if self.full_bw_reached {
            self.extra_acked_filter.update(extra, self.round_count);
            self.extra_acked = self.extra_acked_filter.get();
        } else {
            self.extra_acked = extra;
        }
    }

    fn check_full_bw_reached(&mut self, round_start: bool, is_app_limited: bool) {
        if self.full_bw_reached || !round_start || is_app_limited {
            return;
        }
        let max_bw = self.max_bw();
        if u64_to_f64(max_bw) >= u64_to_f64(self.full_bw) * FULL_BW_GROWTH {
            self.full_bw = max_bw;
            self.full_bw_count = 0;
            return;
        }
        self.full_bw_count = self.full_bw_count.saturating_add(1);
        if self.full_bw_count >= FULL_BW_ROUNDS {
            self.full_bw_reached = true;
        }
    }

    fn update_mode(&mut self, now: Instant, prior_in_flight: u64, round_start: bool) {
        match self.mode {
            Mode::Startup => {
                if self.full_bw_reached {
                    self.mode = Mode::Drain;
                    self.pacing_gain = DRAIN_PACING_GAIN;
                    self.cwnd_gain = HIGH_GAIN;
                    self.drain_start_round = self.round_count;
                }
            }
            Mode::Drain => {
                let drained = self.in_flight <= self.inflight(1.0);
                let timed_out = self.round_count >= self.drain_start_round + MAX_DRAIN_ROUNDS;
                if drained || timed_out {
                    self.enter_probe_bw(now);
                }
            }
            Mode::ProbeBw { cycle_idx } => {
                if self.is_next_cycle_phase(now, prior_in_flight, cycle_idx) {
                    let next_idx = (cycle_idx + 1) % PACING_GAIN_CYCLE.len();
                    self.mode = Mode::ProbeBw {
                        cycle_idx: next_idx,
                    };
                    self.pacing_gain = PACING_GAIN_CYCLE[next_idx];
                    self.cwnd_gain = STEADY_CWND_GAIN;
                    self.cycle_stamp = Some(now);
                    self.had_loss_this_cycle = false;
                }
            }
            Mode::ProbeRtt {
                mut done_stamp,
                mut round_done,
            } => {
                let min_cwnd = self.min_pipe_cwnd();
                if done_stamp.is_none() && self.in_flight <= min_cwnd {
                    done_stamp = Some(now + PROBE_RTT_DURATION);
                    round_done = false;
                    self.next_round_delivered = self.delivered;
                    self.mode = Mode::ProbeRtt {
                        done_stamp,
                        round_done,
                    };
                } else if let Some(done_at) = done_stamp {
                    if round_start {
                        round_done = true;
                    }
                    if round_done && now >= done_at {
                        self.min_rtt_stamp = Some(now);
                        self.cwnd = self.cwnd.max(self.prior_cwnd);
                        if self.full_bw_reached {
                            self.enter_probe_bw(now);
                        } else {
                            self.enter_startup();
                        }
                    } else {
                        self.mode = Mode::ProbeRtt {
                            done_stamp,
                            round_done,
                        };
                    }
                }
            }
        }
    }

    fn is_next_cycle_phase(&self, now: Instant, prior_in_flight: u64, cycle_idx: usize) -> bool {
        let Some(stamp) = self.cycle_stamp else {
            return true;
        };
        let is_full_length = now.saturating_duration_since(stamp) > self.min_rtt;
        let gain = PACING_GAIN_CYCLE[cycle_idx];
        if (gain - 1.0).abs() < f64::EPSILON {
            is_full_length
        } else if gain > 1.0 {
            is_full_length && (self.had_loss_this_cycle || prior_in_flight >= self.inflight(gain))
        } else {
            is_full_length || prior_in_flight <= self.inflight(1.0)
        }
    }

    const fn enter_startup(&mut self) {
        self.mode = Mode::Startup;
        self.pacing_gain = HIGH_GAIN;
        self.cwnd_gain = HIGH_GAIN;
    }

    const fn enter_probe_bw(&mut self, now: Instant) {
        self.mode = Mode::ProbeBw { cycle_idx: 0 };
        self.pacing_gain = PACING_GAIN_CYCLE[0];
        self.cwnd_gain = STEADY_CWND_GAIN;
        self.cycle_stamp = Some(now);
        self.had_loss_this_cycle = false;
    }

    fn update_min_rtt(&mut self, now: Instant, rtt_sample: Duration) {
        // An unset stamp initializes `min_rtt` on the first ACK without triggering `ProbeRtt`.
        let expired = self
            .min_rtt_stamp
            .is_some_and(|stamp| now.saturating_duration_since(stamp) > MIN_RTT_WINDOW);
        if self.min_rtt_stamp.is_none() || expired || rtt_sample <= self.min_rtt {
            self.min_rtt = rtt_sample;
            self.min_rtt_stamp = Some(now);
        }

        if expired && !matches!(self.mode, Mode::ProbeRtt { .. }) && self.min_rtt != Duration::MAX {
            if self.idle_restart {
                // Idle gaps naturally drain queues, so refresh the timestamp without a 200 ms stall.
                self.min_rtt_stamp = Some(now);
            } else {
                self.prior_cwnd = self.prior_cwnd.max(self.cwnd);
                self.mode = Mode::ProbeRtt {
                    done_stamp: None,
                    round_done: false,
                };
                self.pacing_gain = 1.0;
                self.cwnd_gain = 1.0;
            }
        }
        self.idle_restart = false;
    }

    fn set_pacing_rate_with_gain(&mut self, gain: f64) {
        let max_bw = self.max_bw();
        if max_bw == 0 {
            return;
        }
        let min_rate = u64_to_f64(self.min_pipe_cwnd());
        let rate = (gain * u64_to_f64(max_bw) * PACING_MARGIN).max(min_rate);
        if self.full_bw_reached || rate > self.pacing_rate {
            self.pacing_rate = rate;
        }
    }

    fn set_send_quantum(&mut self) {
        let raw = f64_to_u64(self.pacing_rate * INITIAL_NOMINAL_RTT_SECS);
        self.send_quantum = raw.clamp(2 * self.smss, HIGH_PACE_MAX_QUANTUM);
    }

    fn set_cwnd(&mut self, newly_acked: u64) {
        let min_cwnd = self.min_pipe_cwnd();
        let target = self
            .inflight(self.cwnd_gain)
            .saturating_add(self.extra_acked);
        if self.full_bw_reached {
            self.cwnd = self.cwnd.saturating_add(newly_acked).min(target);
        } else if self.cwnd < target || self.delivered < self.initial_cwnd {
            self.cwnd = self.cwnd.saturating_add(newly_acked);
        }
        self.cwnd = self.cwnd.max(min_cwnd);
        if matches!(self.mode, Mode::ProbeRtt { .. }) {
            self.cwnd = self.cwnd.min(min_cwnd);
        }
    }

    fn record_ack(&mut self, now: Instant, sent: Instant, bytes: u64, pn: u64) {
        self.delivered = self.delivered.saturating_add(bytes);
        self.delivered_time = Some(now);
        self.ack_batch.newly_acked = self.ack_batch.newly_acked.saturating_add(bytes);
        let rtt_sample = now.saturating_duration_since(sent);
        self.ack_batch.min_rtt_sample = Some(
            self.ack_batch
                .min_rtt_sample
                .map_or(rtt_sample, |prev| prev.min(rtt_sample)),
        );

        // Match `(pn, send_time)` rather than `pn` alone because `Controller` does not
        // receive `SpaceKind`, so Initial, Handshake, and Data packet numbers overlap at 0..N.
        if let Some(pos) = self
            .sent_packets
            .iter()
            .position(|p| p.pn == pn && p.send_time == sent)
            && let Some(pkt) = self.sent_packets.remove(pos)
        {
            let is_newer = self
                .ack_batch
                .newest
                .is_none_or(|prev| (pkt.send_time, pkt.pn) >= (prev.send_time, prev.pn));
            if is_newer {
                self.ack_batch.newest = Some(pkt);
                self.first_send_time = Some(pkt.send_time);
            }
        }
    }

    fn prune_stale_packets(&mut self) {
        let round = self.round_count;
        while let Some(front) = self.sent_packets.front() {
            if round.saturating_sub(front.round) > STALE_PACKET_ROUNDS {
                self.sent_packets.pop_front();
            } else {
                break;
            }
        }
        while self.sent_packets.len() > MAX_TRACKED_PACKETS {
            self.sent_packets.pop_front();
        }
    }
}

impl Controller for Bbr {
    fn on_packet_sent(&mut self, now: Instant, bytes: u16, pn: u64) {
        self.handle_restart_from_idle(now);
        if self.in_flight == 0 {
            self.first_send_time = Some(now);
            self.delivered_time = Some(now);
        }
        self.in_flight = self.in_flight.saturating_add(u64::from(bytes));
        self.sent_packets.push_back(SentPacket {
            pn,
            send_time: now,
            delivered: self.delivered,
            delivered_time: self.delivered_time.unwrap_or(now),
            first_send_time: self.first_send_time.unwrap_or(now),
            is_app_limited: self.app_limited_end != 0,
            round: self.round_count,
        });
        while self.sent_packets.len() > MAX_TRACKED_PACKETS {
            self.sent_packets.pop_front();
        }
    }

    fn on_ack(
        &mut self,
        now: Instant,
        sent: Instant,
        bytes: u64,
        pn: u64,
        _app_limited: bool,
        _rtt: &RttEstimator,
    ) {
        self.record_ack(now, sent, bytes, pn);
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        in_flight: u64,
        app_limited: bool,
        largest_packet_num_acked: Option<u64>,
    ) {
        let batch = std::mem::take(&mut self.ack_batch);
        let prior_in_flight = in_flight.saturating_add(batch.newly_acked);
        self.in_flight = in_flight;
        self.prune_stale_packets();

        // Update app-limited marking with two independent checks so an ACK that ends a
        // previous app-limited phase immediately re-marks the connection if it is still idle.
        if self.app_limited_end != 0 && self.delivered > self.app_limited_end {
            self.app_limited_end = 0;
        }
        if app_limited {
            self.app_limited_end = self.delivered.saturating_add(in_flight).max(1);
        }

        if largest_packet_num_acked.is_none() || batch.newly_acked == 0 {
            return;
        }

        let Some(packet) = batch.newest else {
            return;
        };

        let send_elapsed = packet
            .send_time
            .saturating_duration_since(packet.first_send_time);
        let ack_elapsed = now.saturating_duration_since(packet.delivered_time);
        let interval = send_elapsed.max(ack_elapsed);
        let rs_delivered = self.delivered.saturating_sub(packet.delivered);

        if let Some(rtt_sample) = batch.min_rtt_sample {
            self.update_min_rtt(now, rtt_sample);
        }
        let round_start = self.update_bw(packet, rs_delivered, interval);
        self.update_ack_aggregation(now, batch.newly_acked);
        self.check_full_bw_reached(round_start, packet.is_app_limited);
        self.update_mode(now, prior_in_flight, round_start);
        self.set_pacing_rate_with_gain(self.pacing_gain);
        self.set_send_quantum();
        self.set_cwnd(batch.newly_acked);
    }

    fn on_congestion_event(
        &mut self,
        _now: Instant,
        _sent: Instant,
        is_persistent_congestion: bool,
        _is_ecn: bool,
        _lost_bytes: u64,
        _largest_lost_pn: u64,
    ) {
        self.had_loss_this_cycle = true;
        if is_persistent_congestion {
            let min_cwnd = self.min_pipe_cwnd();
            self.cwnd = min_cwnd;
            self.prior_cwnd = min_cwnd;
            self.full_bw = 0;
            self.full_bw_count = 0;
            self.full_bw_reached = false;
            self.max_bw_filter.reset(0, self.bw_round);
            self.extra_acked_filter.reset(0, self.round_count);
            self.extra_acked = 0;
            self.enter_startup();
        }
    }

    fn on_packet_lost(&mut self, lost_bytes: u16, _pn: u64, _now: Instant) {
        self.in_flight = self.in_flight.saturating_sub(u64::from(lost_bytes));
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.smss = clamp_smss(new_mtu);
        self.cwnd = self.cwnd.max(self.min_pipe_cwnd());
        self.set_send_quantum();
    }

    fn window(&self) -> u64 {
        self.cwnd
    }

    fn metrics(&self) -> ControllerMetrics {
        let mut metrics = ControllerMetrics::default();
        metrics.congestion_window = self.cwnd;
        metrics.pacing_rate = Some(f64_to_u64(self.pacing_rate));
        metrics.send_quantum = Some(self.send_quantum);
        metrics.bandwidth_estimate = (self.max_bw() > 0).then_some(self.max_bw().saturating_mul(8));
        metrics
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        self.initial_cwnd
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

fn clamp_smss(mtu: u16) -> u64 {
    u64::from(mtu).clamp(MIN_DATAGRAM_SIZE, MAX_DATAGRAM_SIZE)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "bandwidth and byte estimates fit comfortably within f64 dynamic range"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "callers clamp inputs to non-negative values and saturate on overflow"
)]
fn f64_to_u64(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else if value >= u64_to_f64(u64::MAX) {
        u64::MAX
    } else {
        value.round() as u64
    }
}

fn bytes_for_duration(bytes_per_sec: u64, duration: Duration) -> u64 {
    f64_to_u64(u64_to_f64(bytes_per_sec) * duration.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSS: u16 = 1200;
    const RTT: Duration = Duration::from_millis(18);

    fn make_bbr() -> Bbr {
        Bbr::new(DEFAULT_INITIAL_WINDOW, MSS)
    }

    fn drive_bulk_round(
        bbr: &mut Bbr,
        start: Instant,
        pn: &mut u64,
        bytes_per_rtt: u64,
        loss_every: Option<u64>,
    ) -> Instant {
        let count = bytes_per_rtt.div_ceil(u64::from(MSS));
        let mut sent_info = Vec::with_capacity(usize::try_from(count).unwrap_or(0));

        for _ in 0..count {
            let cur_pn = *pn;
            *pn += 1;
            bbr.on_packet_sent(start, MSS, cur_pn);
            sent_info.push((cur_pn, start));
        }

        let ack_time = start + RTT;
        let mut in_flight = u64::from(MSS) * count;
        let mut last_acked = None;
        for (idx, (cur_pn, send_time)) in sent_info.into_iter().enumerate() {
            let lost = loss_every.is_some_and(|n| (idx as u64 + 1).is_multiple_of(n));
            in_flight = in_flight.saturating_sub(u64::from(MSS));
            if lost {
                bbr.on_packet_lost(MSS, cur_pn, ack_time);
                bbr.on_congestion_event(ack_time, send_time, false, false, u64::from(MSS), cur_pn);
            } else {
                bbr.record_ack(ack_time, send_time, u64::from(MSS), cur_pn);
                last_acked = Some(cur_pn);
            }
        }
        bbr.on_end_acks(ack_time, in_flight, false, last_acked);
        ack_time
    }

    #[test]
    fn startup_ramps_and_exits_to_drain_and_probe_bw() {
        let mut bbr = make_bbr();
        let mut now = Instant::now();
        let mut pn = 0;

        // Constant 10 MB/s pipe (~180 KB per 18 ms RTT) saturates Startup and transitions cleanly.
        for _ in 0..12 {
            now = drive_bulk_round(&mut bbr, now, &mut pn, 180_000, None);
        }

        assert!(bbr.full_bw_reached, "expected Startup to detect plateau");
        assert!(matches!(bbr.mode, Mode::ProbeBw { .. }));
        assert!(
            bbr.max_bw() >= 7_000_000,
            "expected max_bw near 10 MB/s, got {}",
            bbr.max_bw()
        );
    }

    #[test]
    fn app_limited_idle_pings_never_exit_startup_or_poison_max_bw() {
        let mut bbr = make_bbr();
        let mut now = Instant::now();
        let mut pn = 0;

        // Simulate 30 sparse app-limited /derp/latency-check pings on a cold connection.
        for _ in 0..30 {
            let cur_pn = pn;
            pn += 1;
            let sent = now;
            bbr.on_packet_sent(sent, 128, cur_pn);
            now += RTT;
            bbr.record_ack(now, sent, 128, cur_pn);
            bbr.on_end_acks(now, 0, true, Some(cur_pn));
            assert_ne!(bbr.app_limited_end, 0, "app-limited flag must remain set");
            now += Duration::from_millis(82);
        }
        assert_eq!(bbr.mode, Mode::Startup);
        assert!(!bbr.full_bw_reached);

        // Ramp up a real bulk transfer and measure bandwidth.
        for _ in 0..10 {
            now = drive_bulk_round(&mut bbr, now, &mut pn, 180_000, None);
        }
        let measured_bw = bbr.max_bw();
        assert!(
            measured_bw >= 7_000_000,
            "expected bulk max_bw >= 7 MB/s, got {measured_bw}"
        );

        // 30 more idle pings must not evict the measured max_bw.
        for _ in 0..30 {
            let cur_pn = pn;
            pn += 1;
            let sent = now;
            bbr.on_packet_sent(sent, 128, cur_pn);
            now += RTT;
            bbr.record_ack(now, sent, 128, cur_pn);
            bbr.on_end_acks(now, 0, true, Some(cur_pn));
            now += Duration::from_millis(82);
        }
        assert_eq!(bbr.max_bw(), measured_bw);
    }

    #[test]
    fn sustains_throughput_under_three_percent_random_loss() {
        let mut bbr = make_bbr();
        let mut now = Instant::now();
        let mut pn = 0;

        // 1 in 33 packets dropped (~3.03% loss), exceeding BBRv3's 2% LOSS_THRESH.
        for _ in 0..20 {
            now = drive_bulk_round(&mut bbr, now, &mut pn, 180_000, Some(33));
        }

        assert!(
            bbr.max_bw() >= 7_000_000,
            "expected max_bw to remain high under 3% loss, got {}",
            bbr.max_bw()
        );
        assert!(
            bbr.window() >= 180_000,
            "expected cwnd >= 1 BDP under 3% loss, got {}",
            bbr.window()
        );
    }

    #[test]
    fn idle_restart_refreshes_min_rtt_without_probe_rtt_stall() {
        let mut bbr = make_bbr();
        let mut now = Instant::now();
        let mut pn = 0;

        for _ in 0..8 {
            now = drive_bulk_round(&mut bbr, now, &mut pn, 180_000, None);
        }
        let prev_cwnd = bbr.window();

        // Mark connection app-limited while idle, then jump past MIN_RTT_WINDOW.
        bbr.on_end_acks(now, 0, true, None);
        now += MIN_RTT_WINDOW + Duration::from_secs(2);
        let cur_pn = pn;
        bbr.on_packet_sent(now, 128, cur_pn);
        let ack_time = now + RTT;
        bbr.record_ack(ack_time, now, 128, cur_pn);
        bbr.on_end_acks(ack_time, 0, true, Some(cur_pn));

        assert!(!matches!(bbr.mode, Mode::ProbeRtt { .. }));
        assert_eq!(bbr.min_rtt_stamp, Some(ack_time));
        assert!(bbr.window() >= prev_cwnd.min(bbr.inflight(bbr.cwnd_gain)));
    }

    #[test]
    fn persistent_congestion_resets_to_startup() {
        let mut bbr = make_bbr();
        let mut now = Instant::now();
        let mut pn = 0;

        for _ in 0..10 {
            now = drive_bulk_round(&mut bbr, now, &mut pn, 180_000, None);
        }
        assert!(bbr.full_bw_reached);

        bbr.on_congestion_event(
            now,
            now.checked_sub(RTT).unwrap_or(now),
            true,
            false,
            u64::from(MSS),
            pn,
        );
        assert_eq!(bbr.mode, Mode::Startup);
        assert!(!bbr.full_bw_reached);
        assert_eq!(bbr.max_bw(), 0);
        assert_eq!(bbr.window(), bbr.min_pipe_cwnd());
    }

    #[test]
    fn overlapping_packet_numbers_across_spaces_match_by_send_time() {
        let mut bbr = make_bbr();
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_millis(5);

        // Two distinct packets sharing pn=0 (e.g. Initial vs Data space).
        bbr.on_packet_sent(t0, MSS, 0);
        bbr.on_packet_sent(t1, MSS, 0);
        assert_eq!(bbr.sent_packets.len(), 2);

        bbr.record_ack(t1 + RTT, t1, u64::from(MSS), 0);
        assert_eq!(bbr.sent_packets.len(), 1);
        assert_eq!(bbr.sent_packets[0].send_time, t0);
        assert_eq!(bbr.ack_batch.newest.map(|p| p.send_time), Some(t1));
    }
}

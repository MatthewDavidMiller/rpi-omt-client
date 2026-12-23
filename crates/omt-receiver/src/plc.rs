//! Pure-Rust audio resilience DSP and adaptive buffering primitives:
//!
//! - [`Concealer`]: eliminates hard-cut clicks/pops during network stalls and
//!   sender-dropped holes by smoothly fading out a mirrored tail of recent
//!   samples into silence, and raised-cosine crossfading when real audio
//!   resumes.
//! - [`AdaptiveJitter`]: tracks RFC 3550 inter-arrival jitter and starvation
//!   events, expanding the userspace jitter target on degraded Wi-Fi and
//!   gently stepping it back down once the link stabilizes.
//! - [`MicroResampler`]: drains surplus buffered latency inaudibly (+0.5% to
//!   +1.5% linear interpolation) instead of hard-dropping whole audio frames.

use std::f32::consts::PI;

use omt_receiver_core::AudioProfile;

/// Duration of the saved real-audio tail used for smooth gap fade-out (ms).
const TAIL_MS: usize = 20;
/// Duration of the raised-cosine fade-in / crossfade on resume (ms).
const FADE_IN_MS: usize = 6;
/// Duration over which concealed audio decays smoothly to silence (ms).
const DECAY_MS: usize = 40;
/// Calm link duration before stepping the adaptive target down (ms).
pub const CALM_WINDOW_MS: u64 = 45_000;
/// Minimum interval between downward target steps (ms).
pub const STEP_DOWN_INTERVAL_MS: u64 = 10_000;
/// Downward step size in ms.
pub const STEP_DOWN_MS: u64 = 20;
/// Upward step size on a starvation event in ms.
pub const STARVATION_STEP_MS: u64 = 60;
/// Surplus latency above target before micro-resampling engages (ms).
pub const DRAIN_HYSTERESIS_MS: u64 = 40;
/// Maximum audio channels accepted by OMT (`omt_protocol`).
const MAX_CHANNELS: usize = 32;
/// Maximum frames kept in the tail buffer (20 ms at 192 kHz = 3840 frames).
const MAX_TAIL_FRAMES: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum ConcealState {
    #[default]
    Normal,
    /// Currently emitting concealed / faded silence; `emitted` counts frames
    /// since real audio stopped.
    Concealing { emitted: usize },
    /// A discontinuity occurred (e.g. emergency backlog drop), so the next
    /// real frame must crossfade from `last_emitted`.
    NeedsCrossfade,
}

/// Smooth gap concealment and edge crossfading for interleaved f32 PCM.
#[derive(Debug, Default)]
pub struct Concealer {
    sample_rate: i32,
    channels: usize,
    tail_cap_frames: usize,
    fade_in_frames: usize,
    decay_frames: usize,
    /// Interleaved tail of the most recent real audio (up to `tail_cap_frames`).
    tail: Vec<f32>,
    tail_frames: usize,
    /// The exact last sample frame emitted to ALSA (real or concealed), used
    /// as the starting point for crossfading when real audio resumes.
    last_emitted: Vec<f32>,
    state: ConcealState,
}

impl Concealer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reconfigures for a new sample rate and channel count, clearing history.
    pub fn configure(&mut self, sample_rate: i32, channels: usize) {
        let ch = channels.clamp(1, MAX_CHANNELS);
        let rate = usize::try_from(sample_rate.max(8000)).unwrap_or(48_000);
        self.sample_rate = sample_rate;
        self.channels = ch;
        self.tail_cap_frames = (rate * TAIL_MS / 1000).clamp(32, MAX_TAIL_FRAMES);
        self.fade_in_frames = (rate * FADE_IN_MS / 1000).clamp(16, 1024);
        self.decay_frames = (rate * DECAY_MS / 1000).clamp(64, MAX_TAIL_FRAMES * 2);
        self.tail.clear();
        self.tail_frames = 0;
        self.last_emitted.clear();
        self.last_emitted.resize(ch, 0.0);
        self.state = ConcealState::Normal;
    }

    /// Marks that an external discontinuity happened (such as dropping queued
    /// frames on an emergency cap) so the next real frame crossfades cleanly.
    pub fn mark_discontinuity(&mut self) {
        if self.state == ConcealState::Normal && !self.last_emitted.is_empty() {
            self.state = ConcealState::NeedsCrossfade;
        }
    }

    pub fn is_concealing(&self) -> bool {
        matches!(self.state, ConcealState::Concealing { .. })
    }

    /// Fills `out[..frames * channels]` with smooth concealment samples:
    /// a mirrored continuation of the recent tail with a raised-cosine decay
    /// envelope to `0.0` over [`DECAY_MS`], followed by pure silence.
    pub fn fill_gap(&mut self, out: &mut [f32], frames: usize) {
        let ch = self.channels;
        if ch == 0 || frames == 0 {
            return;
        }
        let needed = frames * ch;
        if out.len() < needed {
            return;
        }
        let start_emitted = match self.state {
            ConcealState::Concealing { emitted } => emitted,
            ConcealState::Normal | ConcealState::NeedsCrossfade => 0,
        };
        if self.tail_frames == 0 {
            out[..needed].fill(0.0);
            self.last_emitted.fill(0.0);
            self.state = ConcealState::Concealing { emitted: start_emitted.saturating_add(frames) };
            return;
        }
        let tail_len = self.tail_frames;
        let decay = self.decay_frames.max(1);
        for i in 0..frames {
            let pos = start_emitted.saturating_add(i);
            let dst_base = i * ch;
            if pos >= decay {
                out[dst_base..dst_base + ch].fill(0.0);
                continue;
            }
            // Raised-cosine decay from 1.0 at pos=0 to 0.0 at pos=decay.
            #[allow(clippy::cast_precision_loss)]
            let t = pos as f32 / decay as f32;
            let env = f32::midpoint(1.0, (PI * t).cos());
            // Mirror (ping-pong) through the tail starting from the very last
            // real frame (tail_len - 1) so pos=0 matches the real boundary
            // with zero step discontinuity.
            let src_frame = mirror_index(pos, tail_len);
            let src_base = src_frame * ch;
            for c in 0..ch {
                out[dst_base + c] = self.tail[src_base + c] * env;
            }
        }
        let last_base = (frames - 1) * ch;
        self.last_emitted.copy_from_slice(&out[last_base..last_base + ch]);
        self.state = ConcealState::Concealing { emitted: start_emitted.saturating_add(frames) };
    }

    /// Processes a real audio frame in place: crossfades from `last_emitted`
    /// if recovering from a gap/discontinuity, then updates the saved tail.
    pub fn process_real(&mut self, samples: &mut [f32], frames: usize) {
        let ch = self.channels;
        if ch == 0 || frames == 0 || samples.len() < frames * ch {
            return;
        }
        if self.state != ConcealState::Normal && self.last_emitted.len() == ch {
            let fade = frames.min(self.fade_in_frames).max(1);
            for i in 0..fade {
                // Raised-cosine blend from 0.0 -> 1.0 across `fade` frames.
                #[allow(clippy::cast_precision_loss)]
                let w = 0.5 * (1.0 - (PI * (i + 1) as f32 / fade as f32).cos());
                let inv = 1.0 - w;
                let base = i * ch;
                for c in 0..ch {
                    samples[base + c] = self.last_emitted[c] * inv + samples[base + c] * w;
                }
            }
            self.state = ConcealState::Normal;
        }
        self.observe_tail(samples, frames);
        let last_base = (frames - 1) * ch;
        if self.last_emitted.len() == ch {
            self.last_emitted.copy_from_slice(&samples[last_base..last_base + ch]);
        }
    }

    fn observe_tail(&mut self, samples: &[f32], frames: usize) {
        let ch = self.channels;
        let cap = self.tail_cap_frames;
        if cap == 0 || ch == 0 {
            return;
        }
        let cap_samples = cap * ch;
        if self.tail.len() < cap_samples {
            self.tail.resize(cap_samples, 0.0);
        }
        if frames >= cap {
            let src_start = (frames - cap) * ch;
            self.tail[..cap_samples].copy_from_slice(&samples[src_start..frames * ch]);
            self.tail_frames = cap;
        } else {
            let keep = self.tail_frames.min(cap - frames);
            if keep > 0 {
                let shift_from = (self.tail_frames - keep) * ch;
                self.tail.copy_within(shift_from..self.tail_frames * ch, 0);
            }
            let dst_start = keep * ch;
            self.tail[dst_start..dst_start + frames * ch].copy_from_slice(&samples[..frames * ch]);
            self.tail_frames = keep + frames;
        }
    }
}

/// Ping-pong index into `0..len` starting from `len - 1` at `step = 0`.
fn mirror_index(step: usize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let span = len - 1;
    let cycle = span * 2;
    let m = step % cycle;
    span.abs_diff(m)
}

/// Adaptive jitter buffer controller.
///
/// Tracks RFC 3550 inter-arrival jitter and starvation events, adjusting the
/// target buffer depth within the active [`AudioProfile`]'s bounds.
#[derive(Clone, Debug)]
pub struct AdaptiveJitter {
    profile: AudioProfile,
    target_ms: u64,
    jitter_ms: f64,
    last_arrival_ms: Option<u64>,
    last_sender_ts: Option<i64>,
    calm_since_ms: u64,
    last_step_down_ms: u64,
}

impl AdaptiveJitter {
    pub fn new(profile: AudioProfile, now_ms: u64) -> Self {
        Self {
            profile,
            target_ms: profile.base_target_ms(),
            jitter_ms: 0.0,
            last_arrival_ms: None,
            last_sender_ts: None,
            calm_since_ms: now_ms,
            last_step_down_ms: now_ms,
        }
    }

    pub fn profile(&self) -> AudioProfile {
        self.profile
    }

    pub fn target_ms(&self) -> u64 {
        self.target_ms
    }

    pub fn jitter_ms(&self) -> f64 {
        self.jitter_ms
    }

    /// Userspace queue backlog ceiling in nanoseconds: always leaves room for
    /// the current adaptive target plus burst headroom, and is capped below
    /// the emergency ceiling.
    pub fn backlog_cap_ns(&self) -> u64 {
        self.target_ms.saturating_add(self.profile.backlog_extra_ms()).saturating_mul(1_000_000)
    }

    /// Resets inter-arrival timeline tracking after a reconnect or timeline jump
    /// while preserving the learned `target_ms`.
    pub fn reset_arrival(&mut self) {
        self.last_arrival_ms = None;
        self.last_sender_ts = None;
    }

    /// Updates jitter estimation on a received audio frame.
    pub fn on_frame_arrival(&mut self, now_ms: u64, sender_ts_100ns: i64) {
        if let (Some(prev_now), Some(prev_ts)) = (self.last_arrival_ms, self.last_sender_ts) {
            let arrival_diff = now_ms.saturating_sub(prev_now);
            let ts_diff_ticks = sender_ts_100ns.saturating_sub(prev_ts);
            if ts_diff_ticks > 0 && arrival_diff < 2000 {
                #[allow(clippy::cast_precision_loss)]
                let ts_diff_ms = ts_diff_ticks as f64 / 10_000.0;
                if ts_diff_ms < 2000.0 {
                    #[allow(clippy::cast_precision_loss)]
                    let delta = (arrival_diff as f64 - ts_diff_ms).abs();
                    self.jitter_ms += (delta - self.jitter_ms) / 16.0;
                }
            }
        }
        self.last_arrival_ms = Some(now_ms);
        self.last_sender_ts = Some(sender_ts_100ns);

        if !self.profile.adaptive() {
            return;
        }

        // Expand proactively if measured jitter demands more cushion.
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss
        )]
        let jitter_wanted = ((self.profile.base_target_ms() as f64) + 3.0 * self.jitter_ms)
            .clamp(self.profile.base_target_ms() as f64, self.profile.max_target_ms() as f64)
            .round() as u64;
        if jitter_wanted > self.target_ms {
            self.target_ms = jitter_wanted;
            self.calm_since_ms = now_ms;
            return;
        }

        // Gently step back down after a sustained calm window.
        if self.target_ms > self.profile.base_target_ms()
            && now_ms.saturating_sub(self.calm_since_ms) >= CALM_WINDOW_MS
            && now_ms.saturating_sub(self.last_step_down_ms) >= STEP_DOWN_INTERVAL_MS
        {
            self.target_ms =
                self.target_ms.saturating_sub(STEP_DOWN_MS).max(self.profile.base_target_ms());
            self.last_step_down_ms = now_ms;
        }
    }

    /// Called when the audio ring starves (`keep_alive` or ALSA XRUN).
    pub fn on_starvation(&mut self, now_ms: u64) {
        self.calm_since_ms = now_ms;
        if self.profile.adaptive() {
            self.target_ms =
                self.target_ms.saturating_add(STARVATION_STEP_MS).min(self.profile.max_target_ms());
        }
    }

    /// Playback speed factor (`>= 1.0`) to smoothly drain surplus buffered
    /// audio without dropping frames. Returns `1.0` when within the hysteresis
    /// band.
    pub fn drain_speed(&self, total_buffered_ms: u64) -> f64 {
        let excess = total_buffered_ms.saturating_sub(self.target_ms);
        if excess <= DRAIN_HYSTERESIS_MS {
            1.0
        } else if excess <= 100 {
            1.005
        } else if excess <= 200 {
            1.010
        } else {
            1.015
        }
    }
}

/// Lightweight linear-interpolation micro-resampler for inaudible surplus
/// latency drain (`speed` in `[1.0, 1.02]`).
#[derive(Debug, Default)]
pub struct MicroResampler {
    channels: usize,
    /// Fractional sample position into the current input frame.
    phase: f64,
    /// Last input frame from the previous call, for seamless boundary
    /// interpolation.
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl MicroResampler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn configure(&mut self, channels: usize) {
        let ch = channels.clamp(1, MAX_CHANNELS);
        self.channels = ch;
        self.phase = 0.0;
        self.prev_frame.clear();
        self.prev_frame.resize(ch, 0.0);
        self.has_prev = false;
    }

    pub fn reset_phase(&mut self) {
        self.phase = 0.0;
        self.has_prev = false;
    }

    /// Updates `prev_frame` during 1.0x passthrough without copying the buffer.
    pub fn observe_passthrough(&mut self, input: &[f32], in_frames: usize) {
        if self.channels == 0 || in_frames == 0 || input.len() < in_frames * self.channels {
            return;
        }
        self.save_last(input, in_frames);
        self.phase = 1.0;
    }

    /// Resamples `input[..in_frames * channels]` at `speed` (`>= 1.0`) into
    /// `out`, returning the number of output frames written.
    ///
    /// At `speed <= 1.0`, copies input verbatim (zero-overhead passthrough)
    /// while keeping `prev_frame` up to date for seamless activation later.
    pub fn process(
        &mut self,
        input: &[f32],
        in_frames: usize,
        speed: f64,
        out: &mut Vec<f32>,
    ) -> usize {
        let ch = self.channels;
        if ch == 0 || in_frames == 0 || input.len() < in_frames * ch {
            return 0;
        }
        if !speed.is_finite() || speed <= 1.000_1 {
            out.clear();
            out.extend_from_slice(&input[..in_frames * ch]);
            self.save_last(input, in_frames);
            self.phase = 1.0;
            return in_frames;
        }
        let speed = speed.clamp(1.0, 1.02);

        out.clear();
        #[allow(clippy::cast_precision_loss)]
        let limit = in_frames as f64;
        let mut produced = 0usize;

        while self.phase < limit {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let idx = self.phase.floor() as usize;
            #[allow(clippy::cast_possible_truncation)]
            let frac = (self.phase - self.phase.floor()) as f32;
            let inv = 1.0 - frac;

            let s0: &[f32] = if idx == 0 && self.has_prev {
                &self.prev_frame
            } else {
                let i0 = idx.saturating_sub(usize::from(self.has_prev)).min(in_frames - 1);
                &input[i0 * ch..(i0 + 1) * ch]
            };
            let i1 =
                if self.has_prev { idx.min(in_frames - 1) } else { (idx + 1).min(in_frames - 1) };
            let s1 = &input[i1 * ch..(i1 + 1) * ch];

            for c in 0..ch {
                out.push(s0[c] * inv + s1[c] * frac);
            }
            produced += 1;
            self.phase += speed;
        }
        self.phase -= limit;
        self.save_last(input, in_frames);
        produced
    }

    fn save_last(&mut self, input: &[f32], in_frames: usize) {
        let ch = self.channels;
        let base = (in_frames - 1) * ch;
        if self.prev_frame.len() == ch {
            self.prev_frame.copy_from_slice(&input[base..base + ch]);
            self.has_prev = true;
        }
    }
}

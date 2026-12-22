//! The playback supervisor: the outer retry loop, the video session, and the
//! bounded-stack audio worker. It is the only place that decides which
//! playback state the status document reports.

use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use omt_common::Error;
use omt_common::timefmt::{now_ms, remaining_ms};
use omt_protocol::FrameType;
use omt_receiver_core::{
    AudioProfile, AudioState, Connector, PlaybackStatus, VideoCeiling, VideoState, sanitize_detail,
};

use crate::audio::AudioOutput;
use crate::channel::{Channel, Endpoint, Recv};
use crate::connector::{self, Hdmi};
use crate::discovery;
use crate::handoff::{AUDIO_BYTE_CAP, Queue, QueueKind, VIDEO_BYTE_CAP};
use crate::plc::AdaptiveJitter;
use crate::trace::{AudioTrace, LatencyTrace};
use crate::video::{Present, VideoOutput};

pub const AUDIO_STACK: usize = 128 * 1024;
/// How long a session waits for its first frame before saying so.
pub const MEDIA_GRACE_MS: u64 = 5000;
/// How long a connected socket that delivers nothing is tolerated before
/// the session is rebuilt: three grace periods, far past any burst gap.
pub const MEDIA_STALL_MS: u64 = 15000;
pub const CONNECTOR_POLL_MS: u64 = 500;
/// Per-receive slice, which is also the heartbeat cadence while idle.
pub const RECEIVE_SLICE_MS: u64 = 500;
pub const CONNECT_TIMEOUT_MS: u64 = 3000;
pub const RESOLVE_TIMEOUT_MS: u64 = 1500;
/// In-session video reconnects before the session is rebuilt.
pub const RECOVER_ATTEMPTS: u32 = 3;
/// Added before each reconnect attempt after the first.
pub const RECOVER_BACKOFF_MS: u64 = 250;
pub const RECOVER_TIMEOUT_MS: u64 = 1000;
/// The audio worker's wake interval while the ring is at its target.
pub const AUDIO_FEED_MS: u64 = 20;

#[derive(Clone, Debug)]
pub struct PlayOptions {
    pub target: String,
    pub preference: String,
    pub retry_ms: u64,
    pub ceiling: VideoCeiling,
    pub audio_profile: AudioProfile,
}

/// Logs the first status-publish failure in each contiguous outage, so a
/// full or briefly missing /run/omt is diagnosable without flooding stderr.
#[derive(Debug, Default)]
struct StatusLog {
    logged: bool,
}

impl StatusLog {
    fn note(&mut self, result: Result<bool, Error>) {
        match result {
            Ok(_) => self.logged = false,
            Err(e) if !self.logged => {
                eprintln!("playback status publish failed: {e}");
                self.logged = true;
            }
            Err(_) => {}
        }
    }
}

fn stopped(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

/// Sleeps in short slices so a signal is noticed promptly and the status
/// file keeps its heartbeat while the receiver waits.
fn wait_with_heartbeat(
    total_ms: u64,
    status: &PlaybackStatus,
    connector: Option<&Hdmi>,
    stop: &AtomicBool,
    log: &mut StatusLog,
) {
    let deadline = now_ms() + total_ms;
    let described = connector.map_or_else(Connector::none, Hdmi::describe);
    while !stopped(stop) && now_ms() < deadline {
        thread::sleep(Duration::from_millis(remaining_ms(deadline).min(100)));
        log.note(status.heartbeat(&described));
    }
}

/// The running detail with this session's counts. `skipped` counts frames
/// the decoder refused; `dropped` counts frames a newer one replaced before
/// the display could take them.
pub fn describe_running(base: &str, reconnects: u64, skipped: u64, dropped: u64) -> String {
    let mut out = base.to_owned();
    if reconnects > 0 && skipped > 0 {
        let _ = write!(
            out,
            " {reconnects} video reconnect(s) and {skipped} skipped frame(s) in this session."
        );
    } else if reconnects > 0 {
        let _ = write!(out, " {reconnects} video reconnect(s) in this session.");
    } else if skipped > 0 {
        let _ = write!(out, " {skipped} skipped frame(s) in this session.");
    }
    if dropped > 0 {
        let _ = write!(
            out,
            " {dropped} frame(s) replaced by a newer one before display in this session."
        );
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
struct DetailKey {
    base: String,
    reconnects: u64,
    skipped: u64,
    dropped: u64,
    underruns: u64,
    xruns: u64,
    trimmed: u64,
    target_ms: u64,
}

/// The running detail, rebuilt only when something it names changes.
#[derive(Debug, Default)]
pub struct RunningDetail {
    key: Option<DetailKey>,
    text: String,
}

impl RunningDetail {
    pub fn get(&mut self, base: &str, reconnects: u64, skipped: u64, dropped: u64) -> &str {
        self.get_with_audio(base, reconnects, skipped, dropped, 0)
    }

    /// As [`Self::get`], also naming the audio worker's underruns. The
    /// document carries one detail, the video session's while it plays, so
    /// this is the only place a running audio session's gaps can show.
    pub fn get_with_audio(
        &mut self,
        base: &str,
        reconnects: u64,
        skipped: u64,
        dropped: u64,
        underruns: u64,
    ) -> &str {
        let current = self.key.as_ref().is_some_and(|k| {
            k.base == base
                && k.reconnects == reconnects
                && k.skipped == skipped
                && k.dropped == dropped
                && k.underruns == underruns
                && k.xruns == 0
                && k.trimmed == 0
                && k.target_ms == 0
        });
        if !current {
            self.text = describe_running(base, reconnects, skipped, dropped);
            if underruns > 0 {
                let _ = write!(self.text, " {underruns} audio underrun(s) in this session.");
            }
            self.key = Some(DetailKey {
                base: base.to_owned(),
                reconnects,
                skipped,
                dropped,
                underruns,
                xruns: 0,
                trimmed: 0,
                target_ms: 0,
            });
        }
        &self.text
    }

    /// As [`Self::get_with_audio`], distinguishing hardware ALSA XRUNs from
    /// soft network starvations and naming the adaptive buffer target when
    /// audio gaps or backlog trims have occurred.
    #[allow(clippy::too_many_arguments)]
    pub fn get_with_audio_metrics(
        &mut self,
        base: &str,
        reconnects: u64,
        skipped: u64,
        dropped: u64,
        xruns: u64,
        starvations: u64,
        trimmed: u64,
        target_ms: u64,
    ) -> &str {
        let underruns = xruns.saturating_add(starvations);
        let current = self.key.as_ref().is_some_and(|k| {
            k.base == base
                && k.reconnects == reconnects
                && k.skipped == skipped
                && k.dropped == dropped
                && k.underruns == underruns
                && k.xruns == xruns
                && k.trimmed == trimmed
                && k.target_ms == target_ms
        });
        if !current {
            self.text = describe_running(base, reconnects, skipped, dropped);
            if underruns > 0 {
                let _ = write!(
                    self.text,
                    " {underruns} audio underrun(s) ({xruns} ALSA, {starvations} network; buffer \
                     {target_ms} ms) in this session."
                );
            }
            if trimmed > 0 {
                let _ = write!(
                    self.text,
                    " {trimmed} audio frame(s) trimmed for backlog in this session."
                );
            }
            self.key = Some(DetailKey {
                base: base.to_owned(),
                reconnects,
                skipped,
                dropped,
                underruns,
                xruns,
                trimmed,
                target_ms,
            });
        }
        &self.text
    }
}

pub fn describe_audio(underruns: u64) -> String {
    if underruns == 0 {
        "Playing OMT video and audio.".to_owned()
    } else {
        format!(
            "Playing OMT video and audio. {underruns} audio underrun(s) in this session; the sender's audio is \
             arriving later than the display consumes it."
        )
    }
}

/// Hands the frame just received to the queue when it is the wanted kind,
/// giving the channel a recycled buffer to read the next one into. Frames
/// the queue drops to make way are added to `dropped`.
fn accept_frame(c: &mut Channel, q: &mut Queue, kind: FrameType, dropped: &mut u64) -> bool {
    if c.frame.frame_type() != Some(kind) {
        return false;
    }
    let frame = c.take_frame(q.take_spare());
    *dropped += q.push(frame);
    true
}

/// Takes every frame the kernel buffer already holds in full, without
/// waiting; a frame still arriving stays in the channel for the next call.
fn drain_ready(
    c: &mut Channel,
    q: &mut Queue,
    kind: FrameType,
    received: &mut bool,
    dropped: &mut u64,
) -> Result<(), Error> {
    loop {
        match c.receive_ready() {
            (Recv::Ok, _) => *received |= accept_frame(c, q, kind, dropped),
            (Recv::WouldBlock, _) => return Ok(()),
            (_, e) => return Err(e.unwrap_or_else(|| Error::new("OMT receive failed"))),
        }
    }
}

/// Copies every complete frame the socket will give without stalling the
/// accept path, then waits until `wait_until` for the next one -- unless
/// `take_ready` is set and a frame is already queued, which is then handed
/// on at once rather than held while the next one arrives. With `punctual`
/// the wait ends at `wait_until` even mid-frame, for a caller with work due
/// then; otherwise a frame that has begun is finished on its body budget.
/// Returns whether a frame of the wanted kind arrived.
fn drain(
    c: &mut Channel,
    q: &mut Queue,
    kind: FrameType,
    wait_until: u64,
    take_ready: bool,
    punctual: bool,
    dropped: &mut u64,
) -> Result<bool, Error> {
    let mut received = false;
    drain_ready(c, q, kind, &mut received, dropped)?;
    if remaining_ms(wait_until) == 0 || (take_ready && !q.is_empty()) {
        return Ok(received);
    }
    let next = if punctual { c.receive_until(wait_until) } else { c.receive(wait_until) };
    match next {
        (Recv::Ok, _) => {
            received |= accept_frame(c, q, kind, dropped);
            drain_ready(c, q, kind, &mut received, dropped)?;
            Ok(received)
        }
        (Recv::WouldBlock, _) => Ok(received),
        (_, e) => Err(e.unwrap_or_else(|| Error::new("OMT receive failed"))),
    }
}

// ------------------------------------------------------------ audio worker

struct AudioContext {
    endpoint: Endpoint,
    device: String,
    connector: Connector,
    status: Arc<PlaybackStatus>,
    profile: AudioProfile,
    active: AtomicBool,
    /// The current audio session's underruns (xruns + starvations), for the
    /// video session's detail.
    underruns: AtomicU64,
    xruns: AtomicU64,
    starvations: AtomicU64,
    concealed: AtomicU64,
    trimmed: AtomicU64,
    target_ms: AtomicU64,
    stop: &'static AtomicBool,
}

impl AudioContext {
    fn wanted(&self) -> bool {
        self.active.load(Ordering::Relaxed) && !stopped(self.stop)
    }
}

enum AudioSessionEnd {
    Stopped,
    /// Socket/network error: keep ALSA open and smoothly faded to silence
    /// across the reconnect so HDMI does not lose audio lock.
    Network(Error),
    /// ALSA device error: close and reopen the PCM on the next attempt.
    Device(Error),
}

/// One TCP connection's worth of audio; `output` and `jitter` live in
/// [`audio_loop`] so transient network drops do not close ALSA.
fn audio_session(
    ctx: &AudioContext,
    output: &mut AudioOutput,
    jitter: &mut AdaptiveJitter,
    log: &mut StatusLog,
) -> AudioSessionEnd {
    let mut channel = Channel::new();
    let mut device_err: Option<Error> = None;
    let connect_res = channel.connect_with_tick(
        &ctx.endpoint,
        FrameType::Audio,
        now_ms() + CONNECT_TIMEOUT_MS,
        AUDIO_FEED_MS,
        || {
            if let Err(e) = output.keep_alive() {
                device_err = Some(e);
                return false;
            }
            ctx.wanted()
        },
    );
    if let Some(e) = device_err {
        return AudioSessionEnd::Device(e);
    }
    if let Err(e) = connect_res {
        return if ctx.wanted() { AudioSessionEnd::Network(e) } else { AudioSessionEnd::Stopped };
    }

    let mut reported = output.underruns();
    let mut detail = describe_audio(reported);
    let mut stall_at = now_ms() + MEDIA_STALL_MS;
    let mut queue = Queue::new(QueueKind::Audio, AUDIO_BYTE_CAP);
    queue.set_audio_backlog_ns(jitter.backlog_cap_ns());
    let mut trimmed = ctx.trimmed.load(Ordering::Relaxed);
    let mut trace = AudioTrace::from_env();
    while ctx.wanted() {
        queue.set_audio_backlog_ns(jitter.backlog_cap_ns());
        ctx.target_ms.store(jitter.target_ms(), Ordering::Relaxed);
        // Paced by the device, not the wall clock: while audio is queued and
        // the ring is full, wake once a period.
        // A playing device is also fed on time when nothing arrives, so the
        // stream is never let run dry.
        let wait_until = now_ms()
            + if queue.is_empty() && !output.playing() { RECEIVE_SLICE_MS } else { AUDIO_FEED_MS };
        // Audio is paced by the device, so it keeps waiting out its slice,
        // but no further: a frame stalled mid-air must not hold the worker
        // past the wake that keeps a playing ring from running dry.
        let shed = trimmed;
        match drain(
            &mut channel,
            &mut queue,
            FrameType::Audio,
            wait_until,
            false,
            true,
            &mut trimmed,
        ) {
            Ok(true) => {
                let now = now_ms();
                stall_at = now + MEDIA_STALL_MS;
                if let Some(ts) = queue.newest_timestamp() {
                    jitter.on_frame_arrival(now, ts);
                }
            }
            Err(e) if !channel.connected() => return AudioSessionEnd::Network(e),
            Ok(false) | Err(_) => {}
        }
        if trimmed != shed {
            ctx.trimmed.store(trimmed, Ordering::Relaxed);
            output.forget_timeline();
        }
        // An empty queue is the steady state: what arrived is already in the
        // ring. The underrun that matters is ALSA's.
        let mut written = false;
        while output.room() {
            let Some(frame) = queue.pop() else { break };
            let total_ms = output.queued_ms().saturating_add(queue.buffered_ms());
            let speed = jitter.drain_speed(total_ms);
            let prev_xruns = output.xruns();
            let result = output.write_paced(&frame, &ctx.device, speed);
            if output.xruns() > prev_xruns {
                jitter.on_starvation(now_ms());
            }
            if result.is_ok()
                && let Some(t) = trace.as_mut()
            {
                let queued = output.queued_frames().unwrap_or(0);
                t.written(
                    &frame,
                    queued,
                    output.sample_rate().unwrap_or(0),
                    output.underruns(),
                    output.xruns(),
                    output.starvations(),
                    output.concealed(),
                    trimmed,
                    jitter.target_ms(),
                );
            }
            queue.recycle(frame.buffer);
            if let Err(e) = result {
                return AudioSessionEnd::Device(e);
            }
            written = true;
        }
        match output.keep_alive() {
            Ok(true) => jitter.on_starvation(now_ms()),
            Ok(false) => {}
            Err(e) => return AudioSessionEnd::Device(e),
        }
        ctx.xruns.store(output.xruns(), Ordering::Relaxed);
        ctx.starvations.store(output.starvations(), Ordering::Relaxed);
        ctx.concealed.store(output.concealed(), Ordering::Relaxed);
        if output.underruns() != reported {
            reported = output.underruns();
            ctx.underruns.store(reported, Ordering::Relaxed);
            detail = describe_audio(reported);
        }
        if written {
            log.note(ctx.status.audio(AudioState::Running, &detail, &ctx.connector));
        }
        if queue.is_empty() && now_ms() >= stall_at {
            return AudioSessionEnd::Network(Error::new(format!(
                "no audio frames for {} seconds on a connected socket",
                MEDIA_STALL_MS / 1000
            )));
        }
    }
    AudioSessionEnd::Stopped
}

/// Audio runs independently of video: a failing sink degrades the session
/// rather than ending it, and the worker retries behind a backoff while
/// keeping ALSA fed with smooth silence across transient network drops.
fn audio_loop(ctx: &AudioContext) {
    let mut log = StatusLog::default();
    let mut output = AudioOutput::with_profile(ctx.profile);
    let mut jitter = AdaptiveJitter::new(ctx.profile, now_ms());
    ctx.target_ms.store(jitter.target_ms(), Ordering::Relaxed);
    while ctx.wanted() {
        let failure = match audio_session(ctx, &mut output, &mut jitter, &mut log) {
            AudioSessionEnd::Stopped => break,
            AudioSessionEnd::Device(e) => {
                output.close();
                jitter.reset_arrival();
                e
            }
            AudioSessionEnd::Network(e) => {
                jitter.reset_arrival();
                e
            }
        };
        if !ctx.wanted() {
            break;
        }
        let detail = format!("Audio unavailable: {}", sanitize_detail(failure.message()));
        log.note(ctx.status.audio(AudioState::Failed, &detail, &ctx.connector));
        // Back off in AUDIO_FEED_MS slices so an open ALSA stream stays fed
        // with silence and never drops HDMI audio lock during a brief blip.
        let deadline = now_ms() + 1000;
        while ctx.wanted() && now_ms() < deadline {
            if let Err(e) = output.keep_alive() {
                output.close();
                let dev_detail = format!("Audio unavailable: {}", sanitize_detail(e.message()));
                log.note(ctx.status.audio(AudioState::Failed, &dev_detail, &ctx.connector));
            }
            let sleep_ms = remaining_ms(deadline).min(AUDIO_FEED_MS);
            if sleep_ms > 0 {
                thread::sleep(Duration::from_millis(sleep_ms));
            }
        }
    }
    log.note(ctx.status.audio(AudioState::Stopped, "", &ctx.connector));
}

struct AudioWorker {
    ctx: Arc<AudioContext>,
    thread: Option<JoinHandle<()>>,
}

impl AudioWorker {
    fn start(
        ep: &Endpoint,
        connector: &Hdmi,
        status: &Arc<PlaybackStatus>,
        profile: AudioProfile,
        stop: &'static AtomicBool,
    ) -> Self {
        let ctx = Arc::new(AudioContext {
            endpoint: ep.clone(),
            device: connector.alsa_device.clone(),
            connector: connector.describe(),
            status: Arc::clone(status),
            profile,
            active: AtomicBool::new(true),
            underruns: AtomicU64::new(0),
            xruns: AtomicU64::new(0),
            starvations: AtomicU64::new(0),
            concealed: AtomicU64::new(0),
            trimmed: AtomicU64::new(0),
            target_ms: AtomicU64::new(profile.base_target_ms()),
            stop,
        });
        // Process signals stay with the main thread.
        let previous = omt_sys::posix::block_all_signals();
        let worker = Arc::clone(&ctx);
        let thread = thread::Builder::new()
            .name("omt-audio".to_owned())
            .stack_size(AUDIO_STACK)
            .spawn(move || audio_loop(&worker))
            .ok();
        omt_sys::posix::restore_signal_mask(&previous);
        if thread.is_none() {
            let r = status.audio(
                AudioState::Failed,
                "Audio unavailable: unable to create bounded-stack worker.",
                &connector.describe(),
            );
            if let Err(e) = r {
                eprintln!("playback status publish failed: {e}");
            }
        }
        Self { ctx, thread }
    }

    fn stop(&mut self) {
        self.ctx.active.store(false, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ------------------------------------------------------------ video session

/// Returns `Ok` on a clean end (stop raised), the failure otherwise.
/// Sets `saw_media` when at least one video frame was presented so the outer
/// retry loop resets its idle backoff after real playback ends.
fn session(
    o: &PlayOptions,
    connector: &Hdmi,
    status: &Arc<PlaybackStatus>,
    stop: &'static AtomicBool,
    log: &mut StatusLog,
    saw_media: &mut bool,
) -> Result<(), Error> {
    let endpoint = discovery::resolve(&o.target, RESOLVE_TIMEOUT_MS)
        .ok_or_else(|| Error::new("OMT target was not discovered."))?;
    let mut output = VideoOutput::open(&connector.card_path, connector.id, &o.ceiling)?;
    let mut video = Channel::new();
    video.connect(&endpoint, FrameType::Video, now_ms() + CONNECT_TIMEOUT_MS)?;
    let mut audio = AudioWorker::start(&endpoint, connector, status, o.audio_profile, stop);
    let described = connector.describe();
    log.note(status.video(VideoState::Starting, "Waiting for OMT media.", &described));

    let mut last_frame = now_ms() + MEDIA_GRACE_MS;
    let mut stall_at = now_ms() + MEDIA_STALL_MS;
    let mut next_connector_check = now_ms();
    let (mut reconnects, mut skipped, mut dropped) = (0_u64, 0_u64, 0_u64);
    let mut attempts = 0_u32;
    let mut running = RunningDetail::default();
    let mut queue = Queue::new(QueueKind::Video, VIDEO_BYTE_CAP);
    let mut failure: Option<Error> = None;
    let mut trace = LatencyTrace::from_env();

    // No playout clock: each frame is decoded and flipped as soon as it
    // arrives, and the display's own refresh is the only pacing. While a
    // frame is being decoded, whatever arrives behind it waits in the
    // socket; the next drain keeps only the newest of those that are
    // complete, and leaves one still arriving to finish behind the display.
    while !stopped(stop) {
        if now_ms() >= next_connector_check {
            next_connector_check = now_ms() + CONNECTOR_POLL_MS;
            if !connector.is_connected() {
                failure = Some(Error::new("HDMI display disconnected."));
                break;
            }
        }
        match drain(
            &mut video,
            &mut queue,
            FrameType::Video,
            now_ms() + RECEIVE_SLICE_MS,
            true,
            false,
            &mut dropped,
        ) {
            Ok(received) => {
                if received {
                    attempts = 0;
                    last_frame = now_ms() + MEDIA_GRACE_MS;
                    stall_at = now_ms() + MEDIA_STALL_MS;
                }
            }
            Err(err) => {
                log.note(status.heartbeat(&described));
                if !video.connected() {
                    if attempts >= RECOVER_ATTEMPTS {
                        failure = Some(Error::new(format!(
                            "{err}; {attempts} in-session video reconnects did not hold."
                        )));
                        break;
                    }
                    log.note(status.video(
                        VideoState::Retrying,
                        &sanitize_detail(err.message()),
                        &described,
                    ));
                    wait_with_heartbeat(
                        RECOVER_BACKOFF_MS * u64::from(attempts),
                        status,
                        Some(connector),
                        stop,
                        log,
                    );
                    if stopped(stop) {
                        break;
                    }
                    attempts += 1;
                    // One reconnect to the endpoint this session already
                    // resolved: success keeps the mode, the picture, and the
                    // audio worker.
                    if let Err(e) =
                        video.connect(&endpoint, FrameType::Video, now_ms() + RECOVER_TIMEOUT_MS)
                    {
                        if attempts >= RECOVER_ATTEMPTS {
                            failure = Some(Error::new(format!(
                                "{e}; {attempts} in-session video reconnects did not hold."
                            )));
                            break;
                        }
                        log.note(status.video(
                            VideoState::Retrying,
                            &sanitize_detail(e.message()),
                            &described,
                        ));
                        wait_with_heartbeat(
                            RECOVER_BACKOFF_MS * u64::from(attempts),
                            status,
                            Some(connector),
                            stop,
                            log,
                        );
                        continue;
                    }
                    reconnects += 1;
                    last_frame = now_ms() + MEDIA_GRACE_MS;
                    stall_at = now_ms() + MEDIA_STALL_MS;
                    continue;
                }
            }
        }

        if let Some(frame) = queue.pop() {
            let interlaced = frame.video.is_some_and(|v| v.flags & 1 != 0);
            let outcome = output.present(&frame);
            if outcome == Present::Presented {
                *saw_media = true;
                if let Some(t) = trace.as_mut() {
                    t.presented(&frame, &output.stamps, dropped);
                }
            }
            queue.recycle(frame.buffer);
            match outcome {
                Present::Presented | Present::Skipped => {
                    if outcome == Present::Skipped {
                        skipped += 1;
                    }
                    let text = running.get_with_audio_metrics(
                        output.presentation_detail(interlaced),
                        reconnects,
                        skipped,
                        dropped,
                        audio.ctx.xruns.load(Ordering::Relaxed),
                        audio.ctx.starvations.load(Ordering::Relaxed),
                        audio.ctx.trimmed.load(Ordering::Relaxed),
                        audio.ctx.target_ms.load(Ordering::Relaxed),
                    );
                    log.note(status.video(VideoState::Running, text, &described));
                }
                Present::Unsupported(detail) => {
                    log.note(status.video(VideoState::UnsupportedFormat, &detail, &described));
                }
                Present::Failed(detail) => {
                    failure = Some(Error::new(detail));
                    break;
                }
            }
        } else if now_ms() >= stall_at {
            failure = Some(Error::new(format!(
                "No video frames for {} seconds on a connected socket.",
                MEDIA_STALL_MS / 1000
            )));
            break;
        } else if now_ms() >= last_frame {
            log.note(status.video(VideoState::Retrying, "Waiting for video frames.", &described));
        } else {
            log.note(status.heartbeat(&described));
        }
    }

    audio.stop();
    log.note(status.audio(AudioState::Stopped, "", &described));
    failure.map_or(Ok(()), Err)
}

/// Runs until `stop` is raised, then reports a stopped document.
pub fn run(o: &PlayOptions, status: &Arc<PlaybackStatus>, stop: &'static AtomicBool) {
    let direct = o.target.starts_with("omt://");
    let mut log = StatusLog::default();
    let none = Connector::none();
    let mut idle_misses: u32 = 0;
    while !stopped(stop) {
        if !direct && !discovery::transport_available() {
            log.note(status.video(
                VideoState::WaitingForDiscovery,
                "No configured OMT discovery transport is available.",
                &none,
            ));
            wait_with_heartbeat(1000, status, None, stop, &mut log);
            continue;
        }
        let Some(hdmi) = connector::find(&o.preference) else {
            log.note(status.video(
                VideoState::WaitingForHdmi,
                "No supported HDMI display is connected.",
                &none,
            ));
            wait_with_heartbeat(1000, status, None, stop, &mut log);
            continue;
        };
        let mut saw_media = false;
        match session(o, &hdmi, status, stop, &mut log, &mut saw_media) {
            Ok(()) => {
                idle_misses = 0;
            }
            Err(failure) if !stopped(stop) => {
                // Back off slightly during multi-day idle waits so we do not
                // churn hundreds of thousands of D-Bus/Avahi connections,
                // while keeping new stream detection within a few seconds.
                if saw_media {
                    idle_misses = 0;
                } else {
                    idle_misses = idle_misses.saturating_add(1);
                }
                let delay = if idle_misses >= 10 { o.retry_ms.max(5000) } else { o.retry_ms };
                log.note(status.video(
                    VideoState::Retrying,
                    &sanitize_detail(failure.message()),
                    &hdmi.describe(),
                ));
                wait_with_heartbeat(delay, status, Some(&hdmi), stop, &mut log);
            }
            Err(_) => {}
        }
    }
    log.note(status.stopped("Playback stopped."));
}

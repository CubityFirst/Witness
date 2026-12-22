//! Debug builds only: measure the frame loop without touching real data.
//!
//! `WITNESS_DEBUG_PERF=<seconds>` is an off-screen launch like a snapshot
//! run (`crate::snapshot`: cloaked, never activated, no tray or hotkeys,
//! its own instance names) that counts frames instead of saving a picture:
//! after a warm-up it logs each second's frames, `ui()` passes, mean frame
//! time (logic + ui + tessellation + paint, without the buffer swap) and
//! process CPU, then the totals, and exits. With `--minimized` it measures a
//! window hidden in the tray.
//!
//! `WITNESS_DEBUG_FAKE_RECORDING=live` makes the UI believe a recording
//! runs: core events go through the real [`UiSink`] (a level every 500 ms,
//! as the recorder sends them), but nothing is captured and nothing is
//! written. `WITNESS_DEBUG_LIVE_LINES=<n>` adds that many caption lines.

use crate::bridge::UiSink;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use witness_core::events::{LiveTranscript, RecordingLevel, RecordingStarted};
use witness_core::service::AppStatus;
use witness_core::{CoreEvent, EventSink};

/// Left out of the totals: the first loads, fades and fonts.
const WARM_UP: Duration = Duration::from_secs(3);
/// The recorder's level interval.
const LEVEL_INTERVAL: Duration = Duration::from_millis(500);
/// The faked recording's meeting (`WITNESS_DEBUG_START_VIEW=transcript:1`
/// with `WITNESS_DEBUG_SYNTHETIC=1` shows its live transcript).
const FAKE_MEETING: i64 = 1;

/// How long to measure, if this is a debug build launched with
/// `WITNESS_DEBUG_PERF`.
pub fn duration() -> Option<Duration> {
    if !cfg!(debug_assertions) {
        return None;
    }
    let seconds: u64 = std::env::var("WITNESS_DEBUG_PERF").ok()?.parse().ok()?;
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

#[derive(Default)]
struct Counters {
    frames: AtomicU64,
    passes: AtomicU64,
    frame_us: AtomicU64,
}

/// Counts on the UI thread, reports from its own (which never wakes the UI).
pub struct Perf(Arc<Counters>);

impl Perf {
    pub fn start(run: Duration) -> Perf {
        let counters = Arc::new(Counters::default());
        let shared = counters.clone();
        let spawned = std::thread::Builder::new()
            .name("perf-report".into())
            .spawn(move || report(&shared, run));
        if let Err(error) = spawned {
            log::error!("perf: {error}");
        }
        Perf(counters)
    }

    /// Call from `logic()`: one repaint, and what the previous one cost.
    pub fn frame(&self, frame: &eframe::Frame) {
        self.0.frames.fetch_add(1, Relaxed);
        let seconds = frame.info().cpu_usage.unwrap_or(0.0);
        self.0.frame_us.fetch_add((seconds * 1e6) as u64, Relaxed);
    }

    /// Call from `ui()`.
    pub fn pass(&self) {
        self.0.passes.fetch_add(1, Relaxed);
    }
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    frames: u64,
    passes: u64,
    frame_us: u64,
    cpu: Duration,
}

impl Sample {
    fn take(counters: &Counters) -> Sample {
        Sample {
            at: Instant::now(),
            frames: counters.frames.load(Relaxed),
            passes: counters.passes.load(Relaxed),
            frame_us: counters.frame_us.load(Relaxed),
            cpu: crate::platform::system::process_cpu_time(),
        }
    }

    /// The rates between `self` and `later`.
    fn until(self, later: Sample) -> String {
        let seconds = (later.at - self.at).as_secs_f64();
        let frames = later.frames - self.frames;
        format!(
            "{:.1} frames/s, {:.1} passes/s, mean frame {:.2} ms, cpu {:.2}% of a core",
            frames as f64 / seconds,
            (later.passes - self.passes) as f64 / seconds,
            (later.frame_us - self.frame_us) as f64 / 1e3 / frames.max(1) as f64,
            (later.cpu - self.cpu).as_secs_f64() / seconds * 100.0,
        )
    }
}

fn report(counters: &Counters, run: Duration) {
    std::thread::sleep(WARM_UP);
    let first = Sample::take(counters);
    let mut last = first;
    while first.at.elapsed() < run {
        std::thread::sleep(Duration::from_secs(1));
        let now = Sample::take(counters);
        log::info!("perf: {}", last.until(now));
        last = now;
    }
    log::info!("perf total: {}", first.until(last));
    log::logger().flush();
    std::process::exit(0);
}

/// `WITNESS_DEBUG_FAKE_RECORDING=live` (debug builds only).
pub fn fake_live() -> bool {
    static FAKE: OnceLock<bool> = OnceLock::new();
    cfg!(debug_assertions)
        && *FAKE.get_or_init(|| {
            std::env::var("WITNESS_DEBUG_FAKE_RECORDING").is_ok_and(|v| v == "live")
        })
}

/// The status the core would report during the faked recording.
pub fn fake_status(status: &mut AppStatus) {
    if fake_live() {
        status.recording = true;
        status.meeting_id = Some(FAKE_MEETING);
        status.live_captions = true;
    }
}

/// Send the faked recording's events until the process exits.
pub fn start_fake_recording(sink: UiSink) {
    let lines: u64 = std::env::var("WITNESS_DEBUG_LIVE_LINES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let events = move || {
        sink.emit(CoreEvent::RecordingStarted(RecordingStarted {
            meeting_id: FAKE_MEETING,
            trigger: "manual",
            started_at: String::new(),
            live_captions: true,
        }));
        for i in 0..lines {
            sink.emit(CoreEvent::LiveTranscript(fake_line(i)));
        }
        for tick in 0u64.. {
            // Speech-like: both bars move on every tick.
            let wave = (tick as f32 * 1.7).sin().abs();
            sink.emit(CoreEvent::RecordingLevel(RecordingLevel {
                mic_rms: 0.05 + 0.2 * wave,
                loopback_rms: 0.25 - 0.2 * wave,
                elapsed_ms: lines * 6_000 + tick * LEVEL_INTERVAL.as_millis() as u64,
            }));
            std::thread::sleep(LEVEL_INTERVAL);
        }
    };
    if let Err(error) = std::thread::Builder::new()
        .name("fake-recording".into())
        .spawn(events)
    {
        log::error!("fake recording: {error}");
    }
}

/// Caption `i`: 5 to 24 words, the speaker changing every few lines.
fn fake_line(i: u64) -> LiveTranscript {
    let words = 5 + (i * 7) % 20;
    let text: Vec<String> = (0..words)
        .map(|w| format!("caption{}", (i * 31 + w * 17) % 97))
        .collect();
    LiveTranscript {
        meeting_id: FAKE_MEETING,
        track: if (i / 3).is_multiple_of(2) {
            "mic"
        } else {
            "loopback"
        },
        start_ms: i * 6_000,
        end_ms: i * 6_000 + 5_000,
        text: text.join(" "),
    }
}

//! Recording session: two capture threads (mic + loopback) feed one writer
//! thread that resamples to 48 kHz mono i16 and streams two WAVs into
//! `data_dir/rec-tmp/`. Tracks are aligned by QPC timestamps: the later
//! starter gets silence pre-padding, and any gap/drift > 250 ms (device
//! switch, silent loopback stretches) is filled with silence.

use crate::audio_capture::{spawn_capture, CaptureMsg, TrackKind, CAPTURE_QUEUE_CAPACITY};
use crate::live_transcribe::LiveMsg;
use crate::resample::StreamResampler;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const TARGET_RATE: u32 = 48_000;
/// Gap/drift beyond this is corrected with inserted silence.
const GAP_THRESHOLD: u64 = (TARGET_RATE as u64) / 4; // 250 ms
/// A track with nothing to deliver is padded up to this far behind the newest
/// packet. Far above both `GAP_THRESHOLD` (its next packet still gets the exact
/// fill) and any delay between the two capture threads (padding must never
/// overtake real audio, or the fast-clock trim would drop it).
const PAD_MARGIN: u64 = 5 * TARGET_RATE as u64;
/// Silence is written in blocks of at most this many samples.
const SILENCE_BLOCK: u64 = TARGET_RATE as u64;
const LEVEL_INTERVAL: Duration = Duration::from_millis(500);
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);

/// Crash-recovery sidecar written next to the WAVs.
#[derive(Debug, Serialize, Deserialize)]
pub struct RecMeta {
    pub meeting_id: i64,
    pub started_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TrackHealth {
    pub connected: bool,
    pub device_loss_count: u64,
    pub capture_overflow_count: u64,
    pub capture_dropped_ms: u64,
    pub live_dropped_ms: u64,
    pub live_disconnected: bool,
    pub fatal_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct RecordingHealth {
    pub mic: TrackHealth,
    pub loopback: TrackHealth,
    pub writer_error: Option<String>,
}

impl RecordingHealth {
    fn track_mut(&mut self, kind: TrackKind) -> &mut TrackHealth {
        match kind {
            TrackKind::Mic => &mut self.mic,
            TrackKind::Loopback => &mut self.loopback,
        }
    }
}

pub struct RecordingStats {
    pub duration_ms: u64,
    pub health: RecordingHealth,
}

pub struct RecorderHandle {
    pub meeting_id: i64,
    pub started_at: chrono::DateTime<chrono::Local>,
    stop: Arc<AtomicBool>,
    writer: Option<JoinHandle<Result<RecordingStats>>>,
    captures: Vec<JoinHandle<()>>,
}

impl RecorderHandle {
    /// Signals all threads, waits for the WAVs to be finalized.
    pub fn stop(mut self) -> Result<RecordingStats> {
        self.stop.store(true, Ordering::Relaxed);
        for h in self.captures.drain(..) {
            let _ = h.join();
        }
        let stats = self
            .writer
            .take()
            .expect("writer joined twice")
            .join()
            .map_err(|_| anyhow::anyhow!("recording writer thread panicked"))??;
        log::debug!("recording stopped with health: {:?}", stats.health);
        Ok(stats)
    }
}

pub fn wav_paths(rec_dir: &Path, meeting_id: i64) -> (PathBuf, PathBuf, PathBuf) {
    (
        rec_dir.join(format!("{meeting_id}-mic.wav")),
        rec_dir.join(format!("{meeting_id}-loopback.wav")),
        rec_dir.join(format!("{meeting_id}.meta.toml")),
    )
}

struct Track {
    kind: TrackKind,
    writer: hound::WavWriter<BufWriter<File>>,
    resampler: Option<StreamResampler>,
    written: u64, // 48 kHz samples written so far
    /// Part of `written` that `pad_to` added since the last packet.
    padded: u64,
    /// A packet arrived since the last `pad_lagging`.
    delivering: bool,
    sq_sum: f64, // running sum of squares for the level meter
    sq_n: u64,
    /// Tee to the live-transcription worker (dropped when it's disabled).
    live: Option<crossbeam_channel::Sender<LiveMsg>>,
    /// A full live queue is represented by a compact timeline gap instead of
    /// letting live inference block the lossless WAV writer.
    live_gap_48k: u64,
    live_dropped_48k: u64,
    live_disconnected: bool,
}

impl Track {
    fn open(
        kind: TrackKind,
        path: &Path,
        live: Option<crossbeam_channel::Sender<LiveMsg>>,
    ) -> Result<Track> {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: TARGET_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let writer = hound::WavWriter::create(path, spec)
            .with_context(|| format!("creating {}", path.display()))?;
        Ok(Track {
            kind,
            writer,
            resampler: None,
            written: 0,
            padded: 0,
            delivering: false,
            sq_sum: 0.0,
            sq_n: 0,
            live,
            live_gap_48k: 0,
            live_dropped_48k: 0,
            live_disconnected: false,
        })
    }

    fn send_live(&mut self, msg: LiveMsg, timeline_samples: u64) {
        let Some(live) = self.live.as_ref() else {
            return;
        };

        if self.live_gap_48k > 0 {
            match live.try_send(LiveMsg::Silence {
                kind: self.kind,
                count_48k: self.live_gap_48k,
            }) {
                Ok(()) => self.live_gap_48k = 0,
                Err(crossbeam_channel::TrySendError::Full(_)) => {
                    self.live_gap_48k += timeline_samples;
                    self.live_dropped_48k += timeline_samples;
                    return;
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                    log::warn!(
                        "{} live-transcription worker disconnected",
                        self.kind.name()
                    );
                    self.live = None;
                    self.live_gap_48k = 0;
                    self.live_disconnected = true;
                    return;
                }
            }
        }

        match live.try_send(msg) {
            Ok(()) => {}
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.live_gap_48k += timeline_samples;
                self.live_dropped_48k += timeline_samples;
                if self.live_dropped_48k == timeline_samples
                    || self
                        .live_dropped_48k
                        .is_multiple_of(TARGET_RATE as u64 * 10)
                {
                    log::warn!(
                        "{} live-transcription queue full; {:.1}s omitted",
                        self.kind.name(),
                        self.live_dropped_48k as f64 / TARGET_RATE as f64
                    );
                }
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                log::warn!(
                    "{} live-transcription worker disconnected",
                    self.kind.name()
                );
                self.live = None;
                self.live_disconnected = true;
            }
        }
    }

    fn write_samples(&mut self, samples: &[f32]) -> Result<()> {
        for &s in samples {
            let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
            self.writer.write_sample(v)?;
            self.sq_sum += (s as f64) * (s as f64);
        }
        self.sq_n += samples.len() as u64;
        self.written += samples.len() as u64;
        if !samples.is_empty() {
            self.send_live(
                LiveMsg::Audio {
                    kind: self.kind,
                    samples_48k: samples.to_vec(),
                },
                samples.len() as u64,
            );
        }
        Ok(())
    }

    fn write_silence(&mut self, count: u64) -> Result<()> {
        let mut left = count;
        while left > 0 {
            let block = left.min(SILENCE_BLOCK) as u32;
            let mut writer = self.writer.get_i16_writer(block);
            for _ in 0..block {
                writer.write_sample(0i16);
            }
            writer.flush()?;
            left -= block as u64;
        }
        self.written += count;
        if count > 0 {
            self.send_live(
                LiveMsg::Silence {
                    kind: self.kind,
                    count_48k: count,
                },
                count,
            );
        }
        Ok(())
    }

    /// Write the silence of a quiet track up to `target` ahead of time.
    fn pad_to(&mut self, target: u64) -> Result<()> {
        if self.padded == 0 && target > self.written {
            // The resampler still holds the end of the last sound, which
            // belongs before the silence (nothing at 48 kHz).
            if let Some(r) = self.resampler.as_mut() {
                let tail = r.finish()?;
                self.write_samples(&tail)?;
            }
        }
        // Whole 16 kHz samples, so the live timeline doesn't lose the rest.
        let count = target.saturating_sub(self.written) / 3 * 3;
        self.write_silence(count)?;
        self.padded += count;
        Ok(())
    }

    fn take_rms(&mut self) -> f32 {
        let rms = if self.sq_n == 0 {
            0.0
        } else {
            (self.sq_sum / self.sq_n as f64).sqrt() as f32
        };
        self.sq_sum = 0.0;
        self.sq_n = 0;
        rms
    }
}

/// Both tracks plus the shared QPC timeline: everything the writer thread does
/// with one capture message, kept free of threads and clocks so it can be tested.
struct Tracks {
    mic: Track,
    lop: Track,
    /// QPC of the session origin = first packet seen on either track.
    origin: Option<u64>,
    /// Timeline position of the latest timestamped packet, 48 kHz samples.
    now: u64,
}

impl Tracks {
    fn new(mic: Track, lop: Track) -> Tracks {
        Tracks {
            mic,
            lop,
            origin: None,
            now: 0,
        }
    }

    fn track_mut(&mut self, kind: TrackKind) -> &mut Track {
        match kind {
            TrackKind::Mic => &mut self.mic,
            TrackKind::Loopback => &mut self.lop,
        }
    }

    fn apply(&mut self, msg: CaptureMsg, health: &mut RecordingHealth) -> Result<()> {
        match msg {
            CaptureMsg::Format { kind, sample_rate } => {
                let track = self.track_mut(kind);
                // Flush the previous device's resampler tail before
                // switching rates (device change mid-recording).
                if let Some(mut r) = track.resampler.take() {
                    let tail = r.finish()?;
                    track.write_samples(&tail)?;
                }
                track.resampler = Some(StreamResampler::new(sample_rate, TARGET_RATE)?);
                let track_health = health.track_mut(kind);
                track_health.connected = true;
                track_health.fatal_error = None;
            }
            CaptureMsg::Packet {
                kind,
                samples,
                qpc_100ns,
            } => {
                let expected = (qpc_100ns != 0).then(|| {
                    let origin = *self.origin.get_or_insert(qpc_100ns);
                    qpc_100ns
                        .saturating_sub(origin)
                        .saturating_mul(TARGET_RATE as u64)
                        / 10_000_000
                });
                self.now = expected.unwrap_or(self.now);
                let track = self.track_mut(kind);
                track.padded = 0;
                track.delivering = true;
                if track.resampler.is_none() {
                    // Packet before Format shouldn't happen; be safe.
                    track.resampler = Some(StreamResampler::new(TARGET_RATE, TARGET_RATE)?);
                }
                let mut skip = 0usize;
                if let Some(expected) = expected {
                    // Pre-pad late starters / fill gaps (silent
                    // loopback stretches deliver no packets at all).
                    if expected > track.written + GAP_THRESHOLD {
                        track.write_silence(expected - track.written)?;
                    } else if track.written > expected + GAP_THRESHOLD {
                        // Device clock running fast: drop the excess
                        // so tracks can't drift apart unboundedly.
                        // (Skip counted in 48 kHz samples but applied
                        // at device rate — coarse on purpose; the
                        // threshold keeps it from thrashing.)
                        skip = ((track.written - expected - GAP_THRESHOLD / 2) as usize)
                            .min(samples.len());
                    }
                }
                let out = track.resampler.as_mut().unwrap().push(&samples[skip..])?;
                track.write_samples(&out)?;
            }
            CaptureMsg::Overflow {
                kind,
                packets,
                samples,
                sample_rate,
            } => {
                let silence =
                    samples.saturating_mul(TARGET_RATE as u64) / sample_rate.max(1) as u64;
                let track = self.track_mut(kind);
                // Padding may already cover part of the dropped span.
                let covered = silence.min(track.padded);
                track.padded -= covered;
                track.write_silence(silence - covered)?;
                let dropped_ms = samples.saturating_mul(1000) / sample_rate.max(1) as u64;
                let track_health = health.track_mut(kind);
                track_health.capture_overflow_count += packets;
                track_health.capture_dropped_ms += dropped_ms;
                log::warn!(
                    "{} capture overflow: {} packets / {} ms replaced with silence",
                    kind.name(),
                    packets,
                    dropped_ms
                );
            }
            CaptureMsg::DeviceLost { kind } => {
                log::warn!("{} device lost; waiting for reopen", kind.name());
                let track_health = health.track_mut(kind);
                track_health.connected = false;
                track_health.device_loss_count += 1;
            }
            CaptureMsg::Fatal { kind, error } => {
                // Keep recording the surviving track rather than
                // aborting the whole meeting.
                log::error!("{} capture failed permanently: {}", kind.name(), error);
                let track_health = health.track_mut(kind);
                track_health.connected = false;
                track_health.fatal_error = Some(error);
            }
        }
        Ok(())
    }

    /// Keep a track that delivers nothing (loopback while the system is
    /// silent, an unplugged microphone) close behind the timeline. Left to its
    /// next packet or to Stop, hours of silence became one write that stalled
    /// this thread long enough to overflow the capture queue. A track that does
    /// deliver is left alone however far behind it looks: padding would land
    /// inside real audio, or make the fast-clock trim drop some.
    fn pad_lagging(&mut self) -> Result<()> {
        let target = self.now.saturating_sub(PAD_MARGIN);
        for track in [&mut self.mic, &mut self.lop] {
            if !std::mem::take(&mut track.delivering) {
                track.pad_to(target)?;
            }
        }
        Ok(())
    }

    /// Flush resampler tails and pad to a common length, which is returned
    /// (48 kHz samples). The WAVs still have to be finalized.
    fn finish(&mut self) -> Result<u64> {
        for track in [&mut self.mic, &mut self.lop] {
            if let Some(mut r) = track.resampler.take() {
                let tail = r.finish()?;
                track.write_samples(&tail)?;
            }
        }
        let target = self.mic.written.max(self.lop.written);
        for track in [&mut self.mic, &mut self.lop] {
            if track.written < target {
                track.write_silence(target - track.written)?;
            }
        }
        Ok(target)
    }
}

fn sync_live_health(health: &mut RecordingHealth, tracks: &Tracks) {
    for (track, track_health) in [
        (&tracks.mic, &mut health.mic),
        (&tracks.lop, &mut health.loopback),
    ] {
        track_health.live_dropped_ms = track.live_dropped_48k * 1000 / TARGET_RATE as u64;
        track_health.live_disconnected = track.live_disconnected;
    }
}

fn emit_health_if_changed(
    health: &RecordingHealth,
    last_health: &mut RecordingHealth,
    on_health: &impl Fn(RecordingHealth),
) {
    if health != last_health {
        on_health(health.clone());
        *last_health = health.clone();
    }
}

/// Starts a recording and reports capture/runtime health changes. This keeps
/// the application event layer informed about device loss, queue overflow,
/// live-caption loss, and writer failure. Device identifiers or legacy
/// friendly names select endpoints (None = system default).
#[allow(clippy::too_many_arguments)]
pub fn start_with_health(
    rec_dir: &Path,
    meeting_id: i64,
    mic_device: Option<String>,
    loopback_device: Option<String>,
    live: Option<crossbeam_channel::Sender<LiveMsg>>,
    on_level: impl Fn(f32, f32, u64) + Send + 'static,
    on_health: impl Fn(RecordingHealth) + Send + 'static,
) -> Result<RecorderHandle> {
    std::fs::create_dir_all(rec_dir).with_context(|| format!("creating {}", rec_dir.display()))?;
    let (mic_path, loop_path, meta_path) = wav_paths(rec_dir, meeting_id);
    let started_at = chrono::Local::now();

    let meta = RecMeta {
        meeting_id,
        started_at: started_at.to_rfc3339(),
    };
    std::fs::write(&meta_path, toml::to_string(&meta)?)
        .with_context(|| format!("writing {}", meta_path.display()))?;

    let mut tracks = Tracks::new(
        Track::open(TrackKind::Mic, &mic_path, live.clone())?,
        Track::open(TrackKind::Loopback, &loop_path, live)?,
    );

    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = crossbeam_channel::bounded::<CaptureMsg>(CAPTURE_QUEUE_CAPACITY);
    let captures = vec![
        spawn_capture(TrackKind::Mic, stop.clone(), tx.clone(), mic_device),
        spawn_capture(
            TrackKind::Loopback,
            stop.clone(),
            tx.clone(),
            loopback_device,
        ),
    ];
    drop(tx); // writer sees Disconnected once both capture threads exit

    let writer_stop = stop.clone();
    let writer = std::thread::Builder::new()
        .name("rec-writer".into())
        .spawn(move || -> Result<RecordingStats> {
            let mut health = RecordingHealth::default();
            let mut last_health = health.clone();
            let writer_run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || -> Result<RecordingStats> {
                    let mut last_level = Instant::now();
                    let mut last_flush = Instant::now();

                    loop {
                        match rx.recv_timeout(Duration::from_millis(100)) {
                            Ok(msg) => tracks.apply(msg, &mut health)?,
                            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                        }

                        if last_level.elapsed() >= LEVEL_INTERVAL {
                            last_level = Instant::now();
                            tracks.pad_lagging()?;
                            let (mic, lop) = (&mut tracks.mic, &mut tracks.lop);
                            let elapsed_ms =
                                mic.written.max(lop.written) * 1000 / TARGET_RATE as u64;
                            on_level(mic.take_rms(), lop.take_rms(), elapsed_ms);
                            sync_live_health(&mut health, &tracks);
                            emit_health_if_changed(&health, &mut last_health, &on_health);
                        }
                        if last_flush.elapsed() >= FLUSH_INTERVAL {
                            last_flush = Instant::now();
                            let (mic, lop) = (&mut tracks.mic, &mut tracks.lop);
                            mic.writer.flush().context("flushing microphone WAV")?;
                            lop.writer.flush().context("flushing loopback WAV")?;
                        }
                    }

                    let duration_ms = tracks.finish()? * 1000 / TARGET_RATE as u64;
                    sync_live_health(&mut health, &tracks);
                    emit_health_if_changed(&health, &mut last_health, &on_health);
                    tracks.mic.writer.finalize()?;
                    tracks.lop.writer.finalize()?;
                    Ok(RecordingStats {
                        duration_ms,
                        health: health.clone(),
                    })
                },
            ));
            let writer_result = match writer_run {
                Ok(result) => result,
                Err(payload) => {
                    let message = payload
                        .downcast_ref::<&str>()
                        .map(|message| (*message).to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "unknown panic".to_string());
                    Err(anyhow::anyhow!("recording writer panicked: {message}"))
                }
            };

            if let Err(error) = &writer_result {
                health.writer_error = Some(format!("{error:#}"));
                on_health(health.clone());
                writer_stop.store(true, Ordering::Relaxed);
                log::error!("recording writer failed: {error:#}");
            }
            writer_result
        })
        .expect("spawn rec-writer thread");

    Ok(RecorderHandle {
        meeting_id,
        started_at,
        stop,
        writer: Some(writer),
        captures,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_live_queue_becomes_an_explicit_timeline_gap() {
        let path = std::env::temp_dir().join(format!(
            "witness-live-backpressure-{}-{:?}.wav",
            std::process::id(),
            std::thread::current().id()
        ));
        let (tx, rx) = crossbeam_channel::bounded(1);
        tx.send(LiveMsg::Silence {
            kind: TrackKind::Mic,
            count_48k: 1,
        })
        .unwrap();
        let mut track = Track::open(TrackKind::Mic, &path, Some(tx)).unwrap();

        track.send_live(
            LiveMsg::Audio {
                kind: TrackKind::Mic,
                samples_48k: vec![0.0; 480],
            },
            480,
        );
        assert_eq!(track.live_gap_48k, 480);
        assert_eq!(track.live_dropped_48k, 480);

        let _ = rx.recv().unwrap();
        track.send_live(
            LiveMsg::Audio {
                kind: TrackKind::Mic,
                samples_48k: vec![0.0; 240],
            },
            240,
        );
        match rx.recv().unwrap() {
            LiveMsg::Silence { kind, count_48k } => {
                assert_eq!(kind, TrackKind::Mic);
                assert_eq!(count_48k, 480);
            }
            LiveMsg::Audio { .. } => panic!("expected compacted timeline gap"),
        }
        assert_eq!(track.live_gap_48k, 240);
        assert_eq!(track.live_dropped_48k, 720);

        drop(track);
        let _ = std::fs::remove_file(path);
    }

    enum Step {
        Msg(CaptureMsg),
        /// The writer thread's 500 ms timer.
        Tick,
    }

    /// The 10 ms packet `i` of a track, never zero so that audio cannot hide
    /// in padding.
    fn packet(kind: TrackKind, rate: u32, i: u64) -> CaptureMsg {
        CaptureMsg::Packet {
            kind,
            samples: vec![0.1 + (i % 800) as f32 / 1000.0; rate as usize / 100],
            qpc_100ns: 1_000_000_000 + i * 100_000,
        }
    }

    /// 25 s of packets. `on(track, i)` says whether a track delivers packet
    /// `i`; `extra(i)` adds steps after it.
    fn script(
        lop_rate: u32,
        on: impl Fn(TrackKind, u64) -> bool,
        extra: impl Fn(u64) -> Vec<Step>,
    ) -> Vec<Step> {
        let rates = [
            (TrackKind::Mic, TARGET_RATE),
            (TrackKind::Loopback, lop_rate),
        ];
        let mut steps: Vec<Step> = rates
            .iter()
            .map(|&(kind, sample_rate)| Step::Msg(CaptureMsg::Format { kind, sample_rate }))
            .collect();
        for i in 0..2_500u64 {
            for (kind, rate) in rates {
                if on(kind, i) {
                    steps.push(Step::Msg(packet(kind, rate, i)));
                }
            }
            steps.extend(extra(i));
            if i % 50 == 49 {
                steps.push(Step::Tick);
            }
        }
        steps
    }

    struct Session {
        mic: Vec<i16>,
        lop: Vec<i16>,
        /// Most samples one step added to one track: how long the writer
        /// thread can keep the capture queue waiting.
        longest: u64,
    }

    /// Runs a script; without `pad`, silence is only written when the next
    /// packet or the end of the recording asks for it.
    fn run(
        steps: Vec<Step>,
        pad: bool,
        live: Option<crossbeam_channel::Sender<LiveMsg>>,
    ) -> Session {
        static RUNS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "witness-rec-script-{}-{}",
            std::process::id(),
            RUNS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (mic, lop, _) = wav_paths(&dir, 1);
        let mut tracks = Tracks::new(
            Track::open(TrackKind::Mic, &mic, live.clone()).unwrap(),
            Track::open(TrackKind::Loopback, &lop, live).unwrap(),
        );
        let mut health = RecordingHealth::default();
        let mut longest = 0;
        for step in steps.into_iter().map(Some).chain([None]) {
            let before = (tracks.mic.written, tracks.lop.written);
            match step {
                Some(Step::Msg(msg)) => tracks.apply(msg, &mut health).unwrap(),
                Some(Step::Tick) if pad => tracks.pad_lagging().unwrap(),
                Some(Step::Tick) => {}
                None => drop(tracks.finish().unwrap()),
            }
            longest = longest
                .max(tracks.mic.written - before.0)
                .max(tracks.lop.written - before.1);
        }
        tracks.mic.writer.finalize().unwrap();
        tracks.lop.writer.finalize().unwrap();
        let [mic, lop] = [mic, lop].map(|path| {
            let mut reader = hound::WavReader::open(path).unwrap();
            reader.samples::<i16>().map(|s| s.unwrap()).collect()
        });
        let _ = std::fs::remove_dir_all(&dir);
        Session { mic, lop, longest }
    }

    /// A long-silent loopback used to be written as one burst when sound
    /// returned or at Stop. Past ~2.5 s of writing, that overflowed the
    /// capture queue and cost microphone audio.
    #[test]
    fn silent_track_never_becomes_one_long_burst() {
        for (name, resumes_at) in [("sound returns", 2_200), ("silent until Stop", u64::MAX)] {
            let steps = || {
                script(
                    TARGET_RATE,
                    |kind, i| kind == TrackKind::Mic || i >= resumes_at,
                    |_| Vec::new(),
                )
            };
            let (before, after) = (run(steps(), false, None), run(steps(), true, None));
            assert!(before.longest > 20 * TARGET_RATE as u64, "{name}");
            assert!(
                after.longest <= PAD_MARGIN + TARGET_RATE as u64,
                "{name}: one step wrote {} samples",
                after.longest
            );
            assert!(before.mic == after.mic && before.lop == after.lop, "{name}");
        }
    }

    #[test]
    fn padding_as_it_goes_leaves_48k_recordings_identical() {
        type On = fn(TrackKind, u64) -> bool;
        type Extra = fn(u64) -> Vec<Step>;
        fn overflow(kind: TrackKind, seconds: u64) -> Step {
            Step::Msg(CaptureMsg::Overflow {
                kind,
                packets: seconds * 100,
                samples: seconds * TARGET_RATE as u64,
                sample_rate: TARGET_RATE,
            })
        }
        let none: Extra = |_| Vec::new();
        let cases: [(&str, On, Extra); 6] = [
            ("both run", |_, _| true, none),
            (
                "bursts of sound",
                |kind, i| kind == TrackKind::Mic || i % 900 < 117,
                none,
            ),
            (
                "microphone unplugged",
                |kind, i| kind == TrackKind::Loopback || !(400..1_721).contains(&i),
                none,
            ),
            (
                "short gaps",
                |kind, i| kind == TrackKind::Mic || i % 200 < 120,
                none,
            ),
            // The writer stalled for 9 s: both tracks lose the same span, but
            // the timer fires between the two reports.
            (
                "overflow on both",
                |kind, i| !(800..1_700 + (kind == TrackKind::Mic) as u64).contains(&i),
                |i| match i {
                    1_699 => vec![
                        overflow(TrackKind::Mic, 9),
                        Step::Msg(packet(TrackKind::Mic, TARGET_RATE, 1_700)),
                        Step::Tick,
                        overflow(TrackKind::Loopback, 9),
                    ],
                    _ => Vec::new(),
                },
            ),
            // Sound returns while the queue is full, then goes away again.
            (
                "overflow after silence",
                |kind, i| kind == TrackKind::Mic || i < 300,
                |i| match i {
                    1_500 | 1_700 => vec![overflow(TrackKind::Loopback, 1)],
                    _ => Vec::new(),
                },
            ),
        ];
        for (name, on, extra) in cases {
            let steps = || script(TARGET_RATE, on, extra);
            let (before, after) = (run(steps(), false, None), run(steps(), true, None));
            assert!(before.mic == after.mic, "{name}: microphone changed");
            assert!(before.lop == after.lop, "{name}: loopback changed");
        }
    }

    /// Without a timestamp on the leading track there is no shared timeline
    /// to pad against, and padding ahead of it would trim real audio later.
    #[test]
    fn a_track_without_timestamps_never_pushes_the_other_ahead() {
        let steps = || {
            let mut steps = script(
                TARGET_RATE,
                |kind, i| kind == TrackKind::Mic || i >= 2_000,
                |_| Vec::new(),
            );
            for step in &mut steps {
                if let Step::Msg(CaptureMsg::Packet {
                    kind: TrackKind::Mic,
                    qpc_100ns,
                    ..
                }) = step
                {
                    *qpc_100ns = 0;
                }
            }
            steps
        };
        let (before, after) = (run(steps(), false, None), run(steps(), true, None));
        assert!(before.mic == after.mic && before.lop == after.lop);
    }

    /// Padding is for a track that delivers nothing. One that does deliver
    /// must not be touched, however far off its or the other track's clock is.
    #[test]
    fn a_delivering_track_is_never_padded() {
        let mic_only_qpc = |f: fn(u64) -> u64, target: TrackKind, from: u64| {
            let mut steps = script(
                TARGET_RATE,
                |kind, i| kind != target || i >= from,
                |_| Vec::new(),
            );
            for step in &mut steps {
                if let Step::Msg(CaptureMsg::Packet {
                    kind, qpc_100ns, ..
                }) = step
                {
                    if *kind == target {
                        *qpc_100ns = f(*qpc_100ns);
                    }
                }
            }
            run(steps, true, None)
        };
        // Late microphone without timestamps: silence may precede it, but
        // none may land inside it.
        let s = mic_only_qpc(|_| 0, TrackKind::Mic, 1_000);
        let start = s.mic.iter().position(|&v| v != 0).unwrap();
        assert!(s.mic[start..start + 1_500 * 480].iter().all(|&v| v != 0));

        // Loopback stamped a minute ahead: the microphone keeps every sample.
        let s = mic_only_qpc(|q| q + 600_000_000, TrackKind::Loopback, 0);
        assert!(s.mic[..2_500 * 480].iter().all(|&v| v != 0));
    }

    /// At other device rates the resampler still holds the end of the last
    /// sound when silence begins; it belongs before the padding, not after.
    #[test]
    fn resampler_tail_stays_in_front_of_the_padding() {
        let steps = || {
            script(
                44_100,
                |kind, i| kind == TrackKind::Mic || !(500..2_000).contains(&i),
                |_| Vec::new(),
            )
        };
        let (before, after) = (run(steps(), false, None), run(steps(), true, None));
        // The tail can move the common end by up to two resampler blocks.
        let all = 25 * 48_000;
        assert!(before.mic[..all] == after.mic[..all]);
        assert!(before.lop.len().abs_diff(after.lop.len()) <= 2_300);
        // Sound from 0-5 s and 20-25 s, give or take the filter delay.
        let is_sound = |s: &&i16| s.unsigned_abs() > 1_000;
        let silence = &after.lop[5 * 48_000 + 100..20 * 48_000];
        assert_eq!(silence.iter().filter(is_sound).count(), 0);
        // Without padding the end of the sound waits for the next packet.
        let misplaced = &before.lop[20 * 48_000..20 * 48_000 + 100];
        assert!(misplaced.iter().filter(is_sound).count() > 0);
        let sound = after.lop.iter().filter(is_sound).count();
        assert!(sound.abs_diff(10 * 48_000) < 200, "{sound}");
    }

    #[test]
    fn live_captions_see_the_same_timeline() {
        let steps = || {
            script(
                TARGET_RATE,
                |kind, i| kind == TrackKind::Mic || !(500..2_001).contains(&i),
                |_| Vec::new(),
            )
        };
        let positions = |pad| {
            let (tx, rx) = crossbeam_channel::unbounded();
            run(steps(), pad, Some(tx));
            // The live worker's own clock: 16 kHz samples, silence / 3.
            let mut at = 0;
            let mut audio = Vec::new();
            for msg in rx {
                match msg {
                    LiveMsg::Audio {
                        kind: TrackKind::Loopback,
                        samples_48k,
                    } => {
                        audio.push(at);
                        at += samples_48k.len() as u64 / 3;
                    }
                    LiveMsg::Silence {
                        kind: TrackKind::Loopback,
                        count_48k,
                    } => at += count_48k / 3,
                    _ => {}
                }
            }
            audio
        };
        assert_eq!(positions(false), positions(true));
    }

    /// Real-device smoke test (needs a default mic + render device):
    /// `cargo test capture_smoke -- --ignored --nocapture`
    /// Set WITNESS_TEST_MIC / WITNESS_TEST_LOOPBACK to exercise named devices.
    #[test]
    #[ignore]
    fn capture_smoke() {
        let dir = std::env::temp_dir().join(format!("witness-rec-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let mic_dev = std::env::var("WITNESS_TEST_MIC").ok();
        let loop_dev = std::env::var("WITNESS_TEST_LOOPBACK").ok();
        let handle = start_with_health(
            &dir,
            1,
            mic_dev,
            loop_dev,
            None,
            |mic, lop, ms| {
                println!("level mic={mic:.4} loop={lop:.4} at {ms} ms");
            },
            |_| {},
        )
        .unwrap();
        std::thread::sleep(Duration::from_secs(4));
        let stats = handle.stop().unwrap();
        println!("recorded {} ms", stats.duration_ms);
        assert!(
            stats.duration_ms >= 2_500,
            "too short: {} ms",
            stats.duration_ms
        );

        let (mic, lop, meta) = wav_paths(&dir, 1);
        assert!(meta.exists());
        for path in [mic, lop] {
            let reader = hound::WavReader::open(&path).unwrap();
            let spec = reader.spec();
            assert_eq!(spec.sample_rate, TARGET_RATE);
            assert_eq!(spec.channels, 1);
            assert!(
                reader.duration() as u64 * 1000 / TARGET_RATE as u64 >= 2_500,
                "{} too short",
                path.display()
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

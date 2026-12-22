//! Post-meeting processing: a single FIFO worker thread that turns raw WAVs
//! into transcript + archived Opus. Engines are loaded per job and dropped
//! right after so VRAM is freed between meetings.

use crate::db::{Db, NewSegment, NewSpeaker};
use crate::settings::{Engine, Settings};
use crate::{asr, diarize, encoder, ml_scheduler, models, resample, speaker_id, vad};
use anyhow::{bail, Context, Result};
use crossbeam_channel::{Receiver, Sender, TrySendError};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct Job {
    pub meeting_id: i64,
    /// false = encode-only (auto_transcribe off).
    pub transcribe: bool,
    /// Engine override (retranscribe menu); None = settings default.
    pub engine: Option<Engine>,
}

#[derive(Debug)]
pub enum PipelineEvent {
    Progress {
        meeting_id: i64,
        stage: &'static str,
        pct: f32,
    },
    /// The archive is stored, so the audio is playable; the transcript may
    /// still be on its way.
    Archived,
    /// `rtf` = audio seconds per wall-clock second of transcription (a low
    /// number on a GPU box usually means the CUDA EP silently fell back to
    /// CPU — surfaced so that failure mode is visible).
    Complete {
        meeting_id: i64,
        rtf: Option<f32>,
    },
    Failed {
        meeting_id: i64,
        error: String,
    },
}

pub struct Pipeline {
    wake: Sender<()>,
    current: Arc<Mutex<Option<i64>>>,
    progress: Arc<Mutex<Option<PipelineProgress>>>,
    control: Arc<Mutex<()>>,
    db: Arc<Db>,
}

#[derive(Debug, Clone)]
pub struct PipelineProgress {
    pub stage: String,
    pub pct: f32,
}

impl Pipeline {
    /// The database is the source of truth; the bounded channel only wakes
    /// the worker. Re-enqueueing upgrades an encode-only job and increments
    /// its revision, so a user retranscription request cannot be swallowed by
    /// work that was already queued or running.
    pub fn enqueue(&self, job: Job) -> Result<()> {
        let engine = job.engine.map(|engine| engine.to_string());
        self.db
            .save_pipeline_job(job.meeting_id, job.transcribe, engine.as_deref())?;
        match self.wake.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => Ok(()),
            Err(TrySendError::Disconnected(())) => bail!("pipeline worker is unavailable"),
        }
    }

    pub fn current_meeting(&self) -> Option<i64> {
        *self.current.lock().unwrap()
    }

    /// Most recent processing stage, retained for status polling when a UI
    /// opens after the corresponding progress event was emitted.
    pub fn progress(&self) -> Option<PipelineProgress> {
        self.progress.lock().unwrap().clone()
    }

    /// Cancel queued/failed work. The dequeue gate closes the race where a
    /// worker could otherwise claim the job between a purge check and delete.
    pub fn cancel(&self, meeting_id: i64) -> Result<bool> {
        let _control = self.control.lock().unwrap();
        if self.current_meeting() == Some(meeting_id) {
            bail!("meeting {meeting_id} is currently being processed");
        }
        self.db.cancel_pipeline_job(meeting_id)
    }

    pub fn queue_len(&self) -> usize {
        let count = self.db.pipeline_job_count().unwrap_or_default();
        count.saturating_sub(usize::from(self.current_meeting().is_some()))
    }
}

fn persisted_job(job: &crate::db::PersistedPipelineJob) -> Job {
    Job {
        meeting_id: job.meeting_id,
        transcribe: job.transcribe,
        engine: match job.engine.as_deref() {
            Some("parakeet") => Some(Engine::Parakeet),
            Some("whisper") => Some(Engine::Whisper),
            Some(other) => {
                log::warn!(
                    "pipeline job {} has unknown engine {other:?}; using the configured default",
                    job.meeting_id
                );
                None
            }
            None => None,
        },
    }
}

pub fn spawn(
    db: Arc<Db>,
    settings: Arc<Mutex<Settings>>,
    on_event: impl Fn(PipelineEvent) + Send + Sync + 'static,
) -> Pipeline {
    let (wake, rx): (Sender<()>, Receiver<()>) = crossbeam_channel::bounded(1);
    let current = Arc::new(Mutex::new(None));
    let current_worker = current.clone();
    let progress = Arc::new(Mutex::new(None));
    let progress_worker = progress.clone();
    let control = Arc::new(Mutex::new(()));
    let worker_control = control.clone();
    let worker_db = db.clone();

    std::thread::Builder::new()
        .name("pipeline".into())
        .spawn(move || {
            while rx.recv().is_ok() {
                loop {
                    let saved = {
                        let _control = worker_control.lock().unwrap();
                        match worker_db.next_pipeline_job() {
                            Ok(Some(job)) => {
                                *current_worker.lock().unwrap() = Some(job.meeting_id);
                                job
                            }
                            Ok(None) => break,
                            Err(error) => {
                                log::error!("could not read the durable pipeline queue: {error:#}");
                                break;
                            }
                        }
                    };
                    let job = persisted_job(&saved);
                    let meeting_id = job.meeting_id;
                    *progress_worker.lock().unwrap() = None;
                    let emit = |event: PipelineEvent| {
                        match &event {
                            PipelineEvent::Progress { stage, pct, .. } => {
                                *progress_worker.lock().unwrap() = Some(PipelineProgress {
                                    stage: (*stage).to_string(),
                                    pct: *pct,
                                });
                            }
                            PipelineEvent::Complete { .. } | PipelineEvent::Failed { .. } => {
                                *progress_worker.lock().unwrap() = None;
                            }
                            PipelineEvent::Archived => {}
                        }
                        on_event(event);
                    };
                    let result = process(
                        &worker_db,
                        &settings,
                        &job,
                        saved.revision,
                        asr::create_engine,
                        &emit,
                    );
                    *current_worker.lock().unwrap() = None;
                    match result {
                        Ok(rtf) => match worker_db
                            .complete_pipeline_job(meeting_id, saved.revision)
                        {
                            Ok(true) => {
                                emit(PipelineEvent::Complete { meeting_id, rtf });
                            }
                            Ok(false) => {
                                log::info!(
                                    "pipeline job {meeting_id} was updated while running; processing the new revision"
                                );
                            }
                            Err(error) => {
                                log::error!(
                                    "pipeline job {meeting_id} completed but its queue record could not be removed: {error:#}"
                                );
                                emit(PipelineEvent::Failed {
                                    meeting_id,
                                    error: format!("processing completed but queue commit failed: {error:#}"),
                                });
                                break;
                            }
                        },
                        Err(error) => {
                            let message = format!("{error:#}");
                            log::error!("pipeline job for meeting {meeting_id} failed: {message}");
                            match worker_db.fail_pipeline_job(
                                meeting_id,
                                saved.revision,
                                &message,
                            ) {
                                Ok(true) => {
                                    let transcript_committed = worker_db
                                        .get_meeting(meeting_id)
                                        .ok()
                                        .flatten()
                                        .is_some_and(|meeting| meeting.status == "transcribed");
                                    if !transcript_committed {
                                        let _ = worker_db.set_status(meeting_id, "failed");
                                    }
                                    emit(PipelineEvent::Failed {
                                        meeting_id,
                                        error: message,
                                    });
                                }
                                Ok(false) => log::info!(
                                    "failed pipeline job {meeting_id} was superseded; retrying the new revision"
                                ),
                                Err(db_error) => {
                                    let _ = worker_db.set_status(meeting_id, "failed");
                                    emit(PipelineEvent::Failed {
                                        meeting_id,
                                        error: format!(
                                            "{message}; additionally could not save failure state: {db_error:#}"
                                        ),
                                    });
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        })
        .expect("spawn pipeline thread");

    if db.pipeline_job_count().unwrap_or_default() > 0 {
        let _ = wake.try_send(());
    }

    Pipeline {
        wake,
        current,
        progress,
        control,
        db,
    }
}

fn load_wav_16k(path: &Path) -> Result<Vec<f32>> {
    let reader =
        hound::WavReader::open(path).with_context(|| format!("opening {}", path.display()))?;
    let spec = reader.spec();
    anyhow::ensure!(spec.channels == 1, "{} is not mono", path.display());
    anyhow::ensure!(
        spec.sample_format == hound::SampleFormat::Int && spec.bits_per_sample == 16,
        "{} is not 16-bit PCM",
        path.display()
    );
    let mut resampler = resample::StreamResampler::new(spec.sample_rate, 16_000)?;
    let frames = reader.duration() as u64;
    // `finish` runs past the exact length by up to two resampler blocks; a
    // Vec that has to grow for them doubles, gigabytes on long recordings.
    let expected = (frames * 16_000).div_ceil(spec.sample_rate as u64) + 2048;
    let mut output = Vec::with_capacity(expected as usize);
    // hound only decodes sample by sample; the data chunk is plain PCM.
    let mut pcm = reader.into_inner();
    let mut bytes = vec![0u8; 32_768];
    let mut input = Vec::with_capacity(bytes.len() / 2);
    let mut left = frames as usize * 2;
    while left > 0 {
        let block = &mut bytes[..left.min(32_768)];
        pcm.read_exact(block)
            .with_context(|| format!("reading {}", path.display()))?;
        input.clear();
        input.extend(
            block
                .chunks_exact(2)
                .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0),
        );
        output.append(&mut resampler.push(&input)?);
        left -= block.len();
    }
    output.append(&mut resampler.finish()?);
    Ok(output)
}

fn transcribe_chunks(
    engine: &mut dyn asr::AsrEngine,
    track: &[f32],
    chunks: &[vad::SpeechChunk],
    progress_base: f32,
    progress_span: f32,
    junk_phrases: &[String],
    progress: &impl Fn(&'static str, f32),
) -> Result<Vec<asr::AsrSegment>> {
    let total_ms = vad::total_ms(chunks).max(1);
    let mut done_ms = 0u64;
    // Shortest first: CUDA plans its convolutions anew whenever the input
    // length differs from the previous call's, and equal lengths are common.
    let mut order: Vec<usize> = (0..chunks.len()).collect();
    order.sort_by_key(|&i| chunks[i].len());
    let mut by_chunk = vec![Vec::new(); chunks.len()];
    for i in order {
        let samples = chunks[i].samples(track);
        let mut transcribed = {
            let _permit = ml_scheduler::batch();
            engine.transcribe(samples, chunks[i].start_ms)?
        };
        transcribed.retain(|segment| !asr::is_junk_text_with(&segment.text, junk_phrases));
        by_chunk[i] = transcribed;
        done_ms += samples.len() as u64 / 16;
        progress(
            "asr",
            progress_base + progress_span * done_ms as f32 / total_ms as f32,
        );
    }
    Ok(by_chunk.into_iter().flatten().collect())
}

fn extend_capped(output: &mut Vec<f32>, input: &[f32], max_samples: usize) {
    let remaining = max_samples.saturating_sub(output.len());
    output.extend_from_slice(&input[..input.len().min(remaining)]);
}

/// Wall time per stage of one job, for the log. Stages overlap, so they add
/// up to more than the job took.
struct Stages {
    started: Instant,
    times: Mutex<Vec<(&'static str, f32)>>,
}

impl Stages {
    fn new() -> Stages {
        Stages {
            started: Instant::now(),
            times: Mutex::new(Vec::new()),
        }
    }

    fn time<T>(&self, stage: &'static str, work: impl FnOnce() -> T) -> T {
        let started = Instant::now();
        let out = work();
        let secs = started.elapsed().as_secs_f32();
        self.times.lock().unwrap().push((stage, secs));
        out
    }

    fn summary(&self) -> String {
        let times = self.times.lock().unwrap();
        let stages: Vec<String> = times.iter().map(|(s, t)| format!("{s} {t:.1}s")).collect();
        format!(
            "{:.1}s total ({})",
            self.started.elapsed().as_secs_f32(),
            stages.join(", ")
        )
    }
}

fn join<T>(handle: std::thread::ScopedJoinHandle<'_, Result<T>>, what: &str) -> Result<T> {
    handle
        .join()
        .unwrap_or_else(|_| Err(anyhow::anyhow!("{what} panicked")))
}

/// Recordings up to this long hold both 16 kHz tracks in memory at once (up
/// to ~900 MB) so the loopback track is prepared while the mic is transcribed.
const PARALLEL_TRACKS_MAX_SECS: f32 = 2.0 * 3600.0;

/// Free video memory needed to load the diarizer and the voice-print model
/// (under 1.5 GB) beside Parakeet (about 3.5 GB). With less they load after
/// Parakeet is dropped.
const OVERLAP_VIDEO_MEMORY: u64 = 6 << 30;

/// Extra room needed when live captions are on: the next call loads its own
/// Parakeet while a paused job still holds its models.
const LIVE_VIDEO_MEMORY: u64 = 4 << 30;

/// Where a job's two tracks come from.
enum Source {
    Wavs(PathBuf, PathBuf),
    Archive(PathBuf),
}

struct Track {
    samples: Vec<f32>,
    chunks: Vec<vad::SpeechChunk>,
}

impl Source {
    fn prepare(&self, track: encoder::ArchiveTrack) -> Result<Track> {
        let samples = match (self, track) {
            (Source::Wavs(mic, _), encoder::ArchiveTrack::Mic) => load_wav_16k(mic)?,
            (Source::Wavs(_, lop), encoder::ArchiveTrack::Loopback) => load_wav_16k(lop)?,
            (Source::Archive(path), track) => encoder::decode_opus_track_16k(path, track)?,
        };
        let chunks = vad::chunk_speech(&samples);
        Ok(Track { samples, chunks })
    }
}

/// The models that work out who is speaking on the loopback track.
#[derive(Default)]
struct VoiceModels {
    diarizer: Option<diarize::Diarizer>,
    embedder: Option<speaker_id::Embedder>,
}

impl VoiceModels {
    fn load(models_dir: &Path, cuda: bool) -> Result<VoiceModels> {
        let diarizer = if models::sortformer_path(models_dir).is_some() {
            Some(diarize::Diarizer::load(models_dir, cuda)?)
        } else {
            log::warn!("Diarization model missing — labelling all remote speech S1");
            None
        };
        let embedder = if models::speaker_id_path(models_dir).is_some() {
            let _permit = ml_scheduler::batch_load();
            speaker_id::Embedder::new(models_dir, cuda)
                .map_err(|e| log::warn!("speaker-ID model unavailable: {e:#}"))
                .ok()
        } else {
            None
        };
        Ok(VoiceModels { diarizer, embedder })
    }
}

type CreateEngine = fn(Engine, &Path) -> Result<Box<dyn asr::AsrEngine>>;

/// What a job needs from the settings, read once at its start.
struct JobConfig {
    models_dir: PathBuf,
    engine: Engine,
    create_engine: CreateEngine,
    threshold: f32,
    junk_phrases: Vec<String>,
    live_captions: bool,
}

/// One job: transcript (if requested) and archive side by side, then the WAV
/// cleanup. Either side failing fails the job without undoing the other, and
/// a retry repeats only what is missing.
fn process(
    db: &Db,
    settings: &Mutex<Settings>,
    job: &Job,
    revision: i64,
    create_engine: CreateEngine,
    on_event: &(impl Fn(PipelineEvent) + Sync),
) -> Result<Option<f32>> {
    let meeting_id = job.meeting_id;
    let progress = |stage: &'static str, pct: f32| {
        on_event(PipelineEvent::Progress {
            meeting_id,
            stage,
            pct: pct * 100.0,
        });
    };

    let meeting = db
        .get_meeting(meeting_id)?
        .with_context(|| format!("meeting {meeting_id} not in database"))?;

    let (rec_dir, audio_dir, bitrate, config) = {
        let s = settings.lock().unwrap();
        (
            s.rec_tmp_dir(),
            s.audio_dir(),
            s.opus_bitrate_kbps,
            JobConfig {
                models_dir: s.models_dir(),
                engine: job.engine.unwrap_or(s.engine),
                create_engine,
                threshold: s.speaker_match_threshold,
                junk_phrases: s.junk_phrases.clone(),
                live_captions: s.live_transcribe,
            },
        )
    };
    let (mic_wav, loop_wav, meta_path) = crate::recorder::wav_paths(&rec_dir, meeting_id);
    let have_wavs = mic_wav.exists() && loop_wav.exists();
    let source = if have_wavs {
        Source::Wavs(mic_wav.clone(), loop_wav.clone())
    } else if let Some(relative) = &meeting.audio_path {
        Source::Archive(
            crate::service::library::safe_archive_path(&audio_dir, relative)
                .map_err(anyhow::Error::msg)?,
        )
    } else if job.transcribe {
        bail!("no source audio for meeting {meeting_id}");
    } else {
        bail!("cannot encode: WAV files missing");
    };

    let stages = Stages::new();
    if job.transcribe {
        db.set_status(meeting_id, "processing")?;
    }
    // Until then the job's progress is the transcription's.
    let transcription_over = AtomicBool::new(!job.transcribe);
    let (transcribed, archived) = std::thread::scope(|scope| {
        // ---- Opus archive (idempotent: skipped when already encoded) ----
        let archive = meeting.audio_path.is_none().then(|| {
            let encode = || {
                let encode_progress = |p| {
                    if transcription_over.load(Ordering::Relaxed) {
                        progress("encode", p);
                    }
                };
                encode_progress(0.0);
                let file_name = format!("{meeting_id}.opus");
                stages.time("encode", || {
                    encoder::encode_opus(
                        &mic_wav,
                        &loop_wav,
                        &audio_dir.join(&file_name),
                        bitrate,
                        encode_progress,
                    )
                })?;
                db.set_audio_path(meeting_id, &file_name)?;
                on_event(PipelineEvent::Archived);
                Ok(())
            };
            scope.spawn(encode)
        });
        let transcribed = if job.transcribe {
            transcribe(
                db, &config, &source, meeting_id, revision, &stages, &progress,
            )
            .map(Some)
        } else {
            Ok(None)
        };
        transcription_over.store(true, Ordering::Relaxed);
        let archived = archive.map_or(Ok(()), |handle| join(handle, "archiving"));
        (transcribed, archived)
    });
    log::info!("meeting {meeting_id}: {}", stages.summary());
    let rtf = match (transcribed, archived) {
        (Ok(rtf), Ok(())) => rtf,
        (Err(error), Err(archive_error)) => {
            log::error!("meeting {meeting_id}: archiving failed too: {archive_error:#}");
            return Err(error);
        }
        (Err(error), Ok(())) | (Ok(_), Err(error)) => return Err(error),
    };

    // WAVs are only removed once transcript (if requested) and Opus both exist.
    let stored = !job.transcribe
        || db
            .get_meeting(meeting_id)?
            .is_some_and(|m| m.status == "transcribed");
    if have_wavs && stored {
        let mut cleanup_errors = Vec::new();
        for path in [&mic_wav, &loop_wav, &meta_path] {
            if let Err(error) = std::fs::remove_file(path) {
                if error.kind() != std::io::ErrorKind::NotFound {
                    cleanup_errors.push(format!("{}: {error}", path.display()));
                }
            }
        }
        if !cleanup_errors.is_empty() {
            bail!(
                "archive committed but raw recording cleanup failed: {}",
                cleanup_errors.join("; ")
            );
        }
    }
    Ok(rtf)
}

/// Transcribe, diarize and store; returns the realtime factor.
fn transcribe(
    db: &Db,
    config: &JobConfig,
    source: &Source,
    meeting_id: i64,
    revision: i64,
    stages: &Stages,
    progress: &(impl Fn(&'static str, f32) + Sync),
) -> Result<f32> {
    use encoder::ArchiveTrack::{Loopback, Mic};
    let JobConfig {
        models_dir,
        engine: engine_kind,
        threshold,
        junk_phrases,
        ..
    } = config;
    let work_started = Instant::now();
    if let Source::Archive(path) = source {
        if !path.exists() {
            bail!(
                "no source audio: WAVs cleaned up and {} missing",
                path.display()
            );
        }
    }
    progress("vad", 0.0);

    // Repair/flag CUDA library resolution before ort can silently fall back
    // to CPU; the warning lands next to this job's rtf line. Before any
    // thread of this job starts, since it may change PATH.
    let cuda = crate::gpu::preflight().ready();
    let needed = if config.live_captions {
        OVERLAP_VIDEO_MEMORY + LIVE_VIDEO_MEMORY
    } else {
        OVERLAP_VIDEO_MEMORY
    };
    let overlap_models =
        !cuda || crate::gpu::free_video_memory().is_some_and(|free| free >= needed);

    let (audio_secs, mic_kept_ms, mic_segments, loop_segments, loopback, voices) =
        std::thread::scope(|scope| {
            // Model loads are seconds of single-threaded setup inside ONNX
            // Runtime, so they run beside the work that doesn't need them.
            let engine = scope.spawn(|| {
                stages.time("load ASR", || {
                    let _permit = ml_scheduler::batch();
                    (config.create_engine)(*engine_kind, models_dir)
                })
            });
            let (loopback_tx, loopback_rx) = crossbeam_channel::bounded(1);
            let prepare_loopback = move || {
                let track = stages.time("prepare loopback", || source.prepare(Loopback));
                let speech = track.as_ref().is_ok_and(|t| !t.chunks.is_empty());
                let wanted = loopback_tx.send(track).is_ok();
                if speech && wanted && overlap_models {
                    stages
                        .time("load voices", || VoiceModels::load(models_dir, cuda))
                        .map(Some)
                } else {
                    Ok(None)
                }
            };

            let mic = stages.time("prepare mic", || source.prepare(Mic))?;
            progress("vad", 0.5);
            let audio_secs = mic.samples.len() as f32 / 16_000.0;
            let mic_kept_ms = vad::total_ms(&mic.chunks);
            let (early, late) = if audio_secs <= PARALLEL_TRACKS_MAX_SECS {
                (Some(scope.spawn(prepare_loopback)), None)
            } else {
                (None, Some(prepare_loopback))
            };

            let mut engine = join(engine, "loading the speech model")?;
            progress("asr", 0.0);
            let mic_segments = stages.time("ASR mic", || {
                transcribe_chunks(
                    engine.as_mut(),
                    &mic.samples,
                    &mic.chunks,
                    0.0,
                    0.5,
                    junk_phrases,
                    progress,
                )
            })?;
            drop(mic);

            let voices = early.or_else(|| late.map(|prepare| scope.spawn(prepare)));
            let loopback = loopback_rx
                .recv()
                .context("preparing the loopback track panicked")??;
            let loop_segments = stages.time("ASR loopback", || {
                transcribe_chunks(
                    engine.as_mut(),
                    &loopback.samples,
                    &loopback.chunks,
                    0.5,
                    0.5,
                    junk_phrases,
                    progress,
                )
            })?;
            drop(engine); // VRAM freed before diarization
            let voices = voices.map_or(Ok(None), |handle| join(handle, "loading voice models"));
            anyhow::Ok((
                audio_secs,
                mic_kept_ms,
                mic_segments,
                loop_segments,
                loopback,
                voices,
            ))
        })?;
    let Track {
        samples: loop_16k,
        chunks: loop_chunks,
    } = loopback;
    log::info!(
        "meeting {meeting_id}: VAD kept {:.1}s mic / {:.1}s loopback of {:.1}s",
        mic_kept_ms as f64 / 1000.0,
        vad::total_ms(&loop_chunks) as f64 / 1000.0,
        audio_secs
    );

    // ---- diarization (loopback only; graceful without the model) ----
    progress("diarize", 0.0);
    let VoiceModels {
        diarizer,
        mut embedder,
    } = if loop_segments.is_empty() {
        VoiceModels::default()
    } else if let Some(voices) = voices? {
        voices
    } else {
        stages.time("load voices", || VoiceModels::load(models_dir, cuda))?
    };
    let diar = match diarizer {
        Some(diarizer) => stages.time("diarize", || {
            diarizer.run(&loop_16k, |p| progress("diarize", p))
        })?,
        None => Vec::new(),
    };

    // ---- merge segments ----
    let mut seen = [false; diarize::MAX_SPEAKERS];
    let mut segments: Vec<NewSegment> = Vec::new();
    for seg in &mic_segments {
        segments.push(NewSegment {
            speaker_label: Some("me".into()),
            track: "mic".into(),
            start_ms: seg.start_ms as i64,
            end_ms: seg.end_ms as i64,
            text: seg.text.clone(),
        });
    }
    for seg in &loop_segments {
        let spk = diarize::assign_speaker(&diar, seg.start_ms, seg.end_ms).unwrap_or(0);
        let spk = spk.min(diarize::MAX_SPEAKERS - 1);
        seen[spk] = true;
        segments.push(NewSegment {
            speaker_label: Some(format!("S{}", spk + 1)),
            track: "loopback".into(),
            start_ms: seg.start_ms as i64,
            end_ms: seg.end_ms as i64,
            text: seg.text.clone(),
        });
    }
    segments.sort_by_key(|s| (s.start_ms, s.end_ms));

    // ---- voice prints & auto-labeling ----
    // Gather each remote speaker's audio (from diarization when present,
    // else everything the VAD kept — single-speaker fallback).
    let max_samples = (speaker_id::MAX_SPEECH_SECONDS * 16_000.0) as usize;
    let mut spk_audio: [Vec<f32>; diarize::MAX_SPEAKERS] = Default::default();
    if !diar.is_empty() {
        for d in &diar {
            if d.speaker >= diarize::MAX_SPEAKERS || spk_audio[d.speaker].len() >= max_samples {
                continue;
            }
            let s = (d.start_ms as usize * 16).min(loop_16k.len());
            let e = (d.end_ms as usize * 16).min(loop_16k.len());
            if e > s {
                extend_capped(&mut spk_audio[d.speaker], &loop_16k[s..e], max_samples);
            }
        }
    } else if seen[0] {
        for chunk in &loop_chunks {
            if spk_audio[0].len() >= max_samples {
                break;
            }
            extend_capped(&mut spk_audio[0], chunk.samples(&loop_16k), max_samples);
        }
    }

    let mut speakers: Vec<NewSpeaker> = vec![NewSpeaker {
        label: "me".into(),
        display_name: "Me".into(),
        embedding: None,
        emb_seconds: 0.0,
        person_id: None,
        auto_labeled: false,
    }];
    let people = db.list_people()?;
    for (i, seen) in seen.iter().enumerate() {
        if !*seen {
            continue;
        }
        let secs = spk_audio[i].len() as f64 / 16_000.0;
        let mut speaker = NewSpeaker {
            label: format!("S{}", i + 1),
            display_name: format!("Speaker {}", i + 1),
            embedding: None,
            emb_seconds: secs,
            person_id: None,
            auto_labeled: false,
        };
        if secs >= speaker_id::MIN_SPEECH_SECONDS {
            if let Some(emb) = embedder.as_mut() {
                let embedded = stages.time("voice print", || {
                    let _permit = ml_scheduler::batch();
                    emb.embed(&spk_audio[i])
                });
                match embedded {
                    Ok(embedding) => {
                        if let Some((pid, name, sim)) =
                            speaker_id::best_match(&people, &embedding, *threshold)
                        {
                            log::info!(
                                "meeting {meeting_id}: auto-labeled {} as person {pid} (cosine {:.2})",
                                speaker.label,
                                sim
                            );
                            speaker.display_name = name;
                            speaker.person_id = Some(pid);
                            speaker.auto_labeled = true;
                        }
                        speaker.embedding = Some(embedding);
                    }
                    Err(e) => log::warn!("voice print for {} failed: {e:#}", speaker.label),
                }
            }
        }
        speakers.push(speaker);
    }
    drop(embedder);

    // Retranscribing must not lose names the user set by hand: carry
    // manual labels (and their person links) forward by label.
    for old in db.get_speakers(meeting_id)? {
        if old.auto_labeled {
            continue; // auto labels may be re-derived freely
        }
        let default_name = if old.label == "me" {
            "Me".to_string()
        } else {
            old.label
                .strip_prefix('S')
                .map(|n| format!("Speaker {n}"))
                .unwrap_or_else(|| old.label.clone())
        };
        if old.display_name == default_name && old.person_id.is_none() {
            continue; // never customized
        }
        if let Some(new) = speakers.iter_mut().find(|s| s.label == old.label) {
            new.display_name = old.display_name.clone();
            new.person_id = old.person_id;
            new.auto_labeled = false;
        }
    }

    db.replace_transcript(meeting_id, &speakers, &segments, &engine_kind.to_string())?;
    // Transcript and archive are separate durable phases. If encoding or
    // cleanup fails from here on, the retry must not repeat expensive ASR.
    db.mark_pipeline_transcription_complete(meeting_id, revision)?;
    let wall = work_started.elapsed().as_secs_f32().max(0.001);
    log::info!(
        "meeting {meeting_id}: transcribed {audio_secs:.0}s of audio in {wall:.1}s ({:.1}x realtime)",
        audio_secs / wall
    );
    Ok(audio_secs / wall)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_audio_never_exceeds_exact_cap() {
        let mut output = vec![1.0; 7];
        extend_capped(&mut output, &[2.0; 20], 10);
        assert_eq!(output.len(), 10);
        assert_eq!(&output[7..], &[2.0; 3]);
        extend_capped(&mut output, &[3.0; 5], 10);
        assert_eq!(output.len(), 10);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> TestDir {
            let dir = std::env::temp_dir()
                .join(format!("witness-pipeline-{label}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("rec-tmp")).unwrap();
            TestDir(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_wav(path: &Path, rate: u32, samples: impl Iterator<Item = i16>) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).unwrap();
        samples.for_each(|s| writer.write_sample(s).unwrap());
        writer.finalize().unwrap();
    }

    /// Echoes each call's chunk length; no model needed.
    struct FakeEngine;

    impl asr::AsrEngine for FakeEngine {
        fn transcribe(&mut self, samples: &[f32], offset_ms: u64) -> Result<Vec<asr::AsrSegment>> {
            Ok(vec![asr::AsrSegment {
                start_ms: offset_ms,
                end_ms: offset_ms + samples.len() as u64 / 16,
                text: format!("chunk of {}", samples.len()),
            }])
        }
    }

    fn works(_: Engine, _: &Path) -> Result<Box<dyn asr::AsrEngine>> {
        Ok(Box::new(FakeEngine))
    }

    fn fails(_: Engine, _: &Path) -> Result<Box<dyn asr::AsrEngine>> {
        bail!("no engine")
    }

    #[test]
    fn wav_loads_bit_exactly_into_one_reservation() {
        let dir = TestDir::new("wav");
        let path = dir.0.join("a.wav");
        for (rate, len) in [
            (48_000, 100_003),
            (48_000, 0),
            (44_100, 65_536),
            (16_000, 9),
        ] {
            let noise = (0..len).map(|i: i32| (i.wrapping_mul(7_919) % 20_000) as i16);
            write_wav(&path, rate, noise);
            // The sample-by-sample path this replaced.
            let input: Vec<f32> = hound::WavReader::open(&path)
                .unwrap()
                .samples::<i16>()
                .map(|s| s.unwrap() as f32 / 32768.0)
                .collect();
            let mut resampler = resample::StreamResampler::new(rate, 16_000).unwrap();
            let mut expected = resampler.push(&input).unwrap();
            expected.extend(resampler.finish().unwrap());

            let loaded = load_wav_16k(&path).unwrap();
            assert!(loaded == expected, "{rate} Hz, {len} samples differ");
            let reserved = (len as usize * 16_000).div_ceil(rate as usize) + 2048;
            assert!(loaded.capacity() <= reserved, "the buffer was regrown");
        }
    }

    #[test]
    fn chunks_come_back_in_time_order_with_monotonic_progress() {
        // Bursts of noise of different lengths, far enough apart to stay
        // separate chunks: longest first, so length order reverses them.
        let mut track = Vec::new();
        let mut seed = 1u32;
        for secs in [6, 4, 2] {
            for i in 0..secs * 16_000 {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let noise = (seed >> 16) as f32 / 65_536.0 - 0.5;
                // A voiced-sounding buzz: 120 Hz pulses at a syllable rate.
                let t = i as f32 / 16_000.0;
                let voiced = ((t * 120.0).fract() < 0.1) as u8 as f32;
                let envelope = (t * 4.0 * std::f32::consts::PI).sin().abs();
                track.push((voiced * 0.6 + noise * 0.05) * envelope);
            }
            track.extend(std::iter::repeat_n(0.0, 32_000));
        }
        let chunks = vad::chunk_speech(&track);
        assert!(chunks.len() > 1, "test audio is not speech to the VAD");
        let reported = Mutex::new(Vec::new());
        let segments = transcribe_chunks(
            &mut FakeEngine,
            &track,
            &chunks,
            0.0,
            1.0,
            &[],
            &|_, pct| reported.lock().unwrap().push(pct),
        )
        .unwrap();
        let starts: Vec<u64> = segments.iter().map(|s| s.start_ms).collect();
        let expected: Vec<u64> = chunks.iter().map(|c| c.start_ms).collect();
        assert_eq!(starts, expected);
        let reported = reported.into_inner().unwrap();
        assert_eq!(reported.len(), chunks.len());
        assert!(reported.is_sorted() && *reported.last().unwrap() == 1.0);
    }

    /// One recorded meeting in a scratch data dir.
    struct Fixture {
        dir: TestDir,
        db: Db,
        settings: Mutex<Settings>,
        id: i64,
    }

    impl Fixture {
        fn new(label: &str, wav_rate: u32) -> Fixture {
            let dir = TestDir::new(label);
            let db = Db::open(&dir.0.join("witness.db")).unwrap();
            let id = db
                .create_meeting("t", "2024-01-01T09:00:00+00:00", "auto")
                .unwrap();
            db.finish_recording(id, "2024-01-01T09:00:02+00:00", 2_000)
                .unwrap();
            let settings = Mutex::new(Settings {
                data_dir: Some(dir.0.to_string_lossy().into_owned()),
                ..Default::default()
            });
            let (mic, lop, _) = crate::recorder::wav_paths(&dir.0.join("rec-tmp"), id);
            for path in [mic, lop] {
                write_wav(&path, wav_rate, (0..wav_rate * 2).map(|i| (i % 300) as i16));
            }
            Fixture {
                dir,
                db,
                settings,
                id,
            }
        }

        fn run(&self, transcribe: bool, engine: CreateEngine) -> (Result<Option<f32>>, usize) {
            let job = Job {
                meeting_id: self.id,
                transcribe,
                engine: None,
            };
            let archived = std::sync::atomic::AtomicUsize::new(0);
            let on_event = |event| match event {
                PipelineEvent::Archived => drop(archived.fetch_add(1, Ordering::Relaxed)),
                PipelineEvent::Progress { .. } => {}
                event => panic!("process() must not send {event:?}"),
            };
            let result = process(&self.db, &self.settings, &job, 1, engine, &on_event);
            (result, archived.into_inner())
        }

        /// (status, archive registered and on disk, WAVs still there)
        fn state(&self) -> (String, bool, bool) {
            let meeting = self.db.get_meeting(self.id).unwrap().unwrap();
            let on_disk = self.dir.0.join(format!("audio/{}.opus", self.id)).exists();
            assert_eq!(meeting.audio_path.is_some(), on_disk);
            let (mic, lop, _) = crate::recorder::wav_paths(&self.dir.0.join("rec-tmp"), self.id);
            assert_eq!(mic.exists(), lop.exists());
            (meeting.status, on_disk, mic.exists())
        }
    }

    #[test]
    fn a_finished_job_leaves_transcript_and_archive_only() {
        let job = Fixture::new("ok", 48_000);
        let (result, archived) = job.run(true, works);
        assert!(result.unwrap().is_some());
        assert_eq!(archived, 1);
        assert_eq!(job.state(), ("transcribed".into(), true, false));
    }

    #[test]
    fn a_failed_transcription_keeps_the_wavs_and_the_archive() {
        let job = Fixture::new("asr-fails", 48_000);
        assert!(job.run(true, fails).0.is_err());
        assert_eq!(job.state(), ("processing".into(), true, true));
        // The retry transcribes from the WAVs without encoding again.
        let (result, archived) = job.run(true, works);
        result.unwrap();
        assert_eq!(archived, 0);
        assert_eq!(job.state(), ("transcribed".into(), true, false));
    }

    #[test]
    fn a_failed_archive_keeps_the_wavs_and_the_transcript() {
        // The encoder refuses anything but 48 kHz; transcription doesn't.
        let job = Fixture::new("encode-fails", 16_000);
        assert!(job.run(true, works).0.is_err());
        assert_eq!(job.state(), ("transcribed".into(), false, true));
    }

    #[test]
    fn an_encode_only_job_leaves_the_status_alone() {
        let job = Fixture::new("encode-only", 48_000);
        assert_eq!(job.run(false, fails).0.unwrap(), None);
        assert_eq!(job.state(), ("recorded".into(), true, false));
        // Nothing left to do: a repeat is a no-op.
        assert_eq!(job.run(false, fails).0.unwrap(), None);
        assert_eq!(job.state(), ("recorded".into(), true, false));
    }
}

//! Stage-level performance harness. Prints timings only, never transcript
//! text; `ml` can write its outputs to a local file so `compare` can prove
//! that an optimisation did not change them. `pipeline` times a whole job
//! (`pipeline::spawn`) on a scratch data dir whose `models/` holds a copy of
//! the models; its WAVs are decoded from the archive.
//!
//! ```text
//! cargo run --release --example perf -- ml <archive.opus> <models_dir> [out.json]
//! cargo run --release --example perf -- pipeline <archive.opus> <scratch_dir> [runs] [out.json]
//! cargo run --release --example perf -- compare <before.json> <after.json>
//! cargo run --release --example perf -- data <scratch_dir> [meetings] [segments_per_meeting]
//! ```

use anyhow::{Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use witness_core::asr::AsrEngine;
use witness_core::db::{Db, NewSegment, NewSpeaker};
use witness_core::encoder::ArchiveTrack;
use witness_core::pipeline::{Job, PipelineEvent};
use witness_core::player::OpusArchiveReader;
use witness_core::settings::Settings;
use witness_core::{asr_parakeet, diarize, encoder, gpu, pipeline, speaker_id, stats, vad};

fn timed<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let out = f();
    println!(
        "{name:<34} {:>11.2} ms",
        started.elapsed().as_secs_f64() * 1e3
    );
    out
}

/// Median of `n` runs, for operations cheap enough to repeat.
fn median(name: &str, n: usize, mut f: impl FnMut()) {
    let mut ms: Vec<f64> = (0..n)
        .map(|_| {
            let started = Instant::now();
            f();
            started.elapsed().as_secs_f64() * 1e3
        })
        .collect();
    ms.sort_by(f64::total_cmp);
    println!("{name:<34} {:>11.2} ms  (median of {n})", ms[n / 2]);
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("ml") => ml(
            Path::new(args.get(1).context("archive path")?),
            Path::new(args.get(2).context("models dir")?),
            args.get(3).map(PathBuf::from),
        ),
        Some("pipeline") => job(
            Path::new(args.get(1).context("archive path")?),
            Path::new(args.get(2).context("scratch dir")?),
            args.get(3).map_or(Ok(3), |v| v.parse())?,
            args.get(4).map(PathBuf::from),
        ),
        Some("compare") => compare(Path::new(&args[1]), Path::new(&args[2])),
        Some("data") => data(
            Path::new(args.get(1).context("scratch dir")?),
            args.get(2).map_or(Ok(2_000), |v| v.parse())?,
            args.get(3).map_or(Ok(250), |v| v.parse())?,
        ),
        _ => anyhow::bail!("usage: perf ml|pipeline|compare|data …"),
    }
}

fn ml(archive: &Path, models: &Path, out: Option<PathBuf>) -> Result<()> {
    let cuda = gpu::preflight().ready();
    println!(
        "cuda ready: {cuda}, free video memory: {:?} MB",
        gpu::free_video_memory().map(|b| b >> 20)
    );
    let total = Instant::now();
    let mic = timed("decode+resample mic", || {
        encoder::decode_opus_track_16k(archive, ArchiveTrack::Mic)
    })?;
    let lop = timed("decode+resample loopback", || {
        encoder::decode_opus_track_16k(archive, ArchiveTrack::Loopback)
    })?;
    let secs = mic.len() as f64 / 16_000.0;
    let mic_chunks = timed("vad mic", || vad::chunk_speech(&mic));
    let lop_chunks = timed("vad loopback", || vad::chunk_speech(&lop));
    let mut engine = timed("load parakeet", || {
        asr_parakeet::ParakeetEngine::new(models)
    })?;
    // The pipeline transcribes by length; time order is what it used to do.
    // Twice each, since the first pass also warms the engine up.
    let mut text: Vec<Value> = Vec::new();
    for (name, by_length) in [("time order", false), ("by length", true)].repeat(2) {
        let mut pass = Vec::new();
        timed(&format!("asr, {name}"), || {
            for (track_name, track, chunks) in
                [("mic", &mic, &mic_chunks), ("loopback", &lop, &lop_chunks)]
            {
                let mut order: Vec<_> = chunks.iter().enumerate().collect();
                if by_length {
                    order.sort_by_key(|(_, chunk)| chunk.len());
                }
                for (i, chunk) in order {
                    for s in engine.transcribe(chunk.samples(track), chunk.start_ms)? {
                        let line = json!([track_name, s.start_ms, s.end_ms, s.text]);
                        pass.push(((track_name != "mic", i), line));
                    }
                }
            }
            anyhow::Ok(())
        })?;
        pass.sort_by_key(|(at, _)| *at);
        let pass: Vec<Value> = pass.into_iter().map(|(_, line)| line).collect();
        let differ = text.iter().zip(&pass).filter(|(a, b)| a != b).count();
        if !text.is_empty() {
            println!(
                "  segments differing from the first pass: {differ} of {}",
                pass.len()
            );
        }
        text = pass;
    }
    timed("drop parakeet", || drop(engine));
    let diar = timed("diarize (load+run)", || {
        diarize::Diarizer::load(models, cuda)?.run(&lop, |_| {})
    })?;
    let mut embedder = timed("load embedder", || speaker_id::Embedder::new(models, cuda))?;
    let speech = &lop[..lop.len().min(60 * 16_000)];
    let print = timed("voice print (60 s)", || embedder.embed(speech))?;
    let wall = total.elapsed().as_secs_f64();
    println!(
        "TOTAL {secs:.0} s audio in {wall:.2} s = {:.1}x realtime",
        secs / wall
    );
    if let Some(out) = out {
        let diar: Vec<_> = diar
            .iter()
            .map(|d| json!([d.start_ms, d.end_ms, d.speaker]))
            .collect();
        let doc = json!({ "asr": text, "diar": diar, "print": print, "ms": lop.len() / 16 });
        std::fs::write(out, serde_json::to_vec(&doc)?)?;
    }
    Ok(())
}

/// Decode an archive back into the two 48 kHz WAVs a recording leaves behind.
fn write_wavs(archive: &Path, mic: &Path, lop: &Path) -> Result<f64> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut reader = OpusArchiveReader::open(archive)?;
    let mixed = reader.mixed();
    let (mut mic, mut lop) = (
        hound::WavWriter::create(mic, spec)?,
        hound::WavWriter::create(lop, spec)?,
    );
    let mut stereo = Vec::new();
    let mut frames = 0;
    while reader.read_stereo(&mut stereo)? > 0 {
        for f in stereo.chunks_exact(2) {
            // Inverse of the 0.75/0.25 comfort mix.
            let (m, l) = if mixed {
                (1.5 * f[0] - 0.5 * f[1], 1.5 * f[1] - 0.5 * f[0])
            } else {
                (f[0], f[1])
            };
            mic.write_sample((m.clamp(-1.0, 1.0) * 32_767.0) as i16)?;
            lop.write_sample((l.clamp(-1.0, 1.0) * 32_767.0) as i16)?;
        }
        frames += stereo.len() / 2;
        stereo.clear();
    }
    mic.finalize()?;
    lop.finalize()?;
    Ok(frames as f64 / 48_000.0)
}

/// Whole jobs through the real worker: when the audio is playable, when the
/// transcript is stored and when the job completes.
fn job(archive: &Path, scratch: &Path, runs: usize, out: Option<PathBuf>) -> Result<()> {
    // The per-stage line of each job; the pipeline logs no transcript text.
    let _ = simplelog::SimpleLogger::init(log::LevelFilter::Info, simplelog::Config::default());
    std::fs::create_dir_all(scratch.join("rec-tmp"))?;
    let (src_mic, src_lop) = (scratch.join("src-mic.wav"), scratch.join("src-loop.wav"));
    let secs = write_wavs(archive, &src_mic, &src_lop)?;
    let db_path = scratch.join(format!("job-{}.db", std::process::id()));
    let db = Arc::new(Db::open(&db_path)?);
    let settings = Settings {
        data_dir: Some(scratch.to_string_lossy().into_owned()),
        ..Default::default()
    };
    let (tx, rx) = std::sync::mpsc::sync_channel(8);
    let pipeline =
        pipeline::spawn(
            db.clone(),
            Arc::new(Mutex::new(settings)),
            move |event| match event {
                PipelineEvent::Complete { .. } => drop(tx.send(Ok(()))),
                PipelineEvent::Failed { error, .. } => drop(tx.send(Err(error))),
                _ => {}
            },
        );
    let mut last = 0;
    for run in 1..=runs {
        let id = db.create_meeting("bench", "2024-01-01T09:00:00+00:00", "auto")?;
        db.finish_recording(id, "2024-01-01T10:00:00+00:00", (secs * 1e3) as i64)?;
        let (mic, lop, _) = witness_core::recorder::wav_paths(&scratch.join("rec-tmp"), id);
        std::fs::copy(&src_mic, &mic)?;
        std::fs::copy(&src_lop, &lop)?;
        let started = Instant::now();
        pipeline.enqueue(Job {
            meeting_id: id,
            transcribe: true,
            engine: None,
        })?;
        let (mut audio, mut transcript) = (None, None);
        let done = loop {
            let row = db.get_meeting(id)?.context("meeting row")?;
            let now = started.elapsed().as_secs_f64();
            if row.audio_path.is_some() {
                audio.get_or_insert(now);
            }
            if row.status == "transcribed" {
                transcript.get_or_insert(now);
            }
            match rx.recv_timeout(std::time::Duration::from_millis(10)) {
                Ok(result) => {
                    result.map_err(anyhow::Error::msg)?;
                    break started.elapsed().as_secs_f64();
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(error) => return Err(error.into()),
            }
        };
        anyhow::ensure!(!mic.exists() && !lop.exists(), "WAVs left behind");
        println!(
            "run {run}: {secs:.0} s audio, playable {:.2} s, transcript {:.2} s, complete {done:.2} s = {:.1}x realtime",
            audio.unwrap_or(done),
            transcript.unwrap_or(done),
            secs / done
        );
        std::fs::remove_file(scratch.join(format!("audio/{id}.opus")))?;
        last = id;
    }
    if let Some(out) = out {
        let speakers = db.get_speakers(last)?;
        let label = |id: Option<i64>| {
            let speaker = speakers.iter().find(|s| Some(s.id) == id)?;
            speaker.label.strip_prefix('S')?.parse::<usize>().ok()
        };
        let segments = db.get_segments(last)?;
        let asr: Vec<_> = segments
            .iter()
            .map(|s| json!([s.track, s.start_ms, s.end_ms, s.text]))
            .collect();
        let diar: Vec<_> = segments
            .iter()
            .filter_map(|s| Some(json!([s.start_ms, s.end_ms, label(s.speaker_id)?])))
            .collect();
        let mut print = Vec::new();
        for s in speakers.iter().filter(|s| s.label != "me") {
            print.extend(db.get_embedding_only(s.id)?.unwrap_or_default());
        }
        let doc = json!({ "asr": asr, "diar": diar, "print": print, "ms": (secs * 1e3) as u64 });
        std::fs::write(out, serde_json::to_vec(&doc)?)?;
    }
    drop(pipeline);
    drop(db);
    for ext in ["db", "db-wal", "db-shm"] {
        let _ = std::fs::remove_file(db_path.with_extension(ext));
    }
    Ok(())
}

/// Word error rate and frame-level speaker disagreement between two runs.
fn compare(a: &Path, b: &Path) -> Result<()> {
    let read = |p: &Path| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(p)?)?) };
    let (a, b) = (read(a)?, read(b)?);
    for track in ["mic", "loopback"] {
        let words = |v: &Value| -> Vec<String> {
            v["asr"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|s| s[0] == track)
                .flat_map(|s| {
                    s[3].as_str()
                        .unwrap()
                        .split_whitespace()
                        .map(str::to_lowercase)
                        .collect::<Vec<_>>()
                })
                .collect()
        };
        let (wa, wb) = (words(&a), words(&b));
        let edits = edit_distance(&wa, &wb);
        println!(
            "{track}: {} vs {} words, {edits} edits ({:.3}%)",
            wa.len(),
            wb.len(),
            100.0 * edits as f64 / wa.len().max(1) as f64
        );
    }
    let frames = a["ms"].as_u64().unwrap() as usize / 10;
    let mask = |v: &Value| -> Vec<u8> {
        let mut m = vec![0u8; frames + 2];
        for s in v["diar"].as_array().unwrap() {
            let (from, to) = (
                s[0].as_u64().unwrap() as usize / 10,
                s[1].as_u64().unwrap() as usize / 10,
            );
            for f in &mut m[from.min(frames)..to.min(frames)] {
                *f |= 1 << s[2].as_u64().unwrap();
            }
        }
        m
    };
    let (ma, mb) = (mask(&a), mask(&b));
    let speech = ma.iter().zip(&mb).filter(|(x, y)| **x | **y != 0).count();
    let differ = ma.iter().zip(&mb).filter(|(x, y)| x != y).count();
    println!(
        "diarization: {} vs {} segments, {differ} of {speech} speech frames differ ({:.3}%)",
        a["diar"].as_array().unwrap().len(),
        b["diar"].as_array().unwrap().len(),
        100.0 * differ as f64 / speech.max(1) as f64
    );
    let print = |v: &Value| -> Vec<f32> {
        v["print"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_f64().unwrap() as f32)
            .collect()
    };
    println!(
        "voice print cosine: {:.6}",
        speaker_id::cosine(&print(&a), &print(&b))
    );
    Ok(())
}

fn edit_distance(a: &[String], b: &[String]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (diagonal + usize::from(x != y))
                .min(row[j] + 1)
                .min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], next);
        }
    }
    row[b.len()]
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// A deterministic synthetic archive: skewed word frequencies, 40 people,
/// 3 remote speakers a meeting, a third of them left unnamed.
fn build(path: &Path, meetings: usize, per_meeting: usize) -> Result<Db> {
    let db = Db::open(path)?;
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut prints: Vec<Vec<f32>> = Vec::new();
    for _ in 0..40 {
        let mut p: Vec<f32> = (0..192).map(|_| rng.unit() as f32 - 0.5).collect();
        speaker_id::l2_normalize(&mut p);
        prints.push(p);
    }
    let start = chrono::DateTime::parse_from_rfc3339("2024-01-01T09:00:00+00:00")?;
    for m in 0..meetings {
        let at = start + chrono::Duration::minutes(m as i64 * 480);
        let id = db.create_meeting(&format!("Synthetic meeting {m}"), &at.to_rfc3339(), "auto")?;
        db.finish_recording(
            id,
            &(at + chrono::Duration::minutes(30)).to_rfc3339(),
            1_800_000,
        )?;
        let speaker = |label: &str, embedding| NewSpeaker {
            label: label.into(),
            display_name: if label == "me" {
                "Me".into()
            } else {
                format!("Speaker {}", &label[1..])
            },
            embedding,
            emb_seconds: 60.0,
            person_id: None,
            auto_labeled: false,
        };
        let mut speakers = vec![speaker("me", None)];
        let first = rng.next() as usize % 40;
        for s in 0..3 {
            speakers.push(speaker(
                &format!("S{}", s + 1),
                Some(prints[(first + s * 7) % 40].clone()),
            ));
        }
        let segments: Vec<NewSegment> = (0..per_meeting)
            .map(|i| {
                let who = rng.next() % 4;
                let words = 6 + rng.next() % 14;
                let text: Vec<String> = (0..words)
                    .map(|_| format!("word{}", (6_000.0 * rng.unit().powi(4)) as u32))
                    .collect();
                NewSegment {
                    speaker_label: Some(if who == 0 {
                        "me".into()
                    } else {
                        format!("S{who}")
                    }),
                    track: if who == 0 {
                        "mic".into()
                    } else {
                        "loopback".into()
                    },
                    start_ms: i as i64 * 7_000,
                    end_ms: i as i64 * 7_000 + 5_000,
                    text: text.join(" "),
                }
            })
            .collect();
        db.replace_transcript(id, &speakers, &segments, "parakeet")?;
        if m < 40 {
            for sp in db
                .get_speakers(id)?
                .iter()
                .filter(|s| s.label != "me" && s.label != "S3")
            {
                db.rename_speaker(sp.id, &format!("Person {}", rng.next() % 40), true)?;
            }
        }
    }
    Ok(db)
}

fn data(dir: &Path, meetings: usize, per_meeting: usize) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let base = dir.join(format!("base-{meetings}x{per_meeting}.db"));
    if !base.exists() {
        let building = dir.join("building.db");
        let db = timed("build synthetic archive", || {
            build(&building, meetings, per_meeting)
        })?;
        db.backup_to(&base)?;
    }
    let work = dir.join(format!("work-{}.db", std::process::id()));
    std::fs::copy(&base, &work)?;
    let db = timed("open", || Db::open(&work))?;

    median("list_meetings (page of 200)", 9, || {
        drop(db.list_meetings(0, 200).unwrap())
    });
    median("list_meetings (all)", 5, || {
        drop(db.list_meetings(0, 1_000_000).unwrap())
    });
    median("review_counts", 5, || drop(db.review_counts().unwrap()));
    median("meetings_needing_review", 5, || {
        drop(db.meetings_needing_review().unwrap())
    });
    median("speakers_to_review", 3, || {
        drop(db.speakers_to_review().unwrap())
    });
    median("people_meeting_stats", 3, || {
        drop(db.people_meeting_stats().unwrap())
    });
    median("stats_report", 3, || {
        let all = db.list_meetings_started_since("").unwrap();
        let mut b = stats::StatsBuilder::new(&all, &db.people_meeting_stats().unwrap());
        db.for_each_stats_segment(|s| b.add(s)).unwrap();
        drop(b.finish());
    });
    for (name, q) in [
        ("very common word", "word0"),
        ("mid word", "word50"),
        ("rare word", "word5990"),
        ("prefix", "wor"),
    ] {
        median(&format!("search: {name}"), 3, || {
            drop(db.search(q, 0, 50, None, None, None, None).unwrap())
        });
    }
    let last = db.list_meetings(0, 1)?[0].id;
    median("get_segments (one meeting)", 9, || {
        drop(db.get_segments(last).unwrap())
    });
    median("get_speakers (one meeting)", 9, || {
        drop(db.get_speakers(last).unwrap())
    });
    timed("rematch_all (first pass)", || {
        speaker_id::rematch_all(&db, 0.6)
    })?;
    median("rematch_all (nothing to change)", 3, || {
        speaker_id::rematch_all(&db, 0.6).unwrap();
    });
    let sp = db
        .get_speakers(last)?
        .into_iter()
        .find(|s| s.label == "S1")
        .unwrap();
    median("rename_speaker", 5, || {
        db.rename_speaker(sp.id, "Person 3", true).unwrap();
    });
    median("delete_meeting (purge)", 5, || {
        let id = db.list_meetings(0, 1).unwrap()[0].id;
        db.delete_meeting(id).unwrap();
    });
    timed("backup_to", || db.backup_to(&dir.join("backup-out.db")))?;
    drop(db);
    for ext in ["db", "db-wal", "db-shm"] {
        let _ = std::fs::remove_file(work.with_extension(ext));
    }
    Ok(())
}

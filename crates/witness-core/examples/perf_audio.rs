//! Timings for the audio stages that need no model: archive encode and
//! decode, and the 48 → 16 kHz resampler. The input is synthetic, and every
//! output is hashed, so two builds can be compared for speed and for
//! bit-identical results.
//!
//! ```text
//! cargo run --release --example perf_audio -- <scratch_dir> [seconds] [runs]
//! ```

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Instant;
use witness_core::encoder::{self, ArchiveTrack};
use witness_core::resample::StreamResampler;

/// Runs `f` `runs` times and prints the median time and realtime factor.
fn median<T>(name: &str, secs: usize, runs: usize, mut f: impl FnMut() -> Result<T>) -> Result<T> {
    let mut out = None;
    let mut ms = Vec::new();
    for _ in 0..runs {
        let started = Instant::now();
        out = Some(f()?);
        ms.push(started.elapsed().as_secs_f64() * 1e3);
    }
    ms.sort_by(f64::total_cmp);
    let mid = ms[ms.len() / 2];
    println!(
        "{name:<26} {mid:>9.1} ms median  {:>9.1} ms best  {:>7.0}x realtime",
        ms[0],
        secs as f64 * 1e3 / mid
    );
    out.context("no runs")
}

fn hash(bytes: impl IntoIterator<Item = u8>) -> String {
    let mut buf = Vec::new();
    buf.extend(bytes);
    hex::encode(&Sha256::digest(&buf)[..8])
}

/// Speech-like audio: a gliding glottal pulse train through three drifting
/// resonances, unvoiced noise between syllables, and pauses between phrases.
fn speech(seconds: usize, mut seed: u64, pitch: f32) -> Vec<i16> {
    let mut noise = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    };
    let mut state = [[0f32; 2]; 3];
    let mut phase = 0f32;
    (0..seconds * 48_000)
        .map(|i| {
            let t = i as f32 / 48_000.0;
            let phrase = (t / 5.0 + pitch).fract() < 0.7;
            let syllable = (t * 4.3).fract();
            phase += pitch * (1.0 + 0.2 * (t * 1.7).sin()) / 48_000.0;
            let pulse = if phase >= 1.0 { 1.0 } else { 0.0 };
            phase = phase.fract();
            let source = match (phrase, syllable < 0.75) {
                (false, _) => 0.0,
                (true, true) => pulse * (syllable * std::f32::consts::PI / 0.75).sin(),
                (true, false) => noise() * 0.04,
            };
            let mut sum = 0.0;
            for (s, (base, swing)) in
                state
                    .iter_mut()
                    .zip([(550.0, 250.0), (1500.0, 600.0), (2600.0, 300.0)])
            {
                let hz = base + swing * (t * 3.1 + base).sin();
                let r = 0.992f32;
                let w = hz * std::f32::consts::TAU / 48_000.0;
                let y = source + 2.0 * r * w.cos() * s[0] - r * r * s[1];
                *s = [y, s[0]];
                sum += y;
            }
            ((sum * 0.06 + noise() * 0.0005).clamp(-1.0, 1.0) * 32767.0) as i16
        })
        .collect()
}

fn write_wav(path: &Path, samples: &[i16]) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut w = hound::WavWriter::create(path, spec)?;
    for &s in samples {
        w.write_sample(s)?;
    }
    Ok(w.finalize()?)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = Path::new(args.first().context("usage: perf_audio <scratch_dir>")?);
    let secs = args.get(1).map_or(Ok(300), |v| v.parse())?;
    let runs = args.get(2).map_or(Ok(5), |v| v.parse())?;
    std::fs::create_dir_all(dir)?;
    let pid = std::process::id();
    let (mic, lop, opus) = (
        dir.join(format!("{pid}-mic.wav")),
        dir.join(format!("{pid}-loop.wav")),
        dir.join(format!("{pid}.opus")),
    );
    let mic_pcm = speech(secs, 0x9E37_79B9_7F4A_7C15, 118.3);
    write_wav(&mic, &mic_pcm)?;
    write_wav(&lop, &speech(secs, 0xD1B5_4A32_D192_ED03, 205.6))?;

    // What `encode_opus` spends reading, before mixing and encoding.
    let read = median("read both WAVs (hound)", secs, runs, || {
        let mut sum = 0i64;
        for path in [&mic, &lop] {
            for s in hound::WavReader::open(path)?.samples::<i16>() {
                sum += s? as i64;
            }
        }
        Ok(sum)
    })?;
    median("encode_opus", secs, runs, || {
        encoder::encode_opus(&mic, &lop, &opus, 40, |_| {})
    })?;
    let archive = std::fs::read(&opus)?;
    let len = archive.len();
    println!("  {len} bytes, sha {}, checksum {read}", hash(archive));

    let track = median("decode_opus_track_16k", secs, runs, || {
        encoder::decode_opus_track_16k(&opus, ArchiveTrack::Mic)
    })?;
    println!(
        "  {} samples, capacity {}, sha {}",
        track.len(),
        track.capacity(),
        hash(track.iter().flat_map(|s| s.to_le_bytes()))
    );

    let pcm: Vec<f32> = mic_pcm.iter().map(|&s| s as f32 / 32768.0).collect();
    let out = median("resample 48 -> 16 kHz", secs, runs, || {
        let mut r = StreamResampler::new(48_000, 16_000)?;
        let mut out = Vec::with_capacity(pcm.len() / 3 + 4096);
        for block in pcm.chunks(16_384) {
            out.append(&mut r.push(block)?);
        }
        out.append(&mut r.finish()?);
        Ok(out)
    })?;
    println!(
        "  {} samples, sha {}",
        out.len(),
        hash(out.iter().flat_map(|s| s.to_le_bytes()))
    );
    for path in [mic, lop, opus] {
        std::fs::remove_file(path)?;
    }
    Ok(())
}

//! Archive encoding: the two 48 kHz mono WAVs become one stereo Ogg Opus
//! file (~40 kbps VBR ≈ 18 MB/h), per RFC 7845. Rather than hard-panning
//! (mic left / loopback right — fatiguing on headphones), tracks are
//! blended with an invertible comfort mix: L = 0.75·mic + 0.25·loopback,
//! R = 0.25·mic + 0.75·loopback. Both ears always hear everything, with a
//! gentle spatial cue, and decode_opus() can still recover the two tracks
//! exactly (modulo codec noise) by inverting the matrix. A WITNESS_MIX
//! comment in OpusTags records the mix so legacy hard-panned files decode
//! correctly too.

/// Comfort-mix coefficients (main/cross). Determinant 0.5, so the unmix is
/// well-conditioned; a convex combination, so it can never clip.
pub(crate) const MIX_MAIN: f32 = 0.75;
pub(crate) const MIX_CROSS: f32 = 0.25;
const MIX_TAG: &str = "WITNESS_MIX=75";

use crate::player::OpusArchiveReader;
use anyhow::{bail, Context, Result};
use audiopus::coder::Encoder;
use audiopus::{Application, Channels, SampleRate};
use ogg::writing::PacketWriteEndInfo;
use ogg::PacketWriter;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;

/// 20 ms @ 48 kHz. Every archived packet is exactly one FRAME — the
/// player's page index (`player::archive`) relies on it.
pub(crate) const FRAME: usize = 960;
/// Recommended max packet size per RFC.
pub(crate) const MAX_PACKET: usize = 4000;

/// Reads a mono i16 WAV one Opus frame at a time; hound's sample iterator
/// costs a checked read per sample.
struct PcmBlocks {
    reader: BufReader<File>,
    /// Samples the header promises that have not been read yet.
    left: u32,
    bytes: Vec<u8>,
    frame: Vec<i16>,
}

impl PcmBlocks {
    fn new(wav: hound::WavReader<BufReader<File>>) -> PcmBlocks {
        PcmBlocks {
            left: wav.len(),
            reader: wav.into_inner(), // positioned at the first sample
            bytes: vec![0; FRAME * 2],
            frame: vec![0; FRAME],
        }
    }

    /// The next [`FRAME`] samples, silence past the end. A file shorter than
    /// its header says is an error, as it is with hound.
    fn next_frame(&mut self) -> Result<&[i16]> {
        let n = (self.left as usize).min(FRAME);
        let bytes = &mut self.bytes[..n * 2];
        self.reader.read_exact(bytes).context("reading WAV")?;
        self.left -= n as u32;
        for (sample, b) in self.frame.iter_mut().zip(bytes.chunks_exact(2)) {
            *sample = i16::from_le_bytes([b[0], b[1]]);
        }
        self.frame[n..].fill(0);
        Ok(&self.frame)
    }
}

/// Encode `mic` + `loopback` (48 kHz mono i16 WAVs of equal length) into a
/// stereo Ogg Opus file. `progress` gets 0..1.
pub fn encode_opus(
    mic_wav: &Path,
    loopback_wav: &Path,
    out_path: &Path,
    bitrate_kbps: u32,
    mut progress: impl FnMut(f32),
) -> Result<()> {
    let mic = hound::WavReader::open(mic_wav)
        .with_context(|| format!("opening {}", mic_wav.display()))?;
    let lop = hound::WavReader::open(loopback_wav)
        .with_context(|| format!("opening {}", loopback_wav.display()))?;
    for (name, r) in [("mic", &mic), ("loopback", &lop)] {
        let spec = r.spec();
        if spec.channels != 1 || spec.sample_rate != 48_000 || spec.bits_per_sample != 16 {
            bail!("{name} WAV is not 48 kHz mono i16");
        }
    }
    let mut mic = PcmBlocks::new(mic);
    let mut lop = PcmBlocks::new(lop);
    let total_samples = mic.left.max(lop.left) as u64;
    if total_samples == 0 {
        bail!("cannot archive an empty recording");
    }

    let mut encoder = Encoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Voip)
        .context("creating Opus encoder")?;
    encoder
        .set_bitrate(audiopus::Bitrate::BitsPerSecond(bitrate_kbps as i32 * 1000))
        .context("setting Opus bitrate")?;
    let pre_skip: u16 = encoder.lookahead().map(|l| l as u16).unwrap_or(312);

    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let tmp_path = out_path.with_extension("opus.part");
    let file = BufWriter::new(
        File::create(&tmp_path).with_context(|| format!("creating {}", tmp_path.display()))?,
    );
    let mut writer = PacketWriter::new(file);
    // Serial just needs to be stable-ish and non-colliding within the file.
    let serial: u32 = 0x57495453; // "WITS"

    // --- OpusHead (own page) ---
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(2); // channels
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&48_000u32.to_le_bytes()); // original rate (informational)
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // mapping family 0
    writer.write_packet(head, serial, PacketWriteEndInfo::EndPage, 0)?;

    // --- OpusTags (own page) ---
    let vendor = b"witness";
    let mut tags = Vec::new();
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&1u32.to_le_bytes()); // one comment: the mix marker
    tags.extend_from_slice(&(MIX_TAG.len() as u32).to_le_bytes());
    tags.extend_from_slice(MIX_TAG.as_bytes());
    writer.write_packet(tags, serial, PacketWriteEndInfo::EndPage, 0)?;

    // --- audio ---
    let mut interleaved = vec![0i16; FRAME * 2];
    let mut packet = vec![0u8; MAX_PACKET];
    let mut encoded_samples: u64 = 0;
    let mut packets_on_page = 0u32;

    while encoded_samples < total_samples {
        let tracks = mic.next_frame()?.iter().zip(lop.next_frame()?);
        for (out, (&m, &l)) in interleaved.chunks_exact_mut(2).zip(tracks) {
            let (m, l) = (m as f32, l as f32);
            out[0] = (MIX_MAIN * m + MIX_CROSS * l) as i16;
            out[1] = (MIX_CROSS * m + MIX_MAIN * l) as i16;
        }
        let n = encoder
            .encode(&interleaved, &mut packet)
            .context("Opus encode")?;
        encoded_samples += FRAME as u64;
        packets_on_page += 1;

        let last = encoded_samples >= total_samples;
        let granule = if last {
            pre_skip as u64 + total_samples
        } else {
            encoded_samples
        };
        let end_info = if last {
            PacketWriteEndInfo::EndStream
        } else if packets_on_page >= 50 {
            packets_on_page = 0;
            PacketWriteEndInfo::EndPage // ~1 s pages keep seeking snappy
        } else {
            PacketWriteEndInfo::NormalPacket
        };
        writer.write_packet(packet[..n].to_vec(), serial, end_info, granule)?;

        if encoded_samples.is_multiple_of(FRAME as u64 * 250) {
            progress((encoded_samples as f32 / total_samples as f32).min(1.0));
        }
    }
    // BufWriter::drop intentionally ignores flush errors.  Extract and flush
    // it explicitly so disk-full and device errors are reported before the
    // temporary archive is promoted into place.
    let mut buffered = writer.into_inner();
    buffered.flush().context("flushing Ogg archive")?;
    let file = buffered
        .into_inner()
        .map_err(|e| e.into_error())
        .context("finalizing Ogg archive")?;
    file.sync_all().context("syncing Ogg archive")?;

    // A previous attempt can have completed the rename but failed before the
    // DB path was committed.  Windows does not replace an existing target via
    // std::fs::rename, so remove that unreferenced retry artifact first.  The
    // source WAVs remain intact until the caller commits the DB update.
    if out_path.exists() {
        std::fs::remove_file(out_path)
            .with_context(|| format!("removing stale {}", out_path.display()))?;
    }
    std::fs::rename(&tmp_path, out_path)
        .with_context(|| format!("renaming {} into place", tmp_path.display()))?;
    progress(1.0);
    Ok(())
}

/// True when an OpusTags packet carries our comfort-mix marker.
pub(crate) fn has_mix_tag(data: &[u8]) -> bool {
    // OpusTags: magic(8) + vendor_len(u32) + vendor + count(u32) + comments.
    if data.len() < 16 || &data[..8] != b"OpusTags" {
        return false;
    }
    let read_u32 = |b: &[u8]| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let mut pos = 8;
    let vendor_len = read_u32(&data[pos..]);
    pos += 4 + vendor_len;
    if pos + 4 > data.len() {
        return false;
    }
    let count = read_u32(&data[pos..]);
    pos += 4;
    for _ in 0..count {
        if pos + 4 > data.len() {
            return false;
        }
        let len = read_u32(&data[pos..]);
        pos += 4;
        if pos + len > data.len() {
            return false;
        }
        if &data[pos..pos + len] == MIX_TAG.as_bytes() {
            return true;
        }
        pos += len;
    }
    false
}

/// Stream an archive as unmixed (mic, loopback) 48 kHz mono chunks, one
/// Opus packet at a time. Decoding (pre-skip, end trim, EOF) is the player's
/// `OpusArchiveReader`, so playback and retranscription share one timeline.
///
/// Strict, unlike playback: the reader conceals damaged pages and packets,
/// but a transcript built over concealed silence would silently replace a
/// complete one, so any damage fails the decode (and the retranscription
/// job, which then keeps the existing transcript — as in 0.2.x).
fn decode_opus_chunks(
    path: &Path,
    mut reader: OpusArchiveReader,
    mut on_pcm: impl FnMut(&[f32], &[f32]) -> Result<()>,
) -> Result<()> {
    let mixed = reader.mixed();
    // A lost page header is known from the index alone: fail before any
    // decoding rather than at the hole.
    if let Some(at) = reader.first_sync_hole() {
        bail!(
            "the archived audio {} is damaged near {:.1} s; not transcribing it",
            path.display(),
            at as f64 / 48_000.0
        );
    }

    // Inverse of [main cross; cross main] (determinant 0.5).
    let det = MIX_MAIN * MIX_MAIN - MIX_CROSS * MIX_CROSS;
    // Max Opus frame is 120 ms = 5760 samples/channel.
    let mut stereo = Vec::with_capacity(5760 * 2);
    let mut mic = Vec::with_capacity(5760);
    let mut lop = Vec::with_capacity(5760);

    loop {
        stereo.clear();
        let frames = reader.read_stereo(&mut stereo)?;
        if reader.damage() > 0 {
            bail!(
                "the archived audio {} is damaged near {:.1} s; not transcribing it",
                path.display(),
                reader.position() as f64 / 48_000.0
            );
        }
        if frames == 0 {
            break;
        }
        mic.clear();
        lop.clear();
        for frame in stereo.chunks_exact(2) {
            let (left, right) = (frame[0], frame[1]);
            if mixed {
                mic.push(((MIX_MAIN * left - MIX_CROSS * right) / det).clamp(-1.0, 1.0));
                lop.push(((MIX_MAIN * right - MIX_CROSS * left) / det).clamp(-1.0, 1.0));
            } else {
                mic.push(left.clamp(-1.0, 1.0));
                lop.push(right.clamp(-1.0, 1.0));
            }
        }
        on_pcm(&mic, &lop)?;
    }
    Ok(())
}

/// Decode an archived stereo Ogg Opus file back into (mic, loopback) mono
/// f32 tracks at 48 kHz, undoing the comfort mix when the file has one
/// (legacy files were hard-panned L=mic / R=loopback).
#[cfg(test)]
pub fn decode_opus(path: &Path) -> Result<(Vec<f32>, Vec<f32>)> {
    let mut mic = Vec::new();
    let mut lop = Vec::new();
    decode_opus_chunks(
        path,
        OpusArchiveReader::open(path)?,
        |mic_chunk, lop_chunk| {
            mic.extend_from_slice(mic_chunk);
            lop.extend_from_slice(lop_chunk);
            Ok(())
        },
    )?;
    Ok((mic, lop))
}

#[derive(Clone, Copy)]
pub enum ArchiveTrack {
    Mic,
    Loopback,
}

/// Decode one archived track at a time so long-meeting retranscription never
/// retains both complete tracks concurrently.
pub fn decode_opus_track_16k(path: &Path, track: ArchiveTrack) -> Result<Vec<f32>> {
    let mut resampler = crate::resample::StreamResampler::new(48_000, 16_000)?;
    let reader = OpusArchiveReader::open(path)?;
    // Room for the whole track plus what the resampler's flush adds (under two
    // input blocks): growing would copy it and hold up to twice its size.
    let mut output = Vec::with_capacity(reader.indexed_samples() as usize / 3 + 2048);
    decode_opus_chunks(path, reader, |mic, loopback| {
        let input = match track {
            ArchiveTrack::Mic => mic,
            ArchiveTrack::Loopback => loopback,
        };
        output.append(&mut resampler.push(input)?);
        Ok(())
    })?;
    output.append(&mut resampler.finish()?);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use audiopus::coder::Decoder;
    use ogg::PacketReader;

    fn write_test_wav(path: &Path, seconds: u32, tone_hz: Option<f32>) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::create(path, spec).unwrap();
        for i in 0..(48_000 * seconds) {
            let v = match tone_hz {
                Some(hz) => {
                    let t = i as f32 / 48_000.0;
                    ((t * hz * 2.0 * std::f32::consts::PI).sin() * 12_000.0) as i16
                }
                None => 0,
            };
            w.write_sample(v).unwrap();
        }
        w.finalize().unwrap();
    }

    /// Raw (no unmix) per-channel RMS of an archived file.
    fn raw_channel_rms(path: &Path) -> (f32, f32) {
        let file = BufReader::new(File::open(path).unwrap());
        let mut reader = PacketReader::new(file);
        let mut decoder = Decoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
        let mut pcm = vec![0i16; 5760 * 2];
        let (mut l2, mut r2, mut n) = (0f64, 0f64, 0u64);
        let mut headers = 0;
        while let Some(pkt) = reader.read_packet().unwrap() {
            if headers < 2 {
                headers += 1;
                continue;
            }
            let decoded = decoder.decode(Some(&pkt.data), &mut pcm, false).unwrap();
            for frame in pcm[..decoded * 2].chunks_exact(2) {
                let l = frame[0] as f64 / 32768.0;
                let r = frame[1] as f64 / 32768.0;
                l2 += l * l;
                r2 += r * r;
                n += 1;
            }
        }
        (
            ((l2 / n as f64) as f32).sqrt(),
            ((r2 / n as f64) as f32).sqrt(),
        )
    }

    #[test]
    fn frames_match_hound_and_a_short_file_is_an_error() {
        let path = std::env::temp_dir().join(format!("witness-pcm-{}.wav", std::process::id()));
        write_test_wav(&path, 1, Some(441.0));
        // Not a whole number of frames.
        let mut samples: Vec<i16> = hound::WavReader::open(&path)
            .unwrap()
            .into_samples()
            .map(|s| s.unwrap())
            .collect();
        samples.truncate(FRAME * 2 + 7);
        let spec = hound::WavReader::open(&path).unwrap().spec();
        let mut w = hound::WavWriter::create(&path, spec).unwrap();
        samples.iter().for_each(|&s| w.write_sample(s).unwrap());
        w.finalize().unwrap();

        let mut blocks = PcmBlocks::new(hound::WavReader::open(&path).unwrap());
        let read: Vec<i16> = (0..5)
            .flat_map(|_| blocks.next_frame().unwrap().to_vec())
            .collect();
        assert_eq!(read[..samples.len()], samples);
        assert!(read[samples.len()..].iter().all(|&s| s == 0));

        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(file.metadata().unwrap().len() - 2).unwrap();
        let mut blocks = PcmBlocks::new(hound::WavReader::open(&path).unwrap());
        assert!((0..3).any(|_| blocks.next_frame().is_err()));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn opus_roundtrip_comfort_mix_and_unmix() {
        let dir = std::env::temp_dir().join(format!("witness-opus-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mic = dir.join("mic.wav");
        let lop = dir.join("loop.wav");
        let out = dir.join("out.opus");
        write_test_wav(&mic, 3, Some(440.0)); // tone on the mic track
        write_test_wav(&lop, 3, None); // silence on the loopback track

        encode_opus(&mic, &lop, &out, 40, |_| {}).unwrap();
        assert!(out.exists());
        let size = std::fs::metadata(&out).unwrap().len();
        // 3 s @ ~40 kbps ≈ 15 kB; sanity-check the ballpark (tone compresses well).
        assert!(size > 1_000 && size < 80_000, "unexpected opus size {size}");

        // Playback comfort: the mic tone must be audible in BOTH ears,
        // stronger on the left (0.75 vs 0.25).
        let (raw_l, raw_r) = raw_channel_rms(&out);
        assert!(raw_l > 0.1, "left ear silent (rms {raw_l})");
        assert!(
            raw_r > 0.03,
            "right ear silent — comfort mix missing (rms {raw_r})"
        );
        assert!(
            raw_l > raw_r * 2.0,
            "expected mic biased left ({raw_l} vs {raw_r})"
        );

        // Retranscription: unmix must recover the separated tracks.
        let (mic_dec, lop_dec) = decode_opus(&out).unwrap();
        let expected = 3 * 48_000;
        assert!(
            (mic_dec.len() as i64 - expected).unsigned_abs() < 960,
            "decoded length {} vs expected {expected}",
            mic_dec.len()
        );
        let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
        let mic_rms = rms(&mic_dec);
        let lop_rms = rms(&lop_dec);
        assert!(mic_rms > 0.1, "mic track lost its tone (rms {mic_rms})");
        assert!(
            lop_rms < 0.05 && lop_rms < mic_rms / 6.0,
            "loopback track leaked audio after unmix (rms {lop_rms} vs mic {mic_rms})"
        );

        let mic_16k = decode_opus_track_16k(&out, ArchiveTrack::Mic).unwrap();
        let lop_16k = decode_opus_track_16k(&out, ArchiveTrack::Loopback).unwrap();
        assert!((mic_16k.len() as i64 - 3 * 16_000).unsigned_abs() < 640);
        assert!(rms(&mic_16k) > 0.1);
        assert!(rms(&lop_16k) < 0.05);

        // Reserved once, and tightly: a grown Vec would not fit this formula.
        let reserved = OpusArchiveReader::open(&out).unwrap().indexed_samples() as usize / 3 + 2048;
        for track in [&mic_16k, &lop_16k] {
            assert!(track.len() <= reserved && track.capacity() == reserved);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}

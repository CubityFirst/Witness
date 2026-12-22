//! Streaming resampler wrappers around rubato (mono only). Used for
//! device-rate → 48 kHz while recording, and 48 kHz → 16 kHz for ASR.

use anyhow::{ensure, Result};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Indexing, Resampler, SincInterpolationParameters, SincInterpolationType,
    WindowFunction,
};

const CHUNK: usize = 1024;
#[cfg(test)]
const ONE_SHOT_BATCH: usize = CHUNK * 16;

/// Mono streaming resampler; passthrough when rates match.
pub struct StreamResampler {
    inner: Option<Async<f32>>,
    pending: Vec<f32>,
    /// Output block buffer, sized to the resampler's largest output chunk.
    scratch: Vec<f32>,
}

impl StreamResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Result<StreamResampler> {
        ensure!(in_rate > 0, "input sample rate must be greater than zero");
        ensure!(out_rate > 0, "output sample rate must be greater than zero");
        if in_rate == out_rate {
            return Ok(StreamResampler {
                inner: None,
                pending: Vec::with_capacity(CHUNK),
                scratch: Vec::new(),
            });
        }
        // At exactly 3:1 (48 → 16 kHz) every output falls on a filter point, so
        // linear interpolation computes a second filter only to weight it by 0.
        let interpolation = if out_rate.checked_mul(3) == Some(in_rate) {
            SincInterpolationType::Nearest
        } else {
            SincInterpolationType::Linear
        };
        StreamResampler::with_interpolation(in_rate, out_rate, interpolation)
    }

    fn with_interpolation(
        in_rate: u32,
        out_rate: u32,
        interpolation: SincInterpolationType,
    ) -> Result<StreamResampler> {
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: Some(0.95),
            interpolation,
            oversampling_factor: 128,
            window: WindowFunction::Blackman2,
        };
        let inner = Async::<f32>::new_sinc(
            out_rate as f64 / in_rate as f64,
            1.1,
            &params,
            CHUNK,
            1,
            FixedAsync::Input,
        )?;
        let scratch = vec![0.0; inner.output_frames_max()];
        Ok(StreamResampler {
            inner: Some(inner),
            pending: Vec::with_capacity(CHUNK),
            scratch,
        })
    }

    /// Feed input samples; returns whatever output is ready.
    pub fn push(&mut self, samples: &[f32]) -> Result<Vec<f32>> {
        let Some(inner) = self.inner.as_mut() else {
            return Ok(samples.to_vec());
        };
        let mut out = Vec::new();
        let mut remaining = samples;

        // Complete the partial block retained from the previous call first.
        // Never append the whole caller buffer: that used to make a large push
        // allocate proportional to its input and repeatedly shift that buffer.
        if !self.pending.is_empty() {
            let needed = CHUNK - self.pending.len();
            let take = needed.min(remaining.len());
            self.pending.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];

            if self.pending.len() == CHUNK {
                process_block(inner, &mut self.scratch, &self.pending, None, &mut out)?;
                self.pending.clear();
            }
        }

        // Rubato reads through a borrowed slice adapter, so full blocks can
        // be processed directly from the caller's buffer without a copy.
        while remaining.len() >= CHUNK {
            let (chunk, rest) = remaining.split_at(CHUNK);
            process_block(inner, &mut self.scratch, chunk, None, &mut out)?;
            remaining = rest;
        }

        self.pending.extend_from_slice(remaining);
        debug_assert!(self.pending.len() < CHUNK);
        Ok(out)
    }

    /// Flush any buffered tail, at the end of the stream or before a long
    /// silence. Later input continues as if zeros had been pushed.
    pub fn finish(&mut self) -> Result<Vec<f32>> {
        let Some(inner) = self.inner.as_mut() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let len = self.pending.len();
            process_block(inner, &mut self.scratch, &self.pending, Some(len), &mut out)?;
            self.pending.clear();
        }
        // Drain the resampler's internal delay line with one block of silence.
        process_block(inner, &mut self.scratch, &[], Some(0), &mut out)?;
        Ok(out)
    }
}

/// Resample one input block (`partial_len` = valid frames of a short final
/// block, zero-padded by rubato) and append the output to `out`.
fn process_block(
    inner: &mut Async<f32>,
    scratch: &mut [f32],
    input: &[f32],
    partial_len: Option<usize>,
    out: &mut Vec<f32>,
) -> Result<()> {
    let adapter_in = InterleavedSlice::new(input, 1, input.len())?;
    let frames = scratch.len();
    let mut adapter_out = InterleavedSlice::new_mut(&mut *scratch, 1, frames)?;
    let indexing = partial_len.map(|n| Indexing::new().partial_len(n));
    let (_, written) =
        inner.process_into_buffer(&adapter_in, &mut adapter_out, indexing.as_ref())?;
    out.extend_from_slice(&scratch[..written]);
    Ok(())
}

/// One-shot mono resample of a whole buffer.
#[cfg(test)]
pub fn resample_all(samples: &[f32], in_rate: u32, out_rate: u32) -> Result<Vec<f32>> {
    let mut r = StreamResampler::new(in_rate, out_rate)?;
    if in_rate == out_rate {
        return Ok(samples.to_vec());
    }

    // Keep each temporary output returned by `push` bounded even when this is
    // called for a multi-hour recording. The returned Vec itself necessarily
    // remains proportional to the requested one-shot output.
    let mut out = Vec::new();
    for batch in samples.chunks(ONE_SHOT_BATCH) {
        out.append(&mut r.push(batch)?);
    }
    out.append(&mut r.finish()?);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, seconds: f32, hz: f32) -> Vec<f32> {
        (0..(rate as f32 * seconds) as usize)
            .map(|i| (i as f32 / rate as f32 * hz * 2.0 * std::f32::consts::PI).sin() * 0.5)
            .collect()
    }

    #[test]
    fn ratio_and_energy_preserved_44k_to_48k() {
        let input = sine(44_100, 1.0, 440.0);
        let out = resample_all(&input, 44_100, 48_000).unwrap();
        // finish() flushes the sinc delay line, so the output runs a couple
        // of thousand samples long — never short.
        let expected = 48_000f64;
        let len = out.len() as f64;
        assert!(
            len >= expected * 0.99 && len <= expected * 1.06,
            "length {} vs ~{expected}",
            out.len()
        );
        let rms = |s: &[f32]| (s.iter().map(|x| x * x).sum::<f32>() / s.len() as f32).sqrt();
        let (a, b) = (rms(&input), rms(&out));
        assert!((a - b).abs() / a < 0.1, "rms drifted: {a} -> {b}");
    }

    #[test]
    fn downsample_48k_to_16k() {
        let input = sine(48_000, 2.0, 300.0);
        let out = resample_all(&input, 48_000, 16_000).unwrap();
        assert!(
            (out.len() as i64 - 32_000).unsigned_abs() < 700,
            "length {}",
            out.len()
        );
    }

    #[test]
    fn passthrough_when_rates_match() {
        let input = sine(48_000, 0.1, 440.0);
        assert_eq!(resample_all(&input, 48_000, 48_000).unwrap(), input);
    }

    fn stream_with_pattern(
        input: &[f32],
        in_rate: u32,
        out_rate: u32,
        pattern: &[usize],
    ) -> Vec<f32> {
        let mut resampler = StreamResampler::new(in_rate, out_rate).unwrap();
        let mut out = Vec::new();
        let mut offset = 0;
        let mut step = 0;
        while offset < input.len() {
            let end = (offset + pattern[step % pattern.len()]).min(input.len());
            out.append(&mut resampler.push(&input[offset..end]).unwrap());
            offset = end;
            step += 1;
        }
        out.append(&mut resampler.finish().unwrap());
        out
    }

    #[test]
    fn arbitrary_push_boundaries_do_not_lose_or_duplicate_samples() {
        let input = sine(44_100, 2.37, 997.0);
        let aligned = stream_with_pattern(&input, 44_100, 48_000, &[CHUNK]);
        let irregular = stream_with_pattern(
            &input,
            44_100,
            48_000,
            &[1, 7, 1023, 2, 4097, 31, 511, 8192],
        );

        assert_eq!(irregular.len(), aligned.len());
        let max_delta = irregular
            .iter()
            .zip(&aligned)
            .map(|(left, right)| (left - right).abs())
            .fold(0.0_f32, f32::max);
        assert!(
            max_delta < 1e-6,
            "chunk boundaries changed output by {max_delta}"
        );
    }

    #[test]
    fn large_push_keeps_internal_buffer_bounded() {
        let input = sine(48_000, 20.0, 440.0);
        let mut resampler = StreamResampler::new(48_000, 16_000).unwrap();
        let out = resampler.push(&input).unwrap();

        assert!(resampler.pending.len() < CHUNK);
        assert!(
            resampler.pending.capacity() <= CHUNK,
            "pending buffer retained capacity for {} samples",
            resampler.pending.capacity()
        );
        assert!(out.len() > 300_000, "large push lost output samples");
    }

    #[test]
    fn one_shot_matches_irregular_streaming() {
        let input = sine(48_000, 3.125, 523.25);
        let one_shot = resample_all(&input, 48_000, 16_000).unwrap();
        let streamed = stream_with_pattern(&input, 48_000, 16_000, &[13, 2048, 5, 777]);

        assert_eq!(one_shot, streamed);
    }

    /// Same positions, same filter: bit for bit, not just close.
    #[test]
    fn three_to_one_is_bit_identical_to_linear_interpolation() {
        let mut linear =
            StreamResampler::with_interpolation(48_000, 16_000, SincInterpolationType::Linear)
                .unwrap();
        let mut nearest = StreamResampler::new(48_000, 16_000).unwrap();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut same = |input: Option<&[f32]>| {
            let [a, b] = [&mut linear, &mut nearest].map(|r| match input {
                Some(input) => r.push(input).unwrap(),
                None => r.finish().unwrap(),
            });
            assert_eq!(a.len(), b.len());
            assert!(a.iter().zip(&b).all(|(a, b)| a.to_bits() == b.to_bits()));
        };
        for round in 0..400usize {
            let noise: Vec<f32> = (0..1 + round * 37 % 5_000)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    // Full scale down to near-silence, and digital silence.
                    let gain = [1.0, 0.1, 1e-4, 1e-20, 0.0][round % 5];
                    ((seed >> 40) as f32 / (1u64 << 23) as f32 - 1.0) * gain
                })
                .collect();
            same(Some(&noise));
        }
        same(None);
    }

    #[test]
    fn zero_sample_rates_are_rejected() {
        assert!(StreamResampler::new(0, 48_000).is_err());
        assert!(StreamResampler::new(48_000, 0).is_err());
    }
}

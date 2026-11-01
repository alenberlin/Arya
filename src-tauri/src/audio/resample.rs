//! Downmix and resample helpers (pure, unit-tested).

use std::cell::RefCell;
use std::collections::HashMap;

use rubato::{Resampler, SincFixedIn, SincInterpolationParameters, SincInterpolationType};

use crate::speech::AudioClip;

/// Averages interleaved channels into mono. A mono input is returned as-is.
pub fn downmix_interleaved(samples: &[f32], channels: u16) -> Vec<f32> {
    if channels <= 1 {
        return samples.to_vec();
    }
    let ch = channels as usize;
    samples
        .chunks_exact(ch)
        .map(|frame| frame.iter().sum::<f32>() / ch as f32)
        .collect()
}

thread_local! {
    /// Cache resamplers per input rate: `SincFixedIn` precomputes a large sinc
    /// table at construction, so reuse the instance and clear only its stateful
    /// delay line (`reset()`) instead of rebuilding on every snapshot during
    /// streaming. Thread-local avoids a shared lock — each capture/preview
    /// thread keeps its own.
    static RESAMPLERS: RefCell<HashMap<u32, SincFixedIn<f32>>> = RefCell::new(HashMap::new());
}

/// Resamples mono audio from `input_rate` to 16 kHz with a windowed-sinc
/// filter (anti-aliased). Returns the input untouched when already 16 kHz.
pub fn resample_to_16k(mono: &[f32], input_rate: u32) -> Result<Vec<f32>, rubato::ResampleError> {
    if input_rate == AudioClip::SAMPLE_RATE {
        return Ok(mono.to_vec());
    }
    if mono.is_empty() {
        return Ok(Vec::new());
    }
    const CHUNK: usize = 1024;
    let ratio = AudioClip::SAMPLE_RATE as f64 / input_rate as f64;
    RESAMPLERS.with(|cell| {
        let mut cache = cell.borrow_mut();
        let resampler = cache.entry(input_rate).or_insert_with(|| {
            let params = SincInterpolationParameters {
                sinc_len: 128,
                f_cutoff: 0.95,
                interpolation: SincInterpolationType::Linear,
                oversampling_factor: 128,
                window: rubato::WindowFunction::BlackmanHarris2,
            };
            SincFixedIn::<f32>::new(ratio, 1.1, params, CHUNK, 1)
                .expect("valid resampler construction")
        });
        // Independent of the previous call: clear the internal delay line.
        resampler.reset();

        let delay = resampler.output_delay();
        let expected_len = (mono.len() as f64 * ratio).round() as usize;
        let mut out = Vec::with_capacity(expected_len + CHUNK);
        let mut position = 0usize;
        while position + CHUNK <= mono.len() {
            let frames = resampler.process(&[&mono[position..position + CHUNK]], None)?;
            out.extend_from_slice(&frames[0]);
            position += CHUNK;
        }
        let remainder = &mono[position..];
        if !remainder.is_empty() {
            let frames = resampler.process_partial(Some(&[remainder]), None)?;
            out.extend_from_slice(&frames[0]);
        }
        // Flush the delay line, then drop the leading delay + pad artifacts so
        // output aligns with the input signal exactly.
        while out.len() < delay + expected_len {
            let frames = resampler.process_partial::<&[f32]>(None, None)?;
            if frames[0].is_empty() {
                break;
            }
            out.extend_from_slice(&frames[0]);
        }
        Ok(out.into_iter().skip(delay).take(expected_len).collect())
    })
}

/// Incremental capture normalizer. Every raw frame is mixed/resampled once;
/// snapshots expose only stable output and finalization flushes the filter tail.
pub struct ProgressiveNormalizer {
    rate: u32,
    channels: usize,
    processed_raw: usize,
    pending: Vec<f32>,
    output: Vec<f32>,
    resampler: Option<SincFixedIn<f32>>,
    skip: usize,
    finished: bool,
}
impl ProgressiveNormalizer {
    /// Builds a normalizer for one capture device format.
    pub fn new(rate: u32, channels: u16) -> Result<Self, String> {
        if rate == 0 || channels == 0 {
            return Err("Invalid audio device format".into());
        }
        let resampler = if rate == AudioClip::SAMPLE_RATE {
            None
        } else {
            Some(
                SincFixedIn::new(
                    AudioClip::SAMPLE_RATE as f64 / rate as f64,
                    1.1,
                    SincInterpolationParameters {
                        sinc_len: 128,
                        f_cutoff: 0.95,
                        interpolation: SincInterpolationType::Linear,
                        oversampling_factor: 128,
                        window: rubato::WindowFunction::BlackmanHarris2,
                    },
                    1024,
                    1,
                )
                .map_err(|error| error.to_string())?,
            )
        };
        let skip = resampler.as_ref().map_or(0, Resampler::output_delay);
        Ok(Self {
            rate,
            channels: channels as usize,
            processed_raw: 0,
            pending: Vec::new(),
            output: Vec::new(),
            resampler,
            skip,
            finished: false,
        })
    }

    fn append_output(&mut self, output: &[f32]) {
        let skip = self.skip.min(output.len());
        self.skip -= skip;
        self.output.extend_from_slice(&output[skip..]);
    }

    /// Advances through the new suffix of an append-only interleaved capture.
    pub fn update(&mut self, raw: &[f32], finish: bool) -> Result<&[f32], String> {
        if self.finished {
            return Ok(&self.output);
        }
        if raw.len() < self.processed_raw {
            return Err("Capture input moved backwards".into());
        }
        let end = raw.len() / self.channels * self.channels;
        for frame in raw[self.processed_raw..end].chunks_exact(self.channels) {
            self.pending
                .push(frame.iter().sum::<f32>() / self.channels as f32);
        }
        self.processed_raw = end;
        if self.resampler.is_none() {
            self.output.append(&mut self.pending);
        } else {
            let mut consumed = 0;
            while self.pending.len() - consumed >= 1024 {
                let frames = self
                    .resampler
                    .as_mut()
                    .unwrap()
                    .process(&[&self.pending[consumed..consumed + 1024]], None)
                    .map_err(|error| error.to_string())?;
                self.append_output(&frames[0]);
                consumed += 1024;
            }
            self.pending.drain(..consumed);
            if finish {
                if !self.pending.is_empty() {
                    let frames = self
                        .resampler
                        .as_mut()
                        .unwrap()
                        .process_partial(Some(&[self.pending.as_slice()]), None)
                        .map_err(|error| error.to_string())?;
                    self.append_output(&frames[0]);
                    self.pending.clear();
                }
                let expected = ((end / self.channels) as f64 * AudioClip::SAMPLE_RATE as f64
                    / self.rate as f64)
                    .round() as usize;
                while self.output.len() < expected {
                    let frames = self
                        .resampler
                        .as_mut()
                        .unwrap()
                        .process_partial::<&[f32]>(None, None)
                        .map_err(|error| error.to_string())?;
                    if frames[0].is_empty() {
                        break;
                    }
                    self.append_output(&frames[0]);
                }
                self.output.truncate(expected);
            }
        }
        self.finished = finish;
        Ok(&self.output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f32, secs: f32) -> Vec<f32> {
        let n = (rate as f32 * secs) as usize;
        (0..n)
            .map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate as f32).sin())
            .collect()
    }

    fn zero_crossings(samples: &[f32]) -> usize {
        samples
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count()
    }

    #[test]
    fn incremental_snapshots_are_stable_and_final_output_matches_batch() {
        for rate in [16_000, 44_100, 48_000] {
            let input = sine(rate, 440.0, 1.17);
            let stereo: Vec<_> = input.iter().flat_map(|sample| [*sample, *sample]).collect();
            let mut progressive = ProgressiveNormalizer::new(rate, 2).unwrap();
            let mut previous = Vec::new();
            for end in (1..stereo.len()).step_by(937) {
                let snapshot = progressive.update(&stereo[..end], false).unwrap();
                assert!(snapshot.starts_with(&previous));
                previous = snapshot.to_vec();
            }
            let final_samples = progressive.update(&stereo, true).unwrap();
            let expected = resample_to_16k(&input, rate).unwrap();
            assert_eq!(final_samples.len(), expected.len());
            assert!(final_samples
                .iter()
                .zip(expected)
                .all(|(a, b)| (a - b).abs() < 0.000001));
        }
    }

    #[test]
    fn downmix_averages_stereo_frames() {
        let stereo = [1.0, 0.0, 0.5, 0.5, -1.0, 1.0];
        assert_eq!(downmix_interleaved(&stereo, 2), vec![0.5, 0.5, 0.0]);
    }

    #[test]
    fn downmix_passes_mono_through() {
        let mono = [0.1, 0.2, 0.3];
        assert_eq!(downmix_interleaved(&mono, 1), mono.to_vec());
    }

    #[test]
    fn resample_48k_to_16k_preserves_duration_and_pitch() {
        let input = sine(48_000, 440.0, 1.0);
        let out = resample_to_16k(&input, 48_000).unwrap();
        // Duration within 2%.
        let expected = 16_000.0;
        assert!(
            (out.len() as f64 - expected).abs() / expected < 0.02,
            "got {} samples",
            out.len()
        );
        // A 440 Hz tone keeps ~440 positive-going zero crossings per second.
        let crossings = zero_crossings(&out);
        assert!(
            (crossings as f64 - 440.0).abs() < 15.0,
            "got {crossings} crossings"
        );
    }

    #[test]
    fn resample_16k_is_identity() {
        let input = sine(16_000, 200.0, 0.25);
        let out = resample_to_16k(&input, 16_000).unwrap();
        assert_eq!(out, input);
    }

    #[test]
    fn resample_empty_is_empty() {
        assert!(resample_to_16k(&[], 48_000).unwrap().is_empty());
    }
}

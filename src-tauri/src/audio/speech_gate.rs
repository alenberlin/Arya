//! A conservative energy gate that keeps near-silent dictations away from ASR.
//!
//! whisper turns silence into confident hallucinations ("Thank you."), so a
//! clip with no sustained energy is reported as "No speech detected" instead
//! of being transcribed and pasted.

use crate::speech::AudioClip;

/// Length of one analysis window.
pub const GATE_WINDOW_MS: usize = 50;

/// A window is active when its RMS reaches this level. Conservative: it sits
/// 5 dB above a -60 dBFS idle-mic floor yet 10 dB below the quietest speech
/// we must keep (-45 dBFS RMS), so soft talkers are never gated; a noisy room
/// above it simply passes through to ASR as before.
pub const GATE_DBFS: f32 = -55.0;

/// Consecutive active windows (150 ms) a clip needs to count as speech. A
/// Right-Shift key click and its ring, which the microphone records at
/// key-down and key-up, span at most two windows; a spoken syllable spans more.
pub const GATE_MIN_ACTIVE_RUN: usize = 3;

// The mission contract bounds the gate: it must never be stricter than this.
const _: () = assert!(GATE_DBFS <= -50.0 && GATE_MIN_ACTIVE_RUN == 3);

/// True when `clip` holds no sustained energy and must not be transcribed:
/// its longest run of consecutive active windows is shorter than
/// [`GATE_MIN_ACTIVE_RUN`]. A trailing partial window counts as a window.
pub fn is_near_silent(clip: &AudioClip) -> bool {
    let window = AudioClip::SAMPLE_RATE as usize * GATE_WINDOW_MS / 1000;
    let threshold = 10f32.powf(GATE_DBFS / 10.0);
    let mut run = 0;
    for chunk in clip.samples.chunks(window) {
        let mean_square = chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32;
        if mean_square >= threshold {
            run += 1;
            if run >= GATE_MIN_ACTIVE_RUN {
                return false;
            }
        } else {
            run = 0;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = AudioClip::SAMPLE_RATE as f32;

    fn amplitude(dbfs: f32) -> f32 {
        10f32.powf(dbfs / 20.0)
    }

    fn samples_for(secs: f32) -> usize {
        (secs * RATE).round() as usize
    }

    /// Deterministic uniform white noise with the given RMS.
    fn noise(secs: f32, dbfs: f32) -> Vec<f32> {
        // Uniform on [-a, a] has RMS a / sqrt(3).
        let peak = amplitude(dbfs) * 3f32.sqrt();
        let mut state: u32 = 0x9E37_79B9;
        (0..samples_for(secs))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state as f32 / u32::MAX as f32 * 2.0 - 1.0) * peak
            })
            .collect()
    }

    /// A voiced, syllable-modulated tone (harmonics of 140 Hz under a 4 Hz
    /// envelope) scaled to the given overall RMS, optionally Hann-tapered.
    fn speech_like(secs: f32, dbfs: f32, hann: bool) -> Vec<f32> {
        let len = samples_for(secs);
        let mut signal: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / RATE;
                let voice: f32 = (1..=6)
                    .map(|h| (std::f32::consts::TAU * 140.0 * h as f32 * t).sin() / h as f32)
                    .sum();
                let syllables = 0.6 + 0.4 * (std::f32::consts::TAU * 4.0 * t).sin();
                let taper = if hann {
                    (std::f32::consts::PI * i as f32 / len as f32).sin().powi(2)
                } else {
                    1.0
                };
                voice * syllables * taper
            })
            .collect();
        let rms = (signal.iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt();
        let gain = amplitude(dbfs) / rms;
        signal.iter_mut().for_each(|s| *s *= gain);
        signal
    }

    /// A key click: a decaying 2 kHz burst at the given RMS.
    fn click(secs: f32, dbfs: f32) -> Vec<f32> {
        let len = samples_for(secs);
        let mut signal: Vec<f32> = (0..len)
            .map(|i| {
                let t = i as f32 / RATE;
                (std::f32::consts::TAU * 2000.0 * t).sin() * (-t * 150.0).exp()
            })
            .collect();
        let rms = (signal.iter().map(|s| s * s).sum::<f32>() / len as f32).sqrt();
        let gain = amplitude(dbfs) / rms;
        signal.iter_mut().for_each(|s| *s *= gain);
        signal
    }

    /// Adds `overlay` into `base` starting at `at_secs`.
    fn mix(mut base: Vec<f32>, overlay: &[f32], at_secs: f32) -> Vec<f32> {
        let start = samples_for(at_secs);
        for (target, sample) in base[start..start + overlay.len()].iter_mut().zip(overlay) {
            *target += sample;
        }
        base
    }

    fn gated(samples: Vec<f32>) -> bool {
        is_near_silent(&AudioClip { samples })
    }

    #[test]
    fn digital_silence_is_gated() {
        assert!(gated(vec![0.0; samples_for(2.0)]));
    }

    #[test]
    fn steady_room_noise_is_gated() {
        assert!(gated(noise(3.0, -60.0)), "-60 dBFS noise");
        assert!(gated(noise(3.0, -70.0)), "-70 dBFS noise");
    }

    #[test]
    fn key_clicks_at_key_down_and_up_are_gated() {
        let clip = noise(2.0, -70.0);
        let clip = mix(clip, &click(0.02, -25.0), 0.05);
        let clip = mix(clip, &click(0.02, -25.0), 1.98);
        assert!(gated(clip));
    }

    #[test]
    fn key_clicks_straddling_window_boundaries_are_gated() {
        // 2.03 s is not a multiple of 50 ms: the last window is a partial one,
        // and the second click ends 10 ms before the end of the clip.
        let clip = noise(2.03, -70.0);
        let clip = mix(clip, &click(0.04, -25.0), 0.075);
        let clip = mix(clip, &click(0.04, -25.0), 1.98);
        assert_eq!(clip.len(), samples_for(2.03));
        assert!(gated(clip));
    }

    #[test]
    fn quiet_speech_passes() {
        assert!(!gated(speech_like(3.0, -45.0, false)));
    }

    #[test]
    fn a_single_short_word_passes_at_any_window_offset() {
        for offset in [1.0, 1.025] {
            let clip = mix(noise(3.0, -70.0), &speech_like(0.25, -40.0, true), offset);
            assert!(!gated(clip), "word at {offset} s");
        }
    }

    #[test]
    fn a_short_burst_in_long_silence_passes() {
        let clip = mix(noise(10.0, -70.0), &speech_like(0.5, -35.0, false), 4.0);
        assert!(!gated(clip));
    }

    #[test]
    fn loud_and_clipped_audio_passes() {
        assert!(!gated(speech_like(2.0, -6.0, false)));
        let clipped = speech_like(2.0, 6.0, false)
            .into_iter()
            .map(|s| s.clamp(-1.0, 1.0))
            .collect();
        assert!(!gated(clipped));
    }

    #[test]
    fn speech_cut_off_at_the_end_counts_the_partial_last_window() {
        // Speech fills the last 130 ms: two whole windows plus a 30 ms one.
        let clip = mix(noise(2.03, -70.0), &speech_like(0.13, -40.0, false), 1.9);
        assert!(!gated(clip));
    }

    #[test]
    fn a_clip_shorter_than_one_window_is_a_single_window() {
        assert!(gated(speech_like(0.03, -20.0, false)));
    }
}

//! Disk-first recording worker.
//!
//! A dedicated thread owns the cpal stream and the WAV sink. Samples flow
//! from the audio callback over a channel and hit disk continuously, so a
//! crash at any moment loses at most the unflushed tail.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tracing::{error, warn};

use crate::audio::wav_file::WavSink;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "kebab-case")]
pub enum RecorderState {
    Idle,
    Recording,
    Paused,
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct RecorderStatus {
    pub warning: Option<String>,
    pub state: RecorderState,
    pub elapsed_ms: u64,
    pub level: f32,
    pub session_id: Option<String>,
    pub note_id: Option<String>,
}

pub struct StartSpec {
    pub session_id: String,
    pub note_id: String,
    pub final_path: PathBuf,
    pub device: Option<String>,
}

enum Command {
    Start(
        StartSpec,
        mpsc::Sender<crate::error::AryaResult<(u32, u16)>>,
    ),
    Pause(mpsc::Sender<crate::error::AryaResult<()>>),
    Resume(mpsc::Sender<crate::error::AryaResult<()>>),
    /// Finalize and rename; replies with the final path.
    Finish(mpsc::Sender<crate::error::AryaResult<PathBuf>>),
    Status(mpsc::Sender<RecorderStatus>),
    /// Drains the rolling live-preview buffer: (interleaved samples, rate, channels).
    TakePreview(mpsc::Sender<Option<(Vec<f32>, u32, u16)>>),
}

#[derive(Clone)]
pub struct Recorder {
    warning: Arc<Mutex<Option<String>>>,
    sender: mpsc::Sender<Command>,
    elapsed_ms: Arc<AtomicU64>,
}

struct Active {
    capture_gap: Arc<AtomicBool>,
    spec: StartSpec,
    sink: WavSink,
    stream: Option<cpal::Stream>,
    sample_rx: mpsc::Receiver<Vec<f32>>,
    sample_free_tx: mpsc::SyncSender<Vec<f32>>,
    sample_rate: u32,
    channels: u16,
    written_frames: u64,
    paused: bool,
    /// Rolling buffer of recent raw samples for the ephemeral live preview.
    ///
    /// A `VecDeque` gives us O(1) `push_back` plus O(k) trimming when the
    /// rolling cap is hit, replacing the old `Vec::extend_from_slice` +
    /// `Vec::drain(..excess)` pair which was O(n) per chunk because the drain
    /// memmoved the whole tail on every push. With ~30s of 48 kHz mono audio
    /// that single drain call accounted for the majority of the recorder
    /// thread's CPU once a long meeting got going.
    preview: VecDeque<f32>,
}

type RecorderStream = (
    cpal::Stream,
    mpsc::Receiver<Vec<f32>>,
    mpsc::SyncSender<Vec<f32>>,
    u32,
    u16,
    Arc<AtomicBool>,
);

impl Recorder {
    pub fn spawn() -> Self {
        let (sender, receiver) = mpsc::channel::<Command>();
        let level_milli = Arc::new(AtomicU32::new(0));
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let level_out = Arc::clone(&level_milli);
        let elapsed_out = Arc::clone(&elapsed_ms);
        let warning = Arc::new(Mutex::new(None));
        let warning_out = warning.clone();
        std::thread::Builder::new()
            .name("arya-recorder".into())
            .spawn(move || run_loop(receiver, level_out, elapsed_out, warning_out))
            .expect("spawn recorder thread");
        Self {
            sender,
            elapsed_ms,
            warning,
        }
    }

    pub fn start(&self, spec: StartSpec) -> crate::error::AryaResult<(u32, u16)> {
        let (tx, rx) = mpsc::channel();
        self.sender
            .send(Command::Start(spec, tx))
            .map_err(|_| "recorder gone".to_string())?;
        rx.recv().map_err(|_| "recorder gone".to_string())?
    }

    pub fn pause(&self) -> crate::error::AryaResult<()> {
        self.round_trip(Command::Pause)
    }

    pub fn resume(&self) -> crate::error::AryaResult<()> {
        self.round_trip(Command::Resume)
    }

    pub fn finish(&self) -> crate::error::AryaResult<PathBuf> {
        let (tx, rx) = mpsc::channel();
        self.sender
            .send(Command::Finish(tx))
            .map_err(|_| "recorder gone".to_string())?;
        rx.recv().map_err(|_| "recorder gone".to_string())?
    }

    pub fn status(&self) -> RecorderStatus {
        let (tx, rx) = mpsc::channel();
        if self.sender.send(Command::Status(tx)).is_err() {
            return RecorderStatus {
                warning: self
                    .warning
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                state: RecorderState::Idle,
                elapsed_ms: 0,
                level: 0.0,
                session_id: None,
                note_id: None,
            };
        }
        rx.recv().unwrap_or(RecorderStatus {
            warning: self
                .warning
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            state: RecorderState::Idle,
            elapsed_ms: 0,
            level: 0.0,
            session_id: None,
            note_id: None,
        })
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.elapsed_ms.load(Ordering::Relaxed)
    }

    /// Takes whatever live-preview audio accumulated since the last call.
    pub fn take_preview(&self) -> Option<(Vec<f32>, u32, u16)> {
        let (tx, rx) = mpsc::channel();
        self.sender.send(Command::TakePreview(tx)).ok()?;
        rx.recv().ok().flatten()
    }

    fn round_trip(
        &self,
        make: impl FnOnce(mpsc::Sender<crate::error::AryaResult<()>>) -> Command,
    ) -> crate::error::AryaResult<()> {
        let (tx, rx) = mpsc::channel();
        self.sender
            .send(make(tx))
            .map_err(|_| "recorder gone".to_string())?;
        rx.recv().map_err(|_| "recorder gone".to_string())?
    }
}

fn run_loop(
    receiver: mpsc::Receiver<Command>,
    level_out: Arc<AtomicU32>,
    elapsed_out: Arc<AtomicU64>,
    warning: Arc<Mutex<Option<String>>>,
) {
    let mut active: Option<Active> = None;
    loop {
        // Drain pending samples to disk, then service one command (or tick).
        if let Some(state) = active.as_mut() {
            drain_samples(state, &level_out, &elapsed_out, &warning);
        }
        match receiver.recv_timeout(std::time::Duration::from_millis(40)) {
            Ok(Command::Start(spec, reply)) => {
                if active.is_some() {
                    let _ = reply.send(Err("already recording".into()));
                    continue;
                }
                *warning.lock().unwrap_or_else(|e| e.into_inner()) = None;
                match begin(spec, Arc::clone(&level_out)) {
                    Ok(state) => {
                        let _ = reply.send(Ok((state.sample_rate, state.channels)));
                        active = Some(state);
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            }
            Ok(Command::Pause(reply)) => {
                let result = match active.as_mut() {
                    Some(state) if !state.paused => {
                        state.stream.take();
                        state.paused = true;
                        Ok(())
                    }
                    Some(_) => Err("already paused".into()),
                    None => Err("not recording".into()),
                };
                let _ = reply.send(result);
            }
            Ok(Command::Resume(reply)) => {
                let result = match active.as_mut() {
                    Some(state) if state.paused => {
                        build_stream(state.spec.device.as_deref(), Arc::clone(&level_out)).and_then(
                            |(
                                stream,
                                sample_rx,
                                sample_free_tx,
                                sample_rate,
                                channels,
                                capture_gap,
                            )| {
                                if sample_rate != state.sample_rate || channels != state.channels {
                                    return Err("input format changed while paused".into());
                                }
                                state.capture_gap = capture_gap;
                                state.sample_rx = sample_rx;
                                state.sample_free_tx = sample_free_tx;
                                state.stream = Some(stream);
                                state.paused = false;
                                Ok(())
                            },
                        )
                    }
                    Some(_) => Err("not paused".into()),
                    None => Err("not recording".into()),
                };
                let _ = reply.send(result);
            }
            Ok(Command::Finish(reply)) => match active.take() {
                Some(mut state) => {
                    state.stream.take();
                    drain_samples(&mut state, &level_out, &elapsed_out, &warning);
                    let final_path = state.spec.final_path.clone();
                    let result = state
                        .sink
                        .finalize(&final_path)
                        .map(|()| final_path)
                        .map_err(crate::error::AryaError::from_display);
                    level_out.store(0, Ordering::Relaxed);
                    let _ = reply.send(result);
                }
                None => {
                    let _ = reply.send(Err("not recording".into()));
                }
            },
            Ok(Command::Status(reply)) => {
                let status = match &active {
                    Some(state) => RecorderStatus {
                        warning: warning.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                        state: if state.paused {
                            RecorderState::Paused
                        } else {
                            RecorderState::Recording
                        },
                        elapsed_ms: elapsed_out.load(Ordering::Relaxed),
                        level: level_out.load(Ordering::Relaxed) as f32 / 1000.0,
                        session_id: Some(state.spec.session_id.clone()),
                        note_id: Some(state.spec.note_id.clone()),
                    },
                    None => RecorderStatus {
                        warning: warning.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                        state: RecorderState::Idle,
                        elapsed_ms: 0,
                        level: 0.0,
                        session_id: None,
                        note_id: None,
                    },
                };
                let _ = reply.send(status);
            }
            Ok(Command::TakePreview(reply)) => {
                let payload = active.as_mut().map(|state| {
                    // Drain the ring into a contiguous Vec that the preview
                    // consumer (live-transcription ticker) can index directly.
                    // VecDeque::make_contiguous gives us a single &[T] slice
                    // covering all live elements, which we copy once into a
                    // fresh Vec; the recorder thread keeps a fresh empty ring
                    // for the next accumulation window.
                    let drained: Vec<f32> = state.preview.iter().copied().collect();
                    state.preview.clear();
                    (drained, state.sample_rate, state.channels)
                });
                let _ = reply.send(payload);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn begin(spec: StartSpec, level_out: Arc<AtomicU32>) -> crate::error::AryaResult<Active> {
    let (stream, sample_rx, sample_free_tx, sample_rate, channels, capture_gap) =
        build_stream(spec.device.as_deref(), level_out)?;
    let sink = WavSink::create(&spec.final_path, sample_rate, channels)
        .map_err(crate::error::AryaError::from_display)?;
    Ok(Active {
        capture_gap,
        spec,
        sink,
        stream: Some(stream),
        sample_rx,
        sample_free_tx,
        sample_rate,
        channels,
        written_frames: 0,
        paused: false,
        preview: VecDeque::new(),
    })
}

fn build_stream(
    device_name: Option<&str>,
    level_out: Arc<AtomicU32>,
) -> crate::error::AryaResult<RecorderStream> {
    let host = cpal::default_host();
    let device = match device_name {
        Some(name) => host
            .input_devices()
            .map_err(crate::error::AryaError::from_display)?
            .find(|d| {
                d.description()
                    .map(|desc| desc.name() == name)
                    .unwrap_or(false)
            })
            .ok_or_else(|| crate::error::AryaError::message("input device not found"))?,
        None => host
            .default_input_device()
            .ok_or_else(|| crate::error::AryaError::message("no input device"))?,
    };
    let config = device
        .default_input_config()
        .map_err(crate::error::AryaError::from_display)?;
    let sample_rate = config.sample_rate();
    let channels = config.channels();
    let sample_format = config.sample_format();
    let stream_config: cpal::StreamConfig = config.into();
    let (stream, sample_rx, sample_free_tx, capture_gap) = match sample_format {
        cpal::SampleFormat::F32 => {
            let (callback, sample_rx, sample_free_tx) =
                crate::audio::sample_block_channel(sample_rate, channels, Arc::clone(&level_out));
            let capture_gap = callback.capture_gap_flag();
            let stream_gap = capture_gap.clone();
            let stream = device
                .build_input_stream(
                    stream_config,
                    move |data: &[f32], _| {
                        callback.send_f32(data);
                    },
                    move |e| {
                        stream_gap.store(true, Ordering::Relaxed);
                        warn!(error = %e, "recording stream error");
                    },
                    None,
                )
                .map_err(crate::error::AryaError::from_display)?;
            (stream, sample_rx, sample_free_tx, capture_gap)
        }
        cpal::SampleFormat::I16 => {
            let (callback, sample_rx, sample_free_tx) =
                crate::audio::sample_block_channel(sample_rate, channels, Arc::clone(&level_out));
            let capture_gap = callback.capture_gap_flag();
            let stream_gap = capture_gap.clone();
            let stream = device
                .build_input_stream(
                    stream_config,
                    move |data: &[i16], _| {
                        callback.send_i16(data);
                    },
                    move |e| {
                        stream_gap.store(true, Ordering::Relaxed);
                        warn!(error = %e, "recording stream error");
                    },
                    None,
                )
                .map_err(crate::error::AryaError::from_display)?;
            (stream, sample_rx, sample_free_tx, capture_gap)
        }
        other => {
            return Err(crate::error::AryaError::message(format!(
                "unsupported sample format {other:?}"
            )))
        }
    };
    stream
        .play()
        .map_err(crate::error::AryaError::from_display)?;
    Ok((
        stream,
        sample_rx,
        sample_free_tx,
        sample_rate,
        channels,
        capture_gap,
    ))
}

fn drain_samples(
    state: &mut Active,
    level_out: &AtomicU32,
    elapsed_out: &AtomicU64,
    warning: &Mutex<Option<String>>,
) {
    if state.capture_gap.load(Ordering::Relaxed) {
        *warning.lock().unwrap_or_else(|e| e.into_inner()) = Some("Microphone audio was interrupted or dropped. Saved audio remains available; check the transcript for gaps.".into());
    }
    let mut latest_level = None;
    while let Ok(chunk) = state.sample_rx.try_recv() {
        let rms = crate::audio::sample_rms(&chunk);
        latest_level = Some(rms);
        if state.sink.write_f32(&chunk).is_err() {
            error!("recording: failed to write samples");
            *warning.lock().unwrap_or_else(|e| e.into_inner()) = Some("Microphone audio could not be saved. Finish the recording; previously saved bytes remain recoverable.".into());
            state.stream.take();
            state.paused = true;
            crate::audio::recycle_sample_block(&state.sample_free_tx, chunk);
            continue;
        }
        for s in &chunk {
            state.preview.push_back(*s);
        }
        let cap = (state.sample_rate as usize) * (state.channels as usize) * 30;
        // Trim the head of the ring to keep only the most recent `cap` samples.
        // `pop_front` is O(1) on a VecDeque, so trimming never has to memmove
        // the live tail even on a long meeting.
        while state.preview.len() > cap {
            state.preview.pop_front();
        }
        state.written_frames += chunk.len() as u64 / state.channels as u64;
        crate::audio::recycle_sample_block(&state.sample_free_tx, chunk);
    }
    if state.sink.flush().is_err() {
        *warning.lock().unwrap_or_else(|e| e.into_inner()) = Some("Microphone audio could not be flushed to disk. Finish the recording to recover saved bytes.".into());
        state.stream.take();
        state.paused = true;
    }
    if let Some(rms) = latest_level {
        level_out.store((rms.clamp(0.0, 1.0) * 1000.0) as u32, Ordering::Relaxed);
    }
    elapsed_out.store(
        state.written_frames * 1000 / state.sample_rate as u64,
        Ordering::Relaxed,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn microphone_overrun_is_visible_without_discarding_saved_samples() {
        let dir = std::env::temp_dir().join(format!("arya-recorder-gap-{}", uuid::Uuid::new_v4()));
        let final_path = dir.join("microphone.wav");
        let level = Arc::new(AtomicU32::new(0));
        let (callback, sample_rx, sample_free_tx) =
            crate::audio::sample_block_channel(16000, 1, level.clone());
        let mut active = Active {
            capture_gap: callback.capture_gap_flag(),
            spec: StartSpec {
                session_id: "fixture".into(),
                note_id: "fixture".into(),
                final_path: final_path.clone(),
                device: None,
            },
            sink: WavSink::create(&final_path, 16000, 1).unwrap(),
            stream: None,
            sample_rx,
            sample_free_tx,
            sample_rate: 16000,
            channels: 1,
            written_frames: 0,
            paused: false,
            preview: VecDeque::new(),
        };
        callback.send_f32(&[0.25; 160]);
        callback.send_f32(&vec![0.5; 16001]);
        let warning = Mutex::new(None);
        drain_samples(&mut active, &level, &AtomicU64::new(0), &warning);
        assert!(warning
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .contains("dropped"));
        assert_eq!(active.written_frames, 160);
        active.sink.finalize(&final_path).unwrap();
        assert_eq!(hound::WavReader::open(&final_path).unwrap().len(), 160);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

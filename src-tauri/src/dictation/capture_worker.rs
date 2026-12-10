//! Owns cpal capture on a dedicated thread.
//!
//! cpal streams are not Send on macOS, so a worker thread owns the
//! `CaptureHandle` and the rest of the app talks to it over channels.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::audio::{start_capture, CaptureError, CaptureHandle, CaptureHealth};
use crate::speech::AudioClip;

enum Command {
    Start {
        device: Option<String>,
        reply: mpsc::Sender<crate::error::AryaResult<()>>,
    },
    Stop {
        reply: mpsc::Sender<crate::error::AryaResult<AudioClip>>,
    },
    /// Non-destructive copy of the audio so far, for live transcription.
    Snapshot {
        reply: mpsc::Sender<crate::error::AryaResult<AudioClip>>,
    },
    Abort,
}

/// What the worker thread publishes about the current capture, readable from
/// any thread. Reset on every Start so one dictation's loss never leaks into
/// the next.
#[derive(Clone, Default)]
struct CaptureStatus {
    limited: Arc<AtomicBool>,
    sample_loss: Arc<AtomicU64>,
    device_lost: Arc<AtomicBool>,
    first_audio: Arc<Mutex<Option<std::time::Instant>>>,
}

impl CaptureStatus {
    fn reset(&self) {
        self.limited.store(false, Ordering::SeqCst);
        self.sample_loss.store(0, Ordering::SeqCst);
        self.device_lost.store(false, Ordering::SeqCst);
        *self.first_audio.lock().expect("first audio lock") = None;
    }

    /// One poll of a live capture: enforce the end rule, then publish.
    fn poll<S>(&self, handle: &mut CaptureHandle<S>) {
        if handle.stop_at_limit() {
            self.limited.store(true, Ordering::SeqCst);
        }
        self.publish_health(&handle.health());
    }

    fn publish_health(&self, health: &CaptureHealth) {
        self.sample_loss
            .store(health.sample_loss_count(), Ordering::SeqCst);
        self.device_lost
            .store(health.device_lost(), Ordering::SeqCst);
        *self.first_audio.lock().expect("first audio lock") = health.first_audio_at();
    }
}

/// Cloneable handle to the capture worker thread.
#[derive(Clone)]
pub struct CaptureWorker {
    sender: mpsc::Sender<Command>,
    /// Shared live level (0..1) for HUD meters.
    level: Arc<Mutex<f32>>,
    status: CaptureStatus,
}

impl CaptureWorker {
    pub fn spawn() -> Self {
        let (sender, receiver) = mpsc::channel::<Command>();
        let level = Arc::new(Mutex::new(0.0f32));
        let level_out = Arc::clone(&level);
        let status = CaptureStatus::default();
        let status_out = status.clone();
        std::thread::Builder::new()
            .name("arya-capture".into())
            .spawn(move || {
                let mut active: Option<CaptureHandle> = None;
                loop {
                    // Poll with a timeout so the live level updates while
                    // recording even without commands arriving. While active
                    // this also drains queued audio blocks so the realtime
                    // callback pool cannot fill between snapshot/stop calls.
                    let poll_ms = if active.is_some() { 20 } else { 50 };
                    match receiver.recv_timeout(std::time::Duration::from_millis(poll_ms)) {
                        Ok(Command::Start { device, reply }) => {
                            if active.is_some() {
                                let _ = reply.send(Err("already recording".into()));
                                continue;
                            }
                            status_out.reset();
                            match start_capture(device.as_deref()) {
                                Ok(handle) => {
                                    active = Some(handle);
                                    let _ = reply.send(Ok(()));
                                }
                                Err(e) => {
                                    let _ =
                                        reply.send(Err(crate::error::AryaError::from_display(e)));
                                }
                            }
                        }
                        Ok(Command::Stop { reply }) => match active.take() {
                            Some(handle) => {
                                let health = handle.health();
                                let result =
                                    handle.stop().map_err(crate::error::AryaError::from_display);
                                status_out.publish_health(&health);
                                let _ = reply.send(result);
                            }
                            None => {
                                let _ = reply.send(Err("not recording".into()));
                            }
                        },
                        Ok(Command::Snapshot { reply }) => {
                            let result = match &active {
                                Some(handle) => handle
                                    .snapshot()
                                    .map_err(crate::error::AryaError::from_display),
                                None => Err("not recording".into()),
                            };
                            let _ = reply.send(result);
                        }
                        Ok(Command::Abort) => {
                            active = None;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    if let Some(handle) = &mut active {
                        status_out.poll(handle);
                        *level_out.lock().expect("level lock") = handle.level();
                    } else {
                        *level_out.lock().expect("level lock") = 0.0;
                    }
                }
            })
            .expect("spawn capture worker");
        Self {
            sender,
            level,
            status,
        }
    }

    pub fn start(&self, device: Option<String>) -> crate::error::AryaResult<()> {
        let (reply, rx) = mpsc::channel();
        self.sender
            .send(Command::Start { device, reply })
            .map_err(|_| "capture worker gone".to_string())?;
        rx.recv().map_err(|_| "capture worker gone".to_string())?
    }

    pub fn stop(&self) -> crate::error::AryaResult<AudioClip> {
        let (reply, rx) = mpsc::channel();
        self.sender
            .send(Command::Stop { reply })
            .map_err(|_| "capture worker gone".to_string())?;
        rx.recv().map_err(|_| "capture worker gone".to_string())?
    }

    /// Non-destructive copy of the audio captured so far (live transcription).
    pub fn snapshot(&self) -> crate::error::AryaResult<AudioClip> {
        let (reply, rx) = mpsc::channel();
        self.sender
            .send(Command::Snapshot { reply })
            .map_err(|_| "capture worker gone".to_string())?;
        rx.recv().map_err(|_| "capture worker gone".to_string())?
    }

    pub fn abort(&self) {
        let _ = self.sender.send(Command::Abort);
    }

    /// Whether capture reached its explicit duration/memory limit.
    pub fn limit_reached(&self) -> bool {
        self.status.limited.load(Ordering::SeqCst)
    }

    /// Dropped callback blocks plus transient stream errors in the current
    /// capture. Recorded for diagnosis; it never ends or blocks a dictation.
    pub fn sample_loss_count(&self) -> u64 {
        self.status.sample_loss.load(Ordering::SeqCst)
    }

    /// Whether the input device was lost; capture has ended, and the audio
    /// captured until then is still returned by `stop()`.
    pub fn device_lost(&self) -> bool {
        self.status.device_lost.load(Ordering::SeqCst)
    }

    /// When the current capture's device first delivered audio, if it has.
    pub fn first_audio_at(&self) -> Option<std::time::Instant> {
        *self.status.first_audio.lock().expect("first audio lock")
    }

    pub fn level(&self) -> f32 {
        *self.level.lock().expect("level lock")
    }
}

impl std::fmt::Debug for CaptureWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureWorker").finish_non_exhaustive()
    }
}

/// Convenience conversion so callers can surface capture failures uniformly.
impl From<CaptureError> for String {
    fn from(e: CaptureError) -> Self {
        e.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::test_capture_handle;

    #[test]
    fn status_publishes_when_audio_first_arrived_and_forgets_it_on_start() {
        let status = CaptureStatus::default();
        let (sender, mut handle) = test_capture_handle(4);
        status.poll(&mut handle);
        assert_eq!(*status.first_audio.lock().unwrap(), None);
        sender.send_f32(&[0.25]);
        status.poll(&mut handle);
        assert_eq!(
            *status.first_audio.lock().unwrap(),
            handle.health().first_audio_at()
        );
        assert!(status.first_audio.lock().unwrap().is_some());
        status.reset();
        assert_eq!(*status.first_audio.lock().unwrap(), None);
    }

    #[test]
    fn status_counts_sample_loss_without_ending_and_resets_on_start() {
        let status = CaptureStatus::default();
        let (sender, mut handle) = test_capture_handle(1);
        sender.send_f32(&[0.25]);
        sender.send_f32(&[0.5]); // pool exhausted: dropped
        handle.health().record_stream_error(cpal::ErrorKind::Xrun);
        status.poll(&mut handle);
        assert_eq!(status.sample_loss.load(Ordering::SeqCst), 2);
        assert!(!status.device_lost.load(Ordering::SeqCst));
        assert!(!status.limited.load(Ordering::SeqCst));

        status.reset();
        assert_eq!(status.sample_loss.load(Ordering::SeqCst), 0);
        // A fresh capture starts from zero and keeps counting.
        let (sender, mut handle) = test_capture_handle(1);
        sender.send_f32(&[0.25]);
        status.poll(&mut handle);
        assert_eq!(status.sample_loss.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn status_publishes_device_loss_and_resets_on_start() {
        let status = CaptureStatus::default();
        let (_sender, mut handle) = test_capture_handle(4);
        handle
            .health()
            .record_stream_error(cpal::ErrorKind::DeviceNotAvailable);
        status.poll(&mut handle);
        assert!(status.device_lost.load(Ordering::SeqCst));
        assert!(!status.limited.load(Ordering::SeqCst));

        status.reset();
        assert!(!status.device_lost.load(Ordering::SeqCst));
    }

    #[test]
    fn worker_accessors_read_the_published_status() {
        let (sender, _receiver) = mpsc::channel();
        let worker = CaptureWorker {
            sender,
            level: Arc::new(Mutex::new(0.0)),
            status: CaptureStatus::default(),
        };
        worker.status.sample_loss.store(3, Ordering::SeqCst);
        worker.status.device_lost.store(true, Ordering::SeqCst);
        assert_eq!(worker.sample_loss_count(), 3);
        assert!(worker.device_lost());
        worker.status.reset();
        assert_eq!(worker.sample_loss_count(), 0);
        assert!(!worker.device_lost());
    }
}

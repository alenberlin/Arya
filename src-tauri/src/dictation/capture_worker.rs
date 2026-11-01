//! Owns cpal capture on a dedicated thread.
//!
//! cpal streams are not Send on macOS, so a worker thread owns the
//! `CaptureHandle` and the rest of the app talks to it over channels.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::audio::{start_capture, CaptureError};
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

/// Cloneable handle to the capture worker thread.
#[derive(Clone)]
pub struct CaptureWorker {
    sender: mpsc::Sender<Command>,
    /// Shared live level (0..1) for HUD meters.
    level: Arc<Mutex<f32>>,
    limited: Arc<AtomicBool>,
    capture_gap: Arc<AtomicBool>,
}

impl CaptureWorker {
    pub fn spawn() -> Self {
        let (sender, receiver) = mpsc::channel::<Command>();
        let level = Arc::new(Mutex::new(0.0f32));
        let level_out = Arc::clone(&level);
        let limited = Arc::new(AtomicBool::new(false));
        let limited_out = limited.clone();
        let capture_gap = Arc::new(AtomicBool::new(false));
        let gap_out = capture_gap.clone();
        std::thread::Builder::new()
            .name("arya-capture".into())
            .spawn(move || {
                let mut active: Option<crate::audio::CaptureHandle> = None;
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
                            limited_out.store(false, Ordering::SeqCst);
                            gap_out.store(false, Ordering::SeqCst);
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
                                let gap = handle.capture_gap_flag();
                                let result =
                                    handle.stop().map_err(crate::error::AryaError::from_display);
                                gap_out.store(gap.load(Ordering::Relaxed), Ordering::SeqCst);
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
                        if handle.stop_at_limit() {
                            limited_out.store(true, Ordering::SeqCst);
                        }
                        gap_out.store(handle.has_capture_gap(), Ordering::SeqCst);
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
            limited,
            capture_gap,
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
        self.limited.load(Ordering::SeqCst)
    }

    /// Whether the current capture contains a gap or device failure.
    pub fn has_capture_gap(&self) -> bool {
        self.capture_gap.load(Ordering::SeqCst)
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

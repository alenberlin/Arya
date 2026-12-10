//! Resource-contained document parsing. The child never starts the app or opens
//! its database. A crashed, stalled or oversized parser becomes a document error.
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const FLAG: &str = "--arya-extract-document";
const MAX_REPLY: usize = 16 * 1024 * 1024;
const MAX_RSS_KIB: u64 = 512 * 1024;
const DEADLINE: Duration = Duration::from_secs(120);

/// Handle the private parser command before Tauri initializes. Returns false
/// for ordinary startup; malformed worker requests exit without starting a UI.
pub fn run_if_requested() -> bool {
    let args: Vec<_> = std::env::args_os().collect();
    if args.get(1).and_then(|a| a.to_str()) != Some(FLAG) {
        return false;
    }
    #[cfg(unix)]
    unsafe {
        // A CPU budget also applies if the parent is unexpectedly terminated.
        let limit = libc::rlimit {
            rlim_cur: 60,
            rlim_max: 60,
        };
        libc::setrlimit(libc::RLIMIT_CPU, &limit);
    }
    let result = (|| -> crate::error::AryaResult<super::extract::Extracted> {
        if args.len() != 5 {
            return Err("invalid document worker request".into());
        }
        let ext = args[2].to_str().ok_or("invalid extension")?;
        let bytes = crate::filestage::read_bounded(Path::new(&args[3]))?;
        let extracted = super::ingest::extract_with_ocr(ext, &bytes, Path::new(&args[4]))?;
        super::extract::validate_extracted(&extracted)?;
        Ok(extracted)
    })();
    let reply = match result {
        Ok(doc) => serde_json::json!({"document": doc}),
        Err(error) => serde_json::json!({"error": error.to_string()}),
    };
    let _ = serde_json::to_writer(std::io::stdout().lock(), &reply);
    let _ = std::io::stdout().flush();
    true
}

/// Extract in an isolated child with a wall deadline, RSS ceiling and bounded
/// output. The cancellation predicate is checked while the child is running.
pub fn extract_isolated(
    ext: &str,
    path: &Path,
    app_data: &Path,
    cancelled: impl FnMut() -> bool,
) -> crate::error::AryaResult<super::extract::Extracted> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(FLAG).arg(ext).arg(path).arg(app_data);
    let bytes = run_child(command, cancelled, DEADLINE)?;
    decode_reply(&bytes)
}

fn decode_reply(bytes: &[u8]) -> crate::error::AryaResult<super::extract::Extracted> {
    #[derive(serde::Deserialize)]
    struct Reply {
        document: Option<Document>,
        error: Option<String>,
    }
    #[derive(serde::Deserialize)]
    struct Document {
        pages: Vec<super::extract::Page>,
        #[serde(default)]
        blocks: Vec<super::extract::Block>,
        extractor: String,
        page_count: i64,
    }
    let reply: Reply = serde_json::from_slice(bytes)?;
    let doc = reply.document.ok_or_else(|| {
        crate::error::AryaError::message(
            reply
                .error
                .unwrap_or_else(|| "document worker returned no result".into()),
        )
    })?;
    let extractor = match doc.extractor.as_str() {
        "text" => "text",
        "ocr" => "ocr",
        _ => return Err("invalid document extractor".into()),
    };
    let extracted = super::extract::Extracted {
        pages: doc.pages,
        blocks: doc.blocks,
        extractor,
        page_count: doc.page_count,
    };
    super::extract::validate_extracted(&extracted)?;
    Ok(extracted)
}

fn run_child(
    mut command: Command,
    mut cancelled: impl FnMut() -> bool,
    deadline: Duration,
) -> crate::error::AryaResult<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or("document worker has no output pipe")?;
    let reader = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        stdout.take(MAX_REPLY as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes)
    });
    let start = Instant::now();
    let status = loop {
        let reason = if cancelled() {
            Some("document extraction cancelled; original file retained")
        } else if start.elapsed() >= deadline {
            Some("document extraction exceeded its time limit; original file retained")
        } else if rss_kib(child.id()).is_some_and(|rss| rss > MAX_RSS_KIB) {
            Some("document extraction exceeded its 512 MiB memory limit; original file retained")
        } else {
            None
        };
        if let Some(reason) = reason {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return Err(reason.into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return Err(error.into());
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| "document worker output reader failed")??;
    if bytes.len() > MAX_REPLY {
        return Err("document worker output exceeds the 16 MiB limit".into());
    }
    if !status.success() {
        return Err("document parser stopped unexpectedly; original file retained".into());
    }
    Ok(bytes)
}

fn rss_kib(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        // proc_pid_rusage avoids spawning `ps` for every budget poll.
        let mut usage = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
        let rc = unsafe {
            libc::proc_pid_rusage(pid as i32, libc::RUSAGE_INFO_V2, usage.as_mut_ptr().cast())
        };
        if rc == 0 {
            return Some(unsafe { usage.assume_init() }.ri_resident_size / 1024);
        }
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
        return status
            .lines()
            .find(|s| s.starts_with("VmRSS:"))?
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok();
    }
    let _ = pid;
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parser_timeout_and_cancellation_kill_and_reap_the_child() {
        for cancel in [true, false] {
            let mut command = Command::new("/bin/sleep");
            command.arg("10");
            let start = Instant::now();
            assert!(run_child(command, || cancel, Duration::from_millis(80)).is_err());
            assert!(start.elapsed() < Duration::from_secs(2));
        }
    }
    #[test]
    fn malformed_worker_response_is_an_error() {
        assert!(decode_reply(b"invalid JSON").is_err());
        assert!(decode_reply(br#"{"error":"document exceeds page limit"}"#)
            .unwrap_err()
            .to_string()
            .contains("page limit"));
    }
}

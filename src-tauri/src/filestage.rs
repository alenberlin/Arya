//! Staging user-supplied files into the app workspace.
//!
//! Files reach Arya two ways. Picked through the OS dialog we get a path and
//! copy it; dropped onto the window we get *contents*, because the main window
//! runs with `dragDropEnabled: false` (see `tauri.conf.json`) so that in-page
//! HTML5 dragging keeps working — which means wry never sees the drag and the
//! frontend only has a `File`, never a path. Both routes land under a
//! uuid-prefixed name in the workspace, and both go through the same sanitizer:
//! a dropped name is untrusted input and must not escape its directory.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// Maximum accepted raw attachment/document size (64 MiB).
pub const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Resolve a canonical UUID-owned directory without following entity symlinks.
pub fn entity_dir(root: &Path, id: &str) -> crate::error::AryaResult<PathBuf> {
    let parsed = uuid::Uuid::parse_str(id).map_err(|_| "invalid entity ID")?;
    if parsed.to_string() != id {
        return Err("entity ID must be a canonical UUID".into());
    }
    for path in [root.to_path_buf(), root.join(id)] {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err("entity path must be a real directory".into())
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(crate::error::AryaError::from_display(e)),
        }
    }
    Ok(root.join(id))
}

/// Reject an oversized IPC body before making additional copies.
pub fn validate_size(size: u64) -> crate::error::AryaResult<()> {
    if size > MAX_FILE_BYTES {
        Err("file exceeds the 64 MiB limit".into())
    } else {
        Ok(())
    }
}

/// Read with a hard cap even if a file grows after metadata was checked.
pub fn read_bounded(path: &Path) -> crate::error::AryaResult<Vec<u8>> {
    if !std::fs::metadata(path)?.is_file() {
        return Err("source must be a regular file".into());
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // If the source is replaced with a FIFO after metadata validation, open
        // must still return promptly; validate the actual opened object below.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(crate::error::AryaError::from_display)?;
    if !file.metadata()?.is_file() {
        return Err("source must be a regular file".into());
    }
    validate_size(
        file.metadata()
            .map_err(crate::error::AryaError::from_display)?
            .len(),
    )?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(crate::error::AryaError::from_display)?;
    validate_size(bytes.len() as u64)?;
    Ok(bytes)
}

use percent_encoding::percent_decode_str;
use tauri::ipc::Request;

/// Where a staged file's contents come from.
pub enum FileSource {
    /// Copy from a path the user picked in the OS dialog.
    Path(PathBuf),
    /// Write bytes that arrived over IPC from a window drop.
    Bytes(Vec<u8>),
}

/// Reduce an untrusted name to a bare file name safe to join onto a directory.
/// A dropped file reports whatever name its producer chose, so a value like
/// `../../.ssh/id_rsa` must not be able to walk out of the workspace.
pub fn safe_file_name(raw: &str) -> String {
    // `file_name` already discards every leading path segment as well as the
    // `.` and `..` components; the filter covers separators it leaves alone on
    // this platform.
    let base = Path::new(raw)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "document".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Read a percent-encoded metadata header off a raw-body IPC request. Header
/// values must be ASCII, so the frontend encodes filenames before sending them.
pub fn header(request: &Request<'_>, key: &str) -> crate::error::AryaResult<String> {
    let raw = request
        .headers()
        .get(key)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| format!("missing {key} header"))?;
    Ok(percent_decode_str(raw).decode_utf8_lossy().into_owned())
}

/// Stage `source` into `<dir>/<id>-<name>`, creating `dir` if needed. Returns
/// the stored path and its size on disk. The uuid prefix keeps the workspace
/// name unique even when two files share an original filename.
///
/// # Errors
/// Returns the underlying message if the directory cannot be created or the
/// file cannot be copied or written.
pub async fn stage(
    dir: PathBuf,
    id: &str,
    name: &str,
    source: FileSource,
) -> crate::error::AryaResult<(String, i64)> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err("invalid staging ID".into());
    }
    let name = safe_file_name(name);
    let dest = dir.join(format!("{id}-{name}"));
    let stored_path = dest.to_string_lossy().to_string();
    // A staged file can be hundreds of megabytes; never on the async threads.
    let size = tauri::async_runtime::spawn_blocking(move || -> crate::error::AryaResult<i64> {
        let bytes = match source {
            FileSource::Path(src) => read_bounded(&src)?,
            FileSource::Bytes(bytes) => {
                validate_size(bytes.len() as u64)?;
                bytes
            }
        };
        if std::fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("staging directory cannot be a symlink".into());
        }
        std::fs::create_dir_all(&dir).map_err(crate::error::AryaError::from_display)?;
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(crate::error::AryaError::from_display)?;
        if let Err(error) = out.write_all(&bytes).and_then(|_| out.sync_all()) {
            let _ = std::fs::remove_file(&dest);
            return Err(crate::error::AryaError::from_display(error));
        }
        Ok(bytes.len() as i64)
    })
    .await
    .map_err(crate::error::AryaError::from_display)??;
    Ok((stored_path, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn review_fifo_source_is_rejected_without_waiting_for_a_writer() {
        let root = std::env::temp_dir().join(format!("arya-fifo-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let path = root.join("input.fifo");
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let (send, recv) = std::sync::mpsc::channel();
        let input = path.clone();
        let worker = std::thread::spawn(move || {
            send.send(read_bounded(&input)).unwrap();
        });
        let prompt = recv.recv_timeout(std::time::Duration::from_millis(250));
        if prompt.is_err() {
            // Unblock the pre-fix reader so a failing regression leaves no stuck thread.
            drop(std::fs::OpenOptions::new().write(true).open(&path).unwrap());
        }
        worker.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
        assert!(
            prompt.is_ok_and(|result| result.is_err()),
            "special files must be rejected promptly"
        );
    }

    #[test]
    fn safe_file_name_strips_traversal() {
        assert_eq!(safe_file_name("report.pdf"), "report.pdf");
        assert_eq!(safe_file_name("../../.ssh/id_rsa"), "id_rsa");
        assert_eq!(safe_file_name("/etc/passwd"), "passwd");
        assert_eq!(safe_file_name("a\\b.txt"), "ab.txt");
        // Names that carry no usable component fall back rather than erroring.
        assert_eq!(safe_file_name(".."), "document");
        assert_eq!(safe_file_name("/"), "document");
        assert_eq!(safe_file_name("   "), "document");
        // Non-ASCII names survive intact — they arrive percent-decoded.
        assert_eq!(safe_file_name("Résumé.pdf"), "Résumé.pdf");
    }

    #[tokio::test]
    async fn oversized_sparse_file_is_rejected_before_staging() {
        let tmp = std::env::temp_dir().join(format!("arya-stage-limit-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&tmp).unwrap();
        let source = tmp.join("huge.txt");
        std::fs::File::create(&source)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let dest = tmp.join("staged");
        assert!(
            stage(dest.clone(), "id", "huge.txt", FileSource::Path(source))
                .await
                .is_err()
        );
        assert!(!dest.exists());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn entity_path_rejects_traversal_absolute_and_encoded_ids() {
        let root = std::env::temp_dir().join(format!("arya-entity-path-{}", uuid::Uuid::new_v4()));
        for id in ["", "..", "../other", "/absolute", "%2e%2e", "unknown"] {
            assert!(entity_dir(&root, id).is_err());
        }
        let id = uuid::Uuid::new_v4().to_string();
        assert_eq!(entity_dir(&root, &id).unwrap(), root.join(id));
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn stage_writes_bytes_and_copies_paths() {
        let tmp = std::env::temp_dir().join(format!("arya-stage-{}", uuid::Uuid::new_v4()));
        let (path, size) = stage(
            tmp.clone(),
            "id1",
            "dropped.txt",
            FileSource::Bytes(b"hello".to_vec()),
        )
        .await
        .unwrap();
        assert!(path.ends_with("id1-dropped.txt"));
        assert_eq!(size, 5);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");

        let src = tmp.join("origin.txt");
        std::fs::write(&src, b"copied").unwrap();
        let (path, size) = stage(tmp.clone(), "id2", "picked.txt", FileSource::Path(src))
            .await
            .unwrap();
        assert_eq!(size, 6);
        assert_eq!(std::fs::read(&path).unwrap(), b"copied");

        std::fs::remove_dir_all(&tmp).ok();
    }
}

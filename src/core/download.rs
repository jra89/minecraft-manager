//! Large, verified, resumable downloads.
//!
//! [`download_verified`] streams a file to `<dest>.part`, continues an
//! interrupted earlier attempt with an HTTP `Range` request, and only moves
//! the file to `dest` once its size and SHA-256 match what was expected. A
//! cancelled or failed download keeps its `.part` file so the next attempt
//! picks up where it stopped; a part that turns out to be wrong is deleted.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::disk_space;

/// What a download must turn out to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Expected<'a> {
    /// Lowercase hex SHA-256 of the whole file.
    pub sha256: &'a str,
    /// Size in bytes.
    pub size: u64,
}

/// Why a download failed.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("request to {url} failed: {source}")]
    Http {
        url: String,
        #[source]
        source: reqwest::Error,
    },
    #[error("{url} returned HTTP {status}")]
    Status { url: String, status: u16 },
    #[error("I/O error on {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the download of {url} has the wrong size: expected {expected} bytes, got {actual}")]
    Size {
        url: String,
        expected: u64,
        actual: u64,
    },
    #[error("checksum mismatch for {url}: expected {expected}, got {actual}")]
    Checksum {
        url: String,
        expected: String,
        actual: String,
    },
    #[error("the download was cancelled")]
    Cancelled,
}

fn io_at(path: &Path) -> impl Fn(std::io::Error) -> DownloadError + '_ {
    move |source| DownloadError::Io {
        path: path.to_path_buf(),
        source,
    }
}

/// `<dest>.part`, where the bytes collect until they are verified.
pub fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

/// Download `url` to `dest`, verified against `expected`.
///
/// `progress` gets `(bytes so far, total)` as chunks arrive. Setting
/// `cancel` stops the download between chunks with
/// [`DownloadError::Cancelled`].
pub async fn download_verified(
    http: &reqwest::Client,
    url: &str,
    dest: &Path,
    expected: Expected<'_>,
    progress: &(dyn Fn(u64, u64) + Send + Sync),
    cancel: &AtomicBool,
) -> Result<(), DownloadError> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(io_at(parent))?;
    }
    let part = part_path(dest);
    let mut hasher = Sha256::new();
    let mut have = hash_existing(&part, expected.size, &mut hasher).await?;
    disk_space::ensure_file(dest, Some(expected.size - have)).map_err(io_at(dest))?;

    if have < expected.size {
        let mut request = http.get(url);
        if have > 0 {
            request = request.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }
        let http_error = |source| DownloadError::Http {
            url: url.to_string(),
            source,
        };
        let response = request.send().await.map_err(http_error)?;
        let status = response.status();
        if have > 0 && status != reqwest::StatusCode::PARTIAL_CONTENT {
            // The server ignored the range: start over.
            have = 0;
            hasher = Sha256::new();
        }
        if !status.is_success() {
            return Err(DownloadError::Status {
                url: url.to_string(),
                status: status.as_u16(),
            });
        }
        let mut file = open_part(&part, have > 0).await?;
        let mut stream = response.bytes_stream();
        progress(have, expected.size);
        while let Some(chunk) = stream.try_next().await.map_err(http_error)? {
            if cancel.load(Ordering::Relaxed) {
                file.flush().await.map_err(io_at(&part))?;
                return Err(DownloadError::Cancelled);
            }
            have += chunk.len() as u64;
            if have > expected.size {
                drop(file);
                remove_part(&part).await;
                return Err(DownloadError::Size {
                    url: url.to_string(),
                    expected: expected.size,
                    actual: have,
                });
            }
            hasher.update(&chunk);
            file.write_all(&chunk).await.map_err(io_at(&part))?;
            progress(have, expected.size);
        }
        file.sync_all().await.map_err(io_at(&part))?;
    }
    finish(url, &part, dest, expected, have, hasher).await
}

/// Hash what an earlier attempt left in `part` (deleting it when it is
/// already longer than the whole file). Returns its length.
async fn hash_existing(part: &Path, size: u64, hasher: &mut Sha256) -> Result<u64, DownloadError> {
    let mut file = match tokio::fs::File::open(part).await {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(io_at(part)(err)),
    };
    let len = file.metadata().await.map_err(io_at(part))?.len();
    if len > size {
        drop(file);
        remove_part(part).await;
        return Ok(0);
    }
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).await.map_err(io_at(part))?;
        if n == 0 {
            return Ok(len);
        }
        hasher.update(&buf[..n]);
    }
}

async fn open_part(part: &Path, append: bool) -> Result<tokio::fs::File, DownloadError> {
    let mut options = tokio::fs::OpenOptions::new();
    options.create(true);
    if append {
        options.append(true);
    } else {
        options.write(true).truncate(true);
    }
    options.open(part).await.map_err(io_at(part))
}

/// Check the finished part and move it into place.
async fn finish(
    url: &str,
    part: &Path,
    dest: &Path,
    expected: Expected<'_>,
    have: u64,
    hasher: Sha256,
) -> Result<(), DownloadError> {
    if have != expected.size {
        // A short body: keep the part, the next attempt resumes it.
        return Err(DownloadError::Size {
            url: url.to_string(),
            expected: expected.size,
            actual: have,
        });
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected.sha256) {
        remove_part(part).await;
        return Err(DownloadError::Checksum {
            url: url.to_string(),
            expected: expected.sha256.to_string(),
            actual,
        });
    }
    tokio::fs::rename(part, dest).await.map_err(io_at(dest))
}

async fn remove_part(part: &Path) {
    if let Err(err) = tokio::fs::remove_file(part).await {
        tracing::warn!(path = %part.display(), error = %err, "could not remove a bad download");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    fn temp_dir(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-download-{tag}-{}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sha(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// Serves `body` to every request, honoring `Range: bytes=N-` when
    /// `ranges` is set. Records each request's Range header.
    fn serve(body: Vec<u8>, ranges: bool) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let range = head
                    .lines()
                    .find_map(|l| l.strip_prefix("range: ").or(l.strip_prefix("Range: ")))
                    .map(str::to_string);
                log.lock().unwrap().push(range.clone());
                let start = range
                    .as_deref()
                    .filter(|_| ranges)
                    .and_then(|r| r.strip_prefix("bytes="))
                    .and_then(|r| r.trim_end_matches('-').parse::<usize>().ok());
                let (status, slice) = match start {
                    Some(s) => ("206 Partial Content", &body[s..]),
                    None => ("200 OK", &body[..]),
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(slice);
            }
        });
        (url, seen)
    }

    fn run(
        url: &str,
        dest: &Path,
        expected: Expected<'_>,
        cancel: &AtomicBool,
    ) -> Result<(), DownloadError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(download_verified(
            &reqwest::Client::new(),
            url,
            dest,
            expected,
            &|_, _| {},
            cancel,
        ))
    }

    #[test]
    fn a_complete_download_is_verified_and_moved_into_place() {
        let dir = temp_dir("ok");
        let body = b"model weights".to_vec();
        let (url, _) = serve(body.clone(), true);
        let dest = dir.join("m.gguf");
        let hash = sha(&body);
        let expected = Expected {
            sha256: &hash,
            size: body.len() as u64,
        };
        run(&url, &dest, expected, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert!(!part_path(&dest).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_interrupted_download_resumes_with_a_range_request() {
        let dir = temp_dir("resume");
        let body = b"0123456789abcdef".to_vec();
        let (url, seen) = serve(body.clone(), true);
        let dest = dir.join("m.gguf");
        std::fs::write(part_path(&dest), &body[..6]).unwrap();
        let hash = sha(&body);
        let expected = Expected {
            sha256: &hash,
            size: body.len() as u64,
        };
        run(&url, &dest, expected, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            [Some("bytes=6-".to_string())]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_server_ignoring_the_range_starts_over() {
        let dir = temp_dir("norange");
        let body = b"0123456789abcdef".to_vec();
        let (url, _) = serve(body.clone(), false);
        let dest = dir.join("m.gguf");
        std::fs::write(part_path(&dest), b"012345").unwrap();
        let hash = sha(&body);
        let expected = Expected {
            sha256: &hash,
            size: body.len() as u64,
        };
        run(&url, &dest, expected, &AtomicBool::new(false)).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_wrong_checksum_deletes_the_part_and_keeps_dest_absent() {
        let dir = temp_dir("badsum");
        let body = b"tampered".to_vec();
        let (url, _) = serve(body.clone(), true);
        let dest = dir.join("m.gguf");
        let wrong = sha(b"original");
        let expected = Expected {
            sha256: &wrong,
            size: body.len() as u64,
        };
        let err = run(&url, &dest, expected, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(err, DownloadError::Checksum { .. }), "{err}");
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_body_longer_than_expected_is_refused() {
        let dir = temp_dir("long");
        let body = b"far too long".to_vec();
        let (url, _) = serve(body.clone(), true);
        let dest = dir.join("m.gguf");
        let hash = sha(&body);
        let expected = Expected {
            sha256: &hash,
            size: 4,
        };
        let err = run(&url, &dest, expected, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(err, DownloadError::Size { .. }), "{err}");
        assert!(!dest.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancelling_keeps_the_part_for_later() {
        let dir = temp_dir("cancel");
        let body = vec![7u8; 64];
        let (url, _) = serve(body.clone(), true);
        let dest = dir.join("m.gguf");
        let hash = sha(&body);
        let expected = Expected {
            sha256: &hash,
            size: body.len() as u64,
        };
        let err = run(&url, &dest, expected, &AtomicBool::new(true)).unwrap_err();
        assert!(matches!(err, DownloadError::Cancelled), "{err}");
        assert!(!dest.exists());
        assert!(part_path(&dest).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_http_error_is_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/missing", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });
        let dir = temp_dir("404");
        let expected = Expected {
            sha256: "00",
            size: 1,
        };
        let err = run(&url, &dir.join("x"), expected, &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(err, DownloadError::Status { status: 404, .. }),
            "{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

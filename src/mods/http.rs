//! Shared HTTP plumbing for the mod database clients: a JSON GET that
//! retries **transient** failures.
//!
//! Mod database APIs sit behind CDNs (Modrinth behind Cloudflare) that
//! now and then answer with a gateway error — HTTP 502/503/504 or one of
//! Cloudflare's 52x codes ("522: origin connection timed out") — or drop
//! the connection. Those are momentary: the same request a moment later
//! normally succeeds. [`get_with_retry`] therefore retries them a couple
//! of times with a short back-off before reporting the failure, so one
//! hiccup no longer turns a search into "no results".
//!
//! Permanent failures (4xx such as 400/401/403/404, malformed responses)
//! are returned immediately.

use std::time::Duration;

/// Total attempts per request (1 initial + retries).
pub const MAX_ATTEMPTS: u32 = 3;

/// Longest wait honored from a `Retry-After` header.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

/// The raw outcome of a successful round trip: status code and body.
pub struct RawResponse {
    pub status: reqwest::StatusCode,
    pub body: String,
}

/// Whether an HTTP status is worth retrying: request timeout, rate
/// limiting, and server/gateway errors (including Cloudflare's 520–524).
pub fn is_transient_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 520..=524)
}

/// Whether a transport error is worth retrying (connection problems and
/// timeouts — not e.g. an invalid URL).
pub fn is_transient_error(err: &reqwest::Error) -> bool {
    err.is_timeout() || err.is_connect() || err.is_request() || err.is_body()
}

/// Back-off before retry number `retry` (1-based).
fn backoff(retry: u32) -> Duration {
    if cfg!(test) {
        return Duration::from_millis(5);
    }
    match retry {
        1 => Duration::from_millis(400),
        _ => Duration::from_millis(1200),
    }
}

/// `Retry-After: <seconds>` (capped), when present and numeric.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs: u64 = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(secs).min(MAX_RETRY_AFTER))
}

/// GET `url` (with extra `headers`), retrying transient failures up to
/// [`MAX_ATTEMPTS`] times. Returns the final response — which may still
/// carry a non-success status the caller must check — or the last
/// transport error.
pub async fn get_with_retry(
    http: &reqwest::Client,
    url: &str,
    headers: &[(&str, &str)],
) -> Result<RawResponse, reqwest::Error> {
    let mut attempt = 1;
    loop {
        let mut request = http.get(url);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let outcome = match request.send().await {
            Ok(response) => {
                let status = response.status();
                let wait = retry_after(response.headers());
                match response.text().await {
                    Ok(body) => Ok((RawResponse { status, body }, wait)),
                    Err(err) => Err(err),
                }
            }
            Err(err) => Err(err),
        };
        let retry_in = match &outcome {
            Ok((raw, wait)) if is_transient_status(raw.status.as_u16()) => {
                tracing::warn!(
                    url,
                    status = raw.status.as_u16(),
                    attempt,
                    "transient HTTP status"
                );
                Some(wait.unwrap_or_else(|| backoff(attempt)))
            }
            Err(err) if is_transient_error(err) => {
                tracing::warn!(url, error = %err, attempt, "transient HTTP error");
                Some(backoff(attempt))
            }
            _ => None,
        };
        match retry_in {
            Some(wait) if attempt < MAX_ATTEMPTS => {
                tokio::time::sleep(if cfg!(test) { backoff(attempt) } else { wait }).await;
                attempt += 1;
            }
            _ => return outcome.map(|(raw, _)| raw),
        }
    }
}

#[cfg(test)]
pub(crate) mod test_server {
    //! A tiny scripted HTTP server for offline client tests.

    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// One canned response.
    #[derive(Clone)]
    pub struct Reply {
        pub status: u16,
        pub body: String,
    }

    impl Reply {
        pub fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
            }
        }
    }

    /// The request line and headers.
    fn read_request(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        String::from_utf8_lossy(&buf).to_string()
    }

    /// Serve `docs` by path (404 for others). Returns the base URL and the
    /// number of requests so far.
    pub fn serve_paths(docs: HashMap<String, Vec<u8>>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                counter.fetch_add(1, Ordering::SeqCst);
                let request = read_request(&mut stream);
                let path = request.split_whitespace().nth(1).unwrap_or_default();
                let (status, body) = match docs.get(path) {
                    Some(body) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", [].as_slice()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        (base, requests)
    }

    /// Serve `replies` in order (the last one repeats), recording each
    /// request line ("GET /path?query HTTP/1.1") and its headers.
    /// Returns the base URL and the request log.
    pub fn serve(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let log2 = Arc::clone(&log);
        std::thread::spawn(move || {
            for (i, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { break };
                log2.lock().unwrap().push(read_request(&mut stream));
                let reply = replies[i.min(replies.len() - 1)].clone();
                let response = format!(
                    "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    reply.status,
                    reply.body.len(),
                    reply.body
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (base, log)
    }
}

#[cfg(test)]
mod tests {
    use super::test_server::{serve, Reply};
    use super::*;

    #[test]
    fn transient_statuses() {
        for s in [408, 429, 500, 502, 503, 504, 520, 522, 524] {
            assert!(is_transient_status(s), "{s}");
        }
        for s in [200, 400, 401, 403, 404, 410, 501, 525] {
            assert!(!is_transient_status(s), "{s}");
        }
    }

    #[tokio::test]
    async fn retries_a_cloudflare_522_then_succeeds() {
        let (base, log) = serve(vec![
            Reply::new(522, "error code: 522"),
            Reply::new(200, "{}"),
        ]);
        let raw = get_with_retry(&reqwest::Client::new(), &format!("{base}/x"), &[])
            .await
            .unwrap();
        assert_eq!(raw.status.as_u16(), 200);
        assert_eq!(raw.body, "{}");
        assert_eq!(log.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn gives_up_after_max_attempts() {
        let (base, log) = serve(vec![Reply::new(503, "busy")]);
        let raw = get_with_retry(&reqwest::Client::new(), &format!("{base}/x"), &[])
            .await
            .unwrap();
        assert_eq!(raw.status.as_u16(), 503);
        assert_eq!(log.lock().unwrap().len(), MAX_ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn permanent_errors_are_not_retried() {
        let (base, log) = serve(vec![Reply::new(404, "nope"), Reply::new(200, "{}")]);
        let raw = get_with_retry(
            &reqwest::Client::new(),
            &format!("{base}/x"),
            &[("x-api-key", "k")],
        )
        .await
        .unwrap();
        assert_eq!(raw.status.as_u16(), 404);
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert!(log[0].to_lowercase().contains("x-api-key: k"));
    }
}

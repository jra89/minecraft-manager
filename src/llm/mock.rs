//! A tiny in-process mock of an OpenAI-compatible `/chat/completions`
//! server, for tests (unit tests and the `tests/` integration tests).
//!
//! No external crates: a `tokio::net` listener that answers each request
//! with a scripted status + body and captures every request (method,
//! path, headers, body) so tests can assert on the wire shape.
//!
//! ```no_run
//! use mc_manager::llm::mock::MockLlm;
//!
//! # async fn demo() -> anyhow::Result<()> {
//! let body_a = r#"{"choices": []}"#.to_string();
//! let body_b = r#"{"choices": [{"message": {"content": "hi"}}]}"#.to_string();
//! // Every request gets the same answer ...
//! let _mock = MockLlm::start(200, r#"{"choices": []}"#).await;
//! // ... or a sequence (request 1 gets bodies[0], request 2 bodies[1],
//! // request 3+ repeat the last one):
//! let mut mock = MockLlm::start_scripted(vec![body_a, body_b]).await;
//! let request = mock.next_request().await;
//! assert_eq!(request.path, "/v1/chat/completions");
//! # Ok(())
//! # }
//! ```

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};

/// One captured request from the mock server.
#[derive(Clone)]
pub struct CapturedRequest {
    pub method: String,
    pub path: String,
    /// The request head (everything after the request line), verbatim.
    pub headers: String,
    pub body: String,
}

impl CapturedRequest {
    /// The value of a request header (case-insensitive name), if present.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    /// The request body parsed as JSON (panics when the body is not JSON —
    /// a test bug, not a failure path).
    pub fn body_json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| {
            panic!(
                "mock server: request body is not JSON ({e}): {}",
                self.body.chars().take(200).collect::<String>()
            )
        })
    }
}

/// The mock LLM server.
///
/// Every accepted connection is served with one response (then closed).
/// Requests are captured into an internal channel; read them with
/// [`MockLlm::next_request`].
pub struct MockLlm {
    addr: SocketAddr,
    request_rx: mpsc::UnboundedReceiver<CapturedRequest>,
    shutdown: watch::Sender<bool>,
}

impl MockLlm {
    /// A server that answers every request with `status` + `body`.
    pub async fn start(status: u16, body: impl Into<String>) -> Self {
        let body = body.into();
        Self::start_inner(
            move |_request| (status, status_phrase(status).to_string(), body.clone()),
            None,
        )
        .await
    }

    /// A server that answers request *i* with `bodies[i]` (HTTP 200);
    /// requests beyond the script repeat the last body.
    ///
    /// This is how tests script a tool loop: the first request (the user
    /// message) gets a `tool_calls` answer, the second request (which now
    /// carries the tool result) gets the final content answer.
    pub async fn start_scripted(bodies: Vec<String>) -> Self {
        assert!(!bodies.is_empty(), "at least one scripted body is required");
        let counter = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter_task = counter.clone();
        Self::start_inner(
            move |_request| {
                let i = counter_task.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let body = bodies[i.min(bodies.len() - 1)].clone();
                (200, "OK".to_string(), body)
            },
            None,
        )
        .await
    }

    /// A server that accepts connections and reads the request but never
    /// answers (for timeout tests).
    pub async fn start_silent() -> Self {
        Self::start_inner(
            |_| unreachable!(),
            Some(std::time::Duration::from_secs(300)),
        )
        .await
    }

    async fn start_inner(
        responder: impl Fn(&CapturedRequest) -> (u16, String, String) + Send + 'static,
        silent_hold: Option<Duration>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock server on a free port");
        let addr = listener.local_addr().unwrap();
        let (request_tx, request_rx) = mpsc::unbounded_channel();
        let (shutdown, mut shutdown_rx) = watch::channel(false);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => break,
                    accepted = listener.accept() => {
                        let (mut socket, _peer) = match accepted {
                            Ok(socket) => socket,
                            Err(_) => break,
                        };
                        let Some(captured) = read_request(&mut socket).await.ok() else {
                            continue;
                        };
                        if let Some(hold) = silent_hold {
                            // Silent mode: the request was read (so the
                            // client's send completes) but the connection
                            // is held open without an answer.
                            tokio::time::sleep(hold).await;
                            continue;
                        }
                        let _ = request_tx.send(captured.clone());
                        let (status, phrase, body) = responder(&captured);
                        let response = format!(
                            "HTTP/1.1 {status} {phrase}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len(),
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        // drop the socket: connection closed
                    }
                }
            }
        });

        Self {
            addr,
            request_rx,
            shutdown,
        }
    }

    /// The base URL to point a client at this server (with the `/v1`
    /// prefix a real Ollama/LM Studio base URL would carry).
    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    /// The next captured request (panics when none was sent — a test
    /// bug, not a failure path).
    pub async fn next_request(&mut self) -> CapturedRequest {
        self.request_rx
            .recv()
            .await
            .expect("no request captured by the mock server")
    }

    /// All captured requests received so far (the queue is drained).
    pub fn drain_requests(&mut self) -> Vec<CapturedRequest> {
        let mut requests = Vec::new();
        while let Ok(request) = self.request_rx.try_recv() {
            requests.push(request);
        }
        requests
    }
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        // Ask the server task to stop; the test runtime's shutdown
        // aborts anything still in flight.
        let _ = self.shutdown.send(true);
    }
}

fn status_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

/// Read one HTTP request: everything up to the blank line (the head),
/// then exactly `content-length` body bytes.
async fn read_request(socket: &mut tokio::net::TcpStream) -> std::io::Result<CapturedRequest> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if buf.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before the request head",
            ));
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let head_end = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let rest = &buf[head_end + 4..];

    let content_length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let mut body_bytes = Vec::new();
    let take = rest.len().min(content_length);
    body_bytes.extend_from_slice(&rest[..take]);
    while body_bytes.len() < content_length {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "connection closed before the request body",
            ));
        }
        let take = n.min(content_length - body_bytes.len());
        body_bytes.extend_from_slice(&chunk[..take]);
    }

    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.splitn(3, ' ');
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts.next().unwrap_or_default().to_string();
    let headers = head[head.find('\n').map(|pos| pos + 1).unwrap_or(head.len())..].to_string();

    Ok(CapturedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

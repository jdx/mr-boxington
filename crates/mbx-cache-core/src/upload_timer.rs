//! Times out a blob upload that has stopped moving, rather than a slow one.
//!
//! reqwest's read timeout runs once from the start of a request until the
//! response head, so it bounds how long a whole request body takes to send.
//! Blobs go up to hundreds of megabytes, and on a slow link a healthy upload
//! takes longer than any timeout short enough to notice a dead server. Blob
//! uploads therefore go through a client without that timeout, and are bounded
//! here by the time since the connection last took a piece of the body.

use crate::TransientRequest;
use bytes::Bytes;
use eyre::Result;
use futures_util::{Stream, StreamExt};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// The largest piece an in-memory body is handed over in, so that sending one
/// shows progress too.
const CHUNK_BYTES: usize = 64 * 1024;

/// The progress of one upload attempt.
pub(crate) struct UploadTimer {
    idle: Duration,
    progressed_at: Arc<Mutex<Instant>>,
}

impl UploadTimer {
    pub(crate) fn new(idle: Duration) -> Self {
        Self {
            idle,
            progressed_at: Arc::new(Mutex::new(Instant::now())),
        }
    }

    /// Record that the upload moved.
    pub(crate) fn progressed(&self) {
        *self.progressed_at.lock().unwrap() = Instant::now();
    }

    /// A request body that records each piece the connection takes from it.
    pub(crate) fn stream<S>(&self, stream: S) -> reqwest::Body
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        let progressed_at = Arc::clone(&self.progressed_at);
        reqwest::Body::wrap_stream(stream.inspect(move |_| {
            *progressed_at.lock().unwrap() = Instant::now();
        }))
    }

    /// A request body over bytes already in memory. It has no known length, so
    /// the request must set `Content-Length` itself.
    pub(crate) fn bytes(&self, mut bytes: Bytes) -> reqwest::Body {
        self.stream(futures_util::stream::iter(std::iter::from_fn(move || {
            (!bytes.is_empty()).then(|| Ok(bytes.split_to(bytes.len().min(CHUNK_BYTES))))
        })))
    }

    /// Run `attempt`, failing it once nothing has progressed for the idle
    /// timeout. That covers connecting, each piece of the body, and the wait
    /// for the response once the body has been handed over.
    pub(crate) async fn bound<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.progressed();
        let mut attempt = std::pin::pin!(attempt);
        loop {
            let deadline = *self.progressed_at.lock().unwrap() + self.idle;
            if let Ok(result) = tokio::time::timeout_at(deadline, attempt.as_mut()).await {
                return result;
            }
            if self.progressed_at.lock().unwrap().elapsed() >= self.idle {
                return Err(eyre::Report::new(TransientRequest::Other(
                    "the upload stopped making progress",
                ))
                .wrap_err(format!("upload made no progress for {:?}", self.idle)));
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::time::Duration;
    use url::Url;

    /// A server that takes a blob upload a MiB at a time with `pause` between
    /// reads, then stores it. With `stall`, it stops reading after the headers.
    pub(crate) fn paced_upload_server(pause: Duration, stall: bool) -> Url {
        use std::io::{BufRead, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut reader = std::io::BufReader::new(stream.unwrap());
                std::thread::spawn(move || {
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse::<usize>().unwrap();
                        }
                    }
                    let status = if request.starts_with("PUT") {
                        if stall {
                            std::thread::sleep(Duration::from_secs(30));
                            return;
                        }
                        let mut chunk = vec![0; 1024 * 1024];
                        while length > 0 {
                            std::thread::sleep(pause);
                            let next = length.min(chunk.len());
                            if reader.read_exact(&mut chunk[..next]).is_err() {
                                return;
                            }
                            length -= next;
                        }
                        "201 Created"
                    } else {
                        "404 Not Found"
                    };
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    );
                });
            }
        });
        url.parse().unwrap()
    }
}

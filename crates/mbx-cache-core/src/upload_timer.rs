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
use futures_util::{Stream, StreamExt};
use jdx_err::Result;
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
    fn progressed(&self) {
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

    /// Run `send`, failing it once nothing has progressed for the idle
    /// timeout. That covers connecting, each piece of the request body, and the
    /// wait for the response head once the body has been handed over.
    ///
    /// It does not cover the response body. The upload client has no read
    /// timeout, so whoever reads one has to bound each piece of it.
    pub(crate) async fn bound<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
        self.progressed();
        let mut attempt = std::pin::pin!(attempt);
        loop {
            let deadline = *self.progressed_at.lock().unwrap() + self.idle;
            if let Ok(result) = tokio::time::timeout_at(deadline, attempt.as_mut()).await {
                return result;
            }
            if self.progressed_at.lock().unwrap().elapsed() >= self.idle {
                return Err(jdx_err::Report::new(TransientRequest::Other(
                    "the upload stopped making progress",
                ))
                .wrap_err(format!("upload made no progress for {:?}", self.idle)));
            }
        }
    }
}

/// The next piece of an error response's body, or `None` once it ends, fails,
/// or sends nothing for `idle`.
pub(crate) async fn diagnostic_chunk(
    response: &mut reqwest::Response,
    idle: Duration,
) -> Option<Bytes> {
    tokio::time::timeout(idle, response.chunk())
        .await
        .ok()?
        .ok()?
}

#[cfg(test)]
pub(crate) mod test_server {
    use std::io::{BufRead, Read, Write};
    use std::net::TcpStream;
    use std::time::Duration;
    use url::Url;

    /// What the server does with a blob upload.
    #[derive(Clone, Copy)]
    pub(crate) enum OnUpload {
        /// Take it a MiB at a time with this pause between reads, then store it.
        Pace(Duration),
        /// Stop reading after the headers.
        Stall,
        /// Refuse it with a body that never arrives.
        RejectWithoutBody,
        /// Store it, then send a pack receipt in pieces with this pause before
        /// each.
        DribbleReceipt(Duration),
    }

    /// A server that advertises zstd and blob pack uploads and treats every
    /// upload as `on_upload` says.
    pub(crate) fn upload_server(on_upload: OnUpload) -> Url {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                std::thread::spawn(move || serve(stream, on_upload));
            }
        });
        url.parse().unwrap()
    }

    fn serve(stream: TcpStream, on_upload: OnUpload) {
        let mut reader = std::io::BufReader::new(stream);
        let request = line(&mut reader);
        let mut length = None;
        loop {
            let header = line(&mut reader);
            if header == "\r\n" {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let (status, body) = if request.starts_with("GET") {
            (
                "200 OK",
                serde_json::json!({
                    "protocol": {"major": 1},
                    "features": {"blob_pack_uploads": true},
                    "compressors": ["zstd"],
                    "limits": {"max_batch_items": 100, "max_pack_bytes": 1u64 << 30},
                })
                .to_string(),
            )
        } else {
            match on_upload {
                OnUpload::Pace(pause) => {
                    take_body(&mut reader, length, pause);
                    if request.starts_with("POST") {
                        ("200 OK", r#"{"created":1,"existing":0}"#.to_string())
                    } else {
                        ("201 Created", String::new())
                    }
                }
                OnUpload::DribbleReceipt(pause) => {
                    take_body(&mut reader, length, Duration::ZERO);
                    let receipt = r#"{"created":1,"existing":0}"#;
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                        receipt.len()
                    );
                    for piece in receipt.as_bytes().chunks(receipt.len().div_ceil(4)) {
                        std::thread::sleep(pause);
                        let _ = reader.get_mut().write_all(piece);
                    }
                    return;
                }
                OnUpload::Stall => {
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
                OnUpload::RejectWithoutBody => {
                    let _ = write!(
                        reader.get_mut(),
                        "HTTP/1.1 403 Forbidden\r\ncontent-length: 100\r\n\r\n"
                    );
                    std::thread::sleep(Duration::from_secs(30));
                    return;
                }
            }
        };
        let _ = write!(
            reader.get_mut(),
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    fn line(reader: &mut impl BufRead) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        line
    }

    /// Read a request body, chunked when it declared no length, pausing for
    /// each MiB of it.
    fn take_body(reader: &mut impl BufRead, length: Option<usize>, pause: Duration) {
        if let Some(length) = length {
            return take(reader, length, pause);
        }
        loop {
            let size = usize::from_str_radix(line(reader).trim(), 16).unwrap();
            // Each chunk, and the empty last one, ends in CRLF.
            take(reader, size, Duration::ZERO);
            take(reader, 2, Duration::ZERO);
            if size == 0 {
                break;
            }
            // Whatever size chunks are, the pause is per MiB.
            std::thread::sleep(pause.mul_f64(size as f64 / (1024.0 * 1024.0)));
        }
    }

    fn take(reader: &mut impl Read, mut length: usize, pause: Duration) {
        let mut chunk = vec![0; 1024 * 1024];
        while length > 0 {
            std::thread::sleep(pause);
            let next = length.min(chunk.len());
            reader.read_exact(&mut chunk[..next]).unwrap();
            length -= next;
        }
    }
}

//! Stops a session paying for a remote cache that cannot be reached.
//!
//! Every request to the remote goes through [`Reachability::send`]. A request
//! that cannot even open a connection says something no single failed request
//! does: nobody is listening. After a few of those in a row, with no response
//! in between, the remote is treated as unreachable. Requests are then refused
//! here instead of being sent, so a build asks a dead server a handful of
//! times rather than once per compilation, each with its own retries.
//!
//! A connection can fail to open in three ways, and all three count: it is
//! refused, it times out, or the host name does not resolve. The last does not
//! show that nobody is listening, only that this build cannot find out, and
//! it costs a build the same: every request waits on the resolver and is then
//! retried. A mistyped host name is therefore reported once as well, with the
//! resolver's error in the warning.
//!
//! A remote that restarts is back within seconds, and a long build should not
//! lose its cache to that. So while the remote is unreachable a background
//! task asks it for a response, less often as time passes, and requests resume
//! when it gets one. No build request waits on that task. It alone ends an
//! outage: a response to a request sent before the outage only has it ask at
//! once, because that response may be older than the failures. Each ask
//! resolves the host name again, so a resolver that recovers ends the outage
//! like a server that restarts.

use jdx_err::Result;
use log::warn;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};
use url::Url;

/// Failed connections in a row after which the remote is treated as
/// unreachable.
///
/// One refused connection can be a restart caught at the wrong instant. Three
/// with no response between them is the server being gone, and is reached
/// within the retries of a session's first request.
const UNREACHABLE_AFTER: u32 = 3;

/// How long after the remote became unreachable it is first asked again.
const FIRST_PROBE_DELAY: Duration = Duration::from_secs(1);

/// The longest gap between two probes. The gap doubles until it reaches this.
const MAX_PROBE_DELAY: Duration = Duration::from_secs(30);

/// How long a connection gets to open, given the configured connect and read
/// timeouts.
///
/// reqwest starts the read timeout with the request, so it is already running
/// while the connection opens. Set as long as the connect timeout, which is
/// how mbx sets them, it would be the one to end a connection that hangs, and
/// the failure would read as a slow response: not a connection that could not
/// be opened, the only kind that counts here. A host that drops packets would
/// never be found unreachable. So the connection gets a little less than the
/// read timeout, and the connect timeout is the one that fires.
pub(crate) fn connect_timeout(connect: Duration, read: Duration) -> Duration {
    let margin = (read / 10).min(Duration::from_secs(1));
    connect.min(read.saturating_sub(margin))
}

/// A request that was not sent, or stopped being retried, because the remote
/// cache cannot be reached.
#[derive(Debug)]
pub(crate) struct RemoteUnreachable {
    /// The failure of the attempt that was made: the failed connection that
    /// showed the remote to be unreachable, or the earlier attempt of an
    /// operation whose retry was refused. `None` for an operation that was
    /// not attempted at all because the outage was already known.
    cause: Option<jdx_err::Report>,
}

impl RemoteUnreachable {
    /// The error of an operation that was attempted, failed with `earlier`,
    /// and was not tried again because the remote had become unreachable by
    /// then. It stays an operation that was sent and failed.
    pub(crate) fn after_failed_attempt(earlier: jdx_err::Report) -> jdx_err::Report {
        Self {
            cause: Some(earlier),
        }
        .into()
    }
}

impl std::fmt::Display for RemoteUnreachable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the remote cache is unreachable")
    }
}

impl std::error::Error for RemoteUnreachable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.cause
            .as_deref()
            .map(|cause| cause as &(dyn std::error::Error + 'static))
    }
}

/// Whether a remote operation failed because the remote cache is unreachable
/// and requests to it are being skipped.
///
/// The outage is reported once when it is detected, so callers use this to
/// leave the requests it costs out of their own warnings.
pub fn is_remote_unreachable(error: &jdx_err::Report) -> bool {
    unreachable_in(error).is_some()
}

/// Whether a remote operation was not attempted at all, because the remote
/// cache was already known to be unreachable.
///
/// False for an operation that was sent and failed: the one whose own failed
/// connection showed the outage, and one that failed before the outage was
/// known and found it on its way to retry.
pub fn was_skipped_as_unreachable(error: &jdx_err::Report) -> bool {
    unreachable_in(error).is_some_and(|unreachable| unreachable.cause.is_none())
}

fn unreachable_in(error: &jdx_err::Report) -> Option<&RemoteUnreachable> {
    error
        .chain()
        .find_map(|source| source.downcast_ref::<RemoteUnreachable>())
}

/// An operation that was not sent because a request made ahead of it, to
/// learn how to send it, was the one that showed the remote cache to be
/// unreachable.
///
/// Two things happened and whoever counts the operation counts both: the
/// request was sent and failed, and the operation was skipped. Returning the
/// request's failure alone would count the operation as sent, and dropping it
/// would leave the request that found the outage counted nowhere.
#[derive(Debug)]
struct UnsentAfterRequest {
    request: jdx_err::Report,
}

impl std::fmt::Display for UnsentAfterRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("not sent, because the request made ahead of it failed")
    }
}

impl std::error::Error for UnsentAfterRequest {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.request as &(dyn std::error::Error + 'static))
    }
}

/// The error of an operation that is not sent because `request`, made ahead
/// of it, was sent and showed the remote to be unreachable.
pub(crate) fn unsent_after(request: jdx_err::Report) -> jdx_err::Report {
    UnsentAfterRequest { request }.into()
}

/// Whether `error` is one [`unsent_after`] made: an operation that was not
/// sent, behind a request that was sent and failed.
pub(crate) fn was_unsent_after_a_failed_request(error: &jdx_err::Report) -> bool {
    error
        .chain()
        .any(|source| source.is::<UnsentAfterRequest>())
}

/// Whether the request behind `error` was sent and failed with the remote
/// unreachable, as opposed to being refused because it already was.
pub(crate) fn failed_as_unreachable(error: &jdx_err::Report) -> bool {
    is_remote_unreachable(error) && !was_skipped_as_unreachable(error)
}

/// Whether one remote cache has been answering connections.
pub(crate) struct Reachability {
    state: Arc<State>,
}

struct State {
    /// Sends the probes, with the timeouts and proxy settings of real requests.
    client: reqwest::Client,
    /// Where the remote lives. Any response from it proves a connection.
    url: Url,
    /// Connections that failed since the last response.
    failed_connections: AtomicU32,
    unreachable: AtomicBool,
    /// Wakes the probe before its next delay is up. Shared with the probe
    /// task, which must not keep the rest of this state alive.
    recheck: Arc<tokio::sync::Notify>,
    first_probe_delay: Duration,
}

impl Reachability {
    pub(crate) fn new(client: reqwest::Client, url: Url) -> Self {
        Self {
            state: Arc::new(State {
                client,
                url,
                failed_connections: AtomicU32::new(0),
                unreachable: AtomicBool::new(false),
                recheck: Arc::new(tokio::sync::Notify::new()),
                first_probe_delay: FIRST_PROBE_DELAY,
            }),
        }
    }

    /// Ask again this soon after the remote becomes unreachable.
    #[cfg(test)]
    pub(crate) fn with_first_probe_delay(mut self, delay: Duration) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("configured before the state is shared")
            .first_probe_delay = delay;
        self
    }

    /// Whether requests are being refused because the remote stopped accepting
    /// connections and has not answered since.
    pub(crate) fn is_unreachable(&self) -> bool {
        self.state.unreachable.load(Ordering::Relaxed)
    }

    /// Refuse a request that is about to be prepared, if the remote is
    /// unreachable.
    ///
    /// Preparing a request can mean fetching or renewing the credentials it
    /// carries. A request that will not be sent must not wait on that, least of
    /// all during an outage that may have taken the credential service too.
    pub(crate) fn check(&self) -> Result<()> {
        if self.is_unreachable() {
            return Err(RemoteUnreachable { cause: None }.into());
        }
        Ok(())
    }

    /// Send a request, unless the remote is unreachable.
    ///
    /// Any response counts as reaching the remote, whatever its status: a 404
    /// is a miss and a 500 is a server with a problem, and both came from a
    /// server that is there. Only a connection that could not be opened counts
    /// against it, so neither a miss nor one slow request reads as an outage.
    pub(crate) async fn send(&self, request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
        self.check()?;
        let sent = request.send().await.map_err(|mut error| {
            // The error names the URL, and the query of an address a registry
            // redirected to can hold the signature that authorizes it.
            if let Some(url) = error.url_mut() {
                url.set_query(None);
            }
            error
        });
        match sent {
            Ok(response) => {
                self.state.failed_connections.store(0, Ordering::Relaxed);
                if self.is_unreachable() {
                    // This request was under way when the remote was found
                    // unreachable. Its response suggests the remote is back,
                    // but it may have been on its way before the connections
                    // failed, so it does not end the outage itself. It has the
                    // probe ask now instead of when its delay is up.
                    self.state.recheck.notify_one();
                }
                Ok(response)
            }
            // Refused, timed out while connecting, or a name that did not
            // resolve: reqwest reports all three as a failure to connect.
            Err(error) if error.is_connect() => {
                if self.connection_failed(&error) {
                    // Marked so the caller stops retrying now, rather than
                    // backing off to be refused on its next attempt. The cause
                    // stays in the chain for a caller that reports it.
                    Err(RemoteUnreachable {
                        cause: Some(error.into()),
                    }
                    .into())
                } else {
                    Err(error.into())
                }
            }
            Err(error) => Err(error.into()),
        }
    }

    /// Count a connection that could not be opened. Returns whether the remote
    /// is now unreachable.
    fn connection_failed(&self, error: &reqwest::Error) -> bool {
        let failed = self
            .state
            .failed_connections
            .fetch_add(1, Ordering::Relaxed)
            .saturating_add(1);
        if failed < UNREACHABLE_AFTER {
            return self.is_unreachable();
        }
        if !self.state.unreachable.swap(true, Ordering::Relaxed) {
            warn!(
                "remote cache at {} is unreachable: {failed} connections in a row failed ({}). Lookups and uploads are skipped until it answers again",
                origin(&self.state.url),
                root_cause(error)
            );
            self.probe();
        }
        true
    }

    /// Ask the remote for a response in the background until it gives one.
    fn probe(&self) {
        // A connection failed on a runtime a moment ago, so there is one.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        // Weak, so the task ends with the client instead of keeping it alive.
        let state = Arc::downgrade(&self.state);
        let recheck = Arc::clone(&self.state.recheck);
        let mut delay = self.state.first_probe_delay;
        let since = Instant::now();
        runtime.spawn(async move {
            loop {
                let on_schedule = tokio::time::timeout(delay, recheck.notified())
                    .await
                    .is_err();
                let Some(state) = state.upgrade() else {
                    return;
                };
                if state.answers().await {
                    warn!(
                        "remote cache at {} answers again after {:.0?}; resuming lookups and uploads",
                        origin(&state.url),
                        since.elapsed()
                    );
                    return;
                }
                drop(state);
                // A probe asked for early says nothing about how long the
                // remote has been gone, so it leaves the schedule alone.
                if on_schedule {
                    delay = delay.saturating_mul(2).min(MAX_PROBE_DELAY);
                }
            }
        });
    }
}

impl State {
    /// Ask the remote for any response, and resume requests if it gives one.
    async fn answers(&self) -> bool {
        // Unauthenticated and unsigned on purpose: the status is not read, only
        // whether a response came back, and a `HEAD` has no body to leave
        // unread.
        if self.client.head(self.url.clone()).send().await.is_err() {
            return false;
        }
        self.failed_connections.store(0, Ordering::Relaxed);
        self.unreachable.store(false, Ordering::Relaxed);
        true
    }
}

/// The scheme, host and port of `url`, which is what an outage is about.
fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

/// The innermost cause of `error`, which for a failed connection is the
/// operating system's or resolver's own description.
///
/// A connection the connect timeout gave up on has no such description. Two
/// timers bound a connection, and either can be the one to end it: one leaves
/// "deadline has elapsed" as the innermost cause and the other "operation
/// timed out", and neither says what was waited for.
fn root_cause(error: &reqwest::Error) -> String {
    let mut cause: &(dyn std::error::Error + 'static) = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    // The operating system can time a connection out as well, and says so
    // itself.
    let from_the_system = cause
        .downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.raw_os_error().is_some());
    if error.is_timeout() && !from_the_system {
        return "timed out while connecting".to_string();
    }
    cause.to_string()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A loopback URL no connection to which opens, for the rest of the test
    /// run.
    ///
    /// Its port is bound and never listened on, so no other test's server can
    /// be given it. A port that was only free a moment ago can be: tests run
    /// side by side, and a server that lands on it answers the requests that
    /// were meant to fail.
    ///
    /// How the connection fails depends on the system. Linux refuses it at
    /// once, macOS leaves it unanswered until the connect timeout, and Windows
    /// refuses it after two seconds, which the timeouts used here do not wait
    /// for. All of them are a connection that could not be opened.
    pub(crate) fn refusing_url() -> Url {
        let (socket, url) = refused_port();
        // Kept open, and so bound, until the test process exits.
        std::mem::forget(socket);
        url
    }

    /// A bound socket that is not listening, and the URL of its port. No
    /// connection to the port opens until the socket is listened on.
    fn refused_port() -> (tokio::net::TcpSocket, Url) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = socket.local_addr().unwrap().port();
        (socket, format!("http://127.0.0.1:{port}").parse().unwrap())
    }

    /// A loopback server that answers one request with the JSON `body` and is
    /// then gone: its URL, and a task that ends once the port refuses
    /// connections, which it does for the rest of the test run.
    ///
    /// A second socket shares the port without listening on it, so the port
    /// stays taken after the listener closes and, as with [`refusing_url`],
    /// no other test's server can be given it.
    #[cfg(target_os = "linux")]
    pub(crate) fn answering_once(body: String) -> (Url, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let shared = || {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_reuseport(true).unwrap();
            socket
        };
        let listening = shared();
        listening.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let address = listening.local_addr().unwrap();
        let holding = shared();
        holding.bind(address).unwrap();
        // Kept open, and so bound, until the test process exits.
        std::mem::forget(holding);
        let listener = listening.listen(16).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            drop(listener);
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
        });
        (format!("http://{address}").parse().unwrap(), server)
    }

    /// A loopback URL whose connections are neither accepted nor refused, for
    /// the rest of the test run: what a host that drops packets looks like.
    ///
    /// Its listener never accepts, and Linux drops what arrives once the queue
    /// of connections waiting to be accepted is full. [`refusing_url`] is
    /// refused at once here, so this is how a test on Linux gets a connection
    /// that ends by timing out.
    #[cfg(target_os = "linux")]
    pub(crate) async fn hanging_url() -> Url {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let address = listener.local_addr().unwrap();
        let mut waiting = Vec::new();
        loop {
            assert!(waiting.len() < 64, "the listener's queue never filled");
            let connecting = tokio::net::TcpStream::connect(address);
            match tokio::time::timeout(Duration::from_millis(250), connecting).await {
                Ok(stream) => waiting.push(stream.unwrap()),
                Err(_) => break,
            }
        }
        // Kept open, and so full, until the test process exits.
        std::mem::forget((listener, waiting));
        format!("http://{address}").parse().unwrap()
    }

    /// A client whose connect timeout ends an attempt before its request
    /// timeout can, as [`connect_timeout`] arranges for the real clients.
    fn client() -> reqwest::Client {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(250))
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap()
    }

    #[test]
    fn a_connection_gets_less_time_than_a_response() {
        let seconds = Duration::from_secs;
        // Equal, as mbx sets them: a tenth less, and never more than a second.
        assert_eq!(connect_timeout(seconds(30), seconds(30)), seconds(29));
        assert_eq!(
            connect_timeout(seconds(1), seconds(1)),
            Duration::from_millis(900)
        );
        assert_eq!(connect_timeout(seconds(60), seconds(30)), seconds(29));
        // A connect timeout that is already shorter is left as it is.
        assert_eq!(connect_timeout(seconds(5), seconds(30)), seconds(5));
    }

    /// The warning names what stopped the connections. A timer's "deadline
    /// has elapsed" would not.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_connection_that_timed_out_is_described_as_one() {
        let error = client().get(hanging_url().await).send().await.unwrap_err();
        assert!(error.is_connect(), "{error:?}");
        assert_eq!(root_cause(&error), "timed out while connecting");

        let error = client().get(refusing_url()).send().await.unwrap_err();
        assert!(root_cause(&error).contains("refused"), "{error:?}");
    }

    /// Send one request to `url` through `reachability`.
    async fn ask(reachability: &Reachability, url: &Url) -> Result<reqwest::Response> {
        reachability
            .send(reachability.state.client.get(url.clone()))
            .await
    }

    #[tokio::test]
    async fn three_failed_connections_in_a_row_make_the_remote_unreachable() {
        let url = refusing_url();
        let reachability = Reachability::new(client(), url.clone());

        // One or two can be a restart caught at the wrong instant, so they
        // stay ordinary failures that a caller may retry.
        for _ in 0..2 {
            let error = ask(&reachability, &url).await.unwrap_err();
            assert!(!is_remote_unreachable(&error), "{error:#}");
            assert!(crate::is_transient(&error), "{error:#}");
            assert!(!reachability.is_unreachable());
        }

        let error = ask(&reachability, &url).await.unwrap_err();
        assert!(is_remote_unreachable(&error), "{error:#}");
        assert!(reachability.is_unreachable());
        // Retrying it would back off only to be refused, so it is not retried.
        assert!(!crate::is_transient(&error), "{error:#}");
        // The request that found the outage still says what the outage is.
        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some()),
            "{error:#}"
        );
        assert_eq!(error.to_string(), "the remote cache is unreachable");
        // It was sent, unlike the requests that follow it.
        assert!(!was_skipped_as_unreachable(&error), "{error:#}");
        let error = ask(&reachability, &url).await.unwrap_err();
        assert!(is_remote_unreachable(&error), "{error:#}");
        assert!(was_skipped_as_unreachable(&error), "{error:#}");
    }

    #[tokio::test]
    async fn an_unreachable_remote_is_not_sent_requests() {
        let mut server = mockito::Server::new_async().await;
        let reached = server
            .mock("GET", "/")
            .with_status(200)
            .expect(0)
            .create_async()
            .await;
        let refusing = refusing_url();
        // An hour keeps the recovery check out of this test.
        let reachability = Reachability::new(client(), refusing.clone())
            .with_first_probe_delay(Duration::from_secs(3600));
        for _ in 0..UNREACHABLE_AFTER {
            let _refused = ask(&reachability, &refusing).await.unwrap_err();
        }

        // This server would answer. It is never asked.
        let url: Url = server.url().parse().unwrap();
        let error = ask(&reachability, &url).await.unwrap_err();

        assert!(is_remote_unreachable(&error), "{error:#}");
        assert!(!crate::is_transient(&error), "{error:#}");
        reached.assert_async().await;
    }

    #[tokio::test]
    async fn a_response_between_failed_connections_starts_the_count_again() {
        let mut server = mockito::Server::new_async().await;
        // A miss is still a server that is there.
        server
            .mock("GET", "/")
            .with_status(404)
            .create_async()
            .await;
        let answering: Url = server.url().parse().unwrap();
        let refusing = refusing_url();
        let reachability = Reachability::new(client(), refusing.clone());

        for _ in 0..4 {
            for _ in 0..UNREACHABLE_AFTER - 1 {
                let error = ask(&reachability, &refusing).await.unwrap_err();
                assert!(!is_remote_unreachable(&error), "{error:#}");
            }
            let response = ask(&reachability, &answering).await.unwrap();
            assert_eq!(response.status(), 404);
        }

        assert!(!reachability.is_unreachable());
    }

    #[tokio::test]
    async fn error_responses_do_not_make_the_remote_unreachable() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("GET", "/")
            .with_status(503)
            .create_async()
            .await;
        let url: Url = server.url().parse().unwrap();
        let reachability = Reachability::new(client(), url.clone());

        for _ in 0..UNREACHABLE_AFTER * 3 {
            let response = ask(&reachability, &url).await.unwrap();
            assert_eq!(response.status(), 503);
        }

        assert!(!reachability.is_unreachable());
    }

    /// A host name that does not resolve is a connection that could not be
    /// opened, and costs a build what a refused one does. `.invalid` is
    /// reserved for names that never resolve.
    #[tokio::test]
    async fn a_host_name_that_does_not_resolve_counts_as_a_failed_connection() {
        let url: Url = "http://mbx-no-such-host.invalid".parse().unwrap();
        let reachability = Reachability::new(client(), url.clone());
        for _ in 1..UNREACHABLE_AFTER {
            let error = ask(&reachability, &url).await.unwrap_err();
            assert!(!is_remote_unreachable(&error), "{error:#}");
        }
        let error = ask(&reachability, &url).await.unwrap_err();
        assert!(is_remote_unreachable(&error), "{error:#}");
        assert!(reachability.is_unreachable());
    }

    #[tokio::test]
    async fn requests_resume_once_the_remote_answers_again() {
        let (socket, url) = refused_port();
        let reachability = Reachability::new(client(), url.clone())
            .with_first_probe_delay(Duration::from_millis(10));
        for _ in 0..UNREACHABLE_AFTER {
            let _refused = ask(&reachability, &url).await.unwrap_err();
        }
        assert!(reachability.is_unreachable());

        // The server comes back on the address it left, and answers whatever
        // it is asked: any response at all is an answer to the check.
        let (_release, never) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_holding_one_request(socket.listen(16).unwrap(), never));
        tokio::time::timeout(Duration::from_secs(10), async {
            while reachability.is_unreachable() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the remote answered and was still treated as unreachable");

        assert_eq!(ask(&reachability, &url).await.unwrap().status(), 200);
        server.abort();
    }

    /// Two lookups fail and wait to retry; a third shows the outage. The
    /// retries of the first two are refused unsent, but those lookups were
    /// sent, and must not be counted with the ones that never were.
    #[tokio::test]
    async fn a_refused_retry_leaves_the_request_a_failure() {
        let url = refusing_url();
        let reachability = Reachability::new(client(), url.clone());
        let attempts = AtomicU32::new(0);

        let error = crate::retry_async("GET", &url, 1, || async {
            let result = ask(&reachability, &url).await;
            if attempts.fetch_add(1, Ordering::Relaxed) == 0 {
                // What other requests do while this one backs off.
                for _ in 1..UNREACHABLE_AFTER {
                    let _refused = ask(&reachability, &url).await.unwrap_err();
                }
            }
            result
        })
        .await
        .unwrap_err();

        assert_eq!(attempts.load(Ordering::Relaxed), 2);
        assert!(is_remote_unreachable(&error), "{error:#}");
        assert!(!was_skipped_as_unreachable(&error), "{error:#}");
        assert!(
            error
                .chain()
                .any(|cause| cause.downcast_ref::<reqwest::Error>().is_some()),
            "the attempt that was sent stays in the chain: {error:#}"
        );

        // An operation whose first attempt is refused was never sent.
        let error = crate::retry_async("GET", &url, 1, || ask(&reachability, &url))
            .await
            .unwrap_err();
        assert!(was_skipped_as_unreachable(&error), "{error:#}");
    }

    /// Serves `GET /held` only once `release` fires, and anything else at once.
    async fn serve_holding_one_request(
        listener: tokio::net::TcpListener,
        release: tokio::sync::oneshot::Receiver<()>,
    ) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut release = Some(release);
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&buffer[..read]),
                }
            }
            let held = request.starts_with(b"GET /held ");
            let release = if held { release.take() } else { None };
            tokio::spawn(async move {
                if let Some(release) = release {
                    let _ = release.await;
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                    .await;
            });
        }
    }

    #[tokio::test]
    async fn a_response_during_an_outage_has_the_remote_asked_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url: Url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let (release, held) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve_holding_one_request(listener, held));
        // An hour: only being asked early can end this outage within the test.
        let reachability = Arc::new(
            Reachability::new(
                reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(1))
                    .timeout(Duration::from_secs(30))
                    .build()
                    .unwrap(),
                url.clone(),
            )
            .with_first_probe_delay(Duration::from_secs(3600)),
        );

        // One request is under way when new connections start to fail.
        let under_way = tokio::spawn({
            let reachability = Arc::clone(&reachability);
            let url = url.join("held").unwrap();
            async move {
                ask(&reachability, &url)
                    .await
                    .map(|response| response.status())
            }
        });
        tokio::task::yield_now().await;
        let refusing = refusing_url();
        for _ in 0..UNREACHABLE_AFTER {
            let _refused = ask(&reachability, &refusing).await.unwrap_err();
        }
        assert!(reachability.is_unreachable());

        release.send(()).unwrap();
        assert_eq!(under_way.await.unwrap().unwrap(), 200);
        tokio::time::timeout(Duration::from_secs(10), async {
            while reachability.is_unreachable() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a response arrived and the remote was not asked again");
        server.abort();
    }
}

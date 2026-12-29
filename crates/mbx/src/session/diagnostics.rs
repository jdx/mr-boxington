use super::request_agent;
use mbx_cache_core::{AgentRequest, AgentResponse};

/// Write to stderr without failing the build when the pipe is closed.
pub(crate) fn note(message: &str) {
    crate::logging::note(message);
}

/// Whether this process's stderr belongs to the compiler it stands in for.
///
/// Set once at cc- or rustc-shim entry. Build scripts read an intercepted
/// compiler's stderr as part of its answer: cc-rs marks a probed flag unsupported
/// the moment anything lands there. Cargo also saves rustc stderr in its
/// fingerprints and replays it even when no compiler runs. Shim diagnostics
/// must therefore travel through the live session instead.
static STDERR_RESERVED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Declare that this process replays compiler output on stderr and must not
/// mix its own diagnostics into it.
pub(crate) fn reserve_stderr_for_compiler() {
    STDERR_RESERVED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Report a shim diagnostic without polluting a reserved stderr.
///
/// Delivered to the session's agent, which prints it from the process that
/// owns the build. When the agent cannot take it, the message falls back to
/// this process's stderr only where that stream is not the compiler's --
/// losing a diagnostic costs a little visibility, while poisoning a configure
/// probe costs the build its cache keys.
pub(crate) fn report_shim_warning(message: &str) {
    report_shim_diagnostic(Severity::Warning, message);
}

/// Report why a cached result was not used: a warning, unless it was only
/// that a blob it names is gone, which the session summary counts once.
pub(crate) fn report_restore_failure(what: &str, error: &jdx_err::Report) {
    let message = format!("{what}: {error:#}");
    if error
        .downcast_ref::<crate::materialize::MissingBlob>()
        .is_some()
    {
        report_shim_debug(&message);
    } else {
        report_shim_warning(&message);
    }
}

/// Transient scheduler feedback at warning level, without storing each update
/// in the session's capped diagnostic history. Compiler stderr stays reserved.
pub(crate) fn report_shim_progress(message: &str) {
    send_wait_message(message, true, &PROGRESS_BUSY);
}

pub(crate) fn report_shim_wait_debug(message: &str) {
    send_wait_message(message, false, &WAIT_DEBUG_BUSY);
}

/// The debug line for joining a flight. It has its own slot so that one still
/// in delivery cannot drop the wait's outcome.
pub(crate) fn report_shim_flight_join_debug(message: &str) {
    send_wait_message(message, false, &FLIGHT_JOIN_BUSY);
}

static PROGRESS_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static WAIT_DEBUG_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static FLIGHT_JOIN_BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn send_wait_message(message: &str, progress: bool, busy: &'static std::sync::atomic::AtomicBool) {
    use std::sync::atomic::Ordering;
    let socket = super::session_socket();
    let fallback = progress && !STDERR_RESERVED.load(Ordering::Relaxed);
    if socket.is_none() && !fallback {
        return;
    }
    if busy
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return; // One outstanding message per kind; a stalled display drops updates.
    }
    let message = diagnostic_message(message);
    // A short-lived thread owns its connection. Never join or flush it from
    // the scheduling path; when it exits the client's cached connection closes.
    if std::thread::Builder::new()
        .name("mbx-wait-notice".into())
        .spawn(move || {
            struct Reset(&'static std::sync::atomic::AtomicBool);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Release);
                }
            }
            let _reset = Reset(busy);
            let request = AgentRequest::RecordDebug {
                target: if progress {
                    "mbx::scheduler-progress"
                } else {
                    module_path!()
                }
                .into(),
                message: message.clone(),
            };
            let response = socket
                .and_then(|socket| super::request_agent_at(&socket, &[request]).ok())
                .and_then(|responses| responses.into_iter().next());
            if !matches!(response, Some(AgentResponse::DebugRecorded)) && fallback {
                note(&format!("mbx[warning]: {message}"));
            }
        })
        .is_err()
    {
        busy.store(false, Ordering::Release);
    }
}

#[cfg(test)]
pub(super) fn wait_for_progress_delivery() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while PROGRESS_BUSY.load(std::sync::atomic::Ordering::Acquire) {
        assert!(
            std::time::Instant::now() < deadline,
            "progress delivery stuck"
        );
        std::thread::yield_now();
    }
}

/// Report a shim diagnostic that only matters when debugging.
///
/// For expected situations that cost at most one uncached compile. Dropped
/// when the session cannot take it, since nothing depends on it being seen.
pub(crate) fn report_shim_debug(message: &str) {
    let _ = request_agent(&[AgentRequest::RecordDebug {
        target: module_path!().into(),
        message: diagnostic_message(message),
    }]);
}

/// Report a fatal shim diagnostic without losing it when transport fails.
///
/// The session retains the error's severity when it displays and emits it.
/// The local fallback keeps the fatal reason visible when delivery fails,
/// including when an older agent does not understand the error request.
pub(crate) fn report_shim_error(message: &str) {
    report_shim_diagnostic(Severity::Error, message);
}

#[derive(Clone, Copy)]
enum Severity {
    Warning,
    Error,
}

fn report_shim_diagnostic(severity: Severity, message: &str) {
    let message = diagnostic_message(message);
    let (label, request) = match severity {
        Severity::Warning => (
            "warning",
            AgentRequest::RecordWarning {
                message: message.clone(),
            },
        ),
        Severity::Error => (
            "error",
            AgentRequest::RecordError {
                message: message.clone(),
            },
        ),
    };
    let response = request_agent(&[request])
        .ok()
        .and_then(|responses| responses.into_iter().next());
    let delivered = matches!(
        (severity, response),
        (Severity::Warning, Some(AgentResponse::WarningRecorded))
            | (Severity::Error, Some(AgentResponse::ErrorRecorded))
    );
    if !delivered
        && (matches!(severity, Severity::Error)
            || !STDERR_RESERVED.load(std::sync::atomic::Ordering::Relaxed))
    {
        note(&format!("mbx[{label}]: {message}"));
    }
}

/// Keep forwarded diagnostics single-line and below the agent's byte limit.
pub(super) fn diagnostic_message(message: &str) -> String {
    let mut message = message.replace(['\n', '\r', '\0'], "; ");
    if message.len() > 2048 {
        let end = (0..=2048).rfind(|&index| message.is_char_boundary(index));
        message.truncate(end.unwrap_or_default());
        message.push_str("...");
    }
    message
}

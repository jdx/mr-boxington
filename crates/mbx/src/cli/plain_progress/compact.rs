//! Compact Cargo progress for a CLX host or an append-only build log.
//! Cargo owns stdout. Only consume recognizable Cargo status records on stderr.
mod estimate;
mod targets;
use super::{MAX_SCAN_LINE_BYTES, cadence, metrics, should_preserve_terminal_color, stream_stderr};
use crate::cli::{launch, pretty};
use crate::session;
use crate::util::format_clock;
use clx_protocol::Activity;
use jdx_err::Result;
use mbx_cache_core::AgentStats;
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    io::{self, Write},
    path::Path,
    process::ExitCode,
    time::{Duration, Instant},
};

fn log_mode() -> bool {
    crate::policy::is_ci()
        || ["AI_AGENT", "CODEX_THREAD_ID", "CLAUDECODE"]
            .iter()
            .any(|key| std::env::var_os(key).is_some_and(|s| !s.is_empty() && s != "0"))
}

pub(in crate::cli) fn enabled(cwd: &Path, args: &[String], env: &BTreeMap<String, String>) -> bool {
    // Never inspect output from a test, executable or custom subcommand.
    (clx_protocol::descriptor().is_some() || log_mode())
        && matches!(
            launch::cargo_subcommand(args),
            Some("build" | "b" | "check" | "c" | "clippy")
        )
        && !mbx_cache_cargo::cargo_arguments(args).iter().any(|arg| {
            matches!(arg.as_str(), "--config" | "--color" | "--timings")
                || arg.starts_with("--config=")
                || arg.starts_with("--color=")
                || arg.starts_with("--timings=")
        })
        && launch::load_invocation_config(cwd, args, env).is_ok_and(|config| {
            config.term.verbose != Some(true)
                && matches!(
                    config.term.progress.when,
                    None | Some(cargo_config2::When::Auto)
                )
        })
}

pub(in crate::cli) fn run(
    cargo: &OsStr,
    cwd: &Path,
    args: &[String],
    expanded: &[String],
    mut env: BTreeMap<String, String>,
    host: Option<&Activity>,
    stats: impl Fn() -> AgentStats,
) -> Result<ExitCode> {
    if should_preserve_terminal_color(cwd, expanded, &env) {
        env.insert("CARGO_TERM_COLOR".into(), "always".into());
    }
    env.insert("CARGO_TERM_PROGRESS_WHEN".into(), "always".into());
    env.insert("CARGO_TERM_PROGRESS_WIDTH".into(), "160".into());
    // Like the interactive display, restore presentation overrides before
    // a nested Cargo invocation launches an application.
    launch::record_overlay(&mut env)?;
    let start = Instant::now();
    let mut build = Build::default();
    let mut targets = targets::Targets::new();
    let mut estimate = estimate::Estimate::new(cwd, expanded);
    let mut output = io::stderr();
    let mut next = Duration::ZERO;
    let mut next_log = cadence(Duration::ZERO);
    let mut next_probe = Duration::from_secs(1);
    let mut last_count = None;
    let mut milestone = None;
    let logs = host.is_none() || log_mode();
    let status = stream_stderr(cargo, args, env, None, |pid, bytes| {
        let now = start.elapsed();
        build.feed(bytes, now, &mut output);
        if now < next {
            return;
        }
        next = now + Duration::from_millis(250);
        if now >= next_probe {
            next_probe = now + Duration::from_secs(1);
            build.observe_linker(super::linker::running(pid), now);
        }
        build.eta = build.count.and_then(|count| estimate.update(count, now));
        let link_time = build.linking.map(|since| now - since);
        let quarter = build
            .count
            .map(|(done, total)| done.saturating_mul(4) / total);
        let report = logs
            && build.at_line_boundary()
            && (now >= next_log || quarter > milestone || build.pending_link);
        if host.is_none() && !report {
            return;
        }
        let stats = stats();
        if let Some(job) = host {
            if build.count != last_count {
                build.progress(job);
                last_count = build.count;
            }
            targets.sample(job, &build, now);
            let mut detail = format!(
                "{} hits · {} misses",
                stats.hits,
                session::cache_misses(&stats)
            );
            if let Some(time) = link_time {
                detail = format!("{} · {detail}", timed("linking", time));
            } else if let Some(since) = build.active.values().min() {
                detail = format!("{} active · {detail}", build.active.len());
                if now - *since >= Duration::from_secs(2) {
                    detail.push_str(&format!(" · longest {}", format_clock(now - *since)));
                }
            }
            let mut counters = metrics(&stats);
            if let Some(eta) = build.eta {
                detail = format!("~{} left · {detail}", format_clock(eta));
                counters.insert("eta_s".into(), eta.as_secs());
            }
            let saved = Duration::from_nanos(stats.avoided_compiler_duration_ns);
            if saved.as_secs() > 0 {
                detail.push_str(&format!(" · {} saved", format_clock(saved)));
            }
            let _ = job.report(&detail, counters);
        }
        if report {
            crate::logging::note(&build.line(None, now, link_time, &stats));
            milestone = quarter;
            next_log = now + cadence(now);
        }
    });
    build.flush_tail(&mut output, logs);
    let success = matches!(status, Ok(code) if code == ExitCode::SUCCESS);
    targets.finish(success);
    if success {
        let _ = estimate.save(start.elapsed());
    }
    if let Some((_, total)) = build.count
        && success
    {
        build.count = Some((total, total));
        build.active.clear();
    }
    if let Some(host) = host
        && last_count != build.count
    {
        build.progress(host);
    }
    if logs {
        let outcome = if success { "finished" } else { "failed" };
        crate::logging::note(&build.line(Some(outcome), start.elapsed(), None, &stats()));
    }
    status
}

fn timed(label: &str, duration: Duration) -> String {
    if duration.as_secs() == 0 {
        label.to_owned()
    } else {
        format!("{label} {}", format_clock(duration))
    }
}

#[derive(Default)]
struct Build {
    eta: Option<Duration>,
    pending: Vec<u8>,
    passthrough: bool,
    last_read: Duration,
    linking: Option<Duration>,
    pending_link: bool,
    count: Option<(usize, usize)>,
    active: BTreeMap<String, Duration>,
}

impl Build {
    // Never split a prompt or a diagnostic with a progress or summary line.
    fn at_line_boundary(&self) -> bool {
        self.pending.is_empty() && !self.passthrough
    }

    fn observe_linker(&mut self, running: bool, now: Duration) {
        // Remember a transition even if the linker exits before the next
        // safe opportunity to write a line.
        self.pending_link |= running && self.linking.is_none();
        self.linking = running.then(|| self.linking.unwrap_or(now));
    }

    fn flush_tail(&mut self, output: &mut impl Write, logs: bool) {
        let _ = output.write_all(&self.pending);
        if logs && !self.at_line_boundary() {
            let _ = output.write_all(b"\n");
        }
        self.pending.clear();
        self.passthrough = false;
    }

    fn progress(&self, job: &Activity) {
        // CLX 4.2 exposes the activity ID through its child environment.
        if let Some((done, total)) = self.count
            && let Some(env) = job.child_env()
            && let Some((_, id)) = env.iter().find(|(name, _)| *name == "CLX_PARENT_ID")
        {
            let _ = clx_protocol::send(&serde_json::json!({
                "event":"progress", "id":id, "done":done, "total":total
            }));
        }
    }

    fn line(
        &mut self,
        outcome: Option<&str>,
        now: Duration,
        linking: Option<Duration>,
        stats: &AgentStats,
    ) -> String {
        let mut line = String::from("mbx[build]: ");
        if let Some(outcome) = outcome {
            line.push_str(outcome);
            line.push_str(" · ");
        }
        if let Some((done, total)) = self.count {
            line.push_str(&format!(
                "{done}/{total} ({}%) · ",
                done.saturating_mul(100) / total
            ));
        }
        line.push_str(&format_clock(now));
        if outcome.is_none()
            && let Some(eta) = self.eta
        {
            line.push_str(&format!(" · ~{} left", format_clock(eta)));
        }
        if let Some(time) = linking {
            line.push_str(&format!(" · {}", timed("linking", time)));
        } else if self.pending_link {
            line.push_str(" · linking observed");
        }
        self.pending_link = false;
        let mut active: Vec<_> = self.active.iter().collect();
        active.sort_by_key(|(_, start)| **start);
        for (name, start) in active.into_iter().take(3) {
            line.push_str(&format!(" · {}", timed(name, now - *start)));
        }
        line.push_str(&format!(
            " · {} hits, {} misses",
            stats.hits,
            session::cache_misses(stats)
        ));
        line
    }

    fn feed(&mut self, bytes: &[u8], now: Duration, out: &mut impl Write) {
        // A wrapper can be waiting for input without ever writing a newline.
        // Let split Cargo frames coalesce briefly, then stream the rest of a
        // partial line verbatim so a later status-like suffix cannot eat it.
        if bytes.is_empty() {
            if !self.pending.is_empty() && now - self.last_read >= Duration::from_millis(100) {
                let _ = out.write_all(&self.pending);
                let _ = out.flush();
                self.pending.clear();
                self.passthrough = true;
            }
            return;
        }
        self.last_read = now;
        for piece in bytes.split_inclusive(|c| matches!(c, b'\r' | b'\n')) {
            let end = matches!(piece.last(), Some(b'\r' | b'\n'));
            if self.passthrough || self.pending.len() + piece.len() > MAX_SCAN_LINE_BYTES {
                let _ = out.write_all(&self.pending);
                self.pending.clear();
                let _ = out.write_all(piece);
                self.passthrough = !end;
                continue;
            }
            self.pending.extend_from_slice(piece);
            if end {
                let line = &self.pending[..self.pending.len() - 1];
                let status = std::str::from_utf8(line).ok().map(pretty::strip_ansi);
                if !status.is_some_and(|s| self.status(&s, now, piece.last() == Some(&b'\r'))) {
                    let _ = out.write_all(&self.pending);
                }
                self.pending.clear();
            }
        }
    }

    fn status(&mut self, line: &str, now: Duration, redraw: bool) -> bool {
        if let Some((done, total, tail)) = pretty::cargo_units(line) {
            self.count = Some((done, total));
            // Cargo truncates this list to fit the display. Track only
            // continuously visible names, never infer that a crate finished.
            self.active = tail
                .split(", ")
                .filter(|name| {
                    !name.is_empty()
                        && name.len() <= 80
                        && name
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || b"-_()".contains(&c))
                })
                .map(|name| {
                    (
                        name.to_owned(),
                        self.active.get(name).copied().unwrap_or(now),
                    )
                })
                .collect();
            return true;
        }
        pretty::cargo_package(line).is_some()
            || (line.starts_with("    Finished `") && line.contains(" target(s) in "))
            || (redraw
                && (line.starts_with(" Downloading ")
                    || line.starts_with("    Cleaning [")
                    || (!line.is_empty() && line.trim().is_empty())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_redraws_coalesce_across_reads_without_eating_diagnostics() {
        let mut build = Build::default();
        let mut out = Vec::new();
        let stream = b"   \x1b[1;32mCompiling\x1b[0m demo v1.0.0 (/private)\n    Building [=> ] 4/9: foo, demo(bin)\r\x1b[31merror: oops\x1b[0m\r\n    Checking foo v1.1.0\n    Building [==>] 12/9:\r   Compiling a poem\nbad\xff\n";
        for byte in stream {
            build.feed(&[*byte], Duration::from_secs(3), &mut out);
        }
        assert_eq!(out, b"\x1b[31merror: oops\x1b[0m\r\n    Building [==>] 12/9:\r   Compiling a poem\nbad\xff\n");
        assert_eq!(build.count, Some((4, 9)));
        build.feed(
            b"    Building [==>] 8/9: demo(bin), bar\r",
            Duration::from_secs(6),
            &mut out,
        );
        let line = build.line(
            None,
            Duration::from_secs(12),
            Some(Duration::from_secs(2)),
            &AgentStats::default(),
        );
        assert!(line.contains("8/9 (88%)"), "{line}");
        assert!(
            line.contains("linking 2s · demo(bin) 9s · bar 6s"),
            "{line}"
        );
        assert!(!line.contains("foo"));
    }

    #[test]
    fn idle_ticks_reveal_prompts_and_short_pauses_preserve_cargo_redraws() {
        let mut build = Build::default();
        let mut out = Vec::new();
        build.feed(b"    Buil", Duration::ZERO, &mut out);
        build.feed(b"", Duration::from_millis(20), &mut out);
        build.feed(
            b"ding [==> ] 2/3: lib\rPassword: ",
            Duration::from_millis(30),
            &mut out,
        );
        assert!(out.is_empty());
        assert_eq!(build.count, Some((2, 3)));
        assert!(!build.at_line_boundary());
        build.feed(b"", Duration::from_millis(150), &mut out);
        assert_eq!(out, b"Password: ");
        assert!(!build.at_line_boundary());
        build.feed(
            b"   Compiling a v1.0.0\n   Compiling b v1.0.0\n",
            Duration::from_millis(160),
            &mut out,
        );
        assert!(build.at_line_boundary());
        assert_eq!(out, b"Password:    Compiling a v1.0.0\n");
    }

    #[test]
    fn linking_during_a_partial_line_survives_until_the_next_report() {
        for flush in [false, true] {
            let mut build = Build::default();
            let mut out = Vec::new();
            build.feed(b"error: no newline", Duration::ZERO, &mut out);
            build.observe_linker(true, Duration::from_secs(1));
            if flush {
                build.feed(b"", Duration::from_secs(1), &mut out);
            }
            build.observe_linker(false, Duration::from_secs(2));
            assert!(build.pending_link && !build.at_line_boundary());
            build.flush_tail(&mut out, true);
            assert_eq!(out, b"error: no newline\n");
            assert!(build.at_line_boundary());
            let line = build.line(
                Some("failed"),
                Duration::from_secs(2),
                None,
                &AgentStats::default(),
            );
            assert!(line.contains("linking observed"));
            assert!(!build.pending_link);
        }
    }

    #[test]
    fn overlong_diagnostics_are_streamed_without_parsing_a_status_like_suffix() {
        let mut build = Build::default();
        let mut out = Vec::new();
        let mut data = vec![b'a'; MAX_SCAN_LINE_BYTES + 1];
        data.extend_from_slice(b"   Compiling demo v1.2.3\n");
        for part in data.chunks(5) {
            build.feed(part, Duration::ZERO, &mut out);
        }
        assert_eq!(data, out);
        assert_eq!(build.count, None);
    }
}

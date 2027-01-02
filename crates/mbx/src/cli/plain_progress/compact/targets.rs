//! A row represents a time interval in Cargo's visible list. Disappearing
//! from a truncated list is not proof of successful compilation.
use super::*;
use clx_protocol::Completion;
use serde_json::json;
#[derive(Default)]
pub(super) struct Targets {
    shown: BTreeMap<String, String>,
    serial: usize,
    names: bool,
}
impl Targets {
    pub fn new() -> Self {
        Self {
            names: std::env::var("MBX_CLX_TARGETS").as_deref() == Ok("1"),
            ..Self::default()
        }
    }
    pub fn sample(&mut self, job: &Activity, build: &Build, now: Duration) {
        let Some(env) = job.child_env() else { return };
        let Some((_, parent)) = env.iter().find(|(k, _)| *k == "CLX_PARENT_ID") else {
            return;
        };
        let mut visible = build
            .active
            .iter()
            .filter(|(_, since)| now.saturating_sub(**since) >= Duration::from_secs(1))
            .collect::<Vec<_>>();
        visible.sort_by_key(|(_, start)| **start);
        visible.truncate(3);
        let mut rows = visible
            .into_iter()
            .map(|(name, t)| (name.as_str(), *t))
            .collect::<Vec<_>>();
        if let Some(t) = build.linking {
            rows.push(("", t));
        }
        self.close_missing(&rows, close);
        for (name, since) in rows {
            if !self.shown.contains_key(name) {
                // Bound activity history even for a long workspace build.
                if self.serial >= 128 {
                    continue;
                }
                self.serial += 1;
                let id = format!("{parent}.t{}", self.serial);
                let label = if name.is_empty() {
                    "Linking".to_owned()
                } else if self.names {
                    format!("Compiling {name}")
                } else {
                    format!("Cargo target #{}", self.serial)
                };
                if clx_protocol::send(
                    &json!({"event":"start","parent":parent,"id":id,"label":label}),
                )
                .is_err()
                {
                    continue;
                }
                self.shown.insert(name.to_owned(), id);
            }
            let id = &self.shown[name];
            let _ = clx_protocol::send(
                &json!({"event":"message","id":id,"message":format_clock(now.saturating_sub(since))}),
            );
        }
    }
    fn close_missing(&mut self, rows: &[(&str, Duration)], mut emit: impl FnMut(&str, Completion)) {
        self.shown.retain(|name, id| {
            if rows.iter().any(|(key, _)| name == key) {
                return true;
            }
            // Cargo may simply have truncated the list. Skip grading this
            // observation and leave the command's outcome to the parent.
            emit(id, Completion::Skipped);
            false
        });
    }

    pub fn finish(&mut self, success: bool) {
        let result = if success {
            Completion::Success
        } else {
            Completion::Cancelled
        };
        for id in self.shown.values() {
            close(id, result);
        }
        self.shown.clear();
    }
}

fn close(id: &str, result: Completion) {
    if result == Completion::Skipped {
        let _ = clx_protocol::send(&json!({
            "event":"message", "id":id, "message":"no longer visible · outcome unknown"
        }));
    }
    let _ = clx_protocol::send(&json!({
        "event":"finish","id":id,
        "outcome":if result.is_success() {"success"} else {"failure"},
        "result":result
    }));
}

#[test]
fn truncated_targets_are_not_reported_as_successes_before_a_failure() {
    let mut targets = Targets::default();
    targets.shown.insert("first".into(), "target1".into());
    targets.shown.insert(String::new(), "link".into());
    let mut seen = vec![];
    targets.close_missing(&[("second", Duration::ZERO)], |id, result| {
        seen.push((id.to_owned(), result))
    });
    assert!(targets.shown.is_empty());
    targets.finish(false);
    assert_eq!(
        seen,
        [
            ("link".to_owned(), Completion::Skipped),
            ("target1".to_owned(), Completion::Skipped)
        ]
    );
}

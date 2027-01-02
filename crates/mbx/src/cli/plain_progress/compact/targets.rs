//! A row represents a time interval in Cargo's visible list. Disappearing
//! from a truncated list is not proof of successful compilation.
use super::*;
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
        self.shown.retain(|name, id| {
            if rows.iter().any(|(key, _)| name == key) {
                return true;
            }
            close(id, true);
            false
        });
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
    pub fn finish(&mut self, success: bool) {
        for id in self.shown.values() {
            close(id, success);
        }
        self.shown.clear();
    }
}
fn close(id: &str, success: bool) {
    let _ = clx_protocol::send(
        &json!({"event":"finish","id":id,"outcome":if success{"success"}else{"failure"},"result":if success{"success"}else{"cancelled"}}),
    );
}

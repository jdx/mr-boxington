//! Store only a bounded set of numeric build curves, never paths or arguments.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};
type Curve = [u64; 11];
pub(super) struct Estimate {
    file: Option<PathBuf>,
    history: Vec<Curve>,
    curve: Curve,
    sampled: usize,
    total: usize,
}

impl Estimate {
    pub fn new(cwd: &Path, args: &[String]) -> Self {
        let mut hash = blake3::Hasher::new();
        for key in std::iter::once(cwd.as_os_str().as_encoded_bytes())
            .chain(args.iter().map(|s| s.as_bytes()))
        {
            hash.update(key);
            hash.update(&[0]);
        }
        let file = mbx_cache_cargo::cache_root()
            .filter(|p| p.is_absolute())
            .map(|p| {
                p.join("build-times")
                    .join(hash.finalize().to_hex().as_str())
            });
        Self {
            file,
            history: vec![],
            curve: [0; 11],
            sampled: 0,
            total: 0,
        }
    }

    pub fn update(&mut self, (done, total): (usize, usize), now: Duration) -> Option<Duration> {
        if total == 0 || done > total {
            return None;
        }
        if self.total != total {
            self.total = total;
            self.sampled = 0;
            self.history = self
                .file
                .as_ref()
                .and_then(|path| {
                    let mut data = vec![];
                    std::fs::File::open(path)
                        .ok()?
                        .take(4096)
                        .read_to_end(&mut data)
                        .ok()?;
                    let (units, rows): (usize, Vec<Curve>) = serde_json::from_slice(&data).ok()?;
                    (units == total && rows.len() <= 5).then_some(rows)
                })
                .unwrap_or_default();
        }
        let bucket = done.saturating_mul(10) / total;
        while self.sampled <= bucket {
            self.curve[self.sampled] = now.as_secs();
            self.sampled += 1;
        }
        if self.history.len() < 2 || bucket == 10 {
            return None;
        }
        let mut remaining = self
            .history
            .iter()
            .map(|row| row[10].saturating_sub(row[bucket]))
            .collect::<Vec<_>>();
        remaining.sort_unstable();
        let seconds = remaining[remaining.len() / 2]
            .saturating_sub(now.as_secs().saturating_sub(self.curve[bucket]));
        (3..=86400)
            .contains(&seconds)
            .then(|| Duration::from_secs(seconds))
    }

    pub fn save(&mut self, now: Duration) -> Option<()> {
        if self.total == 0 || now.as_secs() < 3 {
            return None;
        }
        self.update((self.total, self.total), now);
        self.curve[10] = now.as_secs();
        self.history.insert(0, self.curve);
        self.history.truncate(5);
        let file = self.file.as_ref()?;
        let dir = file.parent()?;
        std::fs::create_dir_all(dir).ok()?;
        let mut temp = tempfile::NamedTempFile::new_in(dir).ok()?;
        temp.write_all(&serde_json::to_vec(&(self.total, &self.history)).ok()?)
            .ok()?;
        temp.persist(file).ok()?;
        Some(())
    }
}

#[test]
fn estimates_use_matching_builds_and_expire() {
    let dir = tempfile::tempdir().unwrap();
    let new = || Estimate {
        file: Some(dir.path().join("times")),
        history: vec![],
        curve: [0; 11],
        sampled: 0,
        total: 0,
    };
    for _ in 0..2 {
        let mut e = new();
        assert_eq!(e.update((7, 10), Duration::from_secs(9)), None);
        e.save(Duration::from_secs(22)).unwrap();
    }
    let mut e = new();
    assert_eq!(
        e.update((7, 10), Duration::from_secs(8)),
        Some(Duration::from_secs(13))
    );
    assert_eq!(e.update((7, 10), Duration::from_secs(24)), None);
    assert_eq!(e.update((7, 12), Duration::from_secs(24)), None);
}

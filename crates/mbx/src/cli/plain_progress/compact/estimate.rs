//! Store only a bounded set of numeric build curves, never paths or arguments.
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
type Curve = [u64; 11];
pub(super) struct Estimate {
    file: Option<PathBuf>,
    key: [u8; 32],
    history: Vec<Curve>,
    curve: Curve,
    sampled: usize,
    total: usize,
}

impl Estimate {
    pub fn new(cwd: &Path, args: &[String]) -> Self {
        Self::with_root(cwd, args, mbx_cache_cargo::cache_root())
    }

    fn with_root(cwd: &Path, args: &[String], root: Option<PathBuf>) -> Self {
        let mut hash = blake3::Hasher::new();
        for key in std::iter::once(cwd.as_os_str().as_encoded_bytes())
            .chain(args.iter().map(|s| s.as_bytes()))
        {
            hash.update(key);
            hash.update(&[0]);
        }
        let key = *hash.finalize().as_bytes();
        // Direct-mapped cache. A collision evicts one key, never borrows
        // another invocation's timings, and caps storage at 256 files.
        let file = root
            .filter(|p| !p.as_os_str().is_empty())
            .and_then(|p| std::path::absolute(p).ok())
            .map(|p| p.join("build-times").join(format!("{:02x}", key[0])));
        Self {
            file,
            key,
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
                    let (key, units, rows): ([u8; 32], usize, Vec<Curve>) =
                        serde_json::from_slice(&data).ok()?;
                    (key == self.key && units == total && rows.len() <= 5).then_some(rows)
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
        let data = serde_json::to_vec(&(self.key, self.total, &self.history)).ok()?;
        crate::util::write_atomic_shared(file, &data).ok()?;
        Some(())
    }
}

#[test]
fn estimates_use_matching_builds_and_expire() {
    let dir = tempfile::tempdir().unwrap();
    let relative = Estimate::with_root(dir.path(), &[], Some("cache".into()));
    assert_eq!(
        relative.file.unwrap().parent().unwrap(),
        std::env::current_dir().unwrap().join("cache/build-times")
    );
    let new = || Estimate::with_root(dir.path(), &[], Some(dir.path().join("cache")));
    let file = new().file.unwrap();
    assert_eq!(file.parent().unwrap(), dir.path().join("cache/build-times"));
    assert_eq!(file.file_name().unwrap().len(), 2);
    for _ in 0..2 {
        let mut e = new();
        assert_eq!(e.update((7, 10), Duration::from_secs(9)), None);
        e.save(Duration::from_secs(22)).unwrap();
    }
    let mut collision = new();
    collision.key[1] ^= 1;
    assert_eq!(collision.update((7, 10), Duration::from_secs(8)), None);
    let mut e = new();
    assert_eq!(
        e.update((7, 10), Duration::from_secs(8)),
        Some(Duration::from_secs(13))
    );
    assert_eq!(e.update((7, 10), Duration::from_secs(24)), None);
    assert_eq!(e.update((7, 12), Duration::from_secs(24)), None);
}

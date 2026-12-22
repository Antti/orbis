use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    task::Poll,
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_millis(350);
const MAX_PROBES: usize = 2;

struct Probe {
    path: PathBuf,
    deadline: Instant,
    is_dir: OnceLock<bool>,
}

/// A timeout only ends the wait. Keep each slot until the OS call returns, even
/// if every caller has moved on. Completed results are never cached for reuse.
#[derive(Default)]
pub(super) struct Lookups {
    active: Vec<Arc<Probe>>,
}

impl Lookups {
    pub(super) fn check<const N: usize>(&mut self, paths: [Option<&Path>; N]) -> FolderCheck {
        self.active.retain(|probe| probe.is_dir.get().is_none());
        FolderCheck(
            paths
                .into_iter()
                .flatten()
                .filter_map(|path| self.probe(path, Path::is_dir))
                .collect(),
        )
    }

    fn probe(
        &mut self,
        path: &Path,
        test: impl FnOnce(&Path) -> bool + Send + 'static,
    ) -> Option<Arc<Probe>> {
        if let Some(existing) = self.active.iter().find(|probe| probe.path == path) {
            return Some(existing.clone());
        }
        if self.active.len() == MAX_PROBES {
            return None;
        }

        let probe = Arc::new(Probe {
            path: path.to_owned(),
            deadline: Instant::now() + TIMEOUT,
            is_dir: OnceLock::new(),
        });
        let worker = probe.clone();
        std::thread::Builder::new()
            .name("orbis-folder".into())
            .spawn(move || {
                let valid = test(&worker.path);
                let _ = worker.is_dir.set(valid && Instant::now() < worker.deadline);
            })
            .ok()?;
        self.active.push(probe.clone());
        Some(probe)
    }
}

/// Check hints concurrently, but respect the caller's preference order.
pub(in crate::app) struct FolderCheck(Vec<Arc<Probe>>);

impl FolderCheck {
    pub(in crate::app) fn poll(&self) -> Poll<Option<PathBuf>> {
        self.poll_at(Instant::now())
    }

    fn poll_at(&self, now: Instant) -> Poll<Option<PathBuf>> {
        for probe in &self.0 {
            match probe.is_dir.get() {
                Some(true) => return Poll::Ready(Some(probe.path.clone())),
                None if now < probe.deadline => return Poll::Pending,
                _ => {}
            }
        }
        Poll::Ready(None)
    }
}

#[cfg(test)]
impl FolderCheck {
    pub(super) fn pending(path: &Path, deadline: Instant) -> Self {
        Self(vec![Arc::new(Probe {
            path: path.to_owned(),
            deadline,
            is_dir: OnceLock::new(),
        })])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn block(lookups: &mut Lookups, path: &Path) -> (Arc<Probe>, mpsc::Sender<()>) {
        let (release, wait) = mpsc::channel();
        let probe = lookups.probe(path, move |_| wait.recv().is_ok()).unwrap();
        (probe, release)
    }

    #[test]
    fn retries_share_blocked_workers_and_capacity_returns_when_the_os_responds() {
        let mut lookups = Lookups::default();
        let a = Path::new("a");
        let b = Path::new("b");
        let (first, release_first) = block(&mut lookups, a);
        let (second, release_second) = block(&mut lookups, b);
        let temp = tempfile::tempdir().unwrap();
        for _ in 0..100 {
            let retry = lookups.check([Some(a), Some(b)]);
            assert!(Arc::ptr_eq(&first, &retry.0[0]));
            assert!(Arc::ptr_eq(&second, &retry.0[1]));
            assert_eq!(retry.poll_at(second.deadline), Poll::Ready(None));
        }
        assert_eq!(lookups.check([Some(temp.path())]).poll(), Poll::Ready(None));

        release_first.send(()).unwrap();
        first.is_dir.wait();
        let next = lookups.check([Some(temp.path())]);
        assert!(*next.0[0].is_dir.wait());
        assert_eq!(next.poll(), Poll::Ready(Some(temp.path().to_owned())));
        release_second.send(()).unwrap();
        second.is_dir.wait();
    }

    #[test]
    fn a_slow_preference_does_not_block_the_fallback_or_change_the_priority_order() {
        let temp = tempfile::tempdir().unwrap();
        let mut lookups = Lookups::default();
        let preferred = Path::new("preferred");
        let (first, release) = block(&mut lookups, preferred);
        let check = lookups.check([Some(preferred), Some(temp.path())]);
        assert!(*check.0[1].is_dir.wait());
        assert_eq!(check.poll_at(first.deadline - TIMEOUT), Poll::Pending);
        assert_eq!(
            check.poll_at(first.deadline),
            Poll::Ready(Some(temp.path().to_owned()))
        );
        release.send(()).unwrap();
        first.is_dir.wait();
    }
}

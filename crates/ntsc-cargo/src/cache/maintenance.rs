use std::fs::{self, File, TryLockError};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use super::{CacheRoot, LAST_USE_MARKER};

const DAY: Duration = Duration::from_secs(24 * 60 * 60);
const BUILD_BUDGET: u64 = 500 * 1024 * 1024;

/// Keep the archives alive until the final native link has finished.
pub struct BuildGuard<'a> {
    cache: &'a CacheRoot,
    lock: File,
}

impl CacheRoot {
    pub fn lock_builds(&self) -> io::Result<BuildGuard<'_>> {
        let lock = self.maintenance_lock()?;
        lock.lock_shared()?;
        Ok(BuildGuard { cache: self, lock })
    }

    pub(super) fn maintenance_lock(&self) -> io::Result<File> {
        fs::create_dir_all(self.path())?;
        File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.path().join(".build-lock"))
    }
}

impl BuildGuard<'_> {
    pub fn finish(self) -> io::Result<()> {
        self.lock.unlock()?;
        match self.lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error),
        }
        let marker = self.cache.path().join(".last-maintenance");
        let now = SystemTime::now();
        if marker.try_exists()? {
            let metadata = marker.symlink_metadata()?;
            if !metadata.is_file() || age(now, metadata.modified()?) < DAY {
                return Ok(());
            }
        }
        prune(&self.cache.build_dir(), now, BUILD_BUDGET)?;
        fs::write(marker, [])
    }
}

fn age(now: SystemTime, modified: SystemTime) -> Duration {
    now.duration_since(modified).unwrap_or_default()
}

fn prune(builds: &Path, now: SystemTime, budget: u64) -> io::Result<()> {
    if !builds.try_exists()? || !builds.symlink_metadata()?.is_dir() {
        return Ok(());
    }
    let mut candidates = Vec::new();
    let mut usage = DiskUsage::default();
    let mut total = 0u64;
    for group in fs::read_dir(builds)? {
        let group = group?;
        if !group.file_type()?.is_dir() {
            continue;
        }
        for entry in fs::read_dir(group.path())? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let hashed = name
                .split('-')
                .any(|part| part.len() == 16 && part.bytes().all(|b| b.is_ascii_hexdigit()));
            if !hashed && group.file_name() != "shared" {
                continue;
            }
            let dir = entry.path();
            let marker = dir.join(LAST_USE_MARKER);
            if !marker.try_exists()? || !marker.symlink_metadata()?.is_file() {
                continue;
            }
            let modified = marker.metadata()?.modified()?;
            let size = usage.directory_size(&dir)?;
            total = total.saturating_add(size);
            if age(now, modified) >= DAY {
                candidates.push((modified, dir, size));
            }
        }
    }
    candidates.sort_unstable();
    for (modified, dir, size) in candidates {
        if total <= budget && age(now, modified) < 90 * DAY {
            break;
        }
        fs::remove_dir_all(dir)?;
        total = total.saturating_sub(size);
    }
    Ok(())
}

#[derive(Default)]
struct DiskUsage {
    #[cfg(unix)]
    seen: std::collections::HashSet<(u64, u64)>,
}

impl DiskUsage {
    fn directory_size(&mut self, dir: &Path) -> io::Result<u64> {
        let mut bytes = 0u64;
        let mut pending = vec![dir.to_path_buf()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let metadata = entry.metadata()?;
                if metadata.is_dir() {
                    pending.push(entry.path());
                } else if metadata.is_file() {
                    // Cargo hard-links final archives from deps/ into the profile root.
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::MetadataExt;
                        if metadata.nlink() > 1
                            && !self.seen.insert((metadata.dev(), metadata.ino()))
                        {
                            continue;
                        }
                    }
                    bytes = bytes.saturating_add(metadata.len());
                }
            }
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::touch_last_use;

    #[test]
    fn cleanup_respects_builds_and_removes_only_cold_marked_artifacts() {
        let root = CacheRoot::at(
            std::env::temp_dir().join(format!("ntsc_auto_gc_{}", std::process::id())),
        );
        root.ensure_layout().unwrap();
        let builds = root.build_dir();
        let now = SystemTime::now();
        let make = |name: &str, days| {
            let dir = builds
                .join("bundle")
                .join(format!("{name}-0123456789abcdef-bundle"));
            touch_last_use(&dir).unwrap();
            let marker = dir.join(LAST_USE_MARKER);
            File::options()
                .write(true)
                .open(marker)
                .unwrap()
                .set_modified(now - DAY * days)
                .unwrap();
            fs::write(dir.join("lib.a"), [0; 100]).unwrap();
            dir
        };
        let shared = root.shared_build_dir();
        touch_last_use(&shared).unwrap();
        let active = make("active", 0);
        #[cfg(unix)]
        fs::hard_link(active.join("lib.a"), shared.join("alias.a")).unwrap();
        let old = make("old", 3);
        let older = make("older", 4);
        let expired = make("expired", 91);
        let unknown = builds.join("bundle/unmarked-0123456789abcdef");
        fs::create_dir_all(&unknown).unwrap();
        let unrecognized = builds.join("bundle/unrecognized");
        touch_last_use(&unrecognized).unwrap();
        let guard = root.lock_builds().unwrap();
        root.lock_builds().unwrap().finish().unwrap();
        assert!(expired.exists());
        guard.finish().unwrap();
        assert!(!expired.exists());
        assert!(older.exists());
        prune(&builds, now, 250).unwrap();
        assert!(!older.exists());
        assert!(old.exists());
        prune(&builds, now, 0).unwrap();
        assert!(!old.exists());
        assert!(active.exists());
        assert!(shared.exists());
        assert!(unknown.exists());
        prune(&builds, now + 100 * DAY, 0).unwrap();
        assert!(unrecognized.exists());
        assert!(!shared.exists());
        fs::remove_dir_all(root.path()).unwrap();
    }
}

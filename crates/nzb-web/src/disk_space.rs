//! Free and total space of the volume holding a path, and the low disk space
//! check built on it.
//!
//! A failed query is an error, never "0 bytes free": callers must be able to
//! tell a full disk from one whose free space is unknown.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use parking_lot::Mutex;
use tracing::{info, warn};

/// Free (available to this user) and total bytes of the volume holding `path`.
///
/// `path` need not exist yet: the nearest existing ancestor directory is
/// queried instead.
pub fn disk_space(path: &Path) -> io::Result<(u64, u64)> {
    #[cfg(test)]
    if let Some(result) = test_probe::query(path) {
        return result;
    }
    let dir = nearest_existing_dir(path).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "neither the path nor any parent directory exists",
        )
    })?;
    query_volume(dir)
}

/// Free bytes of the volume holding `path`, or `None` when unknown.
pub(crate) fn get_disk_free(path: &Path) -> Option<u64> {
    disk_space(path).ok().map(|(free, _)| free)
}

/// Outcome of comparing a set of volumes with the free-space threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SpaceCheck {
    /// Every volume has room, or the check is turned off.
    Enough,
    /// At least one volume is known to be below the threshold.
    Low,
    /// No volume is known to be low, but at least one could not be queried.
    Unknown,
}

/// Compare every volume in `paths` with `threshold` (0 turns the check off).
/// A volume that cannot be queried is logged.
pub(crate) fn check_disk_space(threshold: u64, paths: &[&Path]) -> SpaceCheck {
    let mut outcome = SpaceCheck::Enough;
    if threshold == 0 {
        return outcome;
    }
    for path in paths {
        let space = disk_space(path);
        log_query_outcome(path, &space);
        match space {
            Ok((free, _)) if free < threshold => return SpaceCheck::Low,
            Ok(_) => {}
            Err(_) => outcome = SpaceCheck::Unknown,
        }
    }
    outcome
}

/// Whether no volume in `paths` is known to have less than `threshold` bytes
/// free. A volume that cannot be queried does not count as full.
pub(crate) fn disk_space_available(threshold: u64, paths: &[&Path]) -> bool {
    check_disk_space(threshold, paths) != SpaceCheck::Low
}

/// Report a failing query once per path, and once more when it recovers, so
/// the periodic guard does not repeat the same warning on every tick.
fn log_query_outcome(path: &Path, space: &io::Result<(u64, u64)>) {
    static FAILING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    match space {
        Ok(_) => {
            if FAILING.lock().remove(path) {
                info!(path = %path.display(), "Free disk space can be read again");
            }
        }
        Err(error) => {
            if FAILING.lock().insert(path.to_path_buf()) {
                warn!(
                    path = %path.display(),
                    %error,
                    "Could not read free disk space; the low disk space check is skipped for this path"
                );
            }
        }
    }
}

fn nearest_existing_dir(path: &Path) -> Option<&Path> {
    path.ancestors()
        // A relative path ends in "", which stands for the working directory.
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            }
        })
        .find(|dir| dir.is_dir())
}

#[cfg(unix)]
fn query_volume(dir: &Path) -> io::Result<(u64, u64)> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(dir.as_os_str().as_bytes())?;
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is NUL-terminated and `stat` is valid for writes.
    if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: statvfs succeeded, so it filled in `stat`.
    let stat = unsafe { stat.assume_init() };
    #[expect(
        clippy::unnecessary_cast,
        reason = "statvfs fields are u32 on macOS and u64 on Linux, so widening to u64 is load-bearing on one platform and a no-op clippy flags on the other"
    )]
    let space = (
        stat.f_bavail as u64 * stat.f_frsize as u64,
        stat.f_blocks as u64 * stat.f_frsize as u64,
    );
    Ok(space)
}

#[cfg(windows)]
fn query_volume(dir: &Path) -> io::Result<(u64, u64)> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }

    /// Longest path, NUL included, the API takes without a `\\?\` prefix.
    const MAX_PATH: usize = 260;

    fn to_wide(dir: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = dir.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "path contains a NUL character",
            ));
        }
        // UNC paths are only accepted with a trailing backslash.
        if !matches!(wide.last(), Some(&last) if last == u16::from(b'\\') || last == u16::from(b'/'))
        {
            wide.push(u16::from(b'\\'));
        }
        wide.push(0);
        Ok(wide)
    }

    let mut wide = to_wide(dir)?;
    if wide.len() > MAX_PATH {
        // Canonical paths carry the `\\?\` prefix, which lifts the limit.
        wide = to_wide(&dir.canonicalize()?)?;
    }
    let (mut free, mut total) = (0u64, 0u64);
    // SAFETY: `wide` is NUL-terminated, both out-pointers are valid for writes
    // of a 64-bit ULARGE_INTEGER, and the last out-pointer may be null.
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((free, total))
}

#[cfg(not(any(unix, windows)))]
fn query_volume(_dir: &Path) -> io::Result<(u64, u64)> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Replaces the volume query on the current thread, so tests can simulate
/// full disks and failing queries.
#[cfg(test)]
pub(crate) mod test_probe {
    use std::cell::RefCell;
    use std::io;
    use std::path::Path;

    type Probe = Box<dyn Fn(&Path) -> io::Result<(u64, u64)>>;

    thread_local! {
        static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
    }

    pub(super) fn query(path: &Path) -> Option<io::Result<(u64, u64)>> {
        PROBE.with_borrow(|probe| probe.as_ref().map(|probe| probe(path)))
    }

    /// Restores the real query when dropped.
    pub(crate) struct ProbeGuard;

    impl Drop for ProbeGuard {
        fn drop(&mut self) {
            PROBE.set(None);
        }
    }

    #[must_use]
    pub(crate) fn install(probe: impl Fn(&Path) -> io::Result<(u64, u64)> + 'static) -> ProbeGuard {
        PROBE.set(Some(Box::new(probe)));
        ProbeGuard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn assert_real_space(path: &Path) {
        let (free, total) = disk_space(path).expect("disk space query");
        assert!(0 < free && free <= total, "free {free}, total {total}");
    }

    #[test]
    fn only_known_low_space_is_reported_as_low() {
        let _probe = test_probe::install(|path| match path.to_str() {
            Some("low") => Ok((GIB - 1, 100 * GIB)),
            Some("enough") => Ok((GIB, 100 * GIB)),
            _ => Err(io::Error::other("simulated query failure")),
        });
        let [low, enough, unknown] = ["low", "enough", "unknown"].map(Path::new);

        assert_eq!(check_disk_space(GIB, &[enough]), SpaceCheck::Enough);
        assert_eq!(
            check_disk_space(GIB, &[enough, unknown]),
            SpaceCheck::Unknown
        );
        assert_eq!(check_disk_space(GIB, &[unknown, low]), SpaceCheck::Low);
        assert_eq!(check_disk_space(0, &[low, unknown]), SpaceCheck::Enough);

        assert!(disk_space_available(GIB, &[enough]));
        assert!(!disk_space_available(GIB, &[enough, low]));
        assert!(disk_space_available(GIB, &[unknown, enough]));
        assert!(!disk_space_available(GIB, &[unknown, low]));
        assert!(disk_space_available(0, &[low]), "0 turns the check off");

        assert_eq!(get_disk_free(enough), Some(GIB));
        assert_eq!(get_disk_free(unknown), None);
    }

    #[test]
    fn existing_and_missing_paths_report_real_space() {
        let dir = tempfile::tempdir().unwrap();
        assert_real_space(dir.path());
        assert_real_space(&dir.path().join("not/created/yet"));
        assert_real_space(Path::new("missing-relative-directory"));
    }

    #[test]
    fn non_ascii_path_reports_real_space() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("téléchargements-ダウンロード-📦");
        std::fs::create_dir(&path).unwrap();
        assert_real_space(&path);
    }

    #[cfg(unix)]
    #[test]
    fn nul_in_path_is_an_error() {
        assert!(query_volume(Path::new("/\0")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn windows_temp_dir_reports_real_space() {
        let dir = tempfile::tempdir().unwrap();
        assert_real_space(dir.path());
        assert_real_space(&dir.path().join("missing").join("child"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_non_ascii_path_reports_real_space() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Büro-ダウンロード-📦");
        std::fs::create_dir(&path).unwrap();
        assert_real_space(&path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_longer_than_max_path_reports_real_space() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a".repeat(150)).join("b".repeat(150));
        std::fs::create_dir_all(&path).unwrap();
        assert_real_space(&path);
    }

    #[cfg(windows)]
    #[test]
    fn windows_nul_in_path_is_an_error() {
        assert!(query_volume(Path::new("C:\\\0")).is_err());
    }
}

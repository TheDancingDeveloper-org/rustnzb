use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use notify::{Event, EventKind, RecursiveMode, Watcher};
use tokio::sync::mpsc;
use tracing::{debug, error, info, warn};

use crate::nzb_archive::extract_nzbs;
use crate::queue_manager::QueueManager;

const MAX_WATCHED_NZB_BYTES: usize = 100 * 1024 * 1024;
/// Interval between the size checks that decide a dropped file is complete.
const SETTLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
/// Give up waiting for a file that never stops changing and process it anyway.
const MAX_SETTLE_WAIT: std::time::Duration = std::time::Duration::from_mins(10);
/// File name endings the watcher imports.
const WATCHED_SUFFIXES: [&str; 4] = [".nzb", ".nzb.gz", ".nzb.bz2", ".zip"];
/// Subdirectory of the watch folder that holds claimed files, each in a
/// directory of its own: `processing/<uuid>/<original name>`. The watch is not
/// recursive, so a claimed file is never picked up again and an NZB is
/// enqueued at most once even if the final move fails.
const CLAIM_DIR: &str = "processing";
/// Suffix that earlier versions gave a claimed file, next to the original.
const LEGACY_CLAIM_SUFFIX: &str = ".processing";
/// Longest file name, in bytes, that common filesystems accept.
const MAX_FILE_NAME_BYTES: usize = 255;

pub struct DirWatcher {
    watch_dir: PathBuf,
    queue_manager: Arc<QueueManager>,
}

impl DirWatcher {
    pub fn new(watch_dir: PathBuf, queue_manager: Arc<QueueManager>) -> Self {
        Self {
            watch_dir,
            queue_manager,
        }
    }

    pub async fn run(self) {
        info!(dir = %self.watch_dir.display(), "Starting directory watcher");

        // Create the watch directory if it doesn't exist
        if let Err(e) = std::fs::create_dir_all(&self.watch_dir) {
            error!(error = %e, "Failed to create watch directory");
            return;
        }

        // Process any existing .nzb files first
        self.process_existing_files().await;

        // Set up file watcher
        let (tx, mut rx) = mpsc::channel(100);

        let _watcher = {
            let tx = tx.clone();
            let mut watcher =
                notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                    if let Ok(event) = res {
                        let _ = tx.blocking_send(event);
                    }
                })
                .expect("Failed to create file watcher");

            watcher
                .watch(&self.watch_dir, RecursiveMode::NonRecursive)
                .expect("Failed to watch directory");
            watcher // keep alive
        };

        // Process events
        while let Some(event) = rx.recv().await {
            match event.kind {
                EventKind::Create(_) | EventKind::Modify(_) => {
                    for path in &event.paths {
                        if Self::is_nzb_file(path) {
                            self.process_file(path).await;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Watched names: `.nzb`, plus `.nzb.gz`, `.nzb.bz2`, and `.zip` archives
    /// of NZBs. Matching is case-sensitive, as it always has been here. The
    /// suffixes are ASCII, so a name that is not valid UTF-8 matches too.
    fn is_nzb_file(path: &Path) -> bool {
        path.file_name().is_some_and(|name| {
            let name = name.to_string_lossy();
            WATCHED_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
        })
    }

    async fn process_existing_files(&self) {
        // Before anything is claimed, so that only leftovers are reported.
        self.warn_about_leftover_claims();

        let entries = match std::fs::read_dir(&self.watch_dir) {
            Ok(e) => e,
            Err(e) => {
                warn!(error = %e, "Failed to read watch directory");
                return;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if Self::is_nzb_file(&path) {
                self.process_file(&path).await;
            }
        }
    }

    /// Log a warning for each file that an interrupted run, or a failed final
    /// move, left claimed in `processing/`, or beside the watched files by an
    /// earlier version. They may already be queued, so they are not imported.
    /// Returns the files found.
    fn warn_about_leftover_claims(&self) -> Vec<PathBuf> {
        let mut leftovers = Vec::new();

        let claim_root = self.watch_dir.join(CLAIM_DIR);
        match std::fs::read_dir(&claim_root) {
            Ok(claims) => {
                for claim in claims.flatten() {
                    let Ok(files) = std::fs::read_dir(claim.path()) else {
                        continue;
                    };
                    for file in files.flatten() {
                        let path = file.path();
                        warn!(
                            file = %path.display(),
                            "Found a claimed NZB left by an interrupted run; it may already be queued, so it is not imported again. Move it back into the watch folder to retry."
                        );
                        leftovers.push(path);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(error = %e, dir = %claim_root.display(), "Failed to check for claimed NZBs left by an interrupted run");
            }
        }

        // An unreadable watch folder is reported by the caller.
        for entry in std::fs::read_dir(&self.watch_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            if entry
                .file_name()
                .to_string_lossy()
                .ends_with(LEGACY_CLAIM_SUFFIX)
            {
                let path = entry.path();
                warn!(
                    file = %path.display(),
                    "Found a claimed NZB left by an interrupted run of an earlier version; it may already be queued, so it is not imported again. Remove the {LEGACY_CLAIM_SUFFIX} suffix from its name to retry."
                );
                leftovers.push(path);
            }
        }

        leftovers
    }

    /// Wait until `path` stops changing: its size and modification time
    /// must be identical across two checks `interval` apart. Returns `false`
    /// if the file disappeared.
    async fn wait_until_stable(path: &Path, interval: std::time::Duration) -> bool {
        let snapshot = |path: &Path| {
            std::fs::symlink_metadata(path)
                .ok()
                .map(|m| (m.len(), m.modified().ok()))
        };
        let started = tokio::time::Instant::now();
        let Some(mut previous) = snapshot(path) else {
            return false;
        };
        loop {
            tokio::time::sleep(interval).await;
            let Some(current) = snapshot(path) else {
                return false;
            };
            if current == previous {
                return true;
            }
            if started.elapsed() >= MAX_SETTLE_WAIT {
                warn!(file = %path.display(), "Watched file is still changing; processing it anyway");
                return true;
            }
            previous = current;
        }
    }

    /// Move `path` into a fresh directory under `processing/`, keeping its
    /// name, and return where it now is. Nothing can already be there, and the
    /// name does not grow past what the filesystem accepts.
    fn claim(&self, path: &Path, file_name: &OsStr) -> std::io::Result<PathBuf> {
        let claim_root = self.watch_dir.join(CLAIM_DIR);
        std::fs::create_dir_all(&claim_root)?;
        let claim_dir = claim_root.join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&claim_dir)?;
        let claimed = claim_dir.join(file_name);
        if let Err(e) = std::fs::rename(path, &claimed) {
            let _ = std::fs::remove_dir(&claim_dir);
            return Err(e);
        }
        Ok(claimed)
    }

    /// Move `from` into `<watch_dir>/<subdir>/` as `file_name`, or under a
    /// numbered name if that one is taken. Never replaces an existing file.
    fn move_into(&self, from: &Path, subdir: &str, file_name: &OsStr) -> std::io::Result<()> {
        let dir = self.watch_dir.join(subdir);
        std::fs::create_dir_all(&dir)?;
        let is_dir = std::fs::symlink_metadata(from)?.is_dir();
        let mut dest = dir.join(file_name);
        let mut number = 0u32;
        loop {
            // A rename silently replaces its target, so reserve the name with
            // an empty entry first; only that entry can then be replaced.
            let reserved = if is_dir {
                std::fs::create_dir(&dest).map(|()| None)
            } else {
                File::create_new(&dest).map(Some)
            };
            match reserved {
                Ok(placeholder) => return Self::move_onto_reserved(from, &dest, placeholder),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    number += 1;
                    dest = dir.join(numbered_name(file_name, number));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Move `from` over the empty entry reserved at `dest`: a directory, or
    /// the file open as `placeholder`. The entry is removed on failure.
    fn move_onto_reserved(
        from: &Path,
        dest: &Path,
        placeholder: Option<File>,
    ) -> std::io::Result<()> {
        let Err(rename_error) = std::fs::rename(from, dest) else {
            return Ok(());
        };
        let Some(mut output) = placeholder else {
            let _ = std::fs::remove_dir(dest);
            return Err(rename_error);
        };
        // If rename fails (cross-device), try copy+delete
        let copy = || {
            if !std::fs::metadata(from)?.is_file() {
                return Err(rename_error);
            }
            let mut input = File::open(from)?;
            std::io::copy(&mut input, &mut output)?;
            output.set_permissions(input.metadata()?.permissions())
        };
        if let Err(e) = copy() {
            drop(output);
            let _ = std::fs::remove_file(dest);
            return Err(e);
        }
        std::fs::remove_file(from)
    }

    async fn process_file(&self, path: &Path) {
        // Several events can fire for one file while it is being written; a
        // later one finds it already claimed and gone.
        if !Self::wait_until_stable(path, SETTLE_INTERVAL).await {
            debug!(file = %path.display(), "Watched file vanished before it settled");
            return;
        }
        let Some(file_name) = path.file_name().map(|name| name.to_os_string()) else {
            return;
        };

        // Claim the file before enqueueing so that, whatever happens next,
        // it is never imported a second time.
        let claimed = match self.claim(path, &file_name) {
            Ok(claimed) => claimed,
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    warn!(error = %e, file = %path.display(), "Failed to claim watched NZB");
                }
                return;
            }
        };

        info!(file = %path.display(), "Processing NZB from watch directory");
        let destination = match self.enqueue_claimed(&claimed, &file_name).await {
            Ok(()) => "processed",
            Err(e) => {
                warn!(error = %e, file = %path.display(), "Failed to import NZB from watch dir; moving it to failed/");
                "failed"
            }
        };
        if let Err(e) = self.move_into(&claimed, destination, &file_name) {
            warn!(
                error = %e,
                file = %claimed.display(),
                "Failed to move claimed NZB to {destination}/; it stays claimed and will not be imported again"
            );
        } else if let Some(claim_dir) = claimed.parent()
            && let Err(e) = std::fs::remove_dir(claim_dir)
        {
            debug!(error = %e, dir = %claim_dir.display(), "Failed to remove an empty claim directory");
        }
    }

    /// Read, unpack and enqueue the claimed copy. One watched file can hold
    /// several NZBs (a zip of them), so every member is enqueued and any
    /// failure moves the whole file to failed/.
    async fn enqueue_claimed(&self, claimed: &Path, file_name: &OsStr) -> Result<(), String> {
        let raw_data = Self::read_limited(claimed).map_err(|e| format!("read failed: {e}"))?;
        // Lossy keeps the ASCII suffix, which selects the archive format.
        let nzbs = extract_nzbs(&file_name.to_string_lossy(), &raw_data)
            .map_err(|e| format!("unpack failed: {e}"))?;
        if nzbs.is_empty() {
            return Err("archive contains no NZBs".into());
        }
        for (nzb_name, data) in nzbs {
            // Archive entries may carry directories; the job is named after
            // the NZB itself, without its extension.
            let base = nzb_name.rsplit(['/', '\\']).next().unwrap_or(&nzb_name);
            // SABnzbd's `name{{password}}` convention: split the password
            // off before parse_nzb sanitizes the name.
            let (base, password) = match crate::nzb_core::path::split_job_password(base) {
                Some((name, password)) => (name, Some(password).filter(|pw| !pw.is_empty())),
                None => (base.to_string(), None),
            };
            let name = strip_nzb_suffix(&base);
            let name = if name.is_empty() { "unknown" } else { name };
            let mut job = crate::nzb_core::nzb_parser::parse_nzb(name, &data)
                .map_err(|e| format!("parse failed for {nzb_name}: {e}"))?;
            if password.is_some() {
                job.password = password;
            }
            job.work_dir = self.queue_manager.incomplete_dir().join(&job.id);
            job.output_dir = self.queue_manager.complete_dir().join(&job.name);
            std::fs::create_dir_all(&job.work_dir)
                .map_err(|e| format!("failed to create work directory: {e}"))?;
            info!(name = %job.name, id = %job.id, "Auto-enqueuing NZB from watch dir");
            self.queue_manager
                .add_job(job, Some(data))
                .map_err(|e| format!("enqueue failed: {e}"))?;
        }
        Ok(())
    }

    fn read_limited(path: &Path) -> std::io::Result<Vec<u8>> {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "watched NZB symlinks are not supported",
            ));
        }
        if metadata.len() > MAX_WATCHED_NZB_BYTES as u64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!("watched NZB exceeds the {MAX_WATCHED_NZB_BYTES} byte limit"),
            ));
        }

        let file = File::open(path)?;
        let mut data = Vec::new();
        file.take((MAX_WATCHED_NZB_BYTES as u64).saturating_add(1))
            .read_to_end(&mut data)?;
        if data.len() > MAX_WATCHED_NZB_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::FileTooLarge,
                format!("watched NZB exceeds the {MAX_WATCHED_NZB_BYTES} byte limit"),
            ));
        }
        Ok(data)
    }
}

/// Remove one trailing `.nzb`, in any letter case: zip members are accepted
/// whatever the case of their extension.
fn strip_nzb_suffix(name: &str) -> &str {
    match name
        .len()
        .checked_sub(".nzb".len())
        .and_then(|at| name.split_at_checked(at))
    {
        Some((stem, suffix)) if suffix.eq_ignore_ascii_case(".nzb") => stem,
        _ => name,
    }
}

/// `file_name` with `.<number>` before its watched suffix, so `x.nzb.gz`
/// becomes `x.1.nzb.gz`. The stem is cut only as far as needed to keep the
/// name within [`MAX_FILE_NAME_BYTES`].
fn numbered_name(file_name: &OsStr, number: u32) -> OsString {
    let name = file_name.as_encoded_bytes();
    let suffix_len = WATCHED_SUFFIXES
        .iter()
        .filter(|suffix| name.ends_with(suffix.as_bytes()))
        .map(|suffix| suffix.len())
        .max()
        .unwrap_or(0);
    let (stem, suffix) = name.split_at(name.len() - suffix_len);
    let tag = format!(".{number}");
    let room = MAX_FILE_NAME_BYTES.saturating_sub(tag.len() + suffix.len());
    let keep = match std::str::from_utf8(stem) {
        Ok(stem) => stem.floor_char_boundary(room),
        Err(_) => room.min(stem.len()),
    };
    let numbered = [&stem[..keep], tag.as_bytes(), suffix].concat();
    #[cfg(unix)]
    return std::os::unix::ffi::OsStringExt::from_vec(numbered);
    #[cfg(not(unix))]
    return String::from_utf8_lossy(&numbered).into_owned().into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_plain_and_compressed_nzb_paths_case_sensitively() {
        assert!(DirWatcher::is_nzb_file(Path::new("release.nzb")));
        assert!(DirWatcher::is_nzb_file(Path::new("release.nzb.gz")));
        assert!(DirWatcher::is_nzb_file(Path::new("release.nzb.bz2")));
        assert!(DirWatcher::is_nzb_file(Path::new("bundle.zip")));
        assert!(!DirWatcher::is_nzb_file(Path::new("release.gz")));
        assert!(!DirWatcher::is_nzb_file(Path::new("release.NZB")));
        assert!(!DirWatcher::is_nzb_file(Path::new("release.txt")));
    }

    #[tokio::test]
    async fn waits_until_a_growing_file_stops_changing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("growing.nzb");
        std::fs::write(&path, b"a").unwrap();

        let writer_path = path.clone();
        let writer = tokio::spawn(async move {
            for _ in 0..8 {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let mut file = std::fs::OpenOptions::new()
                    .append(true)
                    .open(&writer_path)
                    .unwrap();
                std::io::Write::write_all(&mut file, b"a").unwrap();
            }
        });

        let interval = std::time::Duration::from_millis(150);
        assert!(DirWatcher::wait_until_stable(&path, interval).await);
        writer.await.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 9);
    }

    #[tokio::test]
    async fn settle_wait_reports_a_vanished_file() {
        let temp = tempfile::tempdir().unwrap();
        let interval = std::time::Duration::from_millis(10);
        assert!(!DirWatcher::wait_until_stable(&temp.path().join("gone.nzb"), interval).await);
    }

    #[test]
    fn claimed_files_are_not_watched() {
        assert!(!DirWatcher::is_nzb_file(Path::new(
            "release.nzb.processing"
        )));
        assert!(!DirWatcher::is_nzb_file(Path::new(
            "release.nzb.gz.processing"
        )));
    }

    #[test]
    fn bounded_file_reader_rejects_oversized_input() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oversized.nzb");
        std::fs::write(&path, vec![b'x'; MAX_WATCHED_NZB_BYTES + 1]).unwrap();
        let error = DirWatcher::read_limited(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge);
    }

    /// A watch folder in a temporary directory, with a queue to import into.
    struct Fixture {
        temp: tempfile::TempDir,
        watch_dir: PathBuf,
        queue: Arc<QueueManager>,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let watch_dir = temp.path().join("watch");
            std::fs::create_dir_all(&watch_dir).unwrap();
            let queue = QueueManager::new(
                Vec::new(),
                crate::nzb_core::db::Database::open_memory().unwrap(),
                temp.path().join("incomplete"),
                temp.path().join("complete"),
                crate::log_buffer::LogBuffer::default(),
                1,
                Vec::new(),
                0,
                0,
                false,
                5,
                true,
                true,
                100.0,
                2,
            );
            Self {
                temp,
                watch_dir,
                queue,
            }
        }

        /// Put a file into a subdirectory of the watch folder ("" for itself).
        fn put(&self, subdir: &str, name: impl AsRef<OsStr>, data: &[u8]) -> PathBuf {
            let dir = self.watch_dir.join(subdir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(name.as_ref());
            std::fs::write(&path, data).unwrap();
            path
        }

        /// What a start of the watcher does with the files already there.
        async fn scan(&self) {
            DirWatcher::new(self.watch_dir.clone(), self.queue.clone())
                .process_existing_files()
                .await;
        }

        fn names_in(&self, subdir: &str) -> Vec<OsString> {
            let mut names: Vec<_> = std::fs::read_dir(self.watch_dir.join(subdir))
                .map(|entries| entries.map(|entry| entry.unwrap().file_name()).collect())
                .unwrap_or_default();
            names.sort();
            names
        }

        fn job_names(&self) -> Vec<String> {
            let mut names: Vec<_> = self.queue.get_jobs().into_iter().map(|j| j.name).collect();
            names.sort();
            names
        }
    }

    fn nzb(subject: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb"><file subject="{subject}" date="0" poster="test@test"><groups><group>alt.test</group></groups><segments><segment number="1" bytes="5">{subject}-1@test</segment></segments></file></nzb>"#
        )
        .into_bytes()
    }

    fn zip_of(members: &[&str]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (index, member) in members.iter().enumerate() {
            writer
                .start_file(*member, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, &nzb(&format!("member{index}"))).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    /// #416: the extension of a zip member is removed whatever its case.
    #[tokio::test]
    async fn zip_member_extension_is_removed_in_any_case() {
        for (member, expected) in [
            ("Movie.NZB", "Movie"),
            ("Movie.Nzb", "Movie"),
            ("Movie{{pw}}.NZB", "Movie"),
            (".NZB", "unknown"),
            // Only one `.nzb` goes, and no other extension.
            ("Movie.par2.NZB", "Movie.par2"),
        ] {
            let fixture = Fixture::new();
            fixture.put("", "bundle.zip", &zip_of(&[member]));
            fixture.scan().await;
            assert_eq!(fixture.job_names(), [expected], "{member}");
        }
    }

    /// #415: a name that is not valid UTF-8 is imported, in every supported
    /// format, and keeps its exact bytes. APFS refuses to create such names.
    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn non_utf8_names_are_imported_and_keep_their_bytes() {
        use std::io::Write as _;
        use std::os::unix::ffi::OsStrExt as _;

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&nzb("gz")).unwrap();
        let mut bz2 = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
        bz2.write_all(&nzb("bz2")).unwrap();

        for (name, data, job_name) in [
            (&b"caf\xe9.nzb"[..], nzb("plain"), "caf\u{fffd}"),
            (b"caf\xe9.nzb.gz", gz.finish().unwrap(), "caf\u{fffd}"),
            (b"caf\xe9.nzb.bz2", bz2.finish().unwrap(), "caf\u{fffd}"),
            (b"caf\xe9.zip", zip_of(&["Member.nzb"]), "Member"),
        ] {
            let name = OsStr::from_bytes(name);
            let fixture = Fixture::new();
            let input = fixture.put("", name, &data);
            fixture.scan().await;
            assert_eq!(fixture.job_names(), [job_name], "{name:?}");
            assert_eq!(fixture.names_in("processed"), [name]);
            assert!(!input.exists());
        }

        // A broken one keeps its bytes in failed/ as well.
        let name = OsStr::from_bytes(b"bad\xff.nzb");
        let fixture = Fixture::new();
        fixture.put("", name, b"this is not xml");
        fixture.scan().await;
        assert_eq!(fixture.names_in("failed"), [name]);
    }

    /// #450: a file claimed by an earlier version survives a new NZB of the
    /// same name.
    #[tokio::test]
    async fn legacy_claim_is_not_overwritten_by_a_new_nzb_of_the_same_name() {
        let fixture = Fixture::new();
        let legacy = fixture.put("", "x.nzb.processing", b"left by an interrupted run");
        let input = fixture.put("", "x.nzb", &nzb("new"));
        fixture.scan().await;

        assert_eq!(
            std::fs::read(&legacy).ok().as_deref(),
            Some(&b"left by an interrupted run"[..])
        );
        assert_eq!(fixture.job_names(), ["x"]);
        assert_eq!(fixture.names_in("processed"), ["x.nzb"]);
        assert!(!input.exists());
        // The claim's own directory is gone.
        assert!(fixture.names_in(CLAIM_DIR).is_empty());
    }

    /// #450: files already in processed/ and failed/ are never replaced.
    #[tokio::test]
    async fn processed_and_failed_files_are_not_overwritten() {
        for (subdir, data) in [
            ("processed", nzb("new")),
            ("failed", b"this is not xml".to_vec()),
        ] {
            let fixture = Fixture::new();
            fixture.put(subdir, "x.nzb", b"first");
            fixture.put(subdir, "x.1.nzb", b"second");
            fixture.put("", "x.nzb", &data);
            fixture.scan().await;

            let dir = fixture.watch_dir.join(subdir);
            assert_eq!(
                fixture.names_in(subdir),
                ["x.1.nzb", "x.2.nzb", "x.nzb"],
                "{subdir}"
            );
            assert_eq!(std::fs::read(dir.join("x.nzb")).unwrap(), b"first");
            assert_eq!(std::fs::read(dir.join("x.1.nzb")).unwrap(), b"second");
            assert_eq!(std::fs::read(dir.join("x.2.nzb")).unwrap(), data);
            assert!(fixture.names_in(CLAIM_DIR).is_empty());
        }
    }

    /// The copy used when processed/ is on another filesystem does not
    /// replace existing files either.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn copy_to_another_filesystem_does_not_overwrite() {
        use std::os::unix::fs::MetadataExt as _;

        let fixture = Fixture::new();
        let other = tempfile::tempdir_in("/dev/shm").unwrap();
        assert_ne!(
            std::fs::metadata(other.path()).unwrap().dev(),
            std::fs::metadata(fixture.temp.path()).unwrap().dev(),
            "this test needs two filesystems"
        );
        std::os::unix::fs::symlink(other.path(), fixture.watch_dir.join("processed")).unwrap();
        fixture.put("processed", "x.nzb", b"first");
        fixture.put("", "x.nzb", &nzb("new"));
        fixture.scan().await;

        assert_eq!(fixture.names_in("processed"), ["x.1.nzb", "x.nzb"]);
        assert_eq!(std::fs::read(other.path().join("x.nzb")).unwrap(), b"first");
        assert_eq!(
            std::fs::read(other.path().join("x.1.nzb")).unwrap(),
            nzb("new")
        );
        assert!(fixture.names_in(CLAIM_DIR).is_empty());
    }

    /// A directory with a watched name still ends up in failed/.
    #[tokio::test]
    async fn directory_with_a_watched_name_is_moved_to_failed() {
        let fixture = Fixture::new();
        fixture.put("folder.nzb", "inside.txt", b"new");
        fixture.put("failed/folder.nzb", "inside.txt", b"first");
        fixture.scan().await;

        assert_eq!(fixture.names_in("failed"), ["folder.1.nzb", "folder.nzb"]);
        let failed = fixture.watch_dir.join("failed");
        assert_eq!(
            std::fs::read(failed.join("folder.nzb/inside.txt")).unwrap(),
            b"first"
        );
        assert_eq!(
            std::fs::read(failed.join("folder.1.nzb/inside.txt")).unwrap(),
            b"new"
        );
    }

    /// #450: leftovers of an interrupted run, in the current and the earlier
    /// layout, are found at startup but neither imported nor touched.
    #[tokio::test]
    async fn leftover_claims_are_reported_and_not_imported_again() {
        let fixture = Fixture::new();
        let claim = "processing/6f1c2a52-6d0e-4f7e-9d43-0f6b0a3f7a11";
        let current = fixture.put(claim, "left.nzb", &nzb("left"));
        let legacy = fixture.put("", "old.nzb.processing", &nzb("old"));

        // The returned paths, not captured logs: tracing caches per process
        // whether a callsite is enabled, so parallel tests would interfere.
        let watcher = DirWatcher::new(fixture.watch_dir.clone(), fixture.queue.clone());
        assert_eq!(
            watcher.warn_about_leftover_claims(),
            [current.clone(), legacy.clone()]
        );

        fixture.scan().await;
        assert_eq!(fixture.queue.queue_size(), 0);
        assert_eq!(std::fs::read(&current).unwrap(), nzb("left"));
        assert_eq!(std::fs::read(&legacy).unwrap(), nzb("old"));
    }

    /// #419: names up to the filesystem limit are imported and kept.
    #[tokio::test]
    async fn long_names_are_imported_and_kept() {
        for length in [244, 245, 255] {
            let name = format!("{}.nzb", "a".repeat(length - ".nzb".len()));
            let fixture = Fixture::new();
            let input = fixture.put("", &name, &nzb("long"));
            fixture.scan().await;
            assert_eq!(fixture.queue.queue_size(), 1, "{length} bytes");
            assert_eq!(fixture.names_in("processed"), [name.as_str()]);
            assert!(!input.exists());
        }
    }

    /// #419: a numbered name is shortened to stay within 255 bytes, between
    /// characters, and keeps its whole suffix.
    #[tokio::test]
    async fn collision_of_the_longest_names_stays_within_the_limit() {
        for (name, numbered) in [
            (
                format!("{}.nzb", "a".repeat(251)),
                format!("{}.1.nzb", "a".repeat(249)),
            ),
            (
                format!("{}a.nzb", "é".repeat(125)),
                format!("{}.1.nzb", "é".repeat(124)),
            ),
            (
                format!("{}.nzb.gz", "a".repeat(248)),
                format!("{}.1.nzb.gz", "a".repeat(246)),
            ),
        ] {
            assert_eq!(name.len(), 255);
            for subdir in ["processed", "failed"] {
                let mut data = b"this is not xml".to_vec();
                if subdir == "processed" {
                    data = nzb("long");
                    if name.ends_with(".gz") {
                        let mut gz =
                            flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                        std::io::Write::write_all(&mut gz, &data).unwrap();
                        data = gz.finish().unwrap();
                    }
                }
                let fixture = Fixture::new();
                fixture.put(subdir, &name, b"first");
                fixture.put("", &name, &data);
                fixture.scan().await;

                let dir = fixture.watch_dir.join(subdir);
                assert_eq!(fixture.names_in(subdir).len(), 2, "{subdir}: {name}");
                assert_eq!(std::fs::read(dir.join(&name)).unwrap(), b"first");
                assert_eq!(std::fs::read(dir.join(&numbered)).unwrap(), data);
            }
        }
    }
}

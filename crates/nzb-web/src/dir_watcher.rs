use std::collections::{BTreeMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::{debug, error, info, warn};

use crate::nzb_archive::{extract_nzbs, run_extraction};
use crate::nzb_core::models::NzbJob;
use crate::queue_manager::QueueManager;

const MAX_WATCHED_NZB_BYTES: usize = 100 * 1024 * 1024;
/// How long a file must stay unchanged before it is read, and the interval
/// between checks of the pending files.
const SETTLE_INTERVAL: Duration = Duration::from_millis(500);
/// How long a file that is not a complete NZB must stay unchanged before it is
/// moved to failed/. Until then its writer may only have paused.
const QUIET_PERIOD: Duration = Duration::from_mins(1);
/// Log a warning each time a file has kept changing for this long.
const MAX_SETTLE_WAIT: Duration = Duration::from_mins(10);
/// How often the folder is listed when changes to it cannot be watched, or
/// when the last listing failed.
const FALLBACK_RESCAN_INTERVAL: Duration = Duration::from_secs(30);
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

/// Size and modification time of a file; a change means it is being written.
type Snapshot = (u64, Option<SystemTime>);

/// A job parsed from a watched file, with the NZB it came from.
type ParsedNzb = (NzbJob, Vec<u8>);

/// The files seen in the watch folder and not imported yet, by name.
type PendingFiles = BTreeMap<OsString, PendingFile>;

struct PendingFile {
    snapshot: Snapshot,
    /// When `snapshot` was first seen.
    unchanged_since: Instant,
    /// The file was read in its current state and could not be imported.
    rejected: bool,
    /// When to warn that the file is still changing.
    warn_at: Instant,
}

impl PendingFile {
    fn new(snapshot: Snapshot) -> Self {
        let now = Instant::now();
        Self {
            snapshot,
            unchanged_since: now,
            rejected: false,
            warn_at: now + MAX_SETTLE_WAIT,
        }
    }
}

/// What the filesystem watcher reported since the last look. Its size is
/// bounded by the number of distinct names, however many events arrive, so the
/// watcher's callback never waits for the import loop.
#[derive(Default)]
struct Changes {
    reported: Mutex<Reported>,
    wake: Notify,
}

#[derive(Default)]
struct Reported {
    names: HashSet<OsString>,
    /// Events may have been lost: list the whole folder again.
    rescan: bool,
}

impl Changes {
    fn record(&self, event: notify::Result<Event>) {
        match event {
            Ok(event) if event.need_rescan() || event.kind.is_other() => self.request_rescan(),
            Ok(Event {
                kind: EventKind::Any | EventKind::Create(_) | EventKind::Modify(_),
                paths,
                ..
            }) => {
                // The watch is not recursive, so the name identifies the file.
                // The path may not: some platforms report a resolved one.
                let mut names = paths
                    .iter()
                    .filter(|path| DirWatcher::is_nzb_file(path))
                    .filter_map(|path| path.file_name())
                    .map(OsStr::to_os_string)
                    .peekable();
                if names.peek().is_some() {
                    self.reported.lock().names.extend(names);
                    self.wake.notify_one();
                }
            }
            Ok(_) => {}
            Err(e) => {
                warn!(error = %e, "Watch folder event error; listing the folder again");
                self.request_rescan();
            }
        }
    }

    fn request_rescan(&self) {
        self.reported.lock().rescan = true;
        self.wake.notify_one();
    }

    fn take(&self) -> Reported {
        std::mem::take(&mut *self.reported.lock())
    }
}

#[cfg(test)]
type Hook = Box<dyn Fn(&Path) + Send + Sync>;

/// Points at which a test can act in the middle of the watcher's work.
#[cfg(test)]
#[derive(Default)]
struct Hooks {
    /// Called with the watch folder.
    after_listing: Option<Hook>,
    /// Called with the file that was read.
    after_read: Option<Hook>,
}

pub struct DirWatcher {
    watch_dir: PathBuf,
    queue_manager: Arc<QueueManager>,
    settle_interval: Duration,
    quiet_period: Duration,
    #[cfg(test)]
    hooks: Hooks,
}

impl DirWatcher {
    pub fn new(watch_dir: PathBuf, queue_manager: Arc<QueueManager>) -> Self {
        Self {
            watch_dir,
            queue_manager,
            settle_interval: SETTLE_INTERVAL,
            quiet_period: QUIET_PERIOD,
            #[cfg(test)]
            hooks: Hooks::default(),
        }
    }

    pub async fn run(self) {
        info!(dir = %self.watch_dir.display(), "Starting directory watcher");

        // Create the watch directory if it doesn't exist
        if let Err(e) = std::fs::create_dir_all(&self.watch_dir) {
            error!(error = %e, "Failed to create watch directory");
            return;
        }

        // Watch before the first listing, so that a file which arrives during
        // or after it is reported.
        let changes = Arc::new(Changes::default());
        let watcher = match self.watch(&changes) {
            Ok(watcher) => Some(watcher), // keep alive
            Err(e) => {
                error!(
                    error = %e,
                    dir = %self.watch_dir.display(),
                    "Failed to watch the watch folder for changes; listing it every {} seconds instead",
                    FALLBACK_RESCAN_INTERVAL.as_secs()
                );
                None
            }
        };

        // Before anything is claimed, so that only leftovers are reported.
        self.warn_about_leftover_claims();

        self.import_changes(&changes, watcher.is_some()).await;
    }

    fn watch(&self, changes: &Arc<Changes>) -> notify::Result<RecommendedWatcher> {
        let changes = Arc::clone(changes);
        let mut watcher = notify::recommended_watcher(move |event| changes.record(event))?;
        watcher.watch(&self.watch_dir, RecursiveMode::NonRecursive)?;
        Ok(watcher)
    }

    /// List the folder once, then import files as they are reported and
    /// settle. `watching` tells whether anything reports to `changes`.
    async fn import_changes(&self, changes: &Changes, watching: bool) {
        let mut pending = PendingFiles::new();
        let mut rescan_at = None;
        changes.request_rescan();
        loop {
            if rescan_at.is_some_and(|at| Instant::now() >= at) {
                changes.request_rescan();
            }
            if let Some(listed) = self.collect(changes, &mut pending) {
                rescan_at =
                    (!listed || !watching).then(|| Instant::now() + FALLBACK_RESCAN_INTERVAL);
            }
            self.check_pending(&mut pending).await;

            if !pending.is_empty() {
                tokio::time::sleep(self.settle_interval).await;
            } else if let Some(at) = rescan_at {
                tokio::select! {
                    () = tokio::time::sleep_until(at) => {}
                    () = changes.wake.notified() => {}
                }
            } else {
                changes.wake.notified().await;
            }
        }
    }

    /// Add the reported files to `pending`, and every file in the folder if a
    /// rescan is due. Returns whether that rescan succeeded, if there was one.
    fn collect(&self, changes: &Changes, pending: &mut PendingFiles) -> Option<bool> {
        // Taken before the listing: what is reported during it stays for the
        // next round.
        let Reported { mut names, rescan } = changes.take();
        let listed = rescan.then(|| match self.watched_names() {
            Ok(found) => {
                names.extend(found);
                true
            }
            Err(e) => {
                warn!(error = %e, "Failed to read watch directory");
                false
            }
        });
        for name in names {
            // A file that is already pending is looked at anyway, and one that
            // is gone was imported or removed since it was reported.
            if !pending.contains_key(&name)
                && let Some(snapshot) = Self::snapshot(&self.watch_dir.join(&name))
            {
                pending.insert(name, PendingFile::new(snapshot));
            }
        }
        listed
    }

    fn watched_names(&self) -> std::io::Result<Vec<OsString>> {
        let names = std::fs::read_dir(&self.watch_dir)?
            .flatten()
            .map(|entry| entry.file_name())
            .filter(|name| Self::is_nzb_file(Path::new(name)))
            .collect();
        #[cfg(test)]
        if let Some(hook) = &self.hooks.after_listing {
            hook(&self.watch_dir);
        }
        Ok(names)
    }

    fn snapshot(path: &Path) -> Option<Snapshot> {
        std::fs::symlink_metadata(path)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    }

    /// Look at each pending file once and import those that are complete. No
    /// file waits for another to settle; files are read one at a time, which
    /// bounds the memory used.
    async fn check_pending(&self, pending: &mut PendingFiles) {
        let names: Vec<OsString> = pending.keys().cloned().collect();
        for name in names {
            if let Some(file) = pending.get_mut(&name)
                && self.check_file(&name, file).await
            {
                pending.remove(&name);
            }
        }
    }

    /// Import `name` if it has settled and is complete. Returns `true` once
    /// there is nothing left to wait for.
    async fn check_file(&self, name: &OsStr, file: &mut PendingFile) -> bool {
        let path = self.watch_dir.join(name);
        let now = Instant::now();
        let Some(snapshot) = Self::snapshot(&path) else {
            debug!(file = %path.display(), "Watched file vanished before it was imported");
            return true;
        };
        if snapshot != file.snapshot {
            file.snapshot = snapshot;
            file.unchanged_since = now;
            file.rejected = false;
            if now >= file.warn_at {
                warn!(file = %path.display(), "Watched file is still changing; it is imported once it is complete");
                file.warn_at = now + MAX_SETTLE_WAIT;
            }
            return false;
        }
        let unchanged_for = now - file.unchanged_since;
        // A rejected file is read once more before it is given up on.
        let wait = if file.rejected {
            self.quiet_period
        } else {
            self.settle_interval
        };
        if unchanged_for < wait {
            return false;
        }

        let parsed = {
            let (path, name) = (path.clone(), name.to_os_string());
            run_extraction(move || Self::read_nzbs(&path, &name))
                .await
                .unwrap_or_else(|e| Err(format!("reading it was interrupted: {e}")))
        };
        #[cfg(test)]
        if let Some(hook) = &self.hooks.after_read {
            hook(&path);
        }
        if Self::snapshot(&path) != Some(snapshot) {
            // It changed while it was read; the next check starts over.
            debug!(file = %path.display(), "Watched file changed while it was read");
            return false;
        }
        if let Err(e) = &parsed
            && unchanged_for < self.quiet_period
        {
            info!(
                reason = %e,
                file = %path.display(),
                "Watched file is not a complete NZB yet; it is moved to failed/ if it stays unchanged for {} seconds",
                self.quiet_period.as_secs()
            );
            file.rejected = true;
            return false;
        }
        if let Err(e) = self.import(&path, name, parsed) {
            if e.kind() == std::io::ErrorKind::NotFound {
                return true;
            }
            warn!(error = %e, file = %path.display(), "Failed to claim watched NZB; trying again later");
            file.unchanged_since = Instant::now();
            file.rejected = true;
            return false;
        }
        true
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

    /// Claim `path`, enqueue what was parsed from it, and move it to processed/
    /// or failed/. Fails only if the file could not be claimed.
    fn import(
        &self,
        path: &Path,
        file_name: &OsStr,
        parsed: Result<Vec<ParsedNzb>, String>,
    ) -> std::io::Result<()> {
        // Claim the file before enqueueing so that, whatever happens next,
        // it is never imported a second time.
        let claimed = self.claim(path, file_name)?;

        info!(file = %path.display(), "Processing NZB from watch directory");
        let destination = match parsed.and_then(|nzbs| self.enqueue(nzbs)) {
            Ok(()) => "processed",
            Err(e) => {
                warn!(error = %e, file = %path.display(), "Failed to import NZB from watch dir; moving it to failed/");
                "failed"
            }
        };
        if let Err(e) = self.move_into(&claimed, destination, file_name) {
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
        Ok(())
    }

    /// Read, unpack and parse a watched file. One file can hold several NZBs
    /// (a zip of them); if any of them is unusable, so is the whole file.
    fn read_nzbs(path: &Path, file_name: &OsStr) -> Result<Vec<ParsedNzb>, String> {
        let raw_data = Self::read_limited(path).map_err(|e| format!("read failed: {e}"))?;
        // Lossy keeps the ASCII suffix, which selects the archive format.
        let nzbs = extract_nzbs(&file_name.to_string_lossy(), &raw_data)
            .map_err(|e| format!("unpack failed: {e}"))?;
        if nzbs.is_empty() {
            return Err("archive contains no NZBs".into());
        }
        nzbs.into_iter()
            .map(|(nzb_name, data)| Self::parse(&nzb_name, &data).map(|job| (job, data)))
            .collect()
    }

    fn parse(nzb_name: &str, data: &[u8]) -> Result<NzbJob, String> {
        // Archive entries may carry directories; the job is named after
        // the NZB itself, without its extension.
        let base = nzb_name.rsplit(['/', '\\']).next().unwrap_or(nzb_name);
        // SABnzbd's `name{{password}}` convention: split the password
        // off before parse_nzb sanitizes the name.
        let (base, password) = match crate::nzb_core::path::split_job_password(base) {
            Some((name, password)) => (name, Some(password).filter(|pw| !pw.is_empty())),
            None => (base.to_string(), None),
        };
        let name = strip_nzb_suffix(&base);
        let name = if name.is_empty() { "unknown" } else { name };
        let mut job = crate::nzb_core::nzb_parser::parse_nzb(name, data)
            .map_err(|e| format!("parse failed for {nzb_name}: {e}"))?;
        if !xml_elements_are_closed(data) {
            return Err(format!(
                "parse failed for {nzb_name}: it ends before its XML does"
            ));
        }
        if password.is_some() {
            job.password = password;
        }
        Ok(job)
    }

    fn enqueue(&self, nzbs: Vec<ParsedNzb>) -> Result<(), String> {
        for (mut job, data) in nzbs {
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
        // Opening a named pipe would wait for a writer.
        if !metadata.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "not a regular file",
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

/// Whether every element opened in `data` is closed again. `parse_nzb` accepts
/// an NZB that ends between two elements, which is what a paused writer leaves
/// behind. `data` must have passed `parse_nzb`, which checks that the tags are
/// well-formed and match.
fn xml_elements_are_closed(data: &[u8]) -> bool {
    /// Length of `rest` up to and including the first `end` after `from`.
    fn through(rest: &[u8], from: usize, end: &[u8]) -> Option<usize> {
        let at = rest
            .get(from..)?
            .windows(end.len())
            .position(|window| window == end)?;
        Some(from + at + end.len())
    }

    /// Length of a tag. A quoted attribute value may contain `>`.
    fn tag_len(rest: &[u8]) -> Option<usize> {
        let mut quote = None;
        let end = rest.iter().position(|&byte| {
            match (quote, byte) {
                (None, b'>') => return true,
                (None, b'"' | b'\'') => quote = Some(byte),
                (Some(open), _) if open == byte => quote = None,
                _ => {}
            }
            false
        })?;
        Some(end + 1)
    }

    /// Length of a `<!DOCTYPE>`, which may contain further declarations.
    fn declaration_len(rest: &[u8]) -> Option<usize> {
        let mut open = 0usize;
        let end = rest.iter().position(|&byte| {
            match byte {
                b'<' => open += 1,
                b'>' => open -= 1,
                _ => {}
            }
            open == 0
        })?;
        Some(end + 1)
    }

    let mut depth = 0usize;
    let mut rest = data;
    while let Some(start) = rest.iter().position(|&byte| byte == b'<') {
        rest = &rest[start..];
        let len = if rest.starts_with(b"<!--") {
            through(rest, 4, b"-->")
        } else if rest.starts_with(b"<![CDATA[") {
            through(rest, 9, b"]]>")
        } else if rest.starts_with(b"<?") {
            through(rest, 2, b"?>")
        } else if rest.starts_with(b"<!") {
            declaration_len(rest)
        } else {
            let len = tag_len(rest);
            if rest.starts_with(b"</") {
                depth = depth.saturating_sub(1);
            } else if len.is_some_and(|len| !rest[..len].ends_with(b"/>")) {
                depth += 1;
            }
            len
        };
        let Some(len) = len else {
            return false;
        };
        rest = &rest[len..];
    }
    depth == 0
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

        fn watcher(&self) -> DirWatcher {
            DirWatcher::new(self.watch_dir.clone(), self.queue.clone())
        }

        /// A watcher that does not take long to decide.
        fn quick_watcher(&self) -> DirWatcher {
            DirWatcher {
                settle_interval: Duration::from_millis(10),
                quiet_period: Duration::from_millis(40),
                ..self.watcher()
            }
        }

        /// What a start of the watcher does with the files already there.
        async fn scan(&self) {
            let watcher = self.quick_watcher();
            watcher.warn_about_leftover_claims();
            let changes = Changes::default();
            changes.request_rescan();
            let mut pending = PendingFiles::new();
            watcher.collect(&changes, &mut pending);
            while !pending.is_empty() {
                watcher.check_pending(&mut pending).await;
                tokio::time::sleep(watcher.settle_interval).await;
            }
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
        let members: Vec<_> = members
            .iter()
            .enumerate()
            .map(|(index, member)| (*member, nzb(&format!("member{index}"))))
            .collect();
        zip_with(&members)
    }

    fn zip_with(members: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for (name, data) in members {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            std::io::Write::write_all(&mut writer, data).unwrap();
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

    /// #409: a watched archive is unpacked off the async worker. On this
    /// single-threaded runtime, unpacking inline would starve `other`.
    #[tokio::test]
    async fn unpacking_does_not_block_other_tasks() {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started_tx = parking_lot::Mutex::new(Some(started_tx));
        let release_rx = parking_lot::Mutex::new(release_rx);
        crate::nzb_archive::test_hooks::on_extract("watch-blocking.zip", move || {
            if let Some(started) = started_tx.lock().take() {
                let _ = started.send(());
            }
            release_rx
                .lock()
                .recv_timeout(std::time::Duration::from_secs(10))
                .expect("no other task ran while the archive was unpacked");
        });

        let fixture = Fixture::new();
        fixture.put("", "watch-blocking.zip", &zip_of(&["Watched.nzb"]));
        let other = async {
            started_rx.await.expect("extraction started");
            release_tx.send(()).expect("extraction is waiting");
        };
        tokio::join!(fixture.scan(), other);
        assert_eq!(fixture.job_names(), ["Watched"]);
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
        assert_eq!(
            fixture.watcher().warn_about_leftover_claims(),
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

    /// Drives a watcher step by step on Tokio's paused clock, with its
    /// production timing: nothing here depends on how fast the test runs.
    struct Driver {
        watcher: DirWatcher,
        changes: Changes,
        pending: PendingFiles,
    }

    impl Driver {
        fn new(watcher: DirWatcher) -> Self {
            Self {
                watcher,
                changes: Changes::default(),
                pending: PendingFiles::new(),
            }
        }

        fn report(&mut self, kind: EventKind, name: &str) {
            let path = self.watcher.watch_dir.join(name);
            self.changes.record(Ok(Event::new(kind).add_path(path)));
        }

        /// One round of the watcher's loop, after the clock moved by `time`.
        async fn step(&mut self, time: Duration) {
            tokio::time::advance(time).await;
            self.watcher.collect(&self.changes, &mut self.pending);
            self.watcher.check_pending(&mut self.pending).await;
        }

        /// The rounds the watcher does in `time`.
        async fn steps(&mut self, time: Duration) {
            let end = Instant::now() + time;
            while Instant::now() < end {
                self.step(SETTLE_INTERVAL).await;
            }
        }
    }

    const CREATED: EventKind = EventKind::Create(notify::event::CreateKind::File);
    const MODIFIED: EventKind = EventKind::Modify(notify::event::ModifyKind::Any);

    fn append(path: &Path, data: &[u8]) {
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        std::io::Write::write_all(&mut file, data).unwrap();
    }

    fn nzb_of_two_files() -> String {
        let file = |name: &str| {
            format!(
                r#"<file subject="{name}" date="0" poster="test@test"><groups><group>alt.test</group></groups><segments><segment number="1" bytes="5">{name}-1@test</segment></segments></file>"#
            )
        };
        format!(
            r#"<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">{}{}</nzb>"#,
            file("one.bin"),
            file("two.bin")
        )
    }

    /// #417: a writer that pauses, even right after a complete `</file>`,
    /// neither loses its NZB to failed/ nor has a part of it queued.
    #[tokio::test(start_paused = true)]
    async fn paused_writer_gets_one_complete_job() {
        let body = nzb_of_two_files();
        let after_file = body.find("</file>").unwrap() + "</file>".len();
        for (cut, place) in [
            (after_file - 3, "inside a tag"),
            (after_file, "after </file>"),
            (body.len() - "</nzb>".len(), "before </nzb>"),
        ] {
            let fixture = Fixture::new();
            let mut driver = Driver::new(fixture.watcher());
            let input = fixture.put("", "slow.nzb", &body.as_bytes()[..cut]);
            driver.report(CREATED, "slow.nzb");
            driver.steps(QUIET_PERIOD / 2).await;
            assert!(input.exists(), "{place}: taken before it was complete");
            assert_eq!(fixture.queue.queue_size(), 0, "{place}");

            append(&input, &body.as_bytes()[cut..]);
            driver.report(MODIFIED, "slow.nzb");
            driver.steps(SETTLE_INTERVAL * 3).await;
            let jobs = fixture.queue.get_jobs();
            assert_eq!(jobs.len(), 1, "{place}");
            assert_eq!(jobs[0].file_count, 2, "{place}");
            assert_eq!(fixture.names_in("processed"), ["slow.nzb"], "{place}");
            assert!(fixture.names_in("failed").is_empty(), "{place}");
            assert!(driver.pending.is_empty(), "{place}");
        }
    }

    /// #417: input that stays broken is moved to failed/, but only after the
    /// quiet period, which starts again with every change.
    #[tokio::test(start_paused = true)]
    async fn broken_file_is_moved_to_failed_after_the_quiet_period() {
        let body = nzb_of_two_files();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut gz, body.as_bytes()).unwrap();
        let gz = gz.finish().unwrap();
        for (name, data) in [
            ("text.nzb", &b"this is not xml"[..]),
            ("unclosed.nzb", &body.as_bytes()[..body.len() - 6]),
            ("cut.nzb.gz", &gz[..gz.len() / 2]),
        ] {
            let fixture = Fixture::new();
            let mut driver = Driver::new(fixture.watcher());
            let input = fixture.put("", name, data);
            driver.report(CREATED, name);
            driver.steps(QUIET_PERIOD / 2).await;
            append(&input, b" ");
            driver.steps(QUIET_PERIOD - SETTLE_INTERVAL).await;
            assert!(input.exists(), "{name}: given up on too early");

            driver.steps(SETTLE_INTERVAL * 3).await;
            assert_eq!(fixture.names_in("failed"), [name]);
            assert!(!input.exists());
            assert!(fixture.names_in(CLAIM_DIR).is_empty());
            assert_eq!(fixture.queue.queue_size(), 0);
        }
    }

    /// #417: every NZB of a zip is parsed before the first one is enqueued.
    #[tokio::test]
    async fn zip_with_a_corrupt_member_enqueues_nothing() {
        let unclosed = nzb_of_two_files().replace("</nzb>", "").into_bytes();
        for corrupt in [b"this is not xml".to_vec(), unclosed] {
            let fixture = Fixture::new();
            let zip = zip_with(&[("first.nzb", nzb("first")), ("second.nzb", corrupt)]);
            fixture.put("", "bundle.zip", &zip);
            fixture.scan().await;
            assert_eq!(fixture.queue.queue_size(), 0);
            assert_eq!(fixture.names_in("failed"), ["bundle.zip"]);
        }
    }

    /// #417: a file that changes while it is read is not claimed on the
    /// strength of what was read.
    #[tokio::test(start_paused = true)]
    async fn file_that_changes_while_it_is_read_settles_again() {
        let fixture = Fixture::new();
        let input = fixture.put("", "x.nzb", &nzb("old"));
        let replaced = std::sync::atomic::AtomicBool::new(false);
        let mut watcher = fixture.watcher();
        watcher.hooks.after_read = Some(Box::new(move |path| {
            if !replaced.swap(true, std::sync::atomic::Ordering::SeqCst) {
                std::fs::write(path, nzb_of_two_files()).unwrap();
            }
        }));
        let mut driver = Driver::new(watcher);
        driver.report(CREATED, "x.nzb");
        driver.steps(SETTLE_INTERVAL * 2).await;
        assert!(input.exists(), "claimed although it had changed");
        assert_eq!(fixture.queue.queue_size(), 0);

        driver.steps(SETTLE_INTERVAL * 3).await;
        let jobs = fixture.queue.get_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].file_count, 2);
        assert_eq!(fixture.names_in("processed"), ["x.nzb"]);
    }

    /// #418: a file that keeps growing does not hold up the one next to it,
    /// and is never taken before it is complete.
    #[tokio::test(start_paused = true)]
    async fn growing_file_does_not_hold_up_its_neighbour() {
        let fixture = Fixture::new();
        let mut driver = Driver::new(fixture.watcher());
        // Sorts first, so it is also looked at first.
        let growing = fixture.put("", "a-growing.nzb", b"<?xml version=\"1.0\"?><nzb>");
        fixture.put("", "b-finished.nzb", &nzb("finished"));
        driver.report(CREATED, "a-growing.nzb");
        driver.report(CREATED, "b-finished.nzb");
        for _ in 0..3 {
            append(&growing, b" ");
            driver.step(SETTLE_INTERVAL).await;
        }
        assert_eq!(fixture.job_names(), ["b-finished"]);
        assert_eq!(fixture.names_in("processed"), ["b-finished.nzb"]);

        // Well past the time after which a warning is logged.
        for _ in 0..30 {
            append(&growing, b" ");
            driver.step(MAX_SETTLE_WAIT / 10).await;
        }
        assert!(growing.exists());
        assert!(fixture.names_in("failed").is_empty());

        let body = nzb_of_two_files();
        append(&growing, &body.as_bytes()[body.find("<file").unwrap()..]);
        driver.steps(SETTLE_INTERVAL * 3).await;
        assert_eq!(
            fixture.names_in("processed"),
            ["a-growing.nzb", "b-finished.nzb"]
        );
        assert!(fixture.job_names().contains(&"a-growing".to_string()));
    }

    /// #418: when events may have been lost, the whole folder is listed.
    #[tokio::test(start_paused = true)]
    async fn lost_events_lead_to_a_rescan() {
        type Report = fn() -> notify::Result<Event>;
        let reports: [(&str, Report); 3] = [
            ("rescan flag", || {
                Ok(Event::new(EventKind::Any).set_flag(notify::event::Flag::Rescan))
            }),
            ("other", || Ok(Event::new(EventKind::Other))),
            ("error", || Err(notify::Error::generic("queue overflow"))),
        ];
        for (what, report) in reports {
            let fixture = Fixture::new();
            let mut driver = Driver::new(fixture.watcher());
            fixture.put("", "unseen.nzb", &nzb("unseen"));
            driver.steps(SETTLE_INTERVAL * 3).await;
            assert_eq!(fixture.queue.queue_size(), 0, "{what}");

            driver.changes.record(report());
            driver.steps(SETTLE_INTERVAL * 3).await;
            assert_eq!(fixture.job_names(), ["unseen"], "{what}");
            assert_eq!(fixture.names_in("processed"), ["unseen.nzb"], "{what}");
        }
    }

    /// #418: any number of events for one file is one import, and reporting
    /// them never waits for the import loop.
    #[tokio::test(start_paused = true)]
    async fn burst_of_events_for_one_file_is_one_import() {
        let fixture = Fixture::new();
        let mut driver = Driver::new(fixture.watcher());
        fixture.put("", "burst.nzb", &nzb("burst"));
        for _ in 0..6 {
            for _ in 0..1000 {
                driver.report(MODIFIED, "burst.nzb");
            }
            assert_eq!(driver.changes.reported.lock().names.len(), 1);
            driver.step(SETTLE_INTERVAL).await;
        }
        assert_eq!(fixture.job_names(), ["burst"]);
        assert_eq!(fixture.names_in("processed"), ["burst.nzb"]);
        assert!(driver.pending.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn vanished_file_is_forgotten() {
        let fixture = Fixture::new();
        let mut driver = Driver::new(fixture.watcher());
        let input = fixture.put("", "gone.nzb", &nzb("gone"));
        driver.report(CREATED, "gone.nzb");
        driver.step(Duration::ZERO).await;
        assert_eq!(driver.pending.len(), 1);
        std::fs::remove_file(input).unwrap();
        driver.step(SETTLE_INTERVAL).await;
        assert!(driver.pending.is_empty());
        assert_eq!(fixture.queue.queue_size(), 0);
    }

    /// Wait for real filesystem events; the limit only ends a failed test.
    async fn eventually(mut done: impl FnMut() -> bool) -> bool {
        tokio::time::timeout(Duration::from_secs(30), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .is_ok()
    }

    /// #420: a file that arrives after the startup listing, but before the
    /// files it found are imported, is imported as well.
    #[tokio::test]
    async fn file_dropped_during_the_startup_scan_is_imported_once() {
        let fixture = Fixture::new();
        for name in ["a", "b", "c"] {
            fixture.put("", format!("{name}.nzb"), &nzb(name));
        }
        let mut watcher = fixture.quick_watcher();
        watcher.hooks.after_listing = Some(Box::new(|watch_dir| {
            std::fs::write(watch_dir.join("late.nzb"), nzb("late")).unwrap();
        }));
        let task = tokio::spawn(watcher.run());
        let imported = eventually(|| fixture.names_in("processed").len() == 4).await;
        task.abort();
        assert!(
            imported,
            "imported only {:?}",
            fixture.names_in("processed")
        );
        assert_eq!(fixture.job_names(), ["a", "b", "c", "late"]);
        assert!(fixture.names_in("failed").is_empty());
    }

    /// #418: a folder that cannot be watched is an error, not a panic, and
    /// files are then found by listing it from time to time.
    #[tokio::test(start_paused = true)]
    async fn unwatchable_folder_is_listed_periodically() {
        let fixture = Fixture::new();
        let missing = DirWatcher::new(fixture.temp.path().join("missing"), fixture.queue.clone());
        assert!(missing.watch(&Arc::new(Changes::default())).is_err());

        let watcher = fixture.watcher();
        let task = tokio::spawn(async move {
            watcher.import_changes(&Changes::default(), false).await;
        });
        tokio::time::sleep(SETTLE_INTERVAL).await;
        fixture.put("", "later.nzb", &nzb("later"));
        tokio::time::sleep(FALLBACK_RESCAN_INTERVAL + SETTLE_INTERVAL * 4).await;
        task.abort();
        assert_eq!(fixture.names_in("processed"), ["later.nzb"]);
    }

    /// Opening a pipe would block until something writes to it.
    #[cfg(unix)]
    #[test]
    fn named_pipe_is_not_opened() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("pipe.nzb");
        let status = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(status.unwrap().success());
        let error = DirWatcher::read_limited(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn xml_is_complete_only_when_every_element_is_closed() {
        for complete in [
            "<nzb></nzb>",
            "<nzb/>",
            "\u{feff}<?xml version='1.0'?>\n<nzb><file subject='a > b' x=\"</nzb\"/></nzb>\n",
            "<!DOCTYPE nzb PUBLIC \"-//newzBin//DTD NZB 1.1//EN\" \"http://x/nzb.dtd\"><nzb></nzb>",
            "<!DOCTYPE nzb [<!ELEMENT nzb (file+)>]><nzb></nzb >",
            "<nzb><!-- <file> > --><![CDATA[<file>]]></nzb><!-- by x -->",
        ] {
            assert!(xml_elements_are_closed(complete.as_bytes()), "{complete}");
        }
        for incomplete in [
            "<nzb>",
            "<nzb><file></file>",
            "<nzb><file></file></nzb",
            "<nzb><file/>",
            "<nzb></nzb><!-- cut",
            "<nzb><!-- </nzb> -->",
            "<nzb><![CDATA[</nzb>]]>",
            "<nzb a='/>",
        ] {
            assert!(
                !xml_elements_are_closed(incomplete.as_bytes()),
                "{incomplete}"
            );
        }
    }

    /// Only the watch folder insists on complete XML; uploads do not.
    #[test]
    fn unclosed_nzb_is_refused_by_the_watch_folder_only() {
        let unclosed = nzb_of_two_files().replace("</nzb>", "").into_bytes();
        assert!(crate::nzb_core::nzb_parser::parse_nzb("x", &unclosed).is_ok());
        assert!(DirWatcher::parse("x.nzb", &unclosed).is_err());
    }
}

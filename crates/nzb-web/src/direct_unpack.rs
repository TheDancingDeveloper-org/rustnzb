//! Direct unpack: extract RAR volumes during download instead of after.
//!
//! Spawns `unrar x -vp` which pauses between volumes. As each volume finishes
//! assembly, we signal the unpacker to continue. If any article fails during
//! download, the unpacker is aborted and post-processing falls back to the
//! normal PAR2 repair + extract pipeline.

use std::collections::BTreeMap;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

use nzb_postproc::{
    extractor_reads_password_from_stdin, find_unrar, normalize_extracted_permissions,
};

/// Error strings from unrar output that indicate an unrecoverable failure.
const UNRAR_ERROR_PATTERNS: &[&str] = &[
    "CRC failed",
    "checksum failed",
    "Cannot create",
    "Cannot open",
    "password is incorrect",
    "Incorrect password",
    "in the encrypted file",
    "not enough space on the disk",
    "Write error",
    "checksum error",
    "start extraction from a previous volume",
    "Unexpected end of archive",
];

/// The subset of [`UNRAR_ERROR_PATTERNS`] that means a missing or wrong
/// archive password.
const UNRAR_PASSWORD_PATTERNS: &[&str] = &[
    "password is incorrect",
    "Incorrect password",
    "in the encrypted file",
];

/// A healthy extraction can wait for volumes, but a process that neither exits
/// nor emits output is stuck (for example, waiting on an unrecognised prompt).
const DIRECT_UNPACK_IDLE_TIMEOUT: Duration = Duration::from_mins(5);

/// How often a running extraction checks whether it was told to stop.
const ABORT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Quiet time after which a running extraction checks whether unrar exited.
const EXIT_CHECK_DELAY: Duration = Duration::from_secs(1);

/// Longest [`DirectUnpacker::stop`] waits for unrar to go away. Killing it
/// takes milliseconds; only a hung filesystem gets anywhere near this.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Result of direct unpack for one RAR set.
#[derive(Debug, Clone)]
pub struct DirectUnpackResult {
    pub set_name: String,
    pub success: bool,
    pub error: Option<String>,
    /// The failure was a missing or wrong archive password, the condition
    /// the batch extractor reports as `archive_password_required`.
    pub password_required: bool,
}

/// Tracks which volumes are available for a single RAR set.
#[derive(Debug)]
struct RarSetState {
    #[expect(
        dead_code,
        reason = "the set is keyed by name in the map, so the field is never read; it is kept to name the set on debug output"
    )]
    set_name: String,
    /// volume_number → file path on disk (assembled and ready)
    volumes: BTreeMap<u32, PathBuf>,
}

/// Shared mutable state between the queue manager and the unpack task.
#[derive(Debug)]
struct DirectUnpackState {
    /// All RAR sets discovered so far, keyed by set_name.
    sets: BTreeMap<String, RarSetState>,
    /// Whether the download has finished (all files assembled).
    download_finished: bool,
}

/// Handle held by QueueManager to interact with the running direct unpacker.
///
/// Created lazily when the first RAR volume finishes assembly. Dropping it
/// aborts the extraction, so no `unrar` process or blocking thread outlives
/// the job it belongs to.
pub struct DirectUnpacker {
    /// Signal that a new volume has been assembled (or download finished).
    volume_ready: Arc<Notify>,
    /// Shared state: which volumes are available.
    state: Arc<Mutex<DirectUnpackState>>,
    /// Flag to signal abort.
    killed: Arc<AtomicBool>,
    /// Task handle for the background unrar process.
    task: JoinHandle<Vec<DirectUnpackResult>>,
    /// Disconnects once the task has returned and `unrar` has been reaped, for
    /// callers that cannot await `task`.
    done: mpsc::Receiver<()>,
}

/// Backstop for every path that lets go of a running unpacker.
impl Drop for DirectUnpacker {
    fn drop(&mut self) {
        self.abort();
    }
}

impl DirectUnpacker {
    /// Create a new direct unpacker for a job.
    ///
    /// Returns `None` if `unrar` is not available on PATH.
    pub fn new(work_dir: &Path, output_dir: &Path, password: Option<String>) -> Option<Self> {
        Some(Self::with_extractor(
            find_unrar()?,
            work_dir,
            output_dir,
            password,
        ))
    }

    /// [`Self::new`] running `unrar_bin` instead of looking for one.
    pub(crate) fn with_extractor(
        unrar_bin: String,
        work_dir: &Path,
        output_dir: &Path,
        password: Option<String>,
    ) -> Self {
        let state = Arc::new(Mutex::new(DirectUnpackState {
            sets: BTreeMap::new(),
            download_finished: false,
        }));
        let volume_ready = Arc::new(Notify::new());
        let killed = Arc::new(AtomicBool::new(false));
        let (done_tx, done) = mpsc::channel::<()>();

        let task = {
            let state = Arc::clone(&state);
            let volume_ready = Arc::clone(&volume_ready);
            let killed = Arc::clone(&killed);
            let work_dir = work_dir.to_path_buf();
            let output_dir = output_dir.to_path_buf();

            tokio::task::spawn_blocking(move || {
                // Dropped when the task ends, however it ends.
                let _done = done_tx;
                run_direct_unpack(
                    &unrar_bin,
                    &work_dir,
                    &output_dir,
                    password.as_deref(),
                    &state,
                    &volume_ready,
                    &killed,
                )
            })
        };

        Self {
            volume_ready,
            state,
            killed,
            task,
            done,
        }
    }

    /// Register a newly assembled RAR volume. Call this from `handle_progress()`
    /// when a file completes assembly and `parse_rar_volume()` succeeds.
    pub fn add_volume(&self, set_name: &str, volume_number: u32, path: PathBuf) {
        {
            let mut state = self.state.lock();
            let set = state
                .sets
                .entry(set_name.to_string())
                .or_insert_with(|| RarSetState {
                    set_name: set_name.to_string(),
                    volumes: BTreeMap::new(),
                });
            set.volumes.insert(volume_number, path);
        }
        // Wake the unpack task — a new volume is available.
        self.volume_ready.notify_one();
    }

    /// Signal that the download phase is complete. The unpacker will finish
    /// processing any remaining queued sets or abort if volumes are missing.
    pub fn download_complete(&self) {
        {
            let mut state = self.state.lock();
            state.download_finished = true;
        }
        self.volume_ready.notify_one();
    }

    /// Abort the running unrar process and clean up.
    pub fn abort(&self) {
        self.killed.store(true, Ordering::Release);
        self.volume_ready.notify_one();
    }

    /// Abort the extraction and wait until `unrar` is gone, so the caller can
    /// delete or move the folders it was using. For synchronous callers; must
    /// not be called with the job-list lock held.
    pub(crate) fn stop(self) {
        self.abort();
        let wait = || self.done.recv_timeout(STOP_TIMEOUT);
        // On a multi-threaded runtime, hand this worker's other tasks over
        // for the wait. The unpack task never needs this thread to finish.
        let multi_threaded = tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        });
        let outcome = if multi_threaded {
            tokio::task::block_in_place(wait)
        } else {
            wait()
        };
        if outcome == Err(mpsc::RecvTimeoutError::Timeout) {
            warn!("Direct unpack did not stop in time; continuing without it");
        }
    }

    /// Wait for the direct unpack task to finish and return results.
    /// Call this from `on_job_finished()` before running the post-proc pipeline.
    pub async fn finish(mut self) -> Vec<DirectUnpackResult> {
        // Signal download complete in case it wasn't already.
        self.download_complete();

        match (&mut self.task).await {
            Ok(results) => results,
            Err(e) => {
                error!(error = %e, "Direct unpack task panicked");
                Vec::new()
            }
        }
    }
}

/// Main loop running in a blocking thread. Processes RAR sets one at a time.
fn run_direct_unpack(
    unrar_bin: &str,
    _work_dir: &Path,
    output_dir: &Path,
    password: Option<&str>,
    state: &Mutex<DirectUnpackState>,
    volume_ready: &Notify,
    killed: &AtomicBool,
) -> Vec<DirectUnpackResult> {
    let mut results: Vec<DirectUnpackResult> = Vec::new();
    let rt = tokio::runtime::Handle::current();

    // Wait for the first volume of any set to appear.
    loop {
        if killed.load(Ordering::Acquire) {
            return results;
        }

        let first_set = {
            let st = state.lock();
            // Find a set that has volume 0 ready and hasn't been processed yet.
            st.sets
                .iter()
                .find(|(name, set)| {
                    set.volumes.contains_key(&0) && !results.iter().any(|r| r.set_name == **name)
                })
                .map(|(name, set)| (name.clone(), set.volumes[&0].clone()))
        };

        if let Some((set_name, first_vol_path)) = first_set {
            info!(
                set = %set_name,
                first_volume = %first_vol_path.display(),
                "Starting direct unpack"
            );

            let result = unpack_set(
                unrar_bin,
                &set_name,
                &first_vol_path,
                output_dir,
                password,
                state,
                volume_ready,
                killed,
                &rt,
            );

            let success = result.success;
            results.push(result);

            if !success || killed.load(Ordering::Acquire) {
                return results;
            }

            // Check for more sets.
            continue;
        }

        // No set ready yet. Check if we should stop waiting.
        {
            let st = state.lock();
            if st.download_finished {
                // Check if there are unprocessed sets with volume 0 ready.
                let has_pending = st.sets.iter().any(|(name, set)| {
                    set.volumes.contains_key(&0) && !results.iter().any(|r| r.set_name == **name)
                });
                if !has_pending {
                    break;
                }
                continue;
            }
        }

        // Wait for a new volume to arrive.
        rt.block_on(volume_ready.notified());
    }

    results
}

/// Process a single RAR set: spawn unrar, feed volumes as they become available.
#[expect(
    clippy::too_many_arguments,
    reason = "processes one RAR set with the unrar command, the set's paths and password, and the shared state/notify/kill/runtime handles it must watch while volumes stream in"
)]
fn unpack_set(
    unrar_bin: &str,
    set_name: &str,
    first_volume: &Path,
    output_dir: &Path,
    password: Option<&str>,
    state: &Mutex<DirectUnpackState>,
    volume_ready: &Notify,
    killed: &AtomicBool,
    rt: &tokio::runtime::Handle,
) -> DirectUnpackResult {
    // Create output directory.
    if let Err(e) = std::fs::create_dir_all(output_dir) {
        return DirectUnpackResult {
            set_name: set_name.to_string(),
            success: false,
            error: Some(format!("Failed to create output dir: {e}")),
            password_required: false,
        };
    }

    // unrar 6+ reads the password from stdin after a bare `-p`, which keeps it
    // out of `ps` and /proc/<pid>/cmdline. Older builds get `-p<pw>`. A
    // password with a line break cannot be sent as one line.
    let password = password.filter(|pw| !pw.is_empty());
    let stdin_password = password
        .filter(|pw| !pw.contains(['\n', '\r']) && extractor_reads_password_from_stdin(unrar_bin));
    let pw_flag = match (password, stdin_password) {
        (None, _) => "-p-".to_string(),
        (Some(_), Some(_)) => "-p".to_string(),
        (Some(pw), None) => format!("-p{pw}"),
    };

    // Spawn unrar with -vp (pause between volumes).
    // -o+ = overwrite, -y = assume yes, -vp = pause between volumes
    let mut child = match Command::new(unrar_bin)
        .envs(nzb_postproc::unpack::extractor_locale())
        .args(["x", "-o+", "-y", "-vp"])
        .arg(&pw_flag)
        .arg(first_volume)
        .arg(format!("{}/", output_dir.display()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return DirectUnpackResult {
                set_name: set_name.to_string(),
                success: false,
                error: Some(format!("Failed to spawn unrar: {e}")),
                password_required: false,
            };
        }
    };

    // Answer the password prompt before anything else; unrar asks for it
    // first. Stdin stays open afterwards for the volume prompts.
    if let (Some(pw), Some(stdin)) = (stdin_password, child.stdin.as_mut())
        && let Err(e) = stdin
            .write_all(format!("{pw}\n").as_bytes())
            .and_then(|()| stdin.flush())
    {
        warn!(set = %set_name, error = %e, "Failed to write the archive password to unrar");
    }

    let result = drive_unrar(
        &mut child,
        set_name,
        usize::from(stdin_password.is_some()),
        state,
        volume_ready,
        killed,
        rt,
    );

    // Ensure child is cleaned up.
    let _ = child.kill();
    let _ = child.wait();

    // unrar restores the archive's stored (often owner-only) modes; give the
    // output the same permissions as every other file we write.
    if result.success
        && let Err(e) = normalize_extracted_permissions(output_dir)
    {
        warn!(set = %set_name, error = %e, "Failed to normalise extracted file permissions");
    }

    result
}

/// Drive the unrar process: read output, detect prompts, feed volumes.
fn drive_unrar(
    child: &mut Child,
    set_name: &str,
    answered_password_prompts: usize,
    state: &Mutex<DirectUnpackState>,
    volume_ready: &Notify,
    killed: &AtomicBool,
    rt: &tokio::runtime::Handle,
) -> DirectUnpackResult {
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");
    let (output_tx, output_rx) = mpsc::channel();
    spawn_output_reader(stdout, output_tx.clone());
    spawn_output_reader(stderr, output_tx);

    let mut next_volume: u32 = 1; // Volume 0 is already being processed.
    // The password prompt we answered up front appears in the first output
    // only; any further prompt means the password was rejected.
    let mut answered_password_prompts = answered_password_prompts;
    let mut output_buf = String::with_capacity(1024);
    let mut last_output = Instant::now();

    loop {
        if killed.load(Ordering::Acquire) {
            return failed_result(set_name, "Aborted");
        }

        match output_rx.recv_timeout(ABORT_POLL_INTERVAL) {
            Ok(bytes) => {
                last_output = Instant::now();
                output_buf.push_str(&String::from_utf8_lossy(&bytes));

                // Prompts are not consistently newline-terminated and, in newer
                // unrar releases, can arrive on stderr. Inspect every chunk.
                if output_buf.contains("All OK") {
                    info!(set = %set_name, "Direct unpack complete — All OK");
                    return DirectUnpackResult {
                        set_name: set_name.to_string(),
                        success: true,
                        error: None,
                        password_required: false,
                    };
                }

                if let Some(pattern) = UNRAR_ERROR_PATTERNS
                    .iter()
                    .find(|pattern| output_buf.contains(**pattern))
                {
                    error!(set = %set_name, error = %output_buf.trim(), "Direct unpack error detected");
                    let mut result = failed_result(set_name, &format!("unrar reported {pattern}"));
                    result.password_required = UNRAR_PASSWORD_PATTERNS.contains(pattern);
                    return result;
                }

                if output_buf.matches("Enter password").count() > answered_password_prompts {
                    warn!(set = %set_name, "Unrar asked for the archive password again — aborting");
                    let mut result = failed_result(set_name, "unrar rejected the archive password");
                    result.password_required = true;
                    return result;
                }

                if is_volume_prompt(&output_buf) {
                    debug!(set = %set_name, next_volume, "Unrar requesting next volume");
                    match wait_for_volume(set_name, next_volume, state, volume_ready, killed, rt) {
                        Ok(()) => {
                            if let Err(e) = stdin.write_all(b"C\n") {
                                error!(error = %e, "Failed to write to unrar stdin");
                                return failed_result(set_name, &format!("stdin write error: {e}"));
                            }
                            let _ = stdin.flush();
                            next_volume += 1;
                            output_buf.clear();
                            answered_password_prompts = 0;
                        }
                        Err(e) => {
                            let _ = stdin.write_all(b"Q\n");
                            let _ = stdin.flush();
                            return failed_result(set_name, &e);
                        }
                    }
                } else if output_buf.contains("[R]etry, [A]bort") {
                    warn!(set = %set_name, "Unrar retry prompt — aborting");
                    let _ = stdin.write_all(b"A\n");
                    let _ = stdin.flush();
                    return failed_result(set_name, "Unrar requested retry — aborted");
                } else if output_buf.len() > 8192 {
                    // Keep enough trailing output for a prompt split across reads
                    // without allowing noisy tool output to grow unbounded.
                    output_buf.drain(..4096);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_output.elapsed() >= EXIT_CHECK_DELAY
                    && let Ok(Some(status)) = child.try_wait()
                {
                    return result_from_exit_status(set_name, status);
                }
                if last_output.elapsed() >= DIRECT_UNPACK_IDLE_TIMEOUT {
                    let _ = child.kill();
                    return failed_result(
                        set_name,
                        "unrar stopped producing output and was terminated after five minutes",
                    );
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    // Process exited without "All OK". Check exit status.
    match child.wait() {
        Ok(status) => result_from_exit_status(set_name, status),
        Err(e) => failed_result(set_name, &format!("Failed to wait on unrar: {e}")),
    }
}

fn spawn_output_reader<R>(mut reader: R, sender: mpsc::Sender<Vec<u8>>)
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut buffer = [0_u8; 1024];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) if sender.send(buffer[..count].to_vec()).is_err() => break,
                Ok(_) => {}
            }
        }
    });
}

fn is_volume_prompt(output: &str) -> bool {
    let output = output.to_ascii_lowercase();
    (output.contains("[c]ontinue") && output.contains("[q]uit"))
        || (output.contains("insert disk")
            && (output.contains("continue") || output.contains("press c")))
        || (output.contains("next volume")
            && (output.contains("continue") || output.contains("press c")))
}

fn failed_result(set_name: &str, error: &str) -> DirectUnpackResult {
    DirectUnpackResult {
        set_name: set_name.to_string(),
        success: false,
        error: Some(error.to_string()),
        password_required: false,
    }
}

fn result_from_exit_status(set_name: &str, status: std::process::ExitStatus) -> DirectUnpackResult {
    if status.success() {
        DirectUnpackResult {
            set_name: set_name.to_string(),
            success: true,
            error: None,
            password_required: false,
        }
    } else {
        let mut result = failed_result(set_name, &format!("unrar exited with status {status}"));
        // unrar exit code 11 is RARX_BADPWD: missing or wrong password.
        result.password_required = status.code() == Some(11);
        result
    }
}

/// Wait until the requested volume is available or determine it will never arrive.
fn wait_for_volume(
    set_name: &str,
    volume_number: u32,
    state: &Mutex<DirectUnpackState>,
    volume_ready: &Notify,
    killed: &AtomicBool,
    rt: &tokio::runtime::Handle,
) -> Result<(), String> {
    loop {
        if killed.load(Ordering::Acquire) {
            return Err("Aborted".to_string());
        }

        // Check if volume is available.
        {
            let st = state.lock();
            if let Some(set) = st.sets.get(set_name)
                && set.volumes.contains_key(&volume_number)
            {
                return Ok(());
            }

            // If download is finished and volume still not available, it's missing.
            if st.download_finished {
                return Err(format!(
                    "Volume {volume_number} of set '{set_name}' not available after download completed"
                ));
            }
        }

        // Wait for notification with a timeout. This handles the case where
        // the notification arrived between our check and the wait.
        let notified = volume_ready.notified();
        let timeout = std::time::Duration::from_secs(30);
        match rt.block_on(async { tokio::time::timeout(timeout, notified).await }) {
            Ok(()) => {} // Notified — re-check.
            Err(_) => {
                debug!(
                    set = %set_name,
                    volume = volume_number,
                    "Timeout waiting for volume — retrying"
                );
                // Timeout but download not finished — keep waiting.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_patterns_are_non_empty() {
        for pattern in UNRAR_ERROR_PATTERNS {
            assert!(!pattern.is_empty());
        }
    }

    #[test]
    fn volume_prompts_are_recognised_across_unrar_versions() {
        assert!(is_volume_prompt(
            "Insert disk with part002.rar [C]ontinue, [Q]uit"
        ));
        assert!(is_volume_prompt(
            "Insert disk with next volume. Press C to continue or Q to quit"
        ));
        assert!(is_volume_prompt(
            "Next volume is required; press C to continue"
        ));
    }

    #[test]
    fn normal_output_is_not_mistaken_for_a_volume_prompt() {
        assert!(!is_volume_prompt("Extracting video.mkv"));
        assert!(!is_volume_prompt("Continue downloading articles"));
        assert!(!is_volume_prompt("Press C to cancel"));
    }

    #[cfg(unix)]
    fn fake_unrar(script: &str) -> (tempfile::TempDir, PathBuf) {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unrar");
        std::fs::write(&path, script).unwrap();
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).unwrap();
        (dir, path)
    }

    #[cfg(unix)]
    #[test]
    fn direct_unpack_continues_when_modern_prompt_is_written_to_stderr() {
        let (script_dir, unrar) = fake_unrar(
            "#!/bin/sh\nprintf 'Insert disk with next volume. Press C to continue or Q to quit' >&2\nIFS= read -r answer\n[ \"$answer\" = C ] || exit 9\nprintf 'All OK\\n'\n",
        );
        let output_dir = tempfile::tempdir().unwrap();
        let first_volume = script_dir.path().join("movie.part001.rar");
        std::fs::write(&first_volume, b"first").unwrap();
        let second_volume = script_dir.path().join("movie.part002.rar");
        std::fs::write(&second_volume, b"second").unwrap();
        let state = Mutex::new(DirectUnpackState {
            sets: BTreeMap::from([(
                "movie".to_string(),
                RarSetState {
                    set_name: "movie".to_string(),
                    volumes: BTreeMap::from([(0, first_volume.clone()), (1, second_volume)]),
                },
            )]),
            download_finished: false,
        });
        let notify = Notify::new();
        let killed = AtomicBool::new(false);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let result = unpack_set(
            unrar.to_str().unwrap(),
            "movie",
            &first_volume,
            output_dir.path(),
            None,
            &state,
            &notify,
            &killed,
            runtime.handle(),
        );

        assert!(result.success, "{result:?}");
    }

    #[cfg(unix)]
    #[test]
    fn direct_unpack_normalises_owner_only_modes() {
        use std::os::unix::fs::PermissionsExt;
        let (script_dir, unrar) = fake_unrar(
            "#!/bin/sh\nfor a; do out=$a; done\nmkdir -p \"$out/extras\"\nprintf x > \"$out/extras/movie.mkv\"\nchmod 700 \"$out/extras/movie.mkv\" \"$out/extras\"\nprintf 'All OK\\n'\n",
        );
        let output_dir = tempfile::tempdir().unwrap();
        let first_volume = script_dir.path().join("movie.part001.rar");
        std::fs::write(&first_volume, b"first").unwrap();
        let state = Mutex::new(DirectUnpackState {
            sets: BTreeMap::from([(
                "movie".to_string(),
                RarSetState {
                    set_name: "movie".to_string(),
                    volumes: BTreeMap::from([(0, first_volume.clone())]),
                },
            )]),
            download_finished: true,
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = unpack_set(
            unrar.to_str().unwrap(),
            "movie",
            &first_volume,
            output_dir.path(),
            None,
            &state,
            &Notify::new(),
            &AtomicBool::new(false),
            runtime.handle(),
        );
        assert!(result.success, "{result:?}");

        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let probe = script_dir.path().join("probe");
        std::fs::write(&probe, b"").unwrap();
        let probe_dir = script_dir.path().join("probe-dir");
        std::fs::create_dir(&probe_dir).unwrap();
        assert_eq!(
            mode(&output_dir.path().join("extras/movie.mkv")),
            mode(&probe)
        );
        assert_eq!(mode(&output_dir.path().join("extras")), mode(&probe_dir));
    }

    #[cfg(unix)]
    #[test]
    fn direct_unpack_fails_on_error_written_to_stderr() {
        let (script_dir, unrar) =
            fake_unrar("#!/bin/sh\nprintf 'Cannot open archive\\n' >&2\nexit 2\n");
        let output_dir = tempfile::tempdir().unwrap();
        let first_volume = script_dir.path().join("movie.part001.rar");
        std::fs::write(&first_volume, b"first").unwrap();
        let state = Mutex::new(DirectUnpackState {
            sets: BTreeMap::new(),
            download_finished: true,
        });
        let notify = Notify::new();
        let killed = AtomicBool::new(false);
        let runtime = tokio::runtime::Runtime::new().unwrap();

        let result = unpack_set(
            unrar.to_str().unwrap(),
            "movie",
            &first_volume,
            output_dir.path(),
            None,
            &state,
            &notify,
            &killed,
            runtime.handle(),
        );

        assert!(!result.success);
        assert_eq!(result.error.as_deref(), Some("unrar reported Cannot open"));
    }

    /// Runs `unpack_set` on a one-volume set with `unrar` and `password`.
    #[cfg(unix)]
    fn unpack_one_volume(script: &str, password: Option<&str>) -> DirectUnpackResult {
        let (script_dir, unrar) = fake_unrar(script);
        let output_dir = tempfile::tempdir().unwrap();
        let first_volume = script_dir.path().join("movie.part001.rar");
        std::fs::write(&first_volume, b"first").unwrap();
        let state = Mutex::new(DirectUnpackState {
            sets: BTreeMap::from([(
                "movie".to_string(),
                RarSetState {
                    set_name: "movie".to_string(),
                    volumes: BTreeMap::from([(0, first_volume.clone())]),
                },
            )]),
            download_finished: true,
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        unpack_set(
            unrar.to_str().unwrap(),
            "movie",
            &first_volume,
            output_dir.path(),
            password,
            &state,
            &Notify::new(),
            &AtomicBool::new(false),
            runtime.handle(),
        )
    }

    /// A stand-in for unrar >= 6: prints its banner when probed with no
    /// arguments, refuses a password on the command line and reads it from
    /// stdin after `-p`.
    #[cfg(unix)]
    const STDIN_PASSWORD_UNRAR: &str = "#!/bin/sh\n\
        if [ $# -eq 0 ]; then echo 'UNRAR 7.20 freeware'; exit 0; fi\n\
        for a; do case \"$a\" in *s3cr3t*) echo 'password leaked into argv' >&2; exit 7;; esac; done\n\
        printf 'Enter password (will not be echoed): ' >&2\n\
        IFS= read -r pw\n\
        if [ \"$pw\" = 's3cr3t' ]; then printf 'All OK\\n'; exit 0; fi\n\
        printf 'Incorrect password for movie.mkv\\n' >&2\n\
        IFS= read -r again\nexit 11\n";

    #[cfg(unix)]
    #[test]
    fn direct_unpack_feeds_the_password_on_stdin() {
        let result = unpack_one_volume(STDIN_PASSWORD_UNRAR, Some("s3cr3t"));
        assert!(result.success, "{result:?}");
        assert!(!result.password_required);
    }

    #[cfg(unix)]
    #[test]
    fn direct_unpack_wrong_password_is_typed() {
        let result = unpack_one_volume(STDIN_PASSWORD_UNRAR, Some("wrong"));
        assert!(!result.success);
        assert!(result.password_required, "{result:?}");
    }

    #[cfg(unix)]
    #[test]
    fn direct_unpack_other_errors_are_not_password_errors() {
        let result = unpack_one_volume(
            "#!/bin/sh\nprintf 'Cannot open archive\\n' >&2\nexit 2\n",
            None,
        );
        assert!(!result.success);
        assert!(!result.password_required);
    }

    /// An unpacker whose `unrar` has started and waits for a second volume,
    /// with the process ID the script wrote.
    #[cfg(unix)]
    fn waiting_unpacker(dir: &Path, unrar: &Path) -> (DirectUnpacker, String) {
        let unpacker = DirectUnpacker::with_extractor(
            unrar.to_str().unwrap().to_string(),
            dir,
            &dir.join("out"),
            None,
        );
        unpacker.add_volume("movie", 0, dir.join("movie.part01.rar"));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
            if pid.ends_with('\n') {
                return (unpacker, pid.trim().to_string());
            }
            assert!(Instant::now() < deadline, "unrar never started");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn process_exists(pid: &str) -> bool {
        Command::new("sh")
            .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", pid])
            .status()
            .unwrap()
            .success()
    }

    /// Writes its process ID beside the first volume, then waits for the next.
    #[cfg(unix)]
    const WAITING_UNRAR: &str = "#!/bin/sh\n\
        for a; do case \"$a\" in *.rar) dir=$(dirname \"$a\");; esac; done\n\
        echo $$ > \"$dir/pid\"\n\
        printf 'Insert disk with movie.part02.rar [C]ontinue, [Q]uit '\n\
        IFS= read -r answer\nexit 255\n";

    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_waits_until_unrar_is_gone() {
        let (dir, unrar) = fake_unrar(WAITING_UNRAR);
        let (unpacker, pid) = waiting_unpacker(dir.path(), &unrar);
        assert!(process_exists(&pid));
        unpacker.stop();
        assert!(!process_exists(&pid));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn stopping_works_on_a_single_worker() {
        let (dir, unrar) = fake_unrar(WAITING_UNRAR);
        let (unpacker, pid) = waiting_unpacker(dir.path(), &unrar);
        tokio::spawn(async move { unpacker.stop() }).await.unwrap();
        assert!(!process_exists(&pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_an_unpacker_ends_unrar() {
        let (dir, unrar) = fake_unrar(WAITING_UNRAR);
        let (unpacker, pid) = waiting_unpacker(dir.path(), &unrar);
        drop(unpacker);
        let deadline = Instant::now() + Duration::from_secs(20);
        while process_exists(&pid) {
            assert!(Instant::now() < deadline, "unrar outlived its unpacker");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[test]
    fn test_direct_unpack_state_basics() {
        let state = DirectUnpackState {
            sets: BTreeMap::new(),
            download_finished: false,
        };
        assert!(state.sets.is_empty());
        assert!(!state.download_finished);
    }

    #[test]
    fn test_rar_set_state_volume_tracking() {
        let mut set = RarSetState {
            set_name: "movie".to_string(),
            volumes: BTreeMap::new(),
        };

        set.volumes
            .insert(0, PathBuf::from("/tmp/movie.part001.rar"));
        set.volumes
            .insert(1, PathBuf::from("/tmp/movie.part002.rar"));

        assert!(set.volumes.contains_key(&0));
        assert!(set.volumes.contains_key(&1));
        assert!(!set.volumes.contains_key(&2));
    }

    #[tokio::test]
    async fn test_direct_unpacker_no_unrar() {
        // If unrar is not found, new() returns None.
        // We can't easily test this without mocking PATH, but we can verify
        // the constructor doesn't panic.
        let work_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        // This will return Some if unrar is installed, None otherwise.
        // Either way, it shouldn't panic.
        let _du = DirectUnpacker::new(work_dir.path(), output_dir.path(), None);
    }

    #[tokio::test]
    async fn test_direct_unpacker_abort() {
        let work_dir = tempfile::tempdir().unwrap();
        let output_dir = tempfile::tempdir().unwrap();

        if let Some(du) = DirectUnpacker::new(work_dir.path(), output_dir.path(), None) {
            // Abort immediately — should complete without hanging.
            du.abort();
            let results = du.finish().await;
            // Should get empty or aborted results.
            for r in &results {
                assert!(!r.success);
            }
        }
    }
}

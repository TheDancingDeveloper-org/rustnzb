//! Archive extraction: RAR, 7z, TAR, ZIP.
//!
//! - RAR: Shell out to `unrar` binary
//! - 7z: Shell out to `7z`/`7zz`/`7za` binary
//! - ZIP: Uses std::fs + zip crate

use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::process::Command;
use tracing::{info, warn};

#[derive(Debug, thiserror::Error)]
#[error("archive password required")]
pub(crate) struct ArchivePasswordRequired;

/// Result of an unpack operation.
#[derive(Debug)]
pub struct UnpackResult {
    pub success: bool,
    pub files_extracted: Vec<String>,
    pub output: String,
    /// Captured stderr from the extractor, retained for actionable history
    /// diagnostics when a command exits non-zero.
    pub error_output: String,
}

/// How an archive password reaches the extractor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PasswordArg {
    /// No password is known.
    None,
    /// Written to the extractor's stdin (one line, then EOF), so it never
    /// appears in `ps` or `/proc/<pid>/cmdline`.
    Stdin,
    /// Passed as `-p<password>`, visible to other local users through `ps`
    /// and `/proc/<pid>/cmdline`. Used only for extractors that are not known
    /// to read a piped password (see `docs/KNOWN_ISSUES.md`).
    Argv(String),
}

impl PasswordArg {
    /// The password to write to stdin, if any.
    fn stdin_password<'a>(&self, password: Option<&'a str>) -> Option<&'a str> {
        match self {
            Self::Stdin => password,
            _ => None,
        }
    }

    /// How many password prompts the caller answers itself.
    fn answered_prompts(&self) -> usize {
        usize::from(*self == Self::Stdin)
    }
}

/// Choose how to hand `password` to the extractor `bin`.
async fn password_arg_for(bin: &str, password: Option<&str>) -> PasswordArg {
    let Some(password) = password.filter(|pw| !pw.is_empty()) else {
        return PasswordArg::None;
    };
    // A password is read as one line, so one containing a line break can only
    // be passed as an argument.
    if !password.contains(['\n', '\r']) {
        let probe_bin = bin.to_string();
        if tokio::task::spawn_blocking(move || extractor_reads_password_from_stdin(&probe_bin))
            .await
            .unwrap_or(false)
        {
            return PasswordArg::Stdin;
        }
    }
    PasswordArg::Argv(password.to_string())
}

/// Whether the extractor `bin` reads a password from a piped stdin when it
/// prompts for one (unrar given `-p` with no value; 7-Zip on an encrypted
/// archive), instead of from the terminal.
///
/// Decided from the banner it prints when run with no arguments, and cached
/// per binary. Verified behaviour: rarlab UNRAR 6.21 and 7.20 and 7-Zip 25.01
/// read the piped line even with a controlling terminal. Older unrar
/// releases, unrar-free and p7zip 16.02 (which uses `getpass`, i.e. the
/// terminal) are treated as unsupported and get the password as an argument.
pub fn extractor_reads_password_from_stdin(bin: &str) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};

    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(&known) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(bin) {
        return known;
    }
    let supported = std::process::Command::new(bin)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map(|output| {
            let mut banner = String::from_utf8_lossy(&output.stdout).into_owned();
            banner.push('\n');
            banner.push_str(&String::from_utf8_lossy(&output.stderr));
            banner_reads_password_from_stdin(&banner)
        })
        .unwrap_or(false);
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(bin.to_string(), supported);
    supported
}

/// Parse an extractor banner: rarlab `UNRAR`/`RAR` 6 or later, or 7-Zip 21
/// or later (the first 7-Zip release for Linux; not p7zip).
fn banner_reads_password_from_stdin(banner: &str) -> bool {
    if banner.contains("p7zip") {
        return false;
    }
    for line in banner.lines() {
        let line = line.trim();
        let (rest, min_major) = if let Some(rest) = line
            .strip_prefix("UNRAR ")
            .or_else(|| line.strip_prefix("RAR "))
        {
            (rest, 6)
        } else if let Some(rest) = line.strip_prefix("7-Zip") {
            (rest, 21)
        } else {
            continue;
        };
        let major = rest.split_whitespace().find_map(|token| {
            token
                .split_once('.')
                .and_then(|(major, _)| major.parse::<u32>().ok())
        });
        if let Some(major) = major {
            return major >= min_major;
        }
    }
    false
}

/// The environment an extractor needs to read passwords as UTF-8.
///
/// On Linux, unrar decodes them by its locale. Without one, as in a bare
/// service, it aborts on a non-ASCII password from stdin and refuses a correct
/// one from argv.
pub fn extractor_locale() -> Option<(&'static str, &'static str)> {
    let locale = ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty());
    (cfg!(target_os = "linux") && !is_utf8_locale(locale.as_deref()))
        .then_some(("LC_ALL", "C.UTF-8"))
}

fn is_utf8_locale(locale: Option<&std::ffi::OsStr>) -> bool {
    locale.is_some_and(|locale| {
        let locale = locale.to_string_lossy().to_ascii_lowercase();
        locale.contains("utf-8") || locale.contains("utf8")
    })
}

/// Run an extractor, writing `stdin_password` (if any) as a single line to
/// its stdin and then closing it. Closing matters: a wrong password makes the
/// extractor fail or hit EOF on a re-prompt instead of waiting for input.
async fn run_extractor(
    bin: &str,
    args: Vec<String>,
    stdin_password: Option<&str>,
) -> std::io::Result<std::process::Output> {
    let mut command = Command::new(bin);
    command
        .args(args)
        .envs(extractor_locale())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Some(password) = stdin_password else {
        return command.stdin(Stdio::null()).output().await;
    };
    let mut child = command.stdin(Stdio::piped()).kill_on_drop(true).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        use tokio::io::AsyncWriteExt;
        // The line is far below the pipe buffer size, so this cannot block on
        // an extractor that is busy writing output. An extractor that never
        // asks (an unencrypted 7z) may already have exited: ignore EPIPE.
        let _ = stdin.write_all(format!("{password}\n").as_bytes()).await;
        let _ = stdin.shutdown().await;
    }
    child.wait_with_output().await
}

/// The `-p` switch for unrar: `-p-` (never prompt) without a password, bare
/// `-p` (prompt, answered on stdin) or `-p<pw>`.
fn unrar_password_flag(password: &PasswordArg) -> String {
    match password {
        PasswordArg::None => "-p-".to_string(),
        PasswordArg::Stdin => "-p".to_string(),
        PasswordArg::Argv(pw) => format!("-p{pw}"),
    }
}

/// The `-p` switch for 7z. Without a password and in stdin mode there is
/// none: 7z prompts by itself when the archive turns out to be encrypted.
fn sevenz_password_arg(password: &PasswordArg) -> Option<String> {
    match password {
        PasswordArg::Argv(pw) => Some(format!("-p{pw}")),
        PasswordArg::None | PasswordArg::Stdin => None,
    }
}

fn rar_extract_args_with_7z(
    rar_file: &Path,
    output_dir: &Path,
    password: &PasswordArg,
) -> Vec<String> {
    let mut args = vec![
        "x".to_string(),
        "-y".to_string(),
        format!("-o{}", output_dir.display()),
        rar_file.display().to_string(),
    ];
    if let Some(flag) = sevenz_password_arg(password) {
        args.insert(2, flag);
    }
    args
}

fn rar_extract_args_with_unrar(
    rar_file: &Path,
    output_dir: &Path,
    password: &PasswordArg,
) -> Vec<String> {
    vec![
        "x".to_string(),
        "-o+".to_string(),
        "-y".to_string(),
        unrar_password_flag(password),
        "-ai".to_string(),
        "-idp".to_string(),
        rar_file.display().to_string(),
        output_dir.display().to_string(),
    ]
}

fn sevenz_extract_args(
    archive_file: &Path,
    output_dir: &Path,
    password: &PasswordArg,
) -> Vec<String> {
    let mut args = vec![
        "x".to_string(),
        "-y".to_string(),
        format!("-o{}", output_dir.display()),
        archive_file.display().to_string(),
    ];
    if let Some(flag) = sevenz_password_arg(password) {
        args.insert(2, flag);
    }
    args
}

/// Whether the extractor asked for a password more often than we answered:
/// with `-p` on stdin, unrar and 7z always print one prompt we answer.
fn unanswered_password_prompt(output: &str, password: &PasswordArg) -> bool {
    output.matches("Enter password").count() > password.answered_prompts()
}

/// Whether a failed unrar run was a missing or wrong password. unrar 6/7
/// print `Incorrect password for <file>` and exit with code 11 (RARX_BADPWD).
fn unrar_password_failure(exit_code: Option<i32>, output: &str, password: &PasswordArg) -> bool {
    exit_code == Some(11)
        || output.contains("Incorrect password")
        || output.contains("password is incorrect")
        || output.contains("Encrypted file")
        // RAR4 has no password check value, so a wrong password shows up as a
        // checksum error: "Checksum error in the encrypted file <f>. Corrupt
        // file or wrong password."
        || output.contains("in the encrypted file")
        || unanswered_password_prompt(output, password)
}

/// Whether a failed 7z run was a missing or wrong password.
fn sevenz_password_failure(output: &str, password: &PasswordArg) -> bool {
    SEVENZ_PASSWORD_PATTERNS
        .iter()
        .any(|pattern| output.contains(pattern))
        || unanswered_password_prompt(output, password)
}

/// Return the regular files currently present below an extraction directory.
/// Extractors do not expose a portable machine-readable file list, so a
/// before/after snapshot is more reliable than parsing localized console text.
fn output_files(root: &Path) -> std::io::Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    let mut directories = vec![root.to_path_buf()];

    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file() {
                files.insert(path);
            }
        }
    }

    Ok(files)
}

/// Reject links, unsafe filenames, and non-directory path components left by
/// an external extractor. Native formats are checked before each write; this
/// is the equivalent postcondition for unrar/7z, whose archive member lists
/// are not exposed through a stable API.
fn validate_extraction_tree(root: &Path) -> anyhow::Result<()> {
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str.chars().any(char::is_control)
                || name_str
                    .chars()
                    .any(nzb_core::path::is_bidi_or_invisible_control)
            {
                anyhow::bail!(
                    "archive extraction produced unsafe filename `{}`",
                    path.display()
                );
            }
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                anyhow::bail!(
                    "archive extraction produced a symbolic link `{}`",
                    path.display()
                );
            }
            if file_type.is_dir() {
                directories.push(path);
            } else if !file_type.is_file() {
                anyhow::bail!(
                    "archive extraction produced unsupported path `{}`",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

fn newly_extracted_files(
    output_dir: &Path,
    before: &HashSet<PathBuf>,
) -> std::io::Result<Vec<String>> {
    let mut files = output_files(output_dir)?
        .difference(before)
        .map(|path| path.to_string_lossy().to_string())
        .collect::<Vec<_>>();
    files.sort();
    Ok(files)
}

fn safe_archive_output_path(root: &Path, name: &str, kind: &str) -> anyhow::Result<PathBuf> {
    nzb_core::path::safe_join(root, name)
        .ok_or_else(|| anyhow::anyhow!("{kind} archive contains unsafe path `{name}`"))
}

fn reject_symlinked_path(root: &Path, path: &Path) -> anyhow::Result<()> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| anyhow::anyhow!("archive path is outside extraction directory"))?;
    let mut current = root.to_path_buf();
    if let Ok(metadata) = std::fs::symlink_metadata(&current)
        && metadata.file_type().is_symlink()
    {
        anyhow::bail!("archive extraction directory is a symbolic link");
    }

    for component in relative.components() {
        current.push(component.as_os_str());
        let Ok(metadata) = std::fs::symlink_metadata(&current) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            anyhow::bail!("archive path crosses a symbolic link");
        }
        if current != path && !metadata.is_dir() {
            anyhow::bail!("archive path crosses a non-directory");
        }
    }
    Ok(())
}

/// Give everything an external extractor wrote below `root` the same modes
/// as any other file this process creates, except the other-write bit is
/// always cleared: files `(0o666 & !umask) & !0o002` and directories
/// `(0o777 & !umask) & !0o002`. A container running with umask 0 would
/// otherwise get 0666 and 0777.
///
/// unrar and 7z restore the mode bits stored in the archive, which are
/// often owner-only (0700). That makes extracted media unreadable by a
/// media server running as another user. `root` itself and symlinks are
/// left untouched. No-op on non-Unix platforms.
///
/// Best effort, see [`normalize_with_umask`]: the files are usable even when
/// this returns an error, so callers should only log it. Walks the whole tree;
/// call it from a blocking thread.
pub fn normalize_extracted_permissions(root: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        normalize_with_umask(root, read_process_umask())?;
    }
    #[cfg(not(unix))]
    let _ = root;
    Ok(())
}

/// Apply `umask` to the modes of files and directories under `root`.
///
/// Some CIFS, FUSE and NAS mounts refuse `chmod`, so an entry that fails does
/// not stop the others. The error returned at the end says how many entries
/// failed and why the first one did.
///
/// Split out from [`normalize_extracted_permissions`] so tests can pass an
/// umask without calling `umask(2)`, which is process-global and would let
/// another thread create a world-writable file in the window.
#[cfg(unix)]
pub fn normalize_with_umask(root: &Path, umask: u32) -> std::io::Result<()> {
    normalize_tree(root, umask, set_mode).into_result()
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

/// What a best-effort [`normalize_tree`] pass could not do.
#[cfg(unix)]
#[derive(Debug, Default)]
struct NormalizeSummary {
    failures: usize,
    first_error: Option<std::io::Error>,
}

#[cfg(unix)]
impl NormalizeSummary {
    fn record(&mut self, path: &Path, error: &std::io::Error) {
        self.failures += 1;
        self.first_error.get_or_insert_with(|| {
            std::io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        });
    }

    fn into_result(self) -> std::io::Result<()> {
        match self.first_error {
            None => Ok(()),
            Some(first) => Err(std::io::Error::new(
                first.kind(),
                format!("{} failed, first error: {first}", self.failures),
            )),
        }
    }
}

/// Walk `root` and `chmod` every file and directory below it, carrying on
/// past entries that fail.
#[cfg(unix)]
fn normalize_tree(
    root: &Path,
    umask: u32,
    chmod: impl Fn(&Path, u32) -> std::io::Result<()>,
) -> NormalizeSummary {
    // Always clear other-write, even when the process umask is 0.
    let file_mode = (0o666 & !umask) & !0o002;
    let dir_mode = (0o777 & !umask) & !0o002;
    let mut summary = NormalizeSummary::default();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let entries = match std::fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) => {
                summary.record(&directory, &error);
                continue;
            }
        };
        for entry in entries {
            let (path, file_type) = match entry.and_then(|e| Ok((e.path(), e.file_type()?))) {
                Ok(entry) => entry,
                Err(error) => {
                    summary.record(&directory, &error);
                    continue;
                }
            };
            let mode = if file_type.is_dir() {
                dir_mode
            } else if file_type.is_file() {
                file_mode
            } else {
                continue;
            };
            if let Err(error) = chmod(&path, mode) {
                summary.record(&path, &error);
            }
            if file_type.is_dir() {
                directories.push(path);
            }
        }
    }
    summary
}

/// The process umask, found without ever calling `umask(2)`: that call sets
/// the mask for the whole process, so another thread could create a
/// world-writable file in the window.
#[cfg(unix)]
fn read_process_umask() -> u32 {
    let status = std::fs::read_to_string("/proc/self/status").ok();
    resolve_umask(status.as_deref(), probe_umask)
}

/// Take the umask from the text of `/proc/self/status`, else from `probe`,
/// else assume the strictest usual one, so that files which should be private
/// never become readable by others.
#[cfg(unix)]
fn resolve_umask(status: Option<&str>, probe: impl FnOnce() -> std::io::Result<u32>) -> u32 {
    const FAIL_CLOSED: u32 = 0o077;
    if let Some(umask) = status.and_then(parse_status_umask) {
        return umask;
    }
    probe().unwrap_or_else(|error| {
        warn!(
            error = %error,
            "Could not determine the umask; extracted files will be readable by their owner only"
        );
        FAIL_CLOSED
    })
}

/// The `Umask:` line of `/proc/self/status`. `None` when it is missing (Linux
/// before 4.7) or malformed.
#[cfg(unix)]
fn parse_status_umask(status: &str) -> Option<u32> {
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))?;
    let umask = u32::from_str_radix(value.trim(), 8).ok()?;
    Some(umask & 0o777)
}

/// Find the umask from the modes the kernel gives a new file and directory
/// inside a private temporary directory. A file is created without execute
/// bits, so only the directory shows whether the umask masks those.
#[cfg(unix)]
fn probe_umask() -> std::io::Result<u32> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};

    let private = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o666)
        .open(private.path().join("file"))?;
    let file_mode = file.metadata()?.permissions().mode();
    let dir = private.path().join("dir");
    std::fs::DirBuilder::new().mode(0o777).create(&dir)?;
    let dir_mode = std::fs::metadata(&dir)?.permissions().mode();
    Ok((0o666 & !file_mode) | (0o777 & !dir_mode))
}

type PrepareOutput = dyn Fn(&Path) -> std::io::Result<HashSet<PathBuf>> + Send + Sync;
type NormalizeOutput = dyn Fn(&Path) -> std::io::Result<()> + Send + Sync;

/// The filesystem work around an external extractor. It walks the whole output
/// tree, so it runs on the blocking pool. Tests replace the steps to refuse a
/// `chmod` or to hold one up.
struct OutputSteps {
    /// Create the output directory and list the files already in it.
    prepare: Arc<PrepareOutput>,
    /// Fix the modes of the extracted files. Failing is only worth a warning.
    normalize: Arc<NormalizeOutput>,
}

impl Default for OutputSteps {
    fn default() -> Self {
        Self {
            prepare: Arc::new(prepare_output),
            normalize: Arc::new(normalize_extracted_permissions),
        }
    }
}

impl OutputSteps {
    async fn prepare(&self, output_dir: &Path) -> anyhow::Result<HashSet<PathBuf>> {
        let prepare = Arc::clone(&self.prepare);
        let root = output_dir.to_path_buf();
        Ok(tokio::task::spawn_blocking(move || prepare(&root)).await??)
    }

    /// Check what the extractor wrote, fix its modes and list the new files.
    /// The check comes first: `chmod` must not follow a link it would reject.
    async fn finish(
        &self,
        output_dir: &Path,
        before: HashSet<PathBuf>,
    ) -> anyhow::Result<Vec<String>> {
        let normalize = Arc::clone(&self.normalize);
        let root = output_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            validate_extraction_tree(&root)?;
            if let Err(error) = normalize(&root) {
                warn!(
                    dir = %root.display(),
                    error = %error,
                    "Could not set the permissions of some extracted files; keeping them as they are"
                );
            }
            Ok(newly_extracted_files(&root, &before)?)
        })
        .await?
    }
}

fn prepare_output(output_dir: &Path) -> std::io::Result<HashSet<PathBuf>> {
    std::fs::create_dir_all(output_dir)?;
    output_files(output_dir)
}

/// Extract RAR archives in a directory.
///
/// If `password` is `Some`, it is written to the extractor's stdin when the
/// extractor is known to read it from there (unrar 6+, 7-Zip 21+), so it is
/// not visible in the process list; older extractors get `-p<pw>`. When
/// `None`, unrar gets `-p-` to suppress password prompts.
pub async fn extract_rar(
    rar_file: &Path,
    output_dir: &Path,
    password: Option<&str>,
) -> anyhow::Result<UnpackResult> {
    // Prefer an unrar-capable binary. Some 7z builds (notably Alpine's
    // p7zip package) are deliberately compiled without the proprietary RAR
    // codec, so treating every 7z binary as a RAR fallback creates a late
    // post-processing failure after an otherwise successful download.
    let (bin, use_7z) = if let Some(unrar) = find_unrar() {
        (unrar, false)
    } else if let Some(sevenz) = find_7z_for_rar() {
        (sevenz, true)
    } else {
        anyhow::bail!("No RAR extractor found (tried unrar, unrar-free, rar, 7z)");
    };
    extract_rar_with(
        &bin,
        use_7z,
        rar_file,
        output_dir,
        password,
        &OutputSteps::default(),
    )
    .await
}

async fn extract_rar_with(
    bin: &str,
    use_7z: bool,
    rar_file: &Path,
    output_dir: &Path,
    password: Option<&str>,
    steps: &OutputSteps,
) -> anyhow::Result<UnpackResult> {
    info!(file = %rar_file.display(), dest = %output_dir.display(), extractor = %bin, "Extracting RAR");

    let before = steps.prepare(output_dir).await?;

    let password_arg = password_arg_for(bin, password).await;
    let args = if use_7z {
        // Do not pass `-p-` to 7z when no password is set. p7zip's built-in
        // RAR handler treats it like a passworded archive hint and fails on
        // valid multi-volume RAR sets.
        rar_extract_args_with_7z(rar_file, output_dir, &password_arg)
    } else {
        rar_extract_args_with_unrar(rar_file, output_dir, &password_arg)
    };
    let output = run_extractor(bin, args, password_arg.stdin_password(password)).await?;

    let stdout = String::from_utf8_lossy_owned(output.stdout);
    let stderr = String::from_utf8_lossy_owned(output.stderr);
    let combined = format!("{stdout}\n{stderr}");
    let success = output.status.success();

    let files_extracted = if success {
        steps.finish(output_dir, before).await?
    } else {
        let is_encrypted = if use_7z {
            sevenz_password_failure(&combined, &password_arg)
        } else {
            unrar_password_failure(output.status.code(), &combined, &password_arg)
        };
        if is_encrypted {
            warn!(
                file = %rar_file.display(),
                "RAR extraction failed — archive is password-protected"
            );
            return Err(ArchivePasswordRequired.into());
        }
        warn!(
            file = %rar_file.display(),
            exit_code = ?output.status.code(),
            stderr = %stderr,
            "RAR extraction failed"
        );
        Vec::new()
    };

    Ok(UnpackResult {
        success,
        files_extracted,
        output: stdout,
        error_output: stderr,
    })
}

/// Longest a [`rar_password_rejected`] check may run.
const PASSWORD_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_mins(1);

/// Link `file` into an empty temporary directory.
fn link_alone(file: &Path) -> std::io::Result<(tempfile::TempDir, PathBuf)> {
    let file = std::path::absolute(file)?;
    let name = file
        .file_name()
        .ok_or_else(|| std::io::Error::other("not a file"))?;
    #[cfg(unix)]
    let dir = tempfile::tempdir()?;
    // A hard link has to stay on the file's own volume.
    #[cfg(not(unix))]
    let dir = tempfile::tempdir_in(file.parent().unwrap_or(&file))?;
    let link = dir.path().join(name);
    #[cfg(unix)]
    std::os::unix::fs::symlink(&file, &link)?;
    #[cfg(not(unix))]
    std::fs::hard_link(&file, &link)?;
    Ok((dir, link))
}

/// Whether unrar refuses `password` for the volume `rar_file`, which may be
/// one volume of an unfinished set. `Some(false)` whenever no volume could
/// tell: no unrar that takes a password on stdin, a check that runs too long,
/// or an archive (RAR4) whose password shows only in the complete data. `None`
/// if only this volume cannot tell, because its file starts in an earlier one.
pub async fn rar_password_rejected(rar_file: &Path, password: &str) -> Option<bool> {
    let Some(unrar) = find_unrar() else {
        return Some(false);
    };
    let password_arg = password_arg_for(&unrar, Some(password)).await;
    let Some(stdin_password) = password_arg.stdin_password(Some(password)) else {
        return Some(false);
    };
    // Alone in a directory: unrar would go on to the set's other volumes, which
    // may be half written, and report on those instead.
    let Ok((_alone, volume)) = link_alone(rar_file) else {
        return Some(false);
    };
    let args = vec![
        "t".to_string(),
        "-y".to_string(),
        "-p".to_string(),
        "-idp".to_string(),
        volume.display().to_string(),
    ];
    let check = run_extractor(&unrar, args, Some(stdin_password));
    let Ok(Ok(output)) = tokio::time::timeout(PASSWORD_CHECK_TIMEOUT, check).await else {
        return Some(false);
    };
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    // Not `unrar_password_failure`: a missing next volume also looks like a
    // checksum error in the encrypted file.
    if output.status.code() == Some(11) || text.contains("Incorrect password") {
        Some(true)
    } else if text.contains("from a previous volume") {
        None
    } else {
        Some(false)
    }
}

/// Strings in 7z stderr/stdout that indicate a missing or wrong password.
/// The `Enter password` prompt is handled separately: in stdin mode 7z
/// prints it once for every encrypted archive, whatever the outcome.
const SEVENZ_PASSWORD_PATTERNS: &[&str] = &[
    "Wrong password",
    "Can not open encrypted archive",
    "Cannot open encrypted archive",
    "ERROR: Data Error in encrypted file",
    "password is incorrect",
];

/// Extract 7z archives by shelling out to the 7z binary. A password is fed
/// on stdin where the binary supports it, as for [`extract_rar`].
pub async fn extract_7z(
    archive_file: &Path,
    output_dir: &Path,
    password: Option<&str>,
) -> anyhow::Result<UnpackResult> {
    let sevenz_bin =
        find_7z().ok_or_else(|| anyhow::anyhow!("7z/7zz/7za binary not found on PATH"))?;
    extract_7z_with(
        &sevenz_bin,
        archive_file,
        output_dir,
        password,
        &OutputSteps::default(),
    )
    .await
}

async fn extract_7z_with(
    sevenz_bin: &str,
    archive_file: &Path,
    output_dir: &Path,
    password: Option<&str>,
    steps: &OutputSteps,
) -> anyhow::Result<UnpackResult> {
    info!(file = %archive_file.display(), dest = %output_dir.display(), "Extracting 7z");

    let before = steps.prepare(output_dir).await?;

    let password_arg = password_arg_for(sevenz_bin, password).await;
    let output = run_extractor(
        sevenz_bin,
        sevenz_extract_args(archive_file, output_dir, &password_arg),
        password_arg.stdin_password(password),
    )
    .await?;

    let stdout = String::from_utf8_lossy_owned(output.stdout);
    let stderr = String::from_utf8_lossy_owned(output.stderr);
    let combined = format!("{stdout}\n{stderr}");
    let success = output.status.success();

    let files_extracted = if success {
        steps.finish(output_dir, before).await?
    } else {
        if sevenz_password_failure(&combined, &password_arg) {
            warn!(
                file = %archive_file.display(),
                "7z extraction failed — archive is password-protected"
            );
            return Err(ArchivePasswordRequired.into());
        }
        warn!(
            file = %archive_file.display(),
            exit_code = ?output.status.code(),
            "7z extraction failed"
        );
        Vec::new()
    };

    Ok(UnpackResult {
        success,
        files_extracted,
        output: stdout,
        error_output: stderr,
    })
}

/// Extract ZIP archives.
pub async fn extract_zip(zip_file: &Path, output_dir: &Path) -> anyhow::Result<UnpackResult> {
    extract_zip_with_password(zip_file, output_dir, None).await
}

/// Extract a ZIP archive, through 7-Zip when its entries are encrypted.
pub async fn extract_zip_with_password(
    zip_file: &Path,
    output_dir: &Path,
    password: Option<&str>,
) -> anyhow::Result<UnpackResult> {
    let checked = zip_file.to_path_buf();
    let root = output_dir.to_path_buf();
    let encrypted =
        tokio::task::spawn_blocking(move || check_encrypted_zip(&checked, &root)).await??;
    if !encrypted {
        return extract_plain_zip(zip_file, output_dir).await;
    }
    if password.is_none_or(str::is_empty) {
        return Err(ArchivePasswordRequired.into());
    }
    let sevenz = find_7z().ok_or_else(|| {
        anyhow::anyhow!("an encrypted ZIP needs 7-Zip, and 7z/7zz/7za is not on PATH")
    })?;
    extract_7z_with(
        &sevenz,
        zip_file,
        output_dir,
        password,
        &OutputSteps::default(),
    )
    .await
}

/// Whether a ZIP has encrypted entries. If so, its entries are held to the
/// rules of [`extract_plain_zip`] first, as 7-Zip will write them.
fn check_encrypted_zip(zip_file: &Path, output_dir: &Path) -> anyhow::Result<bool> {
    let mut file = std::fs::File::open(zip_file)?;
    validate_zip_headers(&mut file)?;
    let mut archive = zip::ZipArchive::new(file)?;
    let mut encrypted = false;
    let mut output_paths = HashSet::new();
    let mut problem = None;
    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        encrypted |= entry.encrypted();
        let name = entry.name()?.into_owned();
        if entry.is_symlink() {
            problem = Some(anyhow::anyhow!(
                "ZIP archive contains unsupported symbolic link `{name}`"
            ));
            continue;
        }
        match safe_archive_output_path(output_dir, &name, "ZIP") {
            Ok(path) if !output_paths.insert(path.clone()) => {
                problem = Some(anyhow::anyhow!(
                    "ZIP archive contains duplicate output path `{name}`"
                ));
            }
            Ok(path) => {
                if let Err(error) = reject_symlinked_path(output_dir, &path) {
                    problem = Some(error);
                }
            }
            Err(error) => problem = Some(error),
        }
    }
    match problem {
        // Plain archives report their own errors as they are extracted.
        Some(error) if encrypted => Err(error),
        _ => Ok(encrypted),
    }
}

async fn extract_plain_zip(zip_file: &Path, output_dir: &Path) -> anyhow::Result<UnpackResult> {
    info!(file = %zip_file.display(), dest = %output_dir.display(), "Extracting ZIP");

    // Use tokio spawn_blocking since zip extraction is CPU-bound
    let zip_path = zip_file.to_path_buf();
    let out_path = output_dir.to_path_buf();

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<UnpackResult> {
        let mut file = std::fs::File::open(&zip_path)?;
        validate_zip_headers(&mut file)?;
        let mut archive = zip::ZipArchive::new(file)?;
        let mut extracted = Vec::new();
        let mut output_paths = HashSet::new();

        for i in 0..archive.len() {
            let mut entry = archive.by_index(i)?;
            // Never materialize links from an untrusted archive. Treating a
            // link payload as a regular file also makes the policy explicit
            // on platforms where link metadata is partially supported.
            let entry_name = entry.name()?.into_owned();
            if entry.is_symlink() {
                anyhow::bail!("ZIP archive contains unsupported symbolic link `{entry_name}`");
            }
            let outpath = safe_archive_output_path(&out_path, &entry_name, "ZIP")?;
            if !output_paths.insert(outpath.clone()) {
                anyhow::bail!("ZIP archive contains duplicate output path `{entry_name}`");
            }

            if entry.is_dir() {
                reject_symlinked_path(&out_path, &outpath)?;
                std::fs::create_dir_all(&outpath)?;
            } else {
                reject_symlinked_path(&out_path, &outpath)?;
                if let Some(parent) = outpath.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut outfile = std::fs::File::create(&outpath)?;
                std::io::copy(&mut entry, &mut outfile)?;
                extracted.push(outpath.to_string_lossy().to_string());
            }
        }

        Ok(UnpackResult {
            success: true,
            files_extracted: extracted,
            output: String::new(),
            error_output: String::new(),
        })
    })
    .await??;

    Ok(result)
}

/// Ensure each local-file header agrees with its central-directory header.
///
/// The central directory is authoritative for entry ordering and offsets. Read
/// only the fixed-size headers and names rather than scanning compressed data:
/// signatures in an entry's payload are not archive headers.
fn validate_zip_headers(file: &mut std::fs::File) -> anyhow::Result<()> {
    let file_len = file.metadata()?.len();
    let tail_len = file_len.min(65_557) as usize;
    file.seek(SeekFrom::End(-(tail_len as i64)))?;
    let mut tail = vec![0; tail_len];
    file.read_exact(&mut tail)?;
    let eocd = tail
        .windows(4)
        .rposition(|window| window == 0x0605_4b50u32.to_le_bytes())
        .ok_or_else(|| anyhow::anyhow!("ZIP end-of-central-directory record missing"))?;
    if eocd + 22 > tail.len() {
        anyhow::bail!("ZIP end-of-central-directory record truncated");
    }
    let read_u16 =
        |offset: usize| u16::from_le_bytes([tail[eocd + offset], tail[eocd + offset + 1]]);
    let read_u32 = |offset: usize| {
        u32::from_le_bytes([
            tail[eocd + offset],
            tail[eocd + offset + 1],
            tail[eocd + offset + 2],
            tail[eocd + offset + 3],
        ])
    };
    let entries = read_u16(10) as u64;
    let central_size = read_u32(12) as u64;
    let central_offset = read_u32(16) as u64;
    // ZIP64 archives carry their authoritative directory metadata in the
    // ZIP64 EOCD record. The zip crate validates that structure while opening
    // the archive; avoid applying the 32-bit header checks to sentinel values.
    if entries == u16::MAX as u64
        || central_size == u32::MAX as u64
        || central_offset == u32::MAX as u64
    {
        return Ok(());
    }
    if central_offset
        .checked_add(central_size)
        .is_none_or(|end| end > file_len)
    {
        anyhow::bail!("ZIP central directory is outside the archive");
    }

    let mut central_pos = central_offset;
    for _ in 0..entries {
        file.seek(SeekFrom::Start(central_pos))?;
        let mut central = [0; 46];
        file.read_exact(&mut central)?;
        if central[..4] != 0x0201_4b50u32.to_le_bytes() {
            anyhow::bail!("ZIP central header is malformed");
        }
        let u16_at = |offset: usize| u16::from_le_bytes([central[offset], central[offset + 1]]);
        let u32_at = |offset: usize| {
            u32::from_le_bytes([
                central[offset],
                central[offset + 1],
                central[offset + 2],
                central[offset + 3],
            ])
        };
        let flags = u16_at(8);
        let method = u16_at(10);
        let crc = u32_at(16);
        let compressed_size = u32_at(20);
        let uncompressed_size = u32_at(24);
        let name_len = u16_at(28) as usize;
        let extra_len = u16_at(30) as usize;
        let comment_len = u16_at(32) as usize;
        let local_offset = u32_at(42) as u64;
        let mut name = vec![0; name_len];
        file.read_exact(&mut name)?;
        file.seek(SeekFrom::Current((extra_len + comment_len) as i64))?;

        file.seek(SeekFrom::Start(local_offset))?;
        let mut local = [0; 30];
        file.read_exact(&mut local)?;
        if local[..4] != 0x0403_4b50u32.to_le_bytes() {
            anyhow::bail!("ZIP local and central headers disagree");
        }
        let local_flags = u16::from_le_bytes([local[6], local[7]]);
        let local_method = u16::from_le_bytes([local[8], local[9]]);
        let local_crc = u32::from_le_bytes([local[14], local[15], local[16], local[17]]);
        let local_compressed_size =
            u32::from_le_bytes([local[18], local[19], local[20], local[21]]);
        let local_uncompressed_size =
            u32::from_le_bytes([local[22], local[23], local[24], local[25]]);
        let local_name_len = u16::from_le_bytes([local[26], local[27]]) as usize;
        let local_extra_len = u16::from_le_bytes([local[28], local[29]]) as usize;
        let mut local_name = vec![0; local_name_len];
        file.read_exact(&mut local_name)?;
        let descriptor = flags & 0x0008 != 0;
        if local_name != name
            || local_method != method
            || local_flags != flags
            || (!descriptor
                && (local_crc != crc
                    || local_compressed_size != compressed_size
                    || local_uncompressed_size != uncompressed_size))
        {
            anyhow::bail!("ZIP local and central headers disagree");
        }
        let _ = local_extra_len;
        central_pos = central_pos
            .checked_add(46 + name_len as u64 + extra_len as u64 + comment_len as u64)
            .ok_or_else(|| anyhow::anyhow!("ZIP central directory offset overflow"))?;
    }
    Ok(())
}

/// Extract a TAR archive without materializing links or paths outside the job.
/// TAR permits both symbolic and hard links; rejecting both keeps extraction
/// deterministic and prevents a later cleanup or overwrite from escaping the
/// output directory.
pub async fn extract_tar(tar_file: &Path, output_dir: &Path) -> anyhow::Result<UnpackResult> {
    info!(file = %tar_file.display(), dest = %output_dir.display(), "Extracting TAR");
    let tar_path = tar_file.to_path_buf();
    let out_path = output_dir.to_path_buf();
    tokio::task::spawn_blocking(move || -> anyhow::Result<UnpackResult> {
        let file = std::fs::File::open(&tar_path)?;
        let mut archive = tar::Archive::new(file);
        std::fs::create_dir_all(&out_path)?;
        let mut extracted = Vec::new();
        let mut output_paths = HashSet::new();

        for entry in archive.entries()? {
            let mut entry = entry?;
            let entry_path = entry.path()?.to_string_lossy().into_owned();
            let entry_type = entry.header().entry_type();
            if entry_type.is_symlink() {
                anyhow::bail!("TAR archive contains unsupported symbolic link `{entry_path}`");
            }
            if entry_type.is_hard_link() {
                anyhow::bail!("TAR archive contains unsupported hard link `{entry_path}`");
            }

            let outpath = safe_archive_output_path(&out_path, &entry_path, "TAR")?;
            if !output_paths.insert(outpath.clone()) {
                anyhow::bail!("TAR archive contains duplicate output path `{entry_path}`");
            }

            if entry_type.is_dir() {
                reject_symlinked_path(&out_path, &outpath)?;
                std::fs::create_dir_all(&outpath)?;
                continue;
            }
            if !entry_type.is_file() {
                anyhow::bail!("TAR archive contains unsupported entry `{entry_path}`");
            }

            reject_symlinked_path(&out_path, &outpath)?;
            if let Some(parent) = outpath.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut outfile = std::fs::File::create(&outpath)?;
            std::io::copy(&mut entry, &mut outfile)?;
            outfile.flush()?;
            extracted.push(outpath.to_string_lossy().into_owned());
        }

        Ok(UnpackResult {
            success: true,
            files_extracted: extracted,
            output: String::new(),
            error_output: String::new(),
        })
    })
    .await?
}

pub fn find_unrar() -> Option<String> {
    for name in &["unrar", "unrar-free", "rar"] {
        if which_exists(name) {
            return Some(name.to_string());
        }
    }
    None
}

/// Find the 7z binary on the system. See [`pick_7z`] for the preference order.
pub fn find_7z() -> Option<String> {
    pick_7z(which_exists)
}

/// Find a 7-Zip binary for RAR extraction fallback. See [`pick_7z_for_rar`]
/// for the preference order.
pub fn find_7z_for_rar() -> Option<String> {
    pick_7z_for_rar(which_exists)
}

/// Pick the first available 7-Zip binary, given a predicate for "is on PATH".
///
/// `7zz` (modern 7-Zip) comes first: on Debian/Ubuntu with both `7zip` and
/// `p7zip-full` installed, `7z` is p7zip 16.02, which reads passwords from
/// the terminal only, so the password would have to go in argv; `7zz` takes
/// it on stdin. Then `7z` (7-Zip or p7zip), then `7za` (older standalone).
fn pick_7z(exists: impl Fn(&str) -> bool) -> Option<String> {
    ["7zz", "7z", "7za"]
        .into_iter()
        .find(|name| exists(name))
        .map(str::to_string)
}

/// Pick the first available 7-Zip binary for RAR extraction.
///
/// `7z` comes before `7zz`: on Debian/Ubuntu, `7zip-rar` is a plugin usable
/// by `7z`, whereas standalone `7zz` cannot load external codec plugins.
fn pick_7z_for_rar(exists: impl Fn(&str) -> bool) -> Option<String> {
    ["7z", "7zz", "7za"]
        .into_iter()
        .find(|name| exists(name))
        .map(str::to_string)
}

fn which_exists(name: &str) -> bool {
    std::process::Command::new("which")
        .arg(name)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;

    #[test]
    fn lossy_owned_matches_borrowed_lossy_for_invalid_utf8() {
        let bytes = vec![b'o', b'k', 0xFF, 0xFE, b'!'];
        let expected = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(expected, "ok\u{FFFD}\u{FFFD}!");
        assert_eq!(String::from_utf8_lossy_owned(bytes), expected);
    }

    /// On Debian with p7zip-full and 7zip both installed, `7z` is p7zip
    /// (password from the terminal, so it has to go in argv) and `7zz` is
    /// modern 7-Zip (password on stdin): prefer `7zz`.
    #[test]
    fn pick_7z_prefers_7zz_over_7z() {
        let all = |_: &str| true;
        assert_eq!(pick_7z(all).as_deref(), Some("7zz"));
        let no_7zz = |name: &str| name != "7zz";
        assert_eq!(pick_7z(no_7zz).as_deref(), Some("7z"));
        let only_7za = |name: &str| name == "7za";
        assert_eq!(pick_7z(only_7za).as_deref(), Some("7za"));
        assert_eq!(pick_7z(|_: &str| false), None);
    }

    #[test]
    fn pick_7z_for_rar_prefers_7z_over_7zz() {
        let all = |_: &str| true;
        assert_eq!(pick_7z_for_rar(all).as_deref(), Some("7z"));
        let no_7z = |name: &str| name != "7z";
        assert_eq!(pick_7z_for_rar(no_7z).as_deref(), Some("7zz"));
        let only_7za = |name: &str| name == "7za";
        assert_eq!(pick_7z_for_rar(only_7za).as_deref(), Some("7za"));
        assert_eq!(pick_7z_for_rar(|_: &str| false), None);
    }

    #[test]
    fn validate_extraction_tree_rejects_bidi_and_control_filenames() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("normal.mkv"), b"ok").unwrap();
        fs::write(dir.path().join("\u{1F468}\u{200D}\u{1F469}.mkv"), b"ok").unwrap();
        validate_extraction_tree(dir.path()).unwrap();

        let bidi_dir = tempfile::tempdir().unwrap();
        fs::write(bidi_dir.path().join("clip\u{202E}4pm.exe"), b"bad").unwrap();
        let err = validate_extraction_tree(bidi_dir.path()).unwrap_err();
        assert!(err.to_string().contains("unsafe filename"), "{err}");

        let ctrl_dir = tempfile::tempdir().unwrap();
        fs::write(ctrl_dir.path().join("bad\x07name.txt"), b"bad").unwrap();
        let err = validate_extraction_tree(ctrl_dir.path()).unwrap_err();
        assert!(err.to_string().contains("unsafe filename"), "{err}");
    }

    #[tokio::test]
    async fn test_extract_zip_valid() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("test.zip");
        let out_dir = dir.path().join("out");

        // Create a real zip file
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zip_writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip_writer.start_file("hello.txt", options).unwrap();
            zip_writer.write_all(b"Hello, world!").unwrap();
            zip_writer.finish().unwrap();
        }

        let result = extract_zip(&zip_path, &out_dir).await.unwrap();
        assert!(result.success);
        assert_eq!(result.files_extracted.len(), 1);
        let content = std::fs::read_to_string(out_dir.join("hello.txt")).unwrap();
        assert_eq!(content, "Hello, world!");
    }

    #[tokio::test]
    async fn test_extract_zip_accepts_data_descriptor_headers() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("descriptor.zip");
        let out_dir = dir.path().join("out");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file("payload.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"payload").unwrap();
            writer.finish().unwrap();
        }
        let mut bytes = std::fs::read(&zip_path).unwrap();
        let local_header = bytes
            .windows(4)
            .position(|window| window == [0x50, 0x4b, 0x03, 0x04])
            .unwrap();
        bytes[local_header + 6..local_header + 8].copy_from_slice(&0x0008u16.to_le_bytes());
        bytes[local_header + 14..local_header + 26].fill(0);
        let central_header = bytes
            .windows(4)
            .position(|window| window == [0x50, 0x4b, 0x01, 0x02])
            .unwrap();
        bytes[central_header + 8..central_header + 10].copy_from_slice(&0x0008u16.to_le_bytes());
        std::fs::write(&zip_path, bytes).unwrap();

        let result = extract_zip(&zip_path, &out_dir).await.unwrap();
        assert!(result.success);
        assert_eq!(
            std::fs::read(out_dir.join("payload.txt")).unwrap(),
            b"payload"
        );
    }

    #[tokio::test]
    async fn test_extract_zip_ignores_signatures_in_stored_nested_zip() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("nested.zip");
        let out_dir = dir.path().join("out");
        let mut nested = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut nested);
            writer
                .start_file("inner.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"inner").unwrap();
            writer.finish().unwrap();
        }
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file(
                    "nested.zip",
                    zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Stored),
                )
                .unwrap();
            writer.write_all(nested.get_ref()).unwrap();
            writer.finish().unwrap();
        }

        let result = extract_zip(&zip_path, &out_dir).await.unwrap();
        assert!(result.success);
        assert_eq!(
            std::fs::read(out_dir.join("nested.zip")).unwrap(),
            nested.into_inner()
        );
    }

    #[tokio::test]
    async fn test_extract_zip_rejects_mismatched_local_and_central_headers() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("mismatched-headers.zip");
        let out_dir = dir.path().join("out");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file("payload.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"payload").unwrap();
            writer.finish().unwrap();
        }

        // Keep the central-directory header truthful but make the local file
        // header's CRC disagree. This crafted dual-header archive must not be
        // extracted ambiguously.
        let mut bytes = std::fs::read(&zip_path).unwrap();
        let local_header = bytes
            .windows(4)
            .position(|window| window == [0x50, 0x4b, 0x03, 0x04])
            .unwrap();
        bytes[local_header + 14..local_header + 18].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&zip_path, bytes).unwrap();

        let error = extract_zip(&zip_path, &out_dir)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("header") || error.contains("size"),
            "{error}"
        );
        assert!(!out_dir.join("payload.txt").exists());
    }

    #[tokio::test]
    async fn test_extract_zip_validates_every_central_directory_entry() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("multi-entry.zip");
        let out_dir = dir.path().join("out");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            for (name, contents) in [
                ("first.txt", b"first".as_slice()),
                ("second.txt", b"second".as_slice()),
            ] {
                writer
                    .start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(contents).unwrap();
            }
            writer.finish().unwrap();
        }

        let mut bytes = std::fs::read(&zip_path).unwrap();
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .unwrap();
        let central_offset =
            u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as usize;
        let first_name_len = u16::from_le_bytes(
            bytes[central_offset + 28..central_offset + 30]
                .try_into()
                .unwrap(),
        ) as usize;
        let first_extra_len = u16::from_le_bytes(
            bytes[central_offset + 30..central_offset + 32]
                .try_into()
                .unwrap(),
        ) as usize;
        let first_comment_len = u16::from_le_bytes(
            bytes[central_offset + 32..central_offset + 34]
                .try_into()
                .unwrap(),
        ) as usize;
        let second_central =
            central_offset + 46 + first_name_len + first_extra_len + first_comment_len;
        let second_local = u32::from_le_bytes(
            bytes[second_central + 42..second_central + 46]
                .try_into()
                .unwrap(),
        ) as usize;
        bytes[second_local + 14..second_local + 18].copy_from_slice(&0u32.to_le_bytes());
        std::fs::write(&zip_path, bytes).unwrap();

        let error = extract_zip(&zip_path, &out_dir)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("header"), "{error}");
    }

    #[tokio::test]
    async fn test_extract_zip_accepts_multiple_valid_entries() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("multi-entry-valid.zip");
        let out_dir = dir.path().join("out");
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, contents) in [
            ("first.txt", b"first".as_slice()),
            ("second.txt", b"second".as_slice()),
        ] {
            writer
                .start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap();

        let result = extract_zip(&zip_path, &out_dir).await.unwrap();
        assert!(result.success);
        assert_eq!(std::fs::read(out_dir.join("first.txt")).unwrap(), b"first");
        assert_eq!(
            std::fs::read(out_dir.join("second.txt")).unwrap(),
            b"second"
        );
    }

    #[tokio::test]
    async fn test_extract_zip_accepts_zip64_end_of_central_directory() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("zip64.zip");
        let _out_dir = dir.path().join("out");
        let file = std::fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default().large_file(true);
        writer.start_file("zip64.txt", options).unwrap();
        writer.write_all(b"zip64").unwrap();
        writer.finish().unwrap();

        // Force ZIP64 metadata while keeping the archive small.
        let mut bytes = std::fs::read(&zip_path).unwrap();
        let eocd = bytes
            .windows(4)
            .rposition(|window| window == [0x50, 0x4b, 0x05, 0x06])
            .unwrap();
        let entries = u16::from_le_bytes(bytes[eocd + 10..eocd + 12].try_into().unwrap()) as u64;
        let central_size =
            u32::from_le_bytes(bytes[eocd + 12..eocd + 16].try_into().unwrap()) as u64;
        let central_offset =
            u32::from_le_bytes(bytes[eocd + 16..eocd + 20].try_into().unwrap()) as u64;
        let mut zip64 = Vec::new();
        zip64.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
        zip64.extend_from_slice(&44u64.to_le_bytes());
        zip64.extend_from_slice(&45u16.to_le_bytes());
        zip64.extend_from_slice(&45u16.to_le_bytes());
        zip64.extend_from_slice(&0u32.to_le_bytes());
        zip64.extend_from_slice(&0u32.to_le_bytes());
        zip64.extend_from_slice(&entries.to_le_bytes());
        zip64.extend_from_slice(&entries.to_le_bytes());
        zip64.extend_from_slice(&central_size.to_le_bytes());
        zip64.extend_from_slice(&central_offset.to_le_bytes());
        zip64.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
        zip64.extend_from_slice(&(eocd as u64).to_le_bytes());
        zip64.extend_from_slice(&0u32.to_le_bytes());
        let mut classic = bytes[eocd..].to_vec();
        classic[8..10].copy_from_slice(&u16::MAX.to_le_bytes());
        classic[10..12].copy_from_slice(&u16::MAX.to_le_bytes());
        classic[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
        classic[16..20].copy_from_slice(&u32::MAX.to_le_bytes());
        bytes.truncate(eocd);
        bytes.extend_from_slice(&zip64);
        bytes.extend_from_slice(&classic);
        std::fs::write(&zip_path, bytes).unwrap();

        let mut file = std::fs::File::open(&zip_path).unwrap();
        validate_zip_headers(&mut file).unwrap();
    }

    #[tokio::test]
    async fn test_extract_zip_nonexistent() {
        let result = extract_zip(
            Path::new("/no/such/file.zip"),
            Path::new("/tmp/nzb_test_out"),
        )
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_extract_zip_rejects_duplicate_output_paths() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("duplicate.zip");
        let out_dir = dir.path().join("out");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            writer.add_directory("same.txt/", options).unwrap();
            writer.start_file("same.txt", options).unwrap();
            writer.write_all(b"second").unwrap();
            writer.finish().unwrap();
        }

        let result = extract_zip(&zip_path, &out_dir).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("duplicate output path"), "{error}");
    }

    #[tokio::test]
    async fn test_extract_zip_rejects_parent_and_absolute_paths() {
        for (index, name) in [
            "../../outside.txt",
            "/absolute.txt",
            r"..\..\outside.txt",
            r"C:\outside.txt",
        ]
        .iter()
        .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let zip_path = dir.path().join(format!("unsafe-{index}.zip"));
            let out_dir = dir.path().join("out");
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            writer.write_all(b"outside").unwrap();
            writer.finish().unwrap();

            let result = extract_zip(&zip_path, &out_dir).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains("unsafe path"), "{error}");
            assert!(!dir.path().join("outside.txt").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_zip_rejects_preexisting_symlink_ancestors() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("symlink-ancestor.zip");
        let out_dir = dir.path().join("out");
        let outside_dir = dir.path().join("outside");
        std::fs::create_dir_all(&out_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();
        symlink(&outside_dir, out_dir.join("link")).unwrap();

        let file = std::fs::File::create(&zip_path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        writer
            .start_file("link/escaped.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"outside").unwrap();
        writer.finish().unwrap();

        let result = extract_zip(&zip_path, &out_dir).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
        assert!(!outside_dir.join("escaped.txt").exists());
    }

    #[tokio::test]
    async fn test_extract_zip_rejects_symbolic_links() {
        let dir = tempfile::tempdir().unwrap();
        let zip_path = dir.path().join("symlink.zip");
        let out_dir = dir.path().join("out");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            writer
                .add_symlink(
                    "link",
                    "outside.txt",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            writer.finish().unwrap();
        }

        let result = extract_zip(&zip_path, &out_dir).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("symbolic link"), "{error}");
    }

    fn write_tar(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut builder = tar::Builder::new(file);
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_path(name).unwrap();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, *contents).unwrap();
        }
        builder.finish().unwrap();
    }

    fn write_raw_tar(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut builder = tar::Builder::new(file);
        for (name, contents) in entries {
            let mut header = tar::Header::new_gnu();
            let name_bytes = name.as_bytes();
            assert!(name_bytes.len() <= 100);
            header.as_mut_bytes()[..100].fill(0);
            header.as_mut_bytes()[..name_bytes.len()].copy_from_slice(name_bytes);
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, *contents).unwrap();
        }
        builder.finish().unwrap();
    }

    #[tokio::test]
    async fn test_extract_tar_valid_and_large_file() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("payload.tar");
        let output = dir.path().join("output");
        let large = vec![b'x'; 128 * 1024];
        write_tar(
            &tar_path,
            &[("nested/hello.txt", b"hello"), ("large.bin", &large)],
        );

        let result = extract_tar(&tar_path, &output).await.unwrap();
        assert!(result.success);
        assert_eq!(fs::read(output.join("nested/hello.txt")).unwrap(), b"hello");
        assert_eq!(
            fs::metadata(output.join("large.bin")).unwrap().len(),
            large.len() as u64
        );
    }

    #[tokio::test]
    async fn test_extract_tar_rejects_traversal_and_duplicate_paths() {
        for (index, names) in [vec!["../../outside.txt"], vec!["same.txt", "same.txt"]]
            .into_iter()
            .enumerate()
        {
            let dir = tempfile::tempdir().unwrap();
            let tar_path = dir.path().join(format!("unsafe-{index}.tar"));
            let entries: Vec<(&str, &[u8])> = names
                .iter()
                .map(|name| (*name, b"data".as_slice()))
                .collect();
            if names.iter().any(|name| name.contains("..")) {
                write_raw_tar(&tar_path, &entries);
            } else {
                write_tar(&tar_path, &entries);
            }
            let error = extract_tar(&tar_path, &dir.path().join("output"))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("unsafe path") || error.contains("duplicate output path"),
                "{error}"
            );
            assert!(!dir.path().join("outside.txt").exists());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_extract_tar_rejects_symlink_and_hardlink_entries() {
        let dir = tempfile::tempdir().unwrap();
        let tar_path = dir.path().join("links.tar");
        let file = fs::File::create(&tar_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut symlink_header = tar::Header::new_gnu();
        symlink_header.set_entry_type(tar::EntryType::Symlink);
        symlink_header.set_path("link").unwrap();
        symlink_header.set_link_name("outside").unwrap();
        symlink_header.set_size(0);
        symlink_header.set_cksum();
        builder.append(&symlink_header, &[][..]).unwrap();
        builder.finish().unwrap();
        let error = extract_tar(&tar_path, &dir.path().join("output"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("symbolic link"), "{error}");

        let hardlink_path = dir.path().join("hardlink.tar");
        let file = fs::File::create(&hardlink_path).unwrap();
        let mut builder = tar::Builder::new(file);
        let mut hardlink_header = tar::Header::new_gnu();
        hardlink_header.set_entry_type(tar::EntryType::Link);
        hardlink_header.set_path("copy").unwrap();
        hardlink_header.set_link_name("original").unwrap();
        hardlink_header.set_size(0);
        hardlink_header.set_cksum();
        builder.append(&hardlink_header, &[][..]).unwrap();
        builder.finish().unwrap();
        let error = extract_tar(&hardlink_path, &dir.path().join("hardlink-output"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("hard link"), "{error}");
    }

    #[test]
    fn test_unpack_result_fields() {
        let result = UnpackResult {
            success: true,
            files_extracted: vec!["file1.txt".to_string()],
            output: "OK".to_string(),
            error_output: String::new(),
        };
        assert!(result.success);
        assert_eq!(result.files_extracted.len(), 1);
    }

    #[test]
    fn sevenz_password_arg_is_omitted_without_password() {
        assert_eq!(sevenz_password_arg(&PasswordArg::None), None);
        assert_eq!(sevenz_password_arg(&PasswordArg::Stdin), None);
        assert_eq!(
            sevenz_password_arg(&PasswordArg::Argv("secret".into())).as_deref(),
            Some("-psecret")
        );
    }

    /// A stand-in for unrar that, like the real one, restores the archive's
    /// stored owner-only modes on what it extracts.
    #[cfg(unix)]
    fn owner_only_fake_unrar(dir: &Path) -> PathBuf {
        let path = dir.join("fake-unrar");
        write_script(
            &path,
            "#!/bin/sh\nfor a; do out=$a; done\nmkdir -p \"$out/Season 1\"\n\
             printf x > \"$out/Season 1/episode.mkv\"\nprintf y > \"$out/movie.mkv\"\n\
             chmod 700 \"$out/Season 1/episode.mkv\" \"$out/movie.mkv\" \"$out/Season 1\"\n",
        );
        path
    }

    /// Writes an executable script from a child `sh`, so the open write
    /// handle never lives in this process. Otherwise another test thread can
    /// fork while it is open, the child inherits it, and running the script
    /// fails with "Text file busy" (ETXTBSY).
    #[cfg(unix)]
    fn write_script(path: &Path, contents: &str) {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let mut child = Command::new("sh")
            .arg("-c")
            .arg("cat > \"$1\" && chmod 755 \"$1\"")
            .arg("sh")
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(contents.as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "writing {}",
            path.display()
        );
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rar_extraction_normalises_owner_only_modes() {
        let tools = tempfile::tempdir().unwrap();
        let unrar = owner_only_fake_unrar(tools.path());
        let work = tempfile::tempdir().unwrap();
        let rar = work.path().join("release.rar");
        fs::write(&rar, b"Rar!").unwrap();
        let out = work.path().join("out");

        let result = extract_rar_with(
            unrar.to_str().unwrap(),
            false,
            &rar,
            &out,
            None,
            &OutputSteps::default(),
        )
        .await
        .unwrap();
        assert!(result.success, "{}", result.error_output);
        assert_eq!(result.files_extracted.len(), 2);

        // umask 077 is common in CI, so compare against the computed mode
        // rather than a freshly created probe file.
        let umask = read_process_umask();
        assert_eq!(mode(&out.join("movie.mkv")), (0o666 & !umask) & !0o002);
        assert_eq!(
            mode(&out.join("Season 1/episode.mkv")),
            (0o666 & !umask) & !0o002
        );
        assert_eq!(mode(&out.join("Season 1")), (0o777 & !umask) & !0o002);
        assert_eq!(
            mode(&out.join("movie.mkv")) & 0o002,
            0,
            "never world-writable"
        );
    }

    /// umask 0 must not produce 0666/0777. The umask is passed in, so the test
    /// never calls `umask(2)` and cannot change it for other threads.
    #[cfg(unix)]
    #[test]
    fn extracted_permissions_clear_other_write_even_with_umask_zero() {
        use std::os::unix::fs::PermissionsExt;

        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("out");
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/file.bin"), b"x").unwrap();
        fs::set_permissions(root.join("dir"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(root.join("dir/file.bin"), fs::Permissions::from_mode(0o600)).unwrap();
        normalize_with_umask(&root, 0).unwrap();
        assert_eq!(mode(&root.join("dir/file.bin")), 0o664);
        assert_eq!(mode(&root.join("dir")), 0o775);
    }

    /// An output tree with one directory, a file in it and a file beside it,
    /// all with modes no umask in these tests produces.
    #[cfg(unix)]
    fn output_tree() -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("dir")).unwrap();
        for file in ["dir/inner.bin", "outer.bin"] {
            fs::write(root.path().join(file), b"x").unwrap();
            set_mode(&root.path().join(file), 0o711).unwrap();
        }
        set_mode(&root.path().join("dir"), 0o711).unwrap();
        root
    }

    #[cfg(unix)]
    fn refuse_chmod(_: &Path, _: u32) -> std::io::Result<()> {
        Err(std::io::ErrorKind::PermissionDenied.into())
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_chmod_does_not_stop_the_other_entries() {
        for refused in ["dir", "dir/inner.bin", "outer.bin"] {
            let root = output_tree();
            let refused_path = root.path().join(refused);
            let summary = normalize_tree(root.path(), 0o027, |path, mode| {
                if path == refused_path {
                    refuse_chmod(path, mode)
                } else {
                    set_mode(path, mode)
                }
            });

            assert_eq!(summary.failures, 1, "{refused}");
            for (entry, expected) in [
                ("dir", 0o750),
                ("dir/inner.bin", 0o640),
                ("outer.bin", 0o640),
            ] {
                let expected = if entry == refused { 0o711 } else { expected };
                assert_eq!(
                    mode(&root.path().join(entry)),
                    expected,
                    "{entry} with {refused} refused"
                );
            }
            let error = summary.into_result().unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            assert!(
                error.to_string().contains(refused_path.to_str().unwrap()),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn every_refused_chmod_is_counted() {
        let root = output_tree();
        let summary = normalize_tree(root.path(), 0o022, refuse_chmod);
        assert_eq!(summary.failures, 3);
        let error = summary.into_result().unwrap_err().to_string();
        assert!(error.starts_with("3 failed, first error: "), "{error}");
    }

    /// Run a fake extractor through the RAR path and the 7z path in turn.
    #[cfg(unix)]
    async fn extract_with_steps(
        rar: bool,
        extractor: &Path,
        out: &Path,
        steps: &OutputSteps,
    ) -> anyhow::Result<UnpackResult> {
        let bin = extractor.to_str().unwrap();
        // The fake never opens the archive.
        let archive = Path::new("release.archive");
        if rar {
            extract_rar_with(bin, false, archive, out, None, steps).await
        } else {
            extract_7z_with(bin, archive, out, None, steps).await
        }
    }

    /// Writes two files into the output directory, given as the last argument
    /// to unrar and as `-o<dir>` to 7z.
    #[cfg(unix)]
    const EXTRACT_TWO_FILES: &str = "#!/bin/sh\n\
         for a; do case \"$a\" in -o/*) out=${a#-o};; /*) out=$a;; esac; done\n\
         mkdir -p \"$out/dir\"\nprintf x > \"$out/dir/a.mkv\"\nprintf y > \"$out/b.mkv\"\n";

    /// `Ok` with `success` is also what keeps the pipeline from giving the job
    /// a failure code.
    #[cfg(unix)]
    #[tokio::test]
    async fn extraction_succeeds_when_chmod_is_refused() {
        let tools = tempfile::tempdir().unwrap();
        let extractor = tools.path().join("extractor");
        write_script(&extractor, EXTRACT_TWO_FILES);
        let steps = OutputSteps {
            normalize: Arc::new(|root: &Path| {
                normalize_tree(root, 0o022, refuse_chmod).into_result()
            }),
            ..OutputSteps::default()
        };

        for rar in [true, false] {
            let work = tempfile::tempdir().unwrap();
            let out = work.path().join("out");
            let result = extract_with_steps(rar, &extractor, &out, &steps)
                .await
                .unwrap();
            assert!(result.success, "rar={rar}: {}", result.error_output);
            let expected = ["b.mkv", "dir/a.mkv"].map(|f| out.join(f).display().to_string());
            assert_eq!(result.files_extracted, expected, "rar={rar}");
        }
    }

    /// The tree check stays fatal and runs before any mode is changed.
    #[cfg(unix)]
    #[tokio::test]
    async fn extraction_still_fails_on_a_symlink() {
        let tools = tempfile::tempdir().unwrap();
        let extractor = tools.path().join("extractor");
        write_script(
            &extractor,
            &format!("{EXTRACT_TWO_FILES}ln -s b.mkv \"$out/link.mkv\"\n"),
        );
        let steps = OutputSteps {
            normalize: Arc::new(|_: &Path| -> std::io::Result<()> {
                panic!("modes were changed before the tree was checked")
            }),
            ..OutputSteps::default()
        };

        for rar in [true, false] {
            let work = tempfile::tempdir().unwrap();
            let error = extract_with_steps(rar, &extractor, &work.path().join("out"), &steps)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("symbolic link"),
                "rar={rar}: {error:#}"
            );
        }
    }

    /// Both walks wait until another task on the same single-threaded runtime
    /// has run. If a walk ran on that thread, the task never could; the thread
    /// check turns that deadlock into a failure.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn output_walks_leave_the_async_worker_free() {
        let tools = tempfile::tempdir().unwrap();
        let extractor = tools.path().join("extractor");
        write_script(&extractor, EXTRACT_TWO_FILES);
        let worker = std::thread::current().id();

        for rar in [true, false] {
            let (started, mut on_started) = tokio::sync::mpsc::unbounded_channel();
            let (release, on_release) = std::sync::mpsc::channel();
            let on_release = std::sync::Mutex::new(on_release);
            let wait_for_other_task = Arc::new(move |walk: &'static str| {
                assert_ne!(
                    std::thread::current().id(),
                    worker,
                    "{walk} ran on the async worker"
                );
                started.send(walk).unwrap();
                on_release.lock().unwrap().recv().unwrap();
            });
            let other_task = tokio::spawn(async move {
                let mut walks = Vec::new();
                while let Some(walk) = on_started.recv().await {
                    walks.push(walk);
                    release.send(()).unwrap();
                }
                walks
            });

            let before_prepare = Arc::clone(&wait_for_other_task);
            let steps = OutputSteps {
                prepare: Arc::new(move |root: &Path| {
                    before_prepare("prepare");
                    prepare_output(root)
                }),
                normalize: Arc::new(move |root: &Path| {
                    wait_for_other_task("normalize");
                    normalize_extracted_permissions(root)
                }),
            };
            let work = tempfile::tempdir().unwrap();
            let result = extract_with_steps(rar, &extractor, &work.path().join("out"), &steps)
                .await
                .unwrap();
            assert_eq!(result.files_extracted.len(), 2, "rar={rar}");
            drop(steps);
            assert_eq!(other_task.await.unwrap(), ["prepare", "normalize"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn umask_is_parsed_from_proc_status() {
        let status = |value: &str| format!("Name:\trustnzb\nUmask:\t{value}\nState:\tR\n");
        assert_eq!(parse_status_umask(&status("0022")), Some(0o022));
        assert_eq!(parse_status_umask(&status("0077")), Some(0o077));
        assert_eq!(parse_status_umask("Name:\trustnzb\nState:\tR\n"), None);
        assert_eq!(parse_status_umask(&status("rw-r--r--")), None);
        assert_eq!(parse_status_umask(&status("")), None);
        assert_eq!(parse_status_umask(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_unknown_umask_keeps_extracted_files_private() {
        for status in [None, Some(""), Some("Umask:\tbad\n")] {
            let umask = resolve_umask(status, || Err(std::io::ErrorKind::PermissionDenied.into()));
            let root = output_tree();
            normalize_with_umask(root.path(), umask).unwrap();
            assert_eq!(mode(&root.path().join("outer.bin")), 0o600);
            assert_eq!(mode(&root.path().join("dir/inner.bin")), 0o600);
            assert_eq!(mode(&root.path().join("dir")), 0o700);
        }
    }

    /// Runs itself again under `umask 077`, so the umask of this process, which
    /// every other test thread shares, never changes.
    #[cfg(unix)]
    #[test]
    fn umask_is_probed_when_proc_has_none() {
        const CHILD: &str = "NZB_POSTPROC_UMASK_PROBE_CHILD";
        if std::env::var_os(CHILD).is_some() {
            println!("probed {:03o}", resolve_umask(None, probe_umask));
            println!("direct {:03o}", probe_umask().unwrap());
            return;
        }
        for umask in ["077", "022", "033"] {
            let output = std::process::Command::new("sh")
                .args(["-c", "umask \"$1\" && shift && exec \"$@\"", "sh", umask])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture"])
                .arg("unpack::tests::umask_is_probed_when_proc_has_none")
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8_lossy(&output.stdout);
            for source in ["probed", "direct"] {
                assert!(stdout.contains(&format!("{source} {umask}")), "{stdout}");
            }
        }
    }

    #[test]
    fn rar_extract_args_keep_dash_password_only_for_unrar() {
        let rar = Path::new("/tmp/test.rar");
        let out = Path::new("/tmp/out");

        let sevenz_args = rar_extract_args_with_7z(rar, out, &PasswordArg::None);
        assert!(!sevenz_args.iter().any(|arg| arg == "-p-"));

        let unrar_args = rar_extract_args_with_unrar(rar, out, &PasswordArg::None);
        assert!(unrar_args.iter().any(|arg| arg == "-p-"));
    }

    #[test]
    fn sevenz_extract_args_do_not_include_dash_password_without_password() {
        let archive = Path::new("/tmp/test.7z");
        let out = Path::new("/tmp/out");

        let args = sevenz_extract_args(archive, out, &PasswordArg::None);
        assert!(!args.iter().any(|arg| arg == "-p-"));

        let args = sevenz_extract_args(archive, out, &PasswordArg::Argv("secret".into()));
        assert!(args.iter().any(|arg| arg == "-psecret"));
    }

    #[test]
    fn password_failure_survives_as_a_typed_error() {
        let error: anyhow::Error = ArchivePasswordRequired.into();
        assert!(error.downcast_ref::<ArchivePasswordRequired>().is_some());
    }

    // -- Archive passwords stay off the command line ----------------------

    /// A stand-in extractor. Invoked with no arguments it prints `banner`
    /// (the version probe); otherwise it runs `body`. `$secret_in_argv` is
    /// `yes` when any argument contains the test password.
    #[cfg(unix)]
    fn fake_extractor(dir: &Path, name: &str, banner: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        write_script(
            &path,
            &format!(
                "#!/bin/sh\nif [ $# -eq 0 ]; then printf '%s\\n' '{banner}'; exit 0; fi\n\
                 secret_in_argv=no\nfor a; do case \"$a\" in *s3cr3t*) secret_in_argv=yes;; esac; out=$a; done\n\
                 {body}\n"
            ),
        );
        path
    }

    /// Reads the password from stdin like unrar >= 6 / 7-Zip >= 21 do, and
    /// fails if it was also passed as an argument.
    #[cfg(unix)]
    const STDIN_PASSWORD_BODY: &str = "[ \"$secret_in_argv\" = no ] || { echo 'password leaked into argv' >&2; exit 7; }\n\
         printf 'Enter password (will not be echoed): ' >&2\n\
         IFS= read -r pw\n\
         if [ \"$pw\" = 's3cr3t pw' ]; then mkdir -p \"$out\"; printf x > \"$out/movie.mkv\"; echo 'All OK'; exit 0; fi\n\
         echo 'Incorrect password for movie.mkv' >&2; exit 11";

    #[cfg(unix)]
    async fn run_rar(
        unrar: &Path,
        use_7z: bool,
        password: Option<&str>,
    ) -> anyhow::Result<UnpackResult> {
        let work = tempfile::tempdir().unwrap();
        let rar = work.path().join("release.rar");
        fs::write(&rar, b"Rar!").unwrap();
        let out = work.path().join("out");
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            extract_rar_with(
                unrar.to_str().unwrap(),
                use_7z,
                &rar,
                &out,
                password,
                &OutputSteps::default(),
            ),
        )
        .await
        .expect("extractor must not hang waiting for a password")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unrar_password_is_fed_on_stdin_not_argv() {
        let tools = tempfile::tempdir().unwrap();
        let unrar = fake_extractor(
            tools.path(),
            "unrar",
            "UNRAR 7.20 freeware      Copyright (c) 1993-2025 Alexander Roshal",
            STDIN_PASSWORD_BODY,
        );
        let result = run_rar(&unrar, false, Some("s3cr3t pw")).await.unwrap();
        assert!(result.success, "{}", result.error_output);
        assert_eq!(result.files_extracted.len(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn sevenz_password_is_fed_on_stdin_not_argv() {
        let tools = tempfile::tempdir().unwrap();
        let sevenz = fake_extractor(
            tools.path(),
            "7zz",
            "7-Zip (z) 25.01 (arm64) : Copyright (c) 1999-2025 Igor Pavlov : 2025-08-03",
            STDIN_PASSWORD_BODY,
        );
        let result = run_rar(&sevenz, true, Some("s3cr3t pw")).await.unwrap();
        assert!(result.success, "{}", result.error_output);
    }

    /// unrar 7 reports a missing or wrong password as `Incorrect password
    /// for ...` with exit code 11; that must stay a typed error.
    #[cfg(unix)]
    #[tokio::test]
    async fn wrong_password_on_stdin_is_typed_and_does_not_hang() {
        let tools = tempfile::tempdir().unwrap();
        // Asks twice: the second read must see EOF, not block.
        let body = "IFS= read -r pw\nIFS= read -r again\n\
                    echo 'Incorrect password for movie.mkv' >&2; exit 11";
        let unrar = fake_extractor(tools.path(), "unrar", "UNRAR 7.20 freeware", body);
        let error = run_rar(&unrar, false, Some("wrong")).await.unwrap_err();
        assert!(
            error.downcast_ref::<ArchivePasswordRequired>().is_some(),
            "{error:#}"
        );

        let sevenz = fake_extractor(
            tools.path(),
            "7zz",
            "7-Zip (z) 25.01 (arm64)",
            "printf 'Enter password:' ; IFS= read -r pw\n\
             echo 'ERROR: Data Error in encrypted file. Wrong password? : movie.mkv' >&2; exit 2",
        );
        let error = run_rar(&sevenz, true, Some("wrong")).await.unwrap_err();
        assert!(
            error.downcast_ref::<ArchivePasswordRequired>().is_some(),
            "{error:#}"
        );
    }

    /// RAR4 stores no password check value: unrar reports a wrong password as
    /// a checksum error in the encrypted file, with exit code 3.
    #[cfg(unix)]
    #[tokio::test]
    async fn rar4_wrong_password_is_typed() {
        let tools = tempfile::tempdir().unwrap();
        let body = "IFS= read -r pw\n\
                    echo 'Checksum error in the encrypted file movie.mkv. Corrupt file or wrong password.' >&2; exit 3";
        let unrar = fake_extractor(tools.path(), "unrar", "UNRAR 7.20 freeware", body);
        let error = run_rar(&unrar, false, Some("wrong")).await.unwrap_err();
        assert!(
            error.downcast_ref::<ArchivePasswordRequired>().is_some(),
            "{error:#}"
        );
    }

    #[test]
    fn only_utf8_locales_are_left_alone() {
        for (locale, utf8) in [
            (Some("en_US.UTF-8"), true),
            (Some("C.utf8"), true),
            (Some("C"), false),
            (Some("de_DE.ISO-8859-1"), false),
            (None, false),
        ] {
            assert_eq!(is_utf8_locale(locale.map(std::ffi::OsStr::new)), utf8);
        }
    }

    /// unrar must not find the set's other, perhaps half-written, volumes.
    #[test]
    fn a_checked_volume_has_no_neighbours() {
        let work = tempfile::tempdir().unwrap();
        for name in ["a.part1.rar", "a.part2.rar"] {
            fs::write(work.path().join(name), name).unwrap();
        }
        let (dir, link) = link_alone(&work.path().join("a.part1.rar")).unwrap();
        assert_eq!(link.file_name().unwrap(), "a.part1.rar");
        assert_eq!(fs::read(&link).unwrap(), b"a.part1.rar");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        drop(dir);
        assert!(work.path().join("a.part1.rar").exists());
    }

    /// The prompt we answer ourselves is not evidence of a password problem:
    /// any other failure stays an ordinary failed extraction.
    #[cfg(unix)]
    #[tokio::test]
    async fn answered_prompt_does_not_turn_other_failures_into_password_errors() {
        let tools = tempfile::tempdir().unwrap();
        let body = "printf 'Enter password (will not be echoed): ' >&2\nIFS= read -r pw\n\
                    echo 'movie.mkv - CRC failed' >&2; exit 3";
        let unrar = fake_extractor(tools.path(), "unrar", "UNRAR 7.20 freeware", body);
        let result = run_rar(&unrar, false, Some("s3cr3t pw")).await.unwrap();
        assert!(!result.success);
    }

    /// Extractors that are not known to read a piped password (old unrar,
    /// unrar-free, p7zip) still get it as an argument.
    #[cfg(unix)]
    #[tokio::test]
    async fn unknown_extractors_fall_back_to_the_password_argument() {
        let tools = tempfile::tempdir().unwrap();
        let body = "[ \"$secret_in_argv\" = yes ] || exit 7\nmkdir -p \"$out\"; printf x > \"$out/movie.mkv\"; echo 'All OK'";
        for (name, banner) in [
            (
                "unrar",
                "UNRAR 5.61 beta 1 freeware      Copyright (c) 1993-2018 Alexander Roshal",
            ),
            ("unrar-free", "unrar-free 0.3.1"),
            (
                "7z",
                "7-Zip [64] 16.02 : Copyright (c) 1999-2016 Igor Pavlov : 2016-05-21\np7zip Version 16.02",
            ),
        ] {
            let bin = fake_extractor(tools.path(), name, banner, body);
            let result = run_rar(&bin, name == "7z", Some("s3cr3t")).await.unwrap();
            assert!(result.success, "{name}: {}", result.error_output);
        }
    }

    #[test]
    fn stdin_password_support_is_read_from_the_banner() {
        for (banner, expected) in [
            (
                "UNRAR 7.20 beta 3 freeware      Copyright (c) 1993-2025 Alexander Roshal",
                true,
            ),
            (
                "UNRAR 6.21 freeware      Copyright (c) 1993-2023 Alexander Roshal",
                true,
            ),
            ("RAR 7.01   Copyright (c) 1993-2024 Alexander Roshal", true),
            ("UNRAR 5.61 beta 1 freeware", false),
            ("unrar-free 0.3.1", false),
            (
                "7-Zip (z) 25.01 (arm64) : Copyright (c) 1999-2025 Igor Pavlov : 2025-08-03",
                true,
            ),
            (
                "7-Zip 23.01 (x64) : Copyright (c) 1999-2023 Igor Pavlov : 2023-06-20",
                true,
            ),
            (
                "7-Zip [64] 16.02 : Copyright (c) 1999-2016 Igor Pavlov\np7zip Version 16.02",
                false,
            ),
            ("", false),
        ] {
            assert_eq!(
                banner_reads_password_from_stdin(banner),
                expected,
                "{banner}"
            );
        }
    }

    #[test]
    fn password_args_never_carry_the_password_in_stdin_mode() {
        let rar = Path::new("/tmp/test.rar");
        let out = Path::new("/tmp/out");
        let stdin = PasswordArg::Stdin;
        assert!(
            rar_extract_args_with_unrar(rar, out, &stdin)
                .iter()
                .any(|a| a == "-p")
        );
        assert!(
            !rar_extract_args_with_7z(rar, out, &stdin)
                .iter()
                .any(|a| a.starts_with("-p"))
        );
        assert!(
            !sevenz_extract_args(rar, out, &stdin)
                .iter()
                .any(|a| a.starts_with("-p"))
        );
    }

    /// An encrypted ZIP asks for a password before anything is written.
    #[tokio::test]
    async fn encrypted_zip_without_a_password_is_typed() {
        let work = tempfile::tempdir().unwrap();
        // One stored entry with the encryption flag set.
        let name = b"a.txt";
        let payload = [0u8; 12];
        let mut zip = Vec::new();
        let common = |out: &mut Vec<u8>| {
            for value in [20u16, 1, 0, 0, 0x21] {
                out.extend(value.to_le_bytes());
            }
            for value in [0u32, 12, 0] {
                out.extend(value.to_le_bytes());
            }
            out.extend((name.len() as u16).to_le_bytes());
            out.extend(0u16.to_le_bytes());
        };
        zip.extend(0x0403_4b50u32.to_le_bytes());
        common(&mut zip);
        zip.extend(name);
        zip.extend(payload);
        let central = zip.len() as u32;
        zip.extend(0x0201_4b50u32.to_le_bytes());
        zip.extend(20u16.to_le_bytes());
        common(&mut zip);
        zip.extend([0; 14]);
        zip.extend(name);
        let size = zip.len() as u32 - central;
        zip.extend(0x0605_4b50u32.to_le_bytes());
        for value in [0u16, 0, 1, 1] {
            zip.extend(value.to_le_bytes());
        }
        zip.extend(size.to_le_bytes());
        zip.extend(central.to_le_bytes());
        zip.extend(0u16.to_le_bytes());
        let path = work.path().join("locked.zip");
        fs::write(&path, zip).unwrap();

        let out = work.path().join("out");
        let error = extract_zip(&path, &out).await.unwrap_err();
        assert!(
            error.downcast_ref::<ArchivePasswordRequired>().is_some(),
            "{error:#}"
        );
        assert!(!out.exists());
    }

    /// End to end against a real 7z, when one is installed: an encrypted
    /// ZIP extracts with the right password and is typed for a wrong one.
    #[tokio::test]
    async fn real_7z_encrypted_zip_round_trip() {
        let Some(sevenz) = find_7z() else {
            eprintln!("skipping: no 7z/7zz/7za on PATH");
            return;
        };
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("movie.mkv"), b"payload").unwrap();
        let archive = work.path().join("release.zip");
        let created = std::process::Command::new(&sevenz)
            .current_dir(work.path())
            .args(["a", "-tzip", "-pp4ss word", "release.zip", "movie.mkv"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");
        let ok = work.path().join("ok");
        let result = extract_zip_with_password(&archive, &ok, Some("p4ss word"))
            .await
            .unwrap();
        assert!(result.success, "extraction with the right password failed");
        assert_eq!(fs::read(ok.join("movie.mkv")).unwrap(), b"payload");
        let error = extract_zip_with_password(&archive, &work.path().join("bad"), Some("nope"))
            .await
            .unwrap_err();
        assert!(
            error.downcast_ref::<ArchivePasswordRequired>().is_some(),
            "{error:#}"
        );
    }

    /// End to end against a real 7z, when one is installed: an encrypted
    /// archive (with encrypted headers) extracts with the right password and
    /// reports a typed error for a wrong or missing one, without hanging.
    #[tokio::test]
    async fn real_7z_encrypted_archive_round_trip() {
        let Some(sevenz) = find_7z() else {
            eprintln!("skipping: no 7z/7zz/7za on PATH");
            return;
        };
        let work = tempfile::tempdir().unwrap();
        fs::write(work.path().join("movie.mkv"), b"payload").unwrap();
        let archive = work.path().join("release.7z");
        let created = std::process::Command::new(&sevenz)
            .current_dir(work.path())
            .args(["a", "-pp4ss word", "-mhe=on", "release.7z", "movie.mkv"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");

        let run = |password: Option<&'static str>, out: &'static str| {
            let sevenz = sevenz.clone();
            let archive = archive.clone();
            let out = work.path().join(out);
            async move {
                tokio::time::timeout(
                    std::time::Duration::from_mins(1),
                    extract_7z_with(&sevenz, &archive, &out, password, &OutputSteps::default()),
                )
                .await
                .expect("7z must not hang waiting for a password")
            }
        };

        let ok = run(Some("p4ss word"), "ok").await.unwrap();
        assert!(ok.success, "{}", ok.error_output);
        assert_eq!(
            fs::read(work.path().join("ok/movie.mkv")).unwrap(),
            b"payload"
        );

        for (password, out) in [(Some("wrong"), "wrong"), (None, "none")] {
            let error = run(password, out).await.unwrap_err();
            assert!(
                error.downcast_ref::<ArchivePasswordRequired>().is_some(),
                "{password:?}: {error:#}"
            );
        }
    }
}

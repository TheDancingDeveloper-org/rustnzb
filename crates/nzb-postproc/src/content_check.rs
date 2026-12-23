//! Content sanity check for finished video downloads (rustnzb#369).
//!
//! PAR2 proves that the files match what the poster hashed, not that they are
//! usable: a poster who builds the recovery set from a broken file produces
//! matching hashes. Some fake or broken posts carry a main video that is
//! almost entirely zero bytes with no container header. Without this check
//! such a job reports Completed and the *arr never looks for another release.
//!
//! The check runs on each video file after verify, repair and extraction:
//!
//! 1. **Container magic.** The first bytes must match the extension:
//!    Matroska/WebM `1A 45 DF A3`, an MP4/QuickTime box type at offset 4,
//!    AVI `RIFF....AVI `, MPEG-TS/M2TS three `0x47` sync bytes one packet
//!    (188, 192 or 204 bytes) apart, starting anywhere in the first packet.
//! 2. **Zero-fill sampling.** `samples` evenly spaced blocks are read; the
//!    file fails when more than `max_zero_block_pct` percent of them are all
//!    zero bytes.
//!
//! Samples (a `sample` token in the path), files smaller than
//! `min_file_size`, and anything that is not a known video extension
//! (including archives that are still packed) are skipped.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use walkdir::WalkDir;

/// Settings for the content check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentCheckConfig {
    /// Run the check at all.
    pub enabled: bool,
    /// Fail a file when more than this percentage of sampled blocks are all
    /// zero bytes. 100 disables the zero-fill test and keeps the magic test.
    pub max_zero_block_pct: u8,
    /// Files smaller than this are not checked.
    pub min_file_size: u64,
    /// Number of evenly spaced blocks sampled per file.
    pub samples: u32,
    /// Size of each sampled block in bytes.
    pub block_size: u64,
}

impl Default for ContentCheckConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_zero_block_pct: 25,
            min_file_size: 50 * 1024 * 1024,
            samples: 16,
            block_size: 1024 * 1024,
        }
    }
}

/// Why a video file failed the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentProblem {
    /// The header does not match the container its extension names.
    BadMagic { container: &'static str },
    /// Too many sampled blocks are all zero bytes.
    ZeroFilled { zero_blocks: u32, samples: u32 },
}

/// One file that failed the check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentFailure {
    pub path: PathBuf,
    pub problem: ContentProblem,
}

impl std::fmt::Display for ContentFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        match &self.problem {
            ContentProblem::BadMagic { container } => {
                write!(f, "{name}: no valid {container} header")
            }
            ContentProblem::ZeroFilled {
                zero_blocks,
                samples,
            } => write!(
                f,
                "{name}: {zero_blocks} of {samples} sampled blocks are zero-filled"
            ),
        }
    }
}

/// Outcome of checking a set of directories.
#[derive(Debug, Default)]
pub struct ContentCheckReport {
    /// Video files that were checked.
    pub checked: usize,
    /// Video files that could not be read (counted in `checked`). They pass:
    /// a read error is not evidence that the post is broken.
    pub unreadable: usize,
    /// Files that failed.
    pub failures: Vec<ContentFailure>,
}

/// Container a video extension implies, or `None` for anything else.
fn container_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "mkv" | "webm" => "Matroska",
        "mp4" | "m4v" | "mov" => "MP4",
        "avi" => "AVI",
        "ts" => "MPEG-TS",
        "m2ts" | "mts" => "M2TS",
        _ => return None,
    })
}

/// True when any path component has a `sample` word in it
/// (`Movie.Sample.mkv`, `sample-movie.mkv`, `Sample/movie.mkv`).
fn is_sample(path: &Path) -> bool {
    path.components().any(|part| {
        part.as_os_str()
            .to_string_lossy()
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word == "sample")
    })
}

/// Box types that can open an MP4/QuickTime file, fragmented MP4 included.
/// A false positive blocklists a good release, so this list leans permissive.
const MP4_BOXES: [&[u8; 4]; 12] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot", b"styp", b"moof", b"sidx",
    b"uuid", b"junk",
];

/// Transport stream packet sizes: plain TS, M2TS (4-byte timecode prefix)
/// and TS with Reed-Solomon parity.
const TS_PACKET_SIZES: [usize; 3] = [188, 192, 204];

/// Whether three sync bytes sit one packet apart, starting within the first
/// packet. Captures can start mid-packet, so the start offset is searched.
fn has_ts_sync(head: &[u8]) -> bool {
    TS_PACKET_SIZES.iter().any(|&size| {
        (0..size).any(|start| (0..3).all(|k| head.get(start + k * size) == Some(&0x47)))
    })
}

/// Whether `head` (the first bytes of the file) matches `container`.
fn magic_matches(container: &str, head: &[u8]) -> bool {
    match container {
        "Matroska" => head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]),
        "MP4" => head.len() >= 8 && MP4_BOXES.iter().any(|b| &head[4..8] == b.as_slice()),
        "AVI" => head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI ",
        "MPEG-TS" | "M2TS" => has_ts_sync(head),
        _ => true,
    }
}

fn read_fully(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match file.read(&mut buf[filled..])? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Check one file. `Ok(None)` means it passed.
pub fn check_file(
    path: &Path,
    container: &'static str,
    config: &ContentCheckConfig,
) -> std::io::Result<Option<ContentProblem>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();

    // Enough for three transport stream packets at any start offset.
    let mut head = [0u8; 1024];
    let got = read_fully(&mut file, &mut head)?;
    if !magic_matches(container, &head[..got]) {
        return Ok(Some(ContentProblem::BadMagic { container }));
    }

    let samples = config.samples.max(1);
    if config.max_zero_block_pct >= 100 {
        return Ok(None);
    }
    let block = config.block_size.clamp(1, len.max(1));
    let span = len.saturating_sub(block);
    let mut buf = vec![0u8; block as usize];
    let mut zero_blocks = 0u32;
    for i in 0..samples {
        let offset = if samples == 1 {
            0
        } else {
            span / u64::from(samples - 1) * u64::from(i)
        };
        file.seek(SeekFrom::Start(offset))?;
        let n = read_fully(&mut file, &mut buf)?;
        if buf[..n].iter().all(|&b| b == 0) {
            zero_blocks += 1;
        }
    }
    let limit = u64::from(samples) * u64::from(config.max_zero_block_pct);
    if u64::from(zero_blocks) * 100 > limit {
        return Ok(Some(ContentProblem::ZeroFilled {
            zero_blocks,
            samples,
        }));
    }
    Ok(None)
}

/// Check every eligible video file under `dirs` (recursively; a directory
/// listed twice is scanned once). Blocking: call from `spawn_blocking`.
pub fn check_dirs(dirs: &[&Path], config: &ContentCheckConfig) -> ContentCheckReport {
    let mut report = ContentCheckReport::default();
    if !config.enabled {
        return report;
    }
    let mut seen = std::collections::HashSet::new();
    for dir in dirs {
        for entry in WalkDir::new(dir).into_iter().flatten() {
            let path = entry.path();
            if !entry.file_type().is_file() || !seen.insert(path.to_path_buf()) {
                continue;
            }
            let Some(container) = container_for(path) else {
                continue;
            };
            if is_sample(path.strip_prefix(dir).unwrap_or(path)) {
                continue;
            }
            match entry.metadata() {
                Ok(meta) if meta.len() >= config.min_file_size => {}
                _ => continue,
            }
            report.checked += 1;
            match check_file(path, container, config) {
                Ok(None) => {}
                Ok(Some(problem)) => report.failures.push(ContentFailure {
                    path: path.to_path_buf(),
                    problem,
                }),
                Err(e) => {
                    report.unreadable += 1;
                    tracing::warn!(file = %path.display(), "Content check could not read file: {e}");
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const MKV_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

    /// Small blocks and sizes so tests stay fast.
    fn config() -> ContentCheckConfig {
        ContentCheckConfig {
            min_file_size: 64 * 1024,
            block_size: 4096,
            ..ContentCheckConfig::default()
        }
    }

    /// A file of `len` bytes starting with `head`, filled with non-zero data
    /// except for the `(start, end)` byte ranges in `zero`.
    fn write_file(path: &Path, head: &[u8], len: usize, zero: &[(usize, usize)]) {
        let mut data: Vec<u8> = (0..len).map(|i| (i % 251) as u8 | 1).collect();
        data[..head.len()].copy_from_slice(head);
        for &(start, end) in zero {
            data[start..end].fill(0);
        }
        File::create(path).unwrap().write_all(&data).unwrap();
    }

    #[test]
    fn healthy_mkv_passes() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            &dir.path().join("Show.S01E01.mkv"),
            &MKV_MAGIC,
            256 * 1024,
            &[],
        );
        let report = check_dirs(&[dir.path()], &config());
        assert_eq!(report.checked, 1);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[test]
    fn mostly_zero_mkv_with_a_valid_header_fails() {
        let dir = tempfile::tempdir().unwrap();
        let len = 256 * 1024;
        // Header intact, everything after the first 8 KiB zeroed (~97%).
        write_file(
            &dir.path().join("Show.S01E01.mkv"),
            &MKV_MAGIC,
            len,
            &[(8192, len)],
        );
        let report = check_dirs(&[dir.path()], &config());
        assert_eq!(report.failures.len(), 1);
        assert!(matches!(
            report.failures[0].problem,
            ContentProblem::ZeroFilled { samples: 16, .. }
        ));
        assert!(report.failures[0].to_string().contains("zero-filled"));
    }

    #[test]
    fn zeros_below_the_threshold_pass() {
        let dir = tempfile::tempdir().unwrap();
        let len = 256 * 1024;
        // One zeroed region covering a single sample of 16 (6%).
        write_file(
            &dir.path().join("a.mkv"),
            &MKV_MAGIC,
            len,
            &[(16384, 24576)],
        );
        let report = check_dirs(&[dir.path()], &config());
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[test]
    fn missing_header_fails_for_each_container() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.mkv", "b.mp4", "c.avi", "d.ts", "e.m2ts"] {
            write_file(&dir.path().join(name), b"\0\0\0\0junk", 128 * 1024, &[]);
        }
        let report = check_dirs(&[dir.path()], &config());
        assert_eq!(report.checked, 5);
        assert_eq!(report.failures.len(), 5, "{:?}", report.failures);
        assert!(
            report
                .failures
                .iter()
                .all(|f| matches!(f.problem, ContentProblem::BadMagic { .. }))
        );
    }

    #[test]
    fn valid_headers_pass_for_each_container() {
        let dir = tempfile::tempdir().unwrap();
        let mut mp4 = vec![0, 0, 0, 0x20];
        mp4.extend_from_slice(b"ftypisom");
        let mut avi = b"RIFF\x10\0\0\0".to_vec();
        avi.extend_from_slice(b"AVI LIST");
        // A capture that starts mid-packet: sync at 17, 205, 393.
        let mut ts = vec![0x11u8; 600];
        for k in 0..3 {
            ts[17 + k * 188] = 0x47;
        }
        let mut m2ts = vec![0x11u8; 600];
        for k in 0..3 {
            m2ts[4 + k * 192] = 0x47;
        }
        write_file(&dir.path().join("a.mp4"), &mp4, 128 * 1024, &[]);
        write_file(&dir.path().join("b.avi"), &avi, 128 * 1024, &[]);
        write_file(&dir.path().join("c.ts"), &ts, 128 * 1024, &[]);
        write_file(&dir.path().join("d.m2ts"), &m2ts, 128 * 1024, &[]);
        let report = check_dirs(&[dir.path()], &config());
        assert_eq!(report.checked, 4);
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[test]
    fn ts_sync_needs_three_packets_at_a_known_stride() {
        let mut parity = vec![0x11u8; 700];
        for k in 0..3 {
            parity[30 + k * 204] = 0x47;
        }
        assert!(has_ts_sync(&parity), "204-byte packets");

        let mut two = vec![0x11u8; 700];
        two[0] = 0x47;
        two[188] = 0x47;
        assert!(!has_ts_sync(&two), "two syncs are not enough");

        let mut odd = vec![0x11u8; 700];
        for k in 0..3 {
            odd[k * 190] = 0x47;
        }
        assert!(!has_ts_sync(&odd), "190 is not a packet size");
    }

    #[test]
    fn disabled_check_reads_nothing() {
        let dir = tempfile::tempdir().unwrap();
        write_file(
            &dir.path().join("a.mkv"),
            b"\0\0\0\0",
            128 * 1024,
            &[(0, 128 * 1024)],
        );
        let config = ContentCheckConfig {
            enabled: false,
            ..config()
        };
        let report = check_dirs(&[dir.path()], &config);
        assert_eq!(report.checked, 0);
        assert!(report.failures.is_empty());
    }

    #[test]
    fn samples_small_files_archives_and_other_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let bad = b"\0\0\0\0";
        write_file(&dir.path().join("Movie.Sample.mkv"), bad, 128 * 1024, &[]);
        write_file(&dir.path().join("sample-movie.mkv"), bad, 128 * 1024, &[]);
        std::fs::create_dir(dir.path().join("Sample")).unwrap();
        write_file(&dir.path().join("Sample/movie.mkv"), bad, 128 * 1024, &[]);
        write_file(&dir.path().join("tiny.mkv"), bad, 1024, &[]);
        write_file(&dir.path().join("movie.part01.rar"), bad, 128 * 1024, &[]);
        write_file(&dir.path().join("movie.nfo"), bad, 128 * 1024, &[]);
        write_file(
            &dir.path().join("Example.Movie.mkv"),
            &MKV_MAGIC,
            128 * 1024,
            &[],
        );
        let report = check_dirs(&[dir.path()], &config());
        assert_eq!(report.checked, 1, "only Example.Movie.mkv is eligible");
        assert!(report.failures.is_empty(), "{:?}", report.failures);
    }

    #[test]
    fn threshold_100_keeps_only_the_magic_test() {
        let dir = tempfile::tempdir().unwrap();
        let len = 256 * 1024;
        write_file(&dir.path().join("a.mkv"), &MKV_MAGIC, len, &[(8192, len)]);
        let config = ContentCheckConfig {
            max_zero_block_pct: 100,
            ..config()
        };
        assert!(check_dirs(&[dir.path()], &config).failures.is_empty());
    }
}

//! rustnzb#369: a job whose main video is zero-filled or has no container
//! header must fail post-processing instead of completing, so the *arr
//! blocklists the release and searches for another.
//!
//! Videos are written as sparse files (`set_len`), so a 64 MiB file costs no
//! disk space and the default thresholds (50 MiB minimum, 16 x 1 MiB
//! samples) are exercised as shipped.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use nzb_postproc::{PostProcConfig, run_pipeline};

const SIZE: u64 = 64 * 1024 * 1024;
const MKV_MAGIC: [u8; 4] = [0x1A, 0x45, 0xDF, 0xA3];

/// A `SIZE`-byte file that starts with `head`. The rest is zero (sparse), or
/// non-zero data throughout when `filled` is set.
fn write_video(path: &Path, head: &[u8], filled: bool) {
    let mut file = File::create(path).unwrap();
    file.write_all(head).unwrap();
    file.set_len(SIZE).unwrap();
    if filled {
        let block = vec![0x5Au8; 1024 * 1024];
        let mut offset = 0;
        while offset < SIZE {
            file.seek(SeekFrom::Start(offset.max(head.len() as u64)))
                .unwrap();
            let len = block.len().min((SIZE - offset) as usize);
            file.write_all(&block[..len]).unwrap();
            offset += 1024 * 1024;
        }
    }
}

fn config(out: &Path) -> PostProcConfig {
    PostProcConfig {
        output_dir: Some(out.to_path_buf()),
        ..PostProcConfig::default()
    }
}

#[tokio::test]
async fn zero_filled_video_fails_the_job() {
    let job = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    // Valid header, everything else zero: the shape from the issue where the
    // first bytes survived and the *arr imported an unplayable file.
    write_video(
        &job.path().join("Show.S01E01.1080p.WEB.mkv"),
        &MKV_MAGIC,
        false,
    );

    let result = run_pipeline(job.path(), &config(out.path())).await;
    assert!(
        !result.success,
        "zero-filled video must fail: {:?}",
        result.stages
    );
    let error = result.error.unwrap_or_default();
    assert!(error.contains("zero-filled"), "{error}");
    assert_eq!(
        result.failure_code.map(|c| c.to_string()).as_deref(),
        Some("content_invalid")
    );
}

#[tokio::test]
async fn headerless_video_fails_the_job() {
    let job = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write_video(&job.path().join("Show.S01E01.mkv"), b"\0\0\0\0", true);

    let result = run_pipeline(job.path(), &config(out.path())).await;
    assert!(!result.success, "{:?}", result.stages);
    assert!(
        result
            .error
            .unwrap_or_default()
            .contains("no valid Matroska header")
    );
}

#[tokio::test]
async fn healthy_video_completes() {
    let job = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write_video(&job.path().join("Show.S01E01.mkv"), &MKV_MAGIC, true);

    let result = run_pipeline(job.path(), &config(out.path())).await;
    assert!(result.success, "{:?} {:?}", result.error, result.stages);
}

#[tokio::test]
async fn disabled_check_lets_a_zero_filled_video_complete() {
    let job = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    write_video(&job.path().join("Show.S01E01.mkv"), &MKV_MAGIC, false);

    let mut config = config(out.path());
    config.content_check.enabled = false;
    let result = run_pipeline(job.path(), &config).await;
    assert!(result.success, "{:?} {:?}", result.error, result.stages);
}

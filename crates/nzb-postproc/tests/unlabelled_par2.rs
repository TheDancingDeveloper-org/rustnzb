//! rustnzb#368: an obfuscated post whose files all arrive without an
//! extension (the NZB names every file after the release) must still be
//! verified, repaired and renamed from its PAR2 set.
//!
//! Before the fix the PAR2 index and volumes were found by extension only, so
//! the pipeline logged `par2_files=0`, skipped verify and repair, and moved a
//! damaged, extension-less video to complete.
#![cfg(unix)]

use std::path::Path;

use mock_nntp_server::damage::{DamageRelease, RECOVERY_VOLUME_BLOCKS};
use nzb_postproc::{PostProcConfig, run_pipeline};

const RELEASE: &str = "Show.S06E05.German.1080p.WEB.H264-GRP";

fn config(failed: usize) -> PostProcConfig {
    PostProcConfig {
        articles_failed: failed,
        content_articles_failed: failed,
        skip_extract: true,
        cleanup_after_extract: false,
        ..PostProcConfig::default()
    }
}

/// Write the release the way the issue's NZB lands on disk once each file has
/// its own name: `RELEASE`, `RELEASE (2)`, ... with no extensions. The video
/// comes first; the third article of the video is zeroed when `damage` is set
/// (outside the first 16 KiB, so the file is still matched by its hash).
fn write_unlabelled(release: &DamageRelease, dir: &Path, damage: bool) {
    let video = &release.data_files[0];
    let mut bytes = video.payload.clone();
    if damage {
        let segment = &video.segments[2];
        let start = segment.offset as usize;
        bytes[start..start + segment.body.len()].fill(0);
    }
    std::fs::write(dir.join(RELEASE), bytes).unwrap();
    // The NFO keeps its name; it is not part of the problem.
    let nfo = &release.data_files[1];
    std::fs::write(dir.join(&nfo.filename), &nfo.payload).unwrap();

    let par2_payloads = std::iter::once(&release.par2_index.payload)
        .chain(release.volumes.iter().map(|v| &v.file.payload));
    for (n, payload) in (2..).zip(par2_payloads) {
        std::fs::write(dir.join(format!("{RELEASE} ({n})")), payload).unwrap();
    }
}

fn release() -> DamageRelease {
    DamageRelease::generate_with_volumes(RELEASE, 368, &RECOVERY_VOLUME_BLOCKS)
}

#[tokio::test]
async fn damaged_post_without_extensions_is_repaired_and_renamed() {
    let release = release();
    let job = tempfile::tempdir().unwrap();
    write_unlabelled(&release, job.path(), true);

    let result = run_pipeline(job.path(), &config(1)).await;
    assert!(result.success, "{:?} {:?}", result.error, result.stages);

    let video = &release.data_files[0];
    let repaired = std::fs::read(job.path().join(&video.filename))
        .unwrap_or_else(|e| panic!("{} missing after repair: {e}", video.filename));
    assert!(
        repaired == video.payload,
        "video not byte-identical after repair"
    );
}

#[tokio::test]
async fn clean_post_without_extensions_gets_its_real_names() {
    let release = release();
    let job = tempfile::tempdir().unwrap();
    write_unlabelled(&release, job.path(), false);

    let result = run_pipeline(job.path(), &config(0)).await;
    assert!(result.success, "{:?} {:?}", result.error, result.stages);
    assert!(
        job.path().join(&release.data_files[0].filename).exists(),
        "video should be renamed to its PAR2 name"
    );
}

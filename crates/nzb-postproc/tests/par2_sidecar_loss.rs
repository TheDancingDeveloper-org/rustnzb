//! An NFO that PAR2 can't repair does not fail a job whose content is intact,
//! but it must not hide content that is known to be lost.

use std::fs;

use mock_nntp_server::damage::{DAMAGE_SLICE_SIZE, DamageRelease, seeded_bytes};
use nzb_postproc::{ContentCheckConfig, PostProcConfig, PostProcResult, run_pipeline};

async fn run_without_the_nfo(content_articles_failed: usize) -> PostProcResult {
    let slice = DAMAGE_SLICE_SIZE as usize;
    let files = vec![
        ("movie.bin".to_string(), seeded_bytes(1, slice * 3)),
        ("movie.nfo".to_string(), seeded_bytes(2, slice * 3)),
    ];
    // The missing NFO needs three blocks; the release carries one.
    let release = DamageRelease::from_files("movie", files, &[1]);
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("movie.bin"), &release.data_files[0].payload).unwrap();
    release.write_par2(dir.path());
    let config = PostProcConfig {
        articles_failed: content_articles_failed + 1,
        content_articles_failed,
        sidecar_articles_failed: 1,
        skip_extract: true,
        cleanup_after_extract: false,
        content_check: ContentCheckConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    run_pipeline(dir.path(), &config).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrepairable_nfo_alone_does_not_fail_the_job() {
    let result = run_without_the_nfo(0).await;
    assert!(result.success, "{:?}", result.stages);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrepairable_nfo_does_not_hide_lost_content() {
    let result = run_without_the_nfo(1).await;
    assert!(!result.success, "{:?}", result.stages);
}

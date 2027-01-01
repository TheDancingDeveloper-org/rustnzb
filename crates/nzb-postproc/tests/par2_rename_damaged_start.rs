//! rustnzb#460: obfuscated files damaged in their first 16 KiB do not match the
//! hash PAR2 keeps of it. They must still get their PAR2 names, or each counts
//! as missing in full and the set looks unrepairable.

use std::fs;

use mock_nntp_server::damage::{DAMAGE_SLICE_SIZE, DamageRelease, seeded_bytes};
use nzb_core::models::StageStatus;
use nzb_postproc::{ContentCheckConfig, PostProcConfig, run_pipeline};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn obfuscated_files_damaged_at_the_start_are_renamed_and_repaired() {
    let files: Vec<(String, Vec<u8>)> = (1..=4u64)
        .map(|n| (format!("movie.part{n}.bin"), seeded_bytes(n, 60_000)))
        .collect();
    let release = DamageRelease::from_files("movie", files, &[1, 2]);
    // One whole file needs more blocks than the release carries.
    assert!(60_000 / DAMAGE_SLICE_SIZE > u64::from(release.recovery_blocks()));

    let dir = tempfile::tempdir().unwrap();
    for (index, file) in release.data_files.iter().enumerate() {
        let mut payload = file.payload.clone();
        if index < 2 {
            payload[100..200].fill(0);
        }
        fs::write(dir.path().join(format!("0a1b2c.{}", index + 10)), payload).unwrap();
    }
    release.write_par2(dir.path());

    let config = PostProcConfig {
        verify_required: true,
        skip_extract: true,
        cleanup_after_extract: false,
        content_check: ContentCheckConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let result = run_pipeline(dir.path(), &config).await;

    assert!(result.success, "{:?}", result.stages);
    assert!(
        result
            .stages
            .iter()
            .any(|stage| stage.name == "Repair" && stage.status == StageStatus::Success),
        "{:?}",
        result.stages
    );
    for file in &release.data_files {
        assert!(
            fs::read(dir.path().join(&file.filename)).unwrap() == file.payload,
            "{} was not repaired",
            file.filename
        );
    }
}

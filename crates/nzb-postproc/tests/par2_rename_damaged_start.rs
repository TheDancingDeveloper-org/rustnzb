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

    let result = run_pipeline(dir.path(), &verify_config()).await;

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

fn verify_config() -> PostProcConfig {
    PostProcConfig {
        verify_required: true,
        skip_extract: true,
        cleanup_after_extract: false,
        content_check: ContentCheckConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// A file that only shares a zero-filled slice with a missing file is not that
/// file, and repair must not write over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_sharing_only_zeros_with_a_missing_one_is_left_alone() {
    let slice = DAMAGE_SLICE_SIZE as usize;
    let mut first = seeded_bytes(1, slice * 3);
    first[slice..slice * 2].fill(0);
    let files = vec![
        ("movie.part1.bin".to_string(), first.clone()),
        ("movie.part2.bin".to_string(), seeded_bytes(2, slice * 3)),
    ];
    let release = DamageRelease::from_files("movie", files, &[1, 2, 4]);
    let mut unrelated = seeded_bytes(9, slice * 3);
    unrelated[slice..slice * 2].fill(0);

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("movie.part2.bin"),
        &release.data_files[1].payload,
    )
    .unwrap();
    fs::write(dir.path().join("extra.bin"), &unrelated).unwrap();
    release.write_par2(dir.path());

    let result = run_pipeline(dir.path(), &verify_config()).await;

    assert!(result.success, "{:?}", result.stages);
    assert!(fs::read(dir.path().join("extra.bin")).unwrap() == unrelated);
    assert!(fs::read(dir.path().join("movie.part1.bin")).unwrap() == first);
}

/// A file larger than the missing one can't be a damaged copy of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn larger_file_sharing_a_slice_with_a_missing_one_is_left_alone() {
    let slice = DAMAGE_SLICE_SIZE as usize;
    let first = seeded_bytes(1, slice * 3);
    let files = vec![
        ("movie.part1.bin".to_string(), first.clone()),
        ("movie.part2.bin".to_string(), seeded_bytes(2, slice * 3)),
    ];
    let release = DamageRelease::from_files("movie", files, &[1, 2, 4]);
    let mut unrelated = seeded_bytes(9, slice * 5);
    unrelated[slice..slice * 2].copy_from_slice(&first[slice..slice * 2]);

    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("movie.part2.bin"),
        &release.data_files[1].payload,
    )
    .unwrap();
    fs::write(dir.path().join("extra.bin"), &unrelated).unwrap();
    release.write_par2(dir.path());

    let result = run_pipeline(dir.path(), &verify_config()).await;

    assert!(result.success, "{:?}", result.stages);
    assert!(fs::read(dir.path().join("extra.bin")).unwrap() == unrelated);
    assert!(fs::read(dir.path().join("movie.part1.bin")).unwrap() == first);
}

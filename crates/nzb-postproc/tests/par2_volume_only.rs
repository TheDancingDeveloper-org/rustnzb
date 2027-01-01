//! A post can ship only `.volNN+NN.par2` recovery volumes, or an unreadable
//! index. The volumes carry the same metadata, so they must still drive
//! verification, for each recovery set on its own.

use std::fs;
use std::path::Path;

use mock_nntp_server::damage::{DamageRelease, seeded_bytes};
use nzb_core::models::StageStatus;
use nzb_postproc::{PostProcConfig, PostProcResult, run_pipeline};

/// A release on disk with `damage` bytes of its first data file overwritten.
fn write_release(release: &DamageRelease, dir: &Path) {
    for (index, file) in release.data_files.iter().enumerate() {
        let mut payload = file.payload.clone();
        if index == 0 {
            payload[10..20].fill(0);
        }
        fs::write(dir.join(&file.filename), payload).unwrap();
    }
    release.write_par2(dir);
}

async fn run(dir: &Path) -> PostProcResult {
    let config = PostProcConfig {
        articles_failed: 1,
        content_articles_failed: 1,
        skip_extract: true,
        cleanup_after_extract: false,
        content_check: nzb_postproc::ContentCheckConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    run_pipeline(dir, &config).await
}

fn assert_repaired(result: &PostProcResult, releases: &[&DamageRelease], dir: &Path) {
    assert!(result.success, "{:?}", result.stages);
    let repairs = result
        .stages
        .iter()
        .filter(|stage| stage.name == "Repair" && stage.status == StageStatus::Success)
        .count();
    assert_eq!(repairs, releases.len(), "{:?}", result.stages);
    for file in releases.iter().flat_map(|release| &release.data_files) {
        assert!(
            fs::read(dir.join(&file.filename)).unwrap() == file.payload,
            "{} was not repaired",
            file.filename
        );
    }
}

fn volume_path(release: &DamageRelease, index: usize, dir: &Path) -> std::path::PathBuf {
    dir.join(&release.volumes[index].file.filename)
}

/// Overwrite the first FileDesc packet, so that file is no longer described.
fn damage_file_description(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let kind = b"PAR 2.0\0FileDesc";
    let at = bytes
        .windows(kind.len())
        .position(|window| window == kind)
        .expect("volume carries a FileDesc packet");
    bytes[at + kind.len() + 20] ^= 0xff;
    fs::write(path, bytes).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn volumes_without_an_index_repair_despite_an_unreadable_first_volume() {
    let dir = tempfile::tempdir().unwrap();
    let release = DamageRelease::generate_with_volumes("volonly", 1, &[1, 2, 4]);
    write_release(&release, dir.path());
    fs::remove_file(dir.path().join(&release.par2_index.filename)).unwrap();
    fs::write(volume_path(&release, 0, dir.path()), b"not a par2 file").unwrap();

    let result = run(dir.path()).await;
    assert_repaired(&result, &[&release], dir.path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn partly_readable_first_volume_does_not_hide_a_complete_one() {
    let dir = tempfile::tempdir().unwrap();
    let release = DamageRelease::generate_with_volumes("partial", 2, &[1, 2, 4]);
    write_release(&release, dir.path());
    fs::remove_file(dir.path().join(&release.par2_index.filename)).unwrap();
    damage_file_description(&volume_path(&release, 0, dir.path()));

    let result = run(dir.path()).await;
    assert_repaired(&result, &[&release], dir.path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn index_of_one_set_does_not_hide_a_volume_only_set() {
    let dir = tempfile::tempdir().unwrap();
    let indexed = DamageRelease::generate_with_volumes("indexed", 3, &[1, 2, 4]);
    let mut volume_only = DamageRelease::generate_with_volumes("volonly", 4, &[1, 2, 4]);
    // Releases share the fixture's recovery set id; this one needs its own.
    let par2 = volume_only
        .par2
        .clone()
        .with_recovery_set_id(*b"rustnzbfixture02");
    for volume in &mut volume_only.volumes {
        volume.file.payload = par2.volume_bytes(&volume.exponents);
    }
    write_release(&indexed, dir.path());
    write_release(&volume_only, dir.path());
    fs::remove_file(dir.path().join(&volume_only.par2_index.filename)).unwrap();

    let result = run(dir.path()).await;
    assert_repaired(&result, &[&indexed, &volume_only], dir.path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_file_missing_from_all_volume_metadata_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let release = DamageRelease::generate_with_volumes("undescribed", 5, &[1, 2, 4]);
    write_release(&release, dir.path());
    fs::remove_file(dir.path().join(&release.par2_index.filename)).unwrap();
    for index in 0..release.volumes.len() {
        damage_file_description(&volume_path(&release, index, dir.path()));
    }

    let result = run(dir.path()).await;
    assert!(!result.success, "{:?}", result.stages);
}

/// A post can't make the job write outside its folder through PAR2 filenames.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_naming_a_file_outside_the_job_is_refused() {
    let parent = tempfile::tempdir().unwrap();
    let dir = parent.path().join("job");
    fs::create_dir(&dir).unwrap();
    let files = vec![("../escaped.bin".to_string(), seeded_bytes(6, 20_000))];
    let release = DamageRelease::from_files("outside", files, &[64]);
    fs::write(dir.join("0a1b2c.bin"), &release.data_files[0].payload).unwrap();
    release.write_par2(&dir);

    let result = run(&dir).await;
    assert!(!result.success, "{:?}", result.stages);
    assert!(!parent.path().join("escaped.bin").exists());
    assert!(dir.join("0a1b2c.bin").exists());
}

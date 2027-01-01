//! rustnzb#460: volumes full of padding can share their first 16 KiB, so the
//! hash PAR2 keeps of it fits several names. Each file must still get its own.

use std::fs;

use mock_nntp_server::damage::{DAMAGE_SLICE_SIZE, DamageRelease, seeded_bytes};
use nzb_core::models::StageStatus;
use nzb_postproc::{ContentCheckConfig, PostProcConfig, PostProcResult, run_pipeline};

const SLICE: usize = DAMAGE_SLICE_SIZE as usize;

/// Two ordinary files and five that differ only in their last, short slice.
fn release() -> DamageRelease {
    let padded = |n: u64| {
        let mut bytes = seeded_bytes(99, SLICE);
        bytes.resize(SLICE * 6, 0xff);
        bytes.extend(seeded_bytes(n, 20));
        bytes
    };
    let files = (1..=7u64)
        .map(|n| {
            let bytes = if n <= 2 {
                seeded_bytes(n, SLICE * 6)
            } else {
                padded(n)
            };
            (format!("movie.part{n}.bin"), bytes)
        })
        .collect();
    DamageRelease::from_files("movie", files, &[1, 2])
}

async fn run(dir: &std::path::Path, verify_required: bool) -> PostProcResult {
    let config = PostProcConfig {
        verify_required,
        skip_extract: true,
        cleanup_after_extract: false,
        content_check: ContentCheckConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    run_pipeline(dir, &config).await
}

/// Write the release under obfuscated names, in an order unlike the PAR2 one.
fn write_obfuscated(release: &DamageRelease, dir: &std::path::Path) {
    for (index, file) in release.data_files.iter().enumerate() {
        let name = format!("0a1b2c.{}", 10 + (index * 3) % 7);
        fs::write(dir.join(name), &file.payload).unwrap();
    }
    release.write_par2(dir);
}

fn assert_restored(release: &DamageRelease, dir: &std::path::Path) {
    for file in &release.data_files {
        assert!(
            fs::read(dir.join(&file.filename)).is_ok_and(|bytes| bytes == file.payload),
            "{} is missing or has another file's content",
            file.filename
        );
    }
    let left = fs::read_dir(dir)
        .unwrap()
        .filter(|entry| {
            let name = entry.as_ref().unwrap().file_name();
            name.to_string_lossy().starts_with("0a1b2c")
        })
        .count();
    assert_eq!(left, 0, "files kept their obfuscated names");
}

fn repaired(result: &PostProcResult) -> bool {
    result
        .stages
        .iter()
        .any(|stage| stage.name == "Repair" && stage.status == StageStatus::Success)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_sharing_their_start_get_their_own_names_without_verification() {
    let (release, dir) = (release(), tempfile::tempdir().unwrap());
    write_obfuscated(&release, dir.path());

    let result = run(dir.path(), false).await;

    assert!(result.success, "{:?}", result.stages);
    assert_restored(&release, dir.path());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_sharing_their_start_need_no_repair() {
    let (release, dir) = (release(), tempfile::tempdir().unwrap());
    write_obfuscated(&release, dir.path());

    let result = run(dir.path(), true).await;

    assert!(result.success, "{:?}", result.stages);
    assert!(!repaired(&result), "{:?}", result.stages);
    assert_restored(&release, dir.path());
}

/// The damage hits the only bytes that tell the file apart. It gets the name
/// the others leave over, so repair needs one block and not a whole file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_file_sharing_its_start_gets_the_name_left_over() {
    let (release, dir) = (release(), tempfile::tempdir().unwrap());
    write_obfuscated(&release, dir.path());
    let victim = (0..7)
        .map(|n| dir.path().join(format!("0a1b2c.{}", 10 + n)))
        .find(|path| fs::read(path).unwrap() == release.data_files[3].payload)
        .unwrap();
    let mut bytes = fs::read(&victim).unwrap();
    bytes[SLICE * 6..].fill(0);
    fs::write(&victim, bytes).unwrap();

    let result = run(dir.path(), true).await;

    assert!(result.success, "{:?}", result.stages);
    assert!(repaired(&result), "{:?}", result.stages);
    assert_restored(&release, dir.path());
}

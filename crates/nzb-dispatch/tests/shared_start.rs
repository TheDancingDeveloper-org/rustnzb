//! rustnzb#460: obfuscated volumes full of padding share their first 16 KiB,
//! so the hash PAR2 keeps of it fits several files. The slice map must not
//! report an intact download as damaged by mixing them up.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mock_nntp_server::SAMPLE_GROUP;
use mock_nntp_server::damage::{DAMAGE_SLICE_SIZE, DamageRelease, seeded_bytes};
use nzb_core::models::SliceMapSummary;
use nzb_decode::SharedFold;
use nzb_dispatch::bandwidth::{BandwidthConfig, BandwidthLimiter};
use nzb_dispatch::{DispatchEngine, DispatchHandle, ProgressUpdate};
use nzb_nntp::testutil::{MockConfig, MockNntpServer, test_config};
use nzb_postproc::{ContentCheckConfig, PostProcConfig, run_pipeline};
use parking_lot::Mutex;
use tokio::sync::mpsc;

const SLICE: usize = DAMAGE_SLICE_SIZE as usize;
const FILES: u64 = 6;

/// How the files are made and posted.
#[derive(Clone, Copy, Default)]
struct Post {
    /// Files posted with their last slice zeroed.
    bad_tails: &'static [usize],
    /// A file also posted with a bad byte in slice 5, which all files share.
    bad_middle: Option<usize>,
    /// Every file has the same content.
    identical: bool,
    /// Hold recovery volumes until the slice map shows damage.
    defer: bool,
}

/// Files that differ only in their last, short slice, intact and as posted.
fn release(post: Post) -> (DamageRelease, DamageRelease) {
    let files = |damaged: bool| -> Vec<(String, Vec<u8>)> {
        (0..FILES)
            .map(|n| {
                let mut bytes = seeded_bytes(99, SLICE);
                bytes.resize(SLICE * 6, 0xff);
                let file = n as usize;
                let tail = if damaged && post.bad_tails.contains(&file) {
                    vec![0; 20]
                } else {
                    seeded_bytes(if post.identical { 7 } else { n }, 20)
                };
                bytes.extend(tail);
                if damaged && post.bad_middle == Some(file) {
                    bytes[SLICE * 5 + 5] = 1;
                }
                (format!("movie.part{n}.bin"), bytes)
            })
            .collect()
    };
    (
        DamageRelease::from_files("movie", files(false), &[1, 2, 4, 8]),
        DamageRelease::from_files("movie", files(true), &[1, 2, 4, 8]),
    )
}

struct Download {
    release: DamageRelease,
    map: SliceMapSummary,
    fold: Option<SharedFold>,
    /// Recovery volumes fetched.
    volumes: usize,
    dir: tempfile::TempDir,
}

/// Download the release under obfuscated names, its files listed in reverse.
async fn download(post: Post) -> Download {
    let (release, posted) = release(post);
    let mut articles = release.encoded_articles();
    let served = posted.encoded_articles();
    for segment in posted.data_files.iter().flat_map(|file| &file.segments) {
        articles.insert(
            segment.message_id.clone(),
            served[&segment.message_id].clone(),
        );
    }
    let count = articles.len() as u64;
    let server = MockNntpServer::start(MockConfig {
        articles,
        groups: HashMap::from([(SAMPLE_GROUP.to_string(), (count, 1, count))]),
        ..MockConfig::default()
    })
    .await;
    let mut config = test_config(server.port());
    config.connections = 3;
    let pool = DispatchHandle::new(
        Arc::new(Mutex::new(vec![config])),
        Arc::new(BandwidthLimiter::new(BandwidthConfig::default())),
        0,
    );
    pool.set_defer_par2_volumes(post.defer);
    pool.start();

    let mut xml = String::from_utf8(release.nzb_xml(&[])).unwrap();
    for (i, file) in release.data_files.iter().enumerate() {
        xml = xml.replace(
            &format!("\"{}\"", file.filename),
            &format!("\"a7f3c9e{i}0b12\""),
        );
    }
    let root = tempfile::tempdir().unwrap();
    let mut job = nzb_core::nzb_parser::parse_nzb("movie", xml.as_bytes()).unwrap();
    job.files.reverse();
    job.work_dir = root.path().to_path_buf();
    job.output_dir = root.path().join("complete");

    let (tx, mut rx) = mpsc::channel(10_000);
    pool.submit_job(&job, tx);
    let (map, fold) = tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            if let ProgressUpdate::JobFinished {
                slice_map,
                repair_fold,
                ..
            } = rx.recv().await.unwrap()
            {
                return (slice_map.expect("no slice map"), repair_fold);
            }
        }
    })
    .await
    .expect("timed out before JobFinished");
    let volumes = release
        .volumes
        .iter()
        .filter(|volume| {
            std::fs::read(root.path().join(&volume.file.filename))
                .is_ok_and(|bytes| bytes.iter().any(|byte| *byte != 0))
        })
        .count();
    Download {
        release,
        map,
        fold,
        volumes,
        dir: root,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intact_files_sharing_their_start_show_no_damage() {
    let Download { map, volumes, .. } = download(Post {
        defer: true,
        ..Post::default()
    })
    .await;
    assert_eq!((map.damaged, map.unknown), (0, 0), "{map:?}");
    assert_eq!(volumes, 0, "recovery volumes were fetched for no damage");
}

/// Files damaged where they differ take the PAR2 files the others leave over,
/// so the map shows one damaged slice each and not whole files unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_files_sharing_their_start_show_only_their_damage() {
    let Download { map, .. } = download(Post {
        bad_tails: &[1, 4],
        defer: true,
        ..Post::default()
    })
    .await;
    assert_eq!((map.damaged, map.unknown), (2, 0), "{map:?}");
}

/// Download and post-process, and check that every file was restored. The
/// order in which files finish varies, so this takes several tries.
async fn assert_repaired(post: Post) {
    for attempt in 0..6 {
        let done = download(post).await;
        let config = PostProcConfig {
            verify_required: true,
            skip_extract: true,
            cleanup_after_extract: false,
            slice_map: Some(done.map),
            repair_fold: done.fold,
            content_check: ContentCheckConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let result = run_pipeline(done.dir.path(), &config).await;
        assert!(result.success, "try {attempt}: {:?}", result.stages);
        for file in &done.release.data_files {
            assert!(
                std::fs::read(done.dir.path().join(&file.filename))
                    .is_ok_and(|bytes| bytes == file.payload),
                "try {attempt}: {} is corrupt after a repair reported as good: {:?}",
                file.filename,
                result.stages
            );
        }
    }
}

/// Nothing tells the two damaged files apart, so the download and
/// post-processing may give them different names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_damaged_where_they_differ_are_repaired() {
    assert_repaired(Post {
        bad_tails: &[1, 2],
        bad_middle: Some(1),
        ..Post::default()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_copy_of_identical_files_is_repaired() {
    assert_repaired(Post {
        bad_middle: Some(1),
        identical: true,
        ..Post::default()
    })
    .await;
}

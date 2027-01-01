//! rustnzb#460: obfuscated volumes full of padding share their first 16 KiB,
//! so the hash PAR2 keeps of it fits several files. The slice map must not
//! report an intact download as damaged by mixing them up.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use mock_nntp_server::SAMPLE_GROUP;
use mock_nntp_server::damage::{DAMAGE_SLICE_SIZE, DamageRelease, seeded_bytes};
use nzb_core::models::SliceMapSummary;
use nzb_dispatch::bandwidth::{BandwidthConfig, BandwidthLimiter};
use nzb_dispatch::{DispatchEngine, DispatchHandle, ProgressUpdate};
use nzb_nntp::testutil::{MockConfig, MockNntpServer, test_config};
use parking_lot::Mutex;
use tokio::sync::mpsc;

const SLICE: usize = DAMAGE_SLICE_SIZE as usize;
const FILES: u64 = 6;

/// Files that differ only in their last, short slice. `corrupt` ones are
/// posted with that slice zeroed.
fn release(corrupt: &[usize]) -> (DamageRelease, DamageRelease) {
    let files = |corrupt: &[usize]| -> Vec<(String, Vec<u8>)> {
        (0..FILES)
            .map(|n| {
                let mut bytes = seeded_bytes(99, SLICE);
                bytes.resize(SLICE * 6, 0xff);
                let tail = if corrupt.contains(&(n as usize)) {
                    vec![0; 20]
                } else {
                    seeded_bytes(n, 20)
                };
                bytes.extend(tail);
                (format!("movie.part{n}.bin"), bytes)
            })
            .collect()
    };
    (
        DamageRelease::from_files("movie", files(&[]), &[1, 2, 4, 8]),
        DamageRelease::from_files("movie", files(corrupt), &[1, 2, 4, 8]),
    )
}

/// Download the release under obfuscated names, its files listed in reverse,
/// and return the slice map and how many recovery volumes were fetched.
async fn download(corrupt: &[usize]) -> (SliceMapSummary, usize) {
    let (release, posted) = release(corrupt);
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
    pool.set_defer_par2_volumes(true);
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
    let map = tokio::time::timeout(Duration::from_mins(1), async {
        loop {
            if let ProgressUpdate::JobFinished { slice_map, .. } = rx.recv().await.unwrap() {
                return slice_map.expect("no slice map");
            }
        }
    })
    .await
    .expect("timed out before JobFinished");
    let fetched = release
        .volumes
        .iter()
        .filter(|volume| {
            std::fs::read(root.path().join(&volume.file.filename))
                .is_ok_and(|bytes| bytes.iter().any(|byte| *byte != 0))
        })
        .count();
    (map, fetched)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn intact_files_sharing_their_start_show_no_damage() {
    let (map, fetched) = download(&[]).await;
    assert_eq!((map.damaged, map.unknown), (0, 0), "{map:?}");
    assert_eq!(fetched, 0, "recovery volumes were fetched for no damage");
}

/// Files damaged where they differ take the PAR2 files the others leave over,
/// so the map shows one damaged slice each and not whole files unknown.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn damaged_files_sharing_their_start_show_only_their_damage() {
    let (map, _) = download(&[1, 4]).await;
    assert_eq!((map.damaged, map.unknown), (2, 0), "{map:?}");
}

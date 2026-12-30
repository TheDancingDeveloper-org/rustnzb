//! Articles whose yEnc header names the wrong offset, downloaded through a
//! real `QueueManager`: such a job is never reported as cleanly completed
//! without a PAR2 check, and never completes with a hole in it.
#![cfg(unix)]

mod harness;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harness::nzb_fixture::NzbFixture;
use harness::{HarnessBuilder, ServerProfile, TestEngine, yenc_articles};
use mock_nntp_server::damage::{DamageRelease, seeded_bytes};
use mock_nntp_server::fake_unrar::{self, FakeUnrar};
use nzb_nntp::testutil::MockConfig;
use nzb_web::nzb_core::db::Database;
use nzb_web::nzb_core::models::{HistoryEntry, JobStatus, StageStatus};
use nzb_web::nzb_core::nzb_parser;

const TERMINAL: &[JobStatus] = &[JobStatus::Completed, JobStatus::Failed];

/// A three-volume RAR set with recovery volumes.
fn rar_release(stem: &str, seed: u64) -> (DamageRelease, Vec<(String, Vec<u8>)>) {
    let volumes: Vec<(String, Vec<u8>)> = (1..=3)
        .map(|n| {
            let mut bytes = b"Rar!\x1a\x07\x01\x00".to_vec();
            bytes.extend(seeded_bytes(seed + n, 24_000));
            (format!("{stem}.part{n:02}.rar"), bytes)
        })
        .collect();
    let release = DamageRelease::from_files(stem, volumes.clone(), &[1, 2, 4, 8]);
    (release, volumes)
}

fn refs(volumes: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    volumes
        .iter()
        .map(|(n, b)| (n.as_str(), b.as_slice()))
        .collect()
}

/// The release's articles, with segment 2 of the second volume claiming the
/// start of the file.
fn misplaced_articles(release: &DamageRelease) -> HashMap<String, Vec<u8>> {
    let mid = release.data_message_id(1, 2);
    let segment = release.segment(&mid).unwrap();
    let (raw, _) = yenc_simd::encode_article(
        &segment.body,
        &segment.filename,
        segment.segment_number,
        segment.total_segments,
        0,
        segment.total_file_size,
    );
    let mut articles = release.encoded_articles();
    articles.insert(mid, raw);
    articles
}

async fn engine(servers: Vec<HashMap<String, Vec<u8>>>) -> TestEngine {
    let mut builder = HarnessBuilder::new().article_timeout(2);
    for ((priority, id), articles) in (0u8..).zip(["A", "B"]).zip(servers) {
        let config = MockConfig {
            articles,
            ..MockConfig::default()
        };
        builder = builder.with_server(
            ServerProfile::start(id, config, 2)
                .await
                .with_priority(priority),
        );
    }
    builder.build()
}

async fn finished(engine: &TestEngine, job_id: &str) -> HistoryEntry {
    assert!(
        engine
            .wait_for_status(job_id, Duration::from_secs(90), TERMINAL)
            .await,
        "job never finished"
    );
    // The history row is written just before the job leaves the queue view.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(entry) = engine.queue_manager.history_get(job_id).expect("history") {
            return entry;
        }
        assert!(std::time::Instant::now() < deadline, "no history entry");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn verify_status(entry: &HistoryEntry) -> Option<StageStatus> {
    entry
        .stages
        .iter()
        .find(|stage| stage.name == "Verify")
        .map(|stage| stage.status)
}

fn find(root: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.to_string_lossy().ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found
}

fn assert_extracted(engine: &TestEngine, stem: &str, volumes: &[(String, Vec<u8>)]) {
    let outputs = find(&engine.complete_dir, &format!("{stem}.mkv"));
    assert_eq!(outputs.len(), 1, "one extracted file: {outputs:?}");
    assert!(std::fs::read(&outputs[0]).unwrap() == FakeUnrar::expected_output(&refs(volumes)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healed_overlap_is_still_verified_with_par2() {
    let fake = fake_unrar::install();
    let (release, volumes) = rar_release("overlapheal", 0x0425_1001);
    fake.register("overlapheal", &refs(&volumes), None);
    let engine = engine(vec![
        misplaced_articles(&release),
        release.encoded_articles(),
    ])
    .await;

    let id = engine
        .submit_nzb_xml("overlapheal", release.nzb_xml(&[]))
        .unwrap();
    let entry = finished(&engine, &id).await;

    assert_eq!(entry.status, JobStatus::Completed, "{entry:?}");
    assert_eq!(verify_status(&entry), Some(StageStatus::Success));
    assert_extracted(&engine, "overlapheal", &volumes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlap_on_every_server_is_repaired_with_par2() {
    let fake = fake_unrar::install();
    let (release, volumes) = rar_release("overlaprepair", 0x0425_1002);
    fake.register("overlaprepair", &refs(&volumes), None);
    let bad = misplaced_articles(&release);
    let engine = engine(vec![bad.clone(), bad]).await;

    let id = engine
        .submit_nzb_xml("overlaprepair", release.nzb_xml(&[]))
        .unwrap();
    let entry = finished(&engine, &id).await;

    assert_eq!(entry.status, JobStatus::Completed, "{entry:?}");
    assert!(
        entry
            .stages
            .iter()
            .any(|s| s.name == "Repair" && s.status == StageStatus::Success),
        "{:?}",
        entry.stages
    );
    assert_extracted(&engine, "overlaprepair", &volumes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overlap_on_every_server_without_par2_fails() {
    let fake = fake_unrar::install();
    let (release, volumes) = rar_release("overlapfail", 0x0425_1003);
    fake.register("overlapfail", &refs(&volumes), None);
    let bad = misplaced_articles(&release);
    let engine = engine(vec![bad.clone(), bad]).await;
    let par2: Vec<String> = release
        .all_files()
        .map(|f| f.filename.clone())
        .filter(|name| name.ends_with(".par2"))
        .collect();

    let id = engine
        .submit_nzb_xml("overlapfail", release.nzb_xml(&par2))
        .unwrap();
    let entry = finished(&engine, &id).await;

    assert_eq!(entry.status, JobStatus::Failed, "{entry:?}");
    assert!(find(&engine.complete_dir, ".mkv").is_empty());
}

/// Segment 1 was written before the restart, and server A's copy of segment 2
/// claims segment 1's bytes. Returns the finished job and the delivered file.
async fn run_restart(backup_has_good_copy: bool) -> (HistoryEntry, Option<Vec<u8>>) {
    let fixture = NzbFixture::new("overlap-restart")
        .add_file(
            "restart.bin",
            &[
                ("overlap-restart-1", b"first"),
                ("overlap-restart-2", b"other"),
            ],
        )
        .build();
    let triples: Vec<_> = fixture
        .articles
        .iter()
        .map(|(id, bytes, name)| (*id, *bytes, name.as_str()))
        .collect();
    let good = yenc_articles(&triples);
    let mut bad = good.clone();
    let (raw, _) = yenc_simd::encode_article(b"other", "restart.bin", 2, 2, 0, 10);
    bad.insert("overlap-restart-2".into(), raw);
    let mut builder = HarnessBuilder::new().max_active_downloads(1);
    let backup = backup_has_good_copy.then_some(good);
    for ((priority, id), articles) in (0u8..).zip(["A", "B"]).zip([Some(bad), backup]) {
        let Some(articles) = articles else { continue };
        let config = MockConfig {
            articles,
            ..MockConfig::default()
        };
        builder = builder.with_server(
            ServerProfile::start(id, config, 1)
                .await
                .with_priority(priority),
        );
    }

    let state = tempfile::tempdir().unwrap();
    let database_path = state.path().join("queue.sqlite");
    let mut job = nzb_parser::parse_nzb("overlap-restart", &fixture.xml).unwrap();
    job.status = JobStatus::Downloading;
    job.work_dir = state.path().join("incomplete").join(&job.id);
    job.output_dir = state.path().join("complete").join(&job.name);
    std::fs::create_dir_all(&job.work_dir).unwrap();
    std::fs::write(job.work_dir.join("restart.bin"), b"first").unwrap();
    let article = |number: u32, downloaded: bool| {
        serde_json::json!({
            "message_id": format!("overlap-restart-{number}"),
            "segment_number": number,
            "bytes": 5,
            "downloaded": downloaded,
            "data_begin": downloaded.then_some(0),
            "data_size": downloaded.then_some(5),
            "crc32": null,
            "tried_servers": [],
            "tries": 0
        })
    };
    let checkpoint = serde_json::json!({
        "files": {"restart.bin": [1]},
        "downloaded_bytes": 5,
        "articles_downloaded": 1,
        "articles_failed": 0,
        "files_completed": 0,
        "articles": {"restart.bin": [article(1, true), article(2, false)]}
    });
    let db = Database::open(&database_path).unwrap();
    db.queue_insert(&job).unwrap();
    db.queue_store_nzb_data(&job.id, &fixture.xml).unwrap();
    db.queue_store_job_data(&job.id, &serde_json::to_vec(&checkpoint).unwrap())
        .unwrap();
    drop(db);

    let engine = builder
        .with_database_path(database_path)
        .with_state_dir(state.path().to_path_buf())
        .build();
    engine.queue_manager.restore_from_db().unwrap();
    let entry = finished(&engine, &job.id).await;

    let delivered = find(&engine.complete_dir, "restart.bin")
        .first()
        .map(|path| std::fs::read(path).unwrap());
    (entry, delivered)
}

#[tokio::test]
async fn checkpointed_segment_is_not_overwritten_after_a_restart() {
    let (entry, delivered) = run_restart(true).await;
    assert_eq!(entry.status, JobStatus::Completed, "{entry:?}");
    assert_eq!(delivered.as_deref(), Some(b"firstother".as_slice()));

    let (entry, _) = run_restart(false).await;
    assert_eq!(entry.status, JobStatus::Failed, "{entry:?}");
}

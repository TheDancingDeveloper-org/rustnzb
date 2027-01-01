//! rustnzb#424: article failures from before a restart still count when the
//! job finishes, and only those that are really still failures.
//!
//! Each test stores the queue row and checkpoint an interrupted run leaves
//! behind, then restores them into a new `QueueManager`.

mod harness;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use harness::nzb_fixture::{BuiltFixture, NzbFixture};
use harness::{HarnessBuilder, ServerProfile, TestEngine, yenc_articles};
use mock_nntp_server::SAMPLE_GROUP;
use mock_nntp_server::damage::DamageRelease;
use nzb_nntp::testutil::MockConfig;
use nzb_web::nzb_core::db::Database;
use nzb_web::nzb_core::models::{HistoryEntry, JobFailureCode, JobStatus, StageStatus};
use nzb_web::nzb_core::nzb_parser;
use tempfile::TempDir;

/// What the interrupted run recorded for one article.
#[derive(Clone, Copy)]
enum Before {
    Pending,
    Downloaded,
    /// Failed, with this server recorded as the last one tried.
    Failed(&'static str),
}

/// A state directory holding one job as an interrupted run left it.
struct Interrupted {
    state: TempDir,
    job_id: String,
}

impl Interrupted {
    /// `before` maps message ids to outcomes; the rest are pending. `on_disk`
    /// files are written to the job's work directory.
    fn new(
        name: &str,
        xml: &[u8],
        status: JobStatus,
        before: &[(&str, Before)],
        on_disk: &[(&str, &[u8])],
    ) -> Self {
        let before: HashMap<&str, Before> = before.iter().copied().collect();
        let state = tempfile::tempdir().expect("restart state");
        let mut job = nzb_parser::parse_nzb(name, xml).expect("parse NZB");
        job.status = status;
        job.work_dir = state.path().join("incomplete").join(&job.id);
        job.output_dir = state.path().join("complete").join(&job.name);
        std::fs::create_dir_all(&job.work_dir).expect("create work dir");
        for (filename, bytes) in on_disk {
            std::fs::write(job.work_dir.join(filename), bytes).expect("write work file");
        }

        let mut articles = serde_json::Map::new();
        for file in &job.files {
            let mut outcomes = Vec::new();
            for article in &file.articles {
                let outcome = before
                    .get(article.message_id.as_str())
                    .copied()
                    .unwrap_or(Before::Pending);
                let (downloaded, tried) = match outcome {
                    Before::Pending => (false, Vec::new()),
                    Before::Downloaded => {
                        job.articles_downloaded += 1;
                        job.downloaded_bytes += article.bytes;
                        (true, Vec::new())
                    }
                    Before::Failed(server) => {
                        job.articles_failed += 1;
                        (false, vec![server])
                    }
                };
                outcomes.push(serde_json::json!({
                    "message_id": article.message_id,
                    "segment_number": article.segment_number,
                    "bytes": article.bytes,
                    "downloaded": downloaded,
                    "data_begin": null,
                    "data_size": downloaded.then_some(article.bytes),
                    "crc32": null,
                    "tried_servers": tried,
                    "tries": tried.len()
                }));
            }
            articles.insert(file.filename.clone(), outcomes.into());
        }
        let checkpoint = serde_json::json!({
            "files": {},
            "downloaded_bytes": job.downloaded_bytes,
            "articles_downloaded": job.articles_downloaded,
            "articles_failed": job.articles_failed,
            "files_completed": 0,
            "articles": articles
        });

        let db = Database::open(&state.path().join("queue.sqlite")).expect("open database");
        db.queue_insert(&job).expect("insert job");
        db.queue_store_nzb_data(&job.id, xml).expect("store NZB");
        db.queue_store_job_data(&job.id, &serde_json::to_vec(&checkpoint).unwrap())
            .expect("store checkpoint");
        Self {
            job_id: job.id,
            state,
        }
    }

    /// Restart into a new engine and wait for the job's history row.
    async fn resume(&self, servers: Vec<ServerProfile>) -> (TestEngine, HistoryEntry) {
        let mut builder = HarnessBuilder::new()
            .article_timeout(5)
            .with_database_path(self.state.path().join("queue.sqlite"))
            .with_state_dir(PathBuf::from(self.state.path()));
        for server in servers {
            builder = builder.with_server(server);
        }
        let engine = builder.build();
        engine.queue_manager.restore_from_db().expect("restore");

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let entry = engine
                .queue_manager
                .history_get(&self.job_id)
                .expect("history query");
            if let Some(entry) = entry {
                return (engine, entry);
            }
            assert!(Instant::now() < deadline, "resumed job never finished");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The job's failure count. A finished job stays listed for some seconds.
    fn articles_failed(&self, engine: &TestEngine) -> usize {
        engine
            .job(&self.job_id)
            .expect("finished job is still listed")
            .articles_failed
    }
}

/// A server with every article of `fixture` except `missing`.
async fn server(id: &str, fixture: &BuiltFixture<'_>, missing: &[&str]) -> ServerProfile {
    let triples = fixture
        .articles
        .iter()
        .map(|(id, bytes, name)| (*id, *bytes, name.as_str()))
        .collect::<Vec<_>>();
    let config = MockConfig {
        articles: yenc_articles(&triples),
        article_response_overrides: missing.iter().map(|id| (id.to_string(), 430)).collect(),
        ..MockConfig::default()
    };
    ServerProfile::start(id, config, 1).await
}

fn payload_fixture(name: &str) -> BuiltFixture<'static> {
    NzbFixture::new(name)
        .add_file(
            "payload.bin",
            &[
                ("payload-1", b"first"),
                ("payload-2", b"second"),
                ("payload-3", b"third"),
            ],
        )
        .build()
}

async fn release_server(release: &DamageRelease, missing: &str) -> ServerProfile {
    let mut articles = release.encoded_articles();
    articles.remove(missing).expect("article is in the release");
    let count = articles.len() as u64;
    let config = MockConfig {
        articles,
        groups: HashMap::from([(SAMPLE_GROUP.to_string(), (count, 1, count))]),
        ..MockConfig::default()
    };
    ServerProfile::start("srv", config, 2).await
}

fn assert_articles_unavailable(entry: &HistoryEntry) {
    assert_eq!(entry.status, JobStatus::Failed, "{:?}", entry.stages);
    assert_eq!(
        entry.failure_code,
        Some(JobFailureCode::ArticlesUnavailable)
    );
}

#[tokio::test]
async fn content_failure_before_restart_without_par2_fails_the_job() {
    let fixture = payload_fixture("restart-content");
    let interrupted = Interrupted::new(
        "restart-content",
        &fixture.xml,
        JobStatus::Downloading,
        &[("payload-2", Before::Failed("srv"))],
        &[],
    );

    let servers = vec![server("srv", &fixture, &["payload-2"]).await];
    let (engine, entry) = interrupted.resume(servers).await;

    assert_articles_unavailable(&entry);
    assert_eq!(interrupted.articles_failed(&engine), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn content_failure_before_restart_is_repaired_from_par2() {
    let release = DamageRelease::generate_with_volumes("restartrepair", 0x0424_0001, &[1, 2, 4, 8]);
    let lost = release.data_message_id(0, 2);
    let xml = release.nzb_xml(&[]);
    let interrupted = Interrupted::new(
        "restartrepair",
        &xml,
        JobStatus::Downloading,
        &[(lost.as_str(), Before::Failed("srv"))],
        &[],
    );

    let servers = vec![release_server(&release, &lost).await];
    let (engine, entry) = interrupted.resume(servers).await;

    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
    assert_eq!(interrupted.articles_failed(&engine), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn par2_failure_before_restart_leaves_intact_content_completed() {
    let release = DamageRelease::generate_with_volumes("restartpar2", 0x0424_0002, &[1, 2]);
    let lost = release.volumes[1].file.segments[0].message_id.clone();
    let xml = release.nzb_xml(&[]);
    let interrupted = Interrupted::new(
        "restartpar2",
        &xml,
        JobStatus::Downloading,
        &[(lost.as_str(), Before::Failed("srv"))],
        &[],
    );

    let servers = vec![release_server(&release, &lost).await];
    let (_engine, entry) = interrupted.resume(servers).await;

    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
}

/// Only the last server tried is recorded, so with two servers the article is
/// fetched again. Failing again must not add to the restored count.
#[tokio::test]
async fn failure_retried_after_restart_is_counted_once() {
    let fixture = payload_fixture("restart-retried");
    let interrupted = Interrupted::new(
        "restart-retried",
        &fixture.xml,
        JobStatus::Downloading,
        &[("payload-2", Before::Failed("b"))],
        &[],
    );

    let servers = vec![
        server("a", &fixture, &["payload-2"]).await,
        server("b", &fixture, &["payload-2"]).await,
    ];
    let (engine, entry) = interrupted.resume(servers).await;

    assert_articles_unavailable(&entry);
    assert_eq!(interrupted.articles_failed(&engine), 1);
}

#[tokio::test]
async fn failure_recovered_from_a_new_server_is_not_counted() {
    let fixture = payload_fixture("restart-new-server");
    let interrupted = Interrupted::new(
        "restart-new-server",
        &fixture.xml,
        JobStatus::Downloading,
        &[("payload-2", Before::Failed("old"))],
        &[],
    );

    let servers = vec![
        server("old", &fixture, &["payload-2"]).await,
        server("new", &fixture, &[]).await,
    ];
    let (engine, entry) = interrupted.resume(servers).await;

    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
    assert_eq!(interrupted.articles_failed(&engine), 0);
}

/// Resume post-processing of a payload and a PAR2 file, one article of which
/// failed. The PAR2 file never reached the disk.
async fn resume_post_processing(name: &str, failed: &'static str) -> HistoryEntry {
    let fixture = NzbFixture::new(name)
        .add_file(
            "payload.bin",
            &[("post-payload-1", b"first"), ("post-payload-2", b"second")],
        )
        .add_file("payload.par2", &[("post-par2-1", b"index")])
        .build();
    let before = ["post-payload-1", "post-payload-2", "post-par2-1"].map(|id| {
        let outcome = if id == failed {
            Before::Failed("srv")
        } else {
            Before::Downloaded
        };
        (id, outcome)
    });
    let interrupted = Interrupted::new(
        name,
        &fixture.xml,
        JobStatus::PostProcessing,
        &before,
        &[("payload.bin", b"firstsecond")],
    );
    let (_engine, entry) = interrupted.resume(Vec::new()).await;
    entry
}

#[tokio::test]
async fn post_processing_resumed_with_only_par2_failures_completes() {
    let entry = resume_post_processing("restart-post-par2", "post-par2-1").await;
    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
}

#[tokio::test]
async fn post_processing_resumed_with_content_failures_fails() {
    let entry = resume_post_processing("restart-post-content", "post-payload-2").await;
    assert_articles_unavailable(&entry);
}

/// Run a job of a payload, a photo and an NFO that misses one article, both
/// as a fresh download and resumed after that article had already failed.
async fn run_mixed_job(name: &str, missing: &'static str) -> [HistoryEntry; 2] {
    let fixture = NzbFixture::new(name)
        .add_file("payload.bin", &[("mixed-payload", b"payload")])
        .add_file("photo.jpg", &[("mixed-photo", b"photo")])
        .add_file("release.nfo", &[("mixed-nfo", b"info")])
        .build();
    let mut entries = Vec::new();
    for before in [Before::Pending, Before::Failed("srv")] {
        let interrupted = Interrupted::new(
            name,
            &fixture.xml,
            JobStatus::Downloading,
            &[(missing, before)],
            &[],
        );
        let servers = vec![server("srv", &fixture, &[missing]).await];
        let (_engine, entry) = interrupted.resume(servers).await;
        entries.push(entry);
    }
    entries.try_into().expect("two runs")
}

#[tokio::test]
async fn missing_nfo_leaves_the_job_completed_before_and_after_restart() {
    for entry in run_mixed_job("mixed-nfo", "mixed-nfo").await {
        assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
    }
}

#[tokio::test]
async fn missing_photo_fails_the_job_before_and_after_restart() {
    for entry in run_mixed_job("mixed-photo", "mixed-photo").await {
        assert_articles_unavailable(&entry);
    }
}

#[tokio::test]
async fn missing_only_nfo_of_a_job_without_other_content_fails_it() {
    let fixture = NzbFixture::new("nfo-only")
        .add_file("release.nfo", &[("only-1", b"in"), ("only-2", b"fo")])
        .build();
    let interrupted = Interrupted::new("nfo-only", &fixture.xml, JobStatus::Downloading, &[], &[]);
    let servers = vec![server("srv", &fixture, &["only-2"]).await];
    let (_engine, entry) = interrupted.resume(servers).await;
    assert_articles_unavailable(&entry);
}

/// `volumes` are the block counts of the release's recovery volumes.
async fn run_release_missing_nfo(name: &str, volumes: &[u32]) -> HistoryEntry {
    let release = DamageRelease::generate_with_volumes(name, 0x0489_0001, volumes);
    let lost = release.data_message_id(1, 1);
    let interrupted = Interrupted::new(
        name,
        &release.nzb_xml(&[]),
        JobStatus::Downloading,
        &[],
        &[],
    );
    let servers = vec![release_server(&release, &lost).await];
    let (_engine, entry) = interrupted.resume(servers).await;
    entry
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_nfo_is_still_repaired_when_par2_can() {
    let entry = run_release_missing_nfo("nforepair", &[1, 2, 4]).await;
    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
    assert!(
        entry
            .stages
            .iter()
            .any(|stage| stage.name == "Repair" && stage.status == StageStatus::Success),
        "{:?}",
        entry.stages
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_nfo_par2_cannot_repair_leaves_the_job_completed() {
    let entry = run_release_missing_nfo("nfonoblocks", &[]).await;
    assert_eq!(entry.status, JobStatus::Completed, "{:?}", entry.stages);
}

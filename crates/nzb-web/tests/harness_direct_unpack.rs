//! Direct unpack through a real `QueueManager`: jobs that are restarted,
//! edited or removed while `unrar` is extracting their first volumes.
//!
//! Articles in `held` are kept back by the mock server until the test opens
//! the gate, so `unrar` is known to be waiting for a volume at that point.
#![cfg(unix)]

mod harness;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use harness::nzb_fixture::NzbFixture;
use harness::{HarnessBuilder, ServerProfile, TestEngine, yenc_articles};
use mock_nntp_server::damage::seeded_bytes;
use mock_nntp_server::fake_unrar::{self, FakeUnrar};
use nzb_nntp::testutil::MockConfig;
use nzb_web::nzb_core::config::CategoryConfig;
use nzb_web::nzb_core::models::{HistoryEntry, JobStatus, NzbJob};
use nzb_web::nzb_core::nzb_parser;
use tokio::sync::watch;

const TIMEOUT: Duration = Duration::from_secs(60);
const TERMINAL: &[JobStatus] = &[JobStatus::Completed, JobStatus::Failed];

/// A RAR set of two volumes, one article each.
struct RarSet {
    stem: String,
    volumes: Vec<(String, Vec<u8>)>,
    message_ids: Vec<String>,
}

impl RarSet {
    fn new(fake: &FakeUnrar, stem: &str, seed: u64, password: Option<&str>) -> Self {
        let volumes: Vec<(String, Vec<u8>)> = (1..=2)
            .map(|n| {
                let mut bytes = b"Rar!\x1a\x07\x01\x00".to_vec();
                bytes.extend(seeded_bytes(seed + n, 4_000));
                (format!("{stem}.part{n:02}.rar"), bytes)
            })
            .collect();
        let set = Self {
            stem: stem.to_string(),
            message_ids: (1..=2).map(|n| format!("{stem}-{n}@test")).collect(),
            volumes,
        };
        fake.register(stem, &set.refs(), password);
        set
    }

    fn refs(&self) -> Vec<(&str, &[u8])> {
        self.volumes
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect()
    }

    fn assert_unpacked_into(&self, folder: &Path) {
        let payload = folder.join(format!("{}.mkv", self.stem));
        let bytes = std::fs::read(&payload)
            .unwrap_or_else(|e| panic!("{} was not unpacked: {e}", payload.display()));
        assert!(bytes == FakeUnrar::expected_output(&self.refs()));
    }
}

/// One release made of RAR sets, and the server that holds it.
struct Release {
    xml: Vec<u8>,
    config: MockConfig,
    gate: watch::Sender<bool>,
}

impl Release {
    fn new(sets: &[&RarSet], held: &[&str]) -> Self {
        let mut fixture = NzbFixture::new("release");
        for set in sets {
            for ((name, bytes), id) in set.volumes.iter().zip(&set.message_ids) {
                fixture = fixture.add_file(name, &[(id, bytes)]);
            }
        }
        let built = fixture.build();
        let triples: Vec<(&str, &[u8], &str)> = built
            .articles
            .iter()
            .map(|(id, body, name)| (*id, *body, name.as_str()))
            .collect();
        let (gate, closed) = watch::channel(false);
        Self {
            config: MockConfig {
                articles: yenc_articles(&triples),
                article_holds: held
                    .iter()
                    .map(|id| (id.to_string(), closed.clone()))
                    .collect(),
                ..MockConfig::default()
            },
            xml: built.xml,
            gate,
        }
    }

    async fn builder(&self, fake: &'static FakeUnrar) -> HarnessBuilder {
        // Enough connections that a held article never blocks the others.
        let server = ServerProfile::start("direct", self.config.clone(), 8).await;
        HarnessBuilder::new()
            .with_server(server)
            .direct_unpack(fake)
    }

    fn open_gate(&self) {
        self.gate.send(true).expect("server is running");
    }

    /// Submit the release as a production client would: the output folder
    /// follows from the category and the name.
    fn submit(&self, engine: &TestEngine, name: &str, category: &str) -> String {
        let mut job: NzbJob = nzb_parser::parse_nzb(name, &self.xml).expect("parse nzb");
        job.category = category.to_string();
        job.work_dir = engine.incomplete_dir.join(&job.id);
        job.output_dir = output_dir(engine, name, category);
        let id = job.id.clone();
        engine
            .queue_manager
            .add_job(job, Some(self.xml.clone()))
            .expect("add job");
        id
    }
}

fn output_dir(engine: &TestEngine, name: &str, category: &str) -> PathBuf {
    engine
        .queue_manager
        .output_dir_for(category, name)
        .expect("output folder")
}

fn category(name: &str) -> CategoryConfig {
    CategoryConfig {
        name: name.to_string(),
        ..CategoryConfig::default()
    }
}

fn alive(pid: u32) -> bool {
    Command::new("sh")
        .args(["-c", "kill -0 \"$1\" 2>/dev/null", "sh", &pid.to_string()])
        .status()
        .expect("run kill")
        .success()
}

async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait for direct unpack of `stem` to start; returns the process ID.
async fn unrar_started(fake: &FakeUnrar, stem: &str) -> u32 {
    eventually("direct unpack starts", || {
        !fake.direct_unpacks(stem).is_empty()
    })
    .await;
    fake.direct_unpacks(stem)[0]
}

/// Wait for the job to end and return its history entry.
async fn finished(engine: &TestEngine, id: &str) -> HistoryEntry {
    assert!(engine.wait_for_status(id, TIMEOUT, TERMINAL).await);
    let entry = || engine.queue_manager.history_get(id).expect("history");
    eventually("history row", || entry().is_some()).await;
    entry().expect("history row")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_unpack_extracts_every_set_during_the_download() {
    let fake = fake_unrar::install();
    let first = RarSet::new(fake, "plain-a", 100, None);
    let second = RarSet::new(fake, "plain-b", 200, None);
    let release = Release::new(&[&first, &second], &[]);
    let engine = release.builder(fake).await.build();

    let id = release.submit(&engine, "Plain", "Default");
    let entry = finished(&engine, &id).await;

    assert_eq!(entry.status, JobStatus::Completed);
    first.assert_unpacked_into(&entry.output_dir);
    second.assert_unpacked_into(&entry.output_dir);
    assert_eq!(fake.direct_unpacks("plain-a").len(), 1);
    assert_eq!(fake.direct_unpacks("plain-b").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_between_two_sets_unpacks_both() {
    let fake = fake_unrar::install();
    let first = RarSet::new(fake, "restart-a", 300, None);
    let second = RarSet::new(fake, "restart-b", 400, None);
    let held = ["restart-a-2@test", "restart-b-1@test", "restart-b-2@test"];
    let state = tempfile::tempdir().unwrap();
    let database = state.path().join("rustnzb.db");

    let release = Release::new(&[&first, &second], &held);
    let engine = release
        .builder(fake)
        .await
        .with_database_path(database.clone())
        .with_state_dir(state.path().to_path_buf())
        .build();
    let id = release.submit(&engine, "Restart", "Default");
    unrar_started(fake, "restart-a").await;
    engine.queue_manager.shutdown().await;
    drop(engine);

    // The rest of both sets arrives after the restart.
    let release = Release::new(&[&first, &second], &[]);
    let engine = release
        .builder(fake)
        .await
        .with_database_path(database)
        .with_state_dir(state.path().to_path_buf())
        .build();
    engine.queue_manager.restore_from_db().unwrap();
    let entry = finished(&engine, &id).await;

    assert_eq!(
        entry.status,
        JobStatus::Completed,
        "{:?}",
        entry.error_message
    );
    first.assert_unpacked_into(&entry.output_dir);
    second.assert_unpacked_into(&entry.output_dir);
    assert_eq!(entry.output_dir, output_dir(&engine, "Restart", "Default"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_password_change_between_two_sets_unpacks_both() {
    let fake = fake_unrar::install();
    let first = RarSet::new(fake, "password-a", 500, Some("s3cr3t"));
    let second = RarSet::new(fake, "password-b", 600, Some("s3cr3t"));
    let held = [
        "password-a-2@test",
        "password-b-1@test",
        "password-b-2@test",
    ];
    let release = Release::new(&[&first, &second], &held);
    let engine = release.builder(fake).await.build();
    let id = release.submit(&engine, "Password", "Default");
    unrar_started(fake, "password-a").await;

    engine
        .queue_manager
        .set_job_password(&id, Some("s3cr3t".into()))
        .unwrap();
    release.open_gate();
    let entry = finished(&engine, &id).await;

    assert_eq!(
        entry.status,
        JobStatus::Completed,
        "{:?}",
        entry.error_message
    );
    first.assert_unpacked_into(&entry.output_dir);
    second.assert_unpacked_into(&entry.output_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn renaming_during_direct_unpack_delivers_to_the_new_folder() {
    let fake = fake_unrar::install();
    let set = RarSet::new(fake, "rename", 700, None);
    let release = Release::new(&[&set], &["rename-2@test"]);
    let engine = release.builder(fake).await.build();
    let id = release.submit(&engine, "Before", "Default");
    let unrar = unrar_started(fake, "rename").await;

    engine.queue_manager.rename_job(&id, "After").unwrap();
    assert!(!alive(unrar), "unrar still runs after the rename");
    assert!(!output_dir(&engine, "Before", "Default").exists());
    release.open_gate();
    let entry = finished(&engine, &id).await;

    assert_eq!(
        entry.status,
        JobStatus::Completed,
        "{:?}",
        entry.error_message
    );
    assert_eq!(entry.output_dir, output_dir(&engine, "After", "Default"));
    set.assert_unpacked_into(&entry.output_dir);
    assert!(!output_dir(&engine, "Before", "Default").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changing_category_during_direct_unpack_delivers_to_the_new_folder() {
    let fake = fake_unrar::install();
    let set = RarSet::new(fake, "category", 800, None);
    let release = Release::new(&[&set], &["category-2@test"]);
    let engine = release
        .builder(fake)
        .await
        .categories(vec![category("movies"), category("tv")])
        .build();
    let id = release.submit(&engine, "Moved", "movies");
    let unrar = unrar_started(fake, "category").await;

    engine.queue_manager.change_job_category(&id, "tv").unwrap();
    assert!(!alive(unrar), "unrar still runs after the category change");
    release.open_gate();
    let entry = finished(&engine, &id).await;

    assert_eq!(
        entry.status,
        JobStatus::Completed,
        "{:?}",
        entry.error_message
    );
    assert_eq!(entry.output_dir, output_dir(&engine, "Moved", "tv"));
    set.assert_unpacked_into(&entry.output_dir);
    assert!(!output_dir(&engine, "Moved", "movies").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_job_ends_direct_unpack_and_frees_its_folder() {
    let fake = fake_unrar::install();
    let set = RarSet::new(fake, "remove", 900, None);
    let release = Release::new(&[&set], &["remove-2@test"]);
    let engine = release.builder(fake).await.build();
    let id = release.submit(&engine, "Removed", "Default");
    let unrar = unrar_started(fake, "remove").await;
    let folder = output_dir(&engine, "Removed", "Default");
    assert!(folder.is_dir());

    engine.queue_manager.remove_job(&id).unwrap();

    assert!(!alive(unrar), "unrar outlived its job");
    assert!(!folder.exists());
    assert!(!engine.incomplete_dir.join(&id).exists());

    release.open_gate();
    let next = release.submit(&engine, "Removed", "Default");
    let entry = finished(&engine, &next).await;
    assert_eq!(entry.status, JobStatus::Completed);
    assert_eq!(entry.output_dir, folder);
    set.assert_unpacked_into(&folder);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_job_keeps_what_direct_unpack_extracted() {
    let fake = fake_unrar::install();
    let done = RarSet::new(fake, "keep-a", 1000, None);
    let waiting = RarSet::new(fake, "keep-b", 1100, None);
    let release = Release::new(&[&done, &waiting], &["keep-b-2@test"]);
    let engine = release.builder(fake).await.build();
    let id = release.submit(&engine, "Kept", "Default");
    let unrar = unrar_started(fake, "keep-b").await;

    engine.queue_manager.remove_job(&id).unwrap();

    assert!(!alive(unrar), "unrar outlived its job");
    done.assert_unpacked_into(&output_dir(&engine, "Kept", "Default"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_finished_job_keeps_its_output() {
    let fake = fake_unrar::install();
    let set = RarSet::new(fake, "done", 1200, None);
    let release = Release::new(&[&set], &[]);
    let engine = release.builder(fake).await.build();
    let id = release.submit(&engine, "Done", "Default");
    let entry = finished(&engine, &id).await;

    // A finished job stays listed for a few seconds.
    assert!(engine.job(&id).is_some());
    engine.queue_manager.remove_job(&id).unwrap();

    assert!(engine.job(&id).is_none());
    set.assert_unpacked_into(&entry.output_dir);
}

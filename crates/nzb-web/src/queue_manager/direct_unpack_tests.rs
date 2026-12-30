//! The direct-unpack lifecycle and category changes, seen from inside the
//! queue manager. `tests/harness_direct_unpack.rs` covers whole downloads.

use super::global_pause_tests::{file_manager, insert_job, job, manager};
use super::*;

const JOB: &str = "direct";

/// A direct-unpack job over `filenames`, none of them downloaded yet.
fn rar_job(dir: &std::path::Path, filenames: &[&str]) -> (NzbJob, Vec<u8>) {
    let files: String = filenames
        .iter()
        .enumerate()
        .map(|(n, name)| {
            format!(
                "<file poster=\"p@example.com\" date=\"0\" subject='\"{name}\" yEnc (1/1)'>\
                 <groups><group>alt.binaries.test</group></groups>\
                 <segments><segment bytes=\"100\" number=\"1\">{n}@example.com</segment></segments>\
                 </file>"
            )
        })
        .collect();
    let xml = format!("<nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\">{files}</nzb>");
    let mut job = job(JOB, JobStatus::Downloading, dir);
    job.files = nzb_parser::parse_nzb(JOB, xml.as_bytes()).unwrap().files;
    (job, xml.into_bytes())
}

/// Let `manager` direct unpack. The extractor cannot be started, which is all
/// these tests need: they look at whether an unpacker exists.
fn enable(manager: &QueueManager) {
    *manager.direct_unpack_extractor.lock() = Some("/nonexistent/unrar".to_string());
}

/// Mark the job's file `index` assembled and return its id.
fn complete_file(manager: &QueueManager, index: usize) -> String {
    let mut jobs = manager.jobs.lock();
    let file = &mut jobs.get_mut(JOB).unwrap().job.files[index];
    file.assembled = true;
    for article in &mut file.articles {
        article.downloaded = true;
    }
    file.id.clone()
}

fn has_unpacker(manager: &QueueManager) -> bool {
    manager.jobs.lock()[JOB].direct_unpacker.is_some()
}

fn stored_output_dir(manager: &QueueManager) -> Option<std::path::PathBuf> {
    let data = manager.db.lock().queue_load_job_data(JOB).unwrap()?;
    serde_json::from_slice::<JobCheckpoint>(&data)
        .unwrap()
        .output_dir
}

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Runs `during` while the save between the reservation and the unpacker is
/// waiting for the database, then lets the save finish.
async fn feed_with_save_blocked(manager: &Arc<QueueManager>, during: impl FnOnce()) {
    let volume = complete_file(manager, 0);
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let blocker = {
        let manager = Arc::clone(manager);
        std::thread::spawn(move || {
            let _db = manager.db.lock();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
    };
    locked_rx.recv().unwrap();
    let feed = {
        let manager = Arc::clone(manager);
        tokio::spawn(async move { manager.feed_direct_unpack(JOB, &volume).await })
    };
    wait_until("folder reserved", || {
        manager.jobs.lock()[JOB].output_dir_claimed
    })
    .await;
    during();
    release_tx.send(()).unwrap();
    blocker.join().unwrap();
    feed.await.unwrap();
}

#[tokio::test]
async fn the_reserved_folder_is_saved_before_direct_unpack_starts() {
    let (manager, dir) = manager();
    enable(&manager);
    insert_job(&manager, rar_job(dir.path(), &["a.part01.rar"]).0);

    feed_with_save_blocked(&manager, || {
        assert!(!has_unpacker(&manager), "unpacker started before the save");
    })
    .await;

    assert!(has_unpacker(&manager));
    assert_eq!(
        stored_output_dir(&manager),
        Some(dir.path().join("complete").join(JOB))
    );
}

#[tokio::test]
async fn a_restart_after_a_crash_reuses_the_reserved_folder() {
    let dir = tempfile::tempdir().unwrap();
    let output_dir = dir.path().join("complete").join(JOB);
    {
        let manager = file_manager(dir.path());
        enable(&manager);
        let (job, xml) = rar_job(dir.path(), &["a.part01.rar", "a.part02.rar"]);
        insert_job(&manager, job);
        manager.db.lock().queue_store_nzb_data(JOB, &xml).unwrap();
        let volume = complete_file(&manager, 0);
        manager.feed_direct_unpack(JOB, &volume).await;
        assert!(has_unpacker(&manager));
        std::fs::write(output_dir.join("partly.mkv"), b"x").unwrap();
        // No shutdown: nothing else saves the job.
    }

    let restarted = file_manager(dir.path());
    restarted.restore_from_db().unwrap();
    let mut jobs = restarted.jobs.lock();
    let state = jobs.get_mut(JOB).unwrap();
    assert!(state.output_dir_claimed);
    QueueManager::claim_output_dir(state);
    assert_eq!(state.job.output_dir, output_dir);
}

#[tokio::test]
async fn direct_unpack_does_not_start_when_the_save_fails() {
    let dir = tempfile::tempdir().unwrap();
    let manager = file_manager(dir.path());
    enable(&manager);
    insert_job(&manager, rar_job(dir.path(), &["a.part01.rar"]).0);
    rusqlite::Connection::open(dir.path().join("restart.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refused BEFORE UPDATE OF job_data ON queue \
             BEGIN SELECT RAISE(FAIL, 'disk I/O error'); END;",
        )
        .unwrap();

    let volume = complete_file(&manager, 0);
    manager.feed_direct_unpack(JOB, &volume).await;

    assert!(!has_unpacker(&manager));
}

#[tokio::test]
async fn direct_unpack_does_not_start_for_a_job_removed_during_the_save() {
    let (manager, dir) = manager();
    enable(&manager);
    insert_job(&manager, rar_job(dir.path(), &["a.part01.rar"]).0);

    let mut removal = None;
    feed_with_save_blocked(&manager, || {
        let remover = Arc::clone(&manager);
        let runtime = tokio::runtime::Handle::current();
        removal = Some(std::thread::spawn(move || {
            let _runtime = runtime.enter();
            remover.remove_job(JOB)
        }));
        // The job is unlisted first; the rest of the removal needs the
        // database, which is still held.
        while manager.jobs.lock().contains_key(JOB) {
            std::thread::sleep(Duration::from_millis(1));
        }
    })
    .await;
    removal.unwrap().join().unwrap().unwrap();

    assert!(manager.jobs.lock().is_empty());
    assert!(!dir.path().join("complete").join(JOB).exists());
}

#[tokio::test]
async fn direct_unpack_does_not_start_for_a_job_renamed_during_the_save() {
    let (manager, dir) = manager();
    enable(&manager);
    insert_job(&manager, rar_job(dir.path(), &["a.part01.rar"]).0);

    feed_with_save_blocked(&manager, || manager.rename_job(JOB, "Renamed").unwrap()).await;

    assert!(!has_unpacker(&manager));
}

/// After a restart or a stopped unpacker, volumes are already on disk that a
/// new unpacker would never hear about.
#[tokio::test]
async fn direct_unpack_does_not_start_once_another_volume_is_on_disk() {
    let (manager, dir) = manager();
    enable(&manager);
    insert_job(
        &manager,
        rar_job(dir.path(), &["a.part01.rar", "b.part01.rar"]).0,
    );
    complete_file(&manager, 0);

    let volume = complete_file(&manager, 1);
    manager.feed_direct_unpack(JOB, &volume).await;

    assert!(!has_unpacker(&manager));
}

#[test]
fn every_rar_set_must_have_been_unpacked() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path();
    let names: Vec<String> = ["a.part01.rar", "a.part02.rar", "b.rar", "b.r00", "x.nfo"]
        .map(String::from)
        .to_vec();
    let result = |set: &str, success| DirectUnpackResult {
        set_name: set.to_string(),
        success,
        error: None,
        password_required: false,
    };
    let left = |results: &[DirectUnpackResult]| -> Vec<String> {
        sets_not_unpacked(&names, work, results)
            .unwrap()
            .into_iter()
            .collect()
    };

    assert_eq!(left(&[result("a", true)]), ["b"]);
    assert_eq!(left(&[result("a", true), result("b", false)]), ["b"]);
    let both = [result("a", true), result("b", true)];
    assert!(left(&both).is_empty());

    // Sets only the files on disk reveal: a numbered obfuscated volume, one
    // without an extension, and one in a subfolder.
    let rar = b"Rar!\x1a\x07\x01\x00 volume";
    std::fs::write(work.join("a.part01.rar"), rar).unwrap();
    std::fs::write(work.join("notes.txt"), b"text").unwrap();
    assert!(left(&both).is_empty());
    std::fs::write(work.join("cfd4be79.45"), rar).unwrap();
    std::fs::write(work.join("deadbeef"), rar).unwrap();
    std::fs::create_dir(work.join("Subs")).unwrap();
    std::fs::write(work.join("Subs/a.rar"), rar).unwrap();
    assert_eq!(left(&both), ["Subs/a", "cfd4be79", "deadbeef"]);
}

fn category(name: &str, post_processing: u8) -> CategoryConfig {
    CategoryConfig {
        name: name.into(),
        post_processing,
        ..CategoryConfig::default()
    }
}

/// The job `restored` reports after a restart over the same database.
fn after_restart(dir: &std::path::Path) -> NzbJob {
    let manager = file_manager(dir);
    let jobs = manager.db.lock().queue_list().unwrap();
    jobs.into_iter().find(|job| job.id == JOB).unwrap()
}

#[tokio::test]
async fn a_category_change_replaces_the_jobs_own_post_processing() {
    for (pp, delete_archives) in [(0, None), (2, Some(false))] {
        let dir = tempfile::tempdir().unwrap();
        let manager = file_manager(dir.path());
        manager.set_categories(vec![category("raw", 0), category("tv", 3)]);
        let mut queued = job(JOB, JobStatus::Queued, dir.path());
        queued.category = "raw".into();
        queued.pp_override = Some(pp);
        queued.delete_archives = delete_archives;
        insert_job(&manager, queued);

        manager.change_job_category(JOB, "tv").unwrap();

        let output_dir = manager.output_dir_for("tv", JOB).unwrap();
        let live = manager.jobs.lock()[JOB].job.clone();
        for changed in [live, after_restart(dir.path())] {
            assert_eq!(changed.category, "tv");
            assert_eq!(changed.pp_override, None);
            assert_eq!(changed.delete_archives, None);
            assert_eq!(changed.output_dir, output_dir);
            assert_eq!(manager.post_processing_level(&changed), 3);
        }
    }
}

#[tokio::test]
async fn a_category_change_that_cannot_be_stored_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let manager = file_manager(dir.path());
    let mut queued = job(JOB, JobStatus::Queued, dir.path());
    queued.pp_override = Some(0);
    insert_job(&manager, queued.clone());
    rusqlite::Connection::open(dir.path().join("restart.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER refused BEFORE UPDATE OF category ON queue \
             BEGIN SELECT RAISE(FAIL, 'disk I/O error'); END;",
        )
        .unwrap();

    assert!(manager.change_job_category(JOB, "tv").is_err());

    let unchanged = manager.jobs.lock()[JOB].job.clone();
    assert_eq!(unchanged.category, queued.category);
    assert_eq!(unchanged.pp_override, Some(0));
    assert_eq!(unchanged.output_dir, queued.output_dir);
}

/// Post-processing already runs with a level and writes into a folder.
#[tokio::test]
async fn changes_during_post_processing_keep_its_level_and_folder() {
    let (manager, dir) = manager();
    manager.set_categories(vec![category("tv", 3)]);
    let mut running = job(JOB, JobStatus::PostProcessing, dir.path());
    running.pp_override = Some(2);
    running.delete_archives = Some(false);
    let output_dir = running.output_dir.clone();
    insert_job(&manager, running);
    {
        let mut jobs = manager.jobs.lock();
        let state = jobs.get_mut(JOB).unwrap();
        state.frozen_pp_level = Some(2);
        QueueManager::claim_output_dir(state);
    }

    manager.change_job_category(JOB, "tv").unwrap();
    manager.rename_job(JOB, "Renamed").unwrap();

    let jobs = manager.jobs.lock();
    let state = &jobs[JOB];
    assert_eq!(state.job.category, "tv");
    assert_eq!(state.job.name, "Renamed");
    assert_eq!(state.frozen_pp_level, Some(2));
    assert_eq!(state.job.pp_override, Some(2));
    assert_eq!(state.job.delete_archives, Some(false));
    assert_eq!(state.job.output_dir, output_dir);
    assert!(state.output_dir_claimed && output_dir.is_dir());
}

#[tokio::test]
async fn removing_a_job_frees_its_folder_only_when_empty() {
    for payload in [false, true] {
        let (manager, dir) = manager();
        insert_job(&manager, job(JOB, JobStatus::Downloading, dir.path()));
        let output_dir = {
            let mut jobs = manager.jobs.lock();
            let state = jobs.get_mut(JOB).unwrap();
            QueueManager::claim_output_dir(state);
            state.job.output_dir.clone()
        };
        if payload {
            std::fs::write(output_dir.join("movie.mkv"), b"x").unwrap();
        }

        manager.remove_job(JOB).unwrap();

        assert_eq!(output_dir.exists(), payload);
        // The next job of that name gets the plain folder if it is free.
        insert_job(&manager, job(JOB, JobStatus::Downloading, dir.path()));
        let mut jobs = manager.jobs.lock();
        let next = jobs.get_mut(JOB).unwrap();
        QueueManager::claim_output_dir(next);
        assert_eq!(next.job.output_dir == output_dir, !payload);
    }
}

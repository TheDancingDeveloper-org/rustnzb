//! The disk guard, the pre-flight check and the post-processing check, driven
//! by a simulated volume query.

use std::io;

use super::*;
use crate::disk_space::test_probe;

const GIB: u64 = 1024 * 1024 * 1024;

const NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="mock@rustnzb.test" date="1743465600" subject='"a.bin" yEnc (1/1)'>
    <groups><group>alt.binaries.test</group></groups>
    <segments><segment bytes="100" number="1">a1@rustnzb.test</segment></segments>
  </file>
</nzb>"#;

/// A manager with the default 1 GiB threshold.
fn manager() -> (Arc<QueueManager>, tempfile::TempDir) {
    let tempdir = tempfile::tempdir().expect("tempdir");
    let manager = QueueManager::new(
        Vec::new(),
        Database::open_memory().expect("database"),
        tempdir.path().join("incomplete"),
        tempdir.path().join("complete"),
        LogBuffer::default(),
        1,
        Vec::new(),
        crate::nzb_core::config::GeneralConfig::default().min_free_space_bytes,
        0,
        false,
        5,
        false,
        false,
        100.0,
        30,
    );
    assert_eq!(manager.min_free_space(), GIB);
    (manager, tempdir)
}

/// Add a job, which starts at once and runs the pre-flight check.
fn add_job(manager: &Arc<QueueManager>) -> String {
    let mut job = nzb_parser::parse_nzb("sample", NZB.as_bytes()).expect("parse nzb");
    job.work_dir = manager.incomplete_dir().join(&job.id);
    job.output_dir = manager
        .output_dir_for(&job.category, &job.name)
        .expect("output dir");
    let id = job.id.clone();
    manager
        .add_job(job, Some(NZB.as_bytes().to_vec()))
        .expect("add job");
    id
}

fn unknown_space() -> test_probe::ProbeGuard {
    test_probe::install(|_| Err(io::Error::other("simulated query failure")))
}

fn free_space(free: u64) -> test_probe::ProbeGuard {
    test_probe::install(move |_| Ok((free, 100 * GIB)))
}

fn assert_not_held(manager: &Arc<QueueManager>, id: &str) {
    assert!(!manager.is_paused());
    assert!(manager.disk_space_hold_since().is_none());
    let job = manager.get_job(id).expect("job");
    assert_eq!(job.status, JobStatus::Downloading);
    assert_eq!(job.error_message, None);
}

#[tokio::test]
async fn unknown_space_holds_neither_a_new_job_nor_the_queue() {
    let (manager, _tempdir) = manager();
    let _probe = unknown_space();

    let id = add_job(&manager);
    assert_not_held(&manager, &id);
    manager.enforce_disk_guard();
    assert_not_held(&manager, &id);
}

#[tokio::test]
async fn sufficient_space_holds_neither_a_new_job_nor_the_queue() {
    let (manager, _tempdir) = manager();
    let _probe = free_space(GIB);

    let id = add_job(&manager);
    assert_not_held(&manager, &id);
    manager.enforce_disk_guard();
    assert_not_held(&manager, &id);
}

#[tokio::test]
async fn low_space_pauses_a_new_job_before_it_starts() {
    let (manager, _tempdir) = manager();
    let _probe = free_space(GIB - 1);

    let id = add_job(&manager);

    assert_eq!(manager.get_job(&id).unwrap().status, JobStatus::Paused);
    assert_eq!(manager.pause_reason(&id), Some(PauseReason::DiskSpace));
}

#[tokio::test]
async fn low_space_holds_the_queue_until_space_returns() {
    let (manager, _tempdir) = manager();
    let probe = free_space(GIB);
    let id = add_job(&manager);
    drop(probe);

    let probe = free_space(GIB - 1);
    manager.enforce_disk_guard();
    assert_eq!(manager.global_pause_reason(), Some(PauseReason::DiskSpace));
    assert_eq!(manager.pause_reason(&id), Some(PauseReason::DiskSpace));
    drop(probe);

    let _probe = free_space(GIB);
    manager.enforce_disk_guard();
    assert_not_held(&manager, &id);
}

/// A failing query neither starts nor ends a hold: only known room or turning
/// the check off releases one.
#[tokio::test]
async fn unknown_space_keeps_an_existing_queue_hold() {
    for turn_off in [false, true] {
        let (manager, _tempdir) = manager();
        let probe = free_space(GIB);
        let id = add_job(&manager);
        drop(probe);
        let probe = free_space(GIB - 1);
        manager.enforce_disk_guard();
        let held_since = manager.disk_space_hold_since();
        assert!(held_since.is_some());
        drop(probe);

        let probe = unknown_space();
        manager.enforce_disk_guard();
        assert_eq!(manager.disk_space_hold_since(), held_since);
        assert_eq!(manager.global_pause_reason(), Some(PauseReason::DiskSpace));
        assert_eq!(manager.pause_reason(&id), Some(PauseReason::DiskSpace));

        let _probe = if turn_off {
            manager.set_min_free_space(0);
            probe
        } else {
            drop(probe);
            free_space(GIB)
        };
        manager.enforce_disk_guard();
        assert_not_held(&manager, &id);
    }
}

#[tokio::test]
async fn unknown_space_keeps_a_job_paused_by_the_preflight_check() {
    let (manager, _tempdir) = manager();
    let probe = free_space(GIB - 1);
    let id = add_job(&manager);
    drop(probe);

    let probe = unknown_space();
    manager.enforce_disk_guard();
    assert_eq!(manager.pause_reason(&id), Some(PauseReason::DiskSpace));
    drop(probe);

    let _probe = free_space(GIB);
    manager.enforce_disk_guard();
    assert_not_held(&manager, &id);
}

/// Finish a job while the volume query answers as `probe` does, and return
/// the error recorded in its history entry.
async fn finished_job_error(probe: test_probe::ProbeGuard) -> Option<String> {
    let (manager, _tempdir) = manager();
    let id = {
        // Always start the job, whatever the check under test is given.
        manager.set_min_free_space(0);
        let id = add_job(&manager);
        manager.set_min_free_space(GIB);
        id
    };
    manager.on_job_finished(&id, true, 0).await;
    drop(probe);
    let entry = manager.db.lock().history_get(&id).expect("history query");
    entry.expect("history entry").error_message
}

#[tokio::test]
async fn post_processing_fails_as_disk_full_only_on_known_low_space() {
    let disk_full = Some(POSTPROC_DISK_FULL_MESSAGE);
    assert_eq!(
        finished_job_error(free_space(GIB - 1)).await.as_deref(),
        disk_full
    );
    assert_ne!(
        finished_job_error(unknown_space()).await.as_deref(),
        disk_full
    );
    assert_ne!(
        finished_job_error(free_space(GIB)).await.as_deref(),
        disk_full
    );
}

/// The real volume query with the default 1 GiB threshold must not hold a job
/// on a volume with room. This is what stopped every download on Windows.
#[cfg(windows)]
#[tokio::test]
async fn windows_default_threshold_does_not_hold_a_job_when_space_is_sufficient() {
    let (manager, tempdir) = manager();
    let (free, _) = crate::disk_space::disk_space(tempdir.path()).expect("disk space query");
    assert!(free >= GIB, "this test needs 1 GiB free, found {free}");

    let id = add_job(&manager);
    assert_not_held(&manager, &id);
    manager.enforce_disk_guard();
    assert_not_held(&manager, &id);
}

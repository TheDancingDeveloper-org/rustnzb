//! A completed job whose output could not be moved keeps its files in
//! `incomplete/<id>`, possibly as the only copy. No automatic cleanup may
//! remove them, whether the history row still exists or not (GH #448).
//!
//! These tests start from what an older version left behind: a completed row
//! and a non-empty directory without a retention marker.

mod harness;

use std::path::Path;
use std::sync::Arc;

use harness::{HarnessBuilder, ServerProfile, TestEngine};
use nzb_nntp::testutil::MockConfig;
use nzb_web::nzb_core::db::Database;
use nzb_web::nzb_core::models::{HistoryEntry, JobFailureCode, JobStatus};
use nzb_web::queue_manager::QueueManager;

const COMPLETED: &str = "1a2b3c4d-5e6f-4a7b-8c9d-0e1f2a3b4c5d";
const FAILED: &str = "4d5e6f7a-8b9c-4d0e-9f1a-2b3c4d5e6f7a";
const ORPHAN: &str = "0b7c7f0e-3a51-4c4e-9a43-1f6f0c2b8d11";
const MARKER: &str = ".rustnzb-retained-output";

fn history_entry(id: &str, status: JobStatus, complete: &Path) -> HistoryEntry {
    let failed = status == JobStatus::Failed;
    HistoryEntry {
        client_removal: None,
        id: id.to_string(),
        name: id.to_string(),
        category: "Default".to_string(),
        status,
        total_bytes: 1,
        downloaded_bytes: 1,
        added_at: chrono::Utc::now(),
        completed_at: chrono::Utc::now(),
        download_time_secs: None,
        output_dir: complete.join(id),
        stages: Vec::new(),
        error_message: failed.then(|| "failed".to_string()),
        failure_code: failed.then_some(JobFailureCode::DownloadFailed),
        post_processing: None,
        delete_archives: None,
        server_stats: Vec::new(),
        nzb_data: None,
        retry_data: None,
        par2_volumes_fetched: None,
        par2_volumes_available: None,
    }
}

async fn start(state: &Path) -> TestEngine {
    let server = ServerProfile::start("retained", MockConfig::default(), 1).await;
    let engine = HarnessBuilder::new()
        .with_server(server)
        .with_database_path(state.join("rustnzb.db"))
        .with_state_dir(state.to_path_buf())
        .build();
    engine.queue_manager.restore_from_db().unwrap();
    engine
}

async fn assert_pre_upgrade_output_survives(cleanup: fn(&Arc<QueueManager>)) {
    let state = tempfile::tempdir().unwrap();
    let incomplete = state.path().join("incomplete");
    let complete = state.path().join("complete");
    {
        let db = Database::open(&state.path().join("rustnzb.db")).unwrap();
        db.history_insert(&history_entry(COMPLETED, JobStatus::Completed, &complete))
            .unwrap();
        db.history_insert(&history_entry(FAILED, JobStatus::Failed, &complete))
            .unwrap();
    }
    for id in [COMPLETED, FAILED, ORPHAN] {
        std::fs::create_dir_all(incomplete.join(id)).unwrap();
        std::fs::write(incomplete.join(id).join("data.bin"), b"data").unwrap();
    }
    let retained = incomplete.join(COMPLETED);

    let engine = start(state.path()).await;
    assert!(retained.join("data.bin").exists());
    assert!(!incomplete.join(FAILED).exists(), "failed rows own nothing");
    assert!(!incomplete.join(ORPHAN).exists(), "orphans are swept");

    cleanup(&engine.queue_manager);
    assert!(
        engine
            .queue_manager
            .history_get(COMPLETED)
            .unwrap()
            .is_none()
    );
    assert!(
        retained.join("data.bin").exists(),
        "history cleanup removed the only copy"
    );
    drop(engine);

    let _engine = start(state.path()).await;
    assert!(
        retained.join("data.bin").exists(),
        "the startup sweep removed the only copy"
    );
    assert!(retained.join(MARKER).exists());
}

#[tokio::test]
async fn pre_upgrade_output_survives_history_remove_and_restart() {
    assert_pre_upgrade_output_survives(|qm| qm.history_remove(COMPLETED).unwrap()).await;
}

#[tokio::test]
async fn pre_upgrade_output_survives_history_clear_and_restart() {
    assert_pre_upgrade_output_survives(|qm| qm.history_clear().unwrap()).await;
}

#[tokio::test]
async fn pre_upgrade_output_survives_trash_expiry_and_restart() {
    assert_pre_upgrade_output_survives(|qm| {
        let now = chrono::Utc::now();
        qm.history_trash(&[COMPLETED.to_string()], now).unwrap();
        let later = now + chrono::Duration::hours(1);
        assert_eq!(qm.history_purge_expired(later).unwrap(), 1);
    })
    .await;
}

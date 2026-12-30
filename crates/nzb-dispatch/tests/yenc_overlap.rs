//! An article whose yEnc header names the wrong offset must not overwrite
//! another segment, and must be fetched from a server with a good copy. These
//! tests run a live dispatcher against mock servers, serially and pipelined,
//! and check the bytes on disk and the events that report them.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nzb_core::models::{JobStatus, NzbFile, NzbJob, Priority};
use nzb_dispatch::bandwidth::{BandwidthConfig, BandwidthLimiter};
use nzb_dispatch::{DispatchEngine, DispatchHandle, ProgressUpdate};
use nzb_nntp::Article;
use nzb_nntp::testutil::{MockConfig, MockNntpServer, test_config};
use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::time::Instant;

const EVENT_TIMEOUT: Duration = Duration::from_secs(30);
const BODIES: [&[u8]; 3] = [b"AAAA", b"BBBB", b"CC"];
const WHOLE: &[u8] = b"AAAABBBBCC";
/// Serial fetches and a pipelined connection.
const PIPELINING: [u8; 2] = [1, 8];

fn message_id(number: u32) -> String {
    format!("seg{number}@test")
}

/// The three articles, with segment `number` claiming offset `begin` when
/// `misplaced` is `Some((number, begin))`.
fn articles(misplaced: Option<(u32, u64)>) -> HashMap<String, Vec<u8>> {
    let mut out = HashMap::new();
    let mut offset = 0;
    for (number, body) in (1u32..).zip(BODIES) {
        let begin = match misplaced {
            Some((n, begin)) if n == number => begin,
            _ => offset,
        };
        let size = WHOLE.len() as u64;
        let (raw, _) = yenc_simd::encode_article(body, "out.bin", number, 3, begin, size);
        out.insert(message_id(number), raw);
        offset += body.len() as u64;
    }
    out
}

/// The job, listing (and so fetching) its segments in `order`.
fn job(root: &Path, order: [u32; 3]) -> NzbJob {
    let articles = order
        .into_iter()
        .map(|number| Article {
            message_id: message_id(number),
            segment_number: number,
            bytes: BODIES[number as usize - 1].len() as u64,
            downloaded: false,
            data_begin: None,
            data_size: None,
            crc32: None,
            tried_servers: Vec::new(),
            tries: 0,
        })
        .collect();
    NzbJob {
        slice_map: None,
        held_par2_bytes: 0,
        id: "job".into(),
        name: "job".into(),
        category: "Default".into(),
        status: JobStatus::Downloading,
        priority: Priority::Normal,
        total_bytes: WHOLE.len() as u64,
        downloaded_bytes: 0,
        file_count: 1,
        files_completed: 0,
        article_count: 3,
        articles_downloaded: 0,
        articles_failed: 0,
        added_at: chrono::Utc::now(),
        completed_at: None,
        work_dir: root.to_path_buf(),
        output_dir: root.join("complete"),
        password: None,
        error_message: None,
        speed_bps: 0,
        pp_override: None,
        delete_archives: None,
        server_stats: Vec::new(),
        files: vec![NzbFile {
            id: "f1".into(),
            filename: "out.bin".into(),
            bytes: WHOLE.len() as u64,
            bytes_downloaded: 0,
            is_par2: false,
            par2_setname: None,
            par2_vol: None,
            par2_blocks: None,
            assembled: false,
            groups: vec!["alt.binaries.test".into()],
            articles,
        }],
    }
}

struct Run {
    events: Vec<ProgressUpdate>,
    success: bool,
    articles_failed: usize,
}

impl Run {
    /// `(server, offset, overlap)` of the last completion of `number`.
    fn completion(&self, number: u32) -> Option<(String, u64, bool)> {
        self.events.iter().rev().find_map(|event| match event {
            ProgressUpdate::ArticleComplete {
                segment_number,
                server_id: Some(server),
                write_offset,
                overlap,
                ..
            } if *segment_number == number => Some((server.clone(), *write_offset, *overlap)),
            _ => None,
        })
    }

    fn discarded(&self, number: u32) -> bool {
        self.events.iter().any(|event| {
            matches!(event, ProgressUpdate::ArticleDiscarded { segment_number, .. }
                if *segment_number == number)
        })
    }
}

/// Download `job` from one single-connection server per entry of `servers`,
/// named `A`, `B`, ... in priority order.
async fn run(job: &NzbJob, servers: Vec<HashMap<String, Vec<u8>>>, pipelining: u8) -> Run {
    let mut mocks = Vec::new();
    let mut configs = Vec::new();
    for (priority, articles) in (0u8..).zip(servers) {
        let mock = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let mut config = test_config(mock.port());
        config.id = char::from(b'A' + priority).to_string();
        config.name = config.id.clone();
        config.priority = priority;
        config.connections = 1;
        config.pipelining = pipelining;
        configs.push(config);
        mocks.push(mock);
    }
    let pool = DispatchHandle::new(
        Arc::new(Mutex::new(configs)),
        Arc::new(BandwidthLimiter::new(BandwidthConfig::default())),
        0,
    );
    pool.start();
    let (tx, mut rx) = mpsc::channel(256);
    pool.submit_job(job, tx);
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timed out waiting for the job to finish")
            .expect("progress channel closed before JobFinished");
        if let ProgressUpdate::JobFinished {
            success,
            articles_failed,
            ..
        } = event
        {
            return Run {
                events,
                success,
                articles_failed,
            };
        }
        events.push(event);
    }
}

#[tokio::test]
async fn misplaced_article_is_fetched_from_the_next_server() {
    for pipelining in PIPELINING {
        let root = tempfile::tempdir().unwrap();
        let servers = vec![articles(Some((2, 0))), articles(None)];
        let run = run(&job(root.path(), [1, 2, 3]), servers, pipelining).await;

        assert_eq!(std::fs::read(root.path().join("out.bin")).unwrap(), WHOLE);
        assert!(run.success, "pipelining {pipelining}");
        // Reported with its real place, and flagged so the job is verified.
        assert_eq!(run.completion(2), Some(("B".into(), 4, true)));
        assert_eq!(run.completion(3), Some(("A".into(), 8, false)));
    }
}

#[tokio::test]
async fn misplaced_article_that_arrives_first_gives_way() {
    for pipelining in PIPELINING {
        let root = tempfile::tempdir().unwrap();
        let servers = vec![articles(Some((3, 4))), articles(None)];
        let run = run(&job(root.path(), [3, 1, 2]), servers, pipelining).await;

        assert_eq!(std::fs::read(root.path().join("out.bin")).unwrap(), WHOLE);
        assert!(run.success, "pipelining {pipelining}");
        assert!(run.discarded(3));
        assert_eq!(run.completion(2), Some(("A".into(), 4, true)));
        assert_eq!(run.completion(3), Some(("B".into(), 8, true)));
    }
}

#[tokio::test]
async fn misplaced_on_every_server_fails_the_article_in_either_order() {
    for pipelining in PIPELINING {
        for order in [[1, 2, 3], [2, 1, 3]] {
            let root = tempfile::tempdir().unwrap();
            let servers = vec![articles(Some((2, 0))), articles(Some((2, 0)))];
            let run = run(&job(root.path(), order), servers, pipelining).await;

            assert!(!run.success, "pipelining {pipelining}, order {order:?}");
            assert_eq!(run.articles_failed, 1);
            let bytes = std::fs::read(root.path().join("out.bin")).unwrap();
            assert_eq!(bytes, b"AAAA\0\0\0\0CC", "only segment 2 is missing");
        }
    }
}

#[tokio::test]
async fn segment_written_before_a_restart_is_not_overwritten() {
    for pipelining in PIPELINING {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("out.bin"), b"AAAA").unwrap();
        let mut job = job(root.path(), [1, 2, 3]);
        let first = &mut job.files[0].articles[0];
        first.downloaded = true;
        first.data_begin = Some(0);
        first.data_size = Some(4);

        let servers = vec![articles(Some((2, 0))), articles(None)];
        let run = run(&job, servers, pipelining).await;

        assert_eq!(std::fs::read(root.path().join("out.bin")).unwrap(), WHOLE);
        assert!(run.success);
        assert_eq!(run.completion(1), None, "segment 1 is not fetched again");
        assert_eq!(run.completion(2), Some(("B".into(), 4, true)));
    }
}

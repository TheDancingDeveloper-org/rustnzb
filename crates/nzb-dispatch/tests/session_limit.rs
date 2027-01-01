//! A provider that refuses one login over its session limit ("502 Too many
//! connections") while its other sessions keep serving must not stop the
//! downloads those sessions are carrying (WI-7045).

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use nzb_core::models::{JobStatus, NzbFile, NzbJob, Priority};
use nzb_dispatch::bandwidth::{BandwidthConfig, BandwidthLimiter};
use nzb_dispatch::{DispatchEngine, DispatchHandle, ProgressUpdate};
use nzb_nntp::Article;
use nzb_nntp::testutil::{MockConfig, MockNntpServer, test_config};
use parking_lot::Mutex;
use tokio::io::AsyncWriteExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

const ARTICLES: usize = 60;

fn job(job_id: &str, root: &Path, message_ids: &[String]) -> NzbJob {
    let articles = message_ids
        .iter()
        .enumerate()
        .map(|(i, id)| Article {
            message_id: id.clone(),
            segment_number: i as u32 + 1,
            bytes: 7,
            downloaded: false,
            data_begin: None,
            data_size: None,
            crc32: None,
            tried_servers: Vec::new(),
            tries: 0,
        })
        .collect::<Vec<_>>();
    NzbJob {
        slice_map: None,
        held_par2_bytes: 0,
        id: job_id.into(),
        name: job_id.into(),
        category: "Default".into(),
        status: JobStatus::Downloading,
        priority: Priority::Normal,
        total_bytes: 7 * articles.len() as u64,
        downloaded_bytes: 0,
        file_count: 1,
        files_completed: 0,
        article_count: articles.len(),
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
            bytes: 7 * articles.len() as u64,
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

/// Forward at most `limit` concurrent sessions to `upstream`; refuse the rest
/// the way a provider at its account limit does. Returns the port and the
/// number of refusals.
async fn session_limited(
    upstream: u16,
    limit: usize,
    delivered: watch::Receiver<usize>,
) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let refused = Arc::new(AtomicUsize::new(0));
    let refusals = Arc::clone(&refused);
    tokio::spawn(async move {
        let open = Arc::new(AtomicUsize::new(0));
        while let Ok((mut client, _)) = listener.accept().await {
            if open.load(Ordering::SeqCst) >= limit {
                let refusals = Arc::clone(&refusals);
                // Refuse only once the accepted sessions are serving, the
                // order seen live: a login that succeeds after the refusal
                // would clear the circuit breaker and hide the fault.
                let mut delivered = delivered.clone();
                tokio::spawn(async move {
                    if delivered.wait_for(|n| *n >= 6).await.is_ok() {
                        refusals.fetch_add(1, Ordering::SeqCst);
                        let _ = client.write_all(b"502 Too many connections.\r\n").await;
                    }
                });
                continue;
            }
            open.fetch_add(1, Ordering::SeqCst);
            let open = Arc::clone(&open);
            tokio::spawn(async move {
                if let Ok(mut server) = TcpStream::connect(("127.0.0.1", upstream)).await {
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                }
                open.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (port, refused)
}

/// Run a job on four workers against a provider allowing `limit` sessions.
/// Returns (articles completed within 15 s, refused logins).
async fn run(limit: usize) -> (usize, usize) {
    let ids: Vec<String> = (0..ARTICLES).map(|i| format!("a{i}@test")).collect();
    let mut config = MockConfig {
        response_delay: Some(Duration::from_millis(20)),
        ..MockConfig::default()
    };
    for (i, id) in ids.iter().enumerate() {
        let body = yenc_simd::encode_article(
            b"payload",
            "out.bin",
            i as u32 + 1,
            ARTICLES as u32,
            7 * i as u64,
            7 * ARTICLES as u64,
        )
        .0;
        config.articles.insert(id.clone(), body);
    }
    let mock = MockNntpServer::start(config).await;
    let (delivered_tx, delivered) = watch::channel(0);
    let (port, refused) = session_limited(mock.port(), limit, delivered).await;
    let mut server = test_config(port);
    server.id = "srv".into();
    server.name = "srv".into();
    server.connections = 4;
    let pool = DispatchHandle::new(
        Arc::new(Mutex::new(vec![server])),
        Arc::new(BandwidthLimiter::new(BandwidthConfig::default())),
        0,
    );
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(1024);
    pool.start();
    pool.submit_job(&job("job", dir.path(), &ids), tx);

    let mut done = 0;
    let _ = tokio::time::timeout(Duration::from_secs(15), async {
        while done < ARTICLES {
            match rx.recv().await {
                Some(ProgressUpdate::ArticleComplete { .. }) => {
                    done += 1;
                    delivered_tx.send_replace(done);
                }
                Some(_) => {}
                None => break,
            }
        }
    })
    .await;
    pool.shutdown().await;
    (done, refused.load(Ordering::SeqCst))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn job_completes_when_every_session_is_accepted() {
    assert_eq!(run(4).await, (ARTICLES, 0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_refused_login_does_not_stop_the_sessions_that_work() {
    let (done, refused) = run(3).await;
    assert!(refused > 0, "the provider must refuse a login");
    assert_eq!(
        done, ARTICLES,
        "{refused} refused login(s) stopped the three accepted sessions"
    );
}

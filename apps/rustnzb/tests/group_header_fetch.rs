//! Header fetch (`POST /api/groups/{id}/headers/fetch`) against the in-process
//! mock NNTP server: BUG-105 (duplicate concurrent fetches), BUG-106 (stuck on
//! an expired range) and BUG-107 (server selection and per-server watermark).
//! Also article fetch (`GET /api/articles/{message_id}`) failover across
//! servers (#442).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use axum::Json;
use axum::extract::{Path, State};
use nzb_nntp::testutil::{ArticleResponseSequences, MockConfig, MockNntpServer, test_config};
use nzb_web::auth::{CredentialStore, TokenStore};
use nzb_web::nzb_core::config::{AppConfig, ServerConfig};
use nzb_web::nzb_core::db::Database;
use nzb_web::{AppState, QueueManager};
use rustnzb::group_handlers::{
    IdPath, h_article_get, h_header_clear, h_header_fetch, header_fetch_in_flight,
};
use tempfile::TempDir;

const GROUP: &str = "alt.binaries.test";

fn build_state(servers: Vec<ServerConfig>) -> (Arc<AppState>, TempDir) {
    let config = AppConfig {
        servers: servers.clone(),
        ..AppConfig::default()
    };
    let db = Database::open_memory().expect("open in-memory database");
    let tempdir = TempDir::new().expect("create tempdir");
    let incomplete_dir = tempdir.path().join("incomplete");
    let complete_dir = tempdir.path().join("complete");
    std::fs::create_dir_all(&incomplete_dir).expect("create incomplete dir");
    std::fs::create_dir_all(&complete_dir).expect("create complete dir");

    let log_buffer = nzb_web::LogBuffer::new();
    let queue_manager = QueueManager::new(
        servers,
        db,
        incomplete_dir,
        complete_dir,
        log_buffer.clone(),
        config.general.max_active_downloads,
        config.categories.clone(),
        config.general.min_free_space_bytes,
        config.general.speed_limit_bps,
        false,
        config.general.max_nested_archive_depth,
        config.general.abort_hopeless,
        config.general.early_failure_check,
        config.general.required_completion_pct,
        config.general.article_timeout_secs,
    );
    let state = Arc::new(AppState::new(
        Arc::new(ArcSwap::from_pointee(config)),
        tempdir.path().join("config.toml"),
        queue_manager,
        log_buffer,
        Arc::new(TokenStore::new()),
        Arc::new(CredentialStore::new(tempdir.path().to_path_buf())),
    ));
    (state, tempdir)
}

fn xover_line(article_num: u64) -> String {
    format!(
        "{article_num}\tSubject {article_num}\tposter@example.test\t01 Jan 2026\t<m{article_num}@test>\t\t100\t5"
    )
}

async fn mock_with_group(first: u64, last: u64, extra: MockConfig) -> MockNntpServer {
    MockNntpServer::start(MockConfig {
        groups: HashMap::from([(GROUP.to_string(), (last - first + 1, first, last))]),
        xover_entries: (first..=last).map(xover_line).collect(),
        ..extra
    })
    .await
}

fn seed_group(state: &AppState) -> i64 {
    let qm = &state.queue_manager;
    qm.with_db(|db| db.group_upsert_batch(&[(GROUP.to_string(), 0, 0)]))
        .expect("insert group");
    qm.with_db(|db| db.group_list(false, Some(GROUP), 10, 0))
        .expect("list groups")
        .pop()
        .expect("group exists")
        .id
}

fn header_count(state: &AppState, group_id: i64) -> i64 {
    state
        .queue_manager
        .with_db(|db| db.header_count(group_id, None))
        .expect("count headers")
}

fn last_scanned(state: &AppState, group_id: i64) -> i64 {
    state
        .queue_manager
        .with_db(|db| db.group_get(group_id))
        .expect("get group")
        .expect("group exists")
        .last_scanned
}

/// The fetch runs in the background; poll the database for its effect.
async fn wait_for(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..1200 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    done()
}

async fn fetch(state: &Arc<AppState>, group_id: i64) -> Result<(), u16> {
    h_header_fetch(State(state.clone()), IdPath(group_id))
        .await
        .map(|Json(_)| ())
        .map_err(|e| e.status().as_u16())
}

/// Bind and drop a listener to get a port nothing listens on.
fn unused_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// BUG-106: the watermark points at articles the server has since expired.
/// XOVER of that range answers 423; the fetch must jump to the group's
/// current first article instead of failing forever.
#[tokio::test]
async fn fetch_skips_an_expired_range_instead_of_getting_stuck() {
    let server = mock_with_group(
        50_000_000,
        50_000_002,
        MockConfig {
            xover_423_outside_group: true,
            ..Default::default()
        },
    )
    .await;
    let config = test_config(server.port());
    let (state, _tempdir) = build_state(vec![config.clone()]);
    let group_id = seed_group(&state);
    state
        .queue_manager
        .with_db(|db| db.group_update_watermark(group_id, 100, Some(&config.id)))
        .unwrap();

    fetch(&state, group_id).await.expect("fetch starts");

    assert!(
        wait_for(|| last_scanned(&state, group_id) == 50_000_002).await,
        "watermark must advance past the expired range (stuck at {})",
        last_scanned(&state, group_id)
    );
    assert_eq!(header_count(&state, group_id), 3);
}

/// BUG-107: a disabled server listed first must not be used; the
/// highest-priority enabled server is.
#[tokio::test]
async fn fetch_uses_the_highest_priority_enabled_server() {
    let server = mock_with_group(1, 3, MockConfig::default()).await;
    let unreachable = unused_port();
    let server_config = |id: &str, port: u16, priority: u8, enabled: bool| {
        let mut config = test_config(port);
        config.id = id.into();
        config.priority = priority;
        config.enabled = enabled;
        config
    };
    let disabled = server_config("disabled", unreachable, 0, false);
    let low_priority = server_config("low-priority", unreachable, 5, true);
    let primary = server_config("primary", server.port(), 1, true);
    let (state, _tempdir) = build_state(vec![disabled, low_priority, primary]);
    let group_id = seed_group(&state);

    fetch(&state, group_id).await.expect("fetch starts");

    assert!(
        wait_for(|| header_count(&state, group_id) == 3).await,
        "headers must be fetched from the enabled primary server"
    );
    assert!(
        wait_for(|| {
            state
                .queue_manager
                .with_db(|db| db.group_scan_server(group_id))
                .unwrap()
                .as_deref()
                == Some("primary")
        })
        .await
    );
}

/// BUG-107: a watermark measured on another server says nothing about this
/// server's article numbers and must not suppress the fetch.
#[tokio::test]
async fn watermark_from_another_server_is_not_reused() {
    let server = mock_with_group(1, 3, MockConfig::default()).await;
    let (state, _tempdir) = build_state(vec![test_config(server.port())]);
    let group_id = seed_group(&state);
    state
        .queue_manager
        .with_db(|db| db.group_update_watermark(group_id, 900_000, Some("previous-provider")))
        .unwrap();

    fetch(&state, group_id).await.expect("fetch starts");

    assert!(
        wait_for(|| header_count(&state, group_id) == 3 && last_scanned(&state, group_id) == 3)
            .await,
        "articles 1-3 of the new server must be fetched"
    );
}

/// BUG-105: a second fetch of a group while one is running is refused with
/// 409 instead of inserting every header a second time.
#[tokio::test]
async fn concurrent_fetch_of_the_same_group_is_rejected() {
    let server = mock_with_group(
        1,
        3,
        MockConfig {
            // The first fetch stalls after GROUP, so it stays in flight.
            hang_after_command: Some("GROUP".into()),
            ..Default::default()
        },
    )
    .await;
    let (state, _tempdir) = build_state(vec![test_config(server.port())]);
    let group_id = seed_group(&state);

    fetch(&state, group_id).await.expect("first fetch starts");
    assert_eq!(
        fetch(&state, group_id).await,
        Err(409),
        "second fetch must be rejected while the first is running"
    );
}

/// BUG-105: headers can be deleted per group, which also resets the watermark.
#[tokio::test]
async fn clearing_headers_deletes_them_and_resets_the_watermark() {
    let server = mock_with_group(1, 3, MockConfig::default()).await;
    let (state, _tempdir) = build_state(vec![test_config(server.port())]);
    let group_id = seed_group(&state);
    fetch(&state, group_id).await.expect("fetch starts");
    assert!(
        wait_for(|| header_count(&state, group_id) == 3 && last_scanned(&state, group_id) == 3)
            .await
    );

    // The fetch stores its last batch before it quits the connection and
    // drops its in-flight guard; clear only once the guard is gone, which is
    // exactly what `h_header_clear` checks.
    assert!(wait_for(|| !header_fetch_in_flight(&state, group_id)).await);
    let Json(body) = h_header_clear(State(state.clone()), IdPath(group_id))
        .await
        .expect("clear headers");
    assert_eq!(body["deleted"], 3);
    assert_eq!(header_count(&state, group_id), 0);
    assert_eq!(last_scanned(&state, group_id), 0);
}

// Browse connection permits are process-wide and keyed by server id, so every
// article test uses its own ids.

const ARTICLE: &str = "article@test";

fn article_server(id: &str, port: u16, priority: u8) -> ServerConfig {
    let mut config = test_config(port);
    config.id = id.into();
    config.priority = priority;
    config
}

async fn mock_with_article(body: &str) -> MockNntpServer {
    MockNntpServer::start(MockConfig {
        articles: HashMap::from([(ARTICLE.to_string(), body.as_bytes().to_vec())]),
        ..Default::default()
    })
    .await
}

/// A server that answers 430 for every article.
async fn mock_without_article() -> MockNntpServer {
    MockNntpServer::start(MockConfig::default()).await
}

/// Like [`mock_without_article`], also reporting whether `ARTICLE` was asked.
/// Connection counts cannot tell: the queue manager connects on its own.
async fn tracked_mock_without_article() -> (MockNntpServer, impl Fn() -> bool) {
    let responses = ArticleResponseSequences::default();
    responses.lock().insert(
        ARTICLE.to_string(),
        [(430, "No such article".to_string())].into(),
    );
    let server = MockNntpServer::start(MockConfig {
        article_response_sequences: Some(responses.clone()),
        ..Default::default()
    })
    .await;
    (server, move || responses.lock()[ARTICLE].is_empty())
}

/// The article body, or the HTTP status of the failure.
async fn get_article(servers: Vec<ServerConfig>) -> Result<String, u16> {
    let (state, _tempdir) = build_state(servers);
    h_article_get(State(state), Path(ARTICLE.to_string()))
        .await
        .map(|Json(body)| body["body"].as_str().unwrap_or_default().to_string())
        .map_err(|e| e.status().as_u16())
}

/// #442: the backup is asked when the primary does not have the article.
#[tokio::test]
async fn article_missing_on_primary_is_fetched_from_backup() {
    let (primary, primary_asked) = tracked_mock_without_article().await;
    let backup = mock_with_article("from backup").await;

    let body = get_article(vec![
        article_server("missing-backup", backup.port(), 1),
        article_server("missing-primary", primary.port(), 0),
    ])
    .await
    .expect("backup has the article");

    assert!(body.contains("from backup"), "{body}");
    assert!(primary_asked());
}

#[tokio::test]
async fn article_missing_on_every_server_is_404() {
    let (primary, primary_asked) = tracked_mock_without_article().await;
    let (backup, backup_asked) = tracked_mock_without_article().await;

    let result = get_article(vec![
        article_server("nowhere-primary", primary.port(), 0),
        article_server("nowhere-backup", backup.port(), 1),
    ])
    .await;

    assert_eq!(result, Err(404));
    assert!(primary_asked());
    assert!(backup_asked());
}

#[tokio::test]
async fn article_is_fetched_from_backup_when_primary_is_down() {
    let backup = mock_with_article("from backup").await;

    let body = get_article(vec![
        article_server("down-primary", unused_port(), 0),
        article_server("down-backup", backup.port(), 1),
    ])
    .await
    .expect("backup has the article");

    assert!(body.contains("from backup"), "{body}");
}

/// An unreachable server might have the article, so this is not a 404.
#[tokio::test]
async fn article_missing_on_primary_with_backup_down_is_a_provider_error() {
    let primary = mock_without_article().await;

    let result = get_article(vec![
        article_server("partial-primary", primary.port(), 0),
        article_server("partial-backup", unused_port(), 1),
    ])
    .await;

    assert_eq!(result, Err(502));
}

#[tokio::test]
async fn article_missing_on_backup_with_primary_down_is_a_provider_error() {
    let (backup, backup_asked) = tracked_mock_without_article().await;

    let result = get_article(vec![
        article_server("reversed-primary", unused_port(), 0),
        article_server("reversed-backup", backup.port(), 1),
    ])
    .await;

    assert_eq!(result, Err(502));
    assert!(backup_asked());
}

#[tokio::test]
async fn article_fetch_never_contacts_ineligible_servers() {
    let disabled = mock_with_article("from disabled").await;
    let no_connections = mock_with_article("from no-connections").await;
    let eligible = mock_without_article().await;
    let mut disabled_config = article_server("ineligible-disabled", disabled.port(), 0);
    disabled_config.enabled = false;
    let mut no_connections_config = article_server("ineligible-zero", no_connections.port(), 0);
    no_connections_config.connections = 0;

    let result = get_article(vec![
        disabled_config,
        no_connections_config,
        article_server("ineligible-eligible", eligible.port(), 1),
    ])
    .await;

    assert_eq!(result, Err(404));
    assert_eq!(disabled.accepted_connections(), 0);
    assert_eq!(no_connections.accepted_connections(), 0);
}

#[tokio::test]
async fn article_fetch_keeps_config_order_for_equal_priorities() {
    let first = mock_with_article("from first").await;
    let second = mock_with_article("from second").await;

    let body = get_article(vec![
        article_server("tie-first", first.port(), 1),
        article_server("tie-second", second.port(), 1),
    ])
    .await
    .expect("article fetched");

    assert!(body.contains("from first"), "{body}");
}

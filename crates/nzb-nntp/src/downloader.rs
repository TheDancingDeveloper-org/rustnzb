//! Download orchestrator.
//!
//! Takes a list of articles and coordinates downloading them across multiple
//! NNTP servers with priority-based failover, pipelining, bandwidth limiting,
//! and pause/resume support.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::config::Article;
use crate::config::ServerConfig;

use crate::connection::NntpResponse;
use crate::error::{NntpError, NntpResult};
use crate::pool::{ConnectionPool, PooledConnection};
use crate::server::ServerState;

/// How long an article waits for a free pool connection before it is failed.
const MAX_POOL_WAIT: Duration = Duration::from_mins(5);

/// How often a pending pool or connect operation checks for shutdown.
const SHUTDOWN_POLL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Download result
// ---------------------------------------------------------------------------

/// The outcome of downloading a single article.
#[derive(Debug)]
pub struct ArticleResult {
    /// The article that was fetched.
    pub article: Article,
    /// The server that served this article (if successful).
    pub server_id: Option<String>,
    /// The download result: Ok with raw article data, or an error.
    pub result: Result<Vec<u8>, NntpError>,
}

// ---------------------------------------------------------------------------
// Download request (internal)
// ---------------------------------------------------------------------------

/// An article queued for download, with try-list tracking.
struct DownloadRequest {
    article: Article,
    /// Server IDs that have already been tried for this article.
    tried_servers: Vec<String>,
    /// When the article started waiting for a free pool connection.
    pool_wait_since: Option<Instant>,
}

// ---------------------------------------------------------------------------
// Server pick result (value type, no borrows)
// ---------------------------------------------------------------------------

/// Information about a picked server, extracted under the lock.
struct ServerPick {
    index: usize,
    server_id: String,
    pool: Arc<ConnectionPool>,
}

// ---------------------------------------------------------------------------
// Downloader
// ---------------------------------------------------------------------------

/// Orchestrates downloading articles across multiple servers.
///
/// Articles are assigned to the highest-priority available server. If a server
/// fails, the article is retried on the next-highest-priority server that has
/// not been tried yet.
pub struct Downloader {
    /// Servers sorted by priority (lowest number = highest priority).
    servers: Arc<Mutex<Vec<ServerState>>>,
    /// Whether downloading is paused.
    paused: Arc<AtomicBool>,
    /// Whether the downloader has been shut down.
    shutdown: Arc<AtomicBool>,
    /// Global bandwidth limit in bytes/sec (0 = unlimited).
    bandwidth_limit_bps: u64,
}

impl Downloader {
    /// Create a new downloader with the given server configurations.
    pub fn new(mut server_configs: Vec<ServerConfig>, bandwidth_limit_bps: u64) -> Self {
        // Sort by priority (ascending: 0 is highest priority)
        server_configs.sort_by_key(|c| c.priority);

        let servers: Vec<ServerState> = server_configs
            .into_iter()
            .filter(|c| c.enabled)
            .map(ServerState::new)
            .collect();

        info!(server_count = servers.len(), "Downloader initialized");

        Self {
            servers: Arc::new(Mutex::new(servers)),
            paused: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            bandwidth_limit_bps,
        }
    }

    /// Pause downloading. In-flight requests complete but no new ones start.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
        info!("Downloader paused");
    }

    /// Resume downloading.
    pub fn resume(&self) {
        self.paused.store(false, Ordering::Relaxed);
        info!("Downloader resumed");
    }

    /// Check if the downloader is paused.
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Signal the downloader to shut down.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Relaxed);
        info!("Downloader shutdown requested");
    }

    /// Download a batch of articles, sending results through the provided channel.
    ///
    /// Each article is tried on servers in priority order. Results (success or
    /// failure) are sent via `result_tx` as they complete.
    pub async fn download(
        &self,
        articles: Vec<Article>,
        result_tx: mpsc::Sender<ArticleResult>,
    ) -> NntpResult<()> {
        if articles.is_empty() {
            return Ok(());
        }

        debug!(count = articles.len(), "Starting article downloads");

        let mut pending: Vec<DownloadRequest> = articles
            .into_iter()
            .map(|article| DownloadRequest {
                tried_servers: article.tried_servers.clone(),
                article,
                pool_wait_since: None,
            })
            .collect();

        while !pending.is_empty() {
            if self.shutdown.load(Ordering::Relaxed) {
                return Err(NntpError::Shutdown);
            }

            // Wait while paused
            while self.paused.load(Ordering::Relaxed) {
                if self.shutdown.load(Ordering::Relaxed) {
                    return Err(NntpError::Shutdown);
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }

            let mut request = pending.remove(0);

            // Pick the best server (short lock, no await)
            let pick = self.pick_server(&request.tried_servers);

            let Some(pick) = pick else {
                // All servers exhausted for this article
                let _ = result_tx
                    .send(ArticleResult {
                        article: request.article.clone(),
                        server_id: None,
                        result: Err(NntpError::AllServersExhausted(
                            request.article.message_id.clone(),
                        )),
                    })
                    .await;
                continue;
            };

            // Check a connection out of the server's pool outside any lock
            // (fully async-safe). The pool reuses idle connections and keeps
            // the slot count within `ServerConfig::connections`.
            let wait_since = *request.pool_wait_since.get_or_insert_with(Instant::now);
            let attempt = match self.unless_shutdown(pick.pool.acquire()).await? {
                Ok(pooled) => {
                    request.pool_wait_since = None;
                    self.add_active(pick.index);
                    let fetched = self
                        .fetch_on(&pick.pool, pooled, &request.article.message_id)
                        .await?;
                    if fetched.is_err() {
                        self.remove_active(pick.index);
                    }
                    fetched
                }
                Err(e) => Err(e),
            };

            match attempt {
                Ok((pooled, fetch_result)) => {
                    match fetch_result {
                        Ok(response) => {
                            let data = response.data.unwrap_or_default();
                            let data_len = data.len() as u64;

                            // Record success (short lock)
                            {
                                let mut servers = self.servers.lock();
                                if let Some(server) = servers.get_mut(pick.index) {
                                    server.record_success(data_len);
                                    server.release_connection(pooled);
                                }
                            }

                            let _ = result_tx
                                .send(ArticleResult {
                                    article: request.article,
                                    server_id: Some(pick.server_id),
                                    result: Ok(data),
                                })
                                .await;
                        }
                        Err(NntpError::ArticleNotFound(_)) => {
                            // Not on this server — return conn and try next
                            {
                                let mut servers = self.servers.lock();
                                if let Some(server) = servers.get_mut(pick.index) {
                                    server.record_failure();
                                    server.release_connection(pooled);
                                }
                            }
                            request.tried_servers.push(pick.server_id);
                            pending.push(request);
                        }
                        Err(e) => {
                            let is_fatal = matches!(
                                &e,
                                NntpError::AuthRequired(_)
                                    | NntpError::PermissionDenied(_)
                                    | NntpError::ServiceUnavailable(_)
                                    | NntpError::Connection(_)
                                    | NntpError::Io(_)
                            );
                            {
                                let mut servers = self.servers.lock();
                                if let Some(server) = servers.get_mut(pick.index) {
                                    server.record_failure();
                                    if is_fatal {
                                        server.penalize_for(&e.to_string());
                                        server.discard_connection(pooled);
                                    } else {
                                        server.release_connection(pooled);
                                    }
                                }
                            }
                            request.tried_servers.push(pick.server_id);
                            pending.push(request);
                        }
                    }
                }
                Err(e @ NntpError::NoConnectionsAvailable(_)) => {
                    // Our own slots are busy, which is not the server's fault.
                    if wait_since.elapsed() < MAX_POOL_WAIT {
                        pending.insert(0, request);
                    } else {
                        let _ = result_tx
                            .send(ArticleResult {
                                article: request.article,
                                server_id: None,
                                result: Err(e),
                            })
                            .await;
                    }
                }
                Err(e) => {
                    warn!(server = %pick.server_id, "Failed to connect: {e}");
                    {
                        let mut servers = self.servers.lock();
                        if let Some(server) = servers.get_mut(pick.index) {
                            server.penalize_for(&e.to_string());
                        }
                    }
                    request.tried_servers.push(pick.server_id);
                    pending.push(request);
                }
            }

            // Simple bandwidth limiting: yield to let other tasks run
            if self.bandwidth_limit_bps > 0 {
                tokio::task::yield_now().await;
            }
        }

        Ok(())
    }

    // ------------------------------------------------------------------
    // Internal helpers
    // ------------------------------------------------------------------

    /// Run `fut`, giving up as soon as a shutdown is requested.
    async fn unless_shutdown<F: Future>(&self, fut: F) -> NntpResult<F::Output> {
        tokio::pin!(fut);
        loop {
            if self.shutdown.load(Ordering::Relaxed) {
                return Err(NntpError::Shutdown);
            }
            tokio::select! {
                output = &mut fut => return Ok(output),
                () = tokio::time::sleep(SHUTDOWN_POLL) => {}
            }
        }
    }

    /// Fetch an article on `pooled`. A parked socket that turns out to be dead
    /// is replaced by a new one and the fetch is tried once more, so the
    /// server is only blamed for a failure on a new connection.
    ///
    /// The outer error is a shutdown; the inner one means the replacement
    /// could not connect.
    async fn fetch_on(
        &self,
        pool: &ConnectionPool,
        mut pooled: PooledConnection,
        message_id: &str,
    ) -> NntpResult<NntpResult<(PooledConnection, NntpResult<NntpResponse>)>> {
        let mut result = pooled.conn.fetch_article(message_id).await;
        if pooled.is_reused()
            && let Err(e @ (NntpError::Io(_) | NntpError::Connection(_))) = &result
        {
            debug!(
                server = %pool.config().name,
                error = %e,
                "Idle connection was dead, retrying on a new one"
            );
            pooled = match self.unless_shutdown(pool.replace(pooled)).await? {
                Ok(fresh) => fresh,
                Err(e) => return Ok(Err(e)),
            };
            result = pooled.conn.fetch_article(message_id).await;
        }
        Ok(Ok((pooled, result)))
    }

    fn add_active(&self, index: usize) {
        if let Some(server) = self.servers.lock().get_mut(index) {
            server.connections_active += 1;
        }
    }

    fn remove_active(&self, index: usize) {
        if let Some(server) = self.servers.lock().get_mut(index) {
            server.connections_active = server.connections_active.saturating_sub(1);
        }
    }

    /// Pick the highest-priority available server not yet tried.
    fn pick_server(&self, tried: &[String]) -> Option<ServerPick> {
        let servers = self.servers.lock();
        for (idx, server) in servers.iter().enumerate() {
            if !server.is_available() {
                debug!(
                    server = %server.config.name,
                    active = server.active,
                    penalized = server.penalty_until.is_some(),
                    last_error = server.last_error.as_deref().unwrap_or("(none)"),
                    "Skipping server (not available)"
                );
                continue;
            }
            if tried.contains(&server.config.id) {
                debug!(server = %server.config.name, "Skipping server (already tried)");
                continue;
            }
            debug!(
                server = %server.config.name,
                host = %server.config.host,
                priority = server.config.priority,
                "Picked server for download"
            );
            return Some(ServerPick {
                index: idx,
                server_id: server.config.id.clone(),
                pool: server.shared_pool(),
            });
        }
        warn!(
            tried = ?tried,
            total_servers = servers.len(),
            "No available server found — all tried or penalized"
        );
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{MockConfig, MockNntpServer, test_config};
    use std::collections::HashMap;

    fn make_article(message_id: &str, segment: u32) -> Article {
        Article {
            message_id: message_id.to_string(),
            segment_number: segment,
            bytes: 1000,
            downloaded: false,
            data_begin: None,
            data_size: None,
            crc32: None,
            tried_servers: Vec::new(),
            tries: 0,
        }
    }

    #[tokio::test]
    async fn test_downloader_single_article_success() {
        let mut articles = HashMap::new();
        articles.insert("dl1@test".into(), b"Downloaded content".to_vec());

        let server = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let config = test_config(server.port());

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("dl1@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        let result = rx.recv().await.unwrap();
        assert!(result.result.is_ok());
        assert_eq!(result.article.message_id, "dl1@test");
        assert!(result.server_id.is_some());
        let data = result.result.unwrap();
        let body = String::from_utf8_lossy(&data);
        assert!(body.contains("Downloaded content"));
    }

    #[tokio::test]
    async fn test_downloader_reuses_pooled_connections() {
        let mut articles = HashMap::new();
        for i in 0..5 {
            articles.insert(format!("reuse{i}@test"), b"payload".to_vec());
        }
        let server = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let config = test_config(server.port());
        let max_conns = config.connections as usize;

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);
        let batch = (0..5)
            .map(|i| make_article(&format!("reuse{i}@test"), i + 1))
            .collect();
        downloader.download(batch, tx).await.unwrap();
        for _ in 0..5 {
            assert!(rx.recv().await.unwrap().result.is_ok());
        }

        // Articles are fetched sequentially, so one pooled connection should
        // serve them all, and the pool's slot accounting must be intact.
        let servers = downloader.servers.lock();
        assert_eq!(servers[0].idle_connection_count(), 1);
        assert_eq!(servers[0].pool().available_permits(), max_conns);
    }

    #[tokio::test]
    async fn test_downloader_article_not_found() {
        let server = MockNntpServer::start(MockConfig::default()).await;
        let config = test_config(server.port());

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("missing@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        let result = rx.recv().await.unwrap();
        assert!(result.result.is_err());
        assert!(matches!(
            result.result.unwrap_err(),
            NntpError::AllServersExhausted(_)
        ));
    }

    #[tokio::test]
    async fn test_downloader_multiple_articles() {
        let mut articles = HashMap::new();
        articles.insert("m1@test".into(), b"Article 1".to_vec());
        articles.insert("m2@test".into(), b"Article 2".to_vec());
        articles.insert("m3@test".into(), b"Article 3".to_vec());

        let server = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let config = test_config(server.port());

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![
            make_article("m1@test", 1),
            make_article("m2@test", 2),
            make_article("m3@test", 3),
        ];
        downloader.download(articles, tx).await.unwrap();

        let mut success_count = 0;
        while let Ok(result) = rx.try_recv() {
            if result.result.is_ok() {
                success_count += 1;
            }
        }
        assert_eq!(success_count, 3);
    }

    #[tokio::test]
    async fn test_downloader_failover_to_second_server() {
        // Server 1: no articles
        let server1 = MockNntpServer::start(MockConfig::default()).await;
        let mut config1 = test_config(server1.port());
        config1.id = "server-1".into();
        config1.name = "Server 1".into();
        config1.priority = 0;

        // Server 2: has the article
        let mut articles = HashMap::new();
        articles.insert("failover@test".into(), b"Found on server 2".to_vec());
        let server2 = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let mut config2 = test_config(server2.port());
        config2.id = "server-2".into();
        config2.name = "Server 2".into();
        config2.priority = 1;

        let downloader = Downloader::new(vec![config1, config2], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("failover@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        let result = rx.recv().await.unwrap();
        assert!(result.result.is_ok());
        assert_eq!(result.server_id.as_deref(), Some("server-2"));
    }

    #[tokio::test]
    async fn test_downloader_empty_article_list() {
        let server = MockNntpServer::start(MockConfig::default()).await;
        let config = test_config(server.port());

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);

        downloader.download(vec![], tx).await.unwrap();
        // No results should be sent
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn test_downloader_pause_resume() {
        let downloader = Downloader::new(vec![], 0);

        assert!(!downloader.is_paused());
        downloader.pause();
        assert!(downloader.is_paused());
        downloader.resume();
        assert!(!downloader.is_paused());
    }

    #[tokio::test]
    async fn test_downloader_shutdown_signal() {
        let mut articles = HashMap::new();
        articles.insert("a@test".into(), b"data".to_vec());

        let server = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let config = test_config(server.port());

        let downloader = Downloader::new(vec![config], 0);

        // Shut down before downloading
        downloader.shutdown();

        let (tx, _rx) = mpsc::channel(10);
        let result = downloader
            .download(vec![make_article("a@test", 1)], tx)
            .await;
        assert!(matches!(result, Err(NntpError::Shutdown)));
    }

    #[tokio::test]
    async fn test_downloader_disabled_servers_filtered() {
        let server = MockNntpServer::start(MockConfig::default()).await;
        let mut config = test_config(server.port());
        config.enabled = false;

        let downloader = Downloader::new(vec![config], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("art@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        // No servers available → AllServersExhausted
        let result = rx.recv().await.unwrap();
        assert!(matches!(
            result.result.unwrap_err(),
            NntpError::AllServersExhausted(_)
        ));
    }

    #[tokio::test]
    async fn test_downloader_priority_ordering() {
        // Both servers have the article, but server with priority 0 should be used first
        let mut articles = HashMap::new();
        articles.insert("prio@test".into(), b"priority data".to_vec());

        let server_high = MockNntpServer::start(MockConfig {
            articles: articles.clone(),
            ..MockConfig::default()
        })
        .await;
        let mut config_high = test_config(server_high.port());
        config_high.id = "high-prio".into();
        config_high.name = "High Priority".into();
        config_high.priority = 0;

        let server_low = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let mut config_low = test_config(server_low.port());
        config_low.id = "low-prio".into();
        config_low.name = "Low Priority".into();
        config_low.priority = 1;

        // Pass low priority first — downloader should sort by priority
        let downloader = Downloader::new(vec![config_low, config_high], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("prio@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        let result = rx.recv().await.unwrap();
        assert!(result.result.is_ok());
        assert_eq!(result.server_id.as_deref(), Some("high-prio"));
    }

    #[tokio::test]
    async fn test_downloader_service_unavailable_penalizes() {
        // Server 1: returns 502
        let server1 = MockNntpServer::start(MockConfig {
            service_unavailable: true,
            ..MockConfig::default()
        })
        .await;
        let mut config1 = test_config(server1.port());
        config1.id = "bad-server".into();
        config1.name = "Bad Server".into();
        config1.priority = 0;

        // Server 2: works fine
        let mut articles = HashMap::new();
        articles.insert("pen@test".into(), b"backup data".to_vec());
        let server2 = MockNntpServer::start(MockConfig {
            articles,
            ..MockConfig::default()
        })
        .await;
        let mut config2 = test_config(server2.port());
        config2.id = "good-server".into();
        config2.name = "Good Server".into();
        config2.priority = 1;

        let downloader = Downloader::new(vec![config1, config2], 0);
        let (tx, mut rx) = mpsc::channel(10);

        let articles = vec![make_article("pen@test", 1)];
        downloader.download(articles, tx).await.unwrap();

        let result = rx.recv().await.unwrap();
        assert!(result.result.is_ok());
        // Should have fallen through to the good server
        assert_eq!(result.server_id.as_deref(), Some("good-server"));
    }

    // ------------------------------------------------------------------
    // Busy pool (#421)
    // ------------------------------------------------------------------

    async fn server_with(ids: &[&str], config: MockConfig) -> MockNntpServer {
        let articles = ids
            .iter()
            .map(|id| (id.to_string(), b"payload".to_vec()))
            .collect();
        MockNntpServer::start(MockConfig { articles, ..config }).await
    }

    fn pool_of(downloader: &Downloader) -> Arc<ConnectionPool> {
        downloader.servers.lock()[0].shared_pool()
    }

    fn assert_not_penalised(downloader: &Downloader) {
        let servers = downloader.servers.lock();
        assert!(
            servers[0].penalty_until.is_none(),
            "server penalised: {:?}",
            servers[0].last_error
        );
    }

    fn assert_slots_restored(downloader: &Downloader) {
        let servers = downloader.servers.lock();
        assert_eq!(servers[0].connections_active, 0);
        assert_eq!(
            servers[0].pool().available_permits(),
            servers[0].config.connections as usize
        );
    }

    type Download = (
        tokio::task::JoinHandle<NntpResult<()>>,
        mpsc::Receiver<ArticleResult>,
    );

    fn spawn_download(downloader: &Arc<Downloader>, ids: &[&str]) -> Download {
        let articles = ids.iter().map(|id| make_article(id, 1)).collect();
        let (tx, rx) = mpsc::channel(10);
        let downloader = Arc::clone(downloader);
        let task = tokio::spawn(async move { downloader.download(articles, tx).await });
        (task, rx)
    }

    /// A one-slot downloader whose only slot is held by the caller.
    async fn busy_downloader(
        server: &MockNntpServer,
    ) -> (Arc<Downloader>, crate::pool::PooledConnection) {
        let mut config = test_config(server.port());
        config.connections = 1;
        let downloader = Arc::new(Downloader::new(vec![config], 0));
        let held = pool_of(&downloader).acquire().await.unwrap();
        (downloader, held)
    }

    #[tokio::test]
    async fn test_downloader_busy_pool_is_not_penalised() {
        let server = server_with(&["busy@test"], MockConfig::default()).await;
        let (downloader, held) = busy_downloader(&server).await;

        tokio::time::pause();
        let (task, mut rx) = spawn_download(&downloader, &["busy@test"]);
        // Past the pool's 30s acquire timeout, twice over.
        tokio::time::sleep(Duration::from_secs(65)).await;
        assert!(rx.try_recv().is_err(), "gave up while the pool was busy");
        assert_not_penalised(&downloader);

        tokio::time::resume();
        pool_of(&downloader).release(held);
        task.await.unwrap().unwrap();
        let result = rx.recv().await.unwrap();
        assert!(result.result.is_ok(), "{:?}", result.result);
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_busy_pool_wait_is_bounded() {
        let server = server_with(&["bound@test"], MockConfig::default()).await;
        let (downloader, held) = busy_downloader(&server).await;

        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let (task, mut rx) = spawn_download(&downloader, &["bound@test"]);
        task.await.unwrap().unwrap();
        let waited = started.elapsed();

        assert!(matches!(
            rx.recv().await.unwrap().result,
            Err(NntpError::NoConnectionsAvailable(_))
        ));
        assert!(waited >= Duration::from_mins(5), "{waited:?}");
        assert!(waited < Duration::from_secs(331), "{waited:?}");
        assert_not_penalised(&downloader);
        pool_of(&downloader).release(held);
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_shutdown_ends_busy_pool_wait() {
        let server = server_with(&["stop@test"], MockConfig::default()).await;
        let (downloader, held) = busy_downloader(&server).await;

        tokio::time::pause();
        let (task, _rx) = spawn_download(&downloader, &["stop@test"]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let asked = tokio::time::Instant::now();
        downloader.shutdown();

        assert!(matches!(task.await.unwrap(), Err(NntpError::Shutdown)));
        assert!(asked.elapsed() <= Duration::from_secs(1));
        assert_not_penalised(&downloader);
        pool_of(&downloader).release(held);
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_connect_timeout_is_still_penalised() {
        // Accepts the TCP connection (via the backlog) but never greets.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = test_config(listener.local_addr().unwrap().port());
        config.connect_timeout_secs = 1;
        let downloader = Arc::new(Downloader::new(vec![config], 0));

        let (task, mut rx) = spawn_download(&downloader, &["slow@test"]);
        task.await.unwrap().unwrap();

        assert!(rx.recv().await.unwrap().result.is_err());
        {
            let servers = downloader.servers.lock();
            let until = servers[0].penalty_until.expect("not penalised");
            assert!(until - std::time::Instant::now() > Duration::from_secs(500));
        }
        assert_slots_restored(&downloader);
    }

    // ------------------------------------------------------------------
    // Dropped idle sockets (#422)
    // ------------------------------------------------------------------

    /// Each session answers CAPABILITIES and one article, then hangs up.
    fn one_article_per_session() -> MockConfig {
        MockConfig {
            close_after_n_commands: Some(2),
            ..MockConfig::default()
        }
    }

    async fn assert_all_succeed(rx: &mut mpsc::Receiver<ArticleResult>, count: usize) {
        for _ in 0..count {
            let result = rx.recv().await.unwrap();
            assert!(result.result.is_ok(), "{:?}", result.result);
        }
    }

    #[tokio::test]
    async fn test_downloader_retries_dropped_idle_socket() {
        let ids = ["a@test", "b@test"];
        let server = server_with(&ids, one_article_per_session()).await;
        let downloader = Arc::new(Downloader::new(vec![test_config(server.port())], 0));

        let (task, mut rx) = spawn_download(&downloader, &ids);
        task.await.unwrap().unwrap();

        assert_all_succeed(&mut rx, 2).await;
        assert_eq!(server.accepted_connections(), 2);
        assert_not_penalised(&downloader);
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_retries_once_on_a_fresh_socket() {
        let ids = ["p1@test", "p2@test", "p3@test", "next@test"];
        let server = server_with(&ids, one_article_per_session()).await;
        let mut config = test_config(server.port());
        config.connections = 3;
        let downloader = Arc::new(Downloader::new(vec![config], 0));

        // Park three sockets that the server has already hung up on.
        let pool = pool_of(&downloader);
        let mut held = Vec::new();
        for id in &ids[..3] {
            let mut pooled = pool.acquire().await.unwrap();
            pooled.conn.fetch_article(id).await.unwrap();
            held.push(pooled);
        }
        held.into_iter().for_each(|pooled| pool.release(pooled));
        assert_eq!(pool.idle_count(), 3);

        let (task, mut rx) = spawn_download(&downloader, &ids[3..]);
        task.await.unwrap().unwrap();

        assert_all_succeed(&mut rx, 1).await;
        // One new session: the other parked sockets were not tried.
        assert_eq!(server.accepted_connections(), 4);
        assert_eq!(pool.idle_count(), 3);
        assert_not_penalised(&downloader);
        assert_slots_restored(&downloader);
    }

    /// Park one socket in the pool, then download `id` once.
    async fn download_on_parked_socket(
        server_port: u16,
        id: &str,
    ) -> (Arc<Downloader>, mpsc::Receiver<ArticleResult>) {
        let downloader = Arc::new(Downloader::new(vec![test_config(server_port)], 0));
        let pool = pool_of(&downloader);
        let parked = pool.acquire().await.unwrap();
        pool.release(parked);

        let (task, rx) = spawn_download(&downloader, &[id]);
        task.await.unwrap().unwrap();
        (downloader, rx)
    }

    fn assert_penalised_once(downloader: &Downloader) {
        let servers = downloader.servers.lock();
        assert!(servers[0].penalty_until.is_some());
        assert_eq!(servers[0].articles_failed, 1);
    }

    #[tokio::test]
    async fn test_downloader_penalises_when_fresh_socket_also_fails() {
        // Every session hangs up right after CAPABILITIES.
        let server = server_with(
            &["dead@test"],
            MockConfig {
                close_after_n_commands: Some(1),
                ..MockConfig::default()
            },
        )
        .await;

        let (downloader, mut rx) = download_on_parked_socket(server.port(), "dead@test").await;

        assert!(matches!(
            rx.recv().await.unwrap().result,
            Err(NntpError::AllServersExhausted(_))
        ));
        assert_eq!(server.accepted_connections(), 2);
        assert_penalised_once(&downloader);
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_penalises_when_fresh_connect_fails() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        // The first session is dropped after its handshake; later ones get 502.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let mut first = tokio::io::BufReader::new(first);
            first.write_all(b"200 hello\r\n").await.unwrap();
            first.read_line(&mut String::new()).await.unwrap();
            first.write_all(b"500 unknown\r\n").await.unwrap();
            drop(first);
            while let Ok((mut next, _)) = listener.accept().await {
                let _ = next.write_all(b"502 no\r\n").await;
            }
        });

        let (downloader, mut rx) = download_on_parked_socket(port, "gone@test").await;

        assert!(rx.recv().await.unwrap().result.is_err());
        {
            // The penalty is for the new connection's refusal, not for the
            // dead socket.
            let servers = downloader.servers.lock();
            let reason = servers[0].last_error.as_deref().unwrap_or_default();
            assert!(reason.starts_with("Service unavailable"), "{reason}");
        }
        assert_slots_restored(&downloader);
    }

    #[tokio::test]
    async fn test_downloader_does_not_retry_refusals_on_reused_socket() {
        for code in [403, 480, 481, 502] {
            let server = server_with(
                &[],
                MockConfig {
                    article_response_overrides: HashMap::from([("no@test".into(), code)]),
                    ..MockConfig::default()
                },
            )
            .await;

            let (downloader, mut rx) = download_on_parked_socket(server.port(), "no@test").await;

            assert!(rx.recv().await.unwrap().result.is_err());
            assert_eq!(server.accepted_connections(), 1, "retried after {code}");
            assert_slots_restored(&downloader);
        }
    }
}

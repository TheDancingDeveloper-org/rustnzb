use super::StageTiming;
use anyhow::Result;

pub struct StatusSummary {
    pub speed_bps: u64,
    pub queue_size: usize,
    pub active_downloads: usize,
}

/// rustnzb access tokens expire after 15 minutes and refresh tokens are
/// single-use, so a long benchmark (the SABnzbd comparison alone can run 10+
/// minutes) must keep swapping in a fresh pair or later calls get 401.
const TOKEN_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5 * 60);

struct TokenPair {
    access: String,
    refresh: String,
}

type SharedTokens = std::sync::Arc<std::sync::Mutex<Option<TokenPair>>>;

pub struct RustnzbClient {
    url: String,
    /// Shared with every `clone_client` copy and the renewal task, so a renewed
    /// pair is visible everywhere and only one party ever redeems a refresh token.
    tokens: SharedTokens,
    renew_interval: std::time::Duration,
    http: reqwest::Client,
}

impl RustnzbClient {
    pub fn new(url: &str) -> Self {
        Self {
            url: url.trim_end_matches('/').to_string(),
            tokens: SharedTokens::default(),
            renew_interval: TOKEN_RENEW_INTERVAL,
            http: reqwest::Client::new(),
        }
    }

    #[cfg(test)]
    fn with_renew_interval(mut self, interval: std::time::Duration) -> Self {
        self.renew_interval = interval;
        self
    }

    pub fn get(&self, url: String) -> reqwest::RequestBuilder {
        self.authorize(self.http.get(url))
    }

    pub fn post(&self, url: String) -> reqwest::RequestBuilder {
        self.authorize(self.http.post(url))
    }

    pub fn put(&self, url: String) -> reqwest::RequestBuilder {
        self.authorize(self.http.put(url))
    }

    fn authorize(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.tokens.lock().unwrap().as_ref() {
            Some(pair) => request.bearer_auth(&pair.access),
            None => request,
        }
    }

    /// Create an isolated first-boot account and retain its short-lived token.
    /// Benchmark state is disposable, so no credential or API key is stored in
    /// the repository or passed through the benchmark configuration.
    pub async fn initialize_auth(&mut self) -> Result<()> {
        let suffix = rand::random::<u128>();
        let response: serde_json::Value = self
            .http
            .post(format!("{}/api/auth/setup", self.url))
            .json(&serde_json::json!({
                "username": format!("benchmark-{suffix:x}"),
                "password": format!("benchmark-{suffix:032x}"),
            }))
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let pair = token_pair(&response)
            .ok_or_else(|| anyhow::anyhow!("rustnzb auth setup did not return a token pair"))?;
        *self.tokens.lock().unwrap() = Some(pair);
        self.spawn_token_renewal();
        Ok(())
    }

    /// Redeem the refresh token on a timer. The task holds only a weak
    /// reference to the shared pair, so it ends once the client and all its
    /// clones are dropped. A failed renewal keeps the old pair and is retried.
    fn spawn_token_renewal(&self) {
        let tokens = std::sync::Arc::downgrade(&self.tokens);
        let http = self.http.clone();
        let url = format!("{}/api/auth/refresh", self.url);
        let interval = self.renew_interval;
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                let Some(tokens) = tokens.upgrade() else {
                    return;
                };
                let refresh = match tokens.lock().unwrap().as_ref() {
                    Some(pair) => pair.refresh.clone(),
                    None => continue,
                };
                let renewed = async {
                    let value: serde_json::Value = http
                        .post(&url)
                        .json(&serde_json::json!({ "refresh_token": refresh }))
                        .timeout(std::time::Duration::from_secs(15))
                        .send()
                        .await?
                        .error_for_status()?
                        .json()
                        .await?;
                    token_pair(&value).ok_or_else(|| anyhow::anyhow!("no token pair in response"))
                }
                .await;
                match renewed {
                    Ok(pair) => *tokens.lock().unwrap() = Some(pair),
                    Err(error) => tracing::warn!("rustnzb token renewal failed: {error}"),
                }
            }
        });
    }

    pub async fn add_nzb(&self, data: &[u8], filename: &str) -> Result<()> {
        let part = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(filename.to_string())
            .mime_str("application/x-nzb")?;
        let form = reqwest::multipart::Form::new().part("nzbfile", part);

        let resp = self
            .post(format!("{}/api/queue/add", self.url))
            .multipart(form)
            .timeout(std::time::Duration::from_secs(30))
            .send()
            .await?;
        resp.error_for_status_ref()?;
        let body: serde_json::Value = resp.json().await?;
        tracing::debug!("rustnzb add response: {body}");
        Ok(())
    }

    pub async fn all_finished(&self) -> Result<bool> {
        // Queue empty = download phase done, but check history for post-processing
        let queue: serde_json::Value = self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let jobs = queue["jobs"].as_array().cloned().unwrap_or_default();
        if !jobs.is_empty() {
            // Check if all jobs are "completed" status
            return Ok(jobs.iter().all(|j| {
                j["status"]
                    .as_str()
                    .is_some_and(|s| s == "completed" || s == "failed")
            }));
        }

        // Check history
        let history: serde_json::Value = self
            .get(format!("{}/api/history", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        if entries.is_empty() {
            return Ok(false);
        }
        Ok(entries.iter().all(|e| {
            e["status"]
                .as_str()
                .is_some_and(|s| s == "completed" || s == "failed")
        }))
    }

    /// Return the terminal state of the current run, if the queue has drained.
    /// A failed history entry is terminal but must never be reported as a
    /// successful benchmark result.
    pub async fn terminal_status(&self) -> Result<Option<String>> {
        let queue: serde_json::Value = self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;
        if queue["jobs"]
            .as_array()
            .is_some_and(|jobs| !jobs.is_empty())
        {
            return Ok(None);
        }

        let history: serde_json::Value = self
            .get(format!("{}/api/history", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;
        Ok(history["entries"]
            .as_array()
            .and_then(|entries| entries.first())
            .and_then(|entry| entry["status"].as_str())
            .map(str::to_string))
    }

    pub async fn progress_fraction(&self) -> f64 {
        let queue: serde_json::Value = match self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => serde_json::Value::default(),
        };

        let jobs = queue["jobs"].as_array().cloned().unwrap_or_default();
        if jobs.is_empty() {
            if self.all_finished().await.unwrap_or(false) {
                return 1.0;
            }
            return 0.0;
        }

        let mut total_progress = 0.0;
        let mut count = 0;
        for job in &jobs {
            let total = job["total_bytes"].as_u64().unwrap_or(1) as f64;
            let downloaded = job["downloaded_bytes"].as_u64().unwrap_or(0) as f64;
            total_progress += downloaded / total;
            count += 1;
        }
        if count > 0 {
            total_progress / count as f64
        } else {
            0.0
        }
    }

    pub async fn download_speed(&self) -> f64 {
        let queue: serde_json::Value = match self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => serde_json::Value::default(),
        };

        queue["speed_bps"]
            .as_u64()
            .map(|v| v as f64)
            .or_else(|| queue["speed_bps"].as_f64())
            .unwrap_or(0.0)
    }

    pub async fn get_stage_timing(&self) -> Result<StageTiming> {
        // `detail=true`: the list route omits stages and server stats, which
        // are what this call is for (WI-1294).
        let history: serde_json::Value = self
            .get(format!("{}/api/history?detail=true", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let mut timing = StageTiming::default();

        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        for entry in &entries {
            // rustnzb provides stages with duration_secs
            if let Some(stages) = entry["stages"].as_array() {
                for stage in stages {
                    let name = stage["name"].as_str().unwrap_or("");
                    let duration = stage["duration_secs"].as_f64().unwrap_or(0.0);
                    if name == "Verify"
                        && let Some((source, skipped)) =
                            stage["message"].as_str().and_then(parse_verify_tag)
                    {
                        timing.record_verify(source, skipped);
                    }
                    if name == "Repair"
                        && let Some((path, read, secs)) =
                            stage["message"].as_str().and_then(parse_repair_tag)
                    {
                        timing.record_repair(path, read, secs);
                    }
                    match name {
                        "Verify" | "Repair" => timing.par2_sec += duration,
                        "Extract" => timing.unpack_sec += duration,
                        _ => {}
                    }
                }
            }

            // Download time from added_at -> first stage start or completed_at
            if let (Some(added), Some(completed)) =
                (entry["added_at"].as_str(), entry["completed_at"].as_str())
                && let (Ok(a), Ok(c)) = (
                    chrono::DateTime::parse_from_rfc3339(added),
                    chrono::DateTime::parse_from_rfc3339(completed),
                )
            {
                let total = (c - a).num_milliseconds() as f64 / 1000.0;
                timing.download_sec = total - timing.par2_sec - timing.unpack_sec;
                if timing.download_sec < 0.0 {
                    timing.download_sec = 0.0;
                }
            }
        }

        Ok(timing)
    }

    /// Fetch internal metrics from the history API after job completion.
    pub async fn get_internal_metrics(&self) -> Result<crate::runner::InternalMetrics> {
        // `detail=true` for the per-server and per-stage breakdown (WI-1294).
        let history: serde_json::Value = self
            .get(format!("{}/api/history?detail=true", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let mut metrics = crate::runner::InternalMetrics::default();

        let entries = history["entries"].as_array().cloned().unwrap_or_default();
        for entry in &entries {
            // Server stats
            if let Some(stats) = entry["server_stats"].as_array() {
                for ss in stats {
                    metrics.server_stats.push(crate::runner::ServerStat {
                        server_name: ss["server_name"].as_str().unwrap_or("").to_string(),
                        articles_downloaded: ss["articles_downloaded"].as_u64().unwrap_or(0),
                        articles_failed: ss["articles_failed"].as_u64().unwrap_or(0),
                        bytes_downloaded: ss["bytes_downloaded"].as_u64().unwrap_or(0),
                    });
                }
            }

            // Stage durations
            if let Some(stages) = entry["stages"].as_array() {
                for stage in stages {
                    metrics.stage_durations.push(crate::runner::StageDuration {
                        name: stage["name"].as_str().unwrap_or("").to_string(),
                        status: stage["status"].as_str().unwrap_or("").to_string(),
                        duration_secs: stage["duration_secs"].as_f64().unwrap_or(0.0),
                        message: stage["message"].as_str().map(|s| s.to_string()),
                    });
                }
            }

            // Article totals from job data
            let downloaded = entry["downloaded_bytes"].as_u64().unwrap_or(0);
            let total_bytes = entry["total_bytes"].as_u64().unwrap_or(0);
            metrics.articles_downloaded += downloaded;

            // Calculate download throughput from timestamps
            if let (Some(added), Some(completed)) =
                (entry["added_at"].as_str(), entry["completed_at"].as_str())
                && let (Ok(a), Ok(c)) = (
                    chrono::DateTime::parse_from_rfc3339(added),
                    chrono::DateTime::parse_from_rfc3339(completed),
                )
            {
                // Use stage timing to isolate download phase
                let pp_time: f64 = metrics
                    .stage_durations
                    .iter()
                    .map(|s| s.duration_secs)
                    .sum();
                let total_secs = (c - a).num_milliseconds() as f64 / 1000.0;
                let dl_secs = (total_secs - pp_time).max(0.1);
                metrics.download_throughput_mbps = total_bytes as f64 / dl_secs / (1024.0 * 1024.0);
            }
        }

        Ok(metrics)
    }

    /// Clone client for use in spawned tasks.
    pub fn clone_client(&self) -> Self {
        Self {
            url: self.url.clone(),
            tokens: self.tokens.clone(),
            renew_interval: self.renew_interval,
            http: self.http.clone(),
        }
    }

    /// Get queue size (number of jobs in queue).
    pub async fn queue_size(&self) -> Result<usize> {
        let queue: serde_json::Value = self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        Ok(queue["jobs"].as_array().map(|a| a.len()).unwrap_or(0))
    }

    /// Get status summary from the API.
    pub async fn get_status(&self) -> Result<StatusSummary> {
        let status: serde_json::Value = self
            .get(format!("{}/api/status", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let queue: serde_json::Value = self
            .get(format!("{}/api/queue", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        let jobs = queue["jobs"].as_array().cloned().unwrap_or_default();
        let active = jobs
            .iter()
            .filter(|j| j["status"].as_str() == Some("downloading"))
            .count();

        Ok(StatusSummary {
            speed_bps: status["speed_bps"].as_u64().unwrap_or(0),
            queue_size: jobs.len(),
            active_downloads: active,
        })
    }

    /// Get count of history entries.
    pub async fn history_count(&self) -> Result<u64> {
        let history: serde_json::Value = self
            .get(format!("{}/api/history", self.url))
            .timeout(std::time::Duration::from_secs(10))
            .send()
            .await?
            .json()
            .await?;

        Ok(history["entries"]
            .as_array()
            .map(|a| a.len() as u64)
            .unwrap_or(0))
    }

    /// Clear history only (not queue).
    pub async fn clear_history(&self) -> Result<()> {
        self.http
            .delete(format!("{}/api/history", self.url))
            .send()
            .await?;
        Ok(())
    }

    pub async fn clear_all(&self) {
        // Delete queue
        let queue: serde_json::Value = match self
            .http
            .get(format!("{}/api/queue", self.url))
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or_default(),
            Err(_) => serde_json::Value::default(),
        };

        if let Some(jobs) = queue["jobs"].as_array() {
            for job in jobs {
                if let Some(id) = job["id"].as_str() {
                    let _ = self
                        .http
                        .delete(format!("{}/api/queue/{id}", self.url))
                        .send()
                        .await;
                }
            }
        }

        // Clear history
        let _ = self
            .http
            .delete(format!("{}/api/history", self.url))
            .send()
            .await;
    }
}

fn token_pair(value: &serde_json::Value) -> Option<TokenPair> {
    Some(TokenPair {
        access: value["access_token"].as_str()?.to_string(),
        refresh: value["refresh_token"].as_str()?.to_string(),
    })
}

/// Parse the `[verify: <source>, <n> bytes not re-read, ...]` suffix rustnzb
/// appends to a Verify stage message (WI-147).
pub fn parse_verify_tag(message: &str) -> Option<(&str, u64)> {
    let tag = message.rsplit_once("[verify: ")?.1;
    let (source, rest) = tag.split_once(", ")?;
    let skipped = rest.split_once(" bytes not re-read")?.0.parse().ok()?;
    Some((source, skipped))
}

/// Parse the `[repair: <path>, <n> slices read, <secs>s...]` suffix rustnzb
/// appends to a Repair stage message (WI-148).
pub fn parse_repair_tag(message: &str) -> Option<(&str, u64, f64)> {
    let tag = message.rsplit_once("[repair: ")?.1;
    let (path, rest) = tag.split_once(", ")?;
    let (read, rest) = rest.split_once(" slices read, ")?;
    let secs = rest.split_once('s')?.0.parse().ok()?;
    Some((path, read.parse().ok()?, secs))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Minimal rustnzb auth stub. `setup` issues a1/r1; each refresh must
    /// present the latest refresh token (single use) and gets the next pair.
    /// Returns the base URL and the log of refresh tokens presented.
    async fn auth_stub() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let text = loop {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        buf.extend_from_slice(&chunk[..n]);
                        let text = String::from_utf8_lossy(&buf).to_string();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let want = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .and_then(|v| v.trim().parse::<usize>().ok())
                                })
                                .unwrap_or(0);
                            if body.len() >= want {
                                break text;
                            }
                        }
                        if n == 0 {
                            break text;
                        }
                    };
                    let reply = if text.starts_with("POST /api/auth/setup") {
                        r#"{"access_token":"a1","refresh_token":"r1"}"#.to_string()
                    } else {
                        let body = text.split_once("\r\n\r\n").map_or("", |p| p.1);
                        let v: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
                        let presented = v["refresh_token"].as_str().unwrap_or("").to_string();
                        let mut log = log.lock().unwrap();
                        log.push(presented.clone());
                        let n = log.len() + 1;
                        // Only the latest refresh token is valid.
                        if presented == format!("r{}", n - 1) {
                            format!(r#"{{"access_token":"a{n}","refresh_token":"r{n}"}}"#)
                        } else {
                            "{}".to_string()
                        }
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (url, seen)
    }

    fn bearer(client: &RustnzbClient) -> String {
        let req = client.get("http://localhost/x".into()).build().unwrap();
        req.headers()["authorization"].to_str().unwrap().to_string()
    }

    async fn wait_for_bearer(client: &RustnzbClient, want: &str) -> bool {
        for _ in 0..100 {
            if bearer(client) == want {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        false
    }

    #[tokio::test]
    async fn access_token_is_renewed_and_shared_with_clones() {
        let (url, seen) = auth_stub().await;
        let mut client =
            RustnzbClient::new(&url).with_renew_interval(std::time::Duration::from_millis(100));
        client.initialize_auth().await.unwrap();
        let clone = client.clone_client();
        assert_eq!(bearer(&client), "Bearer a1");
        // Pair 1 is redeemed, then pair 2 (a2/r2) must be redeemed with r2, not r1 again.
        assert!(
            wait_for_bearer(&client, "Bearer a3").await,
            "token not renewed twice"
        );
        assert_ne!(
            bearer(&clone),
            "Bearer a1",
            "clone must see the renewed token"
        );
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            &seen[..2],
            ["r1", "r2"],
            "each refresh token used once, in order"
        );
    }

    #[tokio::test]
    async fn renewal_task_stops_when_client_is_dropped() {
        let (url, seen) = auth_stub().await;
        let mut client =
            RustnzbClient::new(&url).with_renew_interval(std::time::Duration::from_millis(100));
        client.initialize_auth().await.unwrap();
        drop(client);
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(seen.lock().unwrap().is_empty(), "renewal ran after drop");
    }

    #[test]
    fn parses_the_repair_tag() {
        let msg = "Recovery set 1/1: All files repaired from the in-flight fold (3 blocks) [repair: fold, 0 slices read, 0.012s]";
        assert_eq!(parse_repair_tag(msg), Some(("fold", 0, 0.012)));
        let msg = "Recovery set 1/1: All files repaired [repair: disk, 6820 slices read, 4.500s, fold refused: decode matrix is singular]";
        assert_eq!(parse_repair_tag(msg), Some(("disk", 6820, 4.5)));
        assert_eq!(parse_repair_tag("Recovery set 1/1: done"), None);
    }

    #[test]
    fn any_disk_repair_marks_the_run_disk() {
        let mut timing = StageTiming::default();
        timing.record_repair("fold", 0, 0.5);
        timing.record_repair("disk", 10, 1.0);
        timing.record_repair("fold", 2, 0.25);
        assert_eq!(timing.repair_path.as_deref(), Some("disk"));
        assert_eq!(timing.repair_slices_read, 12);
        assert!((timing.repair_sec - 1.75).abs() < 1e-9);
    }

    #[test]
    fn parses_the_verify_tag() {
        let msg = "Recovery set 1/1: all 2 files correct [verify: in-flight, 5368709120 bytes not re-read, 0.004s]";
        assert_eq!(parse_verify_tag(msg), Some(("in-flight", 5_368_709_120)));
        assert_eq!(
            parse_verify_tag("Recovery set 1/1: all 2 files correct"),
            None
        );
    }

    #[test]
    fn least_trusting_source_wins() {
        let mut timing = StageTiming::default();
        timing.record_verify("in-flight", 10);
        timing.record_verify("disk", 0);
        timing.record_verify("partial", 5);
        assert_eq!(timing.verify_source.as_deref(), Some("disk"));
        assert_eq!(timing.verify_bytes_skipped, 15);
    }
}

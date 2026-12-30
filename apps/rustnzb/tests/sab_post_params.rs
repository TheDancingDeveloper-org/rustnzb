//! SABnzbd-compatible API parameters work the same in the query string, in an
//! `application/x-www-form-urlencoded` body and in a `multipart/form-data`
//! body, and body fields override the query string. Checked over real HTTP.

use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use chrono::Utc;
use nzb_web::auth::{CredentialStore, TokenStore};
use nzb_web::nzb_core::config::{AppConfig, CategoryConfig};
use nzb_web::nzb_core::db::Database;
use nzb_web::nzb_core::models::{HistoryEntry, JobFailureCode, JobStatus, NzbJob, Priority};
use nzb_web::{AppState, LogBuffer, QueueManager};
use rustnzb::server::build_router;
use serde_json::{Value, json};

const API_KEY: &str = "post-params-key";

const SAMPLE_NZB: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">
  <file poster="test@example.com" date="1234567890" subject="test.rar (1/1)">
    <groups><group>alt.binaries.test</group></groups>
    <segments>
      <segment number="1" bytes="768000">article1@example.com</segment>
    </segments>
  </file>
</nzb>"#;

/// Where a request carries its parameters.
#[derive(Clone, Copy, Debug)]
enum Via {
    Query,
    Form,
    Multipart,
}

const EVERY_TRANSPORT: [Via; 3] = [Via::Query, Via::Form, Via::Multipart];
const BODY_TRANSPORTS: [Via; 2] = [Via::Form, Via::Multipart];

/// A running router over a real socket, aborted when dropped.
struct SabServer {
    base_url: String,
    state: Arc<AppState>,
    handle: tokio::task::JoinHandle<()>,
    tempdir: tempfile::TempDir,
}

impl Drop for SabServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl SabServer {
    async fn start() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let mut config = AppConfig::default();
        config.general.api_key = Some(API_KEY.into());
        // Admit the loopback NZB fixture that `addurl` fetches.
        config.general.fetch_allowed_hosts = vec!["127.0.0.1".into()];
        // `cat` only applies to a configured category.
        config.categories.push(CategoryConfig {
            name: "tv".into(),
            ..CategoryConfig::default()
        });

        let db = Database::open_memory().expect("database");
        for (id, name) in [
            ("hist-alpha", "Alpha.Release"),
            ("hist-beta", "Beta.Release"),
        ] {
            let output_dir = tempdir.path().join("complete").join(name);
            std::fs::create_dir_all(&output_dir).expect("output dir");
            db.history_insert(&failed_entry(id, name, output_dir))
                .expect("seed history");
        }

        let log_buffer = LogBuffer::new();
        let manager = QueueManager::new(
            Vec::new(),
            db,
            tempdir.path().join("incomplete"),
            tempdir.path().join("complete"),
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
            manager,
            log_buffer,
            Arc::new(TokenStore::new()),
            Arc::new(CredentialStore::new(tempdir.path().to_path_buf())),
        ));
        let router = build_router(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let base_url = format!(
            "http://{}",
            listener.local_addr().expect("listener address")
        );
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.expect("serve test app");
        });
        Self {
            base_url,
            state,
            handle,
            tempdir,
        }
    }

    /// Send `fields` through `via`, with `query` always in the query string.
    async fn send(&self, via: Via, query: &[(&str, &str)], fields: &[(&str, &str)]) -> Value {
        let client = reqwest::Client::new();
        let url = format!("{}/sabnzbd/api", self.base_url);
        let request = match via {
            Via::Query => client.get(url).query(query).query(fields),
            Via::Form => client.post(url).query(query).form(fields),
            Via::Multipart => {
                let mut form = reqwest::multipart::Form::new();
                for (name, value) in fields {
                    form = form.text(name.to_string(), value.to_string());
                }
                client.post(url).query(query).multipart(form)
            }
        };
        let response = request.send().await.expect("SAB request");
        assert!(
            response.status().is_success(),
            "{via:?} {fields:?}: {}",
            response.status()
        );
        response.json().await.expect("SAB json")
    }

    /// Send every parameter, the API key included, through `via`.
    async fn call(&self, via: Via, fields: &[(&str, &str)]) -> Value {
        let mut all = vec![("apikey", API_KEY)];
        all.extend_from_slice(fields);
        self.send(via, &[], &all).await
    }

    /// Queue a paused job and return its `nzo_id`.
    async fn add_job(&self) -> String {
        let part = reqwest::multipart::Part::text(SAMPLE_NZB).file_name("Original.nzb");
        let form = reqwest::multipart::Form::new()
            .text("mode", "addfile")
            .text("apikey", API_KEY)
            .text("priority", "-2")
            .part("name", part);
        let added: Value = reqwest::Client::new()
            .post(format!("{}/sabnzbd/api", self.base_url))
            .multipart(form)
            .send()
            .await
            .expect("addfile")
            .json()
            .await
            .expect("addfile json");
        added["nzo_ids"][0].as_str().expect("nzo_id").to_string()
    }

    fn only_job(&self) -> NzbJob {
        let mut jobs = self.state.queue_manager.get_jobs();
        assert_eq!(jobs.len(), 1);
        jobs.remove(0)
    }
}

fn failed_entry(id: &str, name: &str, output_dir: PathBuf) -> HistoryEntry {
    HistoryEntry {
        client_removal: None,
        id: id.to_string(),
        name: name.to_string(),
        category: "tv".to_string(),
        status: JobStatus::Failed,
        total_bytes: 1000,
        downloaded_bytes: 1000,
        added_at: Utc::now(),
        completed_at: Utc::now(),
        download_time_secs: None,
        output_dir,
        stages: Vec::new(),
        error_message: Some("CRC mismatch: bad".to_string()),
        failure_code: Some(JobFailureCode::ArchiveInvalid),
        post_processing: None,
        delete_archives: None,
        server_stats: Vec::new(),
        nzb_data: None,
        retry_data: None,
        par2_volumes_fetched: None,
        par2_volumes_available: None,
    }
}

fn slot_names(history: &Value) -> Vec<&str> {
    history["history"]["slots"]
        .as_array()
        .unwrap_or_else(|| panic!("no slots in {history}"))
        .iter()
        .map(|slot| slot["name"].as_str().expect("slot name"))
        .collect()
}

/// Without `value`, `set_pause` resumes the queue and `speedlimit` removes
/// the limit, so a dropped field does the opposite of what was asked.
#[tokio::test]
async fn config_setters_read_value_from_every_transport() {
    for via in EVERY_TRANSPORT {
        let server = SabServer::start().await;
        let qm = &server.state.queue_manager;

        let paused = server
            .call(
                via,
                &[("mode", "config"), ("name", "set_pause"), ("value", "5")],
            )
            .await;
        assert_eq!(paused, json!({ "status": true }), "{via:?}");
        assert!(qm.is_paused(), "{via:?}");
        let remaining = qm.pause_remaining_secs().expect("timed pause");
        assert!((1..=300).contains(&remaining), "{via:?}: {remaining}");

        let limited = server
            .call(
                via,
                &[("mode", "config"), ("name", "speedlimit"), ("value", "2M")],
            )
            .await;
        assert_eq!(limited, json!({ "status": true }), "{via:?}");
        assert_eq!(qm.get_speed_limit(), 2 * 1024 * 1024, "{via:?}");
    }
}

#[tokio::test]
async fn queue_actions_read_their_values_from_every_transport() {
    for via in EVERY_TRANSPORT {
        let server = SabServer::start().await;
        let id = server.add_job().await;

        let response = server
            .call(
                via,
                &[
                    ("mode", "queue"),
                    ("name", "priority"),
                    ("value", &id),
                    ("value2", "1"),
                ],
            )
            .await;
        assert_eq!(response["status"], true, "{via:?}: {response}");
        assert_eq!(server.only_job().priority, Priority::High, "{via:?}");

        let response = server
            .call(
                via,
                &[
                    ("mode", "queue"),
                    ("name", "rename"),
                    ("value", &id),
                    ("value2", "Renamed & Co"),
                    ("value3", "s3cret"),
                ],
            )
            .await;
        assert_eq!(response["status"], true, "{via:?}: {response}");
        let job = server.only_job();
        assert_eq!(job.name, "Renamed & Co", "{via:?}");
        assert_eq!(job.password.as_deref(), Some("s3cret"), "{via:?}");

        let response = server
            .call(
                via,
                &[("mode", "change_cat"), ("value", &id), ("value2", "movies")],
            )
            .await;
        assert_eq!(response["status"], true, "{via:?}: {response}");
        assert_eq!(server.only_job().category, "movies", "{via:?}");
    }
}

#[tokio::test]
async fn set_config_reads_section_and_keyword_from_every_transport() {
    let fields = [
        ("mode", "set_config"),
        ("section", "misc"),
        ("keyword", "bandwidth_max"),
        ("value", "3M"),
    ];
    for via in EVERY_TRANSPORT {
        let server = SabServer::start().await;
        let response = server.call(via, &fields).await;
        assert_eq!(response, json!({ "status": true }), "{via:?}");
        assert_eq!(
            server.state.config().general.speed_limit_bps,
            3 * 1024 * 1024,
            "{via:?}"
        );
    }

    // A POST with everything in the query string used to lose both as well.
    let server = SabServer::start().await;
    let mut query = vec![("apikey", API_KEY)];
    query.extend_from_slice(&fields);
    let response = server.send(Via::Form, &query, &[]).await;
    assert_eq!(response, json!({ "status": true }));
    assert_eq!(
        server.state.config().general.speed_limit_bps,
        3 * 1024 * 1024
    );
}

#[tokio::test]
async fn history_filters_and_delete_work_from_every_transport() {
    for via in EVERY_TRANSPORT {
        let server = SabServer::start().await;

        let found = server
            .call(via, &[("mode", "history"), ("search", "alpha")])
            .await;
        assert_eq!(slot_names(&found), ["Alpha.Release"], "{via:?}");

        let page = server
            .call(via, &[("mode", "history"), ("start", "1"), ("limit", "1")])
            .await;
        assert_eq!(slot_names(&page).len(), 1, "{via:?}");
        assert_eq!(page["history"]["noofslots"], 2, "{via:?}");

        let deleted = server
            .call(
                via,
                &[
                    ("mode", "history"),
                    ("name", "delete"),
                    ("value", "hist-alpha"),
                    ("del_files", "1"),
                ],
            )
            .await;
        assert_eq!(deleted, json!({ "status": true }), "{via:?}");
        let left = server.call(via, &[("mode", "history")]).await;
        assert_eq!(slot_names(&left), ["Beta.Release"], "{via:?}");
        let complete = server.tempdir.path().join("complete");
        assert!(!complete.join("Alpha.Release").exists(), "{via:?}");
        assert!(complete.join("Beta.Release").exists(), "{via:?}");
    }
}

#[tokio::test]
async fn body_fields_override_the_query_string() {
    for via in BODY_TRANSPORTS {
        let server = SabServer::start().await;

        let response = server
            .send(
                via,
                &[
                    ("mode", "config"),
                    ("name", "speedlimit"),
                    ("value", "9M"),
                    ("apikey", "wrong"),
                ],
                &[("value", "4M"), ("apikey", API_KEY)],
            )
            .await;
        assert_eq!(response, json!({ "status": true }), "{via:?}");
        assert_eq!(
            server.state.queue_manager.get_speed_limit(),
            4 * 1024 * 1024,
            "{via:?}"
        );

        // Parameters the body does not name still come from the query string.
        let found = server
            .send(
                via,
                &[("mode", "history"), ("search", "alpha"), ("limit", "5")],
                &[("search", "beta"), ("apikey", API_KEY)],
            )
            .await;
        assert_eq!(slot_names(&found), ["Beta.Release"], "{via:?}");
    }
}

/// `addurl` takes the URL from `name` everywhere, and from `value` or `url`
/// in a body, where they win over `name`.
#[tokio::test]
async fn addurl_still_fetches_from_name_value_and_url() {
    let fixture = axum::Router::new().route(
        "/Fetched.Show.nzb",
        axum::routing::get(|| async { SAMPLE_NZB }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fixture");
    let url = format!(
        "http://{}/Fetched.Show.nzb",
        listener.local_addr().expect("fixture address")
    );
    let fixture = tokio::spawn(async move {
        axum::serve(listener, fixture).await.expect("serve fixture");
    });

    let mut cases: Vec<(Via, Vec<(&str, &str)>)> = Vec::new();
    for via in EVERY_TRANSPORT {
        cases.push((via, vec![("name", url.as_str())]));
        cases.push((via, vec![("value", url.as_str())]));
    }
    for via in BODY_TRANSPORTS {
        cases.push((via, vec![("url", url.as_str())]));
        cases.push((via, vec![("name", "not a url"), ("value", url.as_str())]));
    }
    for (via, url_fields) in cases {
        let server = SabServer::start().await;
        let mut fields = vec![("mode", "addurl"), ("cat", "tv"), ("priority", "-2")];
        fields.extend_from_slice(&url_fields);
        let response = server.call(via, &fields).await;
        assert_eq!(
            response["status"], true,
            "{via:?} {url_fields:?}: {response}"
        );
        let job = server.only_job();
        assert_eq!(job.name, "Fetched.Show", "{via:?} {url_fields:?}");
        assert_eq!(job.category, "tv", "{via:?} {url_fields:?}");
    }

    fixture.abort();
}

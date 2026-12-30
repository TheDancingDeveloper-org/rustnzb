use std::sync::Arc;

use arc_swap::ArcSwap;
use nzb_web::auth::{CredentialStore, StoredCredentials, TokenStore};
use nzb_web::nzb_core::config::AppConfig;
use nzb_web::nzb_core::db::Database;
use nzb_web::{AppState, LogBuffer, QueueManager};
use rustnzb::server::build_router;

async fn start_test_server() -> (
    String,
    Arc<AppState>,
    tempfile::TempDir,
    tokio::task::JoinHandle<()>,
) {
    let tempdir = tempfile::tempdir().expect("create tempdir");
    let mut config = AppConfig::default();
    config.general.api_key = Some("original-sab-key".into());

    let log_buffer = LogBuffer::new();
    let manager = QueueManager::new(
        Vec::new(),
        Database::open_memory().expect("open database"),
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
    let credential_store = Arc::new(CredentialStore::new(tempdir.path().to_path_buf()));
    credential_store
        .set_credentials(StoredCredentials {
            username: "admin".into(),
            password: "correct horse battery staple".into(),
        })
        .expect("store credentials");
    let state = Arc::new(AppState::new(
        Arc::new(ArcSwap::from_pointee(config)),
        tempdir.path().join("config.toml"),
        manager,
        log_buffer,
        Arc::new(TokenStore::new()),
        credential_store,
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

    (base_url, state, tempdir, handle)
}

#[tokio::test]
async fn sab_api_key_is_admin_only_and_rotation_takes_effect_immediately() {
    let (base_url, state, _tempdir, handle) = start_test_server().await;
    let client = reqwest::Client::new();

    let unauthorized = client
        .get(format!("{base_url}/api/config/sabnzbd-api-key"))
        .send()
        .await
        .expect("unauthenticated request");
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);

    let initial = client
        .get(format!("{base_url}/api/config/sabnzbd-api-key"))
        .basic_auth("admin", Some("correct horse battery staple"))
        .send()
        .await
        .expect("read current key");
    assert!(initial.status().is_success());
    assert_eq!(
        initial
            .json::<serde_json::Value>()
            .await
            .expect("key response")["api_key"],
        "original-sab-key"
    );

    let rotated = client
        .post(format!("{base_url}/api/config/sabnzbd-api-key/rotate"))
        .basic_auth("admin", Some("correct horse battery staple"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("rotate key");
    assert!(rotated.status().is_success());
    let new_key = rotated
        .json::<serde_json::Value>()
        .await
        .expect("rotation response")["api_key"]
        .as_str()
        .expect("rotated key")
        .to_string();
    assert_ne!(new_key, "original-sab-key");
    assert_eq!(new_key.len(), 32);
    assert_eq!(
        state.config().general.api_key.as_deref(),
        Some(new_key.as_str())
    );

    // Native header authentication consults the live config, not the key that
    // was present when the router was created.
    let old_native_key = client
        .get(format!("{base_url}/api/config/sabnzbd-api-key"))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("old native key request");
    assert_eq!(old_native_key.status(), reqwest::StatusCode::UNAUTHORIZED);
    let new_native_key = client
        .get(format!("{base_url}/api/config/sabnzbd-api-key"))
        .header("X-Api-Key", &new_key)
        .send()
        .await
        .expect("new native key request");
    assert!(new_native_key.status().is_success());

    let old_sab_key = client
        .get(format!(
            "{base_url}/sabnzbd/api?mode=queue&apikey=original-sab-key"
        ))
        .send()
        .await
        .expect("old SAB key request")
        .json::<serde_json::Value>()
        .await
        .expect("old SAB response");
    assert_eq!(old_sab_key["status"], false);
    assert_eq!(old_sab_key["error"], "API Key Incorrect");

    let new_sab_key = client
        .get(format!(
            "{base_url}/sabnzbd/api?mode=queue&apikey={new_key}"
        ))
        .send()
        .await
        .expect("new SAB key request")
        .json::<serde_json::Value>()
        .await
        .expect("new SAB response");
    assert!(new_sab_key.get("queue").is_some());

    handle.abort();
}

/// The SABnzbd-compatible API accepts the key in an `X-Api-Key` header, so a
/// client can keep it out of the request URL — and therefore out of the
/// access logs of every reverse proxy in front of rustnzb (WI-1303).
#[tokio::test]
async fn sab_api_accepts_the_api_key_from_a_header_on_get_and_post() {
    let (base_url, _state, _tempdir, handle) = start_test_server().await;
    let client = reqwest::Client::new();

    let get_queue = client
        .get(format!("{base_url}/sabnzbd/api?mode=queue&output=json"))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("SAB GET with key header");
    assert!(get_queue.status().is_success());
    let body = get_queue
        .json::<serde_json::Value>()
        .await
        .expect("SAB GET response");
    assert!(body.get("queue").is_some(), "resp={body}");

    // The same header path works on the `/api` alias and over POST.
    let alias = client
        .get(format!("{base_url}/api?mode=queue&output=json"))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("alias GET with key header");
    assert!(alias.status().is_success());
    assert!(
        alias
            .json::<serde_json::Value>()
            .await
            .expect("alias response")
            .get("queue")
            .is_some()
    );

    let post = client
        .post(format!("{base_url}/sabnzbd/api?mode=queue&output=json"))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("SAB POST with key header");
    assert!(post.status().is_success());
    assert!(
        post.json::<serde_json::Value>()
            .await
            .expect("SAB POST response")
            .get("queue")
            .is_some()
    );

    handle.abort();
}

/// A header key is checked exactly like the query-string one, and an explicit
/// header wins over a key left in the URL: a client that migrated to the
/// header must not have a stale (rotated) query key decide the outcome.
#[tokio::test]
async fn sab_api_header_key_is_validated_and_outranks_the_query_key() {
    let (base_url, _state, _tempdir, handle) = start_test_server().await;
    let client = reqwest::Client::new();

    let wrong_header = client
        .get(format!(
            "{base_url}/sabnzbd/api?mode=queue&apikey=original-sab-key"
        ))
        .header("X-Api-Key", "not-the-key")
        .send()
        .await
        .expect("SAB GET with wrong header key");
    let body = wrong_header
        .json::<serde_json::Value>()
        .await
        .expect("wrong header response");
    assert_eq!(body["status"], false);
    assert_eq!(body["error"], "API Key Incorrect");

    let good_header = client
        .get(format!(
            "{base_url}/sabnzbd/api?mode=queue&apikey=stale-rotated-key"
        ))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("SAB GET with good header key");
    assert!(
        good_header
            .json::<serde_json::Value>()
            .await
            .expect("good header response")
            .get("queue")
            .is_some()
    );

    // `mode=auth` reports the header key's verdict too, so a client probing
    // with the header sees the same answer as one probing with `apikey`.
    let auth = client
        .get(format!("{base_url}/sabnzbd/api?mode=auth"))
        .header("X-Api-Key", "original-sab-key")
        .send()
        .await
        .expect("SAB auth with header key")
        .json::<serde_json::Value>()
        .await
        .expect("auth response");
    assert_eq!(auth["auth"], "apikey");

    handle.abort();
}

/// Send `fields` to `path` as a query string, a form body or a multipart
/// body, and return the JSON answer of each.
async fn sab_over_every_transport(
    base_url: &str,
    path: &str,
    fields: &[(&str, &str)],
) -> [(&'static str, serde_json::Value); 3] {
    let client = reqwest::Client::new();
    let url = format!("{base_url}{path}");
    let mut multipart = reqwest::multipart::Form::new();
    for (name, value) in fields {
        multipart = multipart.text(name.to_string(), value.to_string());
    }
    let mut answers = Vec::new();
    for (transport, request) in [
        ("query", client.get(&url).query(fields)),
        ("form", client.post(&url).form(fields)),
        ("multipart", client.post(&url).multipart(multipart)),
    ] {
        let response = request.send().await.expect("SAB request");
        assert!(response.status().is_success(), "{transport} {fields:?}");
        answers.push((transport, response.json().await.expect("SAB json")));
    }
    answers.try_into().expect("three transports")
}

/// `mode=auth` checks the `key` parameter, as SABnzbd 5.0.4 does, and ignores
/// `apikey`.
#[tokio::test]
async fn sab_auth_mode_validates_the_key_parameter() {
    let (base_url, _state, _tempdir, handle) = start_test_server().await;

    let good = ("key", "original-sab-key");
    let bad = ("key", "not-the-key");
    for (params, expected) in [
        (vec![good], "apikey"),
        (vec![bad], "badkey"),
        (vec![], "apikey"),
        (vec![("key", "")], "apikey"),
        (vec![good, ("apikey", "not-the-key")], "apikey"),
        (vec![bad, ("apikey", "original-sab-key")], "badkey"),
        (vec![("apikey", "not-the-key")], "apikey"),
    ] {
        let mut fields = vec![("mode", "auth")];
        fields.extend_from_slice(&params);
        for path in ["/api", "/sabnzbd/api"] {
            for (transport, answer) in sab_over_every_transport(&base_url, path, &fields).await {
                assert_eq!(
                    answer,
                    serde_json::json!({ "auth": expected }),
                    "{transport} {path} {params:?}"
                );
            }
        }
    }

    // A `key` in the body overrides one in the query string.
    let answer = reqwest::Client::new()
        .post(format!("{base_url}/sabnzbd/api?mode=auth&key=not-the-key"))
        .form(&[good])
        .send()
        .await
        .expect("SAB auth with both keys")
        .json::<serde_json::Value>()
        .await
        .expect("auth response");
    assert_eq!(answer["auth"], "apikey");

    handle.abort();
}

/// `key` is only a probe for `mode=auth`: it never authorizes another mode.
#[tokio::test]
async fn sab_key_parameter_does_not_authorize_other_modes() {
    let (base_url, _state, _tempdir, handle) = start_test_server().await;

    for mode in ["queue", "history", "get_config", "addurl", "pause"] {
        let fields = [("mode", mode), ("key", "original-sab-key")];
        for path in ["/api", "/sabnzbd/api"] {
            for (transport, answer) in sab_over_every_transport(&base_url, path, &fields).await {
                assert_eq!(
                    answer,
                    serde_json::json!({ "status": false, "error": "API Key Incorrect" }),
                    "{transport} {path} mode={mode}"
                );
            }
        }
    }

    handle.abort();
}

/// Without a `key`, `mode=auth` reports on the `X-Api-Key` header; a `key`
/// outranks the header.
#[tokio::test]
async fn sab_auth_mode_falls_back_to_the_header_key() {
    let (base_url, _state, _tempdir, handle) = start_test_server().await;
    let client = reqwest::Client::new();

    for (query, header, expected) in [
        ("", "original-sab-key", "apikey"),
        ("", "not-the-key", "badkey"),
        ("&key=", "not-the-key", "badkey"),
        ("&key=original-sab-key", "not-the-key", "apikey"),
        ("&key=not-the-key", "original-sab-key", "badkey"),
    ] {
        let url = format!("{base_url}/sabnzbd/api?mode=auth{query}");
        for request in [client.get(&url), client.post(&url)] {
            let answer = request
                .header("X-Api-Key", header)
                .send()
                .await
                .expect("SAB auth with header key")
                .json::<serde_json::Value>()
                .await
                .expect("auth response");
            assert_eq!(answer["auth"], expected, "query={query:?} header={header}");
        }
    }

    handle.abort();
}

/// SABnzbd never answers `None`: with no API key configured any probe gets
/// `apikey`.
#[tokio::test]
async fn sab_auth_mode_reports_apikey_when_no_key_is_configured() {
    let (base_url, state, _tempdir, handle) = start_test_server().await;
    let mut config = (*state.config()).clone();
    config.general.api_key = None;
    state.config.store(Arc::new(config));

    for fields in [vec![("mode", "auth")], vec![("mode", "auth"), ("key", "x")]] {
        for path in ["/api", "/sabnzbd/api"] {
            for (transport, answer) in sab_over_every_transport(&base_url, path, &fields).await {
                assert_eq!(
                    answer,
                    serde_json::json!({ "auth": "apikey" }),
                    "{transport} {path} {fields:?}"
                );
            }
        }
    }

    handle.abort();
}

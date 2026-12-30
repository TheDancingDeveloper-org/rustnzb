//! Deterministic in-process API contract coverage for authentication,
//! validation, response shape, and configuration persistence.

mod support;

use std::sync::Arc;

use arc_swap::ArcSwap;
use nzb_web::auth::{CredentialStore, StoredCredentials, TokenStore};
use nzb_web::nzb_core::config::AppConfig;
use nzb_web::nzb_core::db::Database;
use nzb_web::nzb_core::models::{JobStatus, NzbJob, Priority};
use nzb_web::{AppState, LogBuffer, QueueManager};
use rustnzb::server::{build_router, into_make_service};

struct ContractApp {
    base_url: String,
    config_path: std::path::PathBuf,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ContractApp {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn start_app(with_credentials: bool) -> ContractApp {
    start_app_with(with_credentials, |_| {}).await
}

async fn start_app_with(
    with_credentials: bool,
    configure: impl FnOnce(&mut AppConfig),
) -> ContractApp {
    start_app_seeded(with_credentials, configure, None).await
}

/// Like [`start_app_with`], with `credentials.json` already on disk.
async fn start_app_seeded(
    with_credentials: bool,
    configure: impl FnOnce(&mut AppConfig),
    credentials_file: Option<&str>,
) -> ContractApp {
    let temp = tempfile::tempdir().unwrap();
    if let Some(contents) = credentials_file {
        std::fs::write(temp.path().join("credentials.json"), contents).unwrap();
    }
    let config_path = temp.path().join("config.toml");
    let mut config = AppConfig::default();
    configure(&mut config);
    config.save(&config_path).unwrap();
    let logs = LogBuffer::new();
    let queue = QueueManager::new(
        Vec::new(),
        Database::open_memory().unwrap(),
        temp.path().join("incomplete"),
        temp.path().join("complete"),
        logs.clone(),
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
    let credentials = Arc::new(CredentialStore::new(temp.path().to_path_buf()));
    if with_credentials {
        credentials
            .set_credentials(StoredCredentials {
                username: "admin".into(),
                password: "password".into(),
            })
            .unwrap();
    }
    let state = Arc::new(AppState::new(
        Arc::new(ArcSwap::from_pointee(config)),
        config_path.clone(),
        queue,
        logs,
        Arc::new(TokenStore::new()),
        credentials,
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let router_state = state.clone();
    let handle = tokio::spawn(async move {
        axum::serve(listener, into_make_service(build_router(router_state)))
            .await
            .unwrap();
    });

    ContractApp {
        base_url,
        config_path,
        state,
        _temp: temp,
        handle,
    }
}

#[tokio::test]
async fn protected_routes_reject_missing_credentials_and_preserve_auth_contracts() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();

    assert_eq!(
        client
            .get(format!("{}/api/config/servers", app.base_url))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{}/api/health", app.base_url))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    let ready = client
        .get(format!("{}/api/ready", app.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(ready.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ready.json::<serde_json::Value>().await.unwrap()["status"],
        "ready"
    );
    let bad_login = client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username":"admin","password":"wrong"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_login.status(), reqwest::StatusCode::UNAUTHORIZED);

    let tokens = client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username":"admin","password":"password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(tokens.status(), reqwest::StatusCode::OK);
    let tokens = tokens.json::<serde_json::Value>().await.unwrap();
    let access = tokens["access_token"].as_str().unwrap();
    let refresh = tokens["refresh_token"].as_str().unwrap();
    assert_eq!(tokens["token_type"], "Bearer");
    assert_eq!(tokens["expires_in"], 900);

    assert_eq!(
        client
            .get(format!("{}/api/config/servers", app.base_url))
            .bearer_auth(access)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    let rotated = client
        .post(format!("{}/api/auth/refresh", app.base_url))
        .json(&serde_json::json!({"refresh_token": refresh}))
        .send()
        .await
        .unwrap();
    assert_eq!(rotated.status(), reqwest::StatusCode::OK);
    assert_eq!(
        client
            .post(format!("{}/api/auth/refresh", app.base_url))
            .json(&serde_json::json!({"refresh_token": refresh}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
}

/// A client whose connections come from `source`. Every 127.0.0.0/8
/// address is local on Linux, so each test client can be its own peer.
fn client_from(source: [u8; 4]) -> reqwest::Client {
    reqwest::Client::builder()
        .local_address(std::net::IpAddr::from(source))
        .build()
        .unwrap()
}

/// The server's delay after a client's first wrong password; each further
/// wrong password from the same client doubles it.
const FIRST_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// Await `request`, returning its status and how long it took.
async fn timed(request: impl std::future::Future<Output = u16>) -> (u16, std::time::Duration) {
    let started = std::time::Instant::now();
    let status = request.await;
    (status, started.elapsed())
}

async fn password_login(
    app: &ContractApp,
    client: &reqwest::Client,
    password: &str,
) -> reqwest::Response {
    client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username":"admin","password":password}))
        .send()
        .await
        .unwrap()
}

async fn basic_status(app: &ContractApp, client: &reqwest::Client, password: &str) -> u16 {
    use base64::Engine;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("admin:{password}"));
    client
        .get(format!("{}/api/status", app.base_url))
        .header("Authorization", format!("Basic {basic}"))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Wrong passwords the server currently counts against `client`.
fn failures(app: &ContractApp, client: [u8; 4]) -> u32 {
    app.state
        .credential_store
        .failed_attempts(std::net::IpAddr::from(client))
}

async fn login_status(app: &ContractApp, client: &reqwest::Client, password: &str) -> u16 {
    password_login(app, client, password)
        .await
        .status()
        .as_u16()
}

#[tokio::test]
async fn wrong_passwords_are_delayed_but_the_correct_password_is_not() {
    let app = start_app(true).await;
    let client = client_from([127, 0, 0, 1]);

    // Each wrong password, on either password path, is answered later than
    // the one before.
    let (status, took) = timed(login_status(&app, &client, "wrong")).await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY, "{took:?}");
    let (status, took) = timed(basic_status(&app, &client, "wrong")).await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY * 2, "{took:?}");

    // The correct password gets in on both paths and resets the count. (The
    // unit tests in nzb-web time it; here the shared test load would make an
    // upper bound flaky.)
    assert_eq!(failures(&app, [127, 0, 0, 1]), 2);
    assert_eq!(basic_status(&app, &client, "password").await, 200);
    assert_eq!(failures(&app, [127, 0, 0, 1]), 0);
    assert_eq!(login_status(&app, &client, "password").await, 200);
    assert_eq!(login_status(&app, &client, "wrong").await, 401);
    assert_eq!(failures(&app, [127, 0, 0, 1]), 1);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn failed_logins_are_counted_per_client_address() {
    let app = start_app(true).await;
    let attacker = client_from([127, 0, 0, 2]);
    let operator = client_from([127, 0, 0, 3]);
    for _ in 0..2 {
        assert_eq!(login_status(&app, &attacker, "wrong").await, 401);
    }

    // Another address has its own count, and it logs in normally on both
    // password paths.
    assert_eq!(login_status(&app, &operator, "wrong").await, 401);
    assert_eq!(failures(&app, [127, 0, 0, 2]), 2);
    assert_eq!(failures(&app, [127, 0, 0, 3]), 1);
    assert_eq!(login_status(&app, &operator, "password").await, 200);
    assert_eq!(basic_status(&app, &operator, "password").await, 200);
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_correct_login_completes_while_a_flood_of_guesses_is_queued() {
    let app = start_app(true).await;
    let attacker = client_from([127, 0, 0, 2]);
    let operator = client_from([127, 0, 0, 3]);

    // Queue a flood of wrong guesses from one address.
    let base_url = app.base_url.clone();
    let flood: Vec<_> = (0..40)
        .map(|_| {
            let attacker = attacker.clone();
            let url = format!("{base_url}/api/auth/login");
            tokio::spawn(async move {
                attacker
                    .post(url)
                    .json(&serde_json::json!({"username":"admin","password":"wrong"}))
                    .send()
                    .await
                    .map(|response| response.status().as_u16())
            })
        })
        .collect();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // From another address and from the flooding one, the correct password
    // logs in within a bounded time.
    for client in [&operator, &attacker] {
        let (status, took) = timed(login_status(&app, client, "password")).await;
        assert_eq!(status, 200);
        assert!(took < std::time::Duration::from_secs(3), "{took:?}");
    }
    for task in flood {
        task.abort();
    }
}

#[tokio::test]
async fn x_forwarded_for_names_the_client_only_behind_a_trusted_proxy() {
    let login = |app: &ContractApp, forwarded_for: &'static str| {
        let request = reqwest::Client::new()
            .post(format!("{}/api/auth/login", app.base_url))
            .header("X-Forwarded-For", forwarded_for)
            .json(&serde_json::json!({"username":"admin","password":"wrong"}))
            .send();
        timed(async move { request.await.unwrap().status().as_u16() })
    };

    // Not trusted: every forwarded address shares the peer's count.
    let app = start_app(true).await;
    assert_eq!(login(&app, "203.0.113.1").await.0, 401);
    let (status, took) = login(&app, "203.0.113.2").await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY * 2, "{took:?}");
    assert_eq!(failures(&app, [127, 0, 0, 1]), 2);

    // Trusted: each forwarded client has its own count, and an address the
    // client prepends itself is not believed.
    let app = start_app_with(true, |config| {
        config.general.trusted_proxies = vec!["127.0.0.0/8".into(), "::1".into()];
    })
    .await;
    assert_eq!(login(&app, "203.0.113.1").await.0, 401);
    assert_eq!(login(&app, "203.0.113.2").await.0, 401);
    let (status, took) = login(&app, "203.0.113.2, 203.0.113.1").await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY * 2, "{took:?}");
    assert_eq!(failures(&app, [203, 0, 113, 1]), 2);
    assert_eq!(failures(&app, [203, 0, 113, 2]), 1);
    assert_eq!(failures(&app, [127, 0, 0, 1]), 0);
}

#[tokio::test]
async fn auth_endpoints_refuse_oversized_bodies() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let padding = "x".repeat(rustnzb::server::AUTH_BODY_LIMIT);
    for path in ["login", "change_credentials", "refresh", "setup"] {
        let response = client
            .post(format!("{}/api/auth/{path}", app.base_url))
            .header("Content-Type", "application/json")
            .body(format!(r#"{{"username":"admin","password":"{padding}"}}"#))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            "{path}"
        );
    }
}

#[tokio::test]
async fn change_credentials_shares_the_login_failure_delay() {
    let app = start_app(true).await;
    let client = client_from([127, 0, 0, 1]);
    let change = |current: &'static str| {
        let request = client
            .post(format!("{}/api/auth/change_credentials", app.base_url))
            .json(&serde_json::json!({"current_password": current, "new_password": "rotated"}))
            .send();
        timed(async move { request.await.unwrap().status().as_u16() })
    };

    let (status, took) = change("wrong").await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY, "{took:?}");
    // The login endpoint continues the same count.
    let (status, took) = timed(login_status(&app, &client, "wrong")).await;
    assert_eq!(status, 401);
    assert!(took >= FIRST_DELAY * 2, "{took:?}");

    // The correct current password goes through and clears the count.
    assert_eq!(failures(&app, [127, 0, 0, 1]), 2);
    assert_eq!(change("password").await.0, 200);
    assert_eq!(failures(&app, [127, 0, 0, 1]), 0);
    assert_eq!(login_status(&app, &client, "rotated").await, 200);
}

#[tokio::test]
async fn first_boot_only_exposes_setup_and_setup_is_single_use() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();

    assert_eq!(
        client
            .get(format!("{}/api/status", app.base_url))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{}/api/setup/status", app.base_url))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    let setup = client
        .post(format!("{}/api/auth/setup", app.base_url))
        .json(&serde_json::json!({"username":"owner","password":"secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), reqwest::StatusCode::OK);
    let access = setup.json::<serde_json::Value>().await.unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string();

    assert_eq!(
        client
            .get(format!("{}/api/status", app.base_url))
            .bearer_auth(&access)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{}/api/auth/setup", app.base_url))
            .json(&serde_json::json!({"username":"other","password":"secret"}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn config_routes_validate_duplicates_and_persist_successful_updates() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let setup = client
        .post(format!("{}/api/auth/setup", app.base_url))
        .json(&serde_json::json!({"username":"owner","password":"secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), reqwest::StatusCode::OK);
    let access = setup.json::<serde_json::Value>().await.unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    let server = serde_json::json!({
        "id":"", "name":"Primary", "host":" news.example.test ", "port":563,
        "ssl":true, "ssl_verify":true, "username":"", "password":"", "connections":8,
        "priority":0, "enabled":true, "retention":0, "pipelining":1, "optional":false,
        "compress":false, "ramp_up_delay_ms":50, "recv_buffer_size":2097152,
        "proxy_url":null, "trusted_fingerprint":null, "connect_timeout_secs":30
    });
    assert_eq!(
        client
            .post(format!("{}/api/config/servers", app.base_url))
            .bearer_auth(&access)
            .json(&server)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    let servers = client
        .get(format!("{}/api/config/servers", app.base_url))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(servers.as_array().unwrap().len(), 1);
    assert_eq!(servers[0]["host"], "news.example.test");
    assert_eq!(servers[0]["username"], "");

    let tv_dir = app._temp.path().join("tv");
    std::fs::create_dir_all(&tv_dir).unwrap();
    let category = serde_json::json!({"name":"tv", "output_dir": tv_dir, "post_processing":3});
    assert_eq!(
        client
            .post(format!("{}/api/config/categories", app.base_url))
            .bearer_auth(&access)
            .json(&category)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{}/api/config/categories", app.base_url))
            .bearer_auth(&access)
            .json(&category)
            .send()
            .await
            .unwrap()
            .status(),
        // A duplicate name is a client-side conflict. This asserted 500
        // before BUG-73 routed it through the central 409 mapping.
        reqwest::StatusCode::CONFLICT
    );

    let feed = serde_json::json!({"name":"daily", "url":"https://example.test/feed", "poll_interval_secs":60, "category":"tv", "filter_regex":null, "enabled":true, "auto_download":false});
    assert_eq!(
        client
            .post(format!("{}/api/config/rss-feeds", app.base_url))
            .bearer_auth(&access)
            .json(&feed)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .put(format!("{}/api/config/speed-limit", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({"speed_limit_bps":1234}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    assert_eq!(
        client
            .get(format!("{}/api/config/speed-limit", app.base_url))
            .bearer_auth(&access)
            .send()
            .await
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()["speed_limit_bps"],
        1234
    );

    let saved = AppConfig::load(&app.config_path).unwrap();
    assert_eq!(saved.servers.len(), 1);
    assert_eq!(
        saved
            .categories
            .iter()
            .map(|c| c.name.as_str())
            .collect::<Vec<_>>(),
        vec!["Default", "tv"]
    );
    assert_eq!(saved.rss_feeds[0].name, "daily");
    assert_eq!(saved.general.speed_limit_bps, 1234);
    assert_eq!(app.state.config().general.speed_limit_bps, 1234);
}

#[tokio::test]
#[serial_test::serial(rust_log_override)]
async fn debug_logging_persists_and_reports_its_state() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    // The harness shares one process, so the reload handle persists across
    // tests. Install it here too, which is a no-op once another test has.
    install_test_log_filter();
    // Cargo exports RUST_LOG into the test process. That is a real override,
    // so clear it for the part of the test that checks the saved choice.
    let saved_rust_log = std::env::var("RUST_LOG").ok();
    unsafe {
        std::env::remove_var("RUST_LOG");
    }

    let enabled = client
        .put(format!("{}/api/config/debug-logging", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    let status = enabled.status();
    let enabled_body = enabled.text().await.unwrap();
    assert_eq!(status, reqwest::StatusCode::OK, "{enabled_body}");
    let got = client
        .get(format!("{}/api/config/debug-logging", app.base_url))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(got["enabled"], true, "{got}");
    assert_eq!(got["overridden"], false, "{got}");
    assert_eq!(got["effective"], rustnzb::DEBUG_LOG_DIRECTIVE, "{got}");
    let saved = AppConfig::load(&app.config_path).unwrap().general;
    assert_eq!(saved.log_level, rustnzb::DEBUG_LOG_DIRECTIVE);
    assert_eq!(saved.log_level_before_debug.as_deref(), Some("info"));

    // Turning it off restores the level it replaced and reports it.
    let disabled = client
        .put(format!("{}/api/config/debug-logging", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), reqwest::StatusCode::OK);
    let off = client
        .get(format!("{}/api/config/debug-logging", app.base_url))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(off["enabled"], false);
    assert_eq!(off["overridden"], false);
    assert_eq!(off["effective"], "info");
    assert_eq!(
        AppConfig::load(&app.config_path).unwrap().general.log_level,
        "info"
    );

    // An unauthenticated request is rejected and changes nothing.
    let anonymous = client
        .put(format!("{}/api/config/debug-logging", app.base_url))
        .json(&serde_json::json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), reqwest::StatusCode::UNAUTHORIZED);
    let anonymous_get = client
        .get(format!("{}/api/config/debug-logging", app.base_url))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous_get.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        AppConfig::load(&app.config_path).unwrap().general.log_level,
        "info"
    );
    if let Some(value) = saved_rust_log {
        unsafe {
            std::env::set_var("RUST_LOG", value);
        }
    }
}

#[tokio::test]
#[serial_test::serial(rust_log_override)]
async fn debug_logging_reports_an_environment_override() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    install_test_log_filter();

    unsafe {
        std::env::set_var("RUST_LOG", "warn");
    }
    let body = client
        .get(format!("{}/api/config/debug-logging", app.base_url))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    unsafe {
        std::env::remove_var("RUST_LOG");
    }
    assert_eq!(body["overridden"], true);
    assert_eq!(body["effective"], "warn");
    assert_eq!(body["enabled"], false);
}

/// Install the reloadable log filter the debug-logging endpoint drives. The
/// subscriber can only be installed once per process, so later tests share it.
fn install_test_log_filter() {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let (filter, handle) =
        tracing_subscriber::reload::Layer::new(tracing_subscriber::EnvFilter::new("info"));
    if rustnzb::LOG_FILTER.set(handle).is_ok() {
        let _ = tracing_subscriber::registry().with(filter).try_init();
    }
}

#[tokio::test]
async fn logs_response_carries_the_log_buffer_boot_id() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    let body: serde_json::Value = client
        .get(format!("{}/api/logs", app.base_url))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(body["entries"].is_array(), "{body}");
    assert!(body["latest_seq"].is_u64(), "{body}");
    assert_eq!(body["boot_id"], app.state.log_buffer.boot_id(), "{body}");
}

async fn setup_access(app: &ContractApp, client: &reqwest::Client) -> String {
    let setup = client
        .post(format!("{}/api/auth/setup", app.base_url))
        .json(&serde_json::json!({"username":"owner","password":"secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), reqwest::StatusCode::OK);
    setup.json::<serde_json::Value>().await.unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn set_fetch_policy(app: &ContractApp, allow_private: bool, allowed_hosts: &[&str]) {
    let mut config = (*app.state.config()).clone();
    config.general.fetch_allow_private = allow_private;
    config.general.fetch_allowed_hosts = allowed_hosts.iter().map(|h| h.to_string()).collect();
    app.state.update_config(config).await.unwrap();
}

/// Serve one HTTP response with `body` on a loopback port and return its URL.
async fn serve_once(body: Vec<u8>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 2048];
        let _ = socket.read(&mut request).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = socket.write_all(head.as_bytes()).await;
        let _ = socket.write_all(&body).await;
        let _ = socket.shutdown().await;
    });
    format!("http://{address}/release.nzb")
}

#[tokio::test]
async fn add_url_reaches_lan_indexer_only_when_allowed() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;

    // Default policy: a loopback/LAN indexer is refused before any request.
    let refused = client
        .post(format!("{}/api/queue/add-url", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({"url": "http://127.0.0.1:9/release.nzb"}))
        .send()
        .await
        .unwrap();
    assert!(!refused.status().is_success());
    assert!(refused.text().await.unwrap().contains("private/reserved"));

    set_fetch_policy(&app, false, &["127.0.0.0/8"]).await;
    let url = serve_once(support::sample_nzb_bytes()).await;
    let added = client
        .post(format!("{}/api/queue/add-url", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({ "url": url }))
        .send()
        .await
        .unwrap();
    let status = added.status();
    assert!(
        status.is_success(),
        "{status}: {}",
        added.text().await.unwrap()
    );
}

#[tokio::test]
async fn rss_feed_url_is_validated_when_saved() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    let feed = |url: &str| serde_json::json!({"name":"lan", "url": url, "enabled": true});

    let rejected = client
        .post(format!("{}/api/config/rss-feeds", app.base_url))
        .bearer_auth(&access)
        .json(&feed("http://192.168.1.10/api?t=rss"))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(rejected.text().await.unwrap().contains("Feed URL rejected"));
    assert!(app.state.config().rss_feeds.is_empty());

    set_fetch_policy(&app, true, &[]).await;
    assert_eq!(
        client
            .post(format!("{}/api/config/rss-feeds", app.base_url))
            .bearer_auth(&access)
            .json(&feed("http://192.168.1.10/api?t=rss"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );

    // Link-local metadata stays blocked even with private ranges allowed.
    assert_eq!(
        client
            .put(format!("{}/api/config/rss-feeds/lan", app.base_url))
            .bearer_auth(&access)
            .json(&feed("http://169.254.169.254/latest"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::BAD_REQUEST
    );
    assert_eq!(
        app.state.config().rss_feeds[0].url,
        "http://192.168.1.10/api?t=rss"
    );
}

#[tokio::test]
async fn rss_feed_poll_interval_below_floor_is_rejected_when_saved() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    let feed = |secs: u64| serde_json::json!({"name":"tight", "url":"https://example.test/feed", "poll_interval_secs": secs, "enabled": true});

    for secs in [0, 1, 59] {
        let rejected = client
            .post(format!("{}/api/config/rss-feeds", app.base_url))
            .bearer_auth(&access)
            .json(&feed(secs))
            .send()
            .await
            .unwrap();
        assert_eq!(
            rejected.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{secs}s"
        );
        assert!(
            rejected
                .text()
                .await
                .unwrap()
                .contains("poll_interval_secs")
        );
    }
    assert!(app.state.config().rss_feeds.is_empty());

    assert_eq!(
        client
            .post(format!("{}/api/config/rss-feeds", app.base_url))
            .bearer_auth(&access)
            .json(&feed(60))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::OK
    );
    let rejected = client
        .put(format!("{}/api/config/rss-feeds/tight", app.base_url))
        .bearer_auth(&access)
        .json(&feed(0))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(app.state.config().rss_feeds[0].poll_interval_secs, 60);
}

/// Serve one HTTP response with `status` and an empty body on a loopback
/// port and return its base URL.
async fn serve_status_once(status: &'static str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = [0; 2048];
            let _ = socket.read(&mut request).await;
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    format!("http://{address}")
}

/// A URL the fetch guard refuses is client input: every native endpoint that
/// fetches a caller-supplied URL answers 400 `url_rejected`, never 500.
#[tokio::test]
async fn fetch_guard_rejections_are_400_url_rejected() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;

    let rejected_urls = [
        "http://127.0.0.1:9/",
        "http://192.168.1.10/",
        "http://10.0.0.1/",
        "http://169.254.169.254/latest",
        "file:///etc/passwd",
        "not a url",
    ];

    for url in rejected_urls {
        let (status, body) = call(
            client
                .post(format!("{}/api/setup/import-sabnzbd-api", app.base_url))
                .bearer_auth(&access)
                .json(&serde_json::json!({"url": url, "api_key": "k"})),
        )
        .await;
        assert_eq!(status, 400, "import-sabnzbd-api {url}: {body}");
        assert_eq!(body["error_kind"], "url_rejected", "{url}: {body}");

        let (status, body) = call(
            client
                .post(format!("{}/api/queue/add-url", app.base_url))
                .bearer_auth(&access)
                .json(&serde_json::json!({ "url": url })),
        )
        .await;
        assert_eq!(status, 400, "add-url {url}: {body}");
        assert_eq!(body["error_kind"], "url_rejected", "{url}: {body}");

        let (status, body) = call(
            client
                .post(format!("{}/api/config/rss-feeds", app.base_url))
                .bearer_auth(&access)
                .json(&serde_json::json!({"name": "f", "url": url, "enabled": true})),
        )
        .await;
        assert_eq!(status, 400, "rss-feeds {url}: {body}");
        assert_eq!(body["error_kind"], "url_rejected", "{url}: {body}");
    }

    // An empty add-url body is also client input.
    let (status, _) = call(
        client
            .post(format!("{}/api/queue/add-url", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({ "url": "" })),
    )
    .await;
    assert_eq!(status, 400);

    // RSS item download re-validates the stored item URL.
    app.state
        .queue_manager
        .rss_item_upsert(&nzb_web::nzb_core::models::RssItem {
            id: "item-1".into(),
            feed_name: "f".into(),
            title: "Item".into(),
            url: Some("http://169.254.169.254/latest".into()),
            published_at: None,
            first_seen_at: chrono::Utc::now(),
            downloaded: false,
            downloaded_at: None,
            category: None,
            size_bytes: 0,
        })
        .unwrap();
    let (status, body) = call(
        client
            .post(format!("{}/api/rss/items/item-1/download", app.base_url))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 400, "rss item download: {body}");
    assert_eq!(body["error_kind"], "url_rejected", "{body}");
}

/// When the guard admits a URL but the remote answers with an error status,
/// the failure is the upstream's: 502 Bad Gateway rather than 500.
#[tokio::test]
async fn upstream_error_statuses_are_502() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    set_fetch_policy(&app, false, &["127.0.0.0/8"]).await;

    let base = serve_status_once("500 Internal Server Error").await;
    let (status, body) = call(
        client
            .post(format!("{}/api/queue/add-url", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({ "url": format!("{base}/release.nzb") })),
    )
    .await;
    assert_eq!(status, 502, "add-url: {body}");
    assert_eq!(body["error_kind"], "bad_gateway", "{body}");

    let (status, body) = call(
        client
            .post(format!("{}/api/setup/import-sabnzbd-api", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({"url": base, "api_key": "k"})),
    )
    .await;
    assert_eq!(status, 502, "import-sabnzbd-api: {body}");
    assert_eq!(body["error_kind"], "bad_gateway", "{body}");
}

#[tokio::test]
async fn rss_feed_filter_regex_is_validated_when_saved() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    let feed = |filter: &str| {
        serde_json::json!({
            "name": "daily", "url": "https://example.test/rss",
            "filter_regex": filter, "enabled": true, "auto_download": true,
        })
    };
    let post = |body: serde_json::Value| {
        client
            .post(format!("{}/api/config/rss-feeds", app.base_url))
            .bearer_auth(&access)
            .json(&body)
            .send()
    };

    let rejected = post(feed("(unclosed")).await.unwrap();
    assert_eq!(rejected.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(rejected.text().await.unwrap().contains("Invalid regex"));
    let too_long = post(feed(&"a".repeat(513))).await.unwrap();
    assert_eq!(too_long.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(app.state.config().rss_feeds.is_empty());

    let ok = post(feed("(?i)ubuntu|debian")).await.unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    let update = client
        .put(format!("{}/api/config/rss-feeds/daily", app.base_url))
        .bearer_auth(&access)
        .json(&feed("[z-a]"))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        app.state.config().rss_feeds[0].filter_regex.as_deref(),
        Some("(?i)ubuntu|debian")
    );
}

async fn login(app: &ContractApp, client: &reqwest::Client) -> (String, String) {
    let tokens = client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username":"admin","password":"password"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    (
        tokens["access_token"].as_str().unwrap().to_string(),
        tokens["refresh_token"].as_str().unwrap().to_string(),
    )
}

async fn status_with(app: &ContractApp, client: &reqwest::Client, access: &str) -> u16 {
    client
        .get(format!("{}/api/status", app.base_url))
        .bearer_auth(access)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn logout_revokes_the_access_token() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();

    // The web UI posts only the refresh token; the paired access token must die too.
    let (access, refresh) = login(&app, &client).await;
    let (other_access, _) = login(&app, &client).await;
    assert_eq!(status_with(&app, &client, &access).await, 200);
    let logout = client
        .post(format!("{}/api/auth/logout", app.base_url))
        .json(&serde_json::json!({ "refresh_token": refresh }))
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(status_with(&app, &client, &access).await, 401);
    assert_eq!(status_with(&app, &client, &other_access).await, 200);

    // A client that presents its access token in the header is logged out as well.
    let (access, refresh) = login(&app, &client).await;
    let logout = client
        .post(format!("{}/api/auth/logout", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), reqwest::StatusCode::NO_CONTENT);
    assert_eq!(status_with(&app, &client, &access).await, 401);
    assert_eq!(
        client
            .post(format!("{}/api/auth/refresh", app.base_url))
            .json(&serde_json::json!({ "refresh_token": refresh }))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn logout_with_a_rotated_refresh_token_revokes_the_session() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let refresh_with = |refresh: String| {
        client
            .post(format!("{}/api/auth/refresh", app.base_url))
            .json(&serde_json::json!({ "refresh_token": refresh }))
            .send()
    };

    let (access, refresh) = login(&app, &client).await;
    let (other_access, _) = login(&app, &client).await;
    let rotated = refresh_with(refresh.clone()).await.unwrap();
    assert_eq!(rotated.status(), reqwest::StatusCode::OK);
    let rotated = rotated.json::<serde_json::Value>().await.unwrap();
    let new_access = rotated["access_token"].as_str().unwrap();
    let new_refresh = rotated["refresh_token"].as_str().unwrap();
    assert_eq!(status_with(&app, &client, new_access).await, 200);

    let logout = client
        .post(format!("{}/api/auth/logout", app.base_url))
        .json(&serde_json::json!({ "refresh_token": refresh }))
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), reqwest::StatusCode::NO_CONTENT);

    assert_eq!(status_with(&app, &client, &access).await, 401);
    assert_eq!(status_with(&app, &client, new_access).await, 401);
    assert_eq!(
        refresh_with(new_refresh.to_string())
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(status_with(&app, &client, &other_access).await, 200);
}

/// Send a request and return (status, parsed JSON body or Null).
async fn call(request: reqwest::RequestBuilder) -> (u16, serde_json::Value) {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(serde_json::Value::Null),
    )
}

/// `position` indexes the list `GET /api/queue` returns, which leaves out a
/// finished job that is still held internally ahead of the others.
#[tokio::test]
async fn queue_move_position_ignores_finished_jobs() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let base = &app.base_url;
    let queue = &app.state.queue_manager;

    // Restoring a finished row records it in history and lists it briefly.
    let root = app._temp.path();
    let added = chrono::Utc::now() - chrono::Duration::hours(1);
    for (minutes, id, status) in [
        (0, "finished", JobStatus::Completed),
        (1, "job-a", JobStatus::Paused),
        (2, "job-b", JobStatus::Paused),
        (3, "job-c", JobStatus::Paused),
    ] {
        let job = NzbJob {
            slice_map: None,
            held_par2_bytes: 0,
            id: id.into(),
            name: id.into(),
            category: "Default".into(),
            status,
            priority: Priority::Normal,
            total_bytes: 1,
            downloaded_bytes: 0,
            file_count: 0,
            files_completed: 0,
            article_count: 0,
            articles_downloaded: 0,
            articles_failed: 0,
            added_at: added + chrono::Duration::minutes(minutes),
            completed_at: None,
            work_dir: root.join("incomplete").join(id),
            output_dir: root.join("complete").join(id),
            password: None,
            error_message: None,
            speed_bps: 0,
            server_stats: Vec::new(),
            pp_override: None,
            files: Vec::new(),
            delete_archives: None,
        };
        queue.with_db(|db| db.queue_insert(&job)).unwrap();
    }
    queue.restore_from_db().unwrap();
    assert_eq!(queue.get_jobs()[0].id, "finished");

    let (status, body) = call(
        client
            .post(format!("{base}/api/queue/job-c/move"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"position": 1})),
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let request = client.get(format!("{base}/api/queue")).bearer_auth(&access);
    let (status, body) = call(request).await;
    assert_eq!(status, 200, "{body}");
    let ids: Vec<&str> = body["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|job| job["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["job-a", "job-c", "job-b"]);
}

#[tokio::test]
async fn unknown_ids_return_404_and_invalid_input_returns_400() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let base = &app.base_url;

    // BUG-51: retry of an unknown history entry.
    let (status, body) = call(
        client
            .post(format!("{base}/api/history/no-such-id/retry"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "not_found");

    // BUG-52: out-of-range priority is a 400, unknown job a 404.
    let (status, body) = call(
        client
            .put(format!("{base}/api/queue/no-such-id/priority"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"priority": 999})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error_kind"], "bad_request");
    let (status, body) = call(
        client
            .put(format!("{base}/api/queue/no-such-id/priority"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"priority": 2})),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "job_not_found");

    // BUG-55: move of an unknown job, logs of an unknown history entry.
    let (status, body) = call(
        client
            .post(format!("{base}/api/queue/no-such-id/move"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"position": 0})),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = call(
        client
            .get(format!("{base}/api/history/no-such-id/logs"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");

    // BUG-55: non-numeric group id is a JSON 400 without parser internals.
    let response = client
        .get(format!("{base}/api/groups/not-a-number"))
        .bearer_auth(&access)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    let text = response.text().await.unwrap();
    assert!(!text.contains("i64"), "{text}");
    let body: serde_json::Value = serde_json::from_str(&text).expect("JSON error body");
    assert_eq!(body["error_kind"], "bad_request");

    // BUG-56: invalid regex is a 400; updating an unknown rule is a 404;
    // deleting an unknown rule stays idempotent.
    let rule = |regex: &str| serde_json::json!({"name": "r", "feed_names": ["nope"], "match_regex": regex});
    let (status, body) = call(
        client
            .post(format!("{base}/api/rss/rules"))
            .bearer_auth(&access)
            .json(&rule("(unclosed")),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    let (status, body) = call(
        client
            .put(format!("{base}/api/rss/rules/no-such-rule"))
            .bearer_auth(&access)
            .json(&rule(".*")),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert!(app.state.queue_manager.rss_rule_list().unwrap().is_empty());
    let (status, _) = call(
        client
            .delete(format!("{base}/api/rss/rules/no-such-rule"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 200);

    // A rule whose feed does not exist is accepted with a warning.
    let (status, body) = call(
        client
            .post(format!("{base}/api/rss/rules"))
            .bearer_auth(&access)
            .json(&rule(".*")),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], true);
    assert!(
        body["warnings"][0].as_str().unwrap().contains("nope"),
        "{body}"
    );

    // An empty feed list means "all feeds", so it is saved without a warning.
    let (status, body) = call(
        client
            .post(format!("{base}/api/rss/rules"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"name": "all", "feed_names": [], "match_regex": ".*"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.get("warnings").is_none(), "{body}");
}

#[tokio::test]
async fn server_update_keeps_password_unless_a_new_one_is_sent() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;
    let server = |password: serde_json::Value| {
        let mut server = serde_json::json!({
            "id":"srv", "name":"Primary", "host":"news.example.test", "port":563,
            "ssl":true, "ssl_verify":true, "username":"user", "connections":8,
            "priority":0, "enabled":true, "retention":0, "pipelining":1, "optional":false
        });
        if !password.is_null() {
            server["password"] = password;
        }
        server
    };
    let stored_password = || {
        AppConfig::load(&app.config_path).unwrap().servers[0]
            .password
            .clone()
    };
    let put = |body: serde_json::Value| {
        client
            .put(format!("{}/api/config/servers/srv", app.base_url))
            .bearer_auth(&access)
            .json(&body)
            .send()
    };

    let added = client
        .post(format!("{}/api/config/servers", app.base_url))
        .bearer_auth(&access)
        .json(&server("secret".into()))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), reqwest::StatusCode::OK);
    assert_eq!(stored_password().as_deref(), Some("secret"));

    for unchanged in [
        serde_json::json!(""),
        serde_json::json!("********"),
        serde_json::Value::Null,
    ] {
        let response = put(server(unchanged.clone())).await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{unchanged}");
        assert_eq!(
            stored_password().as_deref(),
            Some("secret"),
            "password {unchanged} must keep the stored password"
        );
        assert_eq!(
            app.state.config().servers[0].password.as_deref(),
            Some("secret")
        );
    }

    let response = put(server("rotated".into())).await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(stored_password().as_deref(), Some("rotated"));

    for path in ["/api/config", "/api/config/servers"] {
        let body = client
            .get(format!("{}{path}", app.base_url))
            .bearer_auth(&access)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !body.contains("rotated"),
            "{path} must not echo the password"
        );
        assert!(body.contains("********"), "{path} must mask the password");
    }
}

#[tokio::test]
async fn server_add_and_update_accept_partial_bodies() {
    let app = start_app(false).await;
    let client = reqwest::Client::new();
    let access = setup_access(&app, &client).await;

    let added = client
        .post(format!("{}/api/config/servers", app.base_url))
        .bearer_auth(&access)
        .json(&serde_json::json!({
            "name": "Primary", "host": "news.example.test", "username": "user",
            "password": "secret", "retention": 3000
        }))
        .send()
        .await
        .unwrap();
    let status = added.status();
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "{}",
        added.text().await.unwrap()
    );
    let server = app.state.config().servers[0].clone();
    assert!(!server.id.is_empty(), "server id must be generated");
    assert!(server.ssl_verify);
    assert!(server.enabled);
    assert!(!server.optional);
    assert_eq!(server.port, 563);

    let updated = client
        .put(format!("{}/api/config/servers/{}", app.base_url, server.id))
        .bearer_auth(&access)
        .json(&serde_json::json!({ "connections": 4 }))
        .send()
        .await
        .unwrap();
    let status = updated.status();
    assert_eq!(
        status,
        reqwest::StatusCode::OK,
        "{}",
        updated.text().await.unwrap()
    );
    let saved = AppConfig::load(&app.config_path).unwrap().servers[0].clone();
    assert_eq!(saved.id, server.id);
    assert_eq!(saved.connections, 4);
    assert_eq!(saved.host, "news.example.test");
    assert_eq!(saved.retention, 3000);
    assert_eq!(saved.password.as_deref(), Some("secret"));

    let bad = client
        .put(format!("{}/api/config/servers/{}", app.base_url, server.id))
        .bearer_auth(&access)
        .json(&serde_json::json!({ "port": "not-a-port" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_config_writes_do_not_lose_updates() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let tokens = client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username":"admin","password":"password"}))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    let access = tokens["access_token"].as_str().unwrap().to_string();

    const WRITERS: usize = 24;
    let mut tasks = Vec::new();
    for i in 0..WRITERS {
        let client = client.clone();
        let access = access.clone();
        let base_url = app.base_url.clone();
        tasks.push(tokio::spawn(async move {
            let (path, body) = if i % 2 == 0 {
                (
                    "categories",
                    serde_json::json!({"name": format!("cat-{i}"), "post_processing": 3}),
                )
            } else {
                (
                    "rss-feeds",
                    serde_json::json!({"name": format!("feed-{i}"), "url": "https://feed.invalid/rss"}),
                )
            };
            client
                .post(format!("{base_url}/api/config/{path}"))
                .bearer_auth(&access)
                .json(&body)
                .send()
                .await
                .unwrap()
                .status()
        }));
    }
    for task in tasks {
        assert_eq!(task.await.unwrap(), reqwest::StatusCode::OK);
    }

    for config in [
        (*app.state.config()).clone(),
        AppConfig::load(&app.config_path).unwrap(),
    ] {
        for i in 0..WRITERS {
            if i % 2 == 0 {
                let name = format!("cat-{i}");
                assert!(
                    config.categories.iter().any(|c| c.name == name),
                    "lost category {name}"
                );
            } else {
                let name = format!("feed-{i}");
                assert!(
                    config.rss_feeds.iter().any(|f| f.name == name),
                    "lost feed {name}"
                );
            }
        }
    }
}

#[tokio::test]
async fn missing_article_returns_404() {
    use nzb_nntp::testutil::{MockConfig, MockNntpServer, test_config};

    let server = MockNntpServer::start(MockConfig::default()).await;
    let app = start_app(true).await;
    app.state
        .queue_manager
        .update_servers(vec![test_config(server.port())]);
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;

    let (status, body) = call(
        client
            .get(format!(
                "{}/api/articles/missing@example.test",
                app.base_url
            ))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
}

/// BUG-73: config endpoints answer an unknown name or id with 404 and a
/// duplicate add with 409, instead of a 500 that reads as a server fault.
#[tokio::test]
async fn unknown_config_entries_return_404_and_duplicates_return_409() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let base = &app.base_url;

    // Categories.
    let category = serde_json::json!({"name": "tv", "output_dir": null, "post_processing": 3});
    let (status, body) = call(
        client
            .put(format!("{base}/api/config/categories/no-such-cat"))
            .bearer_auth(&access)
            .json(&category),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "not_found");
    let (status, body) = call(
        client
            .delete(format!("{base}/api/config/categories/no-such-cat"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "not_found");
    for expected in [200, 409] {
        let (status, body) = call(
            client
                .post(format!("{base}/api/config/categories"))
                .bearer_auth(&access)
                .json(&category),
        )
        .await;
        assert_eq!(status, expected, "{body}");
    }

    // Servers.
    let (status, body) = call(
        client
            .put(format!("{base}/api/config/servers/no-such-server"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"port": 563})),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "server_not_found");
    let (status, body) = call(
        client
            .delete(format!("{base}/api/config/servers/no-such-server"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    assert_eq!(body["error_kind"], "server_not_found");
    let (status, body) = call(
        client
            .post(format!("{base}/api/config/servers/no-such-server/test"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    let server = serde_json::json!({
        "id": "primary", "name": "Primary", "host": "news.example.test",
        "port": 563, "ssl": true, "connections": 4,
    });
    for expected in [200, 409] {
        let (status, body) = call(
            client
                .post(format!("{base}/api/config/servers"))
                .bearer_auth(&access)
                .json(&server),
        )
        .await;
        assert_eq!(status, expected, "{body}");
    }
    assert_eq!(app.state.config().servers.len(), 1);

    // RSS feeds and items.
    let feed = serde_json::json!({"name":"daily", "url":"https://example.test/feed", "poll_interval_secs":60, "category":null, "filter_regex":null, "enabled":true, "auto_download":false});
    let (status, body) = call(
        client
            .put(format!("{base}/api/config/rss-feeds/no-such-feed"))
            .bearer_auth(&access)
            .json(&feed),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    let (status, body) = call(
        client
            .delete(format!("{base}/api/config/rss-feeds/no-such-feed"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
    for expected in [200, 409] {
        let (status, body) = call(
            client
                .post(format!("{base}/api/config/rss-feeds"))
                .bearer_auth(&access)
                .json(&feed),
        )
        .await;
        assert_eq!(status, expected, "{body}");
    }
    let (status, body) = call(
        client
            .post(format!("{base}/api/rss/items/no-such-item/download"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");

    // Groups.
    for path in ["", "/status"] {
        let (status, body) = call(
            client
                .get(format!("{base}/api/groups/987654{path}"))
                .bearer_auth(&access),
        )
        .await;
        assert_eq!(status, 404, "{path}: {body}");
        assert_eq!(body["error_kind"], "not_found");
    }
    let (status, body) = call(
        client
            .post(format!("{base}/api/groups/987654/headers/fetch"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 404, "{body}");
}

/// BUG-74: a category whose name or output_dir would make every later
/// enqueue fail ("category output path is unsafe") is refused at save time.
#[tokio::test]
async fn category_save_rejects_unsafe_name_and_output_dir() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let base = &app.base_url;
    let category = |name: &str, output_dir: serde_json::Value| serde_json::json!({"name": name, "output_dir": output_dir, "post_processing": 3});

    let unsafe_bodies = [
        category("../escape", serde_json::Value::Null),
        category("a/b", serde_json::Value::Null),
        category("..", serde_json::Value::Null),
        category("", serde_json::Value::Null),
        category("tab\tname", serde_json::Value::Null),
        category("tv", serde_json::json!("../../../etc")),
        category("tv", serde_json::json!("shows/../../etc")),
        category("tv", serde_json::json!("")),
        category("tv", serde_json::json!("/srv/media/../../etc")),
    ];
    for body in &unsafe_bodies {
        let (status, response) = call(
            client
                .post(format!("{base}/api/config/categories"))
                .bearer_auth(&access)
                .json(body),
        )
        .await;
        assert_eq!(status, 400, "POST {body}: {response}");
        assert_eq!(response["error_kind"], "bad_request");
        let (status, response) = call(
            client
                .put(format!("{base}/api/config/categories/Default"))
                .bearer_auth(&access)
                .json(body),
        )
        .await;
        assert_eq!(status, 400, "PUT {body}: {response}");
    }
    let saved = AppConfig::load(&app.config_path).unwrap();
    assert_eq!(saved.categories.len(), 1);
    assert_eq!(saved.categories[0].name, "Default");
    assert!(saved.categories[0].output_dir.is_none());

    // What enqueue accepts is still accepted: relative subdirectories and
    // absolute roots, once they exist and are writable.
    let movies = app._temp.path().join("media/movies");
    std::fs::create_dir_all(&movies).unwrap();
    std::fs::create_dir_all(app._temp.path().join("complete/shows/tv")).unwrap();
    for body in [
        category("tv", serde_json::json!("shows/tv")),
        category("movies", serde_json::json!(movies)),
    ] {
        let (status, response) = call(
            client
                .post(format!("{base}/api/config/categories"))
                .bearer_auth(&access)
                .json(&body),
        )
        .await;
        assert_eq!(status, 200, "{body}: {response}");
    }
    let output = app
        .state
        .queue_manager
        .output_dir_for("tv", "Some.Job")
        .unwrap();
    assert!(output.ends_with("complete/shows/tv/Some.Job"), "{output:?}");
}

#[tokio::test]
async fn bad_input_on_add_browse_and_rss_download_is_a_client_error() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let base = &app.base_url;

    // Empty URL on add-url is the caller's mistake, not a server fault.
    let (status, body) = call(
        client
            .post(format!("{base}/api/queue/add-url"))
            .bearer_auth(&access)
            .json(&serde_json::json!({"url": ""})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error_kind"], "bad_request");

    // Browsing a path that is missing, or is a file, is a 400.
    let missing = app.config_path.with_file_name("no-such-dir");
    let (status, body) = call(
        client
            .get(format!("{base}/api/browse-directory"))
            .query(&[("path", missing.to_string_lossy().as_ref())])
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error_kind"], "bad_request");
    assert!(
        body["human_readable"]
            .as_str()
            .unwrap()
            .contains("Not a directory")
    );
    let (status, body) = call(
        client
            .get(format!("{base}/api/browse-directory"))
            .query(&[("path", app.config_path.to_string_lossy().as_ref())])
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 400, "{body}");

    // A corrupt archive upload is a 400.
    let part = reqwest::multipart::Part::bytes(b"not a zip".to_vec()).file_name("broken.zip");
    let (status, body) = call(
        client
            .post(format!("{base}/api/queue/add"))
            .bearer_auth(&access)
            .multipart(reqwest::multipart::Form::new().part("file", part)),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error_kind"], "bad_request");

    // A malformed multipart body is a 400.
    let (status, body) = call(
        client
            .post(format!("{base}/api/queue/add"))
            .bearer_auth(&access)
            .header("content-type", "multipart/form-data; boundary=XYZ")
            .body("--XYZ\r\nContent-Disposition: form-data; name=\"file\"\r\n\r\ntruncated"),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error_kind"], "bad_request");

    // Downloading an RSS item that has no NZB URL conflicts with its state.
    app.state
        .queue_manager
        .rss_item_upsert(&nzb_web::nzb_core::models::RssItem {
            id: "no-url".into(),
            feed_name: "feed".into(),
            title: "Item".into(),
            url: None,
            published_at: None,
            first_seen_at: chrono::Utc::now(),
            downloaded: false,
            downloaded_at: None,
            category: None,
            size_bytes: 0,
        })
        .unwrap();
    let (status, body) = call(
        client
            .post(format!("{base}/api/rss/items/no-url/download"))
            .bearer_auth(&access),
    )
    .await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error_kind"], "conflict");
}

/// BUG-80: PUT /api/config/general used to answer `{"status":true}` for
/// fields it silently dropped and for nonsensical values.
#[tokio::test]
async fn general_config_rejects_unknown_fields_and_out_of_range_values() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let url = format!("{}/api/config/general", app.base_url);
    let before = AppConfig::load(&app.config_path).unwrap();

    let rejected = [
        // Unknown / non-editable fields name the offending key.
        (serde_json::json!({"no_such_setting": 1}), "no_such_setting"),
        (serde_json::json!({"log_level": "debug"}), "log_level"),
        (
            serde_json::json!({"abort_hopeless": false}),
            "abort_hopeless",
        ),
        // Out-of-range values.
        (
            serde_json::json!({"max_active_downloads": 99_999}),
            "max_active_downloads",
        ),
        (
            serde_json::json!({"max_post_processing_jobs": 999}),
            "max_post_processing_jobs",
        ),
        (
            serde_json::json!({"max_repair_workers": 999}),
            "max_repair_workers",
        ),
        (
            serde_json::json!({"max_extract_workers": 999}),
            "max_extract_workers",
        ),
        (
            serde_json::json!({"required_completion_pct": 99.0}),
            "required_completion_pct",
        ),
        (
            serde_json::json!({"required_completion_pct": 250.0}),
            "required_completion_pct",
        ),
        (
            serde_json::json!({"article_timeout_secs": 86_400}),
            "article_timeout_secs",
        ),
        (
            serde_json::json!({"max_nested_archive_depth": 11}),
            "max_nested_archive_depth",
        ),
        (serde_json::json!({"direct_unpack": "yes"}), "direct_unpack"),
    ];
    for (payload, field) in rejected {
        let (status, body) = call(client.put(&url).bearer_auth(&access).json(&payload)).await;
        assert_eq!(status, 400, "{payload} -> {body}");
        assert_eq!(body["error_kind"], "bad_request", "{payload} -> {body}");
        assert!(
            body["human_readable"]
                .as_str()
                .unwrap_or("")
                .contains(field),
            "{payload}: error should name `{field}`: {body}"
        );
    }

    // A rejected request must not apply any part of itself: the valid
    // `direct_unpack` change is discarded along with the out-of-range value.
    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .json(&serde_json::json!({"direct_unpack": false, "max_active_downloads": 99_999})),
    )
    .await;
    assert_eq!(status, 400, "{body}");

    let after = AppConfig::load(&app.config_path).unwrap();
    assert_eq!(
        serde_json::to_value(&after.general).unwrap(),
        serde_json::to_value(&before.general).unwrap(),
        "rejected updates must not change the saved config"
    );
    assert_eq!(app.state.queue_manager.get_max_active_downloads(), 1);
}

/// BUG-80: settings that previously had no API path can now be edited, and
/// the documented sentinel values (0 = unlimited / no timeout / outer
/// archive only) are accepted.
#[tokio::test]
async fn general_config_persists_previously_unreachable_settings() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let url = format!("{}/api/config/general", app.base_url);

    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .json(&serde_json::json!({
                "required_completion_pct": 150.0,
                "article_timeout_secs": 0,
                "max_nested_archive_depth": 0,
                "direct_unpack": false,
                "early_failure_check": false,
                // Dead setting: accepted for old clients, never stored.
                "cache_size": 16 * 1024 * 1024,
                "max_active_downloads": 0,
                "max_post_processing_jobs": 64,
                "max_repair_workers": 2,
                "max_extract_workers": 3,
            })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], true);

    for general in [
        AppConfig::load(&app.config_path).unwrap().general,
        app.state.config().general.clone(),
    ] {
        assert_eq!(general.required_completion_pct, 150.0);
        assert_eq!(general.article_timeout_secs, 0);
        assert_eq!(general.max_nested_archive_depth, 0);
        assert!(!general.direct_unpack);
        assert!(!general.early_failure_check);
        assert_eq!(general.cache_size, AppConfig::default().general.cache_size);
        assert_eq!(general.max_active_downloads, 0);
        assert_eq!(general.max_post_processing_jobs, 64);
        assert_eq!(general.max_repair_workers, 2);
        assert_eq!(general.max_extract_workers, 3);
    }
    assert_eq!(app.state.queue_manager.get_max_active_downloads(), 0);

    // The dedicated endpoint shares the same bound.
    let (status, body) = call(
        client
            .put(format!("{}/api/config/max-active-downloads", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({"max_active_downloads": 99_999})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(app.state.queue_manager.get_max_active_downloads(), 0);
}

/// WI-2079: a changed download directory is checked inside the process's
/// filesystem before it is saved: a missing one is refused and never created,
/// a writable one is saved and used for new jobs at once.
#[tokio::test]
async fn general_config_validates_download_directories_and_applies_them_to_new_jobs() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let url = format!("{}/api/config/general", app.base_url);
    let before = AppConfig::load(&app.config_path).unwrap();

    let missing = app._temp.path().join("not-mounted");
    for field in ["complete_dir", "incomplete_dir"] {
        let (status, body) = call(
            client
                .put(&url)
                .bearer_auth(&access)
                .json(&serde_json::json!({ field: missing })),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        let message = body["human_readable"].as_str().unwrap_or("");
        assert!(message.contains(field), "{body}");
        assert!(message.contains("does not exist"), "{body}");
        assert!(!missing.exists(), "the directory must never be created");
    }
    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .json(&serde_json::json!({"complete_dir": "relative/dir"})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(
        serde_json::to_value(&AppConfig::load(&app.config_path).unwrap().general).unwrap(),
        serde_json::to_value(&before.general).unwrap(),
    );

    // A missing category folder is refused the same way.
    let (status, body) = call(
        client
            .post(format!("{}/api/config/categories", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({"name": "tv", "output_dir": missing, "post_processing": 3})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["human_readable"]
            .as_str()
            .unwrap()
            .contains("output_dir")
    );

    let complete = app._temp.path().join("new-complete");
    let incomplete = app._temp.path().join("new-incomplete");
    std::fs::create_dir_all(&complete).unwrap();
    std::fs::create_dir_all(&incomplete).unwrap();
    let old_output = app
        .state
        .queue_manager
        .output_dir_for("Default", "Old.Job")
        .unwrap();
    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .json(&serde_json::json!({"complete_dir": complete, "incomplete_dir": incomplete})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    // Directories apply live, so they are not waiting for a restart.
    assert_eq!(body["restart_required"], serde_json::json!([]), "{body}");
    let saved = AppConfig::load(&app.config_path).unwrap().general;
    assert_eq!(saved.complete_dir, complete);
    assert_eq!(saved.incomplete_dir, incomplete);
    assert_eq!(app.state.queue_manager.complete_dir(), complete);
    assert_eq!(app.state.queue_manager.incomplete_dir(), incomplete);
    let new_output = app
        .state
        .queue_manager
        .output_dir_for("Default", "New.Job")
        .unwrap();
    assert!(new_output.starts_with(&complete), "{new_output:?}");
    assert!(!old_output.starts_with(&complete), "{old_output:?}");
    // The probe file is cleaned up.
    assert_eq!(std::fs::read_dir(&complete).unwrap().count(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn general_config_refuses_a_read_only_download_directory() {
    use std::os::unix::fs::PermissionsExt;
    // Root ignores directory permissions, so the check cannot fail there.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let read_only = app._temp.path().join("read-only");
    std::fs::create_dir_all(&read_only).unwrap();
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (status, body) = call(
        client
            .put(format!("{}/api/config/general", app.base_url))
            .bearer_auth(&access)
            .json(&serde_json::json!({"complete_dir": read_only})),
    )
    .await;
    std::fs::set_permissions(&read_only, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(status, 400, "{body}");
    let message = body["human_readable"].as_str().unwrap_or("");
    assert!(message.contains("not writable by uid"), "{body}");
}

/// WI-2079: network settings are saved, flagged as waiting for a restart,
/// and listed by the restart-pending endpoint until the process restarts.
#[tokio::test]
async fn network_settings_are_saved_and_flagged_restart_required() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let pending_url = format!("{}/api/config/restart-pending", app.base_url);
    let (status, body) = call(client.get(&pending_url).bearer_auth(&access)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["restart_required"], serde_json::json!([]));

    let url = format!("{}/api/config/general", app.base_url);
    for (payload, field) in [
        (serde_json::json!({"port": 0}), "port"),
        (
            serde_json::json!({"listen_addr": "not an ip"}),
            "listen_addr",
        ),
    ] {
        let (status, body) = call(
            client
                .put(&url)
                .bearer_auth(&access)
                .header("X-Confirm-Password", "password")
                .json(&payload),
        )
        .await;
        assert_eq!(status, 400, "{body}");
        assert!(body["human_readable"].as_str().unwrap().contains(field));
    }

    let (status, body) = call(client
        .put(&url)
        .bearer_auth(&access)
        .header("X-Confirm-Password", "password")
        .json(
        &serde_json::json!({"port": 9191, "listen_addr": "127.0.0.1", "par2_defer_volumes": false}),
    ))
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["restart_required"],
        serde_json::json!(["general.listen_addr", "general.port"])
    );
    let saved = AppConfig::load(&app.config_path).unwrap();
    assert_eq!(saved.general.port, 9191);
    assert_eq!(saved.general.listen_addr, "127.0.0.1");
    assert!(!saved.par2.defer_volumes);
    let (_, body) = call(client.get(&pending_url).bearer_auth(&access)).await;
    assert_eq!(
        body["restart_required"],
        serde_json::json!(["general.listen_addr", "general.port"])
    );

    // Saving the startup values again clears the notice.
    let default = AppConfig::default().general;
    let (_, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password")
            .json(&serde_json::json!({
                "port": default.port,
                "listen_addr": default.listen_addr,
                "confirm_exposure": true
            })),
    )
    .await;
    assert_eq!(body["restart_required"], serde_json::json!([]));
}

/// WI-2499: a non-loopback bind needs web login and an explicit confirmation.
/// Loopback and port changes are accepted and wait for a restart.
#[tokio::test]
async fn bind_change_refuses_exposure_without_auth_or_confirmation() {
    let client = reqwest::Client::new();

    // The protected router is closed until a login exists, so drop the
    // account after the session is issued and then attempt the bind change.
    let open = start_app_with(true, |config| {
        config.general.listen_addr = "127.0.0.1".into();
    })
    .await;
    let (access, _) = login(&open, &client).await;
    open.state.credential_store.clear_for_test();
    let (status, body) = call(
        client
            .put(format!("{}/api/config/general", open.base_url))
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password")
            .json(&serde_json::json!({
                "listen_addr": "0.0.0.0",
                "confirm_exposure": true
            })),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["human_readable"]
            .as_str()
            .unwrap_or("")
            .contains("web login is disabled"),
        "{body}"
    );
    assert_eq!(open.state.config().general.listen_addr, "127.0.0.1");

    let app = start_app_with(true, |config| {
        config.general.listen_addr = "127.0.0.1".into();
    })
    .await;
    let (access, _) = login(&app, &client).await;
    let url = format!("{}/api/config/general", app.base_url);
    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password")
            .json(&serde_json::json!({"listen_addr": "0.0.0.0"})),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(
        body["human_readable"]
            .as_str()
            .unwrap_or("")
            .contains("confirm_exposure"),
        "{body}"
    );
    assert_eq!(app.state.config().general.listen_addr, "127.0.0.1");

    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password")
            .json(&serde_json::json!({
                "listen_addr": "0.0.0.0",
                "confirm_exposure": true
            })),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], true);
    assert!(
        body["restart_required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "general.listen_addr"),
        "{body}"
    );
    assert_eq!(app.state.config().general.listen_addr, "0.0.0.0");

    let (status, body) = call(
        client
            .put(&url)
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password")
            .json(&serde_json::json!({"listen_addr": "::1", "port": 9090})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(
        body["restart_required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|key| key == "general.listen_addr"),
        "{body}"
    );
    assert_eq!(app.state.config().general.listen_addr, "::1");
    assert_eq!(app.state.config().general.port, 9090);
}

fn optional_login(config: &mut AppConfig) {
    config.general.auth_method = nzb_web::nzb_core::config::WebAuthMethod::Optional;
}

async fn status_of(request: reqwest::RequestBuilder) -> u16 {
    request.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn optional_login_opens_the_api_only_while_no_password_is_set() {
    let client = reqwest::Client::new();
    let queue = |app: &ContractApp| client.get(format!("{}/api/queue", app.base_url));

    // Default: missing credentials still close everything but setup.
    let app = start_app(false).await;
    assert_eq!(status_of(queue(&app)).await, 401);

    let app = start_app_with(false, optional_login).await;
    assert_eq!(status_of(queue(&app)).await, 200);
    let auth: serde_json::Value = client
        .get(format!("{}/api/auth/status", app.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auth["login_required"], false);
    assert_eq!(auth["setup_required"], false);
    // A leftover token or a proxy's own Basic credentials do not matter.
    assert_eq!(status_of(queue(&app).bearer_auth("stale")).await, 200);
    assert_eq!(
        status_of(queue(&app).basic_auth("proxy", Some("x"))).await,
        200
    );
    // Not local, or under an unknown host name.
    let forwarded = queue(&app).header("X-Forwarded-For", "203.0.113.1");
    let denied = forwarded.send().await.unwrap();
    assert_eq!(denied.status(), 403);
    let denied: serde_json::Value = denied.json().await.unwrap();
    assert_eq!(denied["error_kind"], "access_denied");
    assert_eq!(
        status_of(queue(&app).header("Host", "evil.example")).await,
        403
    );
    for path in ["auth/status", "setup/status"] {
        let request = client
            .get(format!("{}/api/{path}", app.base_url))
            .header("X-Forwarded-For", "203.0.113.1");
        assert_eq!(status_of(request).await, 403, "{path}");
    }
    // Writes: a foreign page is refused; sensitive ones need no password.
    let write = |origin: bool, ours: bool| {
        let mut request = client
            .put(format!("{}/api/config/general", app.base_url))
            .json(&serde_json::json!({"port": 9191}));
        if origin {
            request = request.header("Origin", "http://evil.example");
        }
        if ours {
            request = request.header("X-Requested-With", "rustnzb");
        }
        status_of(request)
    };
    assert_eq!(write(true, false).await, 403);
    assert_eq!(write(true, true).await, 200);
    assert_eq!(write(false, false).await, 200);

    // Setting a password closes it again.
    let setup = client
        .post(format!("{}/api/auth/setup", app.base_url))
        .json(&serde_json::json!({"username": "admin", "password": "password"}));
    assert_eq!(status_of(setup).await, 200);
    assert_eq!(status_of(queue(&app)).await, 401);
}

#[tokio::test]
async fn optional_login_with_a_password_follows_the_exposure_level() {
    let client = reqwest::Client::new();
    let app = start_app_with(true, |config| {
        optional_login(config);
        config.general.inet_exposure = 5;
    })
    .await;
    let queue = client.get(format!("{}/api/queue", app.base_url));
    let external = |request: &reqwest::RequestBuilder| {
        request
            .try_clone()
            .unwrap()
            .header("X-Forwarded-For", "203.0.113.1")
    };
    assert_eq!(status_of(external(&queue)).await, 401);
    assert_eq!(
        status_of(external(&queue).basic_auth("admin", Some("password"))).await,
        200
    );
    assert_eq!(status_of(queue).await, 200);

    // A non-local client gets no closer to the UI by naming an API key.
    let app = start_app_with(false, |config| {
        optional_login(config);
        config.general.inet_exposure = 3;
    })
    .await;
    let queue = client.get(format!("{}/api/queue", app.base_url));
    assert_eq!(
        status_of(external(&queue).header("X-Api-Key", "any")).await,
        403
    );
}

#[tokio::test]
async fn optional_login_leaves_the_sabnzbd_api_key_and_corrupt_credentials_closed() {
    let client = reqwest::Client::new();
    let app = start_app_with(false, |config| {
        optional_login(config);
        config.general.api_key = Some("sab-key".into());
    })
    .await;
    let refused: serde_json::Value = client
        .get(format!("{}/api?mode=queue&output=json", app.base_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused["status"], false, "{refused}");

    // An API key still cannot make a sensitive write.
    let response = client
        .put(format!("{}/api/config/general", app.base_url))
        .header("X-Api-Key", "sab-key")
        .json(&serde_json::json!({"port": 9191}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error_kind"], "step_up_forbidden");
    // Neither does a wrong key fall through to open access.
    let wrong = client
        .get(format!("{}/api/queue", app.base_url))
        .header("X-Api-Key", "wrong");
    assert_eq!(status_of(wrong).await, 401);

    // A damaged credentials.json is not "no password".
    let app = start_app_seeded(false, optional_login, Some("{broken")).await;
    let queue = client.get(format!("{}/api/queue", app.base_url));
    assert_eq!(status_of(queue).await, 401);
}

#[tokio::test]
async fn optional_login_still_asks_a_session_for_the_password() {
    let client = reqwest::Client::new();
    let app = start_app_with(true, optional_login).await;
    let login: serde_json::Value = client
        .post(format!("{}/api/auth/login", app.base_url))
        .json(&serde_json::json!({"username": "admin", "password": "password"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = login["access_token"].as_str().unwrap();
    let write = |confirm: Option<&str>| {
        let mut request = client
            .put(format!("{}/api/config/general", app.base_url))
            .bearer_auth(token)
            .json(&serde_json::json!({"port": 9191}));
        if let Some(password) = confirm {
            request = request.header("X-Confirm-Password", password);
        }
        request.send()
    };
    let refused = write(None).await.unwrap();
    assert_eq!(refused.status(), 403);
    let body: serde_json::Value = refused.json().await.unwrap();
    assert_eq!(body["error_kind"], "step_up_required");
    assert_eq!(write(Some("password")).await.unwrap().status(), 200);
}

#[tokio::test]
async fn optional_login_checks_the_host_before_waiving_a_set_login() {
    // DNS rebinding: a foreign page reaches the API from a local browser.
    let client = reqwest::Client::new();
    let app = start_app_with(true, |config| {
        optional_login(config);
        config.general.inet_exposure = 5;
        config.general.host_whitelist = vec!["nzb.example.com".into()];
    })
    .await;
    let queue = |host: &'static str| {
        client
            .get(format!("{}/api/queue", app.base_url))
            .header("Host", host)
    };
    assert_eq!(status_of(queue("evil.example")).await, 401);
    let auth: serde_json::Value = client
        .get(format!("{}/api/auth/status", app.base_url))
        .header("Host", "evil.example")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(auth["login_required"], true);
    assert_eq!(status_of(queue("nzb.example.com")).await, 200);
    assert_eq!(status_of(queue("localhost")).await, 200);
}

/// Fetches the effective-config ETag that `PATCH /api/config` needs.
async fn effective_etag(
    client: &reqwest::Client,
    app: &ContractApp,
    bearer: Option<&str>,
) -> String {
    let mut request = client.get(format!("{}/api/config/effective", app.base_url));
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get(reqwest::header::ETAG)
        .expect("ETag")
        .to_str()
        .unwrap()
        .to_string()
}

/// `PATCH /api/config` with a registry-sensitive key.
fn patch_sensitive(
    client: &reqwest::Client,
    app: &ContractApp,
    tag: &str,
) -> reqwest::RequestBuilder {
    client
        .patch(format!("{}/api/config", app.base_url))
        .header(reqwest::header::IF_MATCH, tag)
        .json(&serde_json::json!({
            "settings": { "general.local_import_dir": "/tmp/rn-patch-import" }
        }))
}

#[tokio::test]
async fn patch_config_sensitive_key_needs_no_password_while_login_is_off() {
    // No credentials stored, login optional: there is no password to confirm,
    // so a sensitive key is saved without `X-Confirm-Password`.
    let client = reqwest::Client::new();
    let app = start_app_with(false, optional_login).await;
    let tag = effective_etag(&client, &app, None).await;
    let (status, body) = call(patch_sensitive(&client, &app, &tag)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["applied"][0], "general.local_import_dir", "{body}");
    assert_eq!(
        app.state.config().general.local_import_dir.as_deref(),
        Some(std::path::Path::new("/tmp/rn-patch-import"))
    );
}

#[tokio::test]
async fn patch_config_wrong_confirm_password_is_refused_and_throttled() {
    let app = start_app(true).await;
    let client = client_from([127, 0, 0, 1]);
    let (access, _) = login(&app, &client).await;
    let tag = effective_etag(&client, &app, Some(&access)).await;
    let before = app.state.config().general.local_import_dir.clone();
    for expected in 1..=2 {
        let (status, body) = call(
            patch_sensitive(&client, &app, &tag)
                .bearer_auth(&access)
                .header("X-Confirm-Password", "wrong"),
        )
        .await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(body["error_kind"], "step_up_required", "{body}");
        assert_eq!(failures(&app, [127, 0, 0, 1]), expected);
    }
    assert_eq!(app.state.config().general.local_import_dir, before);
    // The right password is accepted and clears the count.
    let (status, body) = call(
        patch_sensitive(&client, &app, &tag)
            .bearer_auth(&access)
            .header("X-Confirm-Password", "password"),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(failures(&app, [127, 0, 0, 1]), 0);
}

#[tokio::test]
async fn patch_config_non_sensitive_key_needs_no_step_up() {
    let app = start_app(true).await;
    let client = reqwest::Client::new();
    let (access, _) = login(&app, &client).await;
    let tag = effective_etag(&client, &app, Some(&access)).await;
    let (status, body) = call(
        client
            .patch(format!("{}/api/config", app.base_url))
            .bearer_auth(&access)
            .header(reqwest::header::IF_MATCH, &tag)
            .json(&serde_json::json!({"settings": {"general.history_retention": 7}})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["applied"][0], "general.history_retention", "{body}");
}

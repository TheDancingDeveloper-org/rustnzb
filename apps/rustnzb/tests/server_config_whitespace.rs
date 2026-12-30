//! Whitespace around a server's password or `proxy_url` must not change what
//! "blank" and "masked" mean, on save or on a connection test (#437).

mod support;

use nzb_nntp::testutil::{MockConfig, MockNntpServer};
use nzb_web::nzb_core::config::{AppConfig, ServerConfig};
use support::TestApp;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PROXY_URL: &str = "socks5://proxyuser:proxypass@127.0.0.1:1080";
const PADDED_MASKED_PROXY_URL: &str = " socks5://********@127.0.0.1:1080 ";

fn stored_server(password: &str, proxy_url: Option<&str>) -> ServerConfig {
    let mut server = ServerConfig::new("srv", "news.example.test");
    server.name = "Primary".into();
    server.username = Some("user".into());
    server.password = Some(password.into());
    server.proxy_url = proxy_url.map(Into::into);
    server
}

/// A running app holding `server`, and a client signed in to it.
async fn app_with(server: ServerConfig) -> (TestApp, reqwest::Client) {
    let app = support::start_test_server(vec![server]).await;
    let setup = reqwest::Client::new()
        .post(format!("{}/api/auth/setup", app.base_url))
        .json(&serde_json::json!({"username":"owner","password":"secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), reqwest::StatusCode::OK);
    let tokens: serde_json::Value = setup.json().await.unwrap();
    let access = tokens["access_token"].as_str().unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        format!("Bearer {access}").parse().unwrap(),
    );
    let client = reqwest::Client::builder()
        .default_headers(headers)
        .build()
        .unwrap();
    (app, client)
}

async fn update(app: &TestApp, client: &reqwest::Client, patch: serde_json::Value) {
    let response = client
        .put(format!("{}/api/config/servers/srv", app.base_url))
        .json(&patch)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK, "{patch}");
}

/// The server as held in memory and as reloaded from `config.toml`.
fn saved_servers(app: &TestApp) -> [(&'static str, ServerConfig); 2] {
    [
        ("memory", app.state.config().servers[0].clone()),
        (
            "config.toml",
            AppConfig::load(&app.config_path).unwrap().servers[0].clone(),
        ),
    ]
}

fn assert_saved_password(app: &TestApp, expected: Option<&str>, context: &str) {
    for (place, server) in saved_servers(app) {
        assert_eq!(server.password.as_deref(), expected, "{context} in {place}");
    }
}

fn assert_saved_proxy_url(app: &TestApp, expected: &str) {
    for (place, server) in saved_servers(app) {
        assert_eq!(server.proxy_url.as_deref(), Some(expected), "in {place}");
    }
}

#[tokio::test]
async fn update_with_blank_password_keeps_the_stored_one() {
    let (app, client) = app_with(stored_server("secret", None)).await;
    update(&app, &client, serde_json::json!({"password": "   "})).await;
    assert_saved_password(&app, Some("secret"), "blank");
}

#[tokio::test]
async fn update_with_padded_mask_keeps_the_stored_password() {
    let (app, client) = app_with(stored_server("secret", None)).await;
    update(&app, &client, serde_json::json!({"password": " ******** "})).await;
    assert_saved_password(&app, Some("secret"), "padded mask");
}

#[tokio::test]
async fn update_with_padded_masked_proxy_url_keeps_the_proxy_credentials() {
    let (app, client) = app_with(stored_server("secret", Some(PROXY_URL))).await;
    update(
        &app,
        &client,
        serde_json::json!({"proxy_url": PADDED_MASKED_PROXY_URL}),
    )
    .await;
    assert_saved_proxy_url(&app, PROXY_URL);
}

/// A hand-edited `config.toml` can hold padding, which the masked form the
/// API returns then carries too.
#[tokio::test]
async fn update_keeps_the_credentials_of_a_padded_stored_proxy_url() {
    let (app, client) = app_with(stored_server("secret", Some(&format!(" {PROXY_URL} ")))).await;
    update(
        &app,
        &client,
        serde_json::json!({"proxy_url": PADDED_MASKED_PROXY_URL}),
    )
    .await;
    assert_saved_proxy_url(&app, PROXY_URL);
}

#[tokio::test]
async fn update_still_clears_on_null_and_trims_a_new_password() {
    let (app, client) = app_with(stored_server("secret", None)).await;
    update(&app, &client, serde_json::json!({"password": " new "})).await;
    assert_saved_password(&app, Some("new"), "new password");
    update(&app, &client, serde_json::json!({"password": null})).await;
    assert_saved_password(&app, None, "null");
}

async fn nntp_server(password: &str) -> MockNntpServer {
    MockNntpServer::start(MockConfig {
        auth_required: true,
        valid_credentials: Some(("user".into(), password.into())),
        ..MockConfig::default()
    })
    .await
}

fn reachable_server(port: u16, password: &str) -> ServerConfig {
    let mut server = nzb_nntp::testutil::test_config_with_auth(port, "user", password);
    server.id = "srv".into();
    server
}

async fn test_inline(
    app: &TestApp,
    client: &reqwest::Client,
    server: &ServerConfig,
) -> serde_json::Value {
    let response = client
        .post(format!("{}/api/config/servers/test-config", app.base_url))
        .json(server)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    response.json().await.unwrap()
}

#[tokio::test]
async fn inline_test_uses_the_stored_password_for_blank_or_padded_mask() {
    let nntp = nntp_server("secret").await;
    let (app, client) = app_with(reachable_server(nntp.port(), "secret")).await;
    for password in ["   ", " ******** "] {
        let result = test_inline(&app, &client, &reachable_server(nntp.port(), password)).await;
        assert_eq!(result["success"], true, "{password:?}: {result}");
    }
}

/// A server that is not saved yet has no password to fall back on, so a padded
/// mask is dropped rather than sent to the news server.
#[tokio::test]
async fn inline_test_of_a_new_server_never_sends_a_padded_mask() {
    let nntp = nntp_server("********").await;
    let (app, client) = app_with(stored_server("secret", None)).await;
    let mut server = reachable_server(nntp.port(), " ******** ");
    server.id = "not-saved".into();
    let result = test_inline(&app, &client, &server).await;
    assert_eq!(result["success"], false, "{result}");
}

/// Accept one SOCKS5 connection that authenticates as `proxyuser:proxypass`
/// and relay it to the loopback `target` port.
async fn relay_socks5(mut client: TcpStream, target: u16) -> std::io::Result<()> {
    let mut head = [0; 2];
    client.read_exact(&mut head).await?;
    client
        .read_exact(&mut vec![0; usize::from(head[1])])
        .await?;
    client.write_all(&[5, 2]).await?; // username/password

    client.read_exact(&mut head).await?;
    let mut user = vec![0; usize::from(head[1])];
    client.read_exact(&mut user).await?;
    let mut pass = vec![0; usize::from(client.read_u8().await?)];
    client.read_exact(&mut pass).await?;
    let accepted = user == b"proxyuser" && pass == b"proxypass";
    client.write_all(&[1, u8::from(!accepted)]).await?;
    if !accepted {
        return Ok(());
    }

    // CONNECT to an IPv4 address: header, address and port.
    client.read_exact(&mut [0; 10]).await?;
    let mut upstream = TcpStream::connect(("127.0.0.1", target)).await?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

#[tokio::test]
async fn inline_test_uses_the_stored_proxy_credentials_for_a_padded_mask() {
    let nntp = nntp_server("secret").await;
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    let target = nntp.port();
    let relay = tokio::spawn(async move {
        loop {
            let (client, _) = proxy.accept().await.unwrap();
            tokio::spawn(relay_socks5(client, target));
        }
    });

    let mut stored = reachable_server(nntp.port(), "secret");
    stored.proxy_url = Some(format!(
        "socks5://proxyuser:proxypass@127.0.0.1:{proxy_port}"
    ));
    let (app, client) = app_with(stored.clone()).await;
    let mut submitted = stored;
    submitted.proxy_url = Some(format!(" socks5://********@127.0.0.1:{proxy_port} "));
    let result = test_inline(&app, &client, &submitted).await;
    assert_eq!(result["success"], true, "{result}");
    relay.abort();
}

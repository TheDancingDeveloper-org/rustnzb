use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::nzb_core::config::AppConfig;
use crate::nzb_core::overrides::OverrideSet;
use arc_swap::ArcSwap;
use parking_lot::Mutex;

use crate::auth::{CredentialStore, TokenStore};
use crate::log_buffer::LogBuffer;
use crate::path_policy::{ConfigPathPolicy, PathPolicyError, PathWarning};
use crate::queue_manager::QueueManager;
use crate::step_up::StepUpStore;

/// Writes the file layer to disk. Production uses [`AppConfig::save`]; tests
/// replace it to stand in for a slow or failing disk.
type SaveConfig = Arc<dyn Fn(&AppConfig, &Path) -> anyhow::Result<()> + Send + Sync>;

/// The running side of the configuration: what a committed change is applied
/// to. Passed to the `apply` step of [`AppState::update_config_and_apply`].
#[derive(Clone)]
pub struct LiveConfig {
    config: Arc<ArcSwap<AppConfig>>,
    queue_manager: Arc<QueueManager>,
    server_apply: Arc<Mutex<()>>,
    /// Runs between reading the committed server list and applying it.
    #[cfg(test)]
    server_apply_hook: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl LiveConfig {
    /// The latest committed effective configuration.
    pub fn config(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    pub fn queue_manager(&self) -> &Arc<QueueManager> {
        &self.queue_manager
    }

    /// Point downloads at the latest committed server list.
    ///
    /// The list is read and applied under one lock, so a caller holding an
    /// older list cannot apply it after a newer one. Every server change goes
    /// through here.
    pub fn apply_servers(&self) {
        let _apply = self.server_apply.lock();
        let servers = self.config().servers.clone();
        #[cfg(test)]
        if let Some(hook) = &self.server_apply_hook {
            hook();
        }
        self.queue_manager.update_servers(servers);
    }
}

/// Everything one config update needs, owned, so the update can outlive the
/// request that started it.
struct ConfigCommitter {
    file: Arc<ArcSwap<AppConfig>>,
    overrides: OverrideSet,
    path_policy: ConfigPathPolicy,
    config_path: PathBuf,
    save: SaveConfig,
    rss_monitor_wake: Arc<tokio::sync::Notify>,
    live: LiveConfig,
}

impl ConfigCommitter {
    /// Edit a copy of the file layer, save it, publish it and apply it. The
    /// caller holds the config write lock. Nothing is published or applied if
    /// the edit, the path policy or the save fails.
    fn run<R, E, T>(
        &self,
        edit: impl FnOnce(&mut AppConfig) -> Result<R, E>,
        apply: impl FnOnce(&LiveConfig, R) -> T,
    ) -> Result<T, E>
    where
        E: From<anyhow::Error> + From<PathPolicyError>,
    {
        let current = self.file.load_full();
        let mut next = (*current).clone();
        let result = edit(&mut next)?;
        // Overridden keys keep their file value: a save never persists an
        // override, whichever handler built `next`.
        self.overrides.keep_file_values(&mut next, &current);
        self.path_policy.validate_update(&current, &next)?;
        (self.save)(&next, &self.config_path)?;

        let effective = Arc::new(self.overrides.overlay(&next));
        self.file.store(Arc::new(next));
        self.live.config.store(effective);
        self.rss_monitor_wake.notify_one();
        Ok(apply(&self.live, result))
    }
}

/// Wait for a config update task, passing its panic on to the caller.
async fn join_update<T, E: From<anyhow::Error>>(
    task: tokio::task::JoinHandle<Result<T, E>>,
) -> Result<T, E> {
    match task.await {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => Err(E::from(
            anyhow::Error::new(error).context("the settings update was interrupted"),
        )),
    }
}

/// Shared application state, accessible from all HTTP handlers.
///
/// Two configurations are kept. `config` is the effective one, what the rest
/// of the process reads: the file layer with the overrides applied. The file
/// layer is what is on disk, and it is the only thing that is saved. An
/// override therefore never reaches `config.toml`.
pub struct AppState {
    /// Effective configuration, published after every committed change.
    pub config: Arc<ArcSwap<AppConfig>>,
    pub config_path: PathBuf,
    pub queue_manager: Arc<QueueManager>,
    pub log_buffer: LogBuffer,
    pub token_store: Arc<TokenStore>,
    pub credential_store: Arc<CredentialStore>,
    /// Recent password confirmations for sensitive settings.
    pub step_up: Arc<StepUpStore>,
    /// Set once shutdown begins, so `/api/ready` stops reporting ready while
    /// the process drains and a load balancer can stop routing to it.
    pub shutting_down: std::sync::atomic::AtomicBool,
    /// When the application state was created at startup; the basis for the
    /// SABnzbd-compatible `uptime`.
    pub started_at: std::time::Instant,
    /// The file layer as last saved. Reading it never waits for a save.
    file: Arc<ArcSwap<AppConfig>>,
    /// Serialises config writers: held from reading the file layer until the
    /// change is saved, published and applied. Waiting for it does not block
    /// an async worker, so one save stuck on a hung disk holds one blocking
    /// thread however many others are queued behind it.
    config_write: Arc<tokio::sync::Mutex<()>>,
    save_config: SaveConfig,
    /// See [`LiveConfig::apply_servers`].
    server_apply: Arc<Mutex<()>>,
    #[cfg(test)]
    server_apply_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Overrides from CLI, environment and desktop, applied over `file`.
    overrides: OverrideSet,
    config_managed: bool,
    /// Signalled after every committed config change so the RSS monitor
    /// re-reads its feeds at once instead of finishing its current sleep.
    /// Single consumer: `notify_one` stores a permit if the monitor is busy.
    pub rss_monitor_wake: Arc<tokio::sync::Notify>,
    /// Signalled after a committed change to the download schedule, so the
    /// schedule monitor applies it at once instead of at the next minute
    /// boundary.
    pub schedule_wake: Arc<tokio::sync::Notify>,
    /// The effective configuration this process started with. Settings read
    /// only at startup are compared against it to tell the operator a
    /// restart is pending.
    startup_config: Arc<AppConfig>,
    path_policy: ConfigPathPolicy,
}

impl AppState {
    pub fn new(
        config: Arc<ArcSwap<AppConfig>>,
        config_path: PathBuf,
        queue_manager: Arc<QueueManager>,
        log_buffer: LogBuffer,
        token_store: Arc<TokenStore>,
        credential_store: Arc<CredentialStore>,
    ) -> Self {
        let file = (*config.load_full()).clone();
        let startup_config = config.load_full();
        let step_up_ttl = startup_config.general.step_up_ttl_secs;
        Self {
            config,
            config_path,
            queue_manager,
            log_buffer,
            token_store,
            credential_store,
            step_up: Arc::new(StepUpStore::new(std::time::Duration::from_secs(
                step_up_ttl,
            ))),
            shutting_down: std::sync::atomic::AtomicBool::new(false),
            started_at: std::time::Instant::now(),
            file: Arc::new(ArcSwap::from_pointee(file)),
            config_write: Arc::new(tokio::sync::Mutex::new(())),
            save_config: Arc::new(|config: &AppConfig, path: &Path| config.save(path)),
            server_apply: Arc::new(Mutex::new(())),
            #[cfg(test)]
            server_apply_hook: None,
            overrides: OverrideSet::default(),
            config_managed: false,
            rss_monitor_wake: Arc::new(tokio::sync::Notify::new()),
            schedule_wake: Arc::new(tokio::sync::Notify::new()),
            startup_config,
            path_policy: ConfigPathPolicy::from_env(),
        }
    }

    /// Set the file layer and the overrides that apply over it. `config` is
    /// recomputed from them, so it becomes the effective configuration.
    pub fn with_overrides(mut self, file: AppConfig, overrides: OverrideSet) -> Self {
        let effective = Arc::new(overrides.overlay(&file));
        self.startup_config = effective.clone();
        self.config.store(effective.clone());
        self.file = Arc::new(ArcSwap::from_pointee(file));
        self.overrides = overrides;
        for warning in self.path_policy.warnings(&effective) {
            tracing::warn!(field = %warning.field, path = %warning.path, error = %warning.message, "configured path is outside the allowed roots");
        }
        self
    }

    pub fn path_warnings(&self) -> Vec<PathWarning> {
        self.path_policy.warnings(&self.config())
    }

    pub fn validate_browse_path(&self, path: &std::path::Path) -> Result<PathBuf, PathPolicyError> {
        self.path_policy.validate_browse_path(path)
    }

    /// Get current config snapshot.
    pub fn config(&self) -> Arc<AppConfig> {
        self.config.load_full()
    }

    /// The file layer, without CLI or environment overrides. Never waits for
    /// a save in progress; it returns the last committed one.
    pub fn file_config(&self) -> AppConfig {
        (**self.file.load()).clone()
    }

    /// Overrides from CLI, environment and desktop.
    pub fn overrides(&self) -> &OverrideSet {
        &self.overrides
    }

    pub fn config_managed(&self) -> bool {
        self.config_managed
    }

    /// Mark the process as configuration-managed. Every registry write is
    /// then refused. Pause and resume stay available.
    pub fn set_config_managed(mut self, managed: bool) -> Self {
        self.config_managed = managed;
        self
    }

    /// Replace the allowed-roots policy. Tests use this; production reads
    /// `RUSTNZB_ALLOWED_ROOTS` once at startup.
    #[cfg(test)]
    pub(crate) fn with_path_policy_for_test(mut self, policy: ConfigPathPolicy) -> Self {
        self.path_policy = policy;
        self
    }

    /// Rebuild this state with extra overrides so tests can hit the
    /// locked-key path. Production overrides are fixed at startup.
    #[cfg(test)]
    pub(crate) fn with_extra_overrides_for_test(self, extra: OverrideSet) -> Self {
        let mut overrides = self.overrides.clone();
        for entry in extra.iter() {
            overrides.set(entry.value.clone(), entry.source.clone());
        }
        let file = self.file_config();
        self.with_overrides(file, overrides)
    }

    /// The effective configuration the process started with.
    pub fn startup_config(&self) -> Arc<AppConfig> {
        self.startup_config.clone()
    }

    fn live(&self) -> LiveConfig {
        LiveConfig {
            config: self.config.clone(),
            queue_manager: self.queue_manager.clone(),
            server_apply: self.server_apply.clone(),
            #[cfg(test)]
            server_apply_hook: self.server_apply_hook.clone(),
        }
    }

    /// Point downloads at the latest committed server list. See
    /// [`LiveConfig::apply_servers`].
    pub fn apply_committed_servers(&self) {
        self.live().apply_servers();
    }

    /// Replace the whole config in memory and on disk.
    ///
    /// This is a blind write: anything another writer changed since `config`
    /// was read is lost. Handlers that modify part of the config must use
    /// [`AppState::update_config_with`] instead.
    pub async fn update_config(&self, config: AppConfig) -> anyhow::Result<()> {
        self.update_config_with(move |current| {
            *current = config;
            Ok::<_, anyhow::Error>(())
        })
        .await
    }

    /// Atomically read, modify and persist the config.
    ///
    /// For a change that only needs saving. One that also has to reach the
    /// running queue manager uses [`AppState::update_config_and_apply`].
    pub async fn update_config_with<R, E>(
        &self,
        edit: impl FnOnce(&mut AppConfig) -> Result<R, E> + Send + 'static,
    ) -> Result<R, E>
    where
        R: Send + 'static,
        E: From<anyhow::Error> + From<PathPolicyError> + Send + 'static,
    {
        self.update_config_and_apply(edit, |_, result| result).await
    }

    /// Atomically read, modify, persist and apply the config.
    ///
    /// `edit` runs on a copy of the latest file layer while the config write
    /// lock is held. The lock stays held until the TOML is saved, the new
    /// config is published and `apply` has pushed it to the running process,
    /// so concurrent updates can neither overwrite each other nor apply out of
    /// order. If `edit` or the save fails, nothing is published and `apply`
    /// does not run.
    ///
    /// All of it runs on a blocking thread, in a task of its own: dropping
    /// this future (the client disconnected) does not stop the update between
    /// the save and `apply`. Neither closure may start another config update
    /// and wait for it, because that would wait for the lock they hold.
    pub async fn update_config_and_apply<R, E, T>(
        &self,
        edit: impl FnOnce(&mut AppConfig) -> Result<R, E> + Send + 'static,
        apply: impl FnOnce(&LiveConfig, R) -> T + Send + 'static,
    ) -> Result<T, E>
    where
        R: 'static,
        T: Send + 'static,
        E: From<anyhow::Error> + From<PathPolicyError> + Send + 'static,
    {
        let committer = ConfigCommitter {
            file: self.file.clone(),
            overrides: self.overrides.clone(),
            path_policy: self.path_policy.clone(),
            config_path: self.config_path.clone(),
            save: self.save_config.clone(),
            rss_monitor_wake: self.rss_monitor_wake.clone(),
            live: self.live(),
        };
        let config_write = self.config_write.clone();
        join_update(tokio::spawn(async move {
            // Taken before the blocking thread is, and moved into it: a
            // waiting writer costs no thread, and the lock is only released
            // when the write has really ended.
            let guard = config_write.lock_owned().await;
            join_update(tokio::task::spawn_blocking(move || {
                let _guard = guard;
                committer.run(edit, apply)
            }))
            .await
        }))
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nzb_core::db::Database;
    use crate::nzb_core::overrides::{OverrideSource, OverrideValue};
    use proptest::prelude::*;

    /// Run the queue manager's background setup inside a runtime for the
    /// lifetime of the returned guard.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build tokio runtime")
    }

    /// A state whose file layer is `file`, saved to `dir/config.toml`, with
    /// `overrides` applied on top. Must be called inside a runtime.
    fn state_with(dir: &std::path::Path, file: &AppConfig, overrides: OverrideSet) -> AppState {
        let log_buffer = LogBuffer::default();
        let queue_manager = QueueManager::new(
            Vec::new(),
            Database::open_memory().expect("open in-memory database"),
            dir.join("incomplete"),
            dir.join("complete"),
            log_buffer.clone(),
            1,
            Vec::new(),
            0,
            0,
            false,
            5,
            false,
            false,
            100.0,
            30,
        );
        let config_path = dir.join("config.toml");
        file.save(&config_path).unwrap();
        AppState::new(
            Arc::new(ArcSwap::from_pointee(file.clone())),
            config_path,
            queue_manager,
            log_buffer,
            Arc::new(TokenStore::new()),
            Arc::new(CredentialStore::new(dir.to_path_buf())),
        )
        .with_overrides(file.clone(), overrides)
    }

    /// The file layer used by the tests: values that no override uses by
    /// default, so a leak into the file is visible.
    fn file_layer() -> AppConfig {
        let mut file = AppConfig::default();
        file.general.port = 9090;
        file.general.listen_addr = "127.0.0.1".into();
        file.general.data_dir = "/srv/rustnzb-file".into();
        file.otel.endpoint = "http://file-collector:4317".into();
        file
    }

    fn override_value(choice: u8, n: u16) -> Option<OverrideValue> {
        Some(match choice {
            0 => return None,
            1 => OverrideValue::Port(n),
            2 => OverrideValue::ListenAddr(format!("10.0.{}.{}", n % 250, n % 200)),
            3 => OverrideValue::DataDir(format!("/override/{n}").into()),
            4 => OverrideValue::DavEnabled(n.is_multiple_of(2)),
            5 => OverrideValue::OtelEnabled(!n.is_multiple_of(2)),
            _ => OverrideValue::OtelEndpoint(format!("http://collector-{n}:4317")),
        })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        /// For any set of overrides and any edit, a save writes the file layer
        /// and nothing else: no overridden value reaches `config.toml`, and the
        /// effective config still shows the override.
        #[test]
        fn save_never_persists_an_override(
            choices in proptest::collection::vec((0u8..7, 1u16..60_000), 7),
            speed in 0u64..1_000_000,
        ) {
            let rt = runtime();
            let _entered = rt.enter();
            let tempdir = tempfile::tempdir().unwrap();
            let file = file_layer();
            let mut overrides = OverrideSet::default();
            for (choice, n) in &choices {
                if let Some(value) = override_value(*choice, *n) {
                    overrides.set(value, OverrideSource::Cli);
                }
            }
            let state = state_with(tempdir.path(), &file, overrides.clone());

            rt.block_on(state.update_config_with(move |config| -> anyhow::Result<()> {
                config.general.speed_limit_bps = speed;
                Ok(())
            }))
            .unwrap();

            let on_disk = AppConfig::load(&tempdir.path().join("config.toml")).unwrap();
            prop_assert_eq!(on_disk.general.speed_limit_bps, speed);
            prop_assert_eq!(on_disk.general.port, file.general.port);
            prop_assert_eq!(&on_disk.general.listen_addr, &file.general.listen_addr);
            prop_assert_eq!(&on_disk.general.data_dir, &file.general.data_dir);
            prop_assert_eq!(&on_disk.otel.endpoint, &file.otel.endpoint);
            prop_assert_eq!(on_disk.otel.enabled, file.otel.enabled);
            prop_assert_eq!(on_disk.dav.enabled, file.dav.enabled);

            let effective = state.config();
            prop_assert_eq!(effective.general.speed_limit_bps, speed);
            prop_assert_eq!(effective.general.port, overrides.overlay(&file).general.port);
            prop_assert_eq!(effective.dav.enabled, overrides.overlay(&file).dav.enabled);
        }
    }

    /// Docker starts the container with `--data-dir /data`. A GUI save must not
    /// copy that into the file, where it would outlive the flag.
    #[test]
    fn docker_data_dir_flag_is_not_saved_by_gui_edits() {
        let rt = runtime();
        let _entered = rt.enter();
        let tempdir = tempfile::tempdir().unwrap();
        let file = file_layer();
        let mut overrides = OverrideSet::default();
        overrides.set(OverrideValue::DataDir("/data".into()), OverrideSource::Cli);
        overrides.set(
            OverrideValue::Port(9090),
            OverrideSource::Env("RUSTNZB_PORT"),
        );
        let state = state_with(tempdir.path(), &file, overrides);

        rt.block_on(state.update_config_with(|config| -> anyhow::Result<()> {
            config.general.speed_limit_bps = 4096;
            Ok(())
        }))
        .unwrap();

        let text = std::fs::read_to_string(tempdir.path().join("config.toml")).unwrap();
        assert!(text.contains("data_dir = \"/srv/rustnzb-file\""), "{text}");
        assert!(
            !text.contains("/data\""),
            "override leaked into the file: {text}"
        );
        assert_eq!(state.config().general.data_dir, PathBuf::from("/data"));
        assert_eq!(state.config().general.speed_limit_bps, 4096);
    }

    /// `RUSTNZB_DAV_ENABLED` forces DAV on for this process only. Startup must
    /// not write the file, and a later save must not persist the forced value.
    #[test]
    fn dav_env_override_does_not_rewrite_the_file() {
        let rt = runtime();
        let _entered = rt.enter();
        let tempdir = tempfile::tempdir().unwrap();
        let file = file_layer();
        let config_path = tempdir.path().join("config.toml");
        file.save(&config_path).unwrap();
        let before = std::fs::read(&config_path).unwrap();

        let overrides = crate::startup::build_overrides(None, None, None, false, |name| {
            (name == "RUSTNZB_DAV_ENABLED").then(|| "1".to_string())
        });
        let state = state_with(tempdir.path(), &file, overrides);

        assert!(state.config().dav.enabled, "env should force DAV on");
        assert_eq!(std::fs::read(&config_path).unwrap(), before);

        rt.block_on(state.update_config_with(|config| -> anyhow::Result<()> {
            config.general.speed_limit_bps = 1;
            Ok(())
        }))
        .unwrap();
        let on_disk = AppConfig::load(&config_path).unwrap();
        assert!(!on_disk.dav.enabled, "forced DAV leaked into the file");
    }

    const LONG: std::time::Duration = std::time::Duration::from_secs(10);

    fn server(id: &str) -> crate::nzb_core::config::ServerConfig {
        let mut server =
            crate::nzb_core::config::ServerConfig::new(id, format!("{id}.example.com"));
        server.enabled = true;
        server
    }

    /// Add a server the way the API does.
    async fn add_server(state: Arc<AppState>, id: &'static str) -> anyhow::Result<()> {
        state
            .update_config_and_apply(
                move |config| {
                    config.servers.push(server(id));
                    Ok::<_, anyhow::Error>(())
                },
                |live, ()| live.apply_servers(),
            )
            .await
    }

    fn ids(servers: &[crate::nzb_core::config::ServerConfig]) -> Vec<String> {
        servers.iter().map(|server| server.id.clone()).collect()
    }

    /// Saved file, memory, configured list and dispatcher list all hold
    /// exactly `expected`.
    fn assert_servers_everywhere(state: &AppState, expected: &[&str]) {
        let on_disk = AppConfig::load(&state.config_path).unwrap();
        assert_eq!(ids(&on_disk.servers), expected, "disk");
        assert_eq!(ids(&state.file_config().servers), expected, "file layer");
        assert_eq!(ids(&state.config().servers), expected, "effective config");
        let manager = &state.queue_manager;
        assert_eq!(ids(&manager.get_servers()), expected, "configured list");
        assert_eq!(ids(&manager.live_servers()), expected, "live list");
    }

    /// A save that stops on every call until the test releases it.
    struct StuckDisk {
        entered: tokio::sync::mpsc::UnboundedReceiver<()>,
        release: std::sync::mpsc::Sender<()>,
    }

    fn stick_disk(state: &mut AppState) -> StuckDisk {
        let (entered_tx, entered) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        state.save_config = Arc::new(move |config: &AppConfig, path: &Path| {
            let _ = entered_tx.send(());
            release_rx.lock().recv_timeout(LONG)?;
            config.save(path)
        });
        StuckDisk { entered, release }
    }

    /// Issue #441: a request that has read the committed list but not yet
    /// applied it must not overwrite the list of a request that commits and
    /// applies meanwhile.
    #[tokio::test]
    async fn an_older_server_list_is_never_applied_over_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(dir.path(), &AppConfig::default(), OverrideSet::default());
        // Pause the first apply only, between its read and its apply.
        let (entered_tx, mut entered) = tokio::sync::mpsc::unbounded_channel();
        let (release, release_rx) = std::sync::mpsc::channel::<()>();
        let first = Mutex::new(Some(release_rx));
        state.server_apply_hook = Some(Arc::new(move || {
            let paused = first.lock().take();
            if let Some(release) = paused {
                let _ = entered_tx.send(());
                release.recv_timeout(LONG).unwrap();
            }
        }));
        let state = Arc::new(state);

        let a = tokio::spawn(add_server(state.clone(), "a"));
        entered.recv().await.unwrap();
        let mut b = tokio::spawn(add_server(state.clone(), "b"));
        // An unserialised B would finish here, and A would then undo it.
        let early = tokio::time::timeout(std::time::Duration::from_millis(200), &mut b).await;
        assert!(early.is_err(), "B must wait until A has applied its list");

        release.send(()).unwrap();
        a.await.unwrap().unwrap();
        b.await.unwrap().unwrap();
        assert_servers_everywhere(&state, &["a", "b"]);
    }

    /// Issue #440: with one async worker and a hung disk, reads and unrelated
    /// requests are answered, and a second save waits without a thread.
    #[tokio::test]
    async fn a_hung_save_does_not_block_reads_or_other_requests() {
        use axum::response::IntoResponse;

        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(dir.path(), &AppConfig::default(), OverrideSet::default());
        let mut disk = stick_disk(&mut state);
        let state = Arc::new(state);

        let first = tokio::spawn(add_server(state.clone(), "a"));
        disk.entered.recv().await.unwrap();
        let second = tokio::spawn(add_server(state.clone(), "b"));
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        assert!(state.file_config().servers.is_empty());
        assert!(state.config().servers.is_empty());
        let response = tokio::time::timeout(
            LONG,
            crate::sabnzbd_compat::h_sabnzbd_api_get(
                axum::extract::State(state.clone()),
                axum::extract::Query(crate::sabnzbd_compat::SabApiRequest {
                    mode: Some("version".into()),
                    ..Default::default()
                }),
                axum::http::HeaderMap::new(),
            ),
        )
        .await
        .expect("an unrelated request is answered during the save")
        .unwrap_or_else(|error| panic!("{error}"))
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);

        assert!(!first.is_finished() && !second.is_finished());
        assert!(
            disk.entered.try_recv().is_err(),
            "the second save must wait for the first, not hang beside it"
        );

        disk.release.send(()).unwrap();
        disk.release.send(()).unwrap();
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        assert_servers_everywhere(&state, &["a", "b"]);
    }

    /// Issue #440: a client that disconnects during the save leaves disk,
    /// memory and the live server list in agreement.
    #[tokio::test]
    async fn a_request_dropped_during_the_save_still_commits_and_applies() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(dir.path(), &AppConfig::default(), OverrideSet::default());
        let mut disk = stick_disk(&mut state);
        let state = Arc::new(state);

        let request = tokio::spawn(add_server(state.clone(), "a"));
        disk.entered.recv().await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        disk.release.send(()).unwrap();

        // The write lock is free again once the abandoned update has ended.
        let _idle = tokio::time::timeout(LONG, state.config_write.lock())
            .await
            .expect("the abandoned update finishes");
        assert_servers_everywhere(&state, &["a"]);
    }

    #[tokio::test]
    async fn a_failed_save_publishes_and_applies_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = state_with(dir.path(), &AppConfig::default(), OverrideSet::default());
        state.save_config = Arc::new(|_: &AppConfig, _: &Path| -> anyhow::Result<()> {
            Err(anyhow::anyhow!("disk is read-only"))
        });
        let state = Arc::new(state);

        let error = add_server(state.clone(), "a").await.unwrap_err();
        assert!(error.to_string().contains("disk is read-only"), "{error}");
        assert_servers_everywhere(&state, &[]);

        // The failure released the write lock.
        let again = tokio::time::timeout(LONG, add_server(state.clone(), "b")).await;
        assert!(again.expect("a later update is not stuck").is_err());
    }
}

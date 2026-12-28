//! Build the services, start the background tasks and serve until shutdown.
use std::{error::Error, net::SocketAddr, sync::Arc};

use jellyswarrm_media::ServerId;
use tokio::{net::TcpListener, sync::RwLock};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};

use crate::{
    auth::UserAuthorizationService,
    config::{service::ConfigurationService, Paths, PreconfiguredServer, MIN_CATALOG_CACHE_MB},
    error::diagnostic,
    index::snapshots::CatalogSnapshots,
    servers::ServerStorageService,
    services::Services,
    startup::runtime::ApplicationRuntime,
    ui::state::ManagementState,
};

pub(crate) async fn run() -> Result<(), Box<dyn Error>> {
    let paths = Paths::resolve()?;
    let _logging_guard = initialize_logging(&paths);
    let result = serve(paths).await;
    if let Err(error) = &result {
        error!("Jellyswarrm stopped: {error}");
    }
    result
}

/// Keep the original file password until both database passes commit, so a
/// failed upgrade can retry without losing the legacy key.
async fn migrate_credentials(
    paths: &Paths,
    config: &mut crate::config::AppConfig,
    users: &UserAuthorizationService,
) -> anyhow::Result<()> {
    let source = std::fs::read_to_string(&paths.config)?;
    let file = toml::from_str::<crate::config::FilePassword>(&source)?.password;
    let mut keys = crate::auth::credentials::legacy_admin_keys(&config.password);
    if let Some(other) = file
        .as_ref()
        .map(|p| p.get_ref())
        .filter(|p| *p != &config.password)
    {
        keys.extend(crate::auth::credentials::legacy_admin_keys(other));
    }
    let key = crate::domain::security::EncryptionKey::for_server_admins(&config.session_key)?;
    ServerStorageService::new(users.pool.clone())
        .migrate_admins(&key, &keys)
        .await?;
    users.migrate_admin_mappings(&keys).await?;
    if let Some(password) = file {
        match crate::config::upgrade_password(paths, source, password).await {
            Ok(false) => (),
            Ok(true) => {
                *config =
                    crate::config::load_config_with_session_key(paths, Some(&config.session_key))?
            }
            Err(error) => {
                warn!(%error,"Could not upgrade plaintext administrator password. Check configuration permissions")
            }
        }
    }
    Ok(())
}

async fn serve(paths: Paths) -> Result<(), Box<dyn Error>> {
    let mut config = crate::config::load_config(&paths).await?;
    info!("Loaded configuration: {config:?}");
    if config.catalog_cache_size_mb < MIN_CATALOG_CACHE_MB {
        warn!("catalog_cache_size_mb is raised to {MIN_CATALOG_CACHE_MB}. The library index is always on");
    }
    let pool = crate::persistence::database::connect(&paths).await?;
    let users = UserAuthorizationService::from_config(pool.clone(), &config).await?;
    migrate_credentials(&paths, &mut config, &users).await?;
    let startup = config.startup_config();
    let snapshots = CatalogSnapshots::new(startup.catalog_cache);
    let config = Arc::new(RwLock::new(config));
    let services = Services::new(pool.clone(), config.clone(), &startup, users, snapshots)?;

    let configured =
        configure_servers(&services.server_storage, &startup.preconfigured_servers).await;
    #[cfg(debug_assertions)]
    if let Some(user) = &startup.debug_user {
        let (users, servers) = (&services.user_authorization, &services.server_storage);
        super::debug_initialization::initialize_debug_user(user, &configured, users, servers)
            .await?;
        info!("Configured debug user '{}'", user.username);
    }
    #[cfg(not(debug_assertions))]
    drop(configured);
    log_servers(&services.server_storage).await;

    let session_store = SqliteStore::new(pool.clone());
    session_store.migrate().await?;
    let index_dir = paths.data.join("cache").join("catalog");
    let store = session_store.clone();
    let runtime = ApplicationRuntime::start(services.clone(), store, &startup, index_dir);

    let configuration = ConfigurationService::new(config, paths);
    let management = ManagementState::new(services.clone(), configuration, &startup);
    let startup_protection = management.admin_protection.clone();
    tokio::spawn(async move {
        let updated = startup_protection.sync_all_backend_admin_flags().await;
        if updated > 0 {
            info!("Synchronized {updated} backend administrator mapping protection flag(s)");
        }
    });
    let management = crate::ui::router(management, &startup, session_store);
    let addr = format!("{}:{}", startup.host, startup.port);
    let addr: SocketAddr = addr
        .parse()
        .map_err(|error| format!("Invalid address {addr}: {error}"))?;
    let app = crate::router::build_router(services, management, &startup, pool, addr);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| format!("Failed to bind to {addr}: {error}"))?;
    // axum 0.8 leaves Nagle's algorithm on. With it, the small writes of a
    // streamed response can wait for the client's delayed ACK (up to 40 ms).
    let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
        if let Err(error) = stream.set_nodelay(true) {
            warn!("Failed to set TCP_NODELAY on a client connection: {error}");
        }
    });
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    runtime.shutdown().await;
    Ok(())
}

/// Add or update the servers from the configuration file. One that fails does
/// not keep the others from starting.
async fn configure_servers(
    servers: &ServerStorageService,
    configured: &[PreconfiguredServer],
) -> Vec<ServerId> {
    let mut ids = Vec::with_capacity(configured.len());
    for server in configured {
        let (name, url, mode) = (&server.name, &server.url, server.media_streaming_mode);
        let saved = servers.upsert_preconfigured_server(name, url, server.priority, mode);
        match saved.await {
            Ok(id) => ids.push(id),
            Err(error) => {
                error!(
                    "Failed to configure server {name} ({url}): {}",
                    diagnostic(&error)
                );
            }
        }
    }
    ids
}

async fn log_servers(servers: &ServerStorageService) {
    match servers.list_servers().await {
        Ok(servers) if servers.is_empty() => {
            warn!("No servers found, configure them via the UI.");
        }
        Ok(servers) => {
            info!("Found {} configured servers", servers.len());
            for server in &servers {
                info!(
                    "  {} ({}): priority {}",
                    server.name, server.url, server.priority
                );
            }
        }
        Err(error) => error!("Failed to check existing servers: {error}"),
    }
}

/// Initialize console and rotating-file tracing; callers retain the worker guards until shutdown.
fn initialize_logging(paths: &Paths) -> [tracing_appender::non_blocking::WorkerGuard; 2] {
    let file_appender = tracing_appender::rolling::daily(&paths.logs, "jellyswarm.log");
    let (file, file_guard) = tracing_appender::non_blocking(file_appender);
    // Request handlers log from async worker threads; a writer thread keeps a
    // slow console or container log pipe from stalling them.
    let (stdout, stdout_guard) = tracing_appender::non_blocking(std::io::stdout());

    // Create an environment filter with configurable log level
    // Defaults to "jellyswarrm_proxy=info" but can be overridden with RUST_LOG env var
    // Examples:
    //   RUST_LOG=debug                           - Enable debug for all modules
    //   RUST_LOG=jellyswarrm_proxy=debug         - Enable debug for this app only
    //   RUST_LOG=jellyswarrm_proxy=trace,tower=info - Debug this app, info for tower
    let default_filter = "jellyswarrm_proxy=info,jellyfin_api=info";
    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_filter));

    tracing_subscriber::registry()
        .with(env_filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(file)
                .with_ansi(false),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(stdout))
        .init();

    [file_guard, stdout_guard]
}

/// Wait for termination signals. Runtime resources stop after HTTP requests drain.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            error!("Failed to install Ctrl+C handler: {}", e);
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        let Ok(mut signal) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        else {
            error!("Failed to install terminate signal handler");
            std::future::pending::<()>().await;
            return;
        };
        signal.recv().await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{load_config, MediaStreamingMode},
        domain::security::{EncryptionKey, HashedPassword},
        test_support::memory_pool,
    };

    #[tokio::test]
    async fn migration_is_retryable_and_one_stale_account_does_not_block_the_rest() {
        let paths = Paths::temporary();
        std::fs::write(&paths.config, "password = 'original'\nport = 3001\n").unwrap();
        let mut config = load_config(&paths).await.unwrap();
        let pool = memory_pool().await;
        let users = UserAuthorizationService::from_config(pool.clone(), &config)
            .await
            .unwrap();
        let servers = ServerStorageService::new(pool);
        let id = servers
            .add_server("A", "http://localhost:8096", 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let stale = servers
            .add_server("B", "http://localhost:8097", 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let old = EncryptionKey::from_password(HashedPassword::from(&config.password).as_str());
        let saved = old.encrypt(&"backend".into()).unwrap();
        let unreadable = EncryptionKey::from_password("earlier")
            .encrypt(&"other".into())
            .unwrap();
        servers.add_server_admin(id, "admin", &saved).await.unwrap();
        servers
            .add_server_admin(stale, "admin", &unreadable)
            .await
            .unwrap();

        // Simulate an override and an interrupted file replacement after the database commit.
        config.password = "override".into();
        config.port = 3999;
        let blocked = paths
            .config
            .with_extension(format!("toml.tmp-{}", std::process::id()));
        std::fs::create_dir(&blocked).unwrap();
        migrate_credentials(&paths, &mut config, &users)
            .await
            .unwrap();
        assert_eq!(
            load_config(&paths).await.unwrap().password.as_str(),
            "original"
        );
        let migrated = servers
            .get_server_admin(id)
            .await
            .unwrap()
            .unwrap()
            .password;
        let key = EncryptionKey::for_server_admins(&config.session_key).unwrap();
        assert_eq!(key.decrypt(&migrated).unwrap().as_str(), "backend");
        std::fs::remove_dir(blocked).unwrap();
        migrate_credentials(&paths, &mut config, &users)
            .await
            .unwrap();
        let mut restarted = load_config(&paths).await.unwrap();
        assert_eq!(restarted.port, 3001);
        assert!(restarted.password.as_str().starts_with("$argon2id$"));
        assert!(restarted
            .startup_config()
            .credentials
            .credential
            .verify_async(&"original".into())
            .await
            .unwrap());
        restarted.password = "changed".into();
        migrate_credentials(&paths, &mut restarted, &users)
            .await
            .unwrap();
        for (server, expected) in [(id, migrated), (stale, unreadable)] {
            let actual = servers.get_server_admin(server).await.unwrap().unwrap();
            assert_eq!(actual.password.as_str(), expected.as_str());
        }
    }
}

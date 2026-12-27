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

async fn serve(paths: Paths) -> Result<(), Box<dyn Error>> {
    let mut config = crate::config::load_config(&paths)?;
    info!("Loaded configuration: {config:?}");
    if config.catalog_cache_size_mb < MIN_CATALOG_CACHE_MB {
        warn!("catalog_cache_size_mb is raised to {MIN_CATALOG_CACHE_MB}. The library index is always on");
    }
    let pool = crate::persistence::database::connect(&paths).await?;
    let server_storage = ServerStorageService::new(pool.clone());
    // Upgrade legacy SHA-256-keyed server_admins BEFORE hashing any plaintext
    // admin password in jellyswarrm.toml to Argon2id.
    let upgraded_admins = server_storage
        .upgrade_legacy_server_admins(&config.session_key, &config.password)
        .await?;
    if upgraded_admins > 0 {
        info!("Migrated {upgraded_admins} server admin credential(s) to session_key AES-256-GCM encryption");
    }
    let legacy_users = UserAuthorizationService::from_config(pool.clone(), &config).await?;
    let upgraded_mappings = legacy_users
        .upgrade_legacy_admin_mappings(&config.password)
        .await?;
    if upgraded_mappings > 0 {
        info!("Migrated {upgraded_mappings} legacy user mapping(s) to session_key AES-256-GCM encryption");
    }
    drop(legacy_users);
    if !config.password.as_str().is_empty()
        && !crate::auth::credentials::is_argon2_hash(config.password.as_str())
    {
        let hashed =
            crate::auth::credentials::hash_argon2_password_async(config.password.clone()).await?;
        config.password = crate::domain::security::Password::from(hashed);
        if std::env::var_os("JELLYSWARRM_PASSWORD").is_none() {
            match crate::config::save_config(&paths, &config) {
                Ok(()) => info!("Upgraded administrator password in configuration to Argon2id hash"),
                Err(error) => warn!(
                    "Could not persist Argon2id admin password hash to configuration file ({error}); continuing with hashed credentials in memory"
                ),
            }
        }
    }
    #[cfg(unix)]
    if paths.config.exists() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&paths.config, std::fs::Permissions::from_mode(0o600));
    }
    let startup = config.startup_config();
    let users = UserAuthorizationService::from_config(pool.clone(), &config).await?;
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

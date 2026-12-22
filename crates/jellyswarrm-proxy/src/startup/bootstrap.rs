//! Compose concrete services, session/authentication layers, background tasks, and the HTTP listener.
#[cfg(debug_assertions)]
use super::debug_initialization;
use crate::{
    bandwidth::BandwidthService, libraries::VirtualLibraryService, media::MediaStorageService,
    servers::ServerStorageService, statistics::StatisticsService,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
pub(crate) async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let paths = crate::config::Paths::resolve()?;
    let _logging_guard = initialize_logging(&paths);

    let mut loaded_config = crate::config::load_config(&paths)?;
    let startup = loaded_config.startup_config();
    info!("Loaded configuration: {:?}", loaded_config);

    let pool = crate::persistence::database::connect(&paths).await?;

    // Create reqwest client for regular API traffic.
    let reqwest_client = reqwest::Client::builder()
        .user_agent(concat!(
            "Jellyswarrm API Client/",
            env!("CARGO_PKG_VERSION")
        ))
        .timeout(Duration::from_secs(startup.timeout))
        .build()
        .unwrap_or_else(|e| {
            error!("Failed to create reqwest client: {}", e);
            std::process::exit(1);
        });

    // Create a dedicated client for proxied media streams.
    // Avoid a global request timeout on long-lived responses and disable automatic
    // response decompression so we forward bytes as-is with less CPU overhead.
    let streaming_builder = || {
        reqwest::Client::builder()
            .user_agent(concat!(
                "Jellyswarrm API Client/",
                env!("CARGO_PKG_VERSION")
            ))
            .connect_timeout(Duration::from_secs(startup.timeout))
            .tcp_nodelay(true)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
    };
    // Reject redirects before reqwest can send a second request. Downloads
    // and progressive streams retain their existing redirect behavior.
    let hls_client = streaming_builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_else(|e| {
            error!("Failed to create HLS client: {}", e);
            std::process::exit(1);
        });
    let streaming_reqwest_client = streaming_builder().build().unwrap_or_else(|e| {
        error!("Failed to create streaming reqwest client: {}", e);
        std::process::exit(1);
    });

    // Initialize user authorization service
    let user_authorization =
        crate::auth::UserAuthorizationService::from_config(pool.clone(), &loaded_config).await?;

    // Initialize server storage service
    let server_storage = ServerStorageService::new(pool.clone());

    // Upgrade legacy SHA-256-keyed server_admins / server_mappings BEFORE
    // hashing any plaintext admin password in jellyswarrm.toml to Argon2id.
    let upgraded_admins = server_storage
        .upgrade_legacy_server_admins(&loaded_config.session_key, &loaded_config.password)
        .await?;
    if upgraded_admins > 0 {
        info!("Migrated {upgraded_admins} server admin credential(s) to session_key AES-256-GCM encryption");
    }

    let upgraded_mappings = user_authorization
        .upgrade_legacy_admin_mappings(&loaded_config.password)
        .await?;
    if upgraded_mappings > 0 {
        info!("Migrated {upgraded_mappings} legacy user mapping(s) to session_key AES-256-GCM encryption");
    }

    if !crate::auth::credentials::is_argon2_hash(loaded_config.password.as_str()) {
        let hashed =
            crate::auth::credentials::hash_argon2_password_async(loaded_config.password.clone())
                .await?;
        loaded_config.password = crate::domain::security::Password::from(hashed);
        if std::env::var_os("JELLYSWARRM_PASSWORD").is_none() {
            match crate::config::save_config(&paths, &loaded_config) {
                Ok(()) => info!("Upgraded administrator password in configuration to Argon2id hash"),
                Err(error) => warn!(
                    "Could not persist Argon2id admin password hash to configuration file ({error}); continuing with hashed credentials in memory"
                ),
            }
        }
    }
    let startup = loaded_config.startup_config();

    // Initialize media storage service
    let media_storage = MediaStorageService::new(pool.clone());

    let virtual_library_service =
        VirtualLibraryService::new(pool.clone(), server_storage.clone(), media_storage.clone());

    #[cfg(debug_assertions)]
    let mut debug_server_ids = Vec::with_capacity(loaded_config.preconfigured_servers.len());

    if !loaded_config.preconfigured_servers.is_empty() {
        info!(
            "Configuring {} preconfigured servers from config",
            loaded_config.preconfigured_servers.len()
        );
        for server in &loaded_config.preconfigured_servers {
            match server_storage
                .upsert_preconfigured_server(
                    &server.name,
                    &server.url,
                    server.priority,
                    server.media_streaming_mode,
                )
                .await
            {
                Ok(_server_id) => {
                    info!(
                        "  Configured server: {} ({}) with priority {}",
                        server.name, server.url, server.priority
                    );
                    #[cfg(debug_assertions)]
                    debug_server_ids.push(_server_id);
                }
                Err(e) => {
                    error!(
                        "  Failed to configure server {} ({}): {}",
                        server.name, server.url, e
                    );
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    if let Some(debug_user) = &loaded_config.debug_user {
        let mapping_count = debug_initialization::initialize_debug_user(
            debug_user,
            &debug_server_ids,
            &user_authorization,
            &server_storage,
        )
        .await?;
        info!(
            "Configured debug user '{}' with {} server mappings",
            debug_user.username, mapping_count
        );
    }

    match server_storage.list_servers().await {
        Ok(servers) => {
            if servers.is_empty() {
                warn!("No servers found, configure them via the UI.");
            } else {
                info!("Found {} configured servers", servers.len());
                for server in &servers {
                    info!(
                        "  {} ({}): priority {}",
                        server.name, server.url, server.priority,
                    );
                }
            }
        }
        Err(e) => {
            error!("Failed to check existing servers: {}", e);
        }
    }

    let app_state = super::composition::adapter_state(
        super::composition::HttpClients {
            api: reqwest_client,
            hls: hls_client,
            streaming: streaming_reqwest_client,
        },
        loaded_config.clone(),
        paths,
        Arc::new(user_authorization.clone()),
        Arc::new(server_storage.clone()),
        Arc::new(media_storage),
        Arc::new(virtual_library_service),
        Arc::new(StatisticsService::new(pool.clone())),
        Arc::new(BandwidthService::new(pool.clone())),
    );

    let session_store = SqliteStore::new(pool.clone());
    session_store.migrate().await?;

    let runtime = super::runtime::ApplicationRuntime::start(
        server_storage,
        axum::extract::FromRef::from_ref(&app_state),
        session_store.clone(),
        startup.server_background_check_interval_secs,
        axum::extract::FromRef::from_ref(&app_state),
        loaded_config.login_idle_expiry_days,
        axum::extract::FromRef::from_ref(&app_state),
    );

    // Create socket address
    let addr = match format!("{}:{}", startup.host, startup.port).parse::<SocketAddr>() {
        Ok(addr) => addr,
        Err(e) => {
            error!(
                "Invalid address {}:{}: {}",
                loaded_config.host, loaded_config.port, e
            );
            std::process::exit(1);
        }
    };

    let app = crate::http::router::build_router(app_state, &startup, pool, session_store, addr);

    // Start the server
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("Failed to bind to {}: {}", addr, e);
            std::process::exit(1);
        }
    };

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

/// Initialize console and rotating-file tracing; callers retain the worker guards until shutdown.
fn initialize_logging(
    paths: &crate::config::Paths,
) -> [tracing_appender::non_blocking::WorkerGuard; 2] {
    // Initialize file logging

    let file_appender = tracing_appender::rolling::daily(&paths.logs, "jellyswarm.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);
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
                .with_writer(non_blocking)
                .with_ansi(false),
        )
        .with(tracing_subscriber::fmt::layer().with_writer(stdout))
        .init();

    [_guard, stdout_guard]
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

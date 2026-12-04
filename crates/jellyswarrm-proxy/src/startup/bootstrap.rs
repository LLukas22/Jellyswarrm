//! Compose concrete services, session/authentication layers, background tasks, and the HTTP listener.
#[cfg(debug_assertions)]
use super::debug_initialization;
use crate::{
    libraries::VirtualLibraryService, media::MediaStorageService, servers::ServerStorageService,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tower_sessions_sqlx_store::SqliteStore;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter};
pub(crate) async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let paths = crate::config::Paths::resolve()?;
    let _logging_guard = initialize_logging(&paths);

    let loaded_config = crate::config::load_config(&paths)?;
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
    let streaming_reqwest_client = reqwest::Client::builder()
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
        .build()
        .unwrap_or_else(|e| {
            error!("Failed to create streaming reqwest client: {}", e);
            std::process::exit(1);
        });

    // Initialize user authorization service
    let user_authorization =
        crate::auth::UserAuthorizationService::from_config(pool.clone(), &loaded_config).await?;

    // Initialize server storage service
    let server_storage = ServerStorageService::new(pool.clone());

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

    let default_plugin_dir = paths.data.join("plugins");
    let app_state = super::composition::adapter_state(
        super::composition::HttpClients {
            api: reqwest_client,
            streaming: streaming_reqwest_client,
        },
        loaded_config.clone(),
        paths,
        Arc::new(user_authorization.clone()),
        Arc::new(server_storage.clone()),
        Arc::new(media_storage),
        Arc::new(virtual_library_service),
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

    // Shipped plugins next to the executable (/app/plugins in the image), then
    // the admin's own, which replace shipped ones with the same name.
    let plugin_dirs = if startup.plugin_dirs.is_empty() {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("plugins")))
            .into_iter()
            .chain([default_plugin_dir])
            .collect()
    } else {
        startup.plugin_dirs.clone()
    };
    let wasm_plugins = crate::plugins::wasm::load(
        &plugin_dirs,
        &startup.plugins,
        &axum::extract::FromRef::from_ref(&app_state),
        &startup.session_key,
    )
    .await;
    wasm_plugins.install_id_rules(&axum::extract::FromRef::from_ref(&app_state));

    let app = crate::http::router::build_router(
        app_state,
        &startup,
        pool,
        session_store,
        addr,
        Arc::new(wasm_plugins),
    );

    // Start the server
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(e) => {
            error!("Failed to bind to {}: {}", addr, e);
            std::process::exit(1);
        }
    };

    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    runtime.shutdown().await;
    Ok(())
}

/// Initialize console and rotating-file tracing; callers retain the worker guard until shutdown.
fn initialize_logging(paths: &crate::config::Paths) -> tracing_appender::non_blocking::WorkerGuard {
    // Initialize file logging

    let file_appender = tracing_appender::rolling::daily(&paths.logs, "jellyswarm.log");
    let (non_blocking, _guard) = tracing_appender::non_blocking(file_appender);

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
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stdout))
        .init();

    _guard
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

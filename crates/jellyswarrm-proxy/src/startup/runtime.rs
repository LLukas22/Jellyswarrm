//! Own permanent background tasks. Dropping the runtime aborts them on
//! startup/serve errors.
use std::path::PathBuf;

use tokio::task::JoinSet;
use tower_sessions::ExpiredDeletion;
use tower_sessions_sqlx_store::SqliteStore;

use crate::{config::StartupConfig, handlers::sessions, services::Services};

pub(super) struct ApplicationRuntime {
    tasks: JoinSet<()>,
}

impl ApplicationRuntime {
    pub(super) fn start(
        services: Services,
        store: SqliteStore,
        startup: &StartupConfig,
        index_dir: PathBuf,
    ) -> Self {
        let health_interval = startup.server_background_check_interval_secs;
        let login_expiry_days = startup.login_idle_expiry_days;
        let mut tasks = JoinSet::new();
        let state = services.clone();
        tasks.spawn(async move {
            sessions::operations::maintenance_loop(&state, login_expiry_days).await;
        });
        let state = services.clone();
        // Before the first request can arrive.
        state.indexer.start();
        tasks.spawn(async move {
            state.server_storage.check_servers_health().await;
            tokio::join!(
                state.server_storage.health_check_loop(health_interval),
                crate::indexer::run(state.clone(), index_dir),
                crate::index::inventory::run(state.clone()),
            );
        });
        tasks.spawn(async move {
            services.quick_connect.cleanup_loop().await;
        });
        tasks.spawn(async move {
            if let Err(error) = store
                .continuously_delete_expired(std::time::Duration::from_secs(60))
                .await
            {
                tracing::error!(
                    error = &error as &dyn std::error::Error,
                    "Expired HTTP session cleanup stopped"
                );
            }
        });
        Self { tasks }
    }

    pub(super) async fn shutdown(mut self) {
        self.tasks.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use super::*;

    struct OnDrop(Arc<AtomicBool>);
    impl Drop for OnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn shutdown_cancels_and_joins_owned_work() {
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = OnDrop(dropped.clone());
        let mut tasks = JoinSet::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        tasks.spawn(async move {
            let _guard = guard;
            started.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        ApplicationRuntime { tasks }.shutdown().await;
        assert!(dropped.load(Ordering::SeqCst));
    }
}

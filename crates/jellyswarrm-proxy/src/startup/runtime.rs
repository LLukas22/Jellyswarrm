//! Own permanent background tasks. Dropping the runtime aborts them on
//! startup/serve errors.
use tokio::task::JoinSet;
use tower_sessions::ExpiredDeletion;
use tower_sessions_sqlx_store::SqliteStore;

use crate::{auth::quick_connect::QuickConnectStorage, servers::ServerStorageService};

pub(super) struct ApplicationRuntime {
    tasks: JoinSet<()>,
}

impl ApplicationRuntime {
    pub(super) fn start(
        servers: ServerStorageService,
        quick_connect: QuickConnectStorage,
        store: SqliteStore,
        health_interval: u64,
        sessions: crate::application::client_sessions::SessionOperations,
        expiry_days: u32,
        media: crate::application::media_services::MediaServices,
    ) -> Self {
        let mut tasks = JoinSet::new();
        let bandwidth = media.bandwidth.clone();
        tasks.spawn(async move {
            bandwidth.write_loop().await;
        });
        tasks.spawn(async move {
            sessions.maintenance_loop(expiry_days).await;
        });
        tasks.spawn(async move {
            servers.check_servers_health().await;
            tokio::join!(
                servers.health_check_loop(health_interval),
                crate::application::catalog::preload::run(media),
            );
        });
        tasks.spawn(async move {
            quick_connect.cleanup_loop().await;
        });
        tasks.spawn(async move {
            if let Err(error) = store
                .continuously_delete_expired(std::time::Duration::from_secs(60))
                .await
            {
                tracing::error!(%error, "Expired HTTP session cleanup stopped");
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
    use super::*;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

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

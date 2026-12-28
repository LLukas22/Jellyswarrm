//! Service handles for the management pages, built once at startup.
use std::time::Duration;

use crate::{
    auth::temporary_login::AdminLogins,
    config::{service::ConfigurationService, AdminCredentials, StartupConfig},
    services::Services,
    ui::{
        admin::{
            libraries::LibraryAdministration, protection::AdminProtectionService,
            scan::StatisticsAdministration,
        },
        bandwidth::ConnectionSpeeds,
        library_views::LibraryViews,
        server_mappings::ServerMappings,
    },
};

/// Management paths resolved at startup, not writable configuration.
#[derive(Clone)]
pub(crate) struct ManagementPaths {
    ui_route: String,
    url_prefix: Option<String>,
}

impl ManagementPaths {
    fn new(startup: &StartupConfig) -> Self {
        Self {
            ui_route: startup.ui_route.to_string(),
            url_prefix: startup.url_prefix.as_ref().map(ToString::to_string),
        }
    }
    pub(crate) fn ui_route(&self) -> String {
        match &self.url_prefix {
            Some(prefix) => format!("{prefix}/{}", self.ui_route),
            None => self.ui_route.clone(),
        }
    }
    pub(crate) fn url_prefix(&self) -> Option<String> {
        self.url_prefix.clone()
    }
}

/// The shared services, plus what only the management pages need.
#[derive(Clone)]
pub(crate) struct ManagementState {
    pub(crate) services: Services,
    pub(crate) configuration: ConfigurationService,
    pub(crate) credentials: AdminCredentials,
    pub(crate) paths: ManagementPaths,
    pub(crate) admins: AdminLogins,
    pub(crate) server_mappings: ServerMappings,
    pub(crate) library_views: LibraryViews,
    pub(crate) library_administration: LibraryAdministration,
    pub(crate) statistics_administration: StatisticsAdministration,
    pub(crate) admin_protection: AdminProtectionService,
    pub(crate) connection_speeds: ConnectionSpeeds,
}

impl std::ops::Deref for ManagementState {
    type Target = Services;
    fn deref(&self) -> &Services {
        &self.services
    }
}

impl ManagementState {
    pub(crate) fn new(
        services: Services,
        configuration: ConfigurationService,
        startup: &StartupConfig,
    ) -> Self {
        let credentials = startup.credentials.clone();
        let admins = AdminLogins::new(
            services.server_storage.clone(),
            &startup.session_key,
            services.reqwest_client.clone(),
        );
        let admin_protection = AdminProtectionService::new(
            services.server_storage.clone(),
            services.user_authorization.clone(),
            admins.clone(),
            services.reqwest_client.clone(),
        );
        let library_views = LibraryViews::new(services.clone());
        Self {
            configuration,
            credentials,
            paths: ManagementPaths::new(startup),
            server_mappings: ServerMappings::new(services.clone()),
            library_administration: LibraryAdministration::new(
                services.clone(),
                library_views.clone(),
                admins.clone(),
            ),
            statistics_administration: StatisticsAdministration::new(
                services.clone(),
                library_views.clone(),
                admins.clone(),
                // A statistics page lists every file of its items: allow more time.
                Duration::from_secs(startup.timeout.saturating_mul(6).clamp(120, 600)),
            ),
            admin_protection,
            library_views,
            connection_speeds: ConnectionSpeeds::new(services.clone()),
            admins,
            services,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn management_paths_are_startup_snapshots_and_preserve_prefix_semantics() {
        let mut config = crate::config::AppConfig {
            url_prefix: Some("proxy".into()),
            ui_route: "manage".into(),
            ..Default::default()
        };
        let paths = ManagementPaths::new(&config.startup_config());
        config.url_prefix = None;
        config.ui_route = "changed".into();
        assert_eq!(paths.ui_route(), "proxy/manage");
        assert_eq!(paths.url_prefix().as_deref(), Some("proxy"));
        let unprefixed = ManagementPaths::new(&config.startup_config());
        assert_eq!(unprefixed.ui_route(), "changed");
    }
}

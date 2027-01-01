//! Render and save proxy settings from the administrative UI.
use askama::Template;
use axum::{
    extract::State,
    http::{header::HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    Form,
};
use serde::Deserialize;
use tracing::error;

use crate::{
    config::service::{ConfigurationError, SettingsUpdate},
    domain::security::Password,
    ui::{state::ManagementState, UiError, UiResult},
};

#[derive(Deserialize)]
pub(crate) struct SaveSettingsForm {
    pub(crate) public_address: String,
    pub(crate) server_name: String,
    #[serde(default)]
    pub(crate) include_server_name_in_media: bool,
    #[serde(default)]
    pub(crate) auto_create_users_on_login: bool,
    #[serde(default)]
    pub(crate) deduplicate_media: bool,
    #[serde(default)]
    pub(crate) prefer_best_version: bool,
    #[serde(default)]
    pub(crate) admin_password: String,
}

#[derive(Template)]
#[template(path = "admin/settings.html")]
pub(crate) struct SettingsPageTemplate {
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/settings_form.html")]
pub(crate) struct SettingsFormTemplate {
    pub(crate) server_id: String,
    pub(crate) public_address: String,
    pub(crate) server_name: String,
    pub(crate) include_server_name_in_media: bool,
    pub(crate) auto_create_users_on_login: bool,
    pub(crate) deduplicate_media: bool,
    pub(crate) prefer_best_version: bool,
    pub(crate) ui_route: String,
}

pub(crate) async fn settings_page(State(state): State<ManagementState>) -> impl IntoResponse {
    let template = SettingsPageTemplate {
        ui_route: state.paths.ui_route(),
    };
    crate::ui::render(template)
}

pub(crate) async fn settings_form(State(state): State<ManagementState>) -> impl IntoResponse {
    let cfg = state.config.read().await;
    let form = SettingsFormTemplate {
        server_id: cfg.server_id,
        public_address: cfg.public_address,
        server_name: cfg.server_name,
        include_server_name_in_media: cfg.include_server_name_in_media,
        auto_create_users_on_login: cfg.auto_create_users_on_login,
        deduplicate_media: cfg.deduplicate_media,
        prefer_best_version: cfg.prefer_best_version,
        ui_route: state.paths.ui_route(),
    };
    crate::ui::render(form)
}

pub(crate) async fn save_settings(
    State(state): State<ManagementState>,
    Form(form): Form<SaveSettingsForm>,
) -> Response {
    if form.admin_password.is_empty()
        || !state
            .credentials
            .credential
            .verify_async(&Password::from(form.admin_password))
            .await
            .unwrap_or(false)
    {
        let mut response = (
            StatusCode::FORBIDDEN,
            Html(
                "<div id=\"settings-messages\" hx-swap-oob=\"outerHTML\" class=\"alert alert-error\">Incorrect Jellyswarrm admin password. Settings were not saved.</div>",
            ),
        )
            .into_response();
        response
            .headers_mut()
            .insert("X-Jellyswarrm-Swap-Error", HeaderValue::from_static("true"));
        response
            .headers_mut()
            .insert("HX-Reswap", HeaderValue::from_static("none"));
        let payload = serde_json::json!({
            "admin-popup": {
                "message": "Incorrect Jellyswarrm admin password. Settings were not saved.",
            }
        })
        .to_string();
        if let Ok(value) = HeaderValue::from_str(&payload) {
            response.headers_mut().insert("HX-Trigger", value);
        }
        return response;
    }

    let update = SettingsUpdate {
        public_address: form.public_address,
        server_name: form.server_name,
        include_server_name_in_media: form.include_server_name_in_media,
        auto_create_users_on_login: form.auto_create_users_on_login,
        deduplicate_media: form.deduplicate_media,
        prefer_best_version: form.prefer_best_version,
    };
    if let Err(error) = state.configuration.save(update).await {
        if matches!(error, ConfigurationError::MissingFields) {
            return Html("<div id=\"settings-messages\" class=\"alert alert-error\">All fields required</div>").into_response();
        }
        error!("Failed to save settings: {error}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html("<div id=\"settings-messages\" class=\"alert alert-error\">Could not save settings. The previous configuration is still active.</div>"),
        )
            .into_response();
    }

    settings_form(State(state)).await.into_response()
}

pub(crate) async fn reload_config(State(state): State<ManagementState>) -> UiResult {
    match state.configuration.reload().await {
        Ok(()) => Ok(Html("<div class=\"alert\">Configuration reloaded</div>").into_response()),
        Err(ConfigurationError::SessionKeyChanged) => Err(UiError::new(
            StatusCode::CONFLICT,
            "session_key cannot be changed while running",
        )),
        Err(ConfigurationError::StartupChanged) => Err(UiError::new(
            StatusCode::CONFLICT,
            "Startup settings changed; restart the application to apply them. The previous configuration is still active.",
        )),
        Err(error) => {
            error!("Failed to reload config: {error}");
            Err(UiError::invalid("Invalid configuration"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(prefer_best_version: bool) -> SettingsFormTemplate {
        SettingsFormTemplate {
            server_id: "server".to_string(),
            public_address: "http://localhost:8096".to_string(),
            server_name: "Jellyswarrm".to_string(),
            include_server_name_in_media: false,
            auto_create_users_on_login: true,
            deduplicate_media: true,
            prefer_best_version,
            ui_route: "admin".to_string(),
        }
    }

    #[test]
    fn settings_form_does_not_render_library_merging_control() {
        let html = form(false).render().unwrap();

        assert!(!html.contains("name=\"merge_libraries\""));
    }

    #[test]
    fn settings_form_renders_media_deduplication_control() {
        let html = form(false).render().unwrap();

        assert!(html.contains("name=\"deduplicate_media\""));
        assert!(html.contains("name=\"deduplicate_media\" value=\"true\" checked"));
    }

    /// The `<input>` tag carrying `name`, so assertions don't depend on attribute order.
    fn input_tag<'a>(html: &'a str, name: &str) -> &'a str {
        let name_attr = format!("name=\"{name}\"");
        let at = html.find(&name_attr).expect("input not rendered");
        let start = html[..at].rfind("<input").expect("not inside an input");
        let end = at + html[at..].find('>').expect("unterminated input");
        &html[start..=end]
    }

    #[test]
    fn settings_form_renders_best_version_control() {
        let unchecked = form(false).render().unwrap();
        let input = input_tag(&unchecked, "prefer_best_version");
        assert!(input.contains("value=\"true\""));
        assert!(!input.contains("checked"));

        let checked = form(true).render().unwrap();
        assert!(input_tag(&checked, "prefer_best_version").contains("checked"));
    }

    #[test]
    fn unchecked_best_version_switch_saves_as_disabled() {
        let form: SettingsUpdate = serde_json::from_value(serde_json::json!({
            "public_address": "https://proxy",
            "server_name": "Swarm"
        }))
        .unwrap();
        assert!(!form.prefer_best_version);
        let form: SettingsUpdate = serde_json::from_value(serde_json::json!({
            "public_address": "https://proxy",
            "server_name": "Swarm",
            "prefer_best_version": true
        }))
        .unwrap();
        assert!(form.prefer_best_version);
    }

    #[tokio::test]
    async fn save_settings_requires_valid_argon2id_admin_password() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::new(dir.path().to_path_buf());
        let hashed =
            crate::auth::credentials::hash_argon2_password_async(Password::from("top-secret"))
                .await
                .unwrap();
        let cfg = crate::config::AppConfig {
            password: Password::from(hashed),
            ..Default::default()
        };
        std::fs::write(&paths.config, toml::to_string_pretty(&cfg).unwrap()).unwrap();
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        crate::persistence::MIGRATOR.run(&pool).await.unwrap();
        let fixture = crate::test_support::adapters::AdapterFixture::new(pool, cfg).await;
        let state = ManagementState {
            configuration: crate::config::service::ConfigurationService::new(
                fixture.config.clone(),
                paths,
            ),
            ..fixture.management.clone()
        };

        let rejected = save_settings(
            State(state.clone()),
            Form(SaveSettingsForm {
                public_address: "https://evil".into(),
                server_name: "Hacked".into(),
                include_server_name_in_media: true,
                auto_create_users_on_login: true,
                deduplicate_media: true,
                prefer_best_version: false,
                admin_password: "wrong".into(),
            }),
        )
        .await;
        assert_eq!(rejected.status(), StatusCode::FORBIDDEN);
        assert_eq!(fixture.config.read().await.server_name, "Jellyswarrm Proxy");

        let ok = save_settings(
            State(state),
            Form(SaveSettingsForm {
                public_address: "https://good".into(),
                server_name: "Verified Swarm".into(),
                include_server_name_in_media: true,
                auto_create_users_on_login: true,
                deduplicate_media: true,
                prefer_best_version: false,
                admin_password: "top-secret".into(),
            }),
        )
        .await;
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(fixture.config.read().await.server_name, "Verified Swarm");
    }
}

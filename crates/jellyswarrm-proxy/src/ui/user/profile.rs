//! The profile page, where users change their password.
use askama::Template;
use axum::{
    extract::State,
    response::{Html, IntoResponse},
    Form,
};
use serde::Deserialize;
use tracing::error;

use crate::{
    auth::mapping_authentication::MappingAuthenticationError,
    domain::security::Password,
    ui::{auth::AuthenticatedUser, state::ManagementState},
};

#[derive(Template)]
#[template(path = "user/user_profile.html")]
pub(crate) struct UserProfileTemplate {
    pub(crate) username: String,
    pub(crate) ui_route: String,
}

#[derive(Deserialize)]
pub(crate) struct ChangePasswordForm {
    pub(crate) current_password: Password,
    pub(crate) new_password: Password,
    pub(crate) confirm_password: Password,
}

pub(crate) async fn get_user_profile(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
) -> impl IntoResponse {
    let template = UserProfileTemplate {
        username: user.username,
        ui_route: state.paths.ui_route(),
    };

    crate::ui::render(template)
}

/// htmx swaps only successful responses into the page.
fn problem(message: &str) -> Html<String> {
    Html(format!(
        r#"
            <div role="alert" style="background-color: #c62828; color: white; padding: 0.75rem; border-radius: 0.25rem;">
                <i class="fas fa-exclamation-circle" style="margin-right: 0.5rem;"></i> {message}
            </div>
        "#
    ))
}

pub(crate) async fn post_user_password(
    State(state): State<ManagementState>,
    AuthenticatedUser(user): AuthenticatedUser,
    Form(form): Form<ChangePasswordForm>,
) -> Html<String> {
    if form.new_password != form.confirm_password {
        return problem("New passwords do not match");
    }
    let changed = state.mapping_authenticator.change_password(
        &user.id,
        &state.server_storage,
        form.current_password,
        form.new_password,
    );
    match changed.await {
        Ok(true) => Html(format!(
            r#"
                <div role="alert" style="background-color: #2e7d32; color: white; padding: 0.75rem; border-radius: 0.25rem;">
                    <i class="fas fa-check-circle" style="margin-right: 0.5rem;"></i> Password updated successfully
                </div>
                <script>
                    document.getElementById("password_form").reset();
                    setTimeout(function() {{
                        alert("Password changed successfully. You will be logged out.");
                        window.location.href = "/{}/logout";
                    }}, 100);
                </script>
            "#,
            state.paths.ui_route()
        )),
        Ok(false) => problem("Incorrect current password"),
        Err(MappingAuthenticationError::Storage(error)) => {
            error!("Failed to update password: {error}");
            problem("Database error")
        }
        Err(error) => {
            error!("A mapped server did not change the password: {error}");
            problem("Not every connected server could change the password, so your Jellyswarrm password stays the same. Check that the servers are reachable, or reconnect them from Connected Servers, then repeat this with the same new password.")
        }
    }
}

#[cfg(test)]
mod tests {
    use wiremock::{
        matchers::{body_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    use crate::{
        auth::service::CredentialFormat,
        domain::security::{EncryptedPassword, EncryptionKey},
        test_support::{adapters::AdapterFixture, MediaFixture},
        ui::auth::{UiUser, UserRole},
    };

    use super::*;

    fn accepted_login() -> serde_json::Value {
        serde_json::json!({
            "AccessToken": "temporary-token", "ServerId": "backend",
            "User": {"Id": "remote-id", "Name": "remote", "ServerId": "backend",
                "Policy": {"IsAdministrator": false, "SyncPlayAccess": "None"}},
            "SessionInfo": {"UserId": "remote-id", "UserName": "remote", "ServerId": "backend"}
        })
    }

    async fn password_change_with_legacy_mapping(
        backend_status: u16,
        ambiguous: &str,
        raw_admin_key: bool,
    ) {
        let upstream = MockServer::start().await;
        let fixture = MediaFixture::in_memory().await;
        let server = fixture.add_server("Backend", &upstream.uri(), 100).await;
        let users = fixture.user_authorization.clone();
        let local = users.create_user("local", &"before".into()).await.unwrap();
        let mapping = users
            .add_server_mapping(&local.id, &server, "remote", &"".into())
            .await
            .unwrap();
        let stored = if raw_admin_key {
            let key = EncryptionKey::from_password("admin");
            key.encrypt(&ambiguous.into()).unwrap()
        } else {
            EncryptedPassword::from_raw(ambiguous.into())
        };
        users.make_legacy(mapping, stored.as_str()).await;
        users
            .migrate_admin_mappings(&crate::auth::credentials::legacy_admin_keys(
                &"admin".into(),
            ))
            .await
            .unwrap();
        let state = AdapterFixture::from_media(fixture).await.management;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_json(
                serde_json::json!({"Username": "remote", "Pw": ambiguous}),
            ))
            .respond_with(ResponseTemplate::new(backend_status).set_body_json(accepted_login()))
            .expect(if raw_admin_key { 0 } else { 1 })
            .mount(&upstream)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .expect(if backend_status == 200 && !raw_admin_key {
                1
            } else {
                0
            })
            .mount(&upstream)
            .await;
        let response = post_user_password(
            State(state.clone()),
            AuthenticatedUser(UiUser {
                id: local.id.clone(),
                username: "local".into(),
                local_credential: local.local_credential.clone(),
                role: UserRole::User,
            }),
            Form(ChangePasswordForm {
                current_password: "before".into(),
                new_password: "after".into(),
                confirm_password: "after".into(),
            }),
        )
        .await
        .into_response();
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .unwrap();
        let html = std::str::from_utf8(&body).unwrap();
        let mapping = state
            .user_authorization
            .get_server_mapping(&local.id, server.id)
            .await
            .unwrap()
            .unwrap();
        if backend_status == 200 || raw_admin_key {
            assert!(html.contains("Password updated successfully"), "{html}");
            assert_eq!(mapping.credential_format, CredentialFormat::SessionV1);
            assert!(state
                .user_authorization
                .verify_user_password(&local.id, &"after".into())
                .await
                .unwrap());
            assert!(!state
                .user_authorization
                .verify_user_password(&local.id, &"before".into())
                .await
                .unwrap());
        } else {
            assert!(
                html.contains("reconnect them from Connected Servers"),
                "{html}"
            );
            assert!(html.contains("your Jellyswarrm password stays the same"));
            assert_eq!(mapping.credential_format, CredentialFormat::Legacy);
            assert_eq!(
                state
                    .user_authorization
                    .get_user_by_id(&local.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .local_credential,
                local.local_credential
            );
        }
        let saved = users.decrypt_mapping(&local, &mapping, None).unwrap();
        assert_eq!(saved.secret.as_str(), ambiguous);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let pending = "SELECT COUNT(*) FROM pending_upstream_logouts";
            while sqlx::query_scalar::<_, i64>(pending)
                .fetch_one(&users.pool)
                .await
                .unwrap()
                > 0
            {
                state.mapping_authenticator.drain_logouts().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the validation login was left behind");
    }

    #[tokio::test]
    async fn password_change_reaches_servers_that_share_the_password() {
        let upstream = MockServer::start().await;
        let fixture = MediaFixture::in_memory().await;
        let server = fixture.add_server("Backend", &upstream.uri(), 100).await;
        let users = fixture.user_authorization.clone();
        let local = users.create_user("local", &"before".into()).await.unwrap();
        users
            .add_server_mapping(&local.id, &server, "remote", &"before".into())
            .await
            .unwrap();
        let state = AdapterFixture::from_media(fixture).await.management;
        Mock::given(path("/Users/AuthenticateByName"))
            .and(body_json(
                serde_json::json!({"Username": "remote", "Pw": "before"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(accepted_login()))
            .mount(&upstream)
            .await;
        Mock::given(path("/Users/Password"))
            .and(body_json(
                serde_json::json!({"CurrentPw": "before", "NewPw": "after"}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&upstream)
            .await;
        let Html(html) = post_user_password(
            State(state),
            AuthenticatedUser(UiUser {
                id: local.id.clone(),
                username: "local".into(),
                local_credential: local.local_credential.clone(),
                role: UserRole::User,
            }),
            Form(ChangePasswordForm {
                current_password: "before".into(),
                new_password: "after".into(),
                confirm_password: "after".into(),
            }),
        )
        .await;
        assert!(html.contains("Password updated successfully"), "{html}");
        let mapping = users.get_server_mapping(&local.id, server.id).await;
        let mapping = mapping.unwrap().unwrap();
        let saved = users.decrypt_mapping(&local, &mapping, None).unwrap();
        assert_eq!(saved.secret.as_str(), "after");
        let new = "after".into();
        let changed = users.verify_user_password(&local.id, &new);
        assert!(changed.await.unwrap());
    }

    #[tokio::test]
    async fn password_change_validates_and_upgrades_ambiguous_legacy_password() {
        password_change_with_legacy_mapping(200, "ABCDEFGHIJKLMNOPQRSTabcdefghijklmnopqrst", false)
            .await;
        password_change_with_legacy_mapping(200, "0123456789abcdef0123456789abcdef01234567", false)
            .await;
    }

    #[tokio::test]
    async fn password_change_preserves_credentials_and_explains_failed_validation() {
        password_change_with_legacy_mapping(401, "ABCDEFGHIJKLMNOPQRSTabcdefghijklmnopqrst", false)
            .await;
        password_change_with_legacy_mapping(503, "ABCDEFGHIJKLMNOPQRSTabcdefghijklmnopqrst", false)
            .await;
    }

    #[tokio::test]
    async fn password_change_rekeys_raw_admin_mapping_without_backend_validation() {
        password_change_with_legacy_mapping(503, "backend-password", true).await;
    }
}

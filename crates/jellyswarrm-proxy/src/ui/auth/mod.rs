//! Management UI authentication backend, user roles, and authenticated route context.
use std::sync::Arc;

use crate::domain::user_id::UserId;
use axum::{
    extract::FromRequestParts,
    http::{request::Parts, StatusCode},
};
use axum_login::{AuthUser, AuthnBackend, UserId as AuthUserId};
use serde::{Deserialize, Serialize};
use tokio::task;
use tracing::info;

use crate::{
    auth::service::{LocalCredential, UserAuthorizationService},
    config::AdminCredentials,
};

mod routes;

pub(crate) use routes::router;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) enum UserRole {
    Admin,
    User,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct UiUser {
    pub(crate) id: UserId,
    pub(crate) username: String,
    pub(crate) local_credential: LocalCredential,
    pub(crate) role: UserRole,
}

pub(crate) struct AuthenticatedUser(pub(crate) UiUser);

impl<S> FromRequestParts<S> for AuthenticatedUser
where
    S: Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let auth_session = AuthSession::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

        match auth_session.user().await {
            Some(user) => Ok(AuthenticatedUser(user)),
            None => Err(StatusCode::UNAUTHORIZED),
        }
    }
}

// Here we've implemented `Debug` manually to avoid accidentally logging the
// password hash.
impl std::fmt::Debug for UiUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiUser")
            .field("id", &self.id)
            .field("username", &self.username)
            .field("password", &"[redacted]")
            .field("role", &self.role)
            .finish()
    }
}

impl AuthUser for UiUser {
    type Id = UserId;

    fn id(&self) -> Self::Id {
        self.id.clone()
    }

    fn session_auth_hash(&self) -> &[u8] {
        self.local_credential.session_auth_hash()
    }
}

// This allows us to extract the authentication fields from forms. We use this
// to authenticate requests with the backend.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Credentials {
    pub(crate) username: String,
    pub(crate) password: String,
    pub(crate) next: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Backend {
    credentials: AdminCredentials,
    user_auth: Arc<UserAuthorizationService>,
}

impl Backend {
    pub(crate) fn new(
        credentials: AdminCredentials,
        user_auth: Arc<UserAuthorizationService>,
    ) -> Self {
        Self {
            credentials,
            user_auth,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    TaskJoin(#[from] task::JoinError),
    #[error(transparent)]
    Sqlx(#[from] sqlx::Error),
}

impl AuthnBackend for Backend {
    type User = UiUser;
    type Credentials = Credentials;
    type Error = Error;

    async fn authenticate(
        &self,
        creds: Self::Credentials,
    ) -> Result<Option<Self::User>, Self::Error> {
        let password = creds.password.into();
        info!("Authenticating user: {}", creds.username);
        if creds.username == self.credentials.username() && password == self.credentials.password()
        {
            info!("Admin authentication successful");
            // If the password is correct, we return the default user.
            let user = UiUser {
                id: "admin".into(),
                username: creds.username,
                local_credential: LocalCredential::Password(self.credentials.password().into()),
                role: UserRole::Admin,
            };
            return Ok(Some(user));
        }

        if let Some(user) = self
            .user_auth
            .get_user_by_credentials(&creds.username, &password)
            .await?
        {
            info!("User authentication successful: {}", user.original_username);
            let user = UiUser {
                id: user.id,
                username: user.original_username,
                local_credential: user.local_credential,
                role: UserRole::User,
            };
            return Ok(Some(user));
        }

        info!("Authentication failed for user: {}", creds.username);
        Ok(None)
    }

    async fn get_user(
        &self,
        user_id: &AuthUserId<Self>,
    ) -> Result<Option<Self::User>, Self::Error> {
        if user_id.as_str() == "admin" {
            return Ok(Some(UiUser {
                id: "admin".into(),
                username: self.credentials.username().to_owned(),
                local_credential: LocalCredential::Password(self.credentials.password().into()),
                role: UserRole::Admin,
            }));
        }

        if let Some(user) = self.user_auth.get_user_by_id(user_id).await? {
            let user = UiUser {
                id: user.id,
                username: user.original_username,
                local_credential: user.local_credential,
                role: UserRole::User,
            };
            return Ok(Some(user));
        }

        Ok(None)
    }
}

// We use a type alias for convenience.
//
// Note that we've supplied our concrete backend here.
pub(crate) type AuthSession = axum_login::AuthSession<Backend>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn existing_ui_sessions_keep_their_json_shape_and_authentication_hash() {
        for (id, role) in [
            ("admin", UserRole::Admin),
            ("550e8400e29b41d4a716446655440000", UserRole::User),
        ] {
            let legacy = json!({"id": id, "username": "viewer",
                "local_credential": {"Password": "existing-password-hash"}, "role": role});
            let user: UiUser = serde_json::from_value(legacy.clone()).unwrap();
            assert_eq!(user.id.as_str(), id);
            assert_eq!(user.session_auth_hash(), b"existing-password-hash");
            assert_eq!(serde_json::to_value(user).unwrap(), legacy);
        }
    }
}

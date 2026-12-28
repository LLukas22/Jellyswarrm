//! Change a user's password in Jellyswarrm and on the backends that share it.
use std::sync::Arc;

use jellyfin_api::{error::Error as BackendError, JellyfinClient};

use crate::{
    auth::{
        mapping_authentication::{
            MappingAuthenticationError, MappingAuthenticator, UncommittedLogin,
        },
        service::{CredentialFormat, LocalUser, ServerMapping},
        temporary_login::temporary_client,
    },
    domain::security::Password,
    servers::{Server, ServerStorageService},
};

/// A backend account that uses the password that goes away.
struct SharedAccount {
    server: Server,
    username: String,
    /// Other users can have linked the same account.
    mappings: Vec<ServerMapping>,
}

impl MappingAuthenticator {
    /// Change the password on every backend that shares it, then locally. The
    /// mappings of a backend follow as soon as it has the new password, so they
    /// keep working if a later step fails. Repeating the change completes it.
    /// False if `current` is not the user's password (any more).
    pub(crate) async fn change_password(
        &self,
        user_id: &str,
        servers: &Arc<ServerStorageService>,
        current: Password,
        new: Password,
    ) -> Result<bool, MappingAuthenticationError> {
        let (service, servers) = (self.clone(), servers.clone());
        let user_id = user_id.to_owned();
        // Detached: a client that disconnects must not leave the change half done.
        let change = tokio::spawn(async move {
            service
                .change_everywhere(&user_id, &servers, &current, &new)
                .await
        });
        change.await.map_err(|_| sqlx::Error::WorkerCrashed)?
    }

    async fn change_everywhere(
        &self,
        user_id: &str,
        servers: &ServerStorageService,
        current: &Password,
        new: &Password,
    ) -> Result<bool, MappingAuthenticationError> {
        let Some(user) = self.verified_user(user_id, servers, current).await? else {
            return Ok(false);
        };
        let accounts = self.shared_accounts(&user, servers, current).await?;
        // Automatic logins wait instead of trying the replaced password. The
        // order keeps two changes from waiting for each other.
        let mappings = accounts.iter().flat_map(|account| &account.mappings);
        let mut ids: Vec<i64> = mappings.map(|mapping| mapping.id).collect();
        ids.sort_unstable();
        let mut locks = Vec::with_capacity(ids.len());
        for id in ids {
            locks.push(self.mapping_lock(id).await.lock_owned().await);
        }

        // Sign in everywhere before changing anything, so an unavailable server
        // stops the change early.
        let mut logins = Vec::with_capacity(accounts.len());
        for SharedAccount {
            server, username, ..
        } in &accounts
        {
            let login = match self.open_login(server, username, current).await {
                // An interrupted change may have reached this server.
                Err(MappingAuthenticationError::Backend(BackendError::AuthenticationFailed(_))) => {
                    self.open_login(server, username, new).await?;
                    None
                }
                login => Some(login?),
            };
            logins.push(login);
        }
        for (account, login) in accounts.iter().zip(&logins) {
            if let Some((client, _guard)) = login {
                let changed = client.change_password(current.as_str(), new.as_str());
                if let Err(error) = changed.await {
                    // Only the answer may be lost.
                    let login = self.open_login(&account.server, &account.username, new);
                    if login.await.is_err() {
                        return Err(error.into());
                    }
                }
            }
            let saved = self
                .authorization
                .save_backend_password(&account.mappings, new);
            saved.await?;
        }
        let users = &self.authorization;
        Ok(users.update_user_password(user_id, current, new).await?)
    }

    /// The user, if `password` is theirs. Old mappings may be readable only with
    /// it, so they are upgraded. Where that is ambiguous, the backend decides.
    async fn verified_user(
        &self,
        user_id: &str,
        servers: &ServerStorageService,
        password: &Password,
    ) -> Result<Option<LocalUser>, MappingAuthenticationError> {
        let users = &self.authorization;
        let Some(user) = users.get_user_by_id(user_id).await? else {
            return Ok(None);
        };
        if !user.local_credential.verify_async(password).await? {
            return Ok(None);
        }
        let mappings = users.list_upgraded_mappings(user_id, Some(password));
        for mapping in mappings.await? {
            if mapping.credential_format == CredentialFormat::Legacy {
                let server = servers.get_server_by_id(mapping.server_id).await?;
                let server = server.ok_or(MappingAuthenticationError::MissingServer)?;
                let saved = users.decrypt_mapping(&user, &mapping, Some(password))?;
                let username = mapping.auth.username();
                self.open_login(&server, username, &saved.secret).await?;
                let upgraded = users.upgrade_validated_mapping(&mapping, &saved.secret);
                upgraded.await?;
            }
        }
        Ok(Some(user))
    }

    async fn shared_accounts(
        &self,
        user: &LocalUser,
        servers: &ServerStorageService,
        password: &Password,
    ) -> Result<Vec<SharedAccount>, MappingAuthenticationError> {
        let users = &self.authorization;
        let mut accounts = Vec::new();
        for own in users.list_server_mappings(&user.id).await? {
            let username = own.auth.username();
            if !users.uses_password(user, &own, username, password) {
                continue;
            }
            let server = servers.get_server_by_id(own.server_id).await?;
            let server = server.ok_or(MappingAuthenticationError::MissingServer)?;
            let mappings = users.mappings_with_password(server.id, username, password);
            accounts.push(SharedAccount {
                mappings: mappings.await?,
                username: username.to_owned(),
                server,
            });
        }
        Ok(accounts)
    }

    /// Sign in on a device of its own. Dropping the guard queues the logout,
    /// which is retried while the server is down.
    async fn open_login(
        &self,
        server: &Server,
        username: &str,
        password: &Password,
    ) -> Result<(JellyfinClient, Option<UncommittedLogin>), MappingAuthenticationError> {
        let client = temporary_client(&self.transport, server, "password")?;
        let login = self.authenticate_client(&client, server, username, password);
        let login = login.await?;
        client.with_token(login.response.access_token).await;
        Ok((client, login.guard))
    }
}

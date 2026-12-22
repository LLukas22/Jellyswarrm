//! Read a host through the accounts users linked to it, for hosts without a
//! usable administrator account. Together the users may see every library or
//! only some, so these reports are marked partial.
use super::{
    collect, failed, file_types, item_types, HostStage, Library, Scan, StatisticsAdministration,
};
use crate::{
    auth::{mapping_authentication::AuthenticatedMapping, temporary_login::temporary_client},
    libraries::service::normalize_library_id,
    servers::Server,
};
use futures_util::{stream, StreamExt};
use jellyfin_api::models::MediaFolder;
use std::{collections::HashSet, future::Future};

impl StatisticsAdministration {
    pub(super) async fn scan_linked(
        &self,
        server: &Server,
        indexed: &HashSet<String>,
        progress: &(impl Fn(HostStage) + Sync),
    ) -> Result<Scan, &'static str> {
        let users = self
            .users
            .mapped_users(server.id)
            .await
            .map_err(|_| "Credential lookup failed")?;
        if users.is_empty() {
            return Err("No admin or linked user account");
        }
        // An unreachable host should not wait for a timeout per user.
        temporary_client(&self.admins.transport, server, "stats")
            .map_err(|_| "Invalid server URL")?
            .get_public_system_info()
            .await
            .map_err(|error| failed(error.into()))?;
        let sign_ins = users
            .iter()
            .map(|user| self.views.sign_in(&user.id, server));
        let logins = few_at_a_time(sign_ins).await;
        let logins: Vec<_> = logins.into_iter().flatten().collect();
        let result = if logins.is_empty() {
            Err("No linked user could sign in")
        } else {
            scan_as(&logins, indexed, progress, self.page_timeout)
                .await
                .map_err(failed)
        };
        for login in logins {
            login.close().await;
        }
        result
    }
}

async fn scan_as(
    logins: &[AuthenticatedMapping],
    indexed: &HashSet<String>,
    progress: &(impl Fn(HostStage) + Sync),
    timeout: std::time::Duration,
) -> anyhow::Result<Scan> {
    // A linked administrator sees everything on their own.
    if let Some(admin) = logins.iter().find(|login| {
        let policy = login.user.policy.as_ref();
        policy.is_some_and(|policy| policy.is_administrator)
    }) {
        let folders = admin.client.get_media_folders(None).await?;
        let libraries = folders.into_iter().map(|folder| library(admin, folder));
        let types = item_types();
        return collect(libraries.collect(), &types, indexed, progress, timeout).await;
    }

    let views = logins.iter().map(|login| async move {
        let folders = login.client.get_media_folders(Some(&login.user.id)).await;
        (login, folders)
    });
    let mut shared: Vec<(MediaFolder, Vec<&AuthenticatedMapping>)> = Vec::new();
    let mut failure = None;
    let mut listed = false;
    for (login, folders) in few_at_a_time(views).await {
        let folders = match folders {
            Ok(folders) => folders,
            Err(error) => {
                failure = Some(error);
                continue;
            }
        };
        listed = true;
        for folder in folders.into_iter().filter(holds_media) {
            let id = normalize_library_id(&folder.id);
            match shared
                .iter_mut()
                .find(|(known, _)| normalize_library_id(&known.id) == id)
            {
                Some((_, viewers)) => viewers.push(login),
                None => shared.push((folder, vec![login])),
            }
        }
    }
    if let Some(error) = failure.filter(|_| !listed) {
        return Err(error.into());
    }

    let mut libraries = Vec::new();
    for (folder, viewers) in shared {
        libraries.push(library(widest(&viewers, &folder.id).await, folder));
    }
    // The index lists everything these users see. Only files have sizes.
    let types = if indexed.is_empty() {
        item_types()
    } else {
        file_types()
    };
    let mut scan = collect(libraries, &types, indexed, progress, timeout).await?;
    scan.partial = true;
    Ok(scan)
}

/// Results in the order of `requests`, with at most four in flight.
async fn few_at_a_time<F: Future>(requests: impl Iterator<Item = F>) -> Vec<F::Output> {
    let requests: Vec<_> = requests.collect();
    stream::iter(requests).buffered(4).collect().await
}

fn library(login: &AuthenticatedMapping, folder: MediaFolder) -> Library<'_> {
    Library {
        client: &login.client,
        user_id: &login.user.id,
        folder,
    }
}

/// Live TV has no files, and playlists only repeat items of other libraries.
fn holds_media(folder: &MediaFolder) -> bool {
    let kind = folder.collection_type.as_deref().unwrap_or_default();
    !["livetv", "playlists"]
        .iter()
        .any(|skipped| kind.eq_ignore_ascii_case(skipped))
}

/// The viewer who sees the most items: parental controls can hide some of a
/// library. Reading it once keeps the scan as cheap as an administrator's.
async fn widest<'a>(
    viewers: &[&'a AuthenticatedMapping],
    library: &str,
) -> &'a AuthenticatedMapping {
    if let [only] = viewers {
        return only;
    }
    let counts = viewers.iter().map(|login| async move {
        let items = login.client.get_items(
            &login.user.id,
            Some(library),
            true,
            Some(item_types()),
            Some(1),
            None,
            None,
            None,
            None,
            Some(false),
            None,
        );
        items.await.map_or(-1, |page| page.total_record_count)
    });
    let counts = few_at_a_time(counts).await;
    let most = counts
        .iter()
        .enumerate()
        .max_by_key(|(index, count)| (**count, std::cmp::Reverse(*index)))
        .map_or(0, |(index, _)| index);
    viewers[most]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::temporary_login::AdminLogins;
    use crate::{
        application::library_views::LibraryViews,
        auth::{mapping_authentication::MappingAuthenticator, UserAuthorizationService},
        config::MediaStreamingMode,
        domain::security::{encrypt_password, HashedPassword, MappingEncryptionKey, Password},
        libraries::VirtualLibraryService,
        media::MediaStorageService,
        persistence::MIGRATOR,
        servers::ServerStorageService,
        statistics::StatisticsService,
    };
    use serde_json::{json, Value};
    use std::sync::Arc;
    use wiremock::{
        matchers::{body_partial_json, method, path, query_param},
        Mock, MockServer, ResponseTemplate,
    };

    async fn reply(upstream: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(upstream)
            .await;
    }

    async fn library(upstream: &MockServer, user: &str, id: &str, movies: &[&str]) {
        let items: Vec<_> = movies
            .iter()
            .map(|id| {
                json!({"Id": id, "Name": id, "Type": "Movie",
                    "MediaSources": [{"Id": id, "Size": 10}]})
            })
            .collect();
        Mock::given(path(format!("/Users/{user}/Items")))
            .and(query_param("ParentId", id))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "Items": items, "TotalRecordCount": movies.len()
            })))
            .mount(upstream)
            .await;
    }

    #[tokio::test]
    async fn hosts_without_an_admin_are_read_through_every_linked_user() {
        let upstream = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let admin_password = Password::from("admin-key");
        let key: HashedPassword = (&admin_password).into();
        let servers = Arc::new(ServerStorageService::new(pool.clone()));
        let users = Arc::new(UserAuthorizationService::with_mapping_key(
            pool.clone(),
            MappingEncryptionKey::from_session_key(&[7; 64]).unwrap(),
            key.clone(),
        ));
        let libraries = Arc::new(VirtualLibraryService::new(
            pool.clone(),
            (*servers).clone(),
            MediaStorageService::new(pool.clone()),
        ));
        let authenticator =
            MappingAuthenticator::new(users.clone(), reqwest::Client::new(), admin_password);
        let administration = StatisticsAdministration::new(
            servers.clone(),
            users.clone(),
            LibraryViews::new(Arc::default(), libraries, users.clone(), authenticator),
            Arc::new(StatisticsService::new(pool)),
            AdminLogins::new(servers.clone(), key.clone(), reqwest::Client::new()),
            std::time::Duration::from_secs(5),
        );
        let id = servers
            .add_server("Host", &upstream.uri(), 1, MediaStreamingMode::Proxy)
            .await
            .unwrap();
        let server = servers.get_server_by_id(id).await.unwrap().unwrap();
        let scan = || administration.scan_host(&server, &|_| {});
        assert_eq!(scan().await.err(), Some("No admin or linked user account"));

        reply(
            &upstream,
            "/System/Info/Public",
            json!({"Id": "host", "ServerName": "Host", "Version": "10.11.0"}),
        )
        .await;
        let folder = |id: &str| json!({"Id": id, "Name": id, "CollectionType": "movies"});
        let playlists = json!({"Id": "lists", "Name": "Lists", "CollectionType": "playlists"});
        for (name, views) in [
            ("child", json!([folder("films"), playlists])),
            ("adult", json!([folder("films")])),
            ("guest", json!([folder("shorts")])),
        ] {
            let user = users.get_or_create_user(name, &name.into()).await.unwrap();
            users
                .add_server_mapping(&user.id, &server, name, &name.into(), Some(&key))
                .await
                .unwrap();
            Mock::given(path("/Users/AuthenticateByName"))
                .and(body_partial_json(json!({"Username": name})))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "AccessToken": name,
                    "User": {"Id": name, "Name": name, "Policy": {"IsAdministrator": false}}
                })))
                .mount(&upstream)
                .await;
            let views = json!({"Items": views});
            reply(&upstream, &format!("/Users/{name}/Views"), views).await;
        }
        library(&upstream, "child", "films", &["a"]).await;
        library(&upstream, "adult", "films", &["a", "b"]).await;
        library(&upstream, "guest", "shorts", &["c"]).await;

        let result = scan().await.unwrap();
        assert!(result.partial);
        assert_eq!(result.items.len(), 3);
        assert_eq!(result.items.iter().map(|item| item.bytes).sum::<u64>(), 30);
        let names: Vec<_> = result.libraries.iter().map(|(name, ..)| name).collect();
        assert_eq!(names, ["films", "shorts"]);
        let requests = upstream.received_requests().await.unwrap();
        let logouts = requests
            .iter()
            .filter(|r| r.url.path() == "/Sessions/Logout");
        assert_eq!(logouts.count(), 3);

        // A saved account that lost its administrator role falls back as well.
        let password = encrypt_password(&"guest".into(), &key).unwrap();
        servers
            .add_server_admin(id, "guest", &password)
            .await
            .unwrap();
        assert!(scan().await.unwrap().partial);
    }
}

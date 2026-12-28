//! Limit which libraries of each server a user sees, under `/ui/libraries/access`.
use std::collections::HashMap;

use askama::Template;
use axum::extract::{Path, Query, State};
use jellyswarrm_media::ServerId;
use serde::Deserialize;

use crate::{
    domain::user_id::UserId,
    libraries::{models::UserServerLibraryPolicy, service::normalize_library_id},
    servers::Server,
    ui::{render, state::ManagementState, UiError, UiResult},
};

#[derive(Template)]
#[template(path = "admin/library_access.html")]
struct LibraryAccessTemplate {
    limited: Vec<LimitedUser>,
    /// Users who see everything, offered for limiting.
    unlimited: Vec<UnlimitedUser>,
    selected: Option<SelectedUser>,
    saved: bool,
    ui_route: String,
}

struct LimitedUser {
    id: UserId,
    username: String,
    server_names: String,
    selected: bool,
}

struct UnlimitedUser {
    id: UserId,
    username: String,
    selected: bool,
}

struct SelectedUser {
    id: UserId,
    username: String,
    servers: Vec<ServerAccess>,
}

struct ServerAccess {
    id: ServerId,
    name: String,
    allow_all: bool,
    visible: usize,
    libraries: Vec<LibraryOption>,
    /// Allowed, but not reported by the server right now. Saving must keep them.
    missing_library_ids: Vec<String>,
}

struct LibraryOption {
    id: String,
    name: String,
    collection_type: String,
    allowed: bool,
}

async fn access_page(
    state: &ManagementState,
    selected_id: Option<UserId>,
    saved: bool,
) -> UiResult {
    let mut users = state.user_authorization.list_users().await?;
    users.sort_by_cached_key(|user| user.original_username.to_lowercase());
    let mut servers = state.server_storage.list_servers().await?;
    servers.sort_by_cached_key(|server| server.name.to_lowercase());
    let restricted = state
        .virtual_library_service
        .list_restricted_servers()
        .await?;

    let selected_user = match &selected_id {
        Some(id) => users.iter().find(|user| user.id == *id),
        None => users.iter().find(|user| restricted.contains_key(&user.id)),
    };
    let selected = match selected_user {
        Some(user) => Some(SelectedUser {
            id: user.id.clone(),
            username: user.original_username.clone(),
            servers: server_access(state, &user.id, &servers).await?,
        }),
        None => None,
    };

    let mut limited = Vec::new();
    let mut unlimited = Vec::new();
    for user in &users {
        let is_selected = selected.as_ref().is_some_and(|s| s.id == user.id);
        if let Some(server_ids) = restricted.get(&user.id) {
            limited.push(LimitedUser {
                id: user.id.clone(),
                username: user.original_username.clone(),
                server_names: servers
                    .iter()
                    .filter(|server| server_ids.contains(&server.id))
                    .map(|server| server.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                selected: is_selected,
            });
        } else {
            unlimited.push(UnlimitedUser {
                id: user.id.clone(),
                username: user.original_username.clone(),
                selected: is_selected,
            });
        }
    }

    Ok(render(LibraryAccessTemplate {
        limited,
        unlimited,
        selected,
        saved,
        ui_route: state.paths.ui_route(),
    }))
}

/// The user's mapped servers in the order of `servers`.
async fn server_access(
    state: &ManagementState,
    user_id: &UserId,
    servers: &[Server],
) -> Result<Vec<ServerAccess>, sqlx::Error> {
    let mappings = state
        .user_authorization
        .list_server_mappings(user_id)
        .await?;
    let mut policies = state
        .virtual_library_service
        .list_user_library_policies(user_id)
        .await?;
    let discovered = state
        .virtual_library_service
        .list_discovered_libraries()
        .await?;

    let mut access = Vec::with_capacity(mappings.len());
    for server in servers {
        if !mappings.iter().any(|m| m.server_id == server.id) {
            continue;
        }
        let UserServerLibraryPolicy {
            allow_all_libraries: allow_all,
            allowed_library_ids: mut allowed_ids,
        } = policies.remove(&server.id).unwrap_or_default();
        // Already sorted by name.
        let libraries: Vec<LibraryOption> = discovered
            .iter()
            .filter(|library| library.server_id == server.id)
            .map(|library| {
                let id = normalize_library_id(&library.original_library_id);
                LibraryOption {
                    allowed: allowed_ids.remove(&id) || allow_all,
                    id,
                    name: library.name.clone(),
                    collection_type: library.collection_type.clone(),
                }
            })
            .collect();
        access.push(ServerAccess {
            id: server.id,
            name: server.name.clone(),
            allow_all,
            visible: libraries.iter().filter(|library| library.allowed).count(),
            libraries,
            missing_library_ids: allowed_ids.into_iter().collect(),
        });
    }
    Ok(access)
}

#[derive(Deserialize)]
pub(crate) struct LibraryAccessQuery {
    user_id: Option<UserId>,
}

pub(crate) async fn library_access_page(
    State(state): State<ManagementState>,
    Query(query): Query<LibraryAccessQuery>,
) -> UiResult {
    access_page(&state, query.user_id, false).await
}

pub(crate) async fn save_library_access(
    State(state): State<ManagementState>,
    Path(user_id): Path<UserId>,
    body: String,
) -> UiResult {
    state
        .virtual_library_service
        .set_user_library_policies(&user_id, &parse_policies(&body))
        .await
        .map_err(UiError::failed("Failed to save library access"))?;
    state.catalog_snapshots.invalidate_all();
    access_page(&state, Some(user_id), true).await
}

/// Reads `access_<server>=all|selected` and `library_<server>=<library>`.
/// Servers without an `access` field stay untouched.
fn parse_policies(body: &str) -> HashMap<ServerId, UserServerLibraryPolicy> {
    let server_id = |key: &str, prefix: &str| {
        let id = key.strip_prefix(prefix)?.parse().ok()?;
        Some(ServerId::new(id))
    };
    let mut policies: HashMap<ServerId, UserServerLibraryPolicy> = HashMap::new();
    let mut libraries = Vec::new();
    for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
        if let Some(server) = server_id(&key, "access_") {
            policies.entry(server).or_default().allow_all_libraries = value == "all";
        } else if let Some(server) = server_id(&key, "library_") {
            libraries.push((server, value));
        }
    }
    for (server, library) in libraries {
        if let Some(policy) = policies.get_mut(&server) {
            policy.allowed_library_ids.insert(library.into_owned());
        }
    }
    policies
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{AppConfig, MediaStreamingMode},
        libraries::models::DiscoveredLibrary,
        persistence::MIGRATOR,
        test_support::adapters::AdapterFixture,
        ui::admin::libraries::libraries_page,
    };

    async fn body_text(response: impl axum::response::IntoResponse) -> String {
        let response = response.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn libraries_page_includes_virtual_libraries_and_user_access_subnav() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = AdapterFixture::new(pool, AppConfig::default())
            .await
            .management;

        let html = body_text(libraries_page(State(state)).await).await;
        assert!(html.contains("Virtual libraries"));
        assert!(html.contains("User access"));
        assert!(html.contains("/libraries/access"));
        assert!(html.contains("aria-current=\"page\""));
    }

    #[tokio::test]
    async fn library_access_page_lists_only_limited_users_and_saves_all_servers_at_once() {
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = AdapterFixture::new(pool, AppConfig::default())
            .await
            .management;

        let home_id = state
            .server_storage
            .add_server(
                "HomeBox",
                "http://home.test",
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let friend_id = state
            .server_storage
            .add_server(
                "FriendVault",
                "http://friend.test",
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();
        let home = state
            .server_storage
            .get_server_by_id(home_id)
            .await
            .unwrap()
            .unwrap();
        let friend = state
            .server_storage
            .get_server_by_id(friend_id)
            .await
            .unwrap()
            .unwrap();

        state
            .virtual_library_service
            .track_discovered_libraries(&[
                DiscoveredLibrary {
                    server_id: home_id,
                    original_library_id: "anime-1".into(),
                    name: "Anime".into(),
                    collection_type: "".into(),
                },
                DiscoveredLibrary {
                    server_id: home_id,
                    original_library_id: "movies-1".into(),
                    name: "Movies".into(),
                    collection_type: "movies".into(),
                },
                DiscoveredLibrary {
                    server_id: friend_id,
                    original_library_id: "docs-1".into(),
                    name: "Documentaries".into(),
                    collection_type: "movies".into(),
                },
            ])
            .await
            .unwrap();

        let alice = state
            .user_authorization
            .create_user("alice", &"pw".into())
            .await
            .unwrap();
        let bob = state
            .user_authorization
            .create_user("bob", &"pw".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&alice.id, &home, "alice-home", &"p1".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&alice.id, &friend, "alice-friend", &"p2".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&bob.id, &home, "bob", &"p3".into())
            .await
            .unwrap();

        let page = |user_id: Option<UserId>| {
            library_access_page(State(state.clone()), Query(LibraryAccessQuery { user_id }))
        };
        let save =
            |body: String| save_library_access(State(state.clone()), Path(alice.id.clone()), body);
        let limited_row = |id: &UserId| format!("access?user_id={id}\"");

        // Nobody is limited, so nobody is listed or preselected.
        let initial = body_text(page(None).await).await;
        assert!(initial.contains("Everyone sees all libraries"));
        assert!(!initial.contains(&limited_row(&alice.id)));

        let editor = body_text(page(Some(alice.id.clone())).await).await;
        assert!(editor.contains("HomeBox") && editor.contains("FriendVault"));
        assert!(editor.contains("2 of 2 visible") && editor.contains("1 of 1 visible"));

        // One save covers every server and keeps a library its server does not list.
        let restricted = body_text(
            save(format!(
                "access_{home_id}=selected&library_{home_id}=anime-1&library_{home_id}=gone-1\
                 &access_{friend_id}=selected"
            ))
            .await,
        )
        .await;
        assert!(restricted.contains("1 of 2 visible") && restricted.contains("0 of 1 visible"));
        assert!(restricted.contains("FriendVault, HomeBox"));
        assert!(restricted.contains("value=\"gone-1\""));
        assert!(restricted.contains(&limited_row(&alice.id)));
        assert!(!restricted.contains(&limited_row(&bob.id)));

        // Servers missing from the form keep their policy.
        let friend_open = body_text(save(format!("access_{friend_id}=all")).await).await;
        assert!(friend_open.contains("1 of 2 visible") && friend_open.contains("1 of 1 visible"));

        let restored = body_text(save(format!("access_{home_id}=all")).await).await;
        assert!(restored.contains("2 of 2 visible"));
        assert!(!restored.contains(&limited_row(&alice.id)));
    }
}

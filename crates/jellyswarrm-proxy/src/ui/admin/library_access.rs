//! Manage per-user, per-server library access policies under `/ui/libraries/access`.
use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::{
    extract::{Path, State},
    response::IntoResponse,
};
use jellyswarrm_media::ServerId;
use tracing::error;

use crate::{
    libraries::{models::UserServerLibraryPolicy, service::normalize_library_id},
    servers::Server,
    ui::{render, state::ManagementState, UiError, UiResult},
};

#[derive(Template)]
#[template(path = "admin/library_access.html")]
struct LibraryAccessPageTemplate {
    panel: LibraryAccessPanelTemplate,
    ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/library_access_panel.html")]
struct LibraryAccessPanelTemplate {
    users: Vec<AccessUserSummary>,
    selected: Option<SelectedUserAccess>,
    ui_route: String,
}

struct AccessUserSummary {
    id: String,
    username: String,
    restricted_servers: usize,
    selected: bool,
}

struct SelectedUserAccess {
    id: String,
    username: String,
    restricted_servers: usize,
    servers: Vec<ServerAccessView>,
}

struct ServerAccessView {
    server_id: i64,
    server_name: String,
    mapped_username: String,
    allow_all_libraries: bool,
    allowed_count: usize,
    total_libraries: usize,
    libraries: Vec<LibraryAccessOptionView>,
    saved_message: Option<String>,
}

struct LibraryAccessOptionView {
    library_id: String,
    name: String,
    collection_type: String,
    allowed: bool,
}

async fn build_panel(
    state: &ManagementState,
    selected_user_id: Option<&str>,
    saved_notice: Option<(ServerId, String)>,
) -> Result<LibraryAccessPanelTemplate, sqlx::Error> {
    let mut all_users = state.user_authorization.list_users().await?;
    all_users.sort_by(|a, b| {
        a.original_username
            .to_ascii_lowercase()
            .cmp(&b.original_username.to_ascii_lowercase())
            .then_with(|| a.original_username.cmp(&b.original_username))
    });

    let servers: Vec<Server> = state.server_storage.list_servers().await?;
    let servers_by_id: HashMap<ServerId, &Server> =
        servers.iter().map(|srv| (srv.id, srv)).collect();
    let discovered = state
        .virtual_library_service
        .list_discovered_libraries()
        .await?;

    let mut policies_by_user: HashMap<String, HashMap<ServerId, UserServerLibraryPolicy>> =
        HashMap::with_capacity(all_users.len());
    let mut summaries = Vec::with_capacity(all_users.len());

    let effective_selected_id = match selected_user_id {
        Some(id) if all_users.iter().any(|u| u.id.as_str() == id) => Some(id.to_owned()),
        _ => all_users.first().map(|u| u.id.to_string()),
    };

    for user in &all_users {
        let user_policies = state
            .virtual_library_service
            .list_user_library_policies(&user.id)
            .await?;
        let restricted_servers = user_policies
            .values()
            .filter(|policy| !policy.allow_all_libraries)
            .count();
        summaries.push(AccessUserSummary {
            id: user.id.to_string(),
            username: user.original_username.clone(),
            restricted_servers,
            selected: effective_selected_id.as_deref() == Some(user.id.as_str()),
        });
        policies_by_user.insert(user.id.to_string(), user_policies);
    }

    let selected = if let Some(user_id) = effective_selected_id.as_deref() {
        if let Some(user) = all_users.iter().find(|u| u.id.as_str() == user_id) {
            let mappings = state
                .user_authorization
                .list_server_mappings(&user.id)
                .await?;
            let user_policies = policies_by_user.remove(user_id).unwrap_or_default();
            let mut server_views = Vec::new();
            let mut restricted_mapped_servers = 0usize;

            for mapping in mappings {
                let Some(server) = servers_by_id.get(&mapping.server_id).copied() else {
                    continue;
                };
                let policy = user_policies.get(&server.id).cloned().unwrap_or_default();
                if !policy.allow_all_libraries {
                    restricted_mapped_servers += 1;
                }
                let mut server_libs: Vec<LibraryAccessOptionView> = discovered
                    .iter()
                    .filter(|lib| lib.server_id == server.id)
                    .map(|lib| {
                        let norm_id = normalize_library_id(&lib.original_library_id);
                        let allowed = policy.allow_all_libraries
                            || policy.allowed_library_ids.contains(&norm_id);
                        LibraryAccessOptionView {
                            library_id: norm_id,
                            name: lib.name.clone(),
                            collection_type: match lib.collection_type.trim() {
                                "" => "mixed".to_string(),
                                ty => ty.to_ascii_lowercase(),
                            },
                            allowed,
                        }
                    })
                    .collect();
                server_libs.sort_by(|a, b| {
                    a.name
                        .to_ascii_lowercase()
                        .cmp(&b.name.to_ascii_lowercase())
                        .then_with(|| a.name.cmp(&b.name))
                });
                let total_libraries = server_libs.len();
                let allowed_count = server_libs.iter().filter(|l| l.allowed).count();
                let saved_message = saved_notice
                    .as_ref()
                    .filter(|(sid, _)| *sid == server.id)
                    .map(|(_, msg)| msg.clone());

                server_views.push(ServerAccessView {
                    server_id: server.id.as_i64(),
                    server_name: server.name.clone(),
                    mapped_username: mapping.auth.username().to_owned(),
                    allow_all_libraries: policy.allow_all_libraries,
                    allowed_count,
                    total_libraries,
                    libraries: server_libs,
                    saved_message,
                });
            }

            server_views.sort_by(|a, b| {
                a.server_name
                    .to_ascii_lowercase()
                    .cmp(&b.server_name.to_ascii_lowercase())
                    .then_with(|| a.server_name.cmp(&b.server_name))
            });

            Some(SelectedUserAccess {
                id: user.id.to_string(),
                username: user.original_username.clone(),
                restricted_servers: restricted_mapped_servers,
                servers: server_views,
            })
        } else {
            None
        }
    } else {
        None
    };

    Ok(LibraryAccessPanelTemplate {
        users: summaries,
        selected,
        ui_route: state.paths.ui_route(),
    })
}

pub(crate) async fn library_access_page(State(state): State<ManagementState>) -> UiResult {
    let panel = build_panel(&state, None, None)
        .await
        .map_err(UiError::failed("Failed to load library access"))?;
    Ok(render(LibraryAccessPageTemplate {
        panel,
        ui_route: state.paths.ui_route(),
    }))
}

pub(crate) async fn get_user_library_access(
    State(state): State<ManagementState>,
    Path(user_id): Path<String>,
) -> UiResult {
    let panel = build_panel(&state, Some(&user_id), None)
        .await
        .map_err(UiError::failed("Failed to load user library access"))?;
    Ok(render(panel))
}

pub(crate) async fn update_user_server_libraries(
    State(state): State<ManagementState>,
    Path((user_id, server_id)): Path<(String, ServerId)>,
    body: String,
) -> UiResult {
    let mut allow_all = false;
    let mut seen = HashSet::new();
    let mut allowed_ids = Vec::new();
    for (k, v) in url::form_urlencoded::parse(body.as_bytes()) {
        if k == "allow_all_libraries" && (v == "true" || v == "1" || v == "on") {
            allow_all = true;
        } else if k == "library_id" {
            let trimmed = normalize_library_id(v.trim());
            if !trimmed.is_empty() && seen.insert(trimmed.clone()) {
                allowed_ids.push(trimmed);
            }
        }
    }

    let message = match state
        .virtual_library_service
        .set_user_server_library_policy(&user_id, server_id, allow_all, &allowed_ids)
        .await
    {
        Ok(()) => {
            state.catalog_snapshots.invalidate_all();
            if allow_all {
                "Saved: all libraries allowed.".to_string()
            } else {
                format!("Saved: {} allowed.", allowed_ids.len())
            }
        }
        Err(error) => {
            error!("Failed to update user library policy: {error}");
            "Failed to save library access.".to_string()
        }
    };

    let panel = build_panel(&state, Some(&user_id), Some((server_id, message)))
        .await
        .map_err(UiError::failed("Failed to reload user library access"))?;
    Ok(render(panel).into_response())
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

    async fn body_text(response: impl IntoResponse) -> String {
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
    async fn library_access_page_lists_users_and_saves_per_server_policies() {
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

        let initial = body_text(library_access_page(State(state.clone())).await).await;
        assert!(initial.contains("alice"));
        assert!(initial.contains("bob"));
        assert!(initial.contains("HomeBox"));
        assert!(initial.contains("FriendVault"));
        assert!(initial.contains("All libraries (2)"));
        assert!(initial.contains("All libraries (1)"));

        let restricted = body_text(
            update_user_server_libraries(
                State(state.clone()),
                Path((alice.id.to_string(), home_id)),
                "library_id=anime-1".to_string(),
            )
            .await,
        )
        .await;
        assert!(restricted.contains("1 of 2 allowed"));
        assert!(restricted.contains("Restricted"));
        assert!(restricted.contains("Saved: 1 allowed."));

        let bob_view = body_text(
            get_user_library_access(State(state.clone()), Path(bob.id.to_string())).await,
        )
        .await;
        assert!(bob_view.contains("Mapped as bob"));
        assert!(bob_view.contains("All libraries (2)"));

        let restored = body_text(
            update_user_server_libraries(
                State(state),
                Path((alice.id.to_string(), home_id)),
                "allow_all_libraries=true&library_id=anime-1".to_string(),
            )
            .await,
        )
        .await;
        assert!(restored.contains("All libraries (2)"));
        assert!(!restored.contains("Restricted"));
        assert!(restored.contains("Saved: all libraries allowed."));
    }
}

//! Limit which libraries of each server a user sees, under `/ui/libraries/access`.
use std::collections::{BTreeSet, HashMap};

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::header::HeaderValue,
    response::{Html, IntoResponse, Response},
};
use jellyswarrm_media::ServerId;
use serde::Deserialize;

use crate::{
    domain::user_id::UserId,
    libraries::service::{normalize_library_id, LimitsByServer},
    servers::Server,
    ui::{
        admin::protection::{
            prompts_from_mapping_protection, MappingProtectionRequirement, PasswordPromptView,
            ProtectionError, SERVER_ADMIN_PASSWORD_FIELD,
        },
        render,
        state::ManagementState,
        UiError, UiResult,
    },
};

#[derive(Template)]
#[template(path = "admin/library_access.html")]
struct LibraryAccessTemplate {
    limited: Vec<ListedUser>,
    /// Users who see everything, offered for limiting.
    unlimited: Vec<ListedUser>,
    selected: Option<SelectedUser>,
    saved: bool,
    ui_route: String,
}

struct ListedUser {
    id: UserId,
    username: String,
    /// Where they are limited.
    server_names: String,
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
    action_password_prompts: Vec<PasswordPromptView>,
}

struct LibraryOption {
    id: String,
    name: String,
    collection_type: String,
    allowed: bool,
}

fn protection_error_popup(err: ProtectionError) -> Response {
    let status = err.status_code();
    let msg = err.to_string();
    let mut response = (status, Html(String::new())).into_response();
    let payload = serde_json::json!({
        "admin-popup": {
            "message": msg,
        }
    })
    .to_string();
    if let Ok(value) = HeaderValue::from_str(&payload) {
        response.headers_mut().insert("HX-Trigger", value);
    }
    response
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
        let limits = restricted.get(&user.id);
        let limits_on = |server: &&Server| limits.is_some_and(|on| on.contains(&server.id));
        let server_names = servers.iter().filter(limits_on).map(|s| s.name.as_str());
        let list = match limits {
            Some(_) => &mut limited,
            None => &mut unlimited,
        };
        list.push(ListedUser {
            id: user.id.clone(),
            username: user.original_username.clone(),
            server_names: server_names.collect::<Vec<_>>().join(", "),
            selected: selected.as_ref().is_some_and(|s| s.id == user.id),
        });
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
    let mut limits = state
        .virtual_library_service
        .configured_limits(user_id)
        .await?;
    let discovered = state
        .virtual_library_service
        .list_discovered_libraries()
        .await?;
    let protected_reqs = state
        .admin_protection
        .protected_admins_for_user(user_id, false)
        .await
        .unwrap_or_default();

    let mut access = Vec::with_capacity(mappings.len());
    for server in servers {
        if !mappings.iter().any(|m| m.server_id == server.id) {
            continue;
        }
        let limit = limits.remove(&server.id).flatten();
        let allow_all = limit.is_none();
        let mut allowed_ids = limit.unwrap_or_default();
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
                    collection_type: library.collection_type.to_ascii_lowercase(),
                }
            })
            .collect();
        let mapping_req = state
            .admin_protection
            .mapping_protection_for_user_server(user_id, server.id, false)
            .await
            .unwrap_or_else(|_| {
                if protected_reqs.is_empty() {
                    MappingProtectionRequirement::None
                } else {
                    MappingProtectionRequirement::FallbackUserAdmins(protected_reqs.clone())
                }
            });
        let action_password_prompts = prompts_from_mapping_protection(mapping_req)
            .into_iter()
            .map(|mut prompt| {
                if prompt.field_name == SERVER_ADMIN_PASSWORD_FIELD {
                    prompt.field_name =
                        format!("{SERVER_ADMIN_PASSWORD_FIELD}_{}", server.id.as_i64());
                }
                prompt
            })
            .collect();
        access.push(ServerAccess {
            id: server.id,
            name: server.name.clone(),
            allow_all,
            visible: libraries.iter().filter(|library| library.allowed).count(),
            libraries,
            missing_library_ids: allowed_ids.into_iter().collect(),
            action_password_prompts,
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
) -> Response {
    let (submitted, params) = parse_limits_and_params(&body);
    let existing = match state
        .virtual_library_service
        .configured_limits(&user_id)
        .await
    {
        Ok(limits) => limits,
        Err(error) => {
            return UiError::failed("Failed to load library access")(error).into_response()
        }
    };

    let changed: LimitsByServer = submitted
        .into_iter()
        .filter(|(server_id, limit)| {
            !limit_equals(
                existing.get(server_id).and_then(Option::as_ref),
                limit.as_ref(),
            )
        })
        .collect();

    let mut changed_ids: Vec<ServerId> = changed.keys().copied().collect();
    changed_ids.sort_by_key(|id| id.as_i64());

    for server_id in changed_ids {
        if let Err(err) = state
            .admin_protection
            .verify_user_server_action_password(&user_id, server_id, &params)
            .await
        {
            return protection_error_popup(err);
        }
    }

    if !changed.is_empty() {
        if let Err(error) = state
            .virtual_library_service
            .set_library_limits(&user_id, &changed)
            .await
        {
            return UiError::failed("Failed to save library access")(error).into_response();
        }
    }

    access_page(&state, Some(user_id), true)
        .await
        .into_response()
}

/// Reads `access_<server>=all|selected` and `library_<server>=<library>`, plus
/// all form parameters (including per-server admin password fields).
/// Servers without an `access` field stay untouched.
fn parse_limits_and_params(body: &str) -> (LimitsByServer, HashMap<String, String>) {
    let server_id = |key: &str, prefix: &str| {
        let id = key.strip_prefix(prefix)?.parse().ok()?;
        Some(ServerId::new(id))
    };
    let mut limits = LimitsByServer::new();
    let mut libraries = Vec::new();
    let mut params = HashMap::new();
    for (key, value) in url::form_urlencoded::parse(body.as_bytes()) {
        if let Some(server) = server_id(&key, "access_") {
            limits.insert(server, (value != "all").then(BTreeSet::new));
        } else if let Some(server) = server_id(&key, "library_") {
            libraries.push((server, value.clone()));
        }
        params.insert(key.into_owned(), value.into_owned());
    }
    for (server, library) in libraries {
        if let Some(Some(allowed)) = limits.get_mut(&server) {
            let normalized = normalize_library_id(library.trim());
            if !normalized.is_empty() {
                allowed.insert(normalized);
            }
        }
    }
    (limits, params)
}

fn normalized_library_set(ids: &BTreeSet<String>) -> BTreeSet<String> {
    ids.iter()
        .map(|id| normalize_library_id(id.trim()))
        .filter(|id| !id.is_empty())
        .collect()
}

fn limit_equals(existing: Option<&BTreeSet<String>>, submitted: Option<&BTreeSet<String>>) -> bool {
    match (existing, submitted) {
        (None, None) => true,
        (Some(a), Some(b)) => normalized_library_set(a) == normalized_library_set(b),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{AppConfig, MediaStreamingMode},
        libraries::models::DiscoveredLibrary,
        persistence::MIGRATOR,
        test_support::adapters::AdapterFixture,
        ui::admin::{libraries::libraries_page, protection::ProtectedAdminRequirement},
    };
    use axum::http::StatusCode;
    use wiremock::{
        matchers::{body_partial_json, method, path},
        Mock, MockServer, ResponseTemplate,
    };

    async fn body_text(response: impl IntoResponse) -> String {
        let response = response.into_response();
        assert_eq!(response.status(), StatusCode::OK);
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

    #[tokio::test]
    async fn library_access_uses_real_server_owner_admins_and_skips_ordinary_users() {
        let casavault_mock = MockServer::start().await;
        let apollo_mock = MockServer::start().await;
        let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
        MIGRATOR.run(&pool).await.unwrap();
        let state = AdapterFixture::new(pool, AppConfig::default())
            .await
            .management;
        let admin_key = state.admins.encryption_key().clone();

        let casavault_id = state
            .server_storage
            .add_server(
                "CasaVault",
                &casavault_mock.uri(),
                100,
                MediaStreamingMode::Proxy,
            )
            .await
            .unwrap();
        let apollo_id = state
            .server_storage
            .add_server(
                "Apollo",
                &apollo_mock.uri(),
                50,
                MediaStreamingMode::Redirect,
            )
            .await
            .unwrap();

        // Configure service accounts (must NOT be prompted when real owner admins exist).
        state
            .server_storage
            .add_server_admin(
                casavault_id,
                "jellyswarrmadmin",
                &admin_key.encrypt(&"svc-cv-pw".into()).unwrap(),
            )
            .await
            .unwrap();
        state
            .server_storage
            .add_server_admin(
                apollo_id,
                "jellyswarrm",
                &admin_key.encrypt(&"svc-ap-pw".into()).unwrap(),
            )
            .await
            .unwrap();

        let casavault = state
            .server_storage
            .get_server_by_id(casavault_id)
            .await
            .unwrap()
            .unwrap();
        let apollo = state
            .server_storage
            .get_server_by_id(apollo_id)
            .await
            .unwrap()
            .unwrap();

        state
            .virtual_library_service
            .track_discovered_libraries(&[
                DiscoveredLibrary {
                    server_id: casavault_id,
                    original_library_id: "anime-1".into(),
                    name: "Anime".into(),
                    collection_type: "".into(),
                },
                DiscoveredLibrary {
                    server_id: casavault_id,
                    original_library_id: "movies-1".into(),
                    name: "Movies".into(),
                    collection_type: "movies".into(),
                },
                DiscoveredLibrary {
                    server_id: apollo_id,
                    original_library_id: "shows-1".into(),
                    name: "Shows".into(),
                    collection_type: "tvshows".into(),
                },
            ])
            .await
            .unwrap();

        let ansh = state
            .user_authorization
            .create_user("ansh", &"pw".into())
            .await
            .unwrap();
        let m_cv_aj = state
            .user_authorization
            .add_server_mapping(&ansh.id, &casavault, "ajprox", &"p1".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&ansh.id, &apollo, "ansh", &"p2".into())
            .await
            .unwrap();
        state
            .user_authorization
            .set_mapping_backend_admin(m_cv_aj, true)
            .await
            .unwrap();

        let ace = state
            .user_authorization
            .create_user("aceofstades", &"pw".into())
            .await
            .unwrap();
        let m_ap_ace = state
            .user_authorization
            .add_server_mapping(&ace.id, &apollo, "aceofstades", &"p3".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&ace.id, &casavault, "rahul", &"p4".into())
            .await
            .unwrap();
        state
            .user_authorization
            .set_mapping_backend_admin(m_ap_ace, true)
            .await
            .unwrap();

        let sid = state
            .user_authorization
            .create_user("Sid", &"pw".into())
            .await
            .unwrap();
        state
            .user_authorization
            .add_server_mapping(&sid.id, &apollo, "Sid", &"p5".into())
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(
                serde_json::json!({"Username": "ajprox", "Pw": "ajprox-pw"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-cv",
                "User": {"Id": "u-cv", "Name": "ajprox", "Policy": {"IsAdministrator": true}}
            })))
            .mount(&casavault_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&casavault_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&casavault_mock)
            .await;

        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .and(body_partial_json(
                serde_json::json!({"Username": "aceofstades", "Pw": "ace-pw"}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "AccessToken": "tok-ap",
                "User": {"Id": "u-ap", "Name": "aceofstades", "Policy": {"IsAdministrator": true}}
            })))
            .mount(&apollo_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Users/AuthenticateByName"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&apollo_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/Sessions/Logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&apollo_mock)
            .await;

        let page_for = |user_id: &UserId| {
            library_access_page(
                State(state.clone()),
                Query(LibraryAccessQuery {
                    user_id: Some(user_id.clone()),
                }),
            )
        };

        // ansh view prompts ajprox on CasaVault and aceofstades on Apollo (never service accounts).
        let ansh_html = body_text(page_for(&ansh.id).await)
            .await
            .replace("&#x27;", "'")
            .replace("&#39;", "'");
        assert!(ansh_html.contains("Admin password for 'ajprox' on CasaVault"));
        assert!(ansh_html.contains("Admin password for 'aceofstades' on Apollo"));
        assert!(!ansh_html.contains("jellyswarrmadmin"));
        assert!(!ansh_html.contains("for 'jellyswarrm'"));

        // aceofstades view prompts aceofstades on Apollo and ajprox on CasaVault.
        let ace_html = body_text(page_for(&ace.id).await)
            .await
            .replace("&#x27;", "'")
            .replace("&#39;", "'");
        assert!(ace_html.contains("Admin password for 'aceofstades' on Apollo"));
        assert!(ace_html.contains("Admin password for 'ajprox' on CasaVault"));
        assert!(!ace_html.contains("jellyswarrmadmin"));
        assert!(!ace_html.contains("for 'jellyswarrm'"));

        // Sid view has zero password prompts and saves with no password.
        let sid_html = body_text(page_for(&sid.id).await).await;
        assert!(!sid_html.contains("Admin password for"));
        assert!(!sid_html.contains("Server admin password for"));
        let sid_saved = body_text(
            save_library_access(
                State(state.clone()),
                Path(sid.id.clone()),
                format!("access_{apollo_id}=selected&library_{apollo_id}=shows-1"),
            )
            .await,
        )
        .await;
        assert!(sid_saved.contains("1 of 1 visible"));
        assert!(sid_saved.contains("Saved"));

        let cv_field = ProtectedAdminRequirement::field_name_for_server(casavault_id);
        let ap_field = ProtectedAdminRequirement::field_name_for_server(apollo_id);
        let svc_cv_field = format!("{SERVER_ADMIN_PASSWORD_FIELD}_{}", casavault_id.as_i64());
        let svc_ap_field = format!("{SERVER_ADMIN_PASSWORD_FIELD}_{}", apollo_id.as_i64());

        // ansh: editing ONLY Apollo (CasaVault sent unchanged as all + checkboxes)
        // rejects missing / ajprox / service admin, accepts ONLY aceofstades's Apollo password.
        let ansh_apollo_only = format!(
            "access_{casavault_id}=all&library_{casavault_id}=anime-1&library_{casavault_id}=movies-1\
             &access_{apollo_id}=selected&library_{apollo_id}=shows-1"
        );
        for bad in [
            ansh_apollo_only.clone(),
            format!("{ansh_apollo_only}&{cv_field}=ajprox-pw"),
            format!("{ansh_apollo_only}&{svc_ap_field}=svc-ap-pw"),
        ] {
            assert_eq!(
                save_library_access(State(state.clone()), Path(ansh.id.clone()), bad)
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let ok_ap = body_text(
            save_library_access(
                State(state.clone()),
                Path(ansh.id.clone()),
                format!("{ansh_apollo_only}&{ap_field}=ace-pw"),
            )
            .await,
        )
        .await;
        assert!(ok_ap.contains("1 of 1 visible"));
        assert!(ok_ap.contains("2 of 2 visible"));
        assert!(ok_ap.contains("Saved"));

        // aceofstades (rahul): editing ONLY CasaVault rejects missing / aceofstades / service admin,
        // accepts ONLY ajprox's CasaVault password.
        let ace_cv_only = format!(
            "access_{casavault_id}=selected&library_{casavault_id}=anime-1\
             &access_{apollo_id}=all&library_{apollo_id}=shows-1"
        );
        for bad in [
            ace_cv_only.clone(),
            format!("{ace_cv_only}&{ap_field}=ace-pw"),
            format!("{ace_cv_only}&{svc_cv_field}=svc-cv-pw"),
        ] {
            assert_eq!(
                save_library_access(State(state.clone()), Path(ace.id.clone()), bad)
                    .await
                    .status(),
                StatusCode::FORBIDDEN
            );
        }
        let ok_cv = body_text(
            save_library_access(
                State(state.clone()),
                Path(ace.id.clone()),
                format!("{ace_cv_only}&{cv_field}=ajprox-pw"),
            )
            .await,
        )
        .await;
        assert!(ok_cv.contains("1 of 2 visible"));
        assert!(ok_cv.contains("Saved"));

        // ansh: editing BOTH CasaVault and Apollo with only one password returns 403
        // and leaves BOTH servers unchanged; supplying both passwords succeeds.
        let ansh_both = format!(
            "access_{casavault_id}=selected&library_{casavault_id}=anime-1\
             &access_{apollo_id}=all&library_{apollo_id}=shows-1"
        );
        assert_eq!(
            save_library_access(
                State(state.clone()),
                Path(ansh.id.clone()),
                format!("{ansh_both}&{cv_field}=ajprox-pw"),
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        let after_failed_both = state
            .virtual_library_service
            .configured_limits(&ansh.id)
            .await
            .unwrap();
        assert!(after_failed_both
            .get(&casavault_id)
            .is_none_or(Option::is_none));
        assert!(after_failed_both
            .get(&apollo_id)
            .is_some_and(Option::is_some));

        let ok_both = body_text(
            save_library_access(
                State(state.clone()),
                Path(ansh.id.clone()),
                format!("{ansh_both}&{cv_field}=ajprox-pw&{ap_field}=ace-pw"),
            )
            .await,
        )
        .await;
        assert!(ok_both.contains("Saved"));
        let after_ok_both = state
            .virtual_library_service
            .configured_limits(&ansh.id)
            .await
            .unwrap();
        assert_eq!(
            after_ok_both.get(&casavault_id).and_then(Option::as_ref),
            Some(&BTreeSet::from(["anime-1".to_string()]))
        );
        assert!(after_ok_both.get(&apollo_id).is_none_or(Option::is_none));
    }
}

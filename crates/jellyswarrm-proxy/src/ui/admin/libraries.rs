//! Manage virtual-library grouping, discovery, and member assignments in the administrative UI.
use std::collections::HashMap;

use askama::Template;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Form,
};
use serde::Deserialize;
use tracing::{error, info};

use crate::{
    application::admin::libraries::{DiscoveryIssue, DiscoveryStage},
    libraries::service::{collection_types_compatible, AssignLibraryError},
    persistence::epochs::LIBRARIES,
    ui::{render, state::ManagementState, UiError, UiResult},
};
use jellyswarrm_media::ServerId;

#[derive(Template)]
#[template(path = "admin/libraries.html")]
pub(crate) struct LibrariesPageTemplate {
    board: String,
    revision: u64,
    pub(crate) merge_libraries: bool,
    pub(crate) has_merge_libraries_error: bool,
    pub(crate) merge_libraries_error: String,
    pub(crate) ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/merge_libraries_control.html")]
struct MergeLibrariesControlTemplate {
    merge_libraries: bool,
    has_merge_libraries_error: bool,
    merge_libraries_error: String,
    ui_route: String,
}

#[derive(Template)]
#[template(path = "admin/library_groups_list.html")]
pub(crate) struct LibraryGroupsListTemplate {
    pub(crate) groups: Vec<LibraryGroupView>,
    pub(crate) discovered_libraries: Vec<DiscoveredLibraryView>,
    pub(crate) ui_route: String,
    pub(crate) discovery_errors: Option<Vec<String>>,
}

pub(crate) struct LibraryGroupView {
    pub(crate) virtual_id: String,
    pub(crate) name: String,
    pub(crate) collection_type: Option<String>,
    pub(crate) members: Vec<LibraryGroupMemberView>,
}

pub(crate) struct LibraryGroupOptionView {
    pub(crate) virtual_id: String,
    pub(crate) name: String,
}

pub(crate) struct LibraryGroupMemberView {
    pub(crate) server_id: i64,
    pub(crate) server_name: String,
    pub(crate) original_library_id: String,
    pub(crate) library_name: String,
}

pub(crate) struct DiscoveredLibraryView {
    pub(crate) server_id: i64,
    pub(crate) server_name: String,
    pub(crate) library_id: String,
    pub(crate) library_name: String,
    pub(crate) collection_type: String,
    pub(crate) assigned_group: Option<String>,
    pub(crate) assignable_groups: Vec<LibraryGroupOptionView>,
}

impl DiscoveredLibraryView {
    pub(crate) fn assignment_block_reason(&self) -> Option<&str> {
        if !self.assignable_groups.is_empty() {
            None
        } else {
            Some("No compatible virtual library. Create an empty virtual library or one with a compatible library type.")
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateGroupForm {
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct AssignLibraryForm {
    pub(crate) group_virtual_id: String,
    pub(crate) server_id: i64,
    pub(crate) library_id: String,
}

#[derive(Deserialize)]
pub(crate) struct RemoveMemberForm {
    pub(crate) server_id: i64,
    pub(crate) library_id: String,
}

#[derive(Deserialize)]
pub(crate) struct RenameGroupForm {
    pub(crate) name: String,
}

#[derive(Deserialize)]
pub(crate) struct UpdateMergeLibrariesForm {
    #[serde(default)]
    pub(crate) merge_libraries: bool,
}

pub(crate) async fn libraries_page(State(state): State<ManagementState>) -> UiResult {
    let merge_libraries = state.settings.read().await.merge_libraries;
    let revision = LIBRARIES.current();
    let board = library_board(&state, None).await?;
    Ok(render(LibrariesPageTemplate {
        board: board.render().map_err(UiError::failed("Template error"))?,
        revision,
        merge_libraries,
        has_merge_libraries_error: false,
        merge_libraries_error: String::new(),
        ui_route: state.paths.ui_route(),
    }))
}

fn render_merge_libraries_control(
    merge_libraries: bool,
    ui_route: String,
    error_message: Option<&str>,
) -> Response {
    let template = MergeLibrariesControlTemplate {
        merge_libraries,
        has_merge_libraries_error: error_message.is_some(),
        merge_libraries_error: error_message.unwrap_or_default().to_string(),
        ui_route,
    };
    render(template)
}

pub(crate) async fn update_merge_libraries(
    State(state): State<ManagementState>,
    Form(form): Form<UpdateMergeLibrariesForm>,
) -> Response {
    let ui_route = state.paths.ui_route();
    let save_result = state
        .configuration
        .set_library_merging(form.merge_libraries)
        .await;

    match save_result {
        Ok(()) => render_merge_libraries_control(form.merge_libraries, ui_route, None),
        Err(error) => {
            error!("Failed to save automatic library merging setting: {error}");
            let current_value = state.settings.read().await.merge_libraries;
            render_merge_libraries_control(
                current_value,
                ui_route,
                Some("Could not save this setting. The previous behavior is still active."),
            )
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct BoardCheck {
    pub(crate) revision: u64,
}

/// The initial page already contains the stored board. Leave it and any
/// in-progress edits alone if discovery has nothing new to display.
pub(crate) async fn check_libraries(
    State(state): State<ManagementState>,
    Query(check): Query<BoardCheck>,
) -> UiResult {
    let issues = state.library_administration.refresh_if_due().await;
    if issues.is_empty() && check.revision == LIBRARIES.current() {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    discovered_board(&state, issues).await
}

pub(crate) async fn library_groups_list(State(state): State<ManagementState>) -> UiResult {
    let issues = state.library_administration.refresh().await;
    discovered_board(&state, issues).await
}

async fn discovered_board(state: &ManagementState, issues: Vec<DiscoveryIssue>) -> UiResult {
    let errors = issues.into_iter().map(discovery_message).collect();
    Ok(render(library_board(state, Some(errors)).await?))
}

async fn updated_board(state: &ManagementState) -> UiResult {
    Ok(render(library_board(state, None).await?))
}

async fn library_board(
    state: &ManagementState,
    discovery_errors: Option<Vec<String>>,
) -> Result<LibraryGroupsListTemplate, sqlx::Error> {
    let configured = state.virtual_library_service.index().await?;
    let server_names = state
        .server_storage
        .list_servers()
        .await?
        .into_iter()
        .map(|server| (server.id, server.name))
        .collect::<HashMap<_, _>>();
    let discovered = state
        .virtual_library_service
        .list_discovered_libraries()
        .await?;
    let mut group_views = Vec::with_capacity(configured.groups.len());
    for (group, records) in &configured.groups {
        let members = records
            .iter()
            .map(|member| LibraryGroupMemberView {
                server_id: member.server_id.as_i64(),
                server_name: server_names
                    .get(&member.server_id)
                    .cloned()
                    .unwrap_or_default(),
                original_library_id: member.original_library_id.clone(),
                library_name: member.library_name.clone(),
            })
            .collect();
        group_views.push(LibraryGroupView {
            virtual_id: group.virtual_id.clone(),
            name: group.name.clone(),
            collection_type: group.collection_type.clone(),
            members,
        });
    }

    let mut discovered_views = discovered
        .into_iter()
        .filter_map(|library| {
            let server_name = server_names.get(&library.server_id)?.clone();
            let collection_type = library.collection_type.trim().to_ascii_lowercase();
            let assigned_group = configured
                .assignment(library.server_id, &library.original_library_id)
                .map(|g| g.name.clone());
            let assignable_groups = group_views
                .iter()
                .filter(|group| {
                    collection_types_compatible(group.collection_type.as_deref(), &collection_type)
                })
                .map(|group| LibraryGroupOptionView {
                    virtual_id: group.virtual_id.clone(),
                    name: group.name.clone(),
                })
                .collect();

            Some(DiscoveredLibraryView {
                server_id: library.server_id.as_i64(),
                server_name,
                library_id: library.original_library_id,
                library_name: library.name,
                collection_type,
                assigned_group,
                assignable_groups,
            })
        })
        .collect::<Vec<_>>();
    discovered_views.sort_by(|left, right| {
        left.server_name
            .cmp(&right.server_name)
            .then_with(|| left.library_name.cmp(&right.library_name))
    });

    Ok(LibraryGroupsListTemplate {
        groups: group_views,
        discovered_libraries: discovered_views,
        ui_route: state.paths.ui_route(),
        discovery_errors,
    })
}

fn discovery_message(issue: DiscoveryIssue) -> String {
    let server = issue.server.unwrap_or_default();
    match issue.stage {
        DiscoveryStage::Servers => "Could not load servers. Library discovery is incomplete.".into(),
        DiscoveryStage::Users => "Could not load mapped users. Library discovery is incomplete.".into(),
        DiscoveryStage::AdminCredentials => format!("{server}: could not load administrator credentials. Library discovery is incomplete."),
        DiscoveryStage::Mapping => format!("{server}: could not load a user mapping. Library discovery is incomplete."),
        DiscoveryStage::Authentication | DiscoveryStage::Inventory => match issue.user {
            Some(user) => format!("{server}: could not refresh libraries for {user}. Showing previously discovered libraries where available."),
            None => format!("{server}: could not fetch a complete library inventory. Showing previously discovered libraries where available."),
        },
        DiscoveryStage::Persistence => format!("{server}: could not save discovered libraries."),
    }
}

pub(crate) async fn create_group(
    State(state): State<ManagementState>,
    Form(form): Form<CreateGroupForm>,
) -> UiResult {
    let name = form.name.trim();
    if name.is_empty() {
        return Err(UiError::invalid("Group name is required"));
    }
    let created = state.virtual_library_service.create_group(name).await;
    let group = created.map_err(|error| {
        error!("Failed to create library group: {error}");
        let exists = error.to_string().contains("UNIQUE constraint failed");
        UiError::invalid(if exists {
            "A group with that name already exists"
        } else {
            "Failed to create library group"
        })
    })?;
    info!("Created library group: {}", group.name);
    updated_board(&state).await
}

pub(crate) async fn delete_group(
    State(state): State<ManagementState>,
    Path(virtual_id): Path<String>,
) -> UiResult {
    let deleted = state
        .virtual_library_service
        .delete_group(&virtual_id)
        .await
        .map_err(UiError::failed("Failed to delete group"))?;
    UiError::ensure_found(deleted, "Group not found")?;
    updated_board(&state).await
}

pub(crate) async fn assign_library(
    State(state): State<ManagementState>,
    Form(form): Form<AssignLibraryForm>,
) -> UiResult {
    let server_id = ServerId::new(form.server_id);
    let libraries = &state.virtual_library_service;
    let library = libraries
        .get_discovered_library(server_id, &form.library_id)
        .await
        .map_err(UiError::failed("Failed to assign library."))?
        .ok_or(UiError::not_found("Real library not found."))?;
    libraries
        .add_member(
            &form.group_virtual_id,
            server_id,
            &form.library_id,
            &library.name,
            &library.collection_type,
        )
        .await
        .map_err(|error| match error {
            AssignLibraryError::CollectionTypeMismatch {
                group_type,
                library_type,
            } => {
                let library_type = if library_type.is_empty() {
                    "mixed"
                } else {
                    &library_type
                };
                let message = format!("This virtual library contains {group_type} libraries, not {library_type} libraries.");
                UiError::new(StatusCode::CONFLICT, message)
            }
            AssignLibraryError::GroupNotFound => UiError::not_found("Virtual library not found."),
            AssignLibraryError::Database(error) => {
                UiError::failed("Failed to assign library.")(error)
            }
        })?;
    updated_board(&state).await
}

pub(crate) async fn rename_group(
    State(state): State<ManagementState>,
    Path(virtual_id): Path<String>,
    Form(form): Form<RenameGroupForm>,
) -> UiResult {
    if form.name.trim().is_empty() {
        return Err(UiError::invalid("Display name is required"));
    }
    let renamed = state
        .virtual_library_service
        .rename_group(&virtual_id, form.name.trim())
        .await
        .map_err(UiError::failed("Failed to rename group"))?;
    UiError::ensure_found(renamed, "Group not found")?;
    updated_board(&state).await
}

pub(crate) async fn remove_member(
    State(state): State<ManagementState>,
    Path(group_virtual_id): Path<String>,
    Form(form): Form<RemoveMemberForm>,
) -> UiResult {
    let server_id = ServerId::new(form.server_id);
    let removed = state
        .virtual_library_service
        .remove_member(&group_virtual_id, server_id, &form.library_id)
        .await
        .map_err(UiError::failed("Failed to remove library"))?;
    UiError::ensure_found(removed, "Library assignment not found")?;
    updated_board(&state).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_control(enabled: bool) -> String {
        MergeLibrariesControlTemplate {
            merge_libraries: enabled,
            has_merge_libraries_error: false,
            merge_libraries_error: String::new(),
            ui_route: "admin".to_string(),
        }
        .render()
        .unwrap()
    }

    fn render_library_board() -> String {
        LibraryGroupsListTemplate {
            groups: vec![LibraryGroupView {
                virtual_id: "group-id".to_string(),
                name: "Movies".to_string(),
                collection_type: Some("movies".to_string()),
                members: vec![LibraryGroupMemberView {
                    server_id: 1,
                    server_name: "Primary".to_string(),
                    original_library_id: "library-id".to_string(),
                    library_name: "Movies".to_string(),
                }],
            }],
            discovered_libraries: vec![DiscoveredLibraryView {
                server_id: 1,
                server_name: "Primary".to_string(),
                library_id: "library-id".to_string(),
                library_name: "Movies".to_string(),
                collection_type: "movies".to_string(),
                assigned_group: Some("Movies".to_string()),
                assignable_groups: vec![LibraryGroupOptionView {
                    virtual_id: "group-id".to_string(),
                    name: "Movies".to_string(),
                }],
            }],
            ui_route: "admin".to_string(),
            discovery_errors: None,
        }
        .render()
        .unwrap()
    }

    #[test]
    fn automatic_merge_control_is_checked_when_enabled() {
        let html = render_control(true);

        assert!(html.contains("name=\"merge_libraries\""));
        assert!(html.contains("checked"));
        assert!(html.contains("hx-patch=\"/admin/libraries/merge-libraries\""));
    }

    #[test]
    fn automatic_merge_control_is_unchecked_when_disabled() {
        let html = render_control(false);

        assert!(html.contains("name=\"merge_libraries\""));
        assert!(!html.contains("checked"));
        assert!(html.contains("Disabled"));
    }

    #[test]
    fn libraries_page_contains_one_automatic_merge_control() {
        let html = LibrariesPageTemplate {
            board: String::new(),
            revision: 42,
            merge_libraries: true,
            has_merge_libraries_error: false,
            merge_libraries_error: String::new(),
            ui_route: "admin".to_string(),
        }
        .render()
        .unwrap();

        assert_eq!(html.matches("name=\"merge_libraries\"").count(), 1);
    }

    #[test]
    fn configured_groups_do_not_offer_duplicate_policies() {
        let html = LibraryGroupsListTemplate {
            groups: vec![LibraryGroupView {
                virtual_id: "group-id".to_string(),
                name: "Movies".to_string(),
                collection_type: None,
                members: Vec::new(),
            }],
            discovered_libraries: Vec::new(),
            ui_route: "admin".to_string(),
            discovery_errors: None,
        }
        .render()
        .unwrap();

        assert!(!html.contains("duplicate_policy"));
        assert!(!html.contains("Preferred server"));
    }

    #[test]
    fn library_board_renders_draggable_libraries_and_drop_zones() {
        let html = render_library_board();

        assert!(html.contains("data-library-card"));
        assert!(html.contains("data-library-drag-handle"));
        assert!(html.contains("data-can-drag=\"true\""));
        assert!(html.contains("draggable=\"true\""));
        assert!(html.contains("data-library-dropzone"));
        assert!(html.contains("data-group-id=\"group-id\""));
    }

    #[test]
    fn library_board_keeps_an_accessible_assignment_form() {
        let html = render_library_board();

        assert!(html.contains("class=\"library-assignment-form\""));
        assert!(html.contains("name=\"group_virtual_id\""));
        assert!(html.contains("hx-post=\"/admin/libraries/assign\""));
        assert!(html.contains("data-library-popover"));
        assert!(html.contains("aria-haspopup=\"true\""));
    }

    #[test]
    fn library_board_offers_search_filters_and_pagination() {
        let html = render_library_board();
        assert!(html.contains("data-library-search"));
        assert!(html.contains("data-library-server-filter"));
        assert!(html.contains("data-library-assignment-filter"));
        assert!(html.contains("data-assignment=\"assigned\""));
        assert!(html.contains("data-library-page=\"next\""));
        assert!(html.contains("data-library-page-status role=\"status\""));
    }

    #[test]
    fn library_board_labels_untyped_libraries_and_explains_incompatible_groups() {
        let library = |id: &str, collection_type: &str| DiscoveredLibraryView {
            server_id: 1,
            server_name: "Primary".into(),
            library_id: id.into(),
            library_name: id.into(),
            collection_type: collection_type.into(),
            assigned_group: None,
            assignable_groups: Vec::new(),
        };
        let html = LibraryGroupsListTemplate {
            groups: Vec::new(),
            discovered_libraries: vec![library("missing", ""), library("typed", "movies")],
            ui_route: "admin".into(),
            discovery_errors: None,
        }
        .render()
        .unwrap();
        assert!(html.contains("<span>mixed</span>"));
        assert!(html.contains("Create an empty virtual library"));
        assert_eq!(html.matches("data-can-drag=\"false\"").count(), 2);
        assert!(!html.contains("class=\"library-assignment-form\""));
    }

    #[test]
    fn video_and_mixed_libraries_combine_but_other_types_stay_separate() {
        for (group, library, accepted) in [
            (None, "", true),
            (None, "music", true),
            (Some("music"), "music", true),
            (Some("movies"), "tvshows", true),
            (Some("tvshows"), "", true),
            (Some("mixed"), "movies", true),
            (Some("mixed"), "music", false),
            (Some("music"), "movies", false),
            (Some("music"), "", false),
        ] {
            assert_eq!(
                collection_types_compatible(group, library),
                accepted,
                "{group:?} + {library:?}"
            );
        }
    }
}

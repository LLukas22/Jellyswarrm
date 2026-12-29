//! What session requests and sockets do: look up and end a user's sessions,
//! check a remote-control command and hand it to the target's socket.
use serde_json::{json, Value};

use crate::{
    auth::service::{CallerCredential, LocalUser},
    client_sessions::{
        models::{Capabilities, GeneralCommand},
        ClientSession, SessionCaller,
    },
    error::ApplicationError,
    libraries::service::VirtualLibraryAccessScope,
    protocol::caller::Device,
    request::caller::Caller,
    services::Services,
};

type Result<T> = std::result::Result<T, ApplicationError>;

const NOT_CONTROLLABLE: ApplicationError =
    ApplicationError::Conflict("target cannot accept this command");
const INVALID_COMMAND: ApplicationError = ApplicationError::InvalidInput("invalid session command");

/// The client session behind a request. Reading it keeps it alive.
pub(crate) async fn session_caller(
    state: &Services,
    caller: Caller,
    device_hint: Option<Device>,
) -> Result<SessionCaller> {
    let (Some(user), Some(token)) = (&caller.user, caller.token()) else {
        return Err(ApplicationError::Unauthenticated("client session"));
    };
    // An explicit device ID outranks the hint.
    let named = caller
        .device
        .as_ref()
        .filter(|device| Device::has_known_device_id(&device.device_id));
    let device = named.or(device_hint.as_ref()).or(caller.device.as_ref());
    let session_id = state.client_sessions.ensure(user, token, device).await;
    let is_login = matches!(caller.credential, Some(CallerCredential::Login(_)));
    Ok(SessionCaller {
        user: user.clone(),
        session_id,
        login_token: is_login.then(|| token.to_owned()),
    })
}

/// Warm a connected player's new bindings even when the client is idle.
/// No network work runs in the socket loop.
pub(crate) fn refresh_mappings(state: &Services, user: &LocalUser) {
    let Some(id) = user.login_id else { return };
    let (state, user) = (state.clone(), user.clone());
    tokio::spawn(async move {
        let refreshed = state
            .mapping_authenticator
            .ensure_sessions(&user, id, &state.server_storage, true)
            .await;
        if let Err(error) = refreshed {
            let error = &error as &dyn std::error::Error;
            tracing::warn!(error, "Could not refresh mapped sessions");
        }
    });
}

/// Whether the session's login still exists. Ends the session if not.
pub(crate) async fn valid_session(state: &Services, session: &ClientSession) -> Result<bool> {
    let users = &state.user_authorization;
    let valid = users
        .login_exists(&session.user_id, session.login_id)
        .await?;
    if !valid {
        state.client_sessions.remove(&session.id).await;
        state.syncplay.end_session(&session.id).await;
    }
    Ok(valid)
}

pub(crate) async fn maintenance_loop(state: &Services, expiry_days: u32) {
    // A slow backend must never hold open another player's revoked socket.
    tokio::join!(
        prune_players(state, expiry_days),
        state.mapping_authenticator.logout_worker()
    );
}

async fn prune_players(state: &Services, expiry_days: u32) {
    let users = &state.user_authorization;
    let mut hourly = tokio::time::interval(std::time::Duration::from_secs(3600));
    let mut changed = users.session_changes.subscribe();
    loop {
        tokio::select! {
            _ = hourly.tick() => {
                if let Err(error) = users.expire_idle_logins(expiry_days).await {
                    let error = &error as &dyn std::error::Error;
                    tracing::error!(error, "Failed to expire idle logins");
                }
            }
            _ = changed.changed() => {}
        }
        for player in state.client_sessions.players().await {
            if let Err(error) = valid_session(state, &player).await {
                let error = &error as &dyn std::error::Error;
                tracing::warn!(error, "Failed to validate player");
            }
        }
    }
}

pub(crate) async fn snapshots(state: &Services, user_id: &str) -> Result<Vec<Value>> {
    let server_id = state.config.read().await.server_id;
    let sessions = &state.client_sessions;
    let mut result = Vec::new();
    for session in sessions.for_user(user_id).await {
        if valid_session(state, &session).await? {
            result.push(session.dto(&server_id, &sessions.connections));
        }
    }
    Ok(result)
}

/// A session of the caller's own that can be controlled right now.
pub(crate) async fn target(
    state: &Services,
    caller: &SessionCaller,
    id: &str,
) -> Result<ClientSession> {
    let sessions = &state.client_sessions;
    let target = sessions.get(id).await;
    let target = target.ok_or(ApplicationError::NotFound("session"))?;
    if target.user_id != caller.user.id || !valid_session(state, &target).await? {
        return Err(ApplicationError::NotFound("session"));
    }
    if !sessions.connections.is_connected(id) || !target.capabilities.supports_media_control {
        return Err(NOT_CONTROLLABLE);
    }
    Ok(target)
}

pub(crate) async fn set_capabilities(
    state: &Services,
    caller: &SessionCaller,
    capabilities: Capabilities,
) -> Result<()> {
    let sessions = &state.client_sessions;
    let updated = sessions.capabilities(&caller.session_id, capabilities);
    updated.await.ok_or(ApplicationError::NotFound("session"))
}

/// Ends every session of the caller's login, or only this one for an API key.
pub(crate) async fn logout(state: &Services, caller: &SessionCaller) -> Result<()> {
    let Some(token) = &caller.login_token else {
        end_session(state, &caller.session_id).await;
        return Ok(());
    };
    state.user_authorization.revoke_login(token).await?;
    for player in state.client_sessions.for_user(&caller.user.id).await {
        if player.login_id == caller.user.login_id {
            end_session(state, &player.id).await;
        }
    }
    Ok(())
}

/// Reset local client connections together with an administrative session reset.
pub(crate) async fn end_user_sessions(state: &Services, user_id: &str) {
    for session in state.client_sessions.for_user(user_id).await {
        end_session(state, &session.id).await;
    }
}

async fn end_session(state: &Services, id: &str) {
    state.syncplay.end_session(id).await;
    state.client_sessions.remove(id).await;
}

pub(crate) async fn viewing(state: &Services, caller: &SessionCaller, item: &str) -> Result<()> {
    require_media(state, &caller.user.id, &[item.to_owned()], None).await?;
    let sessions = &state.client_sessions;
    sessions.viewing(&caller.session_id, item).await;
    Ok(())
}

pub(crate) async fn check_playable(
    state: &Services,
    target: &ClientSession,
    items: &[String],
) -> Result<()> {
    let sessions = &state.client_sessions;
    let playable = &target.capabilities.playable_media_types;
    for item in items {
        let metadata = sessions
            .metadata_for_hash(target.credential_hash, item)
            .await;
        let media_type = metadata.as_ref().and_then(|m| m["MediaType"].as_str());
        if media_type.is_some_and(|kind| !contains(playable, kind)) {
            return Err(NOT_CONTROLLABLE);
        }
    }
    Ok(())
}

pub(crate) async fn require_media(
    state: &Services,
    user_id: &str,
    items: &[String],
    source: Option<&str>,
) -> Result<()> {
    if !may_play(state, user_id, items, source).await? {
        return Err(ApplicationError::NotFound("accessible media"));
    }
    Ok(())
}

/// Recheck lifecycle/capability state after asynchronous media validation.
/// SyncPlay serializes its membership gate with enqueue under the group lock.
pub(crate) async fn send(
    state: &Services,
    caller: &SessionCaller,
    id: &str,
    message_type: &str,
    data: &Value,
) -> Result<()> {
    let current = target(state, caller, id).await?;
    let name = data["Name"].as_str().unwrap_or("");
    let is_general = message_type == "GeneralCommand";
    if is_general && !contains(&current.capabilities.supported_commands, name) {
        return Err(NOT_CONTROLLABLE);
    }
    // Navigation and keyboard commands can trigger playback. Only presentation
    // and volume commands may coexist with SyncPlay.
    let changes_playback = !is_general || !contains(&HARMLESS_COMMANDS, name);
    state
        .syncplay
        .send_remote_command(id, message_type, data, changes_playback)
        .await?;
    Ok(())
}

#[rustfmt::skip]
const COMMANDS: [&str; 43] = [
    "MoveUp", "MoveDown", "MoveLeft", "MoveRight", "PageUp", "PageDown", "PreviousLetter",
    "NextLetter", "ToggleOsd", "ToggleContextMenu", "Select", "Back", "TakeScreenshot", "SendKey",
    "SendString", "GoHome", "GoToSettings", "VolumeUp", "VolumeDown", "Mute", "Unmute",
    "ToggleMute", "SetVolume", "SetAudioStreamIndex", "SetSubtitleStreamIndex",
    "ToggleFullscreen", "DisplayContent", "GoToSearch", "DisplayMessage", "SetRepeatMode",
    "ChannelUp", "ChannelDown", "Guide", "ToggleStats", "SetShuffleQueue", "ToggleOsdMenu",
    "SetMaxStreamingBitrate", "SetPlaybackOrder", "PlayMediaSource", "PlayTrailers", "PlayState",
    "PlayNext", "Play",
];

#[rustfmt::skip]
const HARMLESS_COMMANDS: [&str; 10] = [
    "VolumeUp", "VolumeDown", "Mute", "Unmute", "ToggleMute", "SetVolume", "DisplayMessage",
    "ToggleFullscreen", "ToggleStats", "TakeScreenshot",
];

fn contains(names: &[impl AsRef<str>], name: &str) -> bool {
    names.iter().any(|n| n.as_ref().eq_ignore_ascii_case(name))
}

/// Check a general command and turn it into the message the target receives.
pub(crate) async fn general_command(
    state: &Services,
    caller: &SessionCaller,
    target: &ClientSession,
    command: GeneralCommand,
) -> Result<(&'static str, Value)> {
    let name = COMMANDS
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(&command.name))
        .ok_or(INVALID_COMMAND)?;
    if !contains(&target.capabilities.supported_commands, name) {
        return Err(NOT_CONTROLLABLE);
    }
    let arg = |key: &str| {
        let mut arguments = command.arguments.iter();
        let found = arguments.find(|(k, _)| k.eq_ignore_ascii_case(key));
        found.map(|(_, v)| v.as_str())
    };
    let item_id = |value: &str| {
        uuid::Uuid::parse_str(value)
            .map(|id| id.simple().to_string())
            .map_err(|_| INVALID_COMMAND)
    };
    let ids = arg("ItemIds").into_iter().flat_map(|ids| ids.split(','));
    let ids = ids.map(str::trim);
    let items = arg("ItemId").into_iter().chain(ids).map(item_id);
    let items = items.collect::<Result<Vec<_>>>()?;
    let source = arg("MediaSourceId").map(item_id).transpose()?;
    let needs_item = matches!(name, "DisplayContent" | "PlayMediaSource" | "PlayTrailers");
    if items.is_empty() && (needs_item || source.is_some()) {
        return Err(INVALID_COMMAND);
    }
    require_media(state, &target.user_id, &items, source.as_deref()).await?;
    let (arguments, controller) = (&command.arguments, &caller.user.id);
    Ok((
        "GeneralCommand",
        json!({"Name": name, "Arguments": arguments, "ControllingUserId": controller}),
    ))
}

/// Whether a user may play all `items`, for remote control and SyncPlay. The
/// source, if any, must belong to the first one.
pub(crate) async fn may_play(
    state: &Services,
    user_id: &str,
    items: &[String],
    source: Option<&str>,
) -> std::result::Result<bool, sqlx::Error> {
    let Some(first) = items.first() else {
        return Ok(true);
    };
    let users = &state.user_authorization;
    let sessions = users.sessions(user_id, None).await?;
    let libraries = &state.virtual_library_service;
    let scope = VirtualLibraryAccessScope::new(user_id, sessions.iter().map(|(_, s)| s.id))
        .limited_to(libraries.library_limits(user_id).await?);
    for item in items {
        let copies = libraries
            .copies(&item.as_str().into(), Some(&scope))
            .await?;
        if !copies.iter().any(|copy| scope.allows(copy.server.id)) {
            return Ok(false);
        }
    }
    let Some(source) = source else {
        return Ok(true);
    };
    let (first, source) = (first.as_str().into(), source.into());
    let media = &state.media_storage;
    let owner = match media.get_media_version_group(&first).await? {
        Some(group) => {
            media
                .get_media_version_source_route(group.id, &source)
                .await?
        }
        None => match media.item(&first).await? {
            Some(item) => {
                libraries
                    .copy_on(item.server.id, &source, Some(&scope))
                    .await?
            }
            None => None,
        },
    };
    Ok(owner.is_some_and(|owner| scope.allows(owner.server_id)))
}

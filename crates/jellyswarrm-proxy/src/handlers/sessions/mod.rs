//! `/Sessions`: the clients signed in to the proxy, and remote control between
//! them. Nothing here reaches a backend.
pub(crate) mod operations;
#[cfg(test)]
mod tests;
mod websocket;
use std::{collections::BTreeMap, str::FromStr};

use axum::{
    body::to_bytes,
    extract::{FromRequestParts, Path, Request, State},
    http::{request::Parts, Method, StatusCode, Uri},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    client_sessions::{
        models::{Capabilities, GeneralCommand, MessageCommand},
        ClientSession, SessionCaller,
    },
    domain::user_id::UserId,
    protocol::caller::Device,
    request::Incoming,
    services::Services,
};

pub(crate) use websocket::websocket;

type ApiResult<T> = Result<T, StatusCode>;

pub(crate) struct Params(BTreeMap<String, String>);
impl Params {
    fn new(uri: &Uri) -> ApiResult<Self> {
        let mut params = BTreeMap::new();
        for (key, value) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
            if params
                .insert(key.to_ascii_lowercase(), value.into_owned())
                .is_some()
            {
                return Err(StatusCode::BAD_REQUEST);
            }
        }
        Ok(Self(params))
    }
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(&key.to_ascii_lowercase()).map(String::as_str)
    }
    fn required(&self, key: &str) -> ApiResult<&str> {
        self.get(key)
            .filter(|v| !v.is_empty())
            .ok_or(StatusCode::BAD_REQUEST)
    }
    fn number<T: FromStr>(&self, key: &str) -> ApiResult<Option<T>> {
        self.get(key)
            .map(|v| v.parse().map_err(|_| StatusCode::BAD_REQUEST))
            .transpose()
    }
    fn ticks(&self, key: &str) -> ApiResult<Option<i64>> {
        let ticks = self.number::<i64>(key)?;
        if ticks.is_some_and(|v| v < 0) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(ticks)
    }
    fn boolean(&self, key: &str, default: bool) -> ApiResult<bool> {
        match self.get(key) {
            None => Ok(default),
            Some(v) if v.eq_ignore_ascii_case("true") => Ok(true),
            Some(v) if v.eq_ignore_ascii_case("false") => Ok(false),
            _ => Err(StatusCode::BAD_REQUEST),
        }
    }
    fn list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .unwrap_or("")
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }
    fn own_id(&self, key: &str, session: &SessionCaller) -> ApiResult<()> {
        if self
            .get(key)
            .is_some_and(|id| !id.is_empty() && id != session.session_id)
        {
            return Err(StatusCode::FORBIDDEN);
        }
        Ok(())
    }
}

pub(crate) async fn list(
    State(state): State<Services>,
    caller: SessionCaller,
    uri: Uri,
) -> ApiResult<Json<Vec<Value>>> {
    let p = Params::new(&uri)?;
    let controllable = p.get("ControllableByUserId");
    if controllable.is_some_and(|id| UserId::new(id) != caller.user.id) {
        return Err(StatusCode::FORBIDDEN);
    }
    let active = p.number::<u32>("ActiveWithinSeconds")?;
    let cutoff = active.map(|s| chrono::Utc::now() - chrono::Duration::seconds(i64::from(s)));
    let sessions = operations::snapshots(&state, &caller.user.id)
        .await?
        .into_iter()
        .filter(|s| {
            (controllable.is_none() || s["SupportsRemoteControl"] == true)
                && p.get("DeviceId").is_none_or(|id| s["DeviceId"] == id)
                && cutoff.is_none_or(|cutoff| {
                    s["LastActivityDate"]
                        .as_str()
                        .and_then(|d| chrono::DateTime::parse_from_rfc3339(d).ok())
                        .is_some_and(|d| d >= cutoff)
                })
        })
        .collect();
    Ok(Json(sessions))
}

/// Every other path below `/Sessions`, including the ones the proxy does not
/// support.
pub(crate) async fn dispatch(
    State(state): State<Services>,
    caller: SessionCaller,
    Path(path): Path<String>,
    req: Request,
) -> ApiResult<StatusCode> {
    if req.method() != Method::POST {
        return Err(StatusCode::NOT_IMPLEMENTED);
    }
    let p = Params::new(req.uri())?;
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    let path = path.as_str();
    if matches!(path, "capabilities" | "capabilities/full") {
        p.own_id("Id", &caller)?;
        let mut capabilities = if path.ends_with("/full") {
            body::<Capabilities>(req).await?
        } else {
            Capabilities {
                playable_media_types: p.list("PlayableMediaTypes"),
                supported_commands: p.list("SupportedCommands"),
                supports_media_control: p.boolean("SupportsMediaControl", false)?,
                supports_persistent_identifier: p.boolean("SupportsPersistentIdentifier", true)?,
            }
        };
        for media_type in &mut capabilities.playable_media_types {
            *media_type = canonical(media_type, &["Audio", "Video", "Book", "Photo"])?.into();
        }
        // Keep client-advertised extensions, but command dispatch only accepts known contracts.
        if capabilities.supported_commands.len() > 256
            || capabilities
                .supported_commands
                .iter()
                .any(|c| c.len() > 128)
        {
            return Err(StatusCode::BAD_REQUEST);
        }
        operations::set_capabilities(&state, &caller, capabilities).await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    if path == "logout" {
        operations::logout(&state, &caller).await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    if path == "viewing" {
        p.own_id("SessionId", &caller)?;
        let id = item_id(p.required("ItemId")?)?;
        operations::viewing(&state, &caller, &id).await?;
        return Ok(StatusCode::NO_CONTENT);
    }
    let parts: Vec<_> = path.split('/').collect();
    let [id, action, rest @ ..] = parts.as_slice() else {
        return Err(StatusCode::NOT_IMPLEMENTED);
    };
    let target = operations::target(&state, &caller, id).await?;
    let (message_type, data) = match (*action, rest) {
        ("playing", []) => ("Play", play(&state, &caller, &target, &p).await?),
        ("playing", [command]) => ("Playstate", playstate(&caller, &target, command, &p)?),
        _ => {
            let command = match (*action, rest) {
                ("command", []) => body(req).await?,
                ("command" | "system", [name]) => GeneralCommand {
                    name: name.to_string(),
                    arguments: BTreeMap::new(),
                },
                ("message", []) => display_message(body(req).await?),
                ("viewing", []) => {
                    let argument = |key: &str| Ok((key.to_owned(), p.required(key)?.to_owned()));
                    GeneralCommand {
                        name: "DisplayContent".into(),
                        arguments: ["ItemId", "ItemType", "ItemName"]
                            .into_iter()
                            .map(argument)
                            .collect::<ApiResult<_>>()?,
                    }
                }
                _ => return Err(StatusCode::NOT_IMPLEMENTED),
            };
            operations::general_command(&state, &caller, &target, command).await?
        }
    };
    operations::send(&state, &caller, id, message_type, &data).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Start playback on the target.
async fn play(
    state: &Services,
    caller: &SessionCaller,
    target: &ClientSession,
    p: &Params,
) -> ApiResult<Value> {
    let commands = ["PlayNow", "PlayNext", "PlayLast"];
    let command = canonical(p.required("PlayCommand")?, &commands)?;
    let items = p.list("ItemIds");
    let items = items.iter().map(|id| item_id(id));
    let items = items.collect::<ApiResult<Vec<_>>>()?;
    if items.is_empty() || items.len() > 1000 {
        return Err(StatusCode::BAD_REQUEST);
    }
    operations::check_playable(state, target, &items).await?;
    let start_index = p.number::<usize>("StartIndex")?;
    if start_index.is_some_and(|index| index >= items.len()) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let source = p.get("MediaSourceId").map(item_id).transpose()?;
    // An explicit source belongs to the selected starting item.
    let mut checked = items.clone();
    checked.swap(0, start_index.unwrap_or(0));
    operations::require_media(state, &target.user_id, &checked, source.as_deref()).await?;
    Ok(json!({
        "PlayCommand": command,
        "ItemIds": items,
        "StartPositionTicks": p.ticks("StartPositionTicks")?,
        "StartIndex": start_index,
        "MediaSourceId": source,
        "AudioStreamIndex": stream_index(p, "AudioStreamIndex")?,
        "SubtitleStreamIndex": stream_index(p, "SubtitleStreamIndex")?,
        "ControllingUserId": caller.user.id,
    }))
}

/// Control what the target already plays.
fn playstate(
    caller: &SessionCaller,
    target: &ClientSession,
    command: &str,
    p: &Params,
) -> ApiResult<Value> {
    #[rustfmt::skip]
    let commands = [
        "Stop", "Pause", "Unpause", "NextTrack", "PreviousTrack", "Seek", "Rewind", "FastForward",
        "PlayPause",
    ];
    let command = canonical(command, &commands)?;
    let position = p.ticks("SeekPositionTicks")?;
    if command == "Seek" && position.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if command == "Seek" && target.play_state["CanSeek"] != true {
        return Err(StatusCode::CONFLICT);
    }
    Ok(json!({
        "Command": command,
        "SeekPositionTicks": position,
        "ControllingUserId": caller.user.id,
    }))
}

fn display_message(message: MessageCommand) -> GeneralCommand {
    let header = match message.header.trim() {
        "" => "Message from Server".into(),
        _ => message.header,
    };
    let mut arguments = BTreeMap::from([("Header".into(), header), ("Text".into(), message.text)]);
    if let Some(timeout) = message.timeout_ms {
        arguments.insert("TimeoutMs".into(), timeout.to_string());
    }
    GeneralCommand {
        name: "DisplayMessage".into(),
        arguments,
    }
}

async fn body<T: DeserializeOwned>(request: Request) -> ApiResult<T> {
    let bytes = to_bytes(request.into_body(), 64 * 1024)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)
}
fn canonical<'a>(value: &str, choices: &[&'a str]) -> ApiResult<&'a str> {
    choices
        .iter()
        .copied()
        .find(|c| c.eq_ignore_ascii_case(value))
        .ok_or(StatusCode::BAD_REQUEST)
}
fn item_id(value: &str) -> ApiResult<String> {
    Uuid::parse_str(value)
        .map(|id| id.simple().to_string())
        .map_err(|_| StatusCode::BAD_REQUEST)
}
fn stream_index(p: &Params, key: &str) -> ApiResult<Option<i32>> {
    let index = p.number::<i32>(key)?;
    if index.is_some_and(|i| i < -1) {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(index)
}

/// Browsers cannot set headers on a WebSocket, so the login left its device in a
/// cookie. It names the device and never authenticates.
fn websocket_cookie_device(headers: &axum::http::HeaderMap) -> Option<Device> {
    if !headers
        .get(axum::http::header::UPGRADE)?
        .to_str()
        .ok()?
        .eq_ignore_ascii_case("websocket")
    {
        return None;
    }
    let value = headers
        .get(axum::http::header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix("jellyswarrm_device="))?;
    if value.len() > 4096 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(value).ok()?;
    let [client, device, device_id, version]: [String; 4] = serde_json::from_slice(&bytes).ok()?;
    Some(Device {
        client,
        device,
        device_id,
        version,
    })
}

impl FromRequestParts<Services> for SessionCaller {
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, state: &Services) -> Result<Self, StatusCode> {
        let Incoming { caller, .. } = Incoming::from_request_parts(parts, state)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let device = websocket_cookie_device(&parts.headers);
        Ok(operations::session_caller(state, caller, device).await?)
    }
}

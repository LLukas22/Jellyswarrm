//! Every endpoint of the proxy. A request passes, in this order:
//!
//! 1. [`request::analyze`]: who sent it, and what its path means;
//! 2. [`request::await_index`]: nothing is answered before the index is read;
//! 3. the handler in `handlers/` that the route table below names, whose
//!    arguments collect what it needs;
//! 4. `response.rs`, which turns the result into an HTTP response.
//!
//! Paths without a handler go to `handlers/forward.rs`, which passes them to a
//! backend.
use std::net::SocketAddr;

use axum::{
    http::Uri,
    middleware,
    response::Redirect,
    routing::{any, delete, get, post},
    Router,
};
use jellyswarrm_macros::lowercase_routes;
use tower::ServiceBuilder;
use tower_http::{cors::CorsLayer, trace::TraceLayer};
use tracing::info;

use crate::{
    config::StartupConfig,
    handlers::{
        accounts,
        forward::{self, forward},
        library,
        playback::{live, negotiation, resources},
        quick_connect, sessions, syncplay, system,
    },
    request,
    response::media_get,
    services::Services,
};

/// Callers prepare/migrate storage and own task lifetimes. Tests and startup use
/// the same routes, middleware order, prefix and health wiring. `management`
/// brings its own state and cookie sessions, so client API traffic avoids both.
pub(crate) fn build_router(
    state: Services,
    management: Router,
    startup: &StartupConfig,
    pool: sqlx::SqlitePool,
    addr: SocketAddr,
) -> Router {
    let (prefix, ui_route) = (startup.url_prefix.as_deref(), &startup.ui_route);
    let app = routes()
        .layer(middleware::from_fn_with_state(
            state.clone(),
            request::await_index,
        ))
        .with_state(state.clone())
        .nest(&format!("/{ui_route}"), management)
        .layer(
            ServiceBuilder::new()
                .layer(TraceLayer::new_for_http())
                .layer(CorsLayer::permissive()),
        )
        .layer(middleware::from_fn_with_state(state, request::analyze))
        .route("/GetUTCTime", get(syncplay::get_utc_time));

    let root = prefix.map_or_else(String::new, |prefix| format!("/{prefix}"));
    info!("Serving clients on http://{addr}{root} and the management pages on http://{addr}{root}/{ui_route}");
    let app = if root.is_empty() {
        app
    } else {
        Router::new()
            .nest(&root, app)
            // Clients that were set up without the prefix.
            .fallback(async move |uri: Uri| {
                Redirect::temporary(&format!("{root}{}", uri.path().trim_end_matches('/')))
            })
    };
    // Keep monitoring outside the URL prefix and authentication/session middleware.
    app.merge(system::health_routes(pool))
}

/// Each literal matches as written and in lower case; a `nest` and the routes
/// inside it do so independently. Other spellings reach `forward`, so a rule that
/// has to hold for every spelling belongs in `request/route.rs`.
fn routes() -> Router<Services> {
    lowercase_routes! {
        Router::new()
            .route("/", get(system::index_handler))
            // Accounts and server info
            .nest("/Users", Router::new()
                .route("/AuthenticateByName", post(accounts::authenticate_by_name))
                .route("/AuthenticateWithQuickConnect", post(quick_connect::authenticate))
                .route("/Password", post(accounts::change_password))
                .route("/{user_id}/Password", post(accounts::change_password))
                .route("/Public", get(accounts::public_users))
                .route("/Me", get(accounts::me))
                .route("/{user_id}", get(accounts::user_by_id))
                .route("/Configuration", post(accounts::update_configuration))
                .route("/{user_id}/Configuration", post(accounts::update_configuration))
                // The same listings as below, in older clients' spelling.
                .route("/{user_id}/Views", get(library::user_views))
                .route("/{user_id}/Items", get(library::listing))
                .route("/{user_id}/Items/Resume", get(library::listing))
                .route("/{user_id}/Items/Latest", get(library::listing))
                .route("/{user_id}/Items/{item_id}", get(library::item))
                .route("/{user_id}/Items/{item_id}/SpecialFeatures", get(library::item_list)))
            .route("/QuickConnect/Enabled", get(quick_connect::enabled))
            .route("/QuickConnect/Initiate", post(quick_connect::initiate))
            .route("/QuickConnect/Connect", get(quick_connect::connect))
            .route("/QuickConnect/Authorize", post(quick_connect::authorize))
            .route("/Auth/Keys", get(accounts::list_api_keys).post(accounts::create_api_key))
            .route("/Auth/Keys/{token}", delete(accounts::delete_api_key))
            .nest("/System", Router::new()
                .route("/Info", get(system::server_info))
                .route("/Info/Public", get(system::public_server_info)))
            .route("/Branding/Configuration", get(system::handle_branding))
            // Browsing
            .route("/UserViews", get(library::user_views))
            .route("/UserItems/Resume", get(library::listing))
            .route("/Library/MediaFolders", get(library::media_folders))
            .nest("/Items", Router::new()
                .route("/", get(library::listing))
                .route("/Suggestions", get(library::listing))
                .route("/Latest", get(library::listing))
                .route("/Filters", get(library::filters))
                .route("/Filters2", get(library::filters))
                .route("/{item_id}", get(library::item_or_counts).post(forward).delete(forward))
                .route("/{item_id}/Similar", get(library::item_list))
                .route("/{item_id}/LocalTrailers", get(library::item_list))
                .route("/{item_id}/SpecialFeatures", get(library::item_list))
                .route("/{item_id}/Download", media_get(resources::download))
                .route("/{item_id}/File", media_get(resources::download))
                .route("/{item_id}/PlaybackInfo", get(negotiation::playback_info).post(negotiation::playback_info)))
            // The same list as that of items, in the spelling of each kind.
            .route("/Movies/{item_id}/Similar", get(library::item_list))
            .route("/Trailers/{item_id}/Similar", get(library::item_list))
            .route("/Albums/{item_id}/Similar", get(library::item_list))
            .route("/MediaSegments/{item_id}", get(library::item_list))
            .nest("/Shows", Router::new()
                .route("/{item_id}/Seasons", get(library::show_children))
                .route("/{item_id}/Episodes", get(library::show_children))
                .route("/{item_id}/Similar", get(library::item_list))
                .route("/NextUp", get(library::listing)))
            .route("/Genres", get(library::listing))
            .route("/MusicGenres", get(library::listing))
            .route("/Years", get(library::listing))
            .route("/Studios", get(library::listing))
            .nest("/Persons", Router::new().route("/", get(library::listing)))
            .nest("/Artists", Router::new()
                .route("/", get(library::listing))
                .route("/AlbumArtists", get(library::listing))
                .route("/{item_id}/Similar", get(library::item_list)))
            // Live TV
            .nest("/LiveTv", Router::new()
                .route("/Channels", get(library::listing))
                .route("/Channels/{item_id}", get(library::item))
                .route("/Programs", get(library::live_tv_programs).post(library::post_live_tv_programs))
                .route("/Programs/Recommended", get(library::listing))
                .route("/Programs/{item_id}", get(library::item))
                .route("/Recordings", get(library::listing))
                .route("/Recordings/Folders", get(library::listing))
                .route("/Recordings/{item_id}", get(library::item))
                .route("/LiveRecordings/{recordingId}/stream", media_get(resources::stream))
                .route("/LiveStreamFiles/{streamId}/stream.{container}", media_get(resources::stream)))
            .route("/LiveStreams/Open", post(live::open))
            .route("/LiveStreams/Close", post(live::refresh_or_close))
            .route("/LiveStreams/MediaInfo", post(live::refresh_or_close))
            // Media
            .route("/Playback/BitrateTest", get(forward::bitrate_test))
            .nest("/Videos", Router::new()
                .route("/{item_id}/AdditionalParts", get(library::item_list))
                .route("/{stream_id}/Trickplay/{*path}", get(forward))
                .route("/{item_id}/stream", media_get(resources::stream))
                .route("/{item_id}/stream.mkv", media_get(resources::stream))
                .route("/{item_id}/stream.mp4", media_get(resources::stream))
                .route("/{item_id}/stream.mov", media_get(resources::stream))
                .route("/{stream_id}/{*path}", media_get(resources::resource)))
            .nest("/Audio", Router::new()
                .route("/{item_id}/universal", media_get(resources::stream))
                .route("/{item_id}/stream", media_get(resources::stream))
                .route("/{item_id}/stream.{container}", media_get(resources::stream))
                .route("/{item_id}/master.m3u8", media_get(resources::resource))
                .route("/{item_id}/main.m3u8", media_get(resources::resource))
                .route("/{item_id}/live.m3u8", media_get(resources::resource))
                .route("/{item_id}/hls/{*path}", media_get(resources::resource)
                    .layer(middleware::map_request(request::require_forwarding_access)))
                .route("/{item_id}/hls1/{*path}", media_get(resources::resource)))
            // Sessions and remote control. Only playback reports reach a backend.
            .route("/Sessions", get(sessions::list))
            .route("/Sessions/", get(sessions::list))
            .route("/Sessions/Playing", post(forward))
            .route("/Sessions/Playing/Progress", post(forward))
            .route("/Sessions/Playing/Stopped", post(forward))
            .route("/Sessions/{*path}", any(sessions::dispatch))
            .route("/websocket", get(sessions::websocket))
            .route("/socket", get(sessions::websocket))
            // SyncPlay
            .route("/GetUtcTime", get(syncplay::get_utc_time))
            .nest("/SyncPlay", Router::new()
                .route("/New", post(syncplay::create_group))
                .route("/Join", post(syncplay::join_group))
                .route("/Leave", post(syncplay::leave_group))
                .route("/List", get(syncplay::list_groups))
                .route("/{id}", get(syncplay::get_group))
                .route("/SetNewQueue", post(syncplay::set_new_queue))
                .route("/SetPlaylistItem", post(syncplay::set_playlist_item))
                .route("/RemoveFromPlaylist", post(syncplay::remove_from_playlist))
                .route("/MovePlaylistItem", post(syncplay::move_playlist_item))
                .route("/Queue", post(syncplay::queue_items))
                .route("/Unpause", post(syncplay::unpause))
                .route("/Pause", post(syncplay::pause))
                .route("/Stop", post(syncplay::stop))
                .route("/Seek", post(syncplay::seek))
                .route("/Buffering", post(syncplay::buffering))
                .route("/Ready", post(syncplay::ready))
                .route("/SetIgnoreWait", post(syncplay::set_ignore_wait))
                .route("/NextItem", post(syncplay::next_item))
                .route("/PreviousItem", post(syncplay::previous_item))
                .route("/SetRepeatMode", post(syncplay::set_repeat_mode))
                .route("/SetShuffleMode", post(syncplay::set_shuffle_mode))
                .route("/Ping", post(syncplay::ping)))
            // Everything else
            .route("/{*path}", any(forward))
            .fallback(forward)
    }
}

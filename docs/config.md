# Jellyswarrm Configuration Documentation  

Jellyswarrm stores its configuration in a **TOML** file located at:  
`./data/jellyswarrm.toml` (inside the container).  

The SQLite database is stored at:  
`./data/jellyswarrm.db`.  

To persist your configuration and database across container restarts, mount a volume to the `./data` directory.  

You can override the default configuration in two ways:  
1. Provide your own `jellyswarrm.toml` file and mount it into the container.  
2. Use environment variables to override individual settings.  

---

## Configuration Options  

The table below lists all available configuration options:  

| Variable | Default Value | Environment Key | Description |
|----------|---------------|-----------------|-------------|
| `server_id` | *Generated UUID (32 hex chars)* | `JELLYSWARRM_SERVER_ID` | Unique identifier for the proxy server instance. |
| `public_address` | `localhost:3000` | `JELLYSWARRM_PUBLIC_ADDRESS` | Public address where the proxy is accessible. |
| `server_name` | `Jellyswarrm Proxy` | `JELLYSWARRM_SERVER_NAME` | Display name for the proxy server. |
| `host` | `0.0.0.0` | `JELLYSWARRM_HOST` | Host address the server binds to. |
| `port` | `3000` | `JELLYSWARRM_PORT` | Port number for the proxy server. |
| `include_server_name_in_media` | `true` | `JELLYSWARRM_INCLUDE_SERVER_NAME_IN_MEDIA` | Append the server name to media titles in responses. |
| `username` | `admin` | `JELLYSWARRM_USERNAME` | Default admin username. |
| `password` | `jellyswarrm` | `JELLYSWARRM_PASSWORD` | Default admin password (⚠️ change this in production). |
| `session_key` | *Generated 64-byte key* | `JELLYSWARRM_SESSION_KEY` | Base64-encoded session encryption key. |
| `timeout` | `20` | `JELLYSWARRM_TIMEOUT` | Request timeout in seconds. A statistics scan page may take six times as long, between 2 and 10 minutes. |
| `preconfigured_servers` | `[]` | `JELLYSWARRM_PRECONFIGURED_SERVERS` | Optional list of preconfigured Jellyfin servers (`url`, `name`, `priority`, `media_streaming_mode`). Higher `priority` numbers are preferred (1–999); see **Priority** in [ui.md](ui.md). |
| `ui_route` | `ui` | `JELLYSWARRM_UI_ROUTE` | URL path segment for accessing the web UI (e.g., `/ui`). |
| `url_prefix` | *(none)* | `JELLYSWARRM_URL_PREFIX` | Optional URL prefix for all routes (useful for reverse proxy setups). |
| `server_background_check_interval_secs` | `30` | `JELLYSWARRM_SERVER_BACKGROUND_CHECK_INTERVAL_SECS` | Interval in seconds for background server health checks. |
| `auto_create_users_on_login` | `true` | `JELLYSWARRM_AUTO_CREATE_USERS_ON_LOGIN` | Automatically create local users on successful upstream login. |
| `login_idle_expiry_days` | `0` | — | Days of inactivity before a player must sign in again. Zero disables expiry. Named API keys have independent backend sessions and do not expire. Restart after changing this setting. |
| `preserve_upstream_device_ids` | `false` | `JELLYSWARRM_PRESERVE_UPSTREAM_DEVICE_IDS` | Set to `true` and restart if a backend requires approved client device IDs. By default each login gets its own backend device ID. With preservation enabled, Jellyfin can revoke an earlier backend token when the same device signs in again. |
| `merge_libraries` | `true` | `JELLYSWARRM_MERGE_LIBRARIES` | Merge libraries with matching names across servers into virtual libraries. When caching is enabled, background refreshes reuse verified source results and fetch changed sources again. A library whose server reports no type (a mixed-content library) or the wrong one can be given a type under **Libraries → Library type** in the admin UI, without changing the Jellyfin server. |
| `deduplicate_media` | `true` | `JELLYSWARRM_DEDUPLICATE_MEDIA` | Merge matching movies, series, seasons, episodes, music artists, albums and tracks across servers. Music uses MusicBrainz artist, release and track IDs. When a track ID is missing, the recording ID is matched within its release when known. Titles alone never merge items. Also merges the home feeds: *Recently Added*, *Continue Watching* (resumes from the most recently played version) and *Next Up* (one entry per matched show, at the furthest episode any server reports). Legacy key `deduplicate_movies` / env `JELLYSWARRM_DEDUPLICATE_MOVIES` still loads. |
| `catalog_cache_size_mb` | `256` | `JELLYSWARRM_CATALOG_CACHE_SIZE_MB` | Estimated cache memory budget in MiB for library listings. Item data is stored once and shared by every user's listings, so another user's listing mostly adds their watched state. The budget includes compressed per-source results used to refresh merged listings. A separate filter and detail cache uses up to 1/32 of this budget, capped at 16 MiB. Active scans and the separately bounded 30-second My Media and admin discovery caches use additional memory. `0` disables automatic catalog preloading, catalog caching and management library caching. Requires a restart. |
| `catalog_cache_fresh_secs` | `300` | `JELLYSWARRM_CATALOG_CACHE_FRESH_SECS` | Seconds before a listing is due for a background check. Saved user mappings allow preloading the media and search indexes, single-server and merged library grids and filters before client login. The worker revisits standard listings every 30–300 seconds and checks for backend notifications every 30 seconds. Complete recursive inventories can skip a scan when backend events or change probes show no updates. People, artist, genre, year, studio and video lists have no change probe, so they skip a scan only for servers whose event connection (WebSocket) stayed open without a library change. Edits that send no library event can therefore take up to 30 minutes to appear in them. Each source gets a full scan at the first scheduled check after 30 minutes. During an outage, listings of the remaining servers are cached in memory only. Once a listing is due or a library change is detected, requests wait for a shared refresh. A failed refresh leaves the listing due. When the server returns, requests use the full set of servers again. Requires a restart. |
| `catalog_cache_max_age_secs` | `604800` | `JELLYSWARRM_CATALOG_CACHE_MAX_AGE_SECS` | Maximum age in seconds for a cached listing, including time spent on disk. A restart preserves the original expiration. Before expiration, a listing can be served while it refreshes in the background. At least `catalog_cache_fresh_secs`. Requires a restart. |
| `catalog_cache_disk_mb` | `1024` | `JELLYSWARRM_CATALOG_CACHE_DISK_MB` | Disk budget in MiB for library listings kept in `<data>/cache/catalog`, so they load instantly after a restart. Listings are compressed and contain no credentials. `0` keeps listings in memory only. Requires a restart. |
| `prefer_best_version` | `false` | `JELLYSWARRM_PREFER_BEST_VERSION` | With `deduplicate_media`, preselect the highest-quality version when opening a merged item. Video versions are ranked by resolution, HDR format, then bitrate in 5 Mbit/s steps. Audio-only streams are ranked by bitrate. Selecting a specific version keeps that version first. Playback started without a version (for example from the home screen) uses the preselected version, unless it resumes the position of another version, the user started another version of the item before, or is continuing a series on the same device. |
| `sync_watch_state` | `false` | `JELLYSWARRM_SYNC_WATCH_STATE` | When `deduplicate_media` is on, copy watch state between the copies of a merged movie or episode. After you stop playing (and during playback, see below), the proxy reads the position, watched flag and last-played date from the server you played on and writes them to every other server's copy you can access. Only playback through Jellyswarrm is seen, and only items that are merged; use a tool such as WatchState to import older history or to cover playback outside the proxy. |
| `watch_state_progress_sync_secs` | `60` | `JELLYSWARRM_WATCH_STATE_PROGRESS_SYNC_SECS` | How often (seconds) to also copy the position while an item is playing, so another server's copy resumes close to where you are. `0` syncs only when playback stops. |
| `background_playback_reports` | `true` | `JELLYSWARRM_BACKGROUND_PLAYBACK_REPORTS` | Answer playback start, progress and stop reports at once and forward them to the backend in the background, in order per user. Avoids 502 errors when a backend (often because of a plugin hooked to playback events) takes longer than `timeout` to accept a report. |
| `merge_by_title_year` | `false` | `JELLYSWARRM_MERGE_BY_TITLE_YEAR` | Emergency fallback for `deduplicate_media`, shown as *Emergency Merge by Title & Year* in the admin settings. Also merges movies and shows whose title (or original title) and production year match, for servers whose copies were identified with different or missing TMDB/IMDb/TVDB IDs. Punctuation and letter case are ignored; items without a year are not matched. A group that would hold two different IDs from the same provider (a remake, or a different show with the same name and year) stays separate. Seasons and episodes of a merged show follow by season and episode number. |

---

### Catalog memory

For a smaller cache, try `JELLYSWARRM_CATALOG_CACHE_SIZE_MB=64` and restart the proxy. This budget covers retained listings and their search indexes. Total process memory also includes SQLite, active scans and other caches. If the logs show `Catalog listing exceeds the cache budget and is not retained`, raise the budget to avoid rescanning that listing on repeated requests.

Home uses the viewer’s complete, current inventories for Recently Added, Continue Watching and Next Up. Jellyswarrm prepares common row orders during indexing. It can reuse up to 512 small result windows of at most 100 positions each. Missing metadata, ambiguous viewing history or changes to playback or library access can require a backend request.

For very large libraries, size the cache for the active inventories. With deduplication enabled, a simulated inventory of 2,048,000 unique items from 64 servers retained about 1.4 GiB of Rust heap for one viewer. The debug test process, including its mock servers, peaked at 3.8 GiB during indexing. The benchmark used a 4 GiB catalog budget. The default 256 MiB budget cannot hold that inventory. The cache budget limits retained catalog data. Allow additional memory for indexing, database work, and concurrent requests. Metadata, provider matches, distinct library views and additional users affect the space needed.

The Docker image sets `MIMALLOC_PURGE_DELAY=0` to return unused memory to the operating system promptly. For a standalone binary, set the same environment variable before starting the process.

### Measuring idle preload CPU

On Linux, run the benchmark on its own from the repository root.

```sh
cargo test --locked -p jellyswarrm-proxy --lib idle_preload_cpu -- --ignored --nocapture
```

The benchmark simulates five-minute intervals for one viewer with two mock servers and 400 people per server. It compares unavailable and connected event sockets. Each result averages process CPU time across four preload passes after two warm-up passes. This includes the mock servers. Compare results using the same build profile and machine. The benchmark excludes the initial scan and the periodic 30-minute reconciliation.

### Notes
- The `session_key` is generated as a secure 64-byte key if not specified, and is stored in the config file for reuse.  
- Each server has its own streaming mode (`Redirect` or `Proxy`). For preconfigured servers, omitting `media_streaming_mode` selects `Proxy`. The admin form preselects `Redirect` for servers added there.
- In `Redirect` mode, players fetch audio and video directly from Jellyfin. Progressive playback, `File` and `Download` use a 307. HLS playlists point directly to the media, including initialization files, partial segments and byte ranges. Jellyswarrm serves playlists, keys and subtitles. Unsupported media links fail instead of falling back to proxy delivery.
- Configure a client-reachable HTTPS backend. Ordinary direct links carry the same reusable Jellyfin API key as progressive redirects, including on HTTP if you configure it. Keep URLs, playlists and access logs private. Jellyswarrm only adds credentials to recognized media paths on the selected backend. Signed media queries and external CDN URLs stay intact.
- Both modes reject upstream HLS redirects. Use `Proxy` when clients cannot reach Jellyfin directly or should not receive its token.
- Rewritten playlists are gzip-encoded for clients that accept it (§10.1) and served as `application/vnd.apple.mpegurl`.
- An environment variable overrides the top-level key of the same name, e.g. `JELLYSWARRM_SERVER_BACKGROUND_CHECK_INTERVAL_SECS`. A double underscore reaches a nested key, e.g. `JELLYSWARRM_DEBUG_USER__USERNAME`.
- Configuration files are resolved from the data directory (`./data` by default), which can be overridden with `JELLYSWARRM_DATA_DIR`.

Upgrading to per-login credentials signs players out once. Existing named API keys keep their values and authenticate each mapped backend on first use. For Jellyfin device allowlists, approve the integration device `jellyswarrm-key-<key id>` for password mappings. A Quick Connect mapping uses its own durable credential. Placeholder player device IDs always receive fresh upstream IDs. When a real ID is preserved, Jellyfin may retire the previous upstream token even if the proxy cannot finish saving its replacement.

After registering a server, link it to each user who should have access. Signed-in players can use the new mapping without signing in again. The bundled web client refreshes Home when it receives the change over WebSocket. Other clients can request their library list again. The server must be healthy before Jellyswarrm connects.

If Jellyfin rejects a saved password, automatic sign-in for that mapping pauses across players, keys and restarts. Update the mapping credentials to resume. Temporary sign-in failures have a ten-minute retry delay per login. Editing the mapping clears that delay.

---

### Unauthenticated requests

Requests that have no dedicated route in Jellyswarrm go to the catch-all and are forwarded to a backend server. Requests that carry a valid Jellyswarrm access token (a login token or API key issued by the proxy) are forwarded for any path. The token can be in `Authorization` or `X-Emby-Authorization` with `Token=`, in `X-Emby-Token` or `X-MediaBrowser-Token`, or in the `api_key` query parameter. A token the proxy does not recognise gets a local `401`, the same answer Jellyfin gives for an invalid token, so clients with a stale session are sent back to the login screen. Requests **without** a token are forwarded only when the path is one of the endpoints Jellyfin serves anonymously. Every other unauthenticated request gets a local `404` and never reaches a backend. This stops internet scanners from probing backends through the proxy. Without it, backend admins can see the proxy's IP as the attacker, and fail2ban can ban it.

Default public routes (case-insensitive):

```
/System/Ping, /System/Info/Public, /Branding/**, /QuickConnect/**, /web/**,
/Items/*/Images/*/**, /Users/*/Images/*/**, /Persons/*/Images/*/**,
/Artists/*/Images/*/**, /Genres/*/Images/*/**, /MusicGenres/*/Images/*/**,
/Studios/*/Images/*/**
```

A client or plugin may make other unauthenticated calls. You can allow those with `JELLYSWARRM_EXTRA_PUBLIC_ROUTES`, a comma-separated list in the same syntax. `*` matches exactly one path segment, and a trailing `**` matches the rest of the path:

```bash
JELLYSWARRM_EXTRA_PUBLIC_ROUTES="/Intros/Public/**,/SomePlugin/*/Logo"
```

This setting is read from the environment at startup only.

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
| `password` | `jellyswarrm` | `JELLYSWARRM_PASSWORD` | Management password or Argon2id hash. Change the default before use. |
| `session_key` | *Generated 64-byte key* | `JELLYSWARRM_SESSION_KEY` | Persistent base64 key for sessions, account mappings and saved backend administrators. |
| `timeout` | `20` | `JELLYSWARRM_TIMEOUT` | Request timeout in seconds. The lists of people, artists, genres, studios and years may take three times as long. A statistics scan page may take six times as long, between 2 and 10 minutes. |
| `preconfigured_servers` | `[]` | `JELLYSWARRM_PRECONFIGURED_SERVERS` | Optional list of preconfigured Jellyfin servers (`url`, `name`, `priority`, `media_streaming_mode`). Higher `priority` numbers are preferred (1–999); see **Priority** in [ui.md](ui.md). |
| `ui_route` | `ui` | `JELLYSWARRM_UI_ROUTE` | URL path segment for accessing the web UI (e.g., `/ui`). |
| `url_prefix` | *(none)* | `JELLYSWARRM_URL_PREFIX` | Optional URL prefix for all routes (useful for reverse proxy setups). |
| `server_background_check_interval_secs` | `30` | `JELLYSWARRM_SERVER_BACKGROUND_CHECK_INTERVAL_SECS` | Interval in seconds for background server health checks. |
| `auto_create_users_on_login` | `true` | `JELLYSWARRM_AUTO_CREATE_USERS_ON_LOGIN` | Automatically create local users on successful upstream login. |
| `login_idle_expiry_days` | `0` | — | Days of inactivity before a player must sign in again. Zero disables expiry. Named API keys have independent backend sessions and do not expire. Restart after changing this setting. |
| `preserve_upstream_device_ids` | `false` | `JELLYSWARRM_PRESERVE_UPSTREAM_DEVICE_IDS` | Set to `true` and restart if a backend requires approved client device IDs. By default each login gets its own backend device ID. With preservation enabled, Jellyfin can revoke an earlier backend token when the same device signs in again. |
| `merge_libraries` | `true` | `JELLYSWARRM_MERGE_LIBRARIES` | Merge libraries with matching names across servers into virtual libraries. |
| `deduplicate_media` | `true` | `JELLYSWARRM_DEDUPLICATE_MEDIA` | Merge matching movies, series, seasons, episodes, music artists, albums and tracks across servers. Music uses MusicBrainz artist, release and track IDs. When a track ID is missing, the recording ID is matched within its release when known. Titles alone never merge items. Genres, studios, people and years are one entry on all servers regardless of this setting. Also merges the home feeds: *Recently Added*, *Continue Watching* (resumes from the most recently played version) and *Next Up* (one entry per matched show, at the furthest episode any server reports). Legacy key `deduplicate_movies` / env `JELLYSWARRM_DEDUPLICATE_MOVIES` still loads. |
| `catalog_cache_size_mb` | `256` | `JELLYSWARRM_CATALOG_CACHE_SIZE_MB` | Estimated memory budget in MiB for the listings built from the proxy’s copies of the libraries. The copies themselves are always kept in memory and do not count. All users with the same access share both. Another user only adds what they have watched, and only while they are active. A separate filter and detail cache uses up to 1/32 of this budget, capped at 16 MiB. Active scans and the separately bounded 30-second My Media and admin discovery caches use additional memory. At least `32`: smaller values, also `0`, count as `32`, because the library index cannot be turned off. Requires a restart. |
| `catalog_cache_fresh_secs` | `300` | `JELLYSWARRM_CATALOG_CACHE_FRESH_SECS` | How often in seconds to look for changes on a server that does not announce them, because its event connection (WebSocket) is down or blocked, while somebody uses it. With a connection, Jellyswarrm reads each library once for all users with the same access and then only what the server announces. Jellyfin before 12.1 does not announce when an administrator changes a user's permissions, so Jellyswarrm asks for these this often, too. Listings that no announcement covers are also rebuilt after this time. Jellyfin does not announce changes to people, artists, genres, years and studios, so these lists can be up to 30 minutes behind. When a server returns after an outage, requests use the full set of servers again. Requires a restart. |
| `catalog_cache_max_age_secs` | `604800` | `JELLYSWARRM_CATALOG_CACHE_MAX_AGE_SECS` | Maximum age in seconds for a cached listing. Before that, a listing can be served while it refreshes in the background. A library whose copy is older is read again in full at its next change, or after a restart. At least `catalog_cache_fresh_secs`. Requires a restart. |
| `catalog_cache_disk_mb` | `1024` | `JELLYSWARRM_CATALOG_CACHE_DISK_MB` | Disk budget in MiB for the proxy’s copies of the libraries in `<data>/cache/catalog`. With them, Jellyswarrm only asks the servers for changes after a restart instead of reading every library again. There is one compressed file per library for all users with the same access, without credentials or anything a user has watched. In a test with 35,000 items on two servers, the files took 7 MB for any number of users. `0` keeps the copies in memory only. Requires a restart. |
| `prefer_best_version` | `false` | `JELLYSWARRM_PREFER_BEST_VERSION` | With `deduplicate_media`, preselect the highest-quality version when opening a merged item. Video versions are ranked by resolution, HDR format, then bitrate in 5 Mbit/s steps. Audio-only streams are ranked by bitrate. Selecting a specific version keeps that version first. Playback started without a version (for example from the home screen) uses the preselected version, unless it resumes the position of another version, the user started another version of the item before, or is continuing a series on the same device. |

---

### Catalog memory

For a smaller cache, try `JELLYSWARRM_CATALOG_CACHE_SIZE_MB=64` and restart the proxy. This budget covers retained listings and their search indexes. Total process memory also includes the copies of the libraries, SQLite, active scans and other caches. If the logs show `Catalog listing exceeds the cache budget and is not retained`, raise the budget to avoid rebuilding that listing on repeated requests.

In a test, the copy of a library with 50,000 small items took about 10 MB. Real items carry more metadata and take more. Listings share the items with the copies. There is one copy per library for all users with the same restrictions, so many different restrictions, such as age limits or blocked tags, cost more memory.

Listings are built from the proxy’s own copies when a user first opens something, and again after a change. In a test with 24,000 items on two servers, that took about 0.5 seconds on a desktop computer and asked no server. In another test with 35,000 items on two servers, the libraries and listings took about 50 MB for one user and 54 MB for 20 users with the same access. Each of them added about 0.4 MB while browsing.

Home uses the viewer’s complete, current inventories for Recently Added, Continue Watching and Next Up. Each row is selected from the listings when it is asked for. Missing metadata, ambiguous viewing history or changes to playback or library access can require a backend request.

For very large libraries, plan enough memory for the copies, and size the cache for the listings in use. With deduplication enabled, a simulated inventory of 2,048,000 unique items from 64 servers retained about 1.3 GiB of Rust heap for one viewer. The debug test process, including its mock servers, peaked at 3.8 GiB during indexing. The benchmark used a 4 GiB catalog budget. The default 256 MiB budget cannot hold the listings of that inventory. The cache budget does not limit the copies of the libraries. Allow additional memory for indexing, database work, and concurrent requests. Metadata, provider matches, distinct library views and additional users affect the space needed.

The Docker image sets `MIMALLOC_PURGE_DELAY=0` to return unused memory to the operating system promptly. For a standalone binary, set the same environment variable before starting the process.

### Notes
- The `session_key` is generated as a secure 64-byte key if not specified, and is stored in the config file for reuse.  
- Each server has its own streaming mode (`Redirect` or `Proxy`). For preconfigured servers, omitting `media_streaming_mode` selects `Proxy`. The admin form preselects `Redirect` for servers added there.
- In `Redirect` mode, players fetch audio and video directly from Jellyfin. Progressive playback, `File` and `Download` use a 307. HLS playlists point directly to the media, including initialization files, partial segments and byte ranges. Jellyswarrm serves playlists, keys and subtitles. Unsupported media links fail instead of falling back to proxy delivery.
- Configure a client-reachable HTTPS backend. Ordinary direct links carry the same reusable Jellyfin API key as progressive redirects, including on HTTP if you configure it. Keep URLs, playlists and access logs private. Jellyswarrm only adds credentials to recognized media paths on the selected backend. Signed media queries and external CDN URLs stay intact.
- Both modes reject upstream HLS redirects. Use `Proxy` when clients cannot reach Jellyfin directly or should not receive its token.
- Rewritten playlists are gzip-encoded for clients that accept it (§10.1) and served as `application/vnd.apple.mpegurl`.
- An environment variable overrides the top-level key of the same name, e.g. `JELLYSWARRM_SERVER_BACKGROUND_CHECK_INTERVAL_SECS`. A double underscore reaches a nested key, e.g. `JELLYSWARRM_DEBUG_USER__USERNAME`.
- Configuration files are resolved from the data directory (`./data` by default), which can be overridden with `JELLYSWARRM_DATA_DIR`.

### Administrator credentials

Back up the database, configuration and any external session key together before upgrading. Keep the same `session_key`. Losing it makes encrypted credentials unreadable. To roll back, restore a matching backup.

On first boot the generated file stores the initial administrator username and a salted Argon2id hash of the password. On upgrade, Jellyswarrm migrates readable backend credentials before replacing the file password. If a saved administrator cannot be read, startup logs the server ID and leaves the row alone. Re-enter that account in management or restart with the original administrator password to retry. Once migrated, backend accounts remain available when you change the management password.

To change the management password, set `password` to a new password or an encoded Argon2id hash and restart. Environment overrides still take precedence. Removing an override restores the file value, so rotate both when retiring an old password. The first file upgrade can sign administrators out once.

For a read-only configuration, supply a persistent session key and a precomputed hash. If a file upgrade cannot be written, startup warns and the old file can still contain plaintext. Restrict its permissions to the owner.

Upgrading to per-login credentials signs players out once. Existing named API keys keep their values and authenticate each mapped backend on first use. For Jellyfin device allowlists, approve the integration device `jellyswarrm-key-<key id>` for password mappings. A Quick Connect mapping uses its own durable credential. Placeholder player device IDs always receive fresh upstream IDs. When a real ID is preserved, Jellyfin may retire the previous upstream token even if the proxy cannot finish saving its replacement.

After registering a server, link it to each user who should have access. Signed-in players can use the new mapping without signing in again. The new server shows up once its libraries were read. The bundled web client then refreshes Home, if it is connected over WebSocket. Other clients can request their library list again. The server must be healthy before Jellyswarrm connects.

If Jellyfin rejects a saved password, automatic sign-in for that mapping pauses across players, keys and restarts. Update the mapping credentials to resume. Temporary sign-in failures have a ten-minute retry delay per login. Editing the mapping clears that delay.

---

### Unauthenticated requests

Requests that have no dedicated route in Jellyswarrm go to the catch-all and are forwarded to a backend server. Requests that carry a valid Jellyswarrm access token (a login token or API key issued by the proxy) are forwarded for any path. The token can be in `Authorization` or `X-Emby-Authorization` with `Token=`, in `X-Emby-Token` or `X-MediaBrowser-Token`, or in the `api_key` query parameter. A token the proxy does not recognise gets a local `401`, the same answer Jellyfin gives for an invalid token, so clients with a stale session are sent back to the login screen. Requests **without** a token are forwarded only when the path is one of the endpoints Jellyfin serves anonymously. Every other unauthenticated request gets a local `404` and never reaches a backend. This stops internet scanners from probing backends through the proxy. Without it, backend admins can see the proxy's IP as the attacker, and fail2ban can ban it.

Legacy audio HLS segment requests follow the same token rules when they reach the streaming handler.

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

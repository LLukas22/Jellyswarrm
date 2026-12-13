# Request and data flow

This guide follows authentication and client operations through the modules in
[Proxy architecture](ARCHITECTURE.md). All code paths are relative to `src/`.

## Before requests arrive

Startup constructs services in [startup/composition.rs](src/startup/composition.rs) and
assembles the client API and management UI in [http/router.rs](src/http/router.rs).
Handlers receive their service handles from `http/state.rs`. Both the state and
`MediaServices` sit behind one `Arc`, because axum clones the matched route's
state for every request. Only the management UI's routes run the cookie,
session, login and flash-message layers; client API requests skip them.

Pages of cached listings are rendered from the stored item JSON as text
(`StoredListing::raw_page`) and sent as they are: only items with a
per-viewer overlay, or refreshed `UserData`, have their top-level fields
re-encoded. Each listing can keep its last rendered page before the caller's
token is inserted. Pages up to 256 KiB share at most 1/32 of the catalog
budget and are discarded before listings under memory pressure. A changed
range, a replacement in the shared item registry or a new user-data revision
forces a fresh render. Incomplete progress lookups are retried on the next
view. The remote-control metadata cache takes a given page once per credential
every five minutes and again when shared item data changes.

The proxy aims to add well under a millisecond to a request. The benchmark in
[http_tests/latency.rs](src/http_tests/latency.rs) times each kind of request
through the proxy and directly against instant backends; run it in release
with `--ignored --nocapture`. Set `BENCH_LOAD=listing` to load the cached
library with 64 clients. Adding `BENCH_PHASE=load` skips the other scenarios,
including the playback progress writes that trigger a user-data refresh.

Requests read little from SQLite. The lookups almost every request makes are
kept in memory once read:
- the caller's login, backend sessions and mapped servers;
- the server registry;
- media-ID mappings and movie-version groups;
- library groups.

Code that writes those tables marks them changed once its transaction has
committed, which discards everything read before
([persistence/epochs.rs](src/persistence/epochs.rs)). Streaming, HLS segments
and progress reports therefore normally run no queries. A library scan writes
its items in a few batched statements per 500 items.

## Authenticating with backend servers

Jellyswarrm separates the **proxy login token** clients use from the **backend
tokens** Jellyfin servers accept.

### Logging in

The client posts a username and password to `/Users/AuthenticateByName`, with
Jellyfin client/device metadata in its authorization header.

```mermaid
flowchart TD
    Login[Client: username, password and device metadata] --> Local{Local login allowed?}
    Local -->|No| Denied[Login fails]
    Local -->|Yes| Backend[Authenticate eligible backend accounts in parallel]
    Backend --> Success{Any backend succeeds?}
    Success -->|No| Denied[Login fails]
    Success -->|Yes| Save[Store backend tokens and backend user IDs per login and backend mapping]
    Save --> Response[Return proxy user ID and proxy login token]
```

- **Existing user:** the local credential must pass first. Only saved server
  mappings are tried, using their backend usernames and decrypted credentials;
  these can differ from the proxy login. A saved backend Quick Connect token is
  validated against its expected backend user instead of a password login.
- **New user:** if automatic user creation is enabled, the supplied credentials
  are tried on configured servers. At least one must succeed before the local
  user and successful mappings are created. Otherwise login is denied.

Backend session tokens are encrypted in storage. The login response substitutes
the local user's virtual IDs and uses the proxy token as its `AccessToken`.

**Code:** [login handler](src/http/client_routes/mod.rs) →
[login orchestration](src/application/accounts.rs) →
[backend mapping authentication](src/auth/mapping_authentication.rs).

### Authenticating later requests

For a mapped user's request that needs a backend:

```mermaid
flowchart TD
    Token[Client: proxy login token or application API key] --> User[Resolve local user]
    User --> Sessions[Load usable backend sessions and mapped access scope]
    Sessions --> Target[Application: select authorized backend]
    Target --> Rewrite[Replace proxy credentials and virtual IDs for that backend]
    Rewrite --> Jellyfin[Jellyfin checks its own backend token and permissions]
```

Tokens can arrive in supported Jellyfin authorization/token headers or an
`api_key`/`ApiKey` query parameter. The proxy resolves the credential to a
login ID and loads that login's sessions on healthy backends. Players can
change their client name or device ID while retaining the same login.
A new mapping wakes connected players through their WebSockets. Other players
and application keys discover missing sessions on their next request. Each
login signs in to healthy password mappings with its stored device metadata.
When another backend is available, player library requests give new logins
one shared second to finish. Slower logins continue in the background.
A completed login signals its own client to refresh library views.
For Quick Connect mappings, both players and keys use the mapping's credential.

**Code:** [token resolution](src/application/accounts.rs),
[request context collection](src/application/request/collect/mod.rs),
[stored sessions](src/auth/service/authorization_sessions.rs),
[outgoing credential replacement](src/application/request/builder.rs).

These diagrams describe mapped-user authentication. Some forwarding/media paths
also allow backend-token passthrough; that does not authenticate a local user.
Proxy Quick Connect is an alternative client login: approval redeems existing
mappings, registers backend sessions and returns the same proxy token
([workflow](src/application/quick_connect.rs)). Management-page login is separate
under `ui/`.

## Forwarding any other request

Most Jellyfin endpoints have no dedicated workflow. The router's catch-all
sends them, along with item mutations, trickplay and playback reports, to
**one** backend and translates the answer. This is the proxy's core path; the
sections below are specializations of it.

```mermaid
flowchart TD
    Client[Client request] --> Guard{HTTP: proxy-owned /Sessions route or web asset?}
    Guard -->|Yes| Local[Answer locally]
    Guard -->|No| Collect[Collect caller, body IDs and healthy backend sessions]
    Collect --> Select{Playback report?}
    Select -->|Yes| Owner[Owner of the reported item]
    Select -->|No| Route[Route by IDs in path, query and body, else first usable backend]
    Owner --> Authorize[Check playlist/collection IDs, swap in backend credentials]
    Route --> Authorize
    Authorize --> Build[Rewrite URL, path/query IDs and JSON body for the backend]
    Build --> Jellyfin[Selected Jellyfin server]
    Jellyfin --> Translate[Translate JSON response back to virtual IDs]
    Translate --> Observe[On success: invalidate caches, record report, commit playback binding]
    Observe --> Response[Client response]
```

| Step | Code |
|---|---|
| Guard and entry point | [`http/forwarding.rs`](src/http/forwarding.rs) |
| Buffer the request | [`http/incoming.rs`](src/http/incoming.rs) |
| Collect caller context | [`application/request/collect/`](src/application/request/collect/mod.rs) |
| Select the backend | [`application/request/routing.rs`](src/application/request/routing.rs), [`application/playback/reports.rs`](src/application/playback/reports.rs) |
| Authorize the target | `OperationRequest::authorize_target` in [`application/request/input.rs`](src/application/request/input.rs), [`application/request/containers.rs`](src/application/request/containers.rs) |
| Build the upstream request | [`application/request/builder.rs`](src/application/request/builder.rs), [`translation/`](src/translation/mod.rs) |
| Send, translate, observe | `forward` in [`application/forwarding.rs`](src/application/forwarding.rs) |

A watched-state change on a merged item (`/UserPlayedItems/{id}` or
`/Users/{user}/PlayedItems/{id}`) is the one
exception to "one backend": it is applied to every authorized copy before the
client gets a response. Errors become status codes in
[`http/error.rs`](src/http/error.rs); only mixed-server playlist/collection
selections and unmapped users get a message body.

## Browsing the catalog

A `GET /Items` request may combine results from several authorized Jellyfin
servers into one listing.

```mermaid
flowchart TD
    Client[Client: GET /Items] --> HTTP[HTTP: authenticate and validate input]
    HTTP --> Plan[Application: resolve authorized libraries and backends]
    Plan --> Index{Fresh inventory covers the request?}
    Index -->|Yes| Local[Select indexed IDs or filter and sort positions]
    Local --> Page
    Index -->|No| Snapshot{Reusable query snapshot?}
    Snapshot -->|Yes| Page[Select requested page]
    Snapshot -->|No| Fetch[Translate requests and fetch through upstream]
    Fetch --> Backends[Authorized Jellyfin servers]
    Backends --> Reconcile[Translate responses and reconcile media identities]
    Reconcile --> Present[Merge, filter and sort]
    Present --> Page
    Page --> Response[HTTP: JSON response]
    Response --> Client
```

**Code:** [HTTP handler](src/http/client_routes/mod.rs) →
[input extraction](src/http/extractors.rs) →
[catalog workflow](src/application/catalog/mod.rs).

The diagram shows a federated listing. The [index](src/application/catalog/search.rs)
selects positions in the [item store](src/application/catalog/item_store.rs).
[Derived reads](src/application/catalog/derived.rs) use the same coverage checks.
Single-owner requests can delegate to
`application/details/`. Application combines `translation/` for ID and URL rewriting,
`upstream/` for transport and `media/` for identity storage. A reusable snapshot
already contains the processed listing; cache hits only paginate it. Incomplete
results are not cached, and incomplete or stale fetches must not erase newer
inventory.

Snapshots belong to a viewer, not a session: every device and login of a
viewer shares them, and the caller's token is written into delivery URLs only
when a page is served. Complete listings that do not depend on watched state
are also kept on disk, so a restart serves them at once and refreshes them
on the next read, including a background read.

After the first health check, the [catalog worker](src/application/catalog/preload.rs)
prepares each mapped viewer's library views, recursive media inventory,
video search and people, artist and studio directories. It waits for the
refreshed folder list before warming grids, folder details, studios and
filters for recognized types. These include movies, TV, music, music videos,
collections, books, photos, home videos and trailers. It uses existing backend sessions
where possible. Otherwise it authenticates the saved mapping without creating
a client login. Temporary password sessions use their own device IDs and
the existing durable logout queue. Quick Connect tokens belong to the mapping.

The worker checks local health and library revisions every 30 seconds and
wakes on mapping changes. It revisits the catalog at the configured freshness
interval, bounded to 30 seconds through five minutes. These reads share
the ordinary cache, scan limits and ongoing builds with clients. Custom
fields, filters and other incompatible requests still load on demand.
Disabling the catalog cache also disables the worker.

At INFO level, inventory scans log the backend, media types, item total and
elapsed time. Discovery counts include only newly mapped top-level media
per page. A duplicate on another server counts separately before merging.

The proxy shares a Jellyfin event socket per active backend account and URL.
A library notification or lost connection makes affected snapshots due on
their next read. Playback notifications advance the viewer's user-data
revision separately. Connections close after ten idle minutes. At most
256 accounts have listeners, and subsequent requests retry failed handshakes
after a minute.

For a complete recursive Items inventory, a continuous, unchanged stream
can skip the scheduled scan. Without continuous coverage the proxy checks
the backend clock, looks for one item saved since the scan began and compares
the current item count with the original count for that account and parent.
Each source keeps its own scan time. A change, uncertain response or lost
connection triggers a read of that source. The first scheduled check after
30 minutes always scans it again. A restart, filtered query or bounded row
cannot establish inventory coverage through a probe.

Automatic and configured library roots share the same discovery and grouping
pipeline. During a partial refresh, verified inputs can join freshly fetched
ones for sorting, deduplication and presentation. Only freshly read sources
can remove library members or update media sightings. A failed refresh
leaves the previous complete listing available.

The admin board, merged roots and request routing share a local index of
configured groups, assignments and automatic library IDs. Two reads in one
SQLite transaction load the index. Group edits, automatic library definition
changes and server changes invalidate it. Viewer refreshes invalidate the
affected routing data without rebuilding the group definitions.

The root builder translates each server's folders in batches and places them
in the configured order using their original backend IDs. It omits groups
with no visible members. The catalog then applies sorting and pagination.
A compatible manual assignment takes precedence over automatic grouping
both when building a root and when resolving a saved ID.

The index describes grouping only. Each viewer has a folder inventory per
server that determines availability. The catalog, My Media and
mapped discovery record fresh reads in the same transaction as the discovery
board sightings. A per-server, per-viewer generation rejects older results.
A complete empty response removes that viewer's folders on that server.
Filtered reads and reads with missing folder metadata update only the
folders they can identify. They preserve all omitted routes. Until the first
complete read, the inventory stays at generation zero so configured groups
can still use their fallback routes.

Automatic IDs are stable names for groups. The publication record remembers
which IDs the viewer has seen. Routing derives membership directly from
the folder's collection type and normalized name in the viewer inventory.
Renames and removals therefore affect saved IDs without a second merge.
Configured groups use the same inventory. Before a complete read, known
incompatible global types still exclude configured members.

Jellyfin still enforces access. Browsing, grouped shows and snapshot refreshes
share the same member-to-session selection and paged fetch loop. An authorized
member without a session counts as missing so the result cannot establish full
coverage.

Management pages consume the same backend change signals. My Media checks
the current mapping before reusing a folder list, counts or a page of cards.
The cache key includes the viewer, backend, mapping, credential fingerprint
and server revision. Playback events do not invalidate folder lists.
Mapped-user discovery and My Media share one scoped inventory. Counts are
filled on demand and a partial failure retries only the missing counts.
Admin credentials always use a separate inventory. A per-server lock serializes
discovery, and the admin page compares its rendered revision with the committed library
revision after discovery to avoid replacing an unchanged board.

The snapshot keeps optional compressed merge inputs in memory under its
viewer, query, ordered accounts and parent IDs. Each listing may use up to
one eighth of the cache budget or 16 MiB, whichever is smaller, divided
between its sources. The cache charges the bytes alongside the listing.
If an input does not fit, the proxy reads that source again when it needs
to rebuild the merge. Reusing an input preserves its original scan time.

Home rows that request up to 100 items without a total count reuse an
existing inventory when possible. Otherwise the proxy requests one window
per backend and caches the combined row separately by size and viewer state.
A plain random sort shuffles indexed positions for each request. When a
backend owns the ranking or no compatible inventory exists, the proxy samples
upstream. Playback filters that need every copy can use a current merged
inventory. Otherwise they require a full scan. Cached upstream windows for
Latest, library roots and bounded rows are checked after
at most 30 seconds. They can reuse an input while its event stream has
continuous coverage, with a forced read at the first check after two
minutes. Suggestions still refresh after at most 30 seconds. Resume and
Next Up share the full merged result across page sizes. Playback writes and
backend user-data notifications invalidate them. Without a notification, a
read after at most 30 seconds triggers a background check.

### Local browsing and search

For the authenticated viewer, modern and legacy views and media-folder
requests share the same complete root listing. Pagination happens after
grouping. Equivalent item, Resume and Latest routes also share results.
Latest uses indexed creation dates. For grouped results the proxy resolves
episodes to shows and tracks to albums in the same inventory, then removes
duplicate parents before applying the limit. Missing dates or unresolved
parents send the original request to the backend.
The proxy preserves the original request for backend calls and change probes.

Single-server folders discovered in the viewer's library inventory use
the same listing cache, with only their owner as a source. New collection
types can build an index on first browse without a predefined grid.
An arbitrary media mapping alone does not identify a library root.

A complete recursive item listing or a complete people, studio or artist
directory keeps an index in the listing's memory budget. Each entry
points to a position in the finished listing. It includes the original title
and the titles of merged copies, before server labels are applied. Matching
is case-insensitive. Exact matches precede prefixes and then substrings,
unless the client specifies an order. Only the requested page is rendered.

Search reuses a fresh listing for the same viewer, source accounts, parents,
response fields and filters. Repeated and comma-separated field and type
lists are supported. A listing may cover more item types than requested.
Compatible sorts reuse the stored items and keep one alternate ordering in
memory. The proxy applies the order before pagination. Cast and studio credits on a film do not establish directory coverage.
Bounded rows, failed scans, search results and listings restored from disk
cannot establish a local index. On a miss the existing federated query runs.

The background preload builds a complete recursive inventory for each
viewer. Search keeps its deduplication policy even when automatic library
merging is off. Library-specific inventories cover seasons and episodes in
TV libraries and tracks and playlists in music libraries. The index records
child positions under the translated series and album IDs. Season, episode
and track requests use these positions when the inventory covers the parent,
child type and requested fields. Directory results, merged
results and results with individual copies retain distinct coverage.

`Ids` first resolves membership and checks authorization for each requested
ID. The lookup can then reuse exact client IDs from global and library
inventories for the same viewer and active accounts. It fetches missing
items from their owners, restores request order and paginates once. Explicit
source requests, incompatible fields and playback refreshes still use the
backend. A user-data change prevents an old ID lookup or filtered page from
answering for the new revision.

The index evaluates favorites, played state, resume positions, media types,
years, age ratings, genres and tags before pagination. It also supplies
search hints, counts and legacy filter options when coverage is sufficient.
Resume requires a current user-data revision. During inventory builds the
proxy remembers which copy supplied each resume position. Next Up uses
regular episodes in season and episode order and ranks shows by the last
watched episode's playback date. Rewatching, ambiguous progress and missing
episode coverage fall back to the original feed.

Filters2 and genre ID or language filters can reuse translated genre IDs
and stream metadata from complete listings. Local language options use the
stream code as both name and value. The default preload omits MediaStreams
to limit bandwidth and memory. Incomplete filter data falls back to the
server. The backend owns recommendations and playlist membership and order.
Upcoming, recommendations, playlist items and fallback search hints can
reuse a successful source page for up to 30 seconds. Access and translation
run for each caller.

Explicit item detail projections can reuse indexed series, seasons, albums
and artists. Playable items also require a single ungrouped item with user
data and explicitly requested media sources. Full details, version selection
and playback negotiation retain their existing source paths.

Filter and detail lookups retain successful source documents in a separate
memory cache for at most five minutes. Its budget is one thirty-second of
the configured listing budget, capped at 16 MiB. Keys include the viewer,
backend account, request and current revisions. Access checks, response
translation and version selection still run on every read.

Music uses the same inventory and source routing as video. Artist, album and
track identities use the corresponding MusicBrainz IDs. Recording IDs are a
fallback for tracks and include the release ID when available. Release groups
alone cannot merge albums. The proxy resolves track and album links to the
viewer’s published groups after reconciliation and keeps artwork source IDs.

Episode merging looks up distinct series IDs in batches of 500 before
matching episodes. It resolves series and season links again after publishing
new groups so navigation reflects the merge. To measure root and Next Up rebuilds and repeat
Favorites visits against two local test servers, run
`cargo test --release -p jellyswarrm-proxy --lib home_page_latency -- --ignored --nocapture`.

Each viewer's listing still comes from their own backend account, which
decides what they may see. Item data is shared between viewers, though: the
proxy keeps one registry of translated items from all backends, and each
listing holds only pointers into it plus what belongs to its viewer, such as
watched state and per-viewer counts. Once one viewer scanned a library, other
viewers scan it lean, asking only for IDs, `Etag`s and their own values. For
up to 32 missing or changed records covering at most half a page, the proxy
fetches those IDs and verifies the IDs and `Etag` values before translation.
Larger changes and failed checks fetch the entire page. Each new version
replaces the registered one, so every cached listing of every viewer
serves it at once. Listings that ask for `MediaSources` or `MediaStreams`,
which follow each viewer's language preferences, are not shared.

## Starting and delivering playback

Choosing a playable source and delivering its bytes are separate requests.
The mapped-user path below uses media mappings and playback bindings to keep
them on the right backend.

### 1. Negotiate a source

```mermaid
flowchart TD
    Request[Client: PlaybackInfo] --> Select[Application: select authorized backend and source]
    Select --> Backend[Jellyfin: negotiate playback]
    Backend --> Prepare[Translate response and reconcile source mappings]
    Prepare --> Bind[Validate final response and commit playback bindings]
    Bind --> Response[Client receives virtual IDs and delivery URLs]
```

When a player resumes a merged item, the proxy matches the positive start
position to the viewer's copy. Continue Watching and item details supply
the backend progress, including after a restart. Successful playback reports
also identify the exact media source within that copy. The playback registry
keeps up to 20,000 hints for 24 hours of inactivity, keyed by viewer, backend
account and member ID. After eviction, Jellyfin progress still identifies the
copy but may omit which edition on that server was playing.

The details page puts the resume source first. A specific selection takes
precedence. Without one, a matching resume position takes precedence over
episode continuity. Unavailable copies fall back to normal routing.
Bindings are
published only after reconciliation and final-response validation.

**Code:** [negotiation](src/application/playback/negotiation/mod.rs),
[target selection](src/application/playback/target.rs).

### 2. Deliver the media

```mermaid
flowchart TD
    Request[Client: stream, playlist or resource URL] --> Resolve[Resolve authorized target from IDs and any playback binding]
    Resolve --> Mode{Backend streaming mode}
    Mode -->|Proxy| Fetch[Proxy fetches from Jellyfin using backend credentials]
    Fetch --> Stream[Client receives bytes or rewritten HLS playlist]
    Mode -->|Redirect| Redirect[Client receives backend URL with backend token]
    Redirect --> Direct[Client fetches directly from Jellyfin]
```

Delivery can use explicit media/source IDs without a prior `PlaybackInfo` request;
when a known binding is used, it must agree with the request's other routing inputs.
In proxy mode, HLS links are translated for subsequent proxy requests. In redirect
mode, the backend token is placed in the URL because redirects cannot forward an
authorization header.

**Code:** [delivery selection](src/application/playback/resources.rs),
[bindings](src/playback.rs),
[streaming and redirects](src/upstream/delivery.rs).

## Sending a remote-control command

`POST /Sessions/{id}/Playing` tells another connected client to play media. Unlike
stream delivery, the command stays inside Jellyswarrm.

```mermaid
flowchart TD
    Controller[Controller client] --> HTTP[HTTP: authenticate and parse command]
    HTTP --> Checks{Application: target, capability and media-access checks}
    Checks -->|Allowed| Gate{SyncPlay: group playback gate}
    Checks -->|Rejected| Error[HTTP error to controller]
    Gate -->|Conflict| Error
    Gate -->|Allowed| Queue[Sessions: bounded queue for current connection]
    Queue --> Socket[HTTP WebSocket adapter]
    Socket --> Target[Target client]
```

**Code:** [session routes](src/http/client_sessions/routes.rs) →
[application checks and coordination](src/application/client_sessions/mod.rs) →
[WebSocket delivery](src/http/client_sessions/websocket.rs).

Delivery failures also become HTTP errors.

Client sessions track presence and connections; playback bindings track media
routing. Accordingly, `/Sessions/Playing`, `/Sessions/Playing/Progress` and
`/Sessions/Playing/Stopped` are playback telemetry, not remote commands: they use
the media-report workflow and still reach the selected Jellyfin backend.

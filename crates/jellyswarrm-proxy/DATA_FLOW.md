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
Read-only application keys establish their own sessions for password mappings.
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
    Plan --> Snapshot{Reusable snapshot?}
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

The diagram shows a federated listing; single-owner requests can delegate to
`application/details/`. Application combines `translation/` for ID and URL rewriting,
`upstream/` for transport and `media/` for identity storage. A reusable snapshot
already contains the processed listing; cache hits only paginate it. Incomplete
results are not cached, and incomplete or stale fetches must not erase newer
inventory.

Snapshots belong to a viewer, not a session: every device and login of a
viewer shares them, and the caller's token is written into delivery URLs only
when a page is served. Complete listings that do not depend on watched state
are also kept on disk, so a restart serves them at once and refreshes them
behind the first view.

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

The index describes grouping only. The latest complete folder inventory for
each viewer and server determines availability. The catalog, My Media and
mapped discovery record fresh reads in the same transaction as the discovery
board sightings. A per-server, per-viewer generation rejects older results.
A complete empty response removes that viewer's folders on that server.
Filtered sightings can seed an inventory at generation zero. They cannot
overwrite a complete inventory or remove unseen folders.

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
Random samples bypass the cache. Playback filters that need every copy still
use a full scan. Latest, library roots and bounded rows are checked after
at most 30 seconds. They can reuse an input while its event stream has
continuous coverage, with a forced read at the first check after two
minutes. Suggestions still refresh after at most 30 seconds. Resume and
Next Up share the full merged result across page sizes and refresh in the
background on every hit.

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

Explicit source selections win over episode-server preferences. Bindings are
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

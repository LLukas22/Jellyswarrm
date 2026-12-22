# Proxy architecture

Jellyswarrm presents several Jellyfin servers as one. This page maps the
top-level modules so you know where to look; see
[request and data flow](DATA_FLOW.md) for how a request moves through them.

All module paths below are relative to `src/`.

## Where code for a feature goes

Most features are split into up to three tiers, with the same module name in
each tier so you can find all of them by name:

| Tier | Location | Owns |
|---|---|---|
| Adapter | `http/<feature>` or `ui/` | Axum extraction, status codes and rendering. One handler calls one application workflow. |
| Workflow | `application/<feature>` | Steps that combine several feature services, access checks and upstream requests for one operation. |
| Feature state | `<feature>/` (or a submodule of `auth/`, `media/`) | Owned state, storage and rules for one concept. No HTTP types, no other features' workflows. |

| Feature | Adapter | Workflow | Feature state |
|---|---|---|---|
| Backend fallback and playback reports | `http/forwarding.rs` | `application/forwarding.rs` | (none) |
| Quick Connect | `http/quick_connect.rs` | `application/quick_connect.rs` | `auth/quick_connect/` |
| Linking a backend account, by password or Quick Connect | `ui/user/servers.rs`, `ui/admin/users.rs` | `application/server_mappings.rs` | `auth/quick_connect/pending.rs` |
| Client sessions, remote control | `http/client_sessions/` | `application/client_sessions/` | `client_sessions/` |
| SyncPlay | `http/syncplay.rs` | `application/syncplay.rs` | `syncplay/` |
| Playback | `http/client_routes/` | `application/playback/` | `playback.rs` |
| Catalog and item details | `http/client_routes/` | `application/catalog/`, `application/details/` | `media/` |
| Connection speeds | `http/bandwidth.rs`, `ui/bandwidth.rs` | `application/bandwidth.rs` | `bandwidth/` |
| Statistics (admin) | `ui/admin/statistics.rs` | `application/admin/statistics.rs` | `statistics/` |
| Libraries, servers (admin) | `ui/admin/` | `application/admin/` | `libraries/`, `servers/` |

Add a workflow tier only when an operation needs more than one feature service;
simple reads may go straight from an adapter to feature state. Dependencies point
down this table: feature state never imports `application`, `http` or `ui`.

Tests follow the code they exercise. Small tests stay inline; larger suites live
in a `tests.rs` (or a named `*_tests.rs`) next to their owning `mod.rs`. HTTP
contract tests are in `../tests/http/`, compiled into the library test target as
`http_tests`. Real-server and browser tests are in the rest of `../tests/`.

## Startup and incoming requests

| Module | Purpose |
|---|---|
| `startup/` | Starts the process: loads configuration, constructs services, assembles both routers and owns background tasks and shutdown. |
| `http/` | Handles the client API, authentication extraction, WebSocket connections, embedded web assets and HTTP responses. `http/state.rs` holds the service handles these handlers need. |
| `ui/` | Serves the management pages, forms and UI login. It is separate from the client API because its presentation and authentication needs differ: `ui/state.rs` holds its service handles, and its cookie sessions are layered inside the router that `http/router.rs` mounts. Handlers return `UiResult`; `ui/error.rs` renders every failure. |
| `application/` | Coordinates catalog, playback, account and administration operations. It decides which backends a caller may use and combines the services needed to complete a request. Steps every workflow shares (collecting the caller context, backend routing, target authorization, upstream request building) live in `application/request/`; the media service handles they use in `application/media_services.rs`. |

`main.rs` supplies the Tokio runtime and calls the library's only public entry
point, `run()`. Startup wires the modules together.

## Feature services

| Module | Purpose |
|---|---|
| `auth/` | Local users, credentials, API keys, backend authorization sessions (`auth/service/authorization_sessions.rs`), backend account mappings and Quick Connect. `auth/temporary_login.rs` owns short-lived backend logins for administration, validation and account sync: whoever opens one closes it. |
| `servers/` | Backend registration, addresses, health and stable server ordering. |
| `libraries/` | Virtual library groups and their backend members. |
| `media/` | Media grouping and deduplication rules, virtual ID mappings, versions and catalog inventory. |
| `statistics/` | What each host holds, for the admin statistics: items from the catalog index, sizes and formats from explicit scans, and the title ranking. |
| `bandwidth/` | Observed connection speeds. Meters and playback reports feed it. `BandwidthService` returns the best estimate per device (`devices`) and per backend (`backends`), and is available to every media workflow through `MediaServices`. |
| `playback.rs` | Playback-session and stream bindings that keep later requests on the right backend. |
| `client_sessions/` | Connected client presence, observed playback state and bounded message delivery. |
| `syncplay/` | Group membership, shared queues and synchronized playback control. |

Three kinds of "session" exist and are kept apart by name:
**authorization sessions** (`auth`) hold backend tokens per login and backend mapping,
**playback sessions** (`playback.rs`) track *where media is playing*, and
**client sessions** (`client_sessions/`) track *which clients are connected*.

## Translation, transport and storage

| Module | Purpose |
|---|---|
| `translation/` | Inspects and translates JSON, URLs and identifiers between the virtual server and a selected backend. `json_processor.rs` has the one walk over a document. Requests and responses first collect the IDs in it, look them up in one batch, then replace them. |
| `upstream/` | Makes backend requests and delivers JSON, streams and HLS playlists. |
| `persistence/` | Opens SQLite, runs migrations and converts shared values to database representations. Its change counters keep the feature services' in-memory read caches exact. SQL also still lives in feature services. |
| `config/` | Loads configuration, provides startup and runtime settings, and serializes save/reload operations. |

Handlers read runtime settings through `SettingsView`; configuration changes go
through `ConfigurationService`.

## Shared vocabulary

| Module | Purpose |
|---|---|
| [`jellyswarrm-media`](../jellyswarrm-media/src/lib.rs) | Separate crate: media items, listing envelopes and their enums, server and virtual item IDs, ID normalization and media identity rules. It has no HTTP, SQL or credential dependencies, so `media/storage/` converts virtual IDs to and from text. |
| [`jellyswarrm-catalog`](../jellyswarrm-catalog/src/lib.rs) | Separate crate: in-memory item listings, the index that answers other reads from them, and what a client's catalog query means. It does no I/O and knows no servers, requests or credentials: `application/catalog/` fetches and translates items, decides who may read a listing and how long it is valid, and keeps listings on disk. |
| `domain/` | Proxy-only IDs (backend items, streams, playback sessions, viewers) and security values. |
| `protocol/` | Jellyfin wire conventions: login, server and playback DTOs (`protocol/models/`), authorization headers, caller and device identity, JSON body framing, route classification and URL conventions. |

## Following a request

Start with the [data flow guide](DATA_FLOW.md) to see how background indexing
and client requests share the same catalog. For a media read, check
[`application/catalog/read.rs`](src/application/catalog/read.rs), which answers
from the index or picks the operation's fallback.

| In `application/catalog/` | Purpose |
|---|---|
| `read.rs`, `read/` | One entry point per operation. `plan` names the listing a request needs, `index` answers from indexed listings and `page` serves the result. |
| `build.rs` | Scans the sources of a missing listing and finishes it. |
| `merge.rs` | Merges the sources of every listing, bounded or complete, into one order and groups their copies. |
| `snapshots.rs` | Keeps finished listings: admission, eviction, revisions, freshness and one shared build per listing. |

A local hit skips backend selection and request translation. The
[forwarder](src/application/forwarding.rs) handles misses and operations
that require a backend.

Playback and writes use authorized backend mappings. Remote control uses
client sessions, SyncPlay rules and WebSocket delivery.

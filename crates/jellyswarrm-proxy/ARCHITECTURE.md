# Proxy architecture

Jellyswarrm presents several Jellyfin servers as one. This page maps the
modules so you know where to look. [Request and data flow](DATA_FLOW.md) explains
how the background index and client requests share the same catalog.

All module paths below are relative to `src/`.

## The path of a request

Every client request takes the same steps, one module each:

```mermaid
flowchart LR
    Client --> Request["request/<br/>who sent it, what does it want,<br/>which backend is it for"]
    Request --> Router["router.rs<br/>which handler answers it"]
    Router --> Handlers["handlers/<br/>what happens"]
    Handlers --> Response["response.rs<br/>how the result is written"]
    Handlers <--> Backends[(Jellyfin servers)]
    Handlers <--> Index["index/<br/>listings"]
    Backends -->|in the background| Indexer["indexer/<br/>one copy of every library"]
    Indexer --> Index
    Response --> Client
```

| Step | Module | What it does |
|---|---|---|
| 1. Analyze | `request/` | `analyze` runs before every handler and resolves the caller (`caller.rs`) and the meaning of the path (`route.rs`). A handler that takes a `ClientRequest` also gets what the body names (`body.rs`) and the backends the caller may use. `backend.rs` picks the one backend a request belongs to and checks access. |
| 2. Route | `router.rs` | The table of all routes, one line each. A path without a line goes to `handlers/forward.rs`. |
| 3. Process | `handlers/` | One module per topic, listed below. |
| 4. Respond | `response.rs` | The only place that turns errors into status codes and writes headers for a body. |

A rule about a single path belongs in `request/route.rs`. A handler never parses
a path or token itself, and it returns data or an `ApplicationError`, not a status
code.

| In `handlers/` | Requests |
|---|---|
| `library.rs` | Browsing. Listings come from `index/`, single items from `details/`. |
| `playback/` | In the order a player uses it: `negotiation` answers PlaybackInfo, `resources` serves the streams, `reports` follow the progress, `live` opens and closes live TV. All of them find the backend through `target`; `preference` chooses a copy when the client names none. |
| `forward.rs` | Everything without a handler of its own: pick a backend, translate the IDs both ways, pass the rest through. |
| `accounts.rs`, `quick_connect.rs` | Sign-in, users and API keys. |
| `sessions/`, `syncplay.rs` | Connected clients, their WebSocket, remote control and group playback. |
| `system.rs` | Server info, branding, health and the embedded web client. |

To follow one request, find its line in `router.rs` and open the handler it names.

## Browsing

The proxy coordinates the two workflows below. Both use
[`jellyswarrm-index`](../jellyswarrm-index/src/lib.rs) for the shared library
data. The crate depends on `jellyswarrm-catalog` and `jellyswarrm-media`. It can
answer questions about copies without a running proxy or a database.

| Module | Purpose |
|---|---|
| `indexer/` | Reads the backends' libraries in the background and keeps one copy of each. See [below](#reading-the-backends-libraries). |
| `index/` | The listings. It builds them from the indexer's copies, merges the servers, keeps them in memory, and answers reads from them. Handlers only call the functions `index/mod.rs` exports. |
| `details/` | One item's full document from its owner, with the versions other backends have of it. |

| In `index/` | Purpose |
|---|---|
| `read.rs`, `read/` | One entry point per operation. `plan` distinguishes browsing, background preparation and home rows. `index` answers from indexed listings and `page` serves the result. Home rows use cached progress or the backend’s native feed. |
| `sources.rs` | Which backends a listing reads, the library or show it reads on each, and how their rows become one listing. |
| `build.rs`, `fetch.rs` | Build a missing listing. `fetch` takes the items from the indexer's copies, or from the backend if they do not hold what the request asks for. |
| `merge.rs` | Merges the sources of every listing, bounded or complete, into one order and groups their copies. |
| `shared.rs` | Builds and reuses a listing for viewers with the same access and merged IDs. Caches each viewer’s progress and records where to resume playback. |
| `snapshots.rs` | Keeps finished listings: admission, eviction, revisions, freshness and one shared build per listing. |
| `prepare.rs` | Prepares common listings from shared copies for local viewers who used the catalog in the last ten minutes. |

## Reading the backends' libraries

`indexer/` is the only module that asks a backend for something no client is
waiting for. Its aim is to ask for as little as possible: a library is read once
for all users who see the same in it, and later only what changed.

```mermaid
flowchart LR
    Follow["follow.rs<br/>who is there, who may see what,<br/>what Jellyfin announces"] -->|plan| Sync["sync.rs<br/>read once, then only changes"]
    Sync --> Copy["copy.rs<br/>one copy per library"]
    Copy <-->|restart| Disk["disk.rs"]
    Copy --> Read["read.rs<br/>find a listing in the copies"]
    Read --> Index["index/"]
    Follow --> Account["account.rs<br/>what each user watched"]
    Account -->|when needed| Index
```

| In `indexer/` | Question it answers |
|---|---|
| `mod.rs` | What does the rest of the proxy call, and which tasks run? There are two per backend, `follow` and `sync`. |
| `plan.rs` | Who reads what? Fetches permissions and folders, then picks one reader per copy using the index crate’s access rules. |
| `follow.rs`, `socket.rs` | Who uses the backend, and what does it announce? Keeps one shared reader per backend and a WebSocket for each participating account. Saved logins alone do not activate viewers. |
| `sync.rs` | What has to be asked now? The first read of a library, then only items saved since the last look, plus a total that shows whether anything is missing. |
| `scan.rs` | How is one long listing read page by page? Client requests that reach a backend use it, too. |
| `copy.rs` | Which changes does a copy reflect? Passes translated pages to the index crate and tracks reconciliation generations and missing writes. |
| `disk.rs` | What survives a restart? One file per copy, for everybody who reads it. Nothing is saved per user. |
| `account.rs` | Owns one sparse overlay per backend account. Fills visible IDs on demand, expanding to filtered history for personal selection or deep browsing. Announcements update it. An hour of inactivity releases it. |
| `read.rs` | Are the copies ready? Resolves an account’s query against current copies, waits for pending changes and lets `index/` fall back to Jellyfin when needed. |

To see what it does, look for these messages in the log:

| Message | Level | Meaning |
|---|---|---|
| `Planned the library index` | info | Which account reads which library. |
| `Updated the library index` | info | What was read or changed, with the number of requests it took. |
| `Loaded the library index from disk. Nothing changed since` | info | After a restart: these libraries did not have to be read. |
| `The library index misses changes. Reading the library again` | info | The total did not fit twice in a row. |
| `The library index broke down. Starting it again soon` | error | A bug ended one of the two tasks of a backend. Its panic message is above. Clients read from the backend until the index starts over a minute later. |
| `Read a listing from the backend that the library index does not hold` | info | A client asked for something the copies cannot answer. |
| `The library index is up to date` | debug | The backend was asked and nothing had changed. |
| `Loaded an account's watched state` | debug | A read needed personal data that was missing or stale. |
| `Prepared a viewer's catalog` | debug | `index/prepare.rs` built somebody's listings, or took those of others with the same access. This asks no backend for items. |
| `A viewer needs a listing of their own` | debug | For this viewer, other copies are the same title than for the others with the same access. |

## What handlers work with

`services.rs` builds the long-lived services once, for startup and for the tests.
Every handler gets the same `State<Services>`. Each service owns the state and rules of one concept, and none
of them imports `handlers/` or `ui/`.

| Module | Purpose |
|---|---|
| `auth/` | Local users, credentials, API keys, backend authorization sessions (`auth/service/authorization_sessions.rs`), backend account mappings and Quick Connect. `auth/temporary_login.rs` owns short-lived backend logins for administration, validation and account sync: whoever opens one closes it. `auth/federation.rs` creates and deletes a user's accounts on the backends with them. |
| `servers/` | Backend registration, addresses, health and stable server ordering. |
| `libraries/` | Virtual library groups and their backend members. |
| `media/` | Media grouping and deduplication rules, virtual ID mappings, versions and catalog inventory. See [below](#media-identities). |
| `statistics/` | What each host holds, for the admin statistics: items from the indexer's copies, sizes and formats from explicit scans, and the title ranking. |
| `bandwidth/` | Observed connection speeds. Meters and playback reports feed it. `BandwidthService` returns the best estimate per device (`devices`) and per backend (`backends`). |
| `playback.rs` | Playback-session and stream bindings that keep later requests on the right backend. |
| `client_sessions/` | Connected client presence, observed playback state and bounded message delivery. A request's own client session is found once, by `request/`. |
| `syncplay/` | Group membership, shared queues and synchronized playback control. |

Three kinds of "session" exist and are kept apart by name:
**authorization sessions** (`auth`) hold backend tokens per login and backend mapping,
**playback sessions** (`playback.rs`) track *where media is playing*, and
**client sessions** (`client_sessions/`) track *which clients are connected*.

### Media identities

Every item of a backend has a virtual ID, and a title with copies on several
backends has one more for all of them. **Both are the same for every user.**
`media/storage/` keeps them in these tables, which hold more than movies despite
their names:

| Table | Holds | Per user? |
|---|---|---|
| `media_mappings` | An item of a backend and its virtual ID. | no |
| `movie_catalog_scopes` | The views in which copies are matched, such as `catalog:all`, `automatic:<library>` or `aggregate:<show>`. A title can have another ID in another view. | no |
| `movie_version_members`, `movie_version_aliases` | The items of a view and their provider IDs. | no |
| `movie_version_groups`, `_group_ids`, `_group_aliases` | Titles with several copies, their IDs and provider IDs. An ID from before two groups were merged leads to the remaining one. | no |
| `movie_version_sources` | Which copy has which version. | no |
| `movie_catalog_sources`, `movie_catalog_sightings` | Lists of the items a backend reported. The library index has one per access, and a direct answer of the backend belongs to the user who asked. A user can read both: their own then only has what the index does not know yet. | only direct answers |
| `movie_catalog_viewers`, `movie_catalog_viewer_sources` | Which of these lists a user reads. | yes |

So a user costs a few rows, not a copy of the catalog. The lists decide which
copies of a title somebody gets, and whether they are shown as one item.

## Talking to backends

| Module | Purpose |
|---|---|
| `protocol/` | Jellyfin wire conventions: login, server and playback DTOs (`protocol/models.rs`), authorization headers, device identity, JSON body framing and URL conventions. |
| `translation/` | One `Translator` between the virtual server and a selected backend. `to_backend.rs` rewrites a request (URL, credentials, JSON body), `to_client.rs` a JSON response and `delivery_urls.rs` the media URLs in responses and playlists. Both directions use the one walk over a document in `json.rs`: collect the IDs, look them up in one batch, then replace them. |
| `upstream/` | Sends finished requests to backends and delivers JSON, streams and HLS playlists. |

## Management pages

`ui/` serves the management pages, their forms and their login. It is separate from
the client API because its presentation and authentication differ. `ui/state.rs`
adds what only these pages need to the shared services, and the cookie sessions are
layered inside the router that `router.rs` mounts. Handlers return `UiResult`;
`ui/error.rs` renders every failure.

## Startup, settings and storage

| Module | Purpose |
|---|---|
| `startup/` | Loads configuration, opens the database, starts the background tasks and serves both routers until shutdown. `main.rs` supplies the Tokio runtime and calls the library's only public entry point, `run()`. |
| `config/` | Loads configuration, provides startup and runtime settings, and serializes save/reload operations. Handlers read settings through `SettingsView`; changes go through `ConfigurationService`. |
| `persistence/` | Opens SQLite, runs migrations and converts shared values to database representations. Its change counters keep the services' in-memory read caches exact. SQL also still lives in the services. |
| `domain/` | Proxy-only IDs (users, backend items, streams, playback sessions) and security values. |

## Separate crates

| In [`jellyswarrm-index`](../jellyswarrm-index/src/lib.rs) | Purpose |
|---|---|
| [`access.rs`](../jellyswarrm-index/src/access.rs) | Derives library and directory keys from Jellyfin permissions and folders. Accounts share the keys for their group and have a separate key for private items. |
| [`copy.rs`](../jellyswarrm-index/src/copy.rs) | Strips personal state, builds and updates immutable library copies, and encodes or decodes them using catalog storage. |
| [`query.rs`](../jellyswarrm-index/src/query.rs) | Determines which copies a request needs, checks coverage and selects rows and fields for paging. |
| [`viewer.rs`](../jellyswarrm-index/src/viewer.rs) | Maps displayed rows to backend IDs for batched reads and maps progress back to the merged rows. |

The proxy supplies the authenticated account, checks freshness, and owns all
network, filesystem and database operations. The two libraries beneath the
index are also used directly by the proxy.

| Crate | Purpose |
|---|---|
| [`jellyswarrm-media`](../jellyswarrm-media/src/lib.rs) | Media items, listing envelopes and their enums, server and virtual item IDs, ID normalization, media identity rules and playback progress merging. It has no HTTP, SQL or credential dependencies, so `media/storage/` converts virtual IDs to and from text. |
| [`jellyswarrm-catalog`](../jellyswarrm-catalog/src/lib.rs) | In-memory item listings, the index that answers other reads from them, and what a client's catalog query means. Provides the item store and saved item format used by library copies and the listing and search operations used by the proxy. |

## Tests

Small tests stay at the end of the file they test; larger suites live in a
`tests.rs` (or a named `*_tests.rs`) next to it. HTTP contract tests are in
`../tests/http/`, compiled into the library test target as `http_tests`.
Real-server and browser tests are in the rest of `../tests/`.

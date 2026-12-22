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
    Handlers <--> Index["index/<br/>background catalog"]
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

| Module | Purpose |
|---|---|
| `index/` | The background copy of every library. It scans, merges, stores and refreshes listings on its own, and answers reads from them. Handlers only call the functions `index/mod.rs` exports. |
| `details/` | One item's full document from its owner, with the versions other backends have of it. |

| In `index/` | Purpose |
|---|---|
| `read.rs`, `read/` | One entry point per operation. `plan` names the listing a request needs, `index` answers from indexed listings and `page` serves the result. |
| `sources.rs` | Which backends a listing reads, the library or show it reads on each, and how their rows become one listing. |
| `build.rs`, `fetch.rs` | Scan the sources of a missing listing and finish it. |
| `merge.rs` | Merges the sources of every listing, bounded or complete, into one order and groups their copies. |
| `snapshots.rs` | Keeps finished listings: admission, eviction, revisions, freshness and one shared build per listing. |
| `preload.rs`, `changes/` | The background work: prepare each viewer's catalog and notice what changed. |

## What handlers work with

`services.rs` builds the long-lived services once, for startup and for the tests.
Every handler gets the same `State<Services>`. Each service owns the state and rules of one concept, and none
of them imports `handlers/` or `ui/`.

| Module | Purpose |
|---|---|
| `auth/` | Local users, credentials, API keys, backend authorization sessions (`auth/service/authorization_sessions.rs`), backend account mappings and Quick Connect. `auth/temporary_login.rs` owns short-lived backend logins for administration, validation and account sync: whoever opens one closes it. `auth/federation.rs` creates and deletes a user's accounts on the backends with them. |
| `servers/` | Backend registration, addresses, health and stable server ordering. |
| `libraries/` | Virtual library groups and their backend members. |
| `media/` | Media grouping and deduplication rules, virtual ID mappings, versions and catalog inventory. |
| `statistics/` | What each host holds, for the admin statistics: items from the catalog index, sizes and formats from explicit scans, and the title ranking. |
| `bandwidth/` | Observed connection speeds. Meters and playback reports feed it. `BandwidthService` returns the best estimate per device (`devices`) and per backend (`backends`). |
| `playback.rs` | Playback-session and stream bindings that keep later requests on the right backend. |
| `client_sessions/` | Connected client presence, observed playback state and bounded message delivery. A request's own client session is found once, by `request/`. |
| `syncplay/` | Group membership, shared queues and synchronized playback control. |

Three kinds of "session" exist and are kept apart by name:
**authorization sessions** (`auth`) hold backend tokens per login and backend mapping,
**playback sessions** (`playback.rs`) track *where media is playing*, and
**client sessions** (`client_sessions/`) track *which clients are connected*.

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

| Crate | Purpose |
|---|---|
| [`jellyswarrm-media`](../jellyswarrm-media/src/lib.rs) | Media items, listing envelopes and their enums, server and virtual item IDs, ID normalization and media identity rules. It has no HTTP, SQL or credential dependencies, so `media/storage/` converts virtual IDs to and from text. |
| [`jellyswarrm-catalog`](../jellyswarrm-catalog/src/lib.rs) | In-memory item listings, the index that answers other reads from them, and what a client's catalog query means. It does no I/O and knows no servers, requests or credentials: `index/` fetches and translates items, decides who may read a listing and how long it is valid, and keeps listings on disk. |

## Tests

Small tests stay at the end of the file they test; larger suites live in a
`tests.rs` (or a named `*_tests.rs`) next to it. HTTP contract tests are in
`../tests/http/`, compiled into the library test target as `http_tests`.
Real-server and browser tests are in the rest of `../tests/`.

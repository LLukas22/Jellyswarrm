# Proxy architecture

Jellyswarrm presents several Jellyfin servers ("backends") as one. This page says
where the code for something lives and which rules hold everywhere.
[DATA_FLOW.md](DATA_FLOW.md) explains what happens at runtime.

Module paths are relative to `src/`. Every source file starts with a comment that says
what it is for.

## The path of a request

```mermaid
flowchart LR
    Client --> Request["request/<br/>who sent it, what does it want"]
    Request --> Router["router.rs<br/>which handler answers it"]
    Router --> Handlers["handlers/<br/>what happens"]
    Handlers --> Response["response.rs<br/>how the result is written"]
    Response --> Client
    Handlers <--> Index["index/<br/>listings"]
    Handlers <--> Backends[(Jellyfin servers)]
    Backends -->|in the background| Indexer["indexer/<br/>copies of the libraries"]
    Indexer --> Index
```

To follow a request, find its line in `router.rs` and open the handler it names. A
path without a line goes to `handlers/forward.rs`, which picks a backend, translates
the IDs both ways and passes the rest through.

## Modules

| Module | Purpose |
|---|---|
| **Requests** | |
| `request/` | Finds out who sent a request, what its path and body mean, and which backend it belongs to. Checks access. |
| `handlers/` | One module per topic, such as browsing, playback, accounts or sessions. |
| `response.rs` | Turns results and errors into HTTP responses. |
| **Browsing** | |
| `indexer/` | Reads the backends' libraries at startup, keeps one copy of each and follows changes. |
| `index/` | Builds listings from those copies, merges the backends and answers reads. |
| `details/` | One item's full document from its owner, with the versions on other backends. |
| **Services** | |
| `services.rs` | Builds the services below once. Handlers get them as `State<Services>`. |
| `auth/` | Users, API keys, Quick Connect, and their accounts and logins on the backends. |
| `servers/` | The backends: address, health and order of preference. |
| `libraries/` | Virtual libraries, their backend members and each user's Home preferences. |
| `media/` | Virtual IDs, and which items are copies of the same title. |
| `playback.rs` | Which backend plays what, so that later requests reach the same one. |
| `client_sessions/`, `syncplay/` | Connected clients, remote control and group playback. |
| `bandwidth/`, `statistics/` | Connection speeds, and what each backend holds. |
| **Backends** | |
| `protocol/` | Jellyfin's wire format: DTOs, headers and URLs. |
| `translation/` | Swaps virtual IDs, URLs and credentials for a backend's own, and back. |
| `upstream/` | Sends requests to backends and delivers JSON, streams and HLS playlists. |
| **The rest** | |
| `ui/` | The management pages, with their own login and error pages. |
| `startup/`, `config/` | Start, shutdown and settings. |
| `persistence/`, `domain/` | SQLite and its migrations, and the proxy's own ID types. |

Three crates below the proxy use no network and no database. Of these, each uses only
the ones listed after it:

| Crate | Purpose |
|---|---|
| [`jellyswarrm-index`](../jellyswarrm-index/src/lib.rs) | Library copies: who can share one, how it is updated and which rows answer a query. |
| [`jellyswarrm-catalog`](../jellyswarrm-catalog/src/lib.rs) | Listings in memory, searching them, and what a client's query means. |
| [`jellyswarrm-media`](../jellyswarrm-media/src/lib.rs) | Media items, their IDs, and the rules for what is the same title. |

## Rules

- **`request/` decides what a path means and who is asking.** For example, which paths
  are public or change a library is in `request/route.rs`. Handlers do not check tokens.
- **Handlers report errors as `ApplicationError`**, and `response.rs` picks the status.
  Some older ones, such as `sessions/` and `syncplay.rs`, still return a status code.
- **Each service owns the state and rules of one concept.** None imports `handlers/`
  or `ui/`.
- **Only `indexer/` reads libraries ahead of time.** Other background work is small, such
  as health checks and finishing a listing that somebody asked for.
- **Clients are answered once the libraries are read** (`request::await_index`). So nothing
  behind it needs a way to deal with an index that is only half there.
- **Handlers read listings through the functions in `index/mod.rs`.**
- **After a database write, bump its counter in `persistence/epochs.rs`**, once the
  transaction has committed. Otherwise services keep serving what they have cached.
- **Handlers read settings through `SettingsView`** (`state.config`). Changes go through
  `ConfigurationService`.

"Session" means three things, which stay apart:

| Session | Where | Tracks |
|---|---|---|
| Authorization | `auth/` | The backend tokens of a login |
| Playback | `playback.rs` | Where media is playing |
| Client | `client_sessions/` | Which clients are connected |

## Media identities

Clients only see virtual IDs, and these are **the same for every user**:

- **Every item** of a backend has one.
- **A title with several copies** has one more for all of them. Copies are matched by
  provider IDs such as TMDB, never by title alone. Seasons and episodes can also
  match by their number in a matched series.
- **Genres, studios, people and years** are matched by name, always and without a
  setting, because Jellyfin does the same. Artists are not: they are matched by
  MusicBrainz ID (see `NamedKind` in `jellyswarrm-media`).

What differs per user is only which copies they may use. A title can have another ID in
another view, for example in a library that merges fewer servers. The seasons and episodes
of a show, and the tracks of an album, keep the ID they have in the library it was opened
from.

In code, `copies()` of the media storage finds the backend items behind any ID a client
sends. `item()` only knows the ID of a single copy. The tables named `movie_*` hold every
kind of media, not only movies.

## Tests

Small tests are at the end of the file they test, larger ones in a `tests.rs` or
`*_tests.rs` next to it. [`tests/http/`](tests/http/README.md) tests the HTTP
API against mock backends. The rest of `tests/` uses real servers and browsers.

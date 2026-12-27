# Development Guide

## Building from source

Clone the repository with its submodules:

```bash
git clone --recurse-submodules https://github.com/LLukas22/Jellyswarrm.git
```

In an existing clone, run `git submodule update --init` instead.

To build and start the Docker image from your checkout, run `docker compose up -d`
in the repository root.

For a native build with the embedded web client, install Rust (the version in
`rust-toolchain.toml`), Node.js 24, and [just](https://just.systems/). Then run:

```bash
just ui
cargo build --locked --release
```

`just ui` runs `npm ci`, builds the production web client, and replaces the
embedded assets in `crates/jellyswarrm-proxy/static/`, including UI version and
commit metadata. Run it again after updating the UI submodule or editing the UI.
Cargo only builds Rust; it never invokes npm or git.

The management UI shows the short commit hash of the build below the version. It
is read from the `.git` directory; when building without one, set
`JELLYSWARRM_BUILD_COMMIT` to the commit hash, or the line is left out.

For Rust-only development, `cargo check`, `cargo clippy`, and `cargo test` work
without Node.js or a UI build. A missing UI gets a development placeholder.
Release builds reject this placeholder: build the real UI with `just ui` first.
For deliberately UI-less release checks only, set
`JELLYSWARRM_ALLOW_PLACEHOLDER_UI=1` (not for deployment).

To run the dependency policy locally, install `cargo-deny` and run `just audit`.
Security advisories and unapproved licenses fail the check. Duplicate versions
and unmaintained transitive dependencies are reported as warnings.

## Test environment

A Docker Compose environment for testing Jellyswarrm against two independent
Jellyfin servers for each library type: Movies, TV Shows, and Music. All six
servers use read-only trees of compact, freely licensed test media while keeping
their configuration, users, item databases, and caches isolated. A Seerr instance
is included for developing the Jellyfin API compatibility needed by
[issue #95](https://github.com/LLukas22/Jellyswarrm/issues/95).

### Quick start

From the repository root:

```bash
just setup
```

This command verifies Docker, fetches the Git LFS media, starts all six servers
and Seerr, initializes the Jellyfin users and libraries, and waits for the
complete stack to be ready. Media and application state are reused on later
runs.

Debug builds of `jellyswarrm-proxy` load `data/jellyswarrm.dev.toml` and
automatically add or update these six servers in Jellyswarrm. Existing
non-development servers are left untouched. They also create the local
Jellyswarrm user `test` / `test` and map all six upstream servers to that user
with the same credentials. Media deduplication is enabled by default (toggle it
from the admin Settings tab), exposing Big Buck Bunny as one item with versions
from both movie servers.

Requirements:

- Docker with the Compose v2 plugin
- Git LFS
- [just](https://just.systems/)

The exact Jellyfin and Seerr releases are set through `JELLYFIN_VERSION` and
`SEERR_VERSION` in [`dev/.env`](.env). Update either value and run
`just pull && just up` to test another release.

## Servers

| Server | Direct URL |
| --- | --- |
| Movies 1 | <http://localhost:8096> |
| Shows 1 | <http://localhost:8097> |
| Music 1 | <http://localhost:8098> |
| Movies 2 | <http://localhost:8099> |
| Shows 2 | <http://localhost:8100> |
| Music 2 | <http://localhost:8101> |
| Seerr | <http://localhost:5055> |

Every server has the regular Jellyswarrm account `test` / `test`, with access
to all its libraries. The administrator account remains `admin` / `password`.

### Many-library pagination fixture (issue #202)

Both the local and isolated integration stacks default to **one media library per
server**. Set `JELLYFIN_LIBRARY_COUNT=25` to enable the pagination fixture:
the original media library plus 24 empty libraries named, for example,
`Movies 1 Pagination 01` through `Movies 1 Pagination 24`. There are **150 real
libraries** across the six servers. The extra names are server-specific so they
also remain distinct when automatic library merging is enabled. Empty libraries
appear in Jellyfin's user views without duplicating media or changing the existing
playback and deduplication fixtures.

For an already-running local stack, add the libraries without resetting any data:

```bash
JELLYFIN_LIBRARY_COUNT=25 just seed-libraries
```

Start your debug Jellyswarrm build and log in as `test` / `test`. Open the admin
**Libraries** tab and check that real libraries beyond the first 20 are available
for assignment to virtual libraries, including the `Pagination 24` entries.
The default setup exercises regular-user mappings and automatic merging. To
compare federated access, connect the test servers using `admin` / `password`.

Opening the admin Libraries tab discovers libraries through mapped user accounts
even if nobody has browsed the Jellyfin Web catalog yet. **Refresh libraries**
reruns discovery. Failed refreshes show warnings and retain cached libraries
rather than silently treating an incomplete inventory as complete.
Assigning libraries or editing virtual groups uses the cached inventory and does
not refetch the upstream servers.

`JELLYFIN_LIBRARY_COUNT` in `dev/.env` controls the total seeded libraries per
server (minimum 1, including the original media library). Initializers are
idempotent and preserve existing libraries and playlists. Lowering the count
does not delete previously seeded libraries; use a fresh integration stack for
a smaller fixture, or `just reset` only if you intend to discard local Jellyfin
state.

The music initializers also create **Music 1 Test Playlist** (four Goldberg
Variations tracks) and **Music 2 Test Playlist** (two Ghost Solos tracks), owned
by `test`. Log into Jellyswarrm as `test` / `test` and open **Music → Playlists**
to browse, play, reorder, or edit them. Each playlist contains tracks from one
server, matching Jellyfin's playlist ownership requirements.

To add these playlists to an already-running development stack without resetting
any data, rerun the music initializers:

```bash
docker compose --file dev/docker-compose.yml run --rm jellyfin-music-init
docker compose --file dev/docker-compose.yml run --rm jellyfin-music-2-init
```

Initialization waits for the music scan and skips playlists whose names already
exist, preserving manual edits. The isolated Docker integration stack seeds the
same playlists automatically.

Caddy is available at <http://localhost:8000> and exposes `/movies/`,
`/shows/`, `/music/`, `/movies-2/`, `/shows-2/`, and `/music-2/`.

## Seerr

Run `jellyswarrm-proxy` on the host, then open <http://localhost:5055> and select
Jellyfin in the setup wizard. Use these media-server settings:

| Setting | Value |
| --- | --- |
| Hostname or IP | `host.docker.internal` |
| Port | `3000` |
| Use SSL | Disabled |
| URL base | Empty |
| Username | `test` |
| Password | `test` |

`host.docker.internal` is mapped to Docker's host gateway by Compose. The proxy
already listens on `0.0.0.0:3000` by default, so no host networking is needed.
Seerr configuration and its SQLite database persist in the `seerr-config` named
volume.

Jellyswarrm reports the setup-only administrator capability that Seerr requires,
but continues to enforce the virtual user's normal upstream permissions. No
backend administrator account is needed, and other clients continue to see the
virtual account as non-administrative. Seerr stores a dedicated read-only
Jellyswarrm API key and discovers the merged Movies and Shows libraries through
their virtual IDs.

## Commands

Run `just` to list all commands. Common workflows are:

```bash
just up       # Start and wait for the complete stack
just down     # Remove containers but preserve media and server state
just status   # Show all containers, including one-shot initializers
just logs     # Follow logs from the complete stack
just media    # Fetch media fixtures from Git LFS
just check    # Validate Compose and the initializer
just seed-libraries # Rerun library initialization without resetting state
just reset    # Recreate Jellyfin state; preserve media and Seerr state
```

Use `just log jellyfin-movies-2` to follow one service.

## HTTP contract tests

These run the web-client API contracts against mock servers, without Docker, a
browser, or a UI build:

```bash
just http-test          # Both scenarios, focused regressions and route inventory checks
just http-test-normal   # Separate libraries on connected servers
just http-test-merged   # Merged libraries with deduplicated media
```

They follow movies, episodes and audio from library discovery through media
details, playback negotiation, and direct/HLS delivery in proxy and redirect
modes. See the [HTTP test guide](../crates/jellyswarrm-proxy/tests/http/README.md)
for coverage and fixture details.

## Integration tests

Run the Docker-backed end-to-end test with:

```bash
just integration-test
```

The Rust test uses Testcontainers' Docker Compose support with
`docker-compose.yml` and `docker-compose.integration.yml`. It creates a unique
Compose project with fresh Jellyfin configuration volumes and random host
ports, so it can run while the regular development stack is active. The test
starts the compiled Jellyswarrm server against those six instances and checks
failed and successful login, automatic user mappings, merged virtual
libraries, duplicate source labeling, playback info, and ranged media streaming
from both movie servers. The test is ignored by normal `cargo test` runs
because initializing all six media servers is intentionally heavyweight.

## Media layout

Fixtures are stored under `dev/media/` through Git LFS:

```text
dev/media/
|-- movies/
|   |-- server-1/
|   `-- server-2/
|-- tv-shows/
|   |-- server-1/
|   `-- server-2/
`-- music/
    |-- server-1/
    `-- server-2/
```

Each directory is mounted only into its matching Jellyfin server:

| Server | Fixtures |
| --- | --- |
| Movies 1 | Night of the Living Dead (exclusive), Big Buck Bunny (shared) |
| Movies 2 | Plan 9 from Outer Space and Sintel (exclusive), Big Buck Bunny (shared) |
| Shows 1 | The Cisco Kid (exclusive); One Step Beyond S01E02 (shared) and S02E21 (exclusive) |
| Shows 2 | One Step Beyond S01E02 (shared) and S03E34 (exclusive) |
| Music 1 | The Open Goldberg Variations |
| Music 2 | Ghost Solos |

The One Step Beyond layout provides one season and episode shared by both
Shows servers, plus a different server-specific season on each. Shared files
have identical LFS object IDs, so GitHub stores each shared binary once. This
gives merged-library tests both overlapping and exclusive upstream items.

Videos are two-minute excerpts of the real public-domain and Creative Commons
works, compacted to a maximum width of 640px. The freely licensed music tracks
remain complete. The whole fixture set is approximately 52 MiB. See
[`MEDIA-LICENSES.md`](MEDIA-LICENSES.md) for exact sources, licenses, and
required attribution.

Jellyfin state is stored in `dev/data/jellyfin-*`. Seerr state is stored in the
Compose-managed `seerr-config` volume. `just down` preserves both; `just reset`
removes only the Jellyfin state and runs initialization again. Tracked media and
Seerr state are preserved by both commands.

## Optional opt-in IMDb top-titles setup (no real media)

As an optional opt-in alternative to the default `just setup` real-media stack,
[`dev/imdb-seeder/`](imdb-seeder/README.md) seeds a configurable number of local
Jellyfin instances with the **top IMDb movies and series** (ranked by vote count
and rating) using zero-byte `.disc` placeholders and local XML NFOs:

```bash
just imdb-create
just imdb-proxy
```

By default it seeds the top 1,000 movies and top 1,000 series across 3 servers
with 20% overlap (`--fetch-remote-metadata` is available if you also want
Jellyfin to fetch real posters and plots from TMDb). Nothing is created unless
you explicitly run it.

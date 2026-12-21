# CLAUDE.md — working on this repository

This is **JellyProxy-NG**, a **public, AI-assisted fork** of [LLukas22/Jellyswarrm](https://github.com/LLukas22/Jellyswarrm)
(a proxy that presents several Jellyfin servers as one). It is made for one homelab and published as
`ghcr.io/kibit86/jellyproxy-ng`. Read the [README](README.md) first; this file is the operating manual for
anyone — human or agent — who changes the code or ships a release.

- Default branch: **`main`**. Remotes: `fork` = `kibit86/jellyproxy-ng` (push here; the repository was renamed from `kibit86/Jellyswarrm`, GitHub redirects the old URL), `origin` = upstream (read only).
- Rust toolchain is pinned in `rust-toolchain.toml`. The web client is the `ui` submodule (jellyfin-web) plus
  `patches/jellyfin-web/` (see "Fork features").

## Naming: product name vs internal names

The product is **JellyProxy-NG** (repository `kibit86/jellyproxy-ng`, image `ghcr.io/kibit86/jellyproxy-ng`; up to
1.1.0 it was published as `ghcr.io/kibit86/jellyswarrm`, which is no longer updated). Use that name in anything a
person reads: UI text, docs, log and error messages, the name shown to Jellyfin servers.

**Do not rename the internal names**, on purpose: the crates (`jellyswarrm-proxy`, `jellyswarrm-macros`), Rust
module paths, the binary, the `JELLYSWARRM_*` environment variables, `jellyswarrm.toml` / `jellyswarrm.db`, the
device ids (`jellyswarrm-panel-…`), the `JellyswarrmCanManage` field read by the patched web client, and HTML ids.
Existing installations depend on them (configuration, data directory, secrets) and every rename would conflict
with each merge from upstream. Never edit an existing migration file (not even a comment): sqlx checksums them and a changed one stops
every existing database from starting. If a rename of these is ever wanted, it is its own breaking release with a
migration, not a side effect of a text change.

## Golden rules

1. **Everything reaches `main` through a pull request.** Never push to `main` directly: a push to `main` is
   a publish (see below), and it skips the PR checks.
2. **Never create or push a tag by hand.** Tags `vX.Y.Z` are created by the release workflow, after the
   images exist. There is no workflow on tags, so a hand-made tag publishes nothing and only confuses things.
3. **The version lives in one place:** `version` under `[workspace.package]` in the root `Cargo.toml` (plus the
   three matching entries in `Cargo.lock`). Raising it in a merged PR *is* the release.
4. **Never put `[skip ci]` in a commit that is meant to be merged**: it would skip the publish run.
5. **Published versions are immutable.** If a release is bad, do not reuse its number: fix and release the next
   patch (`X.Y.Z+1`). You may delete the broken GitHub Release/tag afterwards.
6. Database migrations (`crates/jellyswarrm-proxy/migrations`) are **one-way in practice**: an image that has
   migrated a database cannot be rolled back to an older image without restoring the data. Treat a migration
   change as a decision for the maintainer, not a detail.
7. The GHCR package visibility (public) is **not** controlled by workflows or branches; it can only be changed
   in the GitHub UI. Do not assume you can make an image private/public from here.

## How code reaches production

| Event | What runs |
|---|---|
| Commit on a branch | Nothing. |
| Pull request to `main` | `ci.yml`: the checks below. **No image is built** (only a test image with the label `beta`, below). |
| Push (merge) to `main` | `release.yml`: **no tests** (they ran on the PR); builds and publishes the image as `edge` and `sha-<commit>`. |
| Push to `main` with a version in `Cargo.toml` that has **no tag yet** | The same, plus a **release**: the image is also published as `X.Y.Z`, `X.Y`, `X`, `latest`; then the tag `vX.Y.Z` and the GitHub Release are created on that commit (last step, so a tag only exists if all images do). |
| Label **`beta`** on a PR (and every later push while it stays) | `beta.yml`: a **test image** of the PR head, `linux/amd64` only, in the **private** package `ghcr.io/kibit86/jellyproxy-ng-beta` as `<version>-pr<N>.<short sha>`; its name is commented on the PR. No tests, no git tag, nothing in the public package. |

Two workflows with one job each way: `.github/workflows/ci.yml` (PR only: `checks`, `dependencies`, `integration`) and
`.github/workflows/release.yml` (push to `main` only: `version`, `build-and-push`, `create-manifest`), plus
`.github/workflows/beta.yml` (PRs labeled `beta` only: the test image above). Because the merge
does not re-run the tests, **`main` is protected**: only a PR with green, up-to-date checks `Checks (fmt, clippy, tests)`,
`Dependency advisories and licenses` and `Docker integration test` can be merged; never push to `main` to get around it
(a Dockerfile problem is found at merge time and publishes nothing). Safeguards in `release.yml` (job `version`): the version must be exactly `X.Y.Z`; a version **lower** than the
latest tag fails the run; if the tag already exists the run is a snapshot only (re-running is safe); one run per
branch at a time (`concurrency`), so two quick merges cannot race for the same tag. A failing CI publishes
nothing and creates no tag.

`edge` and `sha-…` are snapshots of `main` and are **not** meant to be deployed. Deployment follows only the
SemVer tags (`X.Y.Z`): the repository that deploys the image tracks them with Renovate.

### Shipping a change

1. Branch from `main` (`feat/…`, `fix/…`), commit, open a PR to `main`. Wait for CI to be green.
2. Merge. That publishes `edge` only, unless the PR also changed the version.
3. To release, raise the version in a PR (together with the change or on its own): edit `Cargo.toml` and the
   three entries of our crates in `Cargo.lock` (`jellyfin-api`, `jellyswarrm-macros`, `jellyswarrm-proxy`);
   check with `cargo metadata --locked`. Merge it. The run on `main` does the rest.
4. After the run: check the Actions run is green, the GitHub Release `vX.Y.Z` exists, and the tags
   `X.Y.Z`, `X.Y`, `X`, `latest` are pullable (anonymously, the package is public, and for both architectures:
   `docker manifest inspect ghcr.io/kibit86/jellyproxy-ng:X.Y.Z`).

Version numbers: patch for fixes, minor for features, major for breaking changes (including a database change
that cannot be undone). The fork follows its own numbering, independent of upstream's.

### If something goes wrong

- **Release run red before the images are pushed:** nothing was published, no tag exists. Fix on a branch and
  merge again (same version is fine).
- **Images pushed but the tag/Release step failed:** re-run the failed `create-manifest` job from the Actions
  page (it is idempotent); do not tag by hand.
- **A bad release is out:** raise the patch version with the fix. Do not move or delete published tags that
  something deploys from.
- **The run fails in `version` with "lower than the latest tag":** the version in `Cargo.toml` is wrong
  (or was not raised); correct it.

## What CI checks (`ci.yml`)

Runs on every PR (`ci.yml`), not on the push to `main`. All of it must be green to merge (a job that is
**skipped** counts as passed).

The first job, `changes` (`scripts/ci-scope.py`, tested by `scripts/test-ci-scope.py`), decides what a push needs.
`checks` and `integration` are skipped when the changed files are only web client patches, docs (`*.md`, `docs/`) or the
workspace version in `Cargo.toml`/`Cargo.lock`; `web` runs only when patches, the `ui` submodule or the `Dockerfile`
change. On a new push to a PR it compares with the previous head **only if that commit had every check green**
(otherwise, and after a force push or on a manual run, with the whole PR). Anything else (Rust, dependencies,
workflows, `justfile`, scripts) runs everything. Local test runs do not count: CI cannot verify them.

| Job | Commands |
|---|---|
| `checks` | `python3 scripts/test-ui-build.py`; `bash scripts/check-ui-patches.sh` (the web client patches apply); `cargo check --locked --workspace --all-targets --all-features`; `cargo test --locked --workspace`; UI build (`just ui`); `node scripts/scan-client-routes.cjs --check`; **`cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`**; **`cargo fmt --all -- --check`** |
| `changes` | `python3 scripts/test-ci-scope.py`; `python3 scripts/ci-scope.py` (sets which jobs below run) |
| `dependencies` | `cargo-deny` advisories and licenses (always: new advisories appear without any change) |
| `web` | `bash scripts/check-ui-patches.sh`; `npm ci`, the patches applied, `npm run build:production` in `ui/` |
| `integration` | `just integration-test` (real Jellyfin servers in Docker Compose) and the containerized browser test |

Run before every push at least: `cargo fmt --all`, the clippy command above, and
`cargo test --locked -p jellyswarrm-proxy --lib` (the in-process HTTP contracts, no Docker needed).
Warnings are errors in CI (`-D warnings`): an unused import fails the build.

### Running things locally

- Unit and HTTP contract tests need nothing but Rust: `cargo test --locked -p jellyswarrm-proxy --lib`
  (or `just http-test`). The embedded web client is replaced by a placeholder when `ui/` is not built.
- If Rust is not installed, use a container, e.g. `docker run --rm -v "$PWD":/src -w /src rust:1.99.1-alpine …`
  with `apk add musl-dev` (and `rustup component add clippy rustfmt`). Mount a volume on `/src/target`
  to keep the build cache. Files written by a root container are owned by root: `chown` them back.
- **Races hide on a fast machine.** Work that runs in the background (a spawned task, a cache refresh) makes a test
  that counts requests depend on timing: it passes locally and fails on CI, which is slower. Keep such work **off by
  default in the test harness** (see `AdminRights::background_refresh`) and turn it on only in the test of the
  feature itself. To see a race before CI does, run the suite on one core:
  `docker run --cpus=1 …  cargo test --locked -p jellyswarrm-proxy --lib` (about 6 minutes).
- `just integration-test` needs Docker, Git LFS media (`just media`) and a built UI (`just ui`, Node). It takes
  about 5 minutes per test; when you cannot run it locally, **let the PR run it and say so**.
- `dev/e2e-fresh-install/` is a Docker + Playwright end-to-end check of the whole fresh-install flow
  (two Jellyfin servers, the proxy, Chrome); see its README. It is not part of CI.

## Tests are part of the change

A change is not done until its tests are. **Write or update the tests in the same PR, as you write the code**
(for a bug: first a test that fails, then the fix). CI is the final check, not the place where you find out
which tests you forgot: a PR that is fixed one red job at a time was not reviewed.

### The test layers

| Layer | Where | Runs | Needs |
|---|---|---|---|
| Unit and HTTP contract tests (mock backends, in-memory DB) | next to the code and `crates/jellyswarrm-proxy/src/http_tests/` | locally and in CI (`cargo test`) | Rust only |
| Real-server integration test (two Jellyfin stacks, proxy as a process) | `crates/jellyswarrm-proxy/tests/server_integration.rs` | CI (`just integration-test`) | Docker, LFS media, built UI |
| Browser tests (Chrome drives the proxy UI and the Jellyfin web client) | `crates/jellyswarrm-proxy/tests/browser/` | CI (`just browser-integration-test-docker`) | the above plus Chrome in containers |
| Fresh-install end-to-end (whole account model, signed-in panels) | `dev/e2e-fresh-install/` | by hand, not in CI | Docker + Playwright |

The last three are slow and are the ones that break unnoticed, because they live outside `src/`.

### Before every push: review the tests against what you changed

1. List what changed: `git diff --stat origin/main...` and look at **templates, config defaults, routes,
   auth/account behaviour, migrations**.
2. For each kind of change, look at the tests that touch it:

| You changed | Review (grep for it) |
|---|---|
| A UI template: ids, classes, `hx-*`, form fields, the default page of a role | `tests/browser/*.rs` selectors (`grep -n 'locator\|wait_for_function\|hx-' tests/browser`), `dev/e2e-fresh-install/browser_e2e.py` |
| A config default or a config key (`auto_create_users_on_login`, admin `username`/`password`, ports, discovery) | `write_proxy_config` in `tests/server_integration.rs`, `data/jellyswarrm.dev.toml`, `dev/README.md`, `docs/config.md` (only single-word keys can be set from the environment: say so, and keep the table's Environment column true) |
| Who can log in, admin bootstrap, mapped accounts, admin rights | `tests/server_integration.rs` (logins, `IsAdministrator`), `tests/browser/login.rs` and `server_mapping.rs`, `http_tests/access.rs`, `admin_rights.rs` |
| A route, a header, the pass-through | `http_tests/` (the matching file), `node scripts/scan-client-routes.cjs --check` |
| A migration | tests that open a database; remember rule 6 above |
| A name used by fixtures | The backends in the test stack have the users `test` and `admin`. The proxy's own administrator must **not** be named like a fixture user: the two collided once and the login failed with 401. |

3. Update the tests that the change makes wrong, and **add** the ones for new behaviour (a new button, a new
   role rule, a new setting). A removed UI element means removing the steps that clicked it.
4. Run what you can locally: `cargo fmt --all`, the clippy command above, `cargo test --locked -p jellyswarrm-proxy --lib`.
   Compile the external tests too (clippy with `--all-targets --all-features` does).
5. In the PR description say which layers you ran and which you left to CI (integration, browser). Never imply a
   layer passed that you did not run.
6. If CI still finds a failure, do not just fix that one line: ask which **class** of test you skipped in step 2,
   and review the whole class before pushing again.

The proxy-admin landing page ("My servers") and the **Administer / Set up / Open** buttons are covered by rendering
tests in `ui/user/servers.rs` (who sees which button), by `tests/browser/server_mapping.rs`
(`administrator_sees_their_servers_and_opens_the_signed_in_panels`, and the simple-user checks in the mapping test)
and by the by-hand end-to-end in `dev/e2e-fresh-install/`. The "Set up" button needs a server whose first-run wizard is
open, which the Docker fixtures never have: only the rendering test covers it.

## Where things are

- `crates/jellyswarrm-proxy/ARCHITECTURE.md` (module map and where a feature's code goes) and `DATA_FLOW.md`
  (how a request moves) — read these before changing structure.
- `crates/jellyswarrm-proxy/src/http_tests/README.md`: contract tests (mock backends with Wiremock, in-memory
  SQLite, no Docker). New behaviour needs a test here or next to the code.
- `docs/`: `administration.md` (how the fork's account model works for a user), `releasing.md` (this flow, short),
  `config.md`, `ui.md`, `health-monitoring.md`. Update docs in the same PR as the behaviour.

## Fork features (what differs from upstream v1.0.0)

Know these before touching the areas; each has tests under `src/http_tests/` or next to the code.

- **One proxy admin account, a mapped account per server.** `users.role` (`user`|`admin`, migration
  `20261115000000_add_user_role`); the admin is created at first start by `ensure_admin_user`
  (`auth/service/users.rs`, called from `startup/bootstrap.rs`) from `JELLYSWARRM_USERNAME` / `_PASSWORD`; after that
  the database owns the password. Management-UI login authenticates database users only (`ui/auth`). The admin
  cannot be deleted. `auto_create_users_on_login` is `false` by default; federation is hidden/off (code kept).
- **Device tokens, as in Jellyfin** (`client_devices`, migration `20261124000000`; `auth/service/client_devices.rs`,
  `application/session_recovery.rs`): a login creates/replaces the row of (user, device id) and returns **its own token**
  (the per-user `virtual_key` is no longer a credential); requests resolve user and device **from the token**
  (`get_caller_by_token`, `get_device_sessions`), never by comparing headers. Backend sessions belong to the device row
  and are logged in with a proxy-owned device id (`backend_device_id`). A 401 from a backend for a stored token is repaired
  once by `MediaServices::with_recovery` (single flight per session). Jellyfin facts this relies on (verified on 12.4.0):
  a new login of the same (user, DeviceId) revokes the old token; the token alone identifies the caller (any `DeviceId`
  header works); a `userId` of another user is 403; `POST /Sessions/Logout` revokes. Tests: `http_tests/session_recovery.rs`
  models a Jellyfin-like backend. In unit tests, tokens are deterministic: `auth::service::test_token(user_id, device_id)`.
- **Media is always proxied** (2.1.0): there is no per-server "redirect" streaming mode any more (enum, UI select, route,
  `media_streaming_mode` config key and `delivery::redirect` removed; the key in an old config file is ignored). The column
  `servers.media_streaming_mode` is **kept** (NOT NULL, default `'Redirect'`, CHECK) so no migration is needed and rollback to
  2.0.0 stays possible: new servers are inserted with `'Proxy'` and the code never reads it. Do not reintroduce a way for a
  client to be sent to a backend URL: the proxy exists so that clients never reach the servers.
- **Server panels / pass-through** (`ui/backend_passthrough.rs`, `ui/backend_identity.rs`): `/ui/backend/{id}/…`
  proxies a server's own web client, signed in with the mapped account (`PanelIdentities`), or in "manual" mode for
  a server with no mapped account (first-run setup wizard). The start page gets a script injected that isolates
  `localStorage` per backend and seeds `jellyfin_credentials`. Cookies never cross; hop-by-hop headers go through
  the shared helpers (`prepare_request_headers`, `remove_hop_by_hop_headers`).
- **Per-item admin rights** (`application/admin_rights.rs`, `patches/jellyfin-web/0001-per-item-management.patch`):
  admin status is tracked per backend token (cached 6 hours; when unknown, a lookup runs in the background and the
  response is never delayed); web clients are told `IsAdministrator=false`, item-management calls are routed to the
  servers where the mapped account is an admin; global admin endpoints on the merged API are 403. Native apps read
  `CanDelete`: `translation/response_processor.rs` forces it to `false` (inherited from upstream) except for playlists
  and, since 1.3.0, for items of a server where the viewer administers, where the backend's own value is kept.
  Jellyfin 12 reads only the `Authorization` header (not `X-Emby-Authorization`).
- **"TV cinema" theme and display defaults** (2.2.0, `patches/jellyfin-web/0002-tv-cinema-theme-and-defaults.patch`):
  a new theme `tvcinema` in the bundled web client (`src/themes/tvcinema/`), registered in `src/themes/index.ts`,
  `styles.d.ts` and `config.json`; it was the **default** theme up to 2.2.0 (since 2.3.0 the default is "Abyss", below). It is
  "Dark" everywhere except the TV layout (`.layout-tv`), which gets full-screen backdrops, a large play button, rounded
  cards and a thin focus ring; the player, menus (action sheets), search, lists and settings follow the same rules
  (amber accent, white focus with dark text: the `--jf-palette-*` variables are overridden on `html.layout-tv`). The same patch turns **backdrops, theme songs and theme videos on by default**
  (`userSettings.js`; these settings are per device, so a value the user already saved is kept). Theme songs still play
  only for items that have theme media on their server. `just ui` (and so `checks` and the integration test) builds the
  UI **without** the patches; the `Dockerfile` and the CI job `web` apply them. `just ui-patches` checks that they apply
  in order; to see a patch at work, build the UI with it applied (Node 24) and serve `ui/dist`, or build the image.
- **"Aurora" theme, the default** (2.3.0 as "Abyss", renamed in 2.7.0; `patches/jellyfin-web/0003-abyss-theme.patch`).
  Only the **display name** changed (`config.json`): the theme id, the folder and the selectors stay `abyss`, so users
  who picked it keep it. Its own background (2.7.0, `theme.scss` `$aurora-background`): dark grey with soft amber /
  yellow / orange streaks, gradients only (no image, no filter), where there is no item backdrop and on the home when the
  banner's background is off — **never during playback**: Jellyfin then makes `.backgroundContainer` transparent
  (`.backgroundContainer-transparent`, `html.transparentDocument`) to show the video underneath, and 2.7.0's rule (same
  specificity, `!important`, loaded later) covered the video; 2.7.1 excludes those states, in `homeSpotlight.scss` too.
  **TV sizes** (2.7.1): on TV browsers Jellyfin loads `styles/fonts.sized.scss` (root font 20 px from 720 px high, 27 px
  from 1000 px), which made everything too large on a 55-65" TV; Aurora sets `html.layout-tv` to 16 / 21 px. Chrome
  with the TV layout does not load `fonts.sized.scss` (`browser.tv` is false): to see what the TV sees, add
  `html { font-size: 27px }` (min-height 1000px) before testing. `src/themes/abyss/` holds
  `abyss.css` from [AumGupta/abyss-jellyfin](https://github.com/AumGupta/abyss-jellyfin) (MIT, `LICENSE.abyss`; the commit
  is in its header) **unchanged except** `html[data-theme="dark"]` → `html[data-theme="abyss"]`, and `theme.scss`, which
  loads it on top of `_base` and adds the fork's rules: on phones the modern app's tabbed pages get no top padding (Abyss
  leaves room for a tab row that Jellyfin 12.4 does not show there); in the TV layout the focus is **Apple TV-like** (2.6.0,
  the maintainer's choice; no rings): buttons and tabs are glass at rest and turn white with dark text, slightly larger,
  when focused (so the play button and the active tab, white in abyss.css, are glass on TVs until focused); the focused
  card grows and lifts with a soft shadow instead of abyss.css's outline; TV menus (action sheets: "more", audio,
  subtitles) are a rounded glass panel in the middle over a darkened page instead of a full-screen list (2.8.0, as
  "TV cinema" did); in library **grids** the focused card grows 3.5% instead of abyss.css's 10%, which covered the rows
  above and below (2.8.0); in Italian the play button reads "Riproduci"/"Riprendi"
  (Abyss writes "Play"/"Resume"). Fonts come from Google Fonts and jsDelivr on purpose (the maintainer's choice), frosted
  glass is kept on TVs too. The default is set in `config.json` ("TV cinema" stays selectable). To update Abyss, replace
  `abyss.css` with the new upstream file, redo the one substitution and look at it in the four layouts (TV, phone,
  landscape phone, desktop) before regenerating the patch.
- **Quality badges** (2.4.0, `patches/jellyfin-web/0004-quality-badges.patch`): `src/scripts/qualityBadges.ts` (imported by
  `src/index.jsx`) watches the page (MutationObserver) for `.card[data-id][data-type]` of playable videos (Movie, Episode,
  Video, MusicVideo), asks `GET /Items?Ids=…&Fields=MediaStreams` once per batch of 50 (legacy `apiClient.getItems`), keeps
  the result in memory and adds the badges to the card's `.cardScalable`; on `#/details` it adds a larger row above
  `.trackSelections`. It does not change any card builder or query, so it works for legacy and React cards. Which badges:
  `qualityBadgeRules.ts` (pure, unit-tested by `qualityBadgeRules.test.ts` with vitest: `npx vitest --watch=false
  --config vite.config.ts src/scripts/qualityBadgeRules.test.ts` in `ui/`); style: `qualityBadges.scss`, **text pills
  like Spotlight's meta pills** (grey glass, thin border, semibold; one row; sizes per layout, TV about 13 px against
  Spotlight's 17 px; margins, no flex gap). Since 2.4.1: no icons (2.4.0 had Material icons, unreadable on the TV) and **never Dolby/DTS logos**
  (trademarks, the maintainer's choice); on narrow phone posters only resolution + HDR.
- **Spotlight banner of the home tab and Aurora's settings** (2.5.0–2.7.0, `patches/jellyfin-web/0005-home-spotlight.patch`):
  `src/scripts/homeSpotlight.ts` + `.scss` (imported by `src/index.jsx`), `src/scripts/auroraSettings.ts`, the two
  Settings > Display pages and the strings (`AuroraSpotlight*` in `en-us.json` / `it.json`).
  - **Only with Aurora** (`<html data-theme="abyss">`) and as set per device in **Settings > Display** (2.7.0; shown only
    while Aurora is selected, in both the legacy page `components/displaySettings/` used on TVs and the modern React page
    `apps/modern/features/preferences/`): banner on/off, style **contained** (default: a rounded box with the cards'
    rounding, Jellyfin's `padded-left/right` plus the cards' inner margin so it lines up with the posters) or **free**
    (full width under the transparent header), and **background follows the banner** (default on). Keys
    `auroraSpotlight`, `auroraSpotlightStyle`, `auroraSpotlightBackground` (userSettings, local). Theme or setting
    changes apply at once (MutationObserver on `data-theme`, `Events.on(currentSettings, 'change')`).
  - **Built into the page, no iframe**: a `<section class="homeSpotlight">` at the top of `#indexPage #homeTab`, the
    Abyss Spotlight look (backdrop, logo or title, meta pills, progress, overview, Play / Info, dots), Continue Watching
    first, then the latest movies and series (with a backdrop, at most 8). Slides (image + text) **move right to left**
    (2.7.0, transform transitions); Play / Info are plain `<button>`s outside the slides, so **Jellyfin's own TV navigation**
    reaches them, they keep the focus across slides and act on the slide on screen; entering the banner lands on Play;
    Left on Play / Right on Info change slide. Play: `playbackManager.play` (resumes); Info: `appRouter.showItem` (the
    series for an episode). The carousel turns every 9 s while on screen and waits 12 s after the last remote key on
    the banner (Jellyfin focuses Play when the home opens on a TV).
  - **Home background**: while the banner shows, Jellyfin's full-size blurred backdrops (`.backdropContainer`) are hidden
    (too heavy on TVs); with "follows the banner" (`html.homeSpotlight-followBackground`) the slide's backdrop is **blurred by the
    server** (`maxWidth: 480, quality: 80, blur: 40`, Jellyfin's image `blur` option, cached by the server) and only
    stretched by the TV, darkened, cross-faded; without it, Aurora's own background. Stretching tiny images left squares
    on the TV (64 px JPEG in 2.6.0, 96 px PNG in 2.7.0). The banner text sits between the top of the box and the buttons
    (flex, bottom-aligned, logo `max-height` in vh) so it cannot overflow the box (2.7.0 cut the logo with the TV fonts).
  - Older TV browsers: no `inset`, `clamp()`, `min()` or flex `gap` in CSS, no `append` / `replaceWith` /
    `replaceChildren` in TS. TV focus: glass at rest, white when focused, like the theme.
  - History: 2.4.0/2.4.1 loaded the Abyss Spotlight add-on (MIT) in an iframe; the LG webOS remote could not move
    through it, so 2.5.0 replaced it. Checked against a dev Jellyfin (`docker compose --file dev/docker-compose.yml up -d
    jellyfin-movies` + `run --rm jellyfin-movies-init`, user `test`/`test`) with the patched client served locally;
    open Settings > Display from the settings menu (the modern page needs `?userId=`).
- **Aurora's settings with no saved theme** (2.9.0, `patches/jellyfin-web/0010-aurora-settings-default.patch`): Aurora is
  the default, so most devices never save a theme. The legacy Settings > Display page (TVs) decided the Aurora block's
  visibility before `fillThemes` (asynchronous) had selected the default, so the block stayed hidden until Aurora was
  picked again; it now decides after the list is filled. The modern page fell back to "Dark" when the default theme was
  not loaded yet (hidden block, and a Save switched the theme); it now reads the configured default
  (`webSettings.getThemes`). Checked with no saved theme in the TV and desktop layouts.
- **Home by server, as Plex does** (2.8.0, `patches/jellyfin-web/0007-server-groups.patch`, any theme): with the proxy's
  `merge_libraries = false` each library is named "<name> [<server>]". `components/homesections/sections/serverGroupRules.ts`
  (pure, unit-tested by `serverGroups.test.ts`) reads that suffix; `serverGroups.ts` + `.scss` render:
  - **Main home**: "My servers" (`HeaderMyServers`) replaces "My media": a small tile per server (name, its libraries,
    the first library's image blurred by the server); the "Latest" rows stay, under a header per server, names without the
    suffix. Continue Watching / Next Up stay merged.
  - **A server's home** (`#/home?server=<name>`, opened from a tile; Back returns): the server's name as title, then
    "My media", Continue Watching, Next Up and Latest of that server only (`SectionOptions.parentIds`: resume and next up
    ask each library and merge), and a Spotlight banner of that server (`homeSpotlight.ts`, `data-server` on the banner).
    Live TV sections are hidden there. The TV layout opens it as a new page; the desktop app reuses the home page, so
    `serverGroups.ts` re-renders a home whose `data-server` does not match (after the tile click, `hashchange`, `popstate`).
    On a reused page no new view is shown, so `appRouter.show()` never settles and **every later navigation waits behind
    it** (rc2 froze the phone app after Back): the tile click settles it with `appRouter.onViewShow()`. A server's home is
    **not a start page** (2.8.1, `appRouter.canGoBack`): `/home` is in `START_PAGE_PATHS`, so 2.8.0 asked to exit the app
    on Back there instead of returning to the main home.
  - With fewer than two servers (or merged libraries) the home is unchanged.
  - **App bar and drawers by server** (2.10.0, `patches/jellyfin-web/0011-server-nav.patch`): the same rule
    (`serverNavGroups`, unit-tested; empty when there is nothing to separate, so the menus stay Jellyfin's). The modern
    desktop bar shows one button per server instead of one per library (`AppToolbar/userViews/ServerNav.tsx`): a menu with
    the server's home and its libraries, names without the suffix; the button is highlighted on its server's home and
    libraries. The drawers (modern `MainDrawerContent.tsx`, legacy `scripts/libraryMenu.js`, used on TVs and phones) list
    the libraries under a header per server, each with a "Home" link to the server's home. Every entry opens the server
    home through `serverGroups.openServerHome` (settles the router, see above); the legacy link is a plain `<a>` with
    `emby-button` classes, because `emby-linkbutton` navigates on its own and Back then needed two presses.
- **Smoother TVs** (2.9.0, `patches/jellyfin-web/0008-tv-performance.patch`, any theme):
  - **Rows move as one GPU layer on LG TVs.** `lib/scroller/index.js` forced the browser's own smooth scroll on webOS
    (`browser.web0s`, for the Magic Remote wheel): it repaints the whole row on every frame and stuttered. In the TV layout
    the animated (transform) scroll is used, as on the other TVs; the wheel is bounded at both ends there (the TV layout
    bounds `slideTo` only at the start, for the centered focus, so the wheel "ran off the screen"). The page scrolls
    smoothly between rows on webOS too (`appSettings.enableSmoothScroll` default; Settings can turn it off).
    Chrome on a Mac shows 60 fps either way, also with the CPU slowed 6x: the gain can only be measured on the TV.
  - **Images ahead of the remote** (`scripts/tvPrefetch.ts`, rules in `tvPrefetchRules.ts`, unit-tested): when the
    focus rests on a card (250 ms), the next 8 / previous 3 posters of a row, or the rest of the grid row and the next
    two rows, are fetched, at most 4 at a time, and shown through Jellyfin's own loader; after 600 ms on a card its
    backdrop is fetched at the exact address of `components/backdrop/backdrop.js` (same options, same order), so the
    title page opens with it (checked: the page then asks nothing from the network). In rows on TVs the images are no
    longer emptied when they leave the screen (`imageLoader.keepLoaded`); grids still release theirs.
  - **Lighter**: TV posters at quality 85 instead of 96 (`cardbuilder/utils/url.ts`, about half the bytes); no glass
    (`backdrop-filter`) inside cards on TVs (`tvPerformance.scss`: badges, indicators, progress bars); the Spotlight
    banner's images carry their tag (cached a year) and the next slide's images are fetched in advance.
- **Lists follow the library without the servers' notifications** (2.9.0, `patches/jellyfin-web/0009-library-refresh.patch`):
  Jellyfin's lists refresh on the server's WebSocket `LibraryChanged`; **the proxy does not forward the servers' library
  events** (its WebSocket is its own, for SyncPlay and remote control) and the client keeps lists in a query cache saved
  on the device, so after a delete the home still showed the item (an empty page when opened) until the app restarted.
  `scripts/libraryRefresh.ts`: after a delete (`deleteHelper.deleteItem`) the cached queries are dropped, every
  `.itemsContainer` refreshes (hidden pages when shown again) and the Spotlight banner is rebuilt
  (`jellyproxy:librarychanged`); a home shown again after 2 minutes reloads its lists (`homesections.resume`), for
  changes made elsewhere. After deleting a movie the client goes **back** instead of to its `ParentId`, which is the
  folder on disk ("movies"), not the library (title page legacy + modern, `deleteHelper`); episodes still go to the
  season / series. Checked with a faked server (DELETE answered 204, the item dropped from later lists): back to the
  home, rows refetched, item gone. Since 2.9.0 the proxy also forwards the servers' `LibraryChanged` (below), so
  changes made elsewhere reach open clients too; the 2-minute reload stays as a fallback.
- **Backend library notifications forwarded** (2.9.0, `application/library_events.rs`, tests in
  `application/library_events/tests.rs`): while a user has a client WebSocket open (`/socket`, `watch` returns a guard),
  the proxy keeps one WebSocket to each backend the user has a session on and sends the user's connected client
  sessions the backend's `LibraryChanged` with virtual ids: items and folders through their media mappings (added /
  updated items get one; a removed item never mapped was never shown and is dropped), a backend library also as the
  virtual libraries containing it (`VirtualLibraryService::virtual_libraries_containing`: configured groups, automatic
  merged libraries); a change with no item ids is not sent. `UserDataChanged` (played, position, favorite changed on
  another device) is forwarded the same way: `UserId` becomes the proxy user's, each `ItemId` its virtual id (lookup
  only; unmapped items dropped). Checked against real Jellyfin: a movie marked played from another device reaches the
  proxy client in under a second. Backend sockets close 60 s after the user's last client
  socket. **Authentication is untouched**: no login, nothing stored; the socket uses an existing session's token with
  the device that token was issued to (`backend_device_id(server, original_username, session device)`, as at login and
  in session recovery) in the `Authorization` header (no token in the URL). Checked against real Jellyfin 12.4: the
  backend's devices and sessions of the user are identical before and with the relay open, the proxy's requests keep
  working; with the session row's own device id (the client's) Jellyfin listed the socket as an extra session.
  A refused token only ends that attempt (retry 2 s → 60 s with whatever token the session then holds); repairing
  sessions stays with the request path. Enabled only by startup (`SessionOperations::with_library_events`): the HTTP
  test fixture has no relay, so tests that count backend requests are unaffected. Jellyfin batches library changes
  and sends them about 30 s later.
- **Dashboard theme kept on the device** (2.7.1, `patches/jellyfin-web/0006-dashboard-theme.patch`): Jellyfin saves the
  dashboard theme (`dashboardTheme`) in the server's display preferences, which the proxy shares with the **servers'
  own web clients (the server panels)**. Through the proxy users are not administrators, so the dashboard theme field is
  hidden but every Save wrote the default theme there (`tvcinema` since 2.2.0, `abyss` since 2.3.0); the panels then
  asked for a theme they do not have and showed their dashboard and plugin pages **without any style** (white buttons,
  transparent dialogs). Now `userSettings.dashboardTheme()` is stored locally (like `appTheme`), `setUserInfo` removes a
  fork theme id (`abyss`, `tvcinema`) found in the server's `CustomPrefs.dashboardTheme`, and the dashboard defaults to
  "Dark" (`useUserTheme`, both settings pages). Rule: **never save a fork-only value in the server's display
  preferences** (the stock clients read them).
- **LAN discovery** (`discovery.rs`): answers Jellyfin's UDP 7359 broadcast; configurable (`autodiscovery`) and
  never fatal if the port is busy.

### Merging upstream

`git fetch origin`, merge `origin/main` into a branch (not into `main`), resolve in favour of keeping the fork
features above, run the full set of checks, open a PR. Upstream refactors of header handling and the auth flow
are the usual conflict areas.

## Conventions

- Keep PRs focused; describe what was and was **not** tested (for example "integration test left to CI"), see
  "Tests are part of the change".
- Commits end with the usual attribution trailers when an AI assistant wrote them.
- Do not commit secrets, local data (`/data`, `dev/data`) or build output (`target`, `ui/dist`).

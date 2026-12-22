# Jellyswarrm crate split and cleanup plan

**Status: implemented.** All nine assignments are done. The target layout and
the change map below describe the current code. The assignments and the
`87be82b` figures record how it got there. Results against `87be82b`:

- Request latency, streaming throughput, listing memory and backend request
  counts are unchanged.
- Production code, without comments and blank lines, fell from 45,733 to
  43,520 lines over all crates (5%). The proxy crate itself fell from 44,627
  to 37,640 (16%); the rest of that moved into the two libraries.
- An edit to the proxy compiles as fast as before (about 2.3 s for a check,
  5–6 s for the test binary). The catalog crate tests on its own in under 3 s.

The assignments removed repeated work inside each request but left several
parallel mechanisms in place. A follow-up pass replaced each set with one:

| Before | Now |
|---|---|
| Three listing pipelines (bounded, complete, streamed) | `application/catalog/merge.rs` |
| Separate request, response and analysis walks over JSON, with one ID lookup per field | `translation/json_processor.rs` and one batch lookup in `media/storage/mappings.rs` |
| Hand-written query parsing and rewriting in about 20 places | Helpers in `protocol/url.rs` and `CatalogQuery` |
| Temporary backend logins opened in seven workflows, some never closed | `auth/temporary_login.rs` |
| Separate admin and user code to link a backend account | `application/server_mappings.rs` |
| Status and HTML error handling in every UI handler | `ui/error.rs` |
| Episode and best-version preferences each checking the remembered server | `remembered_target` in `application/playback/target.rs` |
| Two union-find implementations, three route-preference searches | `media/disjoint.rs`, `best_route` in `media/grouping.rs` |

`persistence/legacy_server_identity.rs` still repeats itself. It migrates old
installations, so it stays as it was tested.

**Analyze the request first. Decide whether it is allowed. Only then run
the operation.** Treat how we answer the client as a separate decision
from where we get the data.

## The life of a client request

| Stage | Owner | Decision | Hand off |
|---|---|---|---|
| 1a. Incoming · analysis | HTTP route and extractor | What is the client asking for? | Matched operation, request facts and original input |
| 1b. Incoming · access | HTTP policy and `application/request` | Can this caller perform this operation on these resources? | Public or authorized input, or a terminal failure |
| 2. Internal work | One application workflow | Which local service, index or authorized server can answer? | Typed result, selected media delivery instructions or error |
| 3. Outgoing · delivery | `upstream` and HTTP adapters | What status, headers and body should this client receive? | One HTTP response |

For **every new route**, start in `http/client_routes`. Identify its method,
aliases and inputs, its access rule, its workflow and allowed fallback, and
its possible responses. Cover those decisions in `tests/http/`. An alias
should reuse all four decisions. Keep them visible at the handler through
its extractor, workflow call and return type. Avoid a second route registry.

### Incoming request

1. **Analyze once.** Match the operation and extract the path and query
   values, credential and device information, and relevant headers such as
   `Range` and validators. Preserve the original method, prefixed URI,
   repeated query parameters, headers and body for forwarding. Treat all
   client-supplied IDs as claims. Do no identity, ownership or index lookups
   during parsing.
2. **Apply the operation's access rule.** Distinguish anonymous access,
   login, primary-user requirements and operations that accept API keys.
   Reject invalid credentials or forbidden methods as soon as the rule
   permits. Defer body work past those cheap checks. When an operation needs
   JSON, parse it once and include its resource IDs in access validation.
   A supplied user ID never establishes the caller's identity.
3. **Hand off only accepted input.** For scoped operations, establish the
   viewer and validate selections against all mapped servers, including
   offline ones. Track usable sessions separately. Reuse `OperationRequest`
   and `RequestContext` for these facts. Public operations take only the
   input they need. A rejection goes straight to error rendering and can
   never trigger a protected read, a fallback or a retry.

### Internal work

Dispatch once. A workflow may discover an owner only after resolving a
virtual ID or playback binding. Authorize each newly resolved target before
use and pass `AuthorizedTarget` to the request builder. For batches, enforce
scope per ID. Translate once in each direction per authorized target.
The renderer never chooses a backend or widens access.

For a catalog read, `read.rs` selects the authorized source scope. Snapshots
establish freshness for that viewer, source set and revision. The index
checks fields, filters, ordering and relationship coverage. **An empty
covered page is a hit.** Render only the selected page, restore caller tokens
and update client sessions in the proxy. A coverage miss takes the operation's
fallback with the original request. Keep errors distinct. An exact query
snapshot can answer its own request without covering the wider inventory.

| Operation | Local behavior | Fallback or direct path |
|---|---|---|
| Listings, seasons, episodes, filters | Compatible inventory or eligible query snapshot | Fetch from the owner or authorized library members. Combine before paging. |
| `GET /Items/Counts` | Count only covered inventory | Preserve the existing detail fallback. In the outage test, return Jellyfin's count of seven even though only one row is visible locally. |
| Search hints and named directories | Combine covered sources or require one exact name | Preserve authorized forwarding and eligible backend response caching. |
| `GET /Items?Ids=…` | Authorize each ID and reuse covered items | Fetch missing authorized IDs, restore order and page once. |
| Item details and ancestors | Listings lack the full response | Use owner data and eligible cached documents. Reconcile versions as today. |
| Conditional or ranged catch-all requests | Bypass local read reuse | Preserve upstream status, headers and range behavior. |
| Playback, streams and writes | Skip the index | Use the bound source or authorized member set. Preserve redirect, proxy and direct HLS behavior. |
| Client sessions and SyncPlay control | Handled by proxy services | No catalog fallback. |

**Building the index.** Preload and foreground misses share one build for the
same scope. Scan authorized sources, translate IDs, record per-server inventory
before grouping, reconcile copies and finalize the listing. Only complete
inventory establishes coverage. Keep the last complete listing after a failed
refresh. A background refresh or bounded user-data lookup can accompany a
local read without requiring a full rescan.

### Outgoing response

The operation defines the allowed response forms. The workflow returns its
own result type. For media, playback supplies the authorized target, resource
kind and server's delivery mode. Delivery can then use upstream status and
content type to determine the actual representation. The HTTP adapter
renders the result without matching the client URL again.

| Result | What the client receives |
|---|---|
| Item or listing, e.g. `GET /Items` | The same JSON contract from the index or a server. Serialize `CatalogResponse::Json` once or send `Encoded` bytes directly as `application/json`. |
| Forwarded or status-only result | Preserve the endpoint's status and applicable end-to-end headers. Strip hop-by-hop headers. Keep `HEAD`, `204` and `304` bodyless. |
| Progressive file or download | In Proxy mode, stream with backpressure and preserve `206` and range headers. In Redirect mode, return an empty `307` with the selected backend URL, its intended credential and `Referrer-Policy: no-referrer`. |
| HLS playlist, e.g. `GET /Videos/{id}/master.m3u8` | Serve through the proxy in **both modes**. Validate and rewrite links, set the playlist MIME type and `private, no-store`, and discard stale lengths, ranges and validators. |
| HLS references | Nested playlists, keys and control URLs stay on the proxy. Stream segments and initialization maps in Proxy mode. In Redirect mode, embed direct backend links for these in the playlist. Never issue a segment `307` or relay a stale direct segment request. |
| Rejection or workflow failure | `http/error.rs` maps the typed failure and stage to the endpoint's status and safe response body. Preserve deliberate local rejections. |

**Why the last decision happens here.** `GET /Audio/{id}/universal?TranscodingProtocol=HLS` can
produce a playlist even without a `.m3u8` suffix, or a progressive file
even when the client asked for HLS. Inspect the negotiated response when
needed. In Redirect mode the former gets a rewritten playlist and the latter
gets a `307`. Neither outcome needs a second routing or authorization pass.

## Target architecture

Keep one executable and one shared catalog service with viewer-scoped listings.
Add two workspace libraries. Keep the existing Jellyfin client and macro crates.

```text
jellyswarrm-proxy                       Runs the server and coordinates network I/O
  startup                               Builds services and mounts both routers
  http                                  Analyzes input, applies route policy and renders results
  application/request                   Establishes access and authorizes targets
  application/catalog/read              Chooses a local result or a fallback
  application/catalog/build             Scans, translates and reconciles sources
  application/catalog/snapshots         Owns freshness, revisions and shared builds
  application/details                   Retrieves and reconciles owner metadata
  application/playback                  Selects the copy and binds its streams
  application/forwarding                Forwards other requests and reports
  upstream/delivery, upstream/hls        Streams bytes, rewrites playlists or redirects
  ui → management workflows             Serves admin and user pages
  media/storage                         Persists virtual IDs and group membership

jellyswarrm-catalog                     Builds and queries local listings
  query, search                         Coverage, filters, order and relationships
  listing, item_store                   Row order, shared records and viewer overlays

jellyswarrm-media                       Defines shared item types and identity rules
```

**Dependencies** run from proxy to catalog and media, and from catalog to
media. Neither library imports the proxy. The index receives typed records,
query criteria and scope keys. Keep Axum, credentials, HTTP clients, SQLx
and `MediaServices` outside it. Moving the entire catalog directory would
create a cycle because `MediaServices` owns `CatalogSnapshots` and snapshot
serving uses `MediaServices`.

### Where to make a change

Paths below are relative to the owning crate's `src/`. These are **target**
locations. The assignments below name today's files.

| Change | Start here | What to check |
|---|---|---|
| New client route or alias | Proxy `http/client_routes` | HTTP contract. Reuse an existing operation for aliases. |
| Request facts and body extraction | Proxy `http/incoming.rs` and `http/extractors.rs` | Preserve original input and avoid repeated parsing. |
| Anonymous access or credential restrictions | Proxy `http/public_routes.rs`, `http/middleware.rs` and route extractors | Keep catch-all rules separate from explicit route requirements. |
| Ordinary passthrough | Proxy `http/forwarding.rs` | Prove existing behavior with a contract first. Add ID translation rules only for new ID positions. |
| Who can access an item | Proxy `application/request` | Check the full mapped scope, including unavailable servers. |
| Whether to try the index and where to go on a miss | Proxy `application/catalog/read.rs` | Test a hit, a miss and denied access. |
| Which servers to use | Proxy `application/request/routing.rs` for one owner, `application/catalog/library_resolution.rs` for listings | Preserve source bindings and stable server order. |
| New local filter, sort or projection | Catalog `query` and `search` | Change the scan only if the existing records lack required fields. |
| How items are stored or indexed | Catalog `listing` and `item_store` | Test row alignment, viewer isolation and memory use. |
| Shared item field or ID normalization | Media crate | Wire round-trip and identity tests. Persistent mappings stay in the proxy. |
| Fetching, retries or page limits | Proxy `application/catalog/build.rs` and `application/catalog/fetch.rs` | Check backend calls and completeness. |
| Cache lifetime or invalidation | Proxy `application/catalog/snapshots.rs` | Check concurrent refresh, outages and restart. |
| Playback source or write target | Proxy `application/playback` or `application/forwarding.rs` | Reuse the authorized request builder and translation. |
| JSON, status or error response | Proxy `http/client_routes` and `http/error.rs` | Render the workflow result and verify body and headers. |
| Streaming, redirects or playlist rewriting | Proxy `upstream/delivery.rs` and `upstream/hls.rs` | Test both delivery modes and negotiated responses. |
| Management page or login | Proxy `ui` | Cross-service work belongs in the relevant application workflow. |

## Implementation assignments

Give each implementer one assignment and this document. Treat 2A–2D as
separate handoffs. Start from the integrated result of the preceding work.

| Order | Owner | Deliverable |
|---|---|---|
| 1 | Test owner | Test relocation and baseline measurements |
| 2A → 2B → 2C → 2D | Input, access, workflow and delivery owners, in sequence | One request path from analysis through response |
| 3 → 4 | Query and listing owners, in sequence | One interpretation of each query and one listing finalizer |
| 8 | Management owner, parallel with 3–4 | Isolated UI router and state. Integrate before assignment 5. |
| 5 → 6 → 7 | Media, catalog and proxy owners, in sequence | Two buildable libraries and a smaller proxy workflow |
| 9 | Integrator | Remove leftovers and verify the combined result |

Before editing, read [AGENTS.md](../AGENTS.md), the
[architecture map](../crates/jellyswarrm-proxy/ARCHITECTURE.md) and
[data flow guide](../crates/jellyswarrm-proxy/DATA_FLOW.md). Rust module paths
start at proxy `src/`. “Catalog” means `application/catalog/` until extraction.
Keep each assignment buildable and remove superseded code as you go.
The integrator coordinates changes to shared guides and manifests.

### 1. Move HTTP contracts and establish the baseline

- Move `src/http_tests/` intact to `tests/http/`, beside
  `tests/server_integration.rs` and `tests/browser/`. Keep the library's
  `#[cfg(test)] mod http_tests` with `#[path = "../tests/http/mod.rs"]`.
  Preserve private fixture access, in-memory SQLite and Wiremock.
- Update [the route scanner](../scripts/scan-client-routes.cjs), README links
  and the client-session guide. Move fixture helpers shared by
  `tests/http/federated.rs` and `application/request/routing.rs` out of
  `application/catalog/tests.rs` into `test_support`. Keep test-only APIs private.
- **Done when** Cargo discovers the same targets, the route inventory matches
  and `just http-test` passes. Record timings and scale measurements before
  changing production paths.

A trial at `87be82b` passed 348 enabled HTTP tests with one ignored benchmark.
The move improves navigation. The contracts still compile with the library
test binary. Keep Docker and browser scenarios independently runnable.

### 2A. Analyze incoming requests once

- Start in `http/client_routes/mod.rs`, `http/forwarding.rs`,
  `http/incoming.rs` and `http/extractors.rs`. Carry the matched operation
  and relevant facts from the route into the extractor. Derive the
  `ResponseProcessingProfile` once for passthrough. Preserve the guard for
  unhandled session routes. Reuse existing protocol parsers and leave
  catalog-specific query semantics to assignment 3.
- Separate finding IDs in `translation/request_analyzer.rs` from resolving
  their owners and session bindings in `application/request/collect`.
  Keep the body available for early rejection or forwarding without an
  extra copy. Avoid buffering a body just to identify the operation.
- **Done when** aliases, prefixes, mixed casing and duplicate parameters
  retain their meaning. Test extraction without a database or server.
  Verify that a forwarded body reaches the backend intact and a protected
  request can be rejected from its headers without waiting for its body.

### 2B. Decide access before dispatch

- Trace `http/public_routes.rs::gate`, `http/middleware.rs`, the extractors,
  `application/accounts.rs` and `application/request/{collect,input,context}`.
  Reuse parsed credentials and any verified identity within the request.
  Keep cheap read-only key checks and the public allowlist fast. Preserve
  explicit public handlers, login-only routes and configured public patterns.
- Keep authorization decisions out of the parser. Build the scoped context
  here, including body selections. Leave target checks that require a
  resolved server in `authorize_target`. Preserve UI and WebSocket policies.
- **Done when** a protected catch-all returns `404` for no token and `401`
  for an unknown token, a valid caller can still reach plugin routes, and
  a read-only key cannot write (`403`). These catch-all codes do not define
  every route's policy. Verify anonymous ping, header and query credentials,
  foreign IDs and offline owners in `tests/http/{unauthenticated,access}.rs`.
  Assert denied requests never read protected listings or fetch backend data.

### 2C. Give each operation one workflow and fallback

- Start in `http/client_routes/mod.rs`, `http/forwarding.rs`,
  `application/details/mod.rs` and `application/catalog/derived/lookup.rs`.
  Trace `/Items/Counts` through the dynamic item handler and `/Search/Hints`
  through the catch-all. Move the local-read decision into
  `application/catalog/read.rs`. Keep each route's original fallback.
- Reuse `CatalogEndpoint` for listings. Pass the matched operation to the
  workflow and let preload supply it directly. Keep library-root detection
  available to `application/request/collect` for missing login sessions.
  Preserve the distinct application-key behavior. Migrate remaining derived
  routes, then remove redundant path matches and direct index probes from
  adapters and details. Keep ordinary forwarding free of catalog parsing.
- **Done when** the route identifies one workflow, a miss cannot re-enter the
  same lookup, and tests cover hits, misses, access denial, prefixes, mixed
  casing, legacy aliases and conditional requests. Preserve public-route
  guards and POST, DELETE and HEAD behavior when adding static GET routes.
  Use `global_inventory_answers_media_routes_without_requerying_the_backends`
  and `counts_ask_the_backend_while_a_server_is_unavailable` as the first pair
  of regression tests.

### 2D. Render each response according to its contract

- For forwarded responses, use the profile from 2A in `application/forwarding.rs`
  and `translation/response_processor.rs`. Commit playback bindings only
  after a successful, validated response. Keep those effects out of rendering.
- Follow `CatalogResponse`, `LiveStreamActionResult` and `DeliveryResponse`
  to `http/client_routes`. Keep `IntoResponse` conversions thin and map
  `ApplicationError` in `http/error.rs`. Preserve the existing result types
  instead of routing unrelated responses through one universal enum.
- In `application/playback/resources.rs`, bind the selected source and
  mode. Classify the translated resource relative to the backend base URL.
  In `upstream/delivery.rs` and `upstream/hls.rs`, implement the outgoing
  table above using `DeliveryBody::{Empty, Stream, Playlist}`. Reuse
  `translation/url_processor.rs` for link rewriting.
- Only buffer playlists on the media path. Preserve the 8 MiB limit and
  deadline, suppress range and conditional headers on known playlist
  requests, and reject partial, redirected or malformed playlists. Keep
  negotiated playlist compression in `http/client_routes/media.rs`.
  Stream binary data without collection or compression and retain metering.
- **Done when** local and fetched JSON agree on IDs, viewer data and paging.
  Check status-only actions, `HEAD`, `304`, ranged streams and `307` headers.
  In `tests/http/{hls,resources,headers,bodies}.rs` cover both modes, link
  destinations, invalid playlists and both universal audio outcomes. Start
  with `playlist_content_type_is_recognized_without_m3u8_path` and
  `download_without_range_streams_before_upstream_finishes`.

### 3. Parse a query once and reuse the result

- Work in catalog `query.rs`, `request_policy.rs`, `derived.rs`,
  `derived/lookup.rs`, `item_lookup.rs`, `search.rs` and their callers.
  Pass the same typed query and sort policy through planning and selection.
  Remove duplicate `SortPolicy::from_query` work for identical criteria.
- Derive lookup criteria directly. Remove request clones, synthetic
  `/Items` URL construction and reparsing used solely to probe the index.
  For hints, vary directory and window without rebuilding the entire request.
  Keep separate plans where source scope or query semantics differ.
- Batch `Fields` additions in `request_policy.rs` and `shared_items.rs`.
  Today `SharedItems::plan` rewrites the entire query three times to add
  `Etag`, `SortName` and `DateCreated`. Extend the helper in `protocol/url.rs`
  to merge a list in one pass, preserving case-insensitive deduplication
  and Jellyfin's single comma-delimited parameter.
- **Done when** the original request survives a miss, unknown options and
  mixed-case duplicate sort order survive, root aliases share the right
  listings, hints page once and mixed batches fetch only missing IDs.
  Check the Web episode queue and Live TV POST adaptations explicitly.

### 4. Make listing construction responsible for row alignment

- In catalog `mod.rs`, `streaming.rs` and `item_store.rs`, replace the three
  direct assignments to `listing.search` with one finalization boundary.
  Let the typed path supply ordered rows and the compact and merged paths
  supply their existing positions and sort keys. Keep index internals private.
- **Done when** ID and parent lookups point at the rendered rows after sorting
  and collapsing copies. Preserve store revisions, deferred labels, encoded
  pages and incremental consumption of sort keys. No extra full-list copy.

### 5. Extract `jellyswarrm-media`

- Create `crates/jellyswarrm-media`. Update the workspace and proxy manifests
  and lockfile. Move the shared listing envelopes, `MediaItem`, required
  nested types and enums from `protocol/models/jellyfin`,
  relevant IDs from `domain/ids.rs` and shared rules from `media/identity.rs`.
  Move their tests and fixtures. Keep login types, passwords, SQL, server
  selection and persisted membership in the proxy.
- **Done when** both callers and tests use one definition per type, unknown
  JSON fields round-trip, and UUID and opaque ID behavior is unchanged.
  Keep the existing `jellyfin-api` client shapes independent.

### 6. Extract `jellyswarrm-catalog`

- Create `crates/jellyswarrm-catalog` and update the workspace and proxy
  manifests and lockfile. Move listing construction, the item store,
  search, projections, local query rules and listing encoding with
  their tests. Export only the operations needed to build, inspect and query
  listings. Map typed catalog errors to `ApplicationError` at the proxy boundary.
- Split mixed responsibilities before moving files. In `shared_items.rs`,
  record identity and viewer overlays belong in the catalog. Full and lean
  HTTP request construction stays in the proxy. In `disk_cache.rs`, keep
  persistence policy, filesystem locking and revision checks in the proxy.
  Preserve the existing on-disk format and credential isolation.
- **Done when** standalone catalog tests run without Axum, Askama, reqwest
  or SQLx, the proxy uses the new API without conversion round trips, and
  viewer isolation, shared records, restart and invalidation tests pass.

### 7. Simplify the remaining proxy catalog workflows

- Keep `application/catalog/mod.rs` as a short entry point. Move the remaining
  work from `SnapshotRequest::prepare`, `plan` and `serve` to its owner.
  `read.rs` owns planning and returns the selected page or fallback result.
  Keep HTTP rendering in the adapter. `build.rs` coordinates shared scans
  and reconciliation. Keep admission, eviction, revisions,
  coalescing and refresh scheduling together in `snapshots.rs`. Keep
  `application/catalog/build.rs` separate from the package's Cargo build script.
- Reuse `CatalogPlan`, `CatalogReport` and `scan_pages`. Remove duplicate
  source preparation for identical scopes. Keep bounded feeds, partial scans
  and complete inventories distinct. Separate cached backend documents from
  index coverage while sharing invalidation signals.
- **Done when** concurrent requests share a build, unrelated viewers stay
  isolated, bounded feeds keep their request limits, stale results obey
  existing age limits and failed refreshes preserve complete data.

### 8. Isolate management and remove duplicate setup

- Own management state and cookie authentication in `ui/`. Change
  `http/state.rs`, `http/router.rs` and `startup/composition.rs` to mount the
  configured router and pass paths, version metadata and service handles.
  Reuse the same construction in `test_support/adapters.rs` where practical.
- Consolidate repeated server lookup and client creation in the two Quick
  Connect handlers in `ui/user/servers.rs` within the mapping workflow.
  Preserve one-use redemption. Keep the embedded Jellyfin web client and
  `static/` in the proxy. Defer a UI crate while it would depend on the proxy.
- **Done when** login, roles, prefixes and server mapping work, client API
  traffic avoids UI session middleware and no public test hooks are needed.

### 9. Verify the combined result and remove leftovers

- Trace public ping, rejected access, counts, hints, a mixed ID batch,
  a ranged download and HLS playback from input to response. For each,
  check the access decision, actual index and backend calls, and final
  status, headers and body. Confirm that a hit and a miss converge on
  the same response contract and a denial cannot become a miss.
- Delete obsolete helpers, forwarding wrappers, temporary exports,
  duplicate fixtures and unused dependencies. Keep a single implementation
  per decision. Update both architecture guides and check their links.
- **Done when** the checks below pass, the dependency graph matches the
  overview and the handoff reports actual changes in work, size and timing.

## How to judge simplification

**No line-count quota.** Remove repeated work wherever the inputs and rules
are the same. Keep a second operation when the underlying state changed.
For example, session collection can read again after signing in, and a
translated backend query can have different inventory rules from the client
query. Preserve validation at each trust boundary. Avoid replacing a few
deleted lines with a layer of traits, conversions or pass-through modules.

At `87be82b`, proxy `src/` held 97,284 Rust lines, roughly 50,100 production
and 47,200 test-only, including comments and blanks. HTTP contracts accounted
for 14,498 test lines. Report net changes across all affected crates with
tests separate. A file move counts as zero lines removed.

### Verification and handoff

Use the [pinned toolchain](../rust-toolchain.toml) and isolated fixtures.
Run focused checks per assignment. `just http-test-normal` and
`just http-test-merged` select individual configurations for diagnosis.
The workspace suite already runs the enabled HTTP tests. At integration,
run these checks from the repository root.

```sh
cargo fmt --all -- --check
cargo check --locked --workspace --all-targets --all-features
cargo test --locked --workspace
just ui
just http-routes-check
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
```

After extraction, run each new crate's tests separately and inspect
`cargo tree -p jellyswarrm-catalog -e normal`. Run
[`just integration-test`](../dev/README.md) and the
[browser mapping scenarios](../crates/jellyswarrm-proxy/tests/browser/README.md)
with `just browser-integration-test-docker` on Linux.

Repeat these measurements before and after performance-sensitive changes.
Use the same fixture sizes and run allocation tests one at a time.

```sh
cargo test --locked -p jellyswarrm-proxy --lib scale_listing_memory -- --ignored --nocapture --test-threads=1
cargo test --locked -p jellyswarrm-proxy --lib scale_home_rows -- --ignored --nocapture --test-threads=1
cargo test --locked --release -p jellyswarrm-proxy --lib proxy_latency -- --ignored --nocapture
```

Compare backend requests, peak memory and latency. Repeat warm
`cargo check --locked -p jellyswarrm-proxy --lib --timings` and
`cargo test --locked -p jellyswarrm-proxy --lib --no-run` after small edits
in search, HTTP and UI. The baseline check was about 1.7 seconds per edit on
Rust 1.99.1 with placeholder assets. Confirm a UI edit leaves the index fresh.

**Each handoff should state** which assignment was completed, which code
now owns the decision, which repeated work disappeared, what was retained
and why, tests and measurements run, and any remaining risk for the next owner.

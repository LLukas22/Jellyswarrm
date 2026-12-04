# Plan: WebAssembly plugins

Status: all steps done (§10–§13), 2026-11-28; a live Moonfin client test is open. Branch: `plugin-support`. Follows
[plugin-crates.md](plugin-crates.md), whose plugin model this replaces.

## 1. Goal

Plugins become WebAssembly components that Jellyswarrm loads at startup, so
users can add, replace or remove them without rebuilding Jellyswarrm.

### Decisions

| Decision | Detail |
|---|---|
| All plugins are WASM | Trickplay, Intro Skipper, KodiSyncQueue and Moonfin all become components. No compile-time plugins remain. |
| All of them ship | The official image bundles the four components and loads them by default. |
| Restart to apply | Plugins are loaded once at startup. Live reload is a later step (§8). |
| Absent means default routing | Unchanged from the crate model: a plugin that isn't loaded, or returns no handler, leaves its requests to normal routing. |

## 2. Stack

- **Host:** `wasmtime` + `wasmtime-wasi-http` (component model, WASI **p2**).
  p2 has a complete embedding API; `wasmtime-wasi-http`'s p3 module is still
  documented as experimental. Move to p3 once it is stable.
- **Guests (Rust):** `wit-bindgen` for the Jellyswarrm interface, `wstd` for
  async and outgoing HTTP, `wstd-axum` so a plugin's HTTP API is an axum
  `Router`. Target `wasm32-wasip2`.
- **Other languages** work through the same WIT: JavaScript (componentize-js),
  Python (componentize-py), Go.

Rejected: **Extism** (core-module ABI with bytes in and out, so HTTP requests
would be hand-serialized; synchronous calls; lags wasmtime releases).

## 3. The interface (WIT)

`wit/jellyswarrm-plugin.wit`, versioned as `jellyswarrm:plugin@0.1.0`:

```wit
interface types {
  enum method { get, post, put, delete }
  enum behavior { forward, item-list }
  record proxied-route { method: method, nest: option<string>, path: string, behavior: behavior }
  record conventions {
    media-id-path-tags: list<string>,
    user-id-path-tags: list<string>,
    media-id-array-fields: list<string>,
    media-id-map-key-fields: list<string>,
  }
  record manifest {
    id: string,
    name: string,
    conventions: conventions,
    proxied-routes: list<proxied-route>,
    /// Path prefixes the plugin's own handler serves, e.g. "/Moonfin".
    /// Empty: the plugin has no handler.
    handles: list<string>,
  }
  record caller { user-id: string, user-name: string }
}

interface host {
  use types.{caller};
  /// The signed-in user of the current request, resolved by Jellyswarrm.
  current-caller: func() -> option<caller>;
  /// This plugin's settings table as JSON.
  settings: func() -> option<string>;
  server-name: func() -> string;
  url-prefix: func() -> option<string>;
  /// Values of the current caller, encrypted at rest.
  user-secret: func(key: string) -> result<option<tuple<string, string>>, string>;
  set-user-secret: func(key: string, value: string) -> result<_, string>;
  replace-user-secret: func(key: string, revision: string, value: option<string>) -> result<bool, string>;
}

interface plugin {
  use types.{manifest};
  /// Called once at load, with settings available. Returning `handles: []`
  /// disables the handler, e.g. when the plugin isn't configured.
  manifest: func() -> manifest;
}

world adapter {
  import host;
  export plugin;
}

world plugin-with-handler {
  include adapter;
  import wasi:http/outgoing-handler@0.2.6;
  export wasi:http/incoming-handler@0.2.6;
}
```

The current Rust traits map onto this one to one: `Conventions`,
`ProxiedRoute`, `Behavior` and `Caller` become WIT types, the `Host` trait
becomes the `host` interface, and `Plugin::router` becomes the exported HTTP
handler. The secret calls no longer take a caller: the host binds them to the
request's signed-in user, so a plugin cannot touch another user's values.

## 4. Host (`crates/jellyswarrm-wasm-host`)

- **Loading:** at startup, load every `*.wasm` from the bundled directory
  (`/app/plugins` in the image) and from `data/plugins/`. A file in
  `data/plugins/` replaces a bundled plugin with the same ID. Compile once with
  wasmtime's code cache, link, and keep an `InstancePre` per plugin. Call
  `manifest` once; validate it (ID format, unique IDs, routes that don't clash
  with core routes or with each other). A plugin that fails validation is
  logged and skipped.
- **Requests:** one dispatcher route sits in front of the catch-all and matches
  the loaded plugins' `handles` prefixes and proxied routes. For a handler
  route the host resolves the caller, strips Jellyswarrm credentials
  (`Authorization`, `X-Emby-*`, `X-MediaBrowser-Token`, `api_key`/`ApiKey`,
  cookies), creates a store with the caller in it, instantiates, and calls
  `incoming-handler`. Proxied routes go to the existing core handlers, as now.
  Anything unmatched goes on to default routing.
- **Translation rules:** conventions are built from the loaded manifests at
  startup and live in the request state instead of a global, so tests can load
  different plugin sets side by side.
- **Sandbox:** no filesystem, environment variables or sockets. Outgoing HTTP
  goes through `WasiHttpHooks::send_request` and is refused unless the host is
  on the plugin's allowlist. Memory is capped with a resource limiter. Two
  limits end a request: an epoch deadline stops guest code that never yields,
  and a host-side wall-clock timeout covers time spent waiting on host calls
  such as outgoing HTTP, which the epoch deadline does not see.
- **Trust:** stored values are keyed by plugin ID. An ID is only used for
  storage if the plugin is the bundled one or the admin listed that file under
  that ID in `[plugins.<id>]` (`file = "…"`), so a dropped-in file cannot read
  another plugin's values by claiming its ID.

Configuration, per plugin:

```toml
[plugins.moonfin]
seerr_url = "http://seerr:5055"     # passed to the plugin as settings
# Host-side keys, not passed to the plugin:
enabled = true                      # default true
allowed_hosts = ["seerr:5055"]      # default: none; Moonfin derives it from seerr_url
```

`allowed_hosts` is host-side so a plugin cannot widen its own sandbox. For
Moonfin, the plan is to allow the host of `seerr_url` automatically.

## 5. Guest SDK (`plugins/sdk`)

A Rust crate wrapping the generated bindings:

- `Caller` axum extractor (via `current-caller`), `settings_as::<T>()`, the
  three secret calls, `server_name()`, `url_prefix()`.
- `export_plugin!` macro: wires a `manifest()` function and, optionally, an
  axum `Router` through `wstd-axum`.
- A native fake of the `host` interface (`cfg(not(target_arch = "wasm32"))`),
  so plugin logic keeps fast native unit tests like today's `TestHost`.

Plugins live in a separate cargo workspace, `plugins/`, with
`build.target = "wasm32-wasip2"` in its `.cargo/config.toml`. `just plugins`
builds all of them. The host workspace stays native.

## 6. Shipping

- The Dockerfile gets a stage that builds `plugins/` for `wasm32-wasip2` and
  copies the `.wasm` files to `/app/plugins`.
- `rust-toolchain.toml` adds `targets = ["wasm32-wasip2"]`.
- CI builds the plugins first; proxy tests that need them load the built
  files. A test without its `.wasm` fails with a message naming
  `just plugins`.
- The `--no-default-features` jobs become a runtime test with no plugins
  loaded, which checks the same thing: default routing alone.

## 7. Order of work

1. **Spike.** A `hello` guest in `plugins/` (axum route plus one outgoing
   request) and a host test that loads it, serves a request through it, and
   checks the outgoing allowlist. Measure binary size, load time and
   per-request latency. Go/no-go on the stack.
2. **Interface and host.** The WIT file, `jellyswarrm-wasm-host`, the
   dispatcher, conventions in request state, credential stripping, sandbox
   limits.
3. **SDK.** Bindings wrapper, `export_plugin!`, native fake.
4. **Port the adapters.** Trickplay, Intro Skipper and KodiSyncQueue become
   manifest-only components. Their existing HTTP contract tests run against the
   loaded components; the native crates and Cargo features are removed.
5. **Port Moonfin.** reqwest becomes `wstd::http::Client`; `Caller`, settings
   and secrets come from the SDK. The 27 Moonfin tests move to the SDK's native
   fake; the production-router tests load the component.
6. **Ship.** Dockerfile stage, CI, `docs/plugins.md` rewritten for plugin
   authors, `docs/config.md`.

## 8. Later

- Live reload from the admin UI: swap the dispatcher's plugin table atomically
  and let in-flight requests finish on the old instance.
- Admin UI list of loaded plugins, their routes and load errors.
- WASI p3 once `wasmtime-wasi-http` marks it stable.
- Plugin signing or a curated index, before encouraging third-party
  downloads.

## 10. Spike results

`plugins/hello` (axum router via `wstd-axum`, one outgoing request, one busy
loop) through `crates/jellyswarrm-wasm-host`, wasmtime 51, release build:

| | |
|---|---|
| Component size | 376–384 KiB (Rust 1.99.1 / 1.100.0) |
| Compile + link at load | 60–70 ms |
| Per request (fresh instance, sequential) | 53–66 µs |
| Minimal host binary (wasmtime, tokio, hyper, rustls; LTO, `opt-level = "z"`, stripped) | 11.8 MiB |
| Clean release build of that binary | 1 min 27 s |

Checks (`cargo test -p jellyswarrm-wasm-host --test hello`): axum routes
answer; an allowed outgoing host is reached and any other is refused before a
connection is made; a busy loop and a hung outgoing request are both ended at
the deadline.

Findings:

- Epoch interruption alone does not bound a request: a guest waiting on
  outgoing HTTP is in host code. The host adds a wall-clock timeout (§4).
  `default_send_request` otherwise waits up to 600 s per phase.
- Plugins need the `wasm32-wasip2` std. `rust-toolchain.toml` now lists the
  target; a `cargo` that ignores the toolchain file (e.g. a distribution
  package) must have the target installed separately.

Go: the stack works for both plugin kinds, and the costs are acceptable.

## 11. Step 2: what was built, and where it differs from this plan

Built: `wit/jellyswarrm-plugin.wit`; `crates/jellyswarrm-wasm-host` (loading,
manifest validation, caller binding, credential stripping, host calls backed
by the plugin API's `Host`, so stored values reuse the proxy's encrypted
store); loading from `plugin_dirs` at startup; a dispatcher layer inside the
URL prefix and after the read-only key check; `hello` as the test plugin. Host
tests run on `TestHost`, proxy tests through the production router.

Differences:

- **Plugin ID = file name.** The `file = "…"` setting (§4) is dropped: write
  access to the plugin directory already means control of the installation,
  so a matching file name is the binding. A manifest whose ID differs from its
  file name is rejected.
- **ID rules from loaded plugins are installed once at startup** on top of the
  existing global. Moving them into request state is deferred to step 4,
  where tests first need different plugin sets in one process.
- **Proxied routes from WebAssembly plugins** are rejected at load for now;
  they arrive with the adapter port (step 4).
- **Prefix spelling:** prefixes match case-insensitively like core routes, and
  the dispatcher passes the matched prefix in the plugin's declared spelling.
  The rest of the path is passed as sent.
- **`caller` carries a `credential`** (`login` or `read-only-api-key`), so a
  plugin can refuse to act on a user's behalf for a read-only key.
- **Prefix clashes** with the proxy's own route roots or another plugin skip
  the plugin with an error instead of failing startup.

## 12. Step 3: the SDK, and how plugins are tested

`plugins/sdk` (`jellyswarrm-plugin-sdk`) owns the generated bindings and
exports `export_plugin!`, the `Plugin` trait and the WIT types; `Manifest`
gets a builder (`Manifest::new(id, name).handle("/Prefix")`). Host calls are
plain functions (`caller`, `settings::<T>()`, `server_name`, `url_prefix`) and
`secrets::{get, set, replace}` with an opaque `Revision`; secret values are
redacted in `Debug`. With the default `axum` feature, `Caller` is an extractor
(401 without a signed-in user) and `lowercase_routes!` is re-exported.
`plugins/hello` is the reference plugin and uses nothing but the SDK.

Difference from §5: **no native fake host.** `wstd`'s HTTP client only works
inside a component, so a plugin's outgoing requests can't run natively, and
Moonfin's tests are mostly about those. Plugins are tested as built
components instead, through the real host and sandbox:
`jellyswarrm_wasm_host::testing::Harness` (feature `testing`) loads
`plugins/target/.../<name>.wasm` on the plugin API's `TestHost` and sends
requests. One test path, with the same isolation, limits and credential
handling as production.

## 13. Steps 4–6: the plugins as components, and shipping them

- **Adapters** (`plugins/trickplay`, `intro-skipper`, `kodi-sync-queue`) are
  manifest-only components. They are binaries, not libraries, so the output
  keeps the hyphenated ID as its file name.
- **ID rules live per app** (`IdRules`, shared by the app's translation
  services), filled from the loaded manifests before the first request. Unit
  tests that build a service on its own get the core lists.
- **Proxied routes** from manifests are merged into the complete core router,
  one plugin at a time; a clash skips that plugin's routes with an error.
- **Moonfin** (`plugins/moonfin`) uses `wstd::http::Client` for Seerr and reads
  its settings per request (each request is a fresh instance). It lists the
  prefixes it serves (`/Moonfin/Ping`, `/Discovery`, `/Seerr`, `/Jellyseerr`),
  so unimplemented `/Moonfin/*` paths keep normal routing as before. Its 26
  tests run against the built component through the harness.
- **WIT additions:** `log` (a plugin's `tracing` output goes nowhere inside a
  component) and `take-user-secret` (atomic remove for logout).
  `Runtime::load` takes the expected ID, so log lines are tagged during load
  and the file-name check lives in the host.
- **Allowed hosts** default to the hosts of a plugin's `*_url` settings, so
  `seerr_url` alone configures Moonfin; `allowed_hosts` overrides.
- **Plugin directories** default to `plugins/` next to the executable (the
  image's `/app/plugins`) and then `<data>/plugins`.
- **Removed:** `crates/plugins/*`, the Cargo plugin features, the native
  `Plugin` trait and route types in `jellyswarrm-plugin-api` (which keeps the
  host-side `Host` contract and `TestHost`), and the no-default-features CI
  jobs; tests choose "no plugins" with `Fixture::without_plugins`.
- **Shipping:** `plugins/bundled` lists the shipped plugins; `just plugins`
  and the Dockerfile's `plugin-build` stage both read it. The proxy's tests
  load `plugins/dist`, like the image loads `/app/plugins`.

## 9. Risks

- **Binary size and build time:** wasmtime and Cranelift add several MB to the
  release binary and minutes to a clean build. The spike measures it.
- **Request latency:** instantiation per request from an `InstancePre` should
  be cheap; the spike measures it with Moonfin-sized handlers.
- **Guest ecosystem churn:** `wstd`/`wstd-axum` are young (0.6). Pin versions;
  the WIT interface keeps plugins independent of them.
- **Two workspaces:** shared types live only in the WIT file, so the two sides
  can't drift silently: a mismatched component fails to link at load.

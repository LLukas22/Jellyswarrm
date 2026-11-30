# Plugins

Some Jellyfin features come from server plugins, or from Jellyfin APIs that
need translation Jellyswarrm doesn't do for every route. Jellyswarrm supports
them through **plugins**: WebAssembly components it loads at startup. You can
add, replace or remove them without rebuilding Jellyswarrm.

The official Docker image ships these four, loaded by default:

| Plugin | File | Configuration | What it does |
| --- | --- | --- | --- |
| [Trickplay](#trickplay) | `trickplay.wasm` | none | Scrubbing previews on the seek bar |
| [Intro Skipper](#intro-skipper) | `intro-skipper.wasm` | none | Skip intro/outro buttons |
| [KodiSyncQueue](#kodisyncqueue) | `kodi-sync-queue.wasm` | none | Incremental library sync for Jellyfin for Kodi |
| [Moonfin](#moonfin) | `moonfin.wasm` | `[plugins.moonfin]` | Moonfin's Seerr integration |

A plugin that isn't loaded, or isn't configured, adds nothing: its requests
take Jellyswarrm's normal routing, which forwards them to a backend.

## Installing and configuring plugins

Jellyswarrm loads every `*.wasm` file from these directories, in order, at
startup:

1. `plugins/` next to the executable: the shipped plugins (`/app/plugins` in
   the image).
2. `<data>/plugins`: your own. A file here replaces a shipped one with the
   same name.

Set `plugin_dirs` to use other directories. A plugin's **file name, without
`.wasm`, is its ID**; it must match the ID the plugin reports, or the plugin
isn't loaded. Changes take effect after a restart.

Each plugin reads a `[plugins.<id>]` table from `jellyswarrm.toml`.
Environment variables reach it with a double underscore, e.g.
`JELLYSWARRM_PLUGINS__MOONFIN__SEERR_URL`. Two keys configure Jellyswarrm
itself and aren't passed to the plugin:

| Key | Default | |
| --- | --- | --- |
| `enabled` | `true` | `false` skips loading the plugin |
| `allowed_hosts` | the hosts of the plugin's `*_url` settings | Hosts (`host` or `host:port`) the plugin may send HTTP requests to |

Plugins run sandboxed: no files, environment variables or network access
except HTTP to their allowed hosts, a memory cap, and a 30 second limit per
request. Jellyswarrm removes its own credentials (tokens, API keys, cookies)
from a request before a plugin sees it, and tells the plugin who is signed
in instead. Read-only API keys stay limited to `GET` and `HEAD`.

Startup logs which plugins were loaded and what they serve. A plugin that
fails to load, or would take over one of Jellyswarrm's own routes, is skipped
with an error in the log.

The admin UI's **Plugins** tab lists every plugin file found at startup with
its status (active, not configured, disabled, or why it failed) and what it
serves. Its switch sets `enabled` in `[plugins.<id>]` and keeps the plugin's
other settings; the change applies after a restart.

## Trickplay

Jellyfin 10.9+ generates trickplay tiles, and items list them in a `Trickplay`
object keyed by media source ID. The plugin has Jellyswarrm translate those
keys and forward `/Videos/{id}/Trickplay/…` tile requests to the server that
owns the item.

Not loaded: tile requests reach the generic video route and the keys keep
backend IDs, so previews stop working.

## Intro Skipper

The [Intro Skipper](https://github.com/intro-skipper/intro-skipper) plugin, and
any other segment provider, publishes intros, outros and recaps through
Jellyfin's native `/MediaSegments/{id}` API (Jellyfin 10.10+). The plugin has
Jellyswarrm send that request to the server that owns the item and translate
the IDs in the answer. Install Intro Skipper on the backends as usual.

Not loaded: the request reaches a backend with an ID it doesn't know, so no
skip buttons appear.

## KodiSyncQueue

[Jellyfin for Kodi](https://github.com/jellyfin/jellyfin-kodi) uses the
KodiSyncQueue backend plugin to sync only what changed. The plugin has
Jellyswarrm translate the user ID in
`/Jellyfin.Plugin.KodiSyncQueue/{userId}/GetItems` and the item IDs in its
response. Install KodiSyncQueue on the backends as usual.

Not loaded: the request reaches a backend untranslated, so incremental sync
stops working.

## Moonfin

[Moonfin](https://github.com/Moonfin-Client) clients rely on a companion server
plugin. Its data is per user, so Jellyswarrm serves the parts below itself
rather than forwarding them to one backend:

| Endpoint | |
| --- | --- |
| `GET /Moonfin/Ping` | Tells clients the plugin is installed and which features it offers |
| `GET /Moonfin/Discovery` | The server address, for Moonfin Web |
| `/Moonfin/Seerr/*` (and the legacy `/Moonfin/Jellyseerr/*`) | Seerr sign-in, status and request forwarding |

Other Moonfin features (settings sync, media bar, games, …) aren't served and
take normal routing.

```toml
[plugins.moonfin]
seerr_url = "http://seerr:5055"     # as reachable from Jellyswarrm, with any sub-path
seerr_display_name = "Requests"      # optional, default "Seerr"
```

Use an HTTP or HTTPS base URL with an optional path. Credentials, query
strings and fragments are rejected. Ping and Config expose this address to
signed-in clients. Moonfin may only reach this host, unless you set
`allowed_hosts`.

Without `seerr_url`, Moonfin serves nothing and `/Moonfin/*` goes to a
backend as before.

Seerr must use **Jellyswarrm as its Jellyfin server**: users sign in to Seerr
from Moonfin with their Jellyswarrm credentials. Jellyswarrm keeps each user's
Seerr session encrypted in its database and deletes it with the user. A
session is tied to the configured Seerr URL; after changing it, users sign in
to Seerr again. Quick Connect sign-in to Seerr is not supported. Read-only API
keys can read Ping and Config. Seerr sign-in, status, validation, logout and
API requests require a Jellyswarrm user login.

## Writing a plugin

A plugin is a WebAssembly component (target `wasm32-wasip2`) for the WIT
world in [`wit/jellyswarrm-plugin.wit`](../wit/jellyswarrm-plugin.wit). Any
language with component support works; in Rust, use the SDK in
[`plugins/sdk`](../plugins/sdk/src/lib.rs). The plugins in [`plugins/`](../plugins)
are examples, and [`hello`](../plugins/hello/src/main.rs) shows every part of
the interface.

### What a plugin can do

A plugin reports a **manifest** when it's loaded (`Plugin::describe` in the
SDK), with any combination of:

- **Conventions:** where media and user IDs appear, e.g. a path segment
  followed by an item ID, or a response array of item IDs. Jellyswarrm then
  translates them like its own. Use these when the real feature runs on the
  backends ([kodi-sync-queue](../plugins/kodi-sync-queue/src/main.rs)).
- **Proxied routes:** paths Jellyswarrm serves with an existing behaviour,
  such as forwarding to the backend that owns the item. Declare each path
  once; Jellyswarrm registers the same case variants as its own routes
  ([trickplay](../plugins/trickplay/src/main.rs),
  [intro-skipper](../plugins/intro-skipper/src/main.rs)).
- **Handled prefixes:** paths the plugin answers itself, with its own HTTP
  handler ([moonfin](../plugins/moonfin/src/main.rs)). List only what the
  plugin implements, e.g. `/Moonfin/Ping`; everything else keeps normal
  routing. Return no prefixes when the plugin isn't configured.

The manifest's `id` must equal the file name. A plugin that serves HTTP also
exports `wasi:http/incoming-handler`; in Rust, an axum `Router` through
`wstd-axum`:

```rust
use axum::{routing::get, Router};
use jellyswarrm_plugin_sdk::{export_plugin, lowercase_routes, Caller, Manifest, Plugin};

struct Hello;

impl Plugin for Hello {
    fn describe() -> Manifest {
        Manifest::new("hello", "Hello").handle("/Hello")
    }
}

export_plugin!(Hello);

#[wstd_axum::http_server]
fn main() -> Router {
    lowercase_routes! {
        Router::new().nest("/Hello", Router::new()
            .route("/Me", get(|caller: Caller| async move { caller.user_name })))
    }
}
```

### What a plugin can ask Jellyswarrm

| SDK | |
| --- | --- |
| `Caller` extractor, `caller()` | The signed-in user, or 401. `caller.is_login()` tells a login from a read-only API key |
| `settings::<T>()` | The `[plugins.<id>]` table as your type |
| `server_name()`, `url_prefix()` | For building responses and addresses |
| `secrets::{get, set, replace, take}` | Encrypted values per user, deleted with the user |
| `log::{error, warn, info, debug}` | Jellyswarrm's log, tagged with the plugin's ID |

Outgoing HTTP uses `wstd::http::Client` and reaches only the allowed hosts.
Redirects are not followed. Each request runs in a fresh instance, so keep
state in settings or secrets, not in memory.

### Settings

Define a `serde::Deserialize` struct with `#[serde(deny_unknown_fields)]` so a
misspelled key is reported instead of ignored. Read it in `describe` to decide
what to serve, and log why when it's missing or invalid.

### Secrets

Values are strings, scoped to your plugin, the user and a key you choose;
store structured data as JSON. `set` writes unconditionally, e.g. after a
successful login. To update or remove a value after something slow, such as a
request to another service, pass the `revision` from `get` to `replace`. It
returns `false` if the value changed in the meantime, so stale work never
overwrites a newer write. For logout, `take` removes the value and returns
it in one step.

### Rules

- Handled prefixes and proxied routes may not take over Jellyswarrm's own
  routes or another plugin's; a plugin that tries is skipped.
- Require `caller.is_login()` in handlers that use a user's external
  credentials, including read handlers.
- Never log secrets, credentials or configured URLs, which can contain
  credentials.

### Building and testing

`just plugins` builds everything in `plugins/` and copies the shipped ones
(listed in `plugins/bundled`) to `plugins/dist`. Install the `wasm32-wasip2`
target first if your toolchain doesn't follow `rust-toolchain.toml`.

Test a plugin as a built component, through the real host and sandbox:
`jellyswarrm_wasm_host::testing::Harness` loads it on an in-memory host with
settings, signed-in users and secrets. See
[`crates/jellyswarrm-wasm-host/tests`](../crates/jellyswarrm-wasm-host/tests).
The proxy's own tests load `plugins/dist` like the image does.

To ship a plugin with the image, add it to `plugins/bundled`.

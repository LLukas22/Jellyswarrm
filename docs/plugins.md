# Plugins

Some Jellyfin features come from server plugins, or from Jellyfin APIs that
need translation Jellyswarrm doesn't do for every route. Jellyswarrm supports
them through **plugins**: WebAssembly components it loads at startup. You can
add, replace or remove them without rebuilding Jellyswarrm.

The official Docker image ships these, loaded by default:

| Plugin | File | Configuration | What it does |
| --- | --- | --- | --- |
| [Trickplay](#trickplay) | `trickplay.wasm` | none | Scrubbing previews on the seek bar |
| [Intro Skipper](#intro-skipper) | `intro-skipper.wasm` | none | Skip intro/outro buttons |
| [KodiSyncQueue](#kodisyncqueue) | `kodi-sync-queue.wasm` | none | Incremental library sync for Jellyfin for Kodi |
| [Moonfin](#moonfin) | `moonfin.wasm` | `[plugins.moonfin]` | Moonfin's Seerr integration |
| [Web client extensions](#web-client-extensions) | `web-extensions.wasm` | `[plugins.web-extensions]` | Web UI additions from a backend's Jellyfin plugins, such as Media Bar |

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

The admin UI's **Plugins** tab lists every plugin with its status (active,
not configured, disabled, or why it failed), the routes it adds and the IDs it
has Jellyswarrm translate. Its switch sets `enabled` in `[plugins.<id>]` and
keeps the plugin's other settings. Changes apply after a restart.

### Installing from the admin UI

Under **Add a plugin**, enter one of:

- a GitHub repository, `owner/repo` or its URL: the latest release's `.wasm`
  file;
- `owner/repo@tag` or a release URL (`…/releases/tag/v1.2.0`): that release;
- the URL of a `.wasm` file, on GitHub or anywhere else.

If a release has several `.wasm` files, you pick one. Jellyswarrm downloads
it (up to 64 MiB), compares it with the SHA-256 checksum GitHub publishes for
release files, and checks that it is a plugin for this version of Jellyswarrm:
a WebAssembly component built for the same plugin interface, with a valid
manifest whose routes don't clash with Jellyswarrm's or another plugin's. You
then see its default manifest and choose **Install**. Inspection runs without
your plugin settings or outbound HTTP access. At startup Jellyswarrm reads
the configured manifest and checks its routes again.

Plugins are installed into the last plugin directory (`<data>/plugins` by
default) as `<id>.wasm`, where they replace a shipped plugin with the same ID.
Plugins installed there can be removed again from the tab; shipped ones can
only be turned off. Like any plugin change, installing or removing applies
after a restart.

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

## Web client extensions

Some Jellyfin plugins change the web client: [Media Bar
Enhanced](https://github.com/CodeDevMLH/jellyfin-plugin-media-bar-enhanced),
[JavaScript Injector](https://github.com/n00bcodr/Jellyfin-JavaScript-Injector),
[Jellyfin Enhanced](https://github.com/n00bcodr/Jellyfin-Enhanced) and others
add scripts and styles to the `index.html` a backend serves. Jellyswarrm serves
its own web client, so by default you don't see them.

This plugin reads the web client of one backend at startup. It adds the same
scripts, styles and marked blocks to Jellyswarrm's web client, and forwards
the paths they load from, such as `/MediaBarEnhanced/…`. Scripts and styles are
forwarded even without a sign-in, because browsers load them without one; the
backend still decides what to answer.

```toml
[plugins.web-extensions]
source_url = "http://jellyfin-main:8096"  # as reachable from Jellyswarrm, with any base path
ignore = ["JavaScriptInjector"]           # optional: plugin paths to leave out
```

- **Use your highest-priority server** as `source_url`, and install the
  plugins there. Requests without item IDs, which includes these plugins' API
  calls, go to a user's highest-priority server.
- **Restart Jellyswarrm after adding or removing a plugin on that server.**
  The admin Plugins tab lists what was found under "Web client" and "Routes".
- If the server can't be reached at startup, nothing is added and the log
  says why.

Plugins that patch the web client's own code can't be carried over, because
their patches only fit the backend's exact web client build. These include
[Home Screen Sections](https://github.com/IAmParadox27/jellyfin-plugin-home-sections),
[Plugin Pages](https://github.com/IAmParadox27/jellyfin-plugin-pages) and
Custom Tabs. Their scripts may still load, but the features they add to
existing pages won't appear.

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
- **Public proxied routes:** `public: true` on a `Forward` route also
  forwards requests without a Jellyswarrm token, such as a browser loading a
  script ([web-extensions](../plugins/web-extensions/src/main.rs)).
- **Web injections:** HTML added before `</head>` or `</body>` of the web
  client's `index.html` (`Manifest::inject`).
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

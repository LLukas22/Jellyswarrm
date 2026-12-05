# Plugins

Plugins are WebAssembly components loaded at startup. They add support for
Jellyfin plugin features that need extra routing or ID translation. A plugin
that isn't loaded or configured adds nothing; its requests take normal routing.

The Docker image ships:

| Plugin | Config | What it does |
| --- | --- | --- |
| `trickplay` | none | Seek bar previews |
| `intro-skipper` | none | Skip intro/outro buttons (Jellyfin media segments) |
| `kodi-sync-queue` | none | Incremental sync for Jellyfin for Kodi |
| `moonfin` | `[plugins.moonfin]` | Moonfin's Seerr integration |
| `web-extensions` | `[plugins.web-extensions]` | Web UI additions from a backend's plugins (Media Bar, JavaScript Injector, …) |

Plugins that only translate (Trickplay, Intro Skipper, KodiSyncQueue) need the
matching Jellyfin plugin installed on the backends.

## Installing

Jellyswarrm loads every `*.wasm` from `plugins/` next to the executable, then
from `<data>/plugins` (same name replaces a shipped plugin). Override with
`plugin_dirs`. The file name without `.wasm` is the plugin ID. You can also
install from a GitHub release or `.wasm` URL in the admin UI's **Plugins**
tab, which also shows status and lets you disable plugins. All changes apply
after a restart.

Each plugin reads `[plugins.<id>]` (env: `JELLYSWARRM_PLUGINS__<ID>__<KEY>`).
Two keys are for Jellyswarrm itself:

- `enabled` (default `true`)
- `allowed_hosts`: hosts the plugin may call over HTTP (default: hosts of its
  `*_url` settings)

## Moonfin

```toml
[plugins.moonfin]
seerr_url = "http://seerr:5055"
seerr_display_name = "Seerr"  # optional
```

Serves `/Moonfin/Ping`, `/Moonfin/Discovery` and `/Moonfin/Seerr/*`. Seerr
must use Jellyswarrm as its Jellyfin server. Users sign in to Seerr from
Moonfin; their sessions are stored encrypted per user.

## Web client extensions

```toml
[plugins.web-extensions]
source_url = "http://jellyfin-main:8096"  # your highest-priority server
ignore = ["JavaScriptInjector"]           # optional
```

Copies the scripts and styles that backend's plugins add to its web client
into Jellyswarrm's, and forwards the paths they load from. Read at startup.
Plugins that patch the web client's code (e.g. Home Screen Sections) won't
work.

## Writing a plugin

Implement the WIT world in [`wit/jellyswarrm-plugin.wit`](../wit/jellyswarrm-plugin.wit)
for `wasm32-wasip2`. In Rust, use [`plugins/sdk`](../plugins/sdk/src/lib.rs);
[`plugins/hello`](../plugins/hello/src/main.rs) shows the whole interface.
Build with `just plugins`; test with `jellyswarrm_wasm_host::testing::Harness`
(see [`crates/jellyswarrm-wasm-host/tests`](../crates/jellyswarrm-wasm-host/tests)).
To ship a plugin in the image, add it to `plugins/bundled`.

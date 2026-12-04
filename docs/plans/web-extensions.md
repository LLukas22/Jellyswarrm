# Plan: forward backend web client extensions (#244)

Status: implemented, 2026-12-02.

## Problem

Jellyfin "UI plugins" change the web client a backend serves. Jellyswarrm
serves its own embedded jellyfin-web (stock 12.4), so these changes never reach
the browser.

## How Jellyfin UI plugins inject

| Plugin | How | What lands in the page |
| --- | --- | --- |
| [Media Bar Enhanced](https://github.com/CodeDevMLH/jellyfin-plugin-media-bar-enhanced) (the #244 request) | Writes `web/index.html` on disk, or File Transformation as a fallback | `<script src="../MediaBarEnhanced/Resources/mediaBarEnhanced.js" defer>` before `</body>` and a `<link rel="stylesheet" href="../MediaBarEnhanced/Resources/mediaBarEnhanced.css">` before `</head>` |
| [JavaScript Injector](https://github.com/n00bcodr/Jellyfin-JavaScript-Injector) | Disk or File Transformation | A block between `<!-- BEGIN JavaScript Injector Plugin -->` / `<!-- END … -->`: `<script src="../JavaScriptInjector/public.js">` plus an inline script that fetches `private.js` with the user's token |
| [Jellyfin Enhanced](https://github.com/n00bcodr/Jellyfin-Enhanced) | ASP.NET middleware that rewrites `index.html` responses | Script and style tags under `../JellyfinEnhanced/…` |
| [File Transformation](https://github.com/IAmParadox27/jellyfin-plugin-file-transformation) | Middleware that lets other plugins rewrite any web file by name regex | Whatever those plugins write |
| [Home Screen Sections](https://github.com/IAmParadox27/jellyfin-plugin-home-sections), [Plugin Pages](https://github.com/IAmParadox27/jellyfin-plugin-pages) | File Transformation on `index.html` and on minified jellyfin-web chunks (`home-html.*.chunk.js`), using variable names hard-coded per Jellyfin version | Tags in `index.html`, plus patched bundle code |

Two kinds:

1. **`index.html` injections** (most plugins): extra `<script>`, `<link>` and
   `<style>` elements. Their files and APIs live under the plugin's own root on
   the backend (`/MediaBarEnhanced/…`), are loaded relative to `/web/`
   (`../X/…` → `/X/…`), and the scripts otherwise call the normal Jellyfin
   API. These can be forwarded.
2. **Bundle patches** (Home Screen Sections, Plugin Pages, Custom Tabs): they
   rewrite jellyfin-web's minified chunks for one exact web version. They don't
   fit Jellyswarrm's own web build and are **out of scope**; their
   `index.html` part alone may load but won't work fully.

## What breaks today

- The injected tags aren't in Jellyswarrm's `index.html`.
- A `<script src>` or `<link href>` load carries no token. The catch-all only
  forwards tokenless requests on the public allowlist, so
  `/MediaBarEnhanced/Resources/*.js` gets a 404.
- Authenticated plugin API calls (`/MediaBarEnhanced/Config`,
  `/JellyfinEnhanced/…`) already reach a backend through the catch-all: the
  user's highest-priority server.

## Proposal: a bundled `web-extensions` plugin

```toml
[plugins.web-extensions]
source_url = "http://jellyfin-main:8096"   # the backend whose web client to mirror
# ignore = ["JavaScriptInjector"]         # optional: plugin roots to leave out
```

At startup (`describe`) the plugin:

1. Fetches `<source_url>/web/index.html`. It's allowed to: the host comes from
   `source_url`.
2. Extracts the injected elements, meaning the `<script>`, `<link>`, `<style>`
   and comment-delimited blocks that are not jellyfin-web's own. "Own" means a
   relative reference into `/web/` (bundles, CSS, manifest). Injections
   reference `../X/`, `/X/` or a full URL, or are inline.
3. Derives the plugin roots they load from (`/MediaBarEnhanced`,
   `/JavaScriptInjector`, …), minus core roots.
4. Returns a manifest with:
   - **web injections:** the elements, each placed before `</head>` or
     `</body>` as on the backend;
   - **proxied routes:** `GET|POST|PUT|DELETE /{root}/{*path}` with
     `Forward`, marked **public** so tokenless loads of scripts, styles and
     images pass the gate.

Not configured, or the source unreachable at startup: nothing is injected and
it's logged. Restart to pick up plugins added on the backend, like every other
plugin change.

The admin Plugins tab already lists proxied routes; it gains a "Web client"
section listing each forwarded tag. So you can see what was detected.

### Plugin interface additions (`jellyswarrm:plugin@0.2.0`)

Both are declarative manifest fields; there are no new exports or host calls.

```wit
enum web-location { head, body }
record web-injection { location: web-location, html: string }
record manifest { …, web-injections: list<web-injection> }
record proxied-route { …, public: bool }   // forward without a Jellyswarrm token
```

- **Core:** `index_handler` inserts every loaded plugin's injections into the
  embedded `index.html` (before the closing tag, in plugin order). It does
  this once at startup and caches the result.
- **Core:** `public` routes skip the token gate. They can't claim core roots,
  which the existing clash check covers. A backend still applies its own auth,
  so a tokenless request gets exactly what the backend would give it.
- `public` is limited to `Forward`.

### Routing caveat

`Forward` without item IDs sends authenticated requests to the user's
highest-priority server, and tokenless ones to the overall highest-priority
server. `source_url` should therefore be that server, which is the #244 setup.
Pinning a root to one server is a possible later step (`Behavior::ForwardTo`).

## Alternative considered: a core feature

The same logic directly in the proxy (`[web_extensions] source = "<server>"`)
would know the backends without `source_url`, and could pin routes to the
source server. Rejected for now: the plugin version keeps
web-client-mirroring out of the core, and the two manifest fields are useful to
any plugin that wants to add UI.

## Steps

1. WIT, host and SDK: `web-injections` and `public`. Bump to 0.2.0 and update
   the bundled plugins.
2. Core: inject into the served `index.html`; let public routes through the gate.
3. `plugins/web-extensions`: fetch, extract and manifest. Unit-test the
   extractor on real `index.html` samples (stock, Media Bar, JS Injector,
   Jellyfin Enhanced).
4. Admin Plugins tab: a "Web client" section.
5. Tests: harness test with a wiremock backend; proxy test checking that
   `index.html` contains the tags and that a tokenless `/MediaBarEnhanced/…`
   reaches the backend.
6. Docs: `docs/plugins.md` (Web extensions, what works and what doesn't).

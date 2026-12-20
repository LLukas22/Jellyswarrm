# Abyss theme, Spotlight banner and plugin features: plan

Written 2026-12-20. Step 1 is done on `feat/abyss-theme` (2.3.0); steps 2 and 3 are still to do.

## Why this lives in the proxy

The proxy does not forward the Jellyfin web client. It serves its own embedded `jellyfin-web`
(built in the `Dockerfile` from the `ui/` submodule, with `patches/jellyfin-web/*.patch` applied in order),
so anything that works by changing the server's `index.html` is invisible through the proxy. That covers
the Jellyfin Enhanced plugin, the Media Bar plugin and the Abyss Spotlight installer.
The way to customise is a numbered patch in `patches/jellyfin-web/`, as for "TV cinema" (2.2.0).

## Decisions (maintainer, 2026-12-20)

- Abyss is the **default** theme and must work on TV (the LG webOS app, which runs the web client),
  phone and desktop. "TV cinema" stays selectable.
- Fonts are loaded from the internet (Google Fonts, jsDelivr), in the theme and in Spotlight: no vendoring.
- Frosted glass (`backdrop-filter`) stays as upstream, on TVs too.
- Plugin features to rebuild as client patches: quality badges on posters, automatic intro/outro skipping,
  subtitle styling, bookmarks in the player, spoiler-free mode.

## 1. Abyss theme: done (patch 0003)

What it contains and how to update it: see "Fork features" in `CLAUDE.md`. Checked on 2026-12-20 against the
live proxy (Jellyfin 12.4) with the patched client served locally, in TV (1920x1080, `layout-tv`), phone
(390x844), landscape phone (844x390) and desktop (1440x900): home, movie details, movies library, the "more"
menu and the header/tabs with the remote (arrow keys). Not yet seen on the real webOS TV.

## 2. Spotlight banner (next, patch 0004)

Source: `scripts/spotlight/` of abyss-jellyfin (`spotlight.html`, `spotlight.css`, `spotlight-loader.js`,
version 1.2.3 at commit `bd6362a`). It is an iframe in the home tab that reads `jellyfin_credentials` from
`localStorage` and calls `/Users/{id}/Items/Resume` and `/Users/{id}/Items` (latest movies and series): the
proxy serves these as they are (the token alone identifies the caller).

- Bundle the three files in the client (`src/`) and load the loader from `src/index.html`.
- Keep the Google Fonts link (decision above). Remove the update check against `api.github.com`
  (it tells admins to re-run the upstream installer, which does not apply here).
- Do **not** take `home-html.chunk.js`: it forces every theme setting to "dark" by wrapping `localStorage.setItem`.
- The loader has its own remote-control navigation between the iframe and the page: test it on the webOS TV.
  If it is unreliable, rebuild the banner as a component of the home page instead of an iframe.

## 3. Plugin features (after Spotlight, one patch each)

Jellyfin Enhanced cannot be used through the proxy (it loads from the server and several features need the
plugin's own server API). Rebuild in the client, with data Jellyfin already returns:

- quality badges on posters (resolution, HDR / Dolby Vision, audio) from `MediaStreams`;
- automatic intro / outro skipping from Jellyfin's media segments;
- subtitle styling (font, size, color, background, outline);
- bookmarks in the player;
- spoiler-free mode (hide episode titles, overviews and thumbnails until watched).

Seerr requests are out of scope for now. "Media Bar": not needed, Spotlight covers it.

## Checks for every step

- `bash scripts/check-ui-patches.sh` (patches apply in order); CI job `web` builds the patched client.
- Look at it in the four layouts, in "Abyss" and in "TV cinema".
- Release: PR with a minor version bump; the image bump in `openmediavault-k8s-manifests` is a separate, manual step.

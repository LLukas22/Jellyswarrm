# Abyss theme, Spotlight banner and plugin features: plan

Started 2026-12-20. Steps 1–3 are done (theme in 2.3.0, quality badges in 2.4.x, Spotlight banner built into the page in 2.5.0); step 4 is still to do.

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
- Quality badges and Spotlight ship together with the theme in **one deployed version, 2.4.0** (2.3.0, the
  theme alone, was published but never deployed).
- **No brand logos** (Dolby, DTS); since 2.4.1 the badges are text pills, styled like Spotlight's.
- Plugin features to rebuild as client patches: quality badges (done), automatic intro/outro skipping,
  subtitle styling, bookmarks in the player, spoiler-free mode.

## 1. Abyss theme: done (2.3.0, patch 0003)

## 2. Quality badges: done (2.4.0, patch 0004)

On posters and, a bit larger, on the item page above the Video / Audio / Subtitles rows. How it works: "Fork features"
in `CLAUDE.md`. 2.4.1, after the maintainer saw 2.4.0 on the TV: text pills like Spotlight's (the icons were too big and
unreadable there).

## 3. Spotlight banner: done (2.5.0, patch 0005)

2.4.0 bundled the Abyss Spotlight add-on in an iframe; on the LG webOS TV the remote could not move through it, even
with 2.4.1's key forwarding. 2.5.0 rebuilt the banner in the page (`homeSpotlight.ts`), same look, plain buttons that
Jellyfin's own TV navigation reaches, and a static home background (a tiny backdrop stretched: soft, no blur filter).
Details in `CLAUDE.md`. 2.5.1: the carousel turns on TVs. 2.7.0: the theme is renamed "Aurora" (id still
`abyss`) with its own amber-streak background; the banner can sit in a box as wide as the rows and slides right to
left; banner, style and background are settings in Settings > Display, only with Aurora. 2.6.0: the home background follows the banner again (still
the light, stretched tiny image) and the TV focus is Apple TV-like (no rings).

## 4. Remaining plugin features (next, one patch each)

Jellyfin Enhanced cannot be used through the proxy (it loads from the server and several features need the
plugin's own server API). Rebuild in the client, with data Jellyfin already returns:

- automatic intro / outro skipping from Jellyfin's media segments;
- subtitle styling (font, size, color, background, outline);
- bookmarks in the player;
- spoiler-free mode (hide episode titles, overviews and thumbnails until watched).

Seerr requests are out of scope for now. "Media Bar": not needed, Spotlight covers it.

## Checks for every step

- `bash scripts/check-ui-patches.sh` (patches apply in order); CI job `web` builds the patched client.
- Look at it in the four layouts (TV 1920x1080 with arrow keys, phone, landscape phone, desktop), in "Abyss" and
  in "TV cinema", against a live proxy (`~/tools/playwright` on the maintainer's Mac has the scripts).
- Release: PR with a minor version bump; then the image bump in `openmediavault-k8s-manifests`.

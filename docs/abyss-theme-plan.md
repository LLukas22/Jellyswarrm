# Abyss theme and plugin-style customisations: plan

Status: plan only, nothing implemented yet. Written 2026-12-20 to continue development on another machine.

## Why this lives in the proxy

The proxy does not forward the Jellyfin web client. It serves its own embedded `jellyfin-web`
(built in the `Dockerfile` from the `ui/` submodule, with `patches/jellyfin-web/*.patch` applied in order),
so anything that works by changing the server's `index.html` is invisible through the proxy. That covers
the Jellyfin Enhanced plugin, the Media Bar plugin and the Abyss Spotlight installer.

Only the Custom CSS reaches clients, via `GET /Branding/Configuration`
(`crates/jellyswarrm-proxy/src/http/branding.rs`): the proxy takes it from the highest-priority healthy server.
The local Jellyfin (Texd86, 12.4.0) has no plugin of those kinds and an empty `CustomCss`.

The way to customise is the one used for "TV cinema" (2.2.0): a numbered patch in `patches/jellyfin-web/`.

## Reference

- Theme: https://github.com/AumGupta/abyss-jellyfin (MIT). Main file `abyss.css`; optional `styles/abyss-lite.css`.
  Needs the Dark base theme. Tested by its author on Jellyfin 12.1.x and 10.11.x.
- Spotlight (home banner): not a plugin. Files `spotlight.html`, `spotlight.css`, `spotlight-loader.js` in
  `scripts/spotlight/` of the abyss repo, loaded by `<script src="ui/spotlight-loader.js" data-abyss-spotlight></script>`
  before `</body>` of `index.html`.
- Jellyfin Enhanced (n00bcodr/Jellyfin-Enhanced): has a Jellyfin 12 build (12.19, targetAbi 12.0), but loads through the server.
  `abyss-je.css` is pinned to v11.3.0.0, probably stale.
- "Media Bar Enhanced": repo not found. The closest, IAmParadox27/jellyfin-plugin-media-bar, targets 10.10.7 and
  needs File Transformation. Not recommended.

## Steps

1. Branch `feat/abyss-theme`; new patch `patches/jellyfin-web/0003-abyss-theme.patch`.
   - Add "Abyss" as a selectable theme next to "TV cinema" (see `0002`: `src/themes/index.ts`, `styles.d.ts`,
     `src/themes/<name>/index.ts` and `theme.scss`). Do not change the default.
   - Bring the CSS into the client instead of importing it from jsDelivr, so it works offline and needs no CDN.
     Check that the SCSS/CSS builds with the webpack setup of `ui/`.
2. Optional, same branch or a follow-up: the Spotlight banner as patch `0004`
   (the three files under `src/` plus the script tag in `src/index.html`).
3. Decide later which plugin features are worth reimplementing as client patches. Jellyfin Enhanced itself cannot be ported as is.

## Checks

- `bash scripts/check-ui-patches.sh` (patches apply in order); CI job `web` builds the patched client.
- Look at it on phone, landscape phone and desktop widths, in the Abyss theme and in "TV cinema".
- Release: PR, version bump in `Cargo.toml` (minor), tag; the image bump in `openmediavault-k8s-manifests` is a separate, manual step.

## Open decision

Abyss as an extra choice (recommended: "TV cinema" targets TVs, Abyss phone and desktop) or as the new default.

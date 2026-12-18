# Make Redirect use hybrid HLS delivery

> **Status: implemented** on `feat/hybrid-redirect-hls`. Deviations from the plan below:
>
> - **Credentials.** Direct segment links reuse the backend token that Redirect already puts in its `307` `Location`. No new credential is exposed, but no scoped or short-lived credential is used either.
> - **No HTTPS requirement.** Direct links are allowed for any backend scheme. This matches the reach Redirect already assumes. Requiring HTTPS would silently move all HLS bytes for plain-HTTP LAN backends onto the proxy.
> - **Classification.** Only `stream`, `stream.<container>` and non-HLS `universal` are progressive. Everything else in Redirect mode, including subtitles and attachments, is proxied rather than redirected. Ambiguous `universal?TranscodingProtocol=hls` is fetched once and classified by content type, so no dedicated proxy-only route was needed.
> - **Bandwidth.** Bytes proxied for Redirect servers are not metered. Their speed stays report-based, so the two signals never mix.
> - **Not done.** Streaming-client redirect hardening (§4) and live validation with Apple's Media Stream Validator and real devices (§5).

This is an implementation plan. Keep the two existing server settings, `Redirect` and `Proxy`. On upgrade, every existing `Redirect` server gets hybrid delivery automatically. Keep the database values, API, configuration keys and defaults unchanged. Apply the policy to all players without user-agent detection.

The goal is to keep large media transfers off Jellyswarrm where possible while avoiding player-visible HLS redirects. [Apple’s HLS authoring specification](https://developer.apple.com/streaming/hls-authoring-specification-for-apple-devices.html) covers media redirects in §8.18, playlist gzip in §10.1 and MIME types in §10.4. Serving every playlist through Jellyswarrm also avoids relying on the player’s choice of base URL after a redirect.

## Delivery contract

| Resource | Redirect after upgrade | Proxy |
| --- | --- | --- |
| Known progressive video or audio file | Existing 307 with backend credentials | Stream bytes |
| Master, media, live, audio and subtitle playlists | Fetch, rewrite and return 200 | Same |
| Eligible media segments and initialization files | Write absolute Jellyfin URLs into the playlist | Write Jellyswarrm URLs |
| Keys, subtitles and ambiguous same-origin references | Write Jellyswarrm URLs and proxy requests | Same |
| HLS bytes requested from Jellyswarrm, including older links | Stream 200 or 206, never issue a 307 | Same |
| File and download endpoints | Keep current proxy behavior | Same |

For example, the player fetches `/Videos/<virtual>/master.m3u8` and then `/Videos/<virtual>/main.m3u8` from Jellyswarrm. The media playlist lists `https://media.example/jellyfin/Videos/<backend>/hls1/main/0.ts?…`. The player requests those bytes from Jellyfin in one hop. Jellyswarrm never receives a request for that segment.

## 1. Lock down the HTTP contract first

Paths below are relative to [the proxy source](../crates/jellyswarrm-proxy/src/).

- In `http_tests/pipeline/media_paths.rs`, change the HLS player to disable automatic redirects. Today the test follows redirects and expects the backend origin for every Redirect response. Assert the origin and status **at each hop**. Both playlists must stay on Jellyswarrm. Only eligible Redirect segments should reach Jellyfin directly. Use a TLS fixture for the direct case and a plain HTTP fixture for fallback. Send no Jellyswarrm authorization header to the backend.
- Exercise movies, episodes and audio across normal and merged libraries. Preserve the existing progressive 307, byte-range, owner selection and foreign-viewer assertions. In `http_tests/pipeline/regressions/streaming_routing.rs`, separate any expectations shared by progressive files and playlists.
- In `http_tests/hls.rs`, add live reloads, alternate renditions, keys, fMP4 maps, byte ranges, stale segment links and extensionless HLS. Verify both modes with raw response bytes and automatic decompression disabled.

## 2. Choose delivery after authorization

- In `application/playback/resources.rs`, pass a typed resource classification from `get_stream` and `get_video_resource` to `forward_media_request`. Keep target resolution, session ownership and request building in their current order. Replace the unconditional Redirect branch with a decision based on mode and resource kind. Use `delivery::redirect` only for known progressive requests in Redirect mode.
- In `http/client_routes/mod.rs`, audit the video wildcard and explicit audio routes. Ensure each rewritten proxy path reaches an authorized handler, including audio keys, initialization files and subtitle playlists. Avoid a general-purpose URL forwarding endpoint.
- Route ambiguous endpoints such as `/Audio/{id}/universal` through the streaming client once. Classify the response by content type using `upstream/hls.rs`. Stream non-playlist bytes from that same response. Avoid a probe followed by a second request, which could start two transcodes. Preserve redirects for confirmed progressive streams. Update the existing universal redirect test in `application/playback/resources.rs` to cover both cases.
- If an HLS reference looks like a progressive endpoint, carry its proxy-only intent through a dedicated internal route or authenticated session binding. A filename alone cannot distinguish an MP4 initialization file from a direct-play movie.

## 3. Rewrite each playlist reference by role

- In `upstream/hls.rs`, extend `HlsContext` with the delivery policy and selected backend authorization needed for direct links. Extend `rewrite` to distinguish a variant URI following `EXT-X-STREAM-INF` from a segment following `EXTINF`. Preserve intervening tags, comments, whitespace, query escaping and byte ranges.
- Keep `EXT-X-MEDIA`, `EXT-X-I-FRAME-STREAM-INF`, `EXT-X-RENDITION-REPORT`, `EXT-X-KEY` and `EXT-X-SESSION-KEY` on the existing proxy translation path for same-origin HTTP resources. Treat `EXT-X-MAP`, media segments, `EXT-X-PART` and known part/map preload hints as direct candidates. Keep subtitle data and unknown roles proxied. Preserve non-HTTP schemes such as `skd:`.
- In `translation/url_processor.rs`, retain `server_to_client_hls_url` for proxy links, including virtual IDs, URL prefixes, live bindings and proxy credentials. Build direct URLs from the original backend reference **before** virtual ID translation. Resolve against the final trusted playlist URL. Keep backend paths, source IDs, session IDs, track selections and opaque parameters.
- In `upstream/delivery.rs`, extract credential handling from `redirect` into a shared URL helper for ordinary Jellyfin URLs. Direct eligibility requires the selected backend’s exact HTTPS origin, configured path prefix, a recognized media path and usable authorization. Reject userinfo and path-prefix lookalikes. Never copy the proxy token to the backend. Never append credentials to a third-party URL. Preserve externally signed URLs byte-for-byte where already supported. Do not modify a signature by reserializing its query.
- **Credential decision before release.** Prefer scoped or signed URLs accepted by the backend. Standard Jellyfin deployments may only accept a reusable backend token. Reusing the existing Redirect credential policy would put that token in every segment URL. Explicitly review that exposure before enabling it. Otherwise proxy those segments. Keep playlists private and uncached, redact credentials from logs and never treat a Jellyswarrm-only signature as a Jellyfin credential.

## 4. Serve playlists and fallback bytes correctly

- In `upstream/delivery.rs`, retain identity encoding upstream, playlist size and timeout limits, and removal of range and conditional headers for known playlists. Keep media ranges intact. In `startup/bootstrap.rs`, review the streaming client’s redirect handling. Restrict HLS upstream hops to trusted destinations and fail closed on unexpected redirects instead of passing a 3xx or backend Location to the player. Preserve existing non-HLS behavior.
- Capture the original client’s `Accept-Encoding` before upstream request construction. In `upstream/hls.rs` and `http/client_routes/mod.rs`, gzip rewritten playlists when accepted, honor `gzip;q=0`, merge `Vary: Accept-Encoding`, set `application/vnd.apple.mpegurl` and keep HEAD bodyless. Use a byte body for encoded playlists. Move `flate2` from dev dependencies in `crates/jellyswarrm-proxy/Cargo.toml` if using it directly. Never compress media segments.
- In `bandwidth/redirect.rs` and `bandwidth/mod.rs`, verify that proxied fallback bytes and report-based estimates are never counted twice. Playlist requests alone must not mark direct media as proxied. Test a session that uses both paths.

## 5. Rollout and acceptance

- Update `docs/config.md`, `docs/ui.md`, `crates/jellyswarrm-proxy/DATA_FLOW.md` and the admin templates `ui/templates/admin/{servers,server_list}.html`. Keep the submitted value `Redirect`. Explain that playlists stay on Jellyswarrm, direct segments require a client-reachable backend and fallback increases proxy bandwidth. Correct the documented preconfigured default to Proxy. The add-server form currently selects Redirect.
- Run `cargo test --locked -p jellyswarrm-proxy`. Require zero client-visible HLS redirects in controlled fixtures, correct origin and credentials per hop, gzip round trips, seeking via 206 and unchanged Proxy routing. Test an upstream redirect, an external CDN, a server URL prefix and two backends with overlapping item IDs.
- Validate a real Jellyfin VOD and live stream with Apple’s Media Streaming Validator and AVPlayer on iOS or tvOS. Exercise start, seek, track switching, live refresh and resume. Check actual backend and CDN responses for redirects, TLS, browser CORS and range support. Direct requests bypass Jellyswarrm, so it cannot enforce those responses. Validate generated playlist tags and codecs separately.
- Roll out to one reachable HTTPS backend first. Compare proxy byte counts with backend logs and check for 401/403 errors. Set that server to Proxy if clients cannot reach it. Restoring legacy HLS redirects would require rolling back the release.

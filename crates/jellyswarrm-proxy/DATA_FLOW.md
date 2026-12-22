# How Jellyswarrm serves media requests

Jellyswarrm builds a **local catalog for each viewer** from the Jellyfin
servers they can access. One scan can answer many different requests. Once
a TV library is indexed, listing seasons, browsing episodes and finding
the next episode can all use the same local data.

Jellyfin still owns the media files, playback negotiation and saved changes.
The proxy uses the IDs established during indexing to route those operations
to the right server.

```mermaid
flowchart TD
    Servers[Authorized Jellyfin servers] --> Scan[Scan visible libraries and directories]
    Scan --> Merge[Translate IDs and group copies]
    Merge --> Index[Local catalog for this viewer]
    Client[Client request] --> Access[Authenticate and check access]
    Access -->|Catalog read| Read{Does the index cover the request?}
    Index --> Read
    Read -->|Yes| Page[Select and render the requested results]
    Read -->|Missing data| Fetch[Reuse a saved response or query Jellyfin]
    Fetch -->|Complete inventory| Merge
    Fetch -->|Requested results| Reply[Client response]
    Page --> Reply
    Access -->|Playback or write| Owner[Route to the authorized owner]
    Owner --> Reply
```

## 1. Build the index

After the first health check, the [preload worker](src/application/catalog/preload.rs)
prepares the catalog for each mapped viewer. A client can browse before the
worker finishes. Both paths use the same [catalog read](src/application/catalog/read.rs)
and can share a [build](src/application/catalog/build.rs) already in progress.

1. **Establish access.** The worker reuses active backend sessions or signs in
   with saved mappings. It can prepare a catalog before the viewer logs in.
   Each backend account determines which folders and items that viewer can see.
2. **Discover libraries.** The proxy reads the viewer's folders and resolves
   [library groups](src/application/catalog/library_root.rs). A compatible
   manual assignment takes precedence over automatic grouping. A library
   with one source keeps that owner.
3. **Scan the contents.** The proxy pages through recursive item listings
   and separate directories for people, artists, album artists, genres,
   studios and years. It also prepares library-specific listings, including
   seasons and episodes for TV and albums and tracks for music.
4. **Publish the result.** The proxy [translates and reconciles identities](src/application/catalog/media_reconciliation.rs)
   before indexing. When several copies become one visible title, the proxy
   keeps the member IDs needed to select a particular copy later.

A scan of an account's whole library also records which items that server has
for the [admin statistics](src/statistics/mod.rs), before copies are grouped.

The local catalog consists of **complete listings and their indexes**.
The [item store](../jellyswarrm-catalog/src/item_store.rs) holds translated
metadata. The [index](../jellyswarrm-catalog/src/search.rs) points into a listing
by ID, searchable name and parent relationship. A series lookup can go
straight to its children without scanning every title.

Devices signed in as the same viewer can share listings. Different viewers
can [share item metadata](../jellyswarrm-catalog/src/shared_records.rs) while
keeping separate visibility, progress, favorites and counts. The proxy adds
the caller's token to delivery URLs when it serves the response.

## 2. Answer a read

At [login](src/application/accounts.rs), the client receives a proxy token.
On later requests the proxy [resolves the token or API key](src/application/request/collect/mod.rs)
to a viewer and their available backend accounts. A client-visible item ID
alone never grants access.

For a catalog read, the proxy checks whether a cached listing covers the
requested library, item types, fields, filters and grouping rules. It can reuse a saved page for an
identical request or [derive a new result](src/application/catalog/read/index.rs)
from a broader inventory. Filtering, grouping and sorting happen before
pagination. Only the requested page needs to be rendered.

| Client request | How the proxy answers it locally |
|---|---|
| `/UserViews`, `/Library/MediaFolders` | Page through the viewer's grouped library roots. |
| `/Items`, `/Items/Counts`, `/Trailers` | Search, filter or count visible rows. An `Ids` batch checks each ID, fetches missing items from their owners and restores request order. |
| `/Shows/{id}/Seasons`, `/Shows/{id}/Episodes`, album tracks | Follow the [indexed parent links](../jellyswarrm-catalog/src/search/relations.rs) and order children by season, episode, disc or track. |
| `/Items/Latest`, `/Shows/Upcoming` | Latest uses creation dates and can group by show or album. Upcoming uses episode premiere dates starting at midnight UTC yesterday. |
| `/UserItems/{id}/UserData`, `/UserItems/Resume`, `/Shows/NextUp` | Use current viewer progress. Rewatching, ambiguous episode history and requests to exclude active sessions need Jellyfin. |
| `/Search/Hints` and named directory lookups | Combine enabled directories and media before paging. A [named lookup](src/application/catalog/read/index.rs) needs one exact match before server labels are added. |
| `/Items/Filters`, `/Items/Filters2` | Derive options from covered rows. Filters2 needs translated genre IDs and stream languages. The default preload omits streams, so this often needs a backend response. |

### When the index cannot answer

The proxy preserves the original client request. A missing field, an
unsupported option or an incomplete inventory can require a different
source of data. A missing index entry alone cannot establish that a library is empty.

- **Catalog queries** can reuse an existing query snapshot or read the
  authorized servers and combine their results. A complete recursive
  listing can become a new index. A bounded home row, search result or
  partial scan cannot establish what else exists in the library.
- **Home feeds** use the local index first where supported. For a limited
  Continue Watching, Next Up or recommended programs request without a
  total count, each backend supplies at most the offset plus the limit in
  one request. With merged versions, the proxy then asks the other servers
  about the known copies of the listed titles and shows. Those lookups are
  skipped for a feed limited to one library or series. After five seconds
  the reader gets the previous result, or a page of the sources that have
  answered. Late answers are kept for the next read, and partial results are
  not cached. Counted queries still need the complete result.
- **Item details and ancestors** always come from the owner. Jellyfin
  returns its full DTO for `/Items/{id}` whatever `Fields` asks for, and
  translates physical folders into library roots that a listing never contains.
  The [detail workflow](src/application/details/mod.rs) reconciles versions.
- **Backend-defined results** such as recommendations, playlist order,
  collection membership and grouping options come from Jellyfin. The
  [forwarding workflow](src/application/forwarding.rs) can reuse eligible
  responses for up to 30 seconds. Filter and detail documents have a
  separate cache of up to five minutes. Access and translation still run.
- **Other forwarded requests** normally go to one authorized server.
  The [request builder](src/application/request/builder.rs) replaces virtual
  IDs and proxy credentials with the selected server's IDs and credentials.
  The proxy translates the response back for the client.

## 3. Play media and save changes

Consider a film with copies on two servers. The viewer sees one title in
the catalog. The next requests have different destinations.

| Action | Destination and effect |
|---|---|
| Open Continue Watching | The index supplies the title and progress when current. The proxy remembers which copy supplied that progress. |
| Start or resume playback | GET or POST `/Items/{id}/PlaybackInfo` goes to the [selected server](src/application/playback/negotiation/mod.rs). An explicit source wins, then a matching resume position, then episode continuity where applicable. The proxy records the returned source and session IDs. |
| Fetch the stream | [Delivery](src/application/playback/resources.rs) follows the selected source and session. Redirect mode sends progressive playback and downloads to Jellyfin with a 307. [HLS](src/upstream/hls.rs) serves playlists with direct segment URLs and no media relay fallback. Proxy mode streams the bytes through Jellyswarrm. |
| Report progress or stop | `/Sessions/Playing`, `/Sessions/Playing/Progress` and `/Sessions/Playing/Stopped` go to the server playing the copy. A successful report advances the viewer's progress revision. |
| Mark the merged film watched or unwatched | The proxy applies the change to every authorized copy. A request targeting an individual member changes only that copy. |

Remote control stays inside Jellyswarrm. For example, `POST /Sessions/{id}/Playing`
asks another connected client to play an item. The [session workflow](src/application/client_sessions/mod.rs)
checks access, device capabilities and SyncPlay rules, then queues a
WebSocket message. The receiving client starts its own playback request.

## 4. Keep the index current

| What changed | What happens next |
|---|---|
| Progress, favorite or rating | The viewer's user-data revision advances. A browse page can refresh just its user data. Reads whose membership or order depends on progress need current data. |
| Library contents or server connection | [Backend events and change checks](src/application/catalog/changes/mod.rs) mark affected listings due for verification. The proxy can reuse unchanged sources and rescan changed ones. |
| Account mapping or server availability | The worker revisits the viewer's sources. An inventory built for a different set of accounts cannot satisfy the new request. |
| Restart | Eligible [disk snapshots](src/application/catalog/disk_cache.rs) can serve their saved listings while the worker rebuilds the in-memory indexes. |

A saved listing can still answer its original query while it refreshes,
up to its maximum age. A home feed can likewise read an index that is due
for its background refresh and at most ten minutes old. Any other derived
result requires a fresh index.
A failed refresh leaves the previous complete listing intact.

See [catalog settings](../../docs/config.md) for memory, disk and refresh
limits. Setting `catalog_cache_size_mb` to `0` disables catalog caching and
automatic preloading.

## Trace a request

Start with the [route table](src/http/client_routes/mod.rs). Modern and
legacy listing routes share `catalog_read`. The `/Items/Counts` handler and the
[HTTP catch-all](src/http/forwarding.rs) name their operation, and
[`read.rs`](src/application/catalog/read.rs) tries the index before the
operation's own fallback. On a hit, the proxy returns JSON immediately.
On a miss, a listing's [plan](src/application/catalog/read/plan.rs) names the
snapshot that answers it and [`page.rs`](src/application/catalog/read/page.rs)
serves the page, building the snapshot first when there is none.
Conditional and ranged requests through the catch-all keep the backend's
status and headers.

The [index reads](src/application/catalog/read/index.rs) log
`Served page from catalog index` for derived pages and `Indexed item lookup`
for ID lookups at debug level.

The [HTTP tests](tests/http/pipeline/virtual_libraries.rs) load a catalog
from two mock servers and check which later requests reach them. Run them
with this command from the repository root.

```sh
cargo test -p jellyswarrm-proxy --lib http_tests::pipeline::virtual_libraries
```

For the module layout, see [Proxy architecture](ARCHITECTURE.md).

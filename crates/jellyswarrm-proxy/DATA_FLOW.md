# How Jellyswarrm serves media requests

Jellyswarrm keeps **one copy of every library** and builds a **local catalog
for each viewer** from the copies they can see. One scan serves all users with
the same access, and one catalog can answer many different requests. Once a TV
library is indexed, listing seasons, browsing episodes and finding the next
episode all use the same local data.

Jellyfin still owns the media files, playback negotiation and saved changes.
The proxy uses the IDs established during indexing to route those operations
to the right server.

```mermaid
flowchart TD
    Servers[Jellyfin servers] -->|one user per library, then only changes| Copies[One copy of every library]
    Copies -->|plus what the viewer has watched| Merge[Group copies of a title across servers]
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

Two steps lead to a viewer's catalog. The [indexer](src/indexer/mod.rs) reads
the servers, and [`prepare`](src/index/prepare.rs) builds each viewer's listings
from what it holds. The second step asks the servers for no items.

### Read each library once

1. **Find out who sees what.** One `GET /Users` returns every account's
   permissions. The [plan](src/indexer/plan.rs) puts accounts under the same
   restrictions, such as an age limit or blocked tags, into one group. 200 users
   without restrictions are one group. An unknown permission separates accounts
   rather than letting one see too much. If a server does not list its accounts,
   each is asked for its own permissions.
2. **Read.** One account of each group [reads](src/indexer/sync.rs) every library
   that somebody in the group can open, and the lists of people, artists, album
   artists, genres, studios and years. Groups that nobody used for a week wait
   until they are used again.
3. **Keep one copy.** The [copy](src/indexer/copy.rs) has translated IDs and no
   watched state. Copies that share an item store it once.
4. **Add the viewer.** For accounts in use, the indexer loads
   [what they have watched](src/indexer/account.rs), and adds it whenever items
   are read from a copy.

If nobody is signed in yet, the indexer signs in with a saved mapping, reads
everything once and signs out again. The copies also supply the
[admin statistics](src/statistics/mod.rs) with the items each server has.

### Build each viewer's listings

A [listing](src/index/build.rs) is built when a client asks for it. For viewers
who were here in the last ten minutes it is also built ahead of time, and again
after a change, as long as the cache has room.

1. **Discover libraries.** The proxy reads the viewer's folders and resolves
   [library groups](src/index/library_root.rs). A compatible
   manual assignment takes precedence over automatic grouping. A library
   with one source keeps that owner.
2. **Take the items.** [`fetch`](src/index/fetch.rs) reads them from the copies.
   Only what these [cannot answer](src/indexer/read.rs) goes to the servers.
3. **Publish the result.** The proxy [reconciles identities](src/index/media_reconciliation.rs)
   before indexing. When several copies become one visible title, the proxy
   keeps the member IDs needed to select a particular copy later. The title has
   the [same ID for every viewer](src/media/storage/inventory.rs), also for those
   who may only use some of its copies. The database holds it once, and for each
   viewer only which lists of items apply to them.

The local catalog consists of **complete listings and their indexes**.
The [item store](../jellyswarrm-catalog/src/item_store.rs) holds translated
metadata. The [index](../jellyswarrm-catalog/src/search.rs) points into a listing
by ID, searchable name and parent relationship. A series lookup can go
straight to its children without scanning every title.

Devices signed in as the same viewer share listings. Different viewers share
the stored items and keep separate visibility, progress, favorites and counts.
The proxy adds the caller's token to delivery URLs when it serves the response.

## 2. Answer a read

At [login](src/handlers/accounts.rs), the client receives a proxy token.
On later requests the proxy [resolves the token or API key](src/request/caller.rs)
to a viewer and their available backend accounts. A client-visible item ID
alone never grants access.

For a catalog read, the proxy checks whether a cached listing covers the
requested library, item types, fields, filters and grouping rules. It can reuse a saved page for an
identical request or [derive a new result](src/index/read/index.rs)
from a broader inventory. Filtering, grouping and sorting happen before
pagination. Only the requested page needs to be rendered.

| Client request | How the proxy answers it locally |
|---|---|
| `/UserViews`, `/Library/MediaFolders` | Page through the viewer's grouped library roots. |
| `/Items`, `/Items/Counts`, `/Trailers` | Search, filter or count visible rows. An `Ids` batch checks each ID, fetches missing items from their owners and restores request order. |
| `/Shows/{id}/Seasons`, `/Shows/{id}/Episodes`, album tracks | Follow the [indexed parent links](../jellyswarrm-catalog/src/search/relations.rs) and order children by season, episode, disc or track. |
| `/Items/Latest`, `/Shows/Upcoming` | Latest uses creation dates and can group by show or album. Upcoming uses episode premiere dates starting at midnight UTC yesterday. |
| `/UserItems/{id}/UserData`, `/UserItems/Resume`, `/Shows/NextUp` | Use current viewer progress. Rewatching, ambiguous episode history and requests to exclude active sessions need Jellyfin. |
| `/Search/Hints` and named directory lookups | Combine enabled directories and media before paging. A [named lookup](src/index/read/index.rs) needs one exact match before server labels are added. |
| `/Items/Filters`, `/Items/Filters2` | Derive options from covered rows. Filters2 needs translated genre IDs and stream languages. The indexer reads no streams, so this often needs a backend response. |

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
  The [detail module](src/details/mod.rs) reconciles versions.
- **Backend-defined results** such as recommendations, playlist order,
  collection membership and grouping options come from Jellyfin. The
  [forwarder](src/handlers/forward.rs) can reuse eligible
  responses for up to 30 seconds. Filter and detail documents have a
  separate cache of up to five minutes. Access and translation still run.
- **Other forwarded requests** normally go to one authorized server.
  The [translator](src/translation/mod.rs) replaces virtual
  IDs and proxy credentials with the selected server's IDs and credentials,
  and translates the response back for the client.

## 3. Play media and save changes

Consider a film with copies on two servers. The viewer sees one title in
the catalog. The next requests have different destinations.

| Action | Destination and effect |
|---|---|
| Open Continue Watching | The index supplies the title and progress when current. The proxy remembers which copy supplied that progress. |
| Start or resume playback | GET or POST `/Items/{id}/PlaybackInfo` goes to the [selected server](src/handlers/playback/negotiation.rs). An explicit source wins, then a matching resume position, then episode continuity where applicable. The proxy records the returned source and session IDs. |
| Fetch the stream | [Delivery](src/handlers/playback/resources.rs) follows the selected source and session. Redirect mode sends progressive playback and downloads to Jellyfin with a 307. [HLS](src/upstream/hls.rs) serves playlists with direct segment URLs and no media relay fallback. Proxy mode streams the bytes through Jellyswarrm. |
| Report progress or stop | `/Sessions/Playing`, `/Sessions/Playing/Progress` and `/Sessions/Playing/Stopped` go to the server playing the copy. A successful report advances the viewer's progress revision. |
| Mark the merged film watched or unwatched | The proxy applies the change to every authorized copy. A request targeting an individual member changes only that copy. |

Remote control stays inside Jellyswarrm. For example, `POST /Sessions/{id}/Playing`
asks another connected client to play an item. The [session handlers](src/handlers/sessions/operations.rs)
check access, device capabilities and SyncPlay rules, then queue a
WebSocket message. The receiving client starts its own playback request.

## 4. Keep the index current

Jellyfin announces changes over a WebSocket. While all connections are up, the
proxy asks a server for nothing unless it hears of a change. The one exception
are permissions, which Jellyfin before 12.1 does not announce.

| What changed | What happens next |
|---|---|
| Items were added, edited or removed | `LibraryChanged` names them. For each affected library the [indexer](src/indexer/sync.rs) asks for the items saved since its last look, and for the total. If the total does not fit twice in a row, it reads that library again. Before others get what changed, one `GET /Users/{id}` makes sure that the account that asked still sees the same as they do. |
| A viewer's permissions | `UserUpdated` makes the indexer ask for the permissions again. The viewer may now share other copies. Listings from before the change are not served any more. If the server does not tell the new permissions, the viewer's reads go to the server until it does. Jellyfin before 12.1 only announces a new name. While somebody uses such a server, one `GET /Users` every `catalog_cache_fresh_secs` finds the rest. |
| Account settings through the proxy | Jellyfin announces no change of a user's own settings, such as grouped libraries. The indexer asks for the permissions again, and the client's next read waits for that. |
| A library was added or removed | The indexer asks for the library lists again, and reads only what is new. |
| Progress, favorite or rating | `UserDataChanged` contains the new state, so nothing has to be asked. The viewer's user-data revision advances. A browse page can refresh just its user data. Reads whose membership or order depends on progress need current data. |
| A client changes a library through the proxy | The proxy does not wait for the announcement. That client's next read waits until the change is in. If the server cannot be asked about it, the client's reads go to the server until a later look succeeds. |
| People, genres, studios and years | Jellyfin never announces these. They are checked after a library changed, at most every 30 minutes. |
| A connection was lost | After it is back, the indexer looks at everything that account reads, and asks for the permissions again. Until the server tells them, its reads go to the server. While it is down and somebody uses the server, that happens every `catalog_cache_fresh_secs`. |
| The indexer fails for a server | An error is logged, and reads go to the server. After a minute, the indexer starts over with it. |
| Restart | The copies are read again. Eligible [disk snapshots](src/index/disk_cache.rs) serve their saved listings until then. |

After a change, a cached listing is rebuilt from the copies when somebody asks
for it. The request waits up to one second for that. If it takes longer, the
previous listing answers, up to its maximum age. A home feed can likewise read
an index that is at most ten minutes old. Any other derived result requires a
current index. A failed refresh leaves the previous complete listing intact.

See [catalog settings](../../docs/config.md) for memory, disk and refresh
limits. Setting `catalog_cache_size_mb` to `0` disables the indexer and all
catalog caching. Then every request goes to the servers.

## Trace a request

Start with the [route table](src/router.rs). Modern and legacy listing routes
share `library::listing`. The `/Items/Counts` handler and the
[catch-all](src/handlers/forward.rs) name their operation, and
[`read.rs`](src/index/read.rs) tries the index before the operation's own
fallback. On a hit, the proxy returns JSON immediately.
On a miss, a listing's [plan](src/index/read/plan.rs) names the
snapshot that answers it and [`page.rs`](src/index/read/page.rs)
serves the page, building the snapshot first when there is none.
Conditional and ranged requests through the catch-all keep the backend's
status and headers.

The [index reads](src/index/read/index.rs) log
`Served page from catalog index` for derived pages and `Indexed item lookup`
for ID lookups at debug level.

The [HTTP tests](tests/http/pipeline/virtual_libraries.rs) load a catalog
from two mock servers and check which later requests reach them. Run them
with this command from the repository root.

```sh
cargo test -p jellyswarrm-proxy --lib http_tests::pipeline::virtual_libraries
```

For the module layout, see [Proxy architecture](ARCHITECTURE.md).

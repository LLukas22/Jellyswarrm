# How requests are answered

Jellyswarrm keeps **one copy of every library** and builds listings from the copies.
Users with the same access share both. What each user watched is a thin layer on top.
Most browsing therefore needs no request to a Jellyfin server.

Jellyfin owns the media files, playback and media edits. Jellyswarrm saves each
viewer's library order and My Media exclusions using the IDs of the combined
libraries. All devices on an account share the cached preferences. Saving them
invalidates the cache so the next read sees the change.

Until the viewer saves My Media exclusions, each backend decides which libraries
to show on Home. Saving only the order keeps that behavior. Once the viewer saves
an exclusion list, even an empty one, Jellyswarrm asks for all permitted libraries,
applies the administrator's limits, then orders and filters the combined views
before paging. `IncludeHidden=true` lets the viewer edit hidden entries. The
backends keep their own Home settings.

Clients send the whole configuration back when any setting changes. Until the
exclusions are saved, a profile therefore lists the combined views that Home
leaves out, and a save that only repeats these defaults is not stored. If a
server does not answer, the profile keeps the list of its own backend.

When a default Home listing omits a known library, Jellyswarrm checks again
with hidden libraries included before removing its route. The first listing
also checks for missing assignments and allowed libraries. If the check fails,
Home still works and existing routes stay until a complete refresh.

For the modules named here, see [ARCHITECTURE.md](ARCHITECTURE.md).

```mermaid
flowchart TD
    Servers[Jellyfin servers] -->|read once, then only changes| Copies[One copy of every library]
    Copies -->|merge the servers| Listings[Listings, shared by users with the same access]
    Client[Client request] --> Access[Check access]
    Access -->|browse| Covered{Do the listings cover it?}
    Listings --> Covered
    Covered -->|yes| Page[Pick the page, add what the user watched]
    Covered -->|no| Ask[Ask the servers and merge]
    Access -->|play or change| Owner[Send to the server that has the item]
```

## 1. Reading the libraries

`indexer/` reads each library **once for everybody who sees the same in it**:

1. **Who sees what?** `GET /Users` returns all permissions. Accounts with the same
   restrictions form a group. Settings the proxy does not know count as
   restrictions too, so that nobody sees too much.
2. **Read.** One account of the group reads its libraries, and then the lists of people,
   artists, genres, studios and years, one after the other. Before it reads a whole
   library, one small request makes sure that its login works and that it still sees the
   same as the group. Libraries are read one by one, two pages at a time, and a server
   gets three times the configured timeout for each answer: Jellyfin goes on with a
   request that nobody waits for any more, so giving up early only adds to its work.
   Playlists and channels are private: they are read for each active account, never
   shared and never saved to disk.
3. **Keep a copy** in memory and on disk, with virtual IDs and without anything a user
   watched. Only complete copies are saved to disk: once a library was read, and after
   that at most once a day, because that writes all of it. New virtual IDs are
   written for twenty pages at a time: backend IDs are random, so every write touches
   most of their index.

**This happens at startup, before anybody signs in.** Every group is read with the saved
login of one of its linked accounts. If that login ends, another one takes over, and the
start waits for that. A group without a usable login is read once one of its users signs
in.

What failed is tried again after everything else had its turn. After a read that took too
long, the server gets a minute to finish its work. If two reads in a row take too long,
the start does not wait for the rest of that server. Its listings are asked for until the
index has them.

**Until the servers that are online were read, clients get "503 Service Unavailable".**
The management pages and health checks already work. An offline server does not hold up
the start. A server that comes back or is added later, or an account that is linked
later, shows up once all of its libraries were read. Nobody sees half a library.
Connected clients of the linked users are then told to look again.

A new user gets the same 503 for listings until all of their online servers were read:
libraries are merged by name, so half of the servers would give them other libraries.

When an account is linked, the user's devices are signed in there with their next
request. Listings wait up to a second for that, so that no row of a home page lacks the
new server. Playback does not wait.

The index cannot be turned off, so it has to stay small: an item that is the same in
several copies and listings is held once.

## 2. Building listings

`index/` builds a listing when somebody first asks for it:

1. Find the user's libraries, and which of them are merged.
2. Take the items from the copies, or from the servers if the copies lack something.
3. Find copies of the same title and show them as one. A show or season then counts the
   episodes of all servers, each of them once.

Another user gets the same listing if theirs would be identical. Nothing is built ahead
of time. A home row, filter, count or search first builds the complete listing that can
answer it, so the next ones find it.

**What a user watched** is loaded only for the items on the page. Filters and sorting
that depend on it, such as "unplayed", load the full history first, because a part of
it could give wrong results. Latest does too for users who hide what they have played,
which is Jellyfin's default. Home rows do not wait for that: until the history is there,
the servers are asked for the row, while the history is loaded in the background for the
next request. Only Next Up of several servers waits, because each server only knows what
is next among the episodes it has. If a client wants fields that the
copies lack, they still decide which episodes are next, and the servers are only
asked for these.

Seasons and episodes are matched by their show. So the first listing that can contain
them waits for the listing of everything, which finds out what is the same title. This
is remembered in the database. If copies that were listed apart turn out to be one
title, listings from before are built again.

## 3. Answering a read

A token gives the user and their backend accounts. Knowing an item's ID never
grants access.

An administrator can limit a user to some libraries of a server. Jellyfin does not know
of that, so the proxy only ever asks for these libraries, in the copies as well as on
the servers. What cannot be limited to a library is left out for that server: people,
suggestions, what a genre or person has when opened as a folder, and counts that the
index cannot answer. A search for hints then finds no people or genres on any server.
This decides what is listed. It is no permission: whoever knows the ID of a hidden item
can still open it.

A listing can answer more than the request it was built for. A complete TV library
also answers its seasons, episodes, search, filters, counts, Latest and Next Up.
`/Trailers` and `/Shows/Upcoming` are ordinary listings. Movie recommendations are
worked out like in Jellyfin, from what was watched or is a favorite and what other movies
have in common with it. For that, the copies keep the names of the directors, the first
ten actors and the studios of each movie, but nothing else about them. A client that asks
for people gets them from the servers.

| Not answered from listings | Instead |
|---|---|
| A field or option the listings lack | Ask the servers and merge the results |
| Latest of all libraries at once | Ask the servers, because only Jellyfin knows how it groups them. Jellyfin Web asks per library. |
| Item details | Always ask the owner, because Jellyfin returns more than a listing has |
| Continue Watching or Next Up without current progress | Ask for the servers' own lists, only as much as needed. For Next Up, only shows that were started. |
| Item counts while a server fails that the index needs | Add up what the servers count themselves |
| Playlist order, collections | Ask Jellyfin, which decides these |
| Movie recommendations while the index cannot answer | Ask one server, unless it is limited |
| Everything else | Pass it to the one server it belongs to |

Two rules keep this correct:

- **Only a complete, unfiltered listing proves that a server lacks something.** A home
  row, search, filter or genre says nothing about the rest, so it must not remove
  anything from what is stored.
- **The answer does not depend on how fast a server is.** A page waits for every server it
  needs, until the usual request timeout. If there is a complete page from before, it is
  shown while a slow refresh goes on.

## 4. Playing and saving

| Action | What happens |
|---|---|
| Start playback | One copy is chosen: the version the client names, else the one with the resume position, else the server of the previous episode. With `prefer_best_version` the user's last choice or the best version comes next. Otherwise the server with the highest priority plays. |
| Stream | Goes to the server that was chosen. The client gets a redirect, or the bytes pass through the proxy, depending on the delivery mode. |
| Report progress | Goes to the server that is playing. Jellyfin announces a new position only when playback ends, so an item that is already in Continue Watching takes it from the report. |
| Mark as watched, favorite or rate | Applies to every copy the user can access. For a single version, only to that one. |
| Remote control, SyncPlay | Stay inside Jellyswarrm, which tells the other clients over their WebSocket. |

## 5. Staying current

Jellyfin announces changes over a WebSocket. While it is connected, the proxy asks for
nothing unless it hears of a change. Permissions are the exception.

| Change | Reaction |
|---|---|
| Items added, edited or removed | Ask for what was saved since the last look, and for the total. If the total is still off by the same amount a minute later, read the library again. |
| Watched, favorite or rating | The announcement contains the new state. Nothing is asked. |
| Libraries added, renamed or removed | Ask for the list of libraries again, and read the new ones. |
| Permissions | Ask for them again and stop using the user's old listings. Jellyfin before 12.1 does not announce this, so the proxy checks regularly while the server is in use. |
| People, artists, genres, studios, years | Never announced. Checked after a library changed, at most every 30 minutes. Years are read again instead, because Jellyfin does not tell how many there are. |
| Playlists, channels | Read again as a whole with every look at the libraries. As with years, listings stay as they are if nothing is different. |
| A change made through the proxy | That account's next read waits up to three seconds for it. If it does not arrive, the read goes to the server. |
| Connection lost | Check regularly while the server is in use, and once when it is back, also which libraries there are. |
| Restart | Load the shared copies from disk and ask only for changes. |

After a change, the next request rebuilds the listing. If there is a previous one, nobody
waits long for that:

| Rebuilt from | The previous one is served after |
|---|---|
| The library index | 1 second |
| The servers, because it is old | No wait |
| The servers, because it lacks one of them, or what the user watched since | 5 seconds |

The time counts from the start of the rebuild, so later requests do not wait again. The
rebuild goes on in the background, and requests get the new listing once it is done. If it
fails, a later request tries again. The only exception: while nobody can tell whether the
user's permissions changed, no previous listing is served.

Outdated listings that nobody asked for in ten minutes are dropped.

The times and cache sizes are [settings](../../docs/config.md).

## Finding out what happened

| Log message | Meaning |
|---|---|
| `Planned the library index` | Which account reads which library |
| `Updated the library index` | What was read, and with how many requests |
| `The library index misses changes. Reading the library again` | The number of items did not fit, twice in a row |
| `Read a listing from the backend that the library index does not hold` | The copies could not answer a request |
| `The library index broke down. Starting it again soon` | A bug, with its panic message above. Reads go to the servers meanwhile. |
| `Served page from catalog index` (debug) | A listing answered another request than its own |
| `No WebSocket connection. Looking for changes regularly instead` | Why a server cannot announce changes. The admin's server list shows it, too. |

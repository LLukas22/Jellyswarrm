# SyncPlay

SyncPlay coordinates group playback inside Jellyswarrm, allowing a group to
play media from different backends. `/SyncPlay/*` handlers update group state
and send commands to members through the shared client-session connections.

Client identity, WebSockets and delivery are shared with remote control in the
[client sessions module](../client_sessions/README.md). The HTTP handlers are in
[`handlers/syncplay.rs`](../handlers/syncplay.rs).

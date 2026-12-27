//! Step 2 of every client request: decide what happens. One module per topic,
//! each named in the route table (`router.rs`).
pub(crate) mod accounts;
pub(crate) mod forward;
pub(crate) mod library;
pub(crate) mod playback;
pub(crate) mod quick_connect;
pub(crate) mod sessions;
pub(crate) mod syncplay;
pub(crate) mod system;

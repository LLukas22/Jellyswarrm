//! Playback, in the order a player uses it: `negotiation` answers PlaybackInfo,
//! `resources` serves the streams it named, `reports` follow their progress.
//! `live` opens and closes live TV streams. All of them find the backend through
//! `target`.
pub(crate) mod live;
pub(crate) mod negotiation;
pub(crate) mod preference;
pub(crate) mod reports;
pub(crate) mod resources;
pub(crate) mod target;
#[cfg(test)]
mod tests;

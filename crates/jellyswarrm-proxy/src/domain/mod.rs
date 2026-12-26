//! Shared identity and security values.
pub(crate) mod ids;
pub(crate) mod security;
pub(crate) mod user_id;

/// Errors whose sources can hold authenticated URLs, credentials or body
/// excerpts: `{:?}` prints the message alone.
macro_rules! debug_as_display {
    ($error:ty) => {
        impl std::fmt::Debug for $error {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                std::fmt::Display::fmt(self, f)
            }
        }
    };
}
pub(crate) use debug_as_display;

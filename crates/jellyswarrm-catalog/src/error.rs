/// Why a listing could not be built from its input.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("catalog item is not valid JSON")]
    Serialization(#[from] serde_json::Error),
    /// The response has neither of the shapes a listing can have.
    #[error("{0}")]
    InvalidListing(&'static str),
}
